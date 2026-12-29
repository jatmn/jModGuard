#!/usr/bin/env bash
# shellcheck disable=SC2016 # child shells and stand-ins expand their own variables
# Run the publisher's real build and promote phases against a file-backed
# registry. docker, cosign, gh and sleep are local stand-ins, so nothing here
# logs in, pushes, signs or contacts GitHub.
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
scratch="$(mktemp -d "${TMPDIR:-/tmp}/publish-image-test-XXXXXX")"
trap 'rm -rf "$scratch"' EXIT

fail() {
  echo "publish-image-test: $*" >&2
  exit 1
}

# Release PRs must bump every workspace package in Cargo.lock, or each --locked
# CI job fails on them. Release Please selects those entries by name.
(cd "$root" && node --input-type=commonjs -) <<'JS'
const assert = require("node:assert/strict");
const fs = require("node:fs");
const config = JSON.parse(fs.readFileSync("release-please-config.json", "utf8"));
const release = JSON.parse(fs.readFileSync(".release-please-manifest.json", "utf8"))["."];
const [lockFile, ...rest] = config.packages["."]["extra-files"].filter(file => file.path === "Cargo.lock");
assert.equal(rest.length, 0);
const names = [...lockFile.jsonpath.matchAll(/@\.name\.value === '([^']+)'/g)].map(match => match[1]);
assert.equal(lockFile.jsonpath, `$.package[?(${names.map(name => `@.name.value === '${name}'`).join(" || ")})].version`);
const entries = fs.readFileSync("Cargo.lock", "utf8").split("\n[[package]]\n").slice(1).map(entry => ({
  name: entry.match(/^name = "([^"]+)"$/m)[1],
  version: entry.match(/^version = "([^"]+)"$/m)[1],
  local: !/^source = /m.test(entry),
}));
assert.deepEqual(names, entries.filter(entry => entry.local && entry.version === release).map(entry => entry.name));
assert.equal(entries.filter(entry => names.includes(entry.name)).length, names.length);
JS

mkdir -p "$scratch/bin" "$scratch/image/usr/local/bin" "$scratch/image/usr/local/share/jmodguard" "$scratch/image/webui"
cat >"$scratch/bin/docker" <<'SH'
#!/usr/bin/env bash
# Tags are files named <package>:<tag> in $REGISTRY that hold a digest. $FAULT
# names the failures to inject.
set -euo pipefail
printf 'docker %s\n' "$*" >>"$TRACE"
fault() { [[ " $FAULT " == *" $1 "* ]]; }
die() { printf '%s\n' "$*" >&2; exit 1; }
[[ "$1" != buildx || -z "${JMODGUARD_UPDATE_SIGNING_KEY:-}${JMODGUARD_UPDATE_SIGNING_PASSWORD:-}${COSIGN_PASSWORD:-}" ]] || die 'signing secrets reached docker'
logged_in() { [[ -s "${DOCKER_CONFIG:-/nonexistent}/token" ]] || die 'unauthorized: log in first'; }
case "$1 ${2:-} ${3:-}" in
  'login '*)
    # Concurrent workers must not share one credential store.
    set -o noclobber
    cat >"$DOCKER_CONFIG/token"
    ;;
  'buildx build '*)
    push='' file='' metadata='' tag=''
    while (( $# )); do
      case "$1" in
        --push) push=1 ;;
        --file) file="$2"; shift ;;
        --metadata-file) metadata="$2"; shift ;;
        --tag) tag="${2##*/}"; shift; printf 'tag %s\n' "$tag" >>"$TRACE" ;;
      esac
      shift
    done
    if [[ -z "$push" ]]; then
      printf 'build %s\n' "$(git -C "$(dirname "$file")" rev-parse HEAD)" >>"$TRACE"
      if fault build; then die 'compiler exited with error'; fi
      exit 0
    fi
    logged_in
    if [[ -z "$metadata" ]]; then
      # Rollback moves a new tag onto an empty image before deleting it.
      printf '%s' "$EMPTY" >"$REGISTRY/$tag"
      exit 0
    fi
    [[ ! -s "$metadata" ]] || die 'metadata survived a failed push'
    printf 'push\n' >>"$TRACE"
    if (( $(grep -c '^push$' "$TRACE") <= PUSH_FAILURES )); then
      printf '{"containerimage.digest":"%s"}\n' "$OTHER" >"$metadata"
      die 'ERROR: failed to build: unknown blob'
    fi
    printf '{"containerimage.digest":"%s"}\n' "$NEW" >"$metadata"
    if fault staging-moved; then printf '%s' "$OTHER"; else printf '%s' "$NEW"; fi >"$REGISTRY/$tag"
    ;;
  'buildx imagetools inspect')
    ref="$4" name="${4##*/}"
    if [[ "$name" == *@* ]]; then
      digest="${name#*@}"
    elif [[ -s "$REGISTRY/$name" ]]; then
      digest="$(<"$REGISTRY/$name")"
    else
      die "ERROR: $ref: not found"
    fi
    if [[ "$*" == *'{{json .Image}}' ]]; then
      entrypoint='["/bin/sh","/usr/local/bin/jmodguard-bootstrap"]'
      if [[ "$name" == *webui* ]]; then entrypoint='[]'; fi
      if fault entrypoint; then entrypoint='["/bin/sh"]'; fi
      printf '{"config":{"Entrypoint":%s,"Labels":{"org.opencontainers.image.revision":"%s","org.opencontainers.image.source":"https://github.com/jatmn/jModGuard","io.jmodguard.published-at":"%s"}}}' \
        "$entrypoint" "$REVISION" "$PUBLISHED_AT"
      exit 0
    fi
    if [[ "$name" == *:_publish-* ]]; then logged_in; fi
    if [[ "$name" == jmodguard-api:_publish-* ]]; then
      if fault staging-denied; then die 'unexpected status from HEAD request: 401 Unauthorized (private diagnostic)'; fi
      if fault staging-flaky && [[ "$(grep -c "inspect $ref " "$TRACE")" == 1 ]]; then
        die 'unexpected status from HEAD request: 503 Service Unavailable (private diagnostic)'
      fi
    fi
    if [[ "$name" == jmodguard-webui:latest ]] && fault latest-unreadable; then die 'connection refused'; fi
    printf '{"digest":"%s","size":10}\n' "$digest"
    ;;
  'buildx imagetools create')
    logged_in
    tag="${6##*/}" digest="${7#*@}"
    if [[ "$tag $digest" == "jmodguard-webui:latest $NEW" ]]; then
      if fault write-ignored; then exit 0; fi
      if fault newer-publication; then printf '%s' "$OTHER" >"$REGISTRY/jmodguard-bot:latest"; fi
      printf '%s' "$digest" >"$REGISTRY/$tag"
      if fault interrupted; then kill -TERM "$PPID"; fi
      # An error response can follow a write that the registry accepted.
      if fault write-error || fault newer-publication; then die 'registry: 504 Gateway Timeout'; fi
    fi
    printf '%s' "$digest" >"$REGISTRY/$tag"
    ;;
  'create '*) echo container ;;
  'cp '*)
    cp -R "$IMAGE/${2#container:/}" "$3"
    if fault image-tampered && [[ "$2" == */jmodguard-api ]]; then echo tampered >"$3"; fi
    ;;
  'pull '* | 'rm '*) ;;
  *) die "unexpected docker $*" ;;
esac
SH
cat >"$scratch/bin/cosign" <<'SH'
#!/usr/bin/env bash
set -euo pipefail
printf 'cosign %s\n' "$*" >>"$TRACE"
case "$1" in
  public-key) sed 's/^private/public/' "$3" >"$5" ;;
  sign)
    # Concurrent workers must not share one TUF root.
    mkdir "$TUF_ROOT/lock"
    [[ "$COSIGN_PASSWORD" == "$SIGNING_PASSWORD" ]]
    [[ "$FAULT" != sign || "$*" != *jmodguard-api@* ]] || exit 1
    ;;
  verify) [[ "$FAULT" != verify || "$*" != *jmodguard-api@* ]] || exit 1 ;;
esac
SH
cat >"$scratch/bin/gh" <<'SH'
#!/usr/bin/env bash
# Deleting a package version deletes every tag on that digest, as GHCR does.
set -euo pipefail
printf 'gh %s\n' "$*" >>"$TRACE"
[[ "$*" =~ /container/([a-z-]+)/versions ]]
package="${BASH_REMATCH[1]}"
if [[ "$2 $3" == '--method DELETE' ]]; then
  [[ " $FAULT " != *' delete-denied '* ]] || exit 1
  for tag in "$REGISTRY/$package:"*; do
    if [[ "$(<"$tag")" == "sha256:${4##*/}"* ]]; then rm "$tag"; fi
  done
  exit 0
fi
status=0
case "$FAULT $(grep -c -- "--paginate .*/$package/" "$TRACE")" in
  # The listing ends early: it prints a page, then fails.
  *' first-listing-cut 1' | *' later-listing-cut '[2-9]) status=124 ;;
esac
for tag in "$REGISTRY/$package:"*; do
  printf '%s %s\n' "$(<"$tag")" "${tag##*:}"
done | jq -Rn '[inputs | split(" ")] | group_by(.[0])
  | map({id: (.[0][0][7:15] | tonumber), name: .[0][0], metadata: {container: {tags: map(.[1])}}})'
exit "$status"
SH
printf '#!/bin/sh\nprintf "sleep %%s\\n" "$1" >>"$TRACE"\n' >"$scratch/bin/sleep"
chmod +x "$scratch/bin/"*

# Package version IDs are the first eight digits of a digest.
digest_of() { printf 'sha256:%s' "$(printf "$1%.0s" {1..64})"; }
OLD="$(digest_of 1)" NEW="$(digest_of 2)" OTHER="$(digest_of 3)" EMPTY="$(digest_of 9)"
export OLD NEW OTHER EMPTY
printf 'api\n' >"$scratch/image/usr/local/bin/jmodguard-api"
printf 'launcher\n' >"$scratch/image/usr/local/bin/jmodguard-launcher"
(cd "$scratch/image/usr/local" && sha256sum bin/* >share/jmodguard/files.sha256)

# The publisher runs from a real repository whose release commit is older than
# the workflow commit.
repo="$scratch/repo"
git init -q -b main "$repo"
cd "$repo"
git config user.name 'Publication fixture'
git config user.email 'publication@example.invalid'
git config commit.gpgsign false
git config tag.gpgsign false
git remote add origin .
commit_file() {
  mkdir -p "$(dirname "$1")"
  printf '%s\n' "$2" >>"$1"
  git add .
  git commit -qm "$1"
}
mkdir -p scripts deploy src/db crates/updater/src migrations/guild
cp "$root/scripts/publish-image.sh" "$root/scripts/bootstrap-container.sh" scripts/
cp "$root/Dockerfile.bot" "$root/Dockerfile.api" .
cp "$root/src/db.rs" src/
cp "$root/src/db/update_control.rs" src/db/
cp "$root/crates/updater/src/main.rs" crates/updater/src/
cp "$root/migrations/guild/current_version.txt" migrations/guild/
printf 'public 100%%\nkey' >deploy/update-signing.pub
commit_file README.md base
git tag v1.2.3
release_sha="$(git rev-parse HEAD)"
commit_file README.md later
head="$(git rev-parse HEAD)"

export PATH="$scratch/bin:$PATH" IMAGE="$scratch/image" FAULT='' PUSH_FAILURES=0 REVISION="$head"
# Far from the current clock, so signature expiry never depends on today's date.
export PUBLISHED_AT=9000-01-01T00:00:00Z
export GITHUB_ACTIONS=true GITHUB_REPOSITORY=jatmn/jModGuard GITHUB_EVENT_NAME=push GITHUB_REF=refs/heads/main
export GITHUB_SHA="$head" GITHUB_RUN_ID=42 GITHUB_RUN_ATTEMPT=1
export GITHUB_ACTOR=jatmn GITHUB_TRIGGERING_ACTOR=jatmn GITHUB_ACTOR_ID=12479882
export GHCR_USERNAME=publisher GHCR_TOKEN=registry-secret GITHUB_TOKEN=source-secret
export SIGNING_PASSWORD=signing-password
unset JMODGUARD_PUBLISH_SOURCE JMODGUARD_RELEASE_TAG JMODGUARD_RELEASE_SHA JMODGUARD_PUBLICATION_PLAN_FILE \
  JMODGUARD_UPDATE_SIGNING_KEY JMODGUARD_UPDATE_SIGNING_PASSWORD JMODGUARD_SIGNING_SECRETS_DIR DOCKER_CONFIG TUF_ROOT
plan() { # plan MODE REF COMMIT SHA TAG
  printf '{"mode":"%s","ref":"%s","commit":"%s","sha":"%s","tag":"%s"}' "$@"
}
JMODGUARD_PUBLICATION_PLAN="$(plan main '' "$head" "$head" '')"
export JMODGUARD_PUBLICATION_PLAN

# library CODE [ARG...]: run CODE with the publisher's functions loaded.
library() {
  JMODGUARD_PUBLISH_IMAGE_LIB=1 bash -c "set -euo pipefail; source scripts/publish-image.sh; $1" _ "${@:2}"
}
new_registry() {
  local dir
  dir="$(mktemp -d "$scratch/case-XXXXXX")"
  mkdir "$dir/registry" "$dir/states" "$dir/tmp"
  : >"$dir/trace"
  export REGISTRY="$dir/registry" STATES="$dir/states" TRACE="$dir/trace"
  case_tmp="$dir/tmp" log="$dir/log"
}
traced() { grep -Eq -- "$1" "$TRACE"; }

# Only trusted events may publish, and only the owner may pick a tag or source.
new_registry
while IFS='|' read -r expected overrides; do
  read -ra overrides <<<"$overrides"
  actual="$(env "${overrides[@]}" JMODGUARD_PUBLISH_IMAGE_LIB=1 \
    bash -c 'source scripts/publish-image.sh; publish_request' 2>"$log" | tr '\t' ' ')" || actual=refused
  [[ "$actual" == "$expected" ]] || fail "request [${overrides[*]}]: expected [$expected], got [$actual]"
done <<REQUESTS
main |GITHUB_REF=refs/heads/main
skip|GITHUB_REF=refs/heads/feature
skip|GITHUB_REPOSITORY=outsider/jModGuard
skip|GITHUB_EVENT_NAME=pull_request
skip|GITHUB_EVENT_NAME=pull_request_target
skip|GITHUB_EVENT_NAME=issue_comment
refused|GITHUB_ACTIONS=
nightly |GITHUB_EVENT_NAME=schedule
release refs/tags/v1.2.3|JMODGUARD_RELEASE_TAG=v1.2.3 JMODGUARD_RELEASE_SHA=$release_sha
tag refs/tags/v1|GITHUB_REF=refs/tags/v1
refused|GITHUB_REF=refs/tags/v1 GITHUB_ACTOR=outsider
refused|GITHUB_REF=refs/tags/v1 GITHUB_TRIGGERING_ACTOR=outsider
refused|GITHUB_REF=refs/tags/v1 GITHUB_ACTOR_ID=123
manual $head|GITHUB_EVENT_NAME=workflow_dispatch JMODGUARD_PUBLISH_SOURCE=$head
refused|GITHUB_EVENT_NAME=workflow_dispatch JMODGUARD_PUBLISH_SOURCE=main
refused|GITHUB_EVENT_NAME=workflow_dispatch JMODGUARD_PUBLISH_SOURCE=$head GITHUB_REF=refs/heads/feature
refused|GITHUB_EVENT_NAME=workflow_dispatch JMODGUARD_PUBLISH_SOURCE=$head GITHUB_ACTOR=outsider
refused|GITHUB_EVENT_NAME=workflow_dispatch JMODGUARD_PUBLISH_SOURCE=$head GITHUB_TRIGGERING_ACTOR=outsider
refused|GITHUB_EVENT_NAME=workflow_dispatch JMODGUARD_PUBLISH_SOURCE=$head GITHUB_ACTOR_ID=123
REQUESTS

# Nightly images never move latest, and only stable tags move stable.
while IFS='|' read -r mode label expected; do
  actual="$(library 'promotion_tag_list SHA "$2" "$(channel_for "$1" "$2" || true)"' "$mode" "$label" | xargs)"
  [[ "$actual" == "$expected" ]] || fail "$mode $label moves [$actual], expected [$expected]"
done <<'TAGS'
main||SHA latest
manual||SHA latest
tag|v1.2.3|SHA v1.2.3 latest stable
tag|v1.2.3-rc1|SHA v1.2.3-rc1 latest
nightly|nightly-20260915|SHA nightly-20260915 nightly
TAGS

# build_api [VAR=VALUE...]: run the workflow's build step for the API image.
build_api() {
  new_registry
  env TMPDIR="$case_tmp" JMODGUARD_PUBLISH_PHASE=build JMODGUARD_PUBLISH_STATE_DIR="$STATES" "$@" \
    bash scripts/publish-image.sh api >"$log" 2>&1
}
# build_fails MESSAGE [VAR=VALUE...]: nothing may reach the sign phase.
build_fails() {
  if build_api "${@:2}"; then fail "build accepted: ${*:2}"; fi
  grep -Fq -- "$1" "$log" || fail "build with [${*:2}] did not report '$1': $(<"$log")"
  [[ -z "$(ls -A "$STATES")" ]] || fail "failed build left state for the sign phase: ${*:2}"
}

build_api PUSH_FAILURES=2 || fail "main build failed: $(<"$log")"
[[ "$(grep -E '^(build|push|sleep) ?' "$TRACE" | xargs)" == "build $head push sleep 5 push sleep 10 push" ]] \
  || fail "a failed push must retry only the push: $(<"$TRACE")"
[[ "$(grep '^tag ' "$TRACE" | sort -u)" == "tag jmodguard-api:_publish-${head:0:12}-42" ]] \
  || fail 'a build must push only its staging tag'
[[ "$(<"$STATES/handoff.json")" == "{\"component\":\"api\",\"sign\":true,\"published_digest\":\"$NEW\"}" ]] \
  || fail "unexpected build handoff: $(<"$STATES/handoff.json")"
grep -Fxq '::add-mask::registry-secret' "$log" || fail 'the registry token must be masked'
grep -Fxq '::add-mask::source-secret' "$log" || fail 'the source token must be masked'
if traced 'registry-secret|source-secret'; then fail 'a token appeared in a command line'; fi
[[ -z "$(ls -A "$case_tmp")" && "$(git worktree list | wc -l)" == 1 ]] || fail 'the build left its source or credentials behind'

build_fails 'docker failed: buildx build' PUSH_FAILURES=3
build_fails 'docker failed: buildx build' FAULT=build
[[ "$(grep -c '^build ' "$TRACE")" == 1 ]] || fail 'a failed compile must not be retried'
if traced '^push$'; then fail 'a failed compile must not be pushed'; fi
build_fails "points at $OTHER, expected $NEW" FAULT=staging-moved
build_fails 'effective service binaries do not match image inventory' FAULT=image-tampered
build_fails 'published image failed runtime configuration verification' FAULT=entrypoint
build_fails 'signing secrets must not be present during image build' JMODGUARD_UPDATE_SIGNING_KEY=key
build_fails 'workflow commit does not match' GITHUB_SHA="$release_sha"
echo dirty >>README.md
build_fails 'Refusing to publish a checkout with tracked modifications'
git checkout -q README.md

# A release builds the commit Release Please tagged, not the workflow commit.
release=(JMODGUARD_RELEASE_TAG=v1.2.3 JMODGUARD_RELEASE_SHA="$release_sha")
build_api "${release[@]}" JMODGUARD_PUBLICATION_PLAN="$(plan release refs/tags/v1.2.3 "$head" "$release_sha" v1.2.3)" \
  || fail "release build failed: $(<"$log")"
traced "^build $release_sha$" || fail 'a release must build its tagged commit'
traced "revision=$release_sha " || fail 'a release must label its tagged commit'
for bad_plan in \
  "$(plan release refs/tags/v1.2.3 "$head" "$head" v1.2.3)" \
  "$(plan release refs/tags/v1.2.3 "$release_sha" "$release_sha" v1.2.3)" \
  "$(plan release refs/tags/v1.2.3 "$head" "$release_sha" v9.9.9)"; do
  build_fails 'ublication plan' "${release[@]}" JMODGUARD_PUBLICATION_PLAN="$bad_plan"
  [[ ! -s "$TRACE" ]] || fail 'a mismatched plan reached the registry'
done
build_fails 'Publication plan differs from the workflow commit' \
  JMODGUARD_PUBLICATION_PLAN="$(plan main '' "$head" "$release_sha" '')"

mkdir -p "$scratch/webui/dist/webui"
echo packaged >"$scratch/webui/dist/webui/index.html"
cp "$scratch/webui/dist/webui/index.html" "$scratch/image/webui/"
verify_webui=(library 'verify_published_image webui ghcr.io/jatmn/jmodguard-webui "$NEW" "$1"' "$scratch/webui")
TMPDIR="$case_tmp" "${verify_webui[@]}" || fail 'a matching WebUI image must verify'
echo different >"$scratch/image/webui/index.html"
if TMPDIR="$case_tmp" "${verify_webui[@]}" 2>"$log"; then fail 'a WebUI image with other files must not verify'; fi

# run_promotion FAULT [VAR=VALUE...]: run the workflow's promote step for three
# built images. The commit tags are new and latest has an earlier image.
signing_key=$'private 100%\nkey'
run_promotion() {
  local component staging="_publish-${head:0:12}-42" state_sha="$head"
  new_registry
  [[ "$1" != forged-state ]] || state_sha="$release_sha"
  for component in bot api webui; do
    printf '%s' "$NEW" >"$REGISTRY/jmodguard-$component:$staging"
    printf '%s' "$OLD" >"$REGISTRY/jmodguard-$component:latest"
    mkdir "$STATES/publish-state-$component"
    printf '{"component":"%s","sign":true,"published_digest":"%s"}' "$component" "$NEW" \
      >"$STATES/publish-state-$component/handoff.json"
    printf '{"component":"%s","image":"ghcr.io/jatmn/jmodguard-%s","sha":"%s","label":"","mode":"main","channel":"","published_digest":"%s","staging_ref":"ghcr.io/jatmn/jmodguard-%s:%s"}' \
      "$component" "$component" "$state_sha" "$NEW" "$component" "$staging" \
      >"$STATES/publish-state-$component/$component.json"
  done
  case "$1" in
    staging-absent) rm "$REGISTRY/jmodguard-api:$staging" ;;
    staging-replaced) printf '%s' "$OTHER" >"$REGISTRY/jmodguard-api:$staging" ;;
  esac
  before="$(registry_tags)"
  env TMPDIR="$case_tmp" JMODGUARD_PUBLISH_PHASE=sign FAULT="$1" JMODGUARD_UPDATE_SIGNING_KEY="$signing_key" \
    JMODGUARD_UPDATE_SIGNING_PASSWORD="$SIGNING_PASSWORD" "${@:2}" JMODGUARD_PUBLISH_IMAGE_LIB=1 bash -c '
      set -euo pipefail
      source scripts/publish-image.sh
      export JMODGUARD_DEFER_PROMOTION=1
      sign_components_parallel "$STATES" bot api webui
      finish_deferred_promotions
    ' >"$log" 2>&1
}
registry_tags() { (cd "$REGISTRY" && grep -H '' ./* | sort); }
staging_lookups() { grep -c 'inspect ghcr.io/jatmn/jmodguard-api:_publish-' "$TRACE" || true; }

# One transient registry error must not lose the release.
run_promotion staging-flaky || fail "promotion failed: $(<"$log")"
[[ "$(staging_lookups)" == 2 ]] || fail 'a transient staging lookup error must be retried once'
for component in bot api webui; do
  [[ "$(<"$REGISTRY/jmodguard-$component:$head")" == "$NEW" && "$(<"$REGISTRY/jmodguard-$component:latest")" == "$NEW" ]] \
    || fail "$component tags were not promoted: $(registry_tags)"
  image="ghcr.io/jatmn/jmodguard-$component@$NEW"
  traced "^cosign sign --yes --key [^ ]+ -a io.jmodguard.not-after=9001-01-02T00:00:00Z $image$" \
    || fail "$component was not signed by digest with an expiry"
  traced "^cosign verify --key $repo/deploy/update-signing.pub $image$" || fail "$component signature was not verified"
  [[ ! -e "$STATES/publish-state-$component/$component.json" ]] || fail "$component build state was not cleared"
done
last_signature="$(grep -n '^cosign verify' "$TRACE" | tail -n 1 | cut -d: -f1)"
first_write="$(grep -n -m1 'imagetools create' "$TRACE")"
first_write="${first_write%%:*}"
(( last_signature < first_write )) || fail 'a tag moved before every image was signed'
for mask in registry-secret source-secret 'private 100%25%0Akey' signing-password; do
  grep -Fxq "::add-mask::$mask" "$log" || fail "missing log mask: $mask"
done
if grep -v '^::add-mask::' "$log" "$TRACE" | grep -E 'registry-secret|source-secret|private 100|signing-password|private diagnostic' >/dev/null; then
  fail 'a secret or registry response reached the log or a command line'
fi

# promotion_fails MESSAGE FAULT [VAR=VALUE...]: every tag must keep the image it
# had, and the build state must stay for a retry.
promotion_fails() {
  local after
  if run_promotion "${@:2}"; then fail "promotion accepted: ${*:2}"; fi
  grep -Fq -- "$1" "$log" || fail "[${*:2}] did not report '$1': $(<"$log")"
  after="$(registry_tags)"
  [[ "$after" == "${expected_tags:-$before}" ]] || fail "[${*:2}] left the registry changed: $after"
  [[ -s "$STATES/publish-state-bot/bot.json" ]] || fail "[${*:2}] lost the build state"
  if compgen -G "$case_tmp/publish-*" >/dev/null; then fail "[${*:2}] left credentials behind"; fi
  if grep -q 'private diagnostic' "$log"; then fail "[${*:2}] logged a registry response"; fi
}
promotion_fails 'parallel component signing failed' sign
promotion_fails 'cosign failed: verify' verify
promotion_fails 'image signing is required before tags move' unsigned JMODGUARD_UPDATE_SIGNING_KEY=
promotion_fails 'does not match deploy/update-signing.pub' other-key JMODGUARD_UPDATE_SIGNING_KEY='private other'
promotion_fails 'does not match trusted publication targets' forged-state
promotion_fails "expected verified digest $NEW" staging-replaced
promotion_fails 'manifest absent' staging-absent
[[ "$(staging_lookups)" == 3 ]] || fail 'a missing staging image must be looked up three times'
promotion_fails 'authorization failed' staging-denied
[[ "$(staging_lookups)" == 1 ]] || fail 'a refused staging lookup must not be retried'
promotion_fails 'cannot inspect ghcr.io/jatmn/jmodguard-webui:latest before promotion' latest-unreadable
if traced 'imagetools create'; then fail 'a tag moved although latest could not be read'; fi

# Rollback after some tags moved. New tags share a digest with the staging tag,
# so deleting that version instead of a detached one would lose the image.
promotion_fails 'failed to promote ghcr.io/jatmn/jmodguard-webui:latest' write-error
promotion_fails 'failed to promote ghcr.io/jatmn/jmodguard-webui:latest' write-ignored
promotion_fails '' interrupted
traced 'imagetools create' || fail 'the interruption came before any tag moved'

# Rollback leaves a tag that a newer publication has taken over.
expected_tags="${before/"jmodguard-bot:latest:$OLD"/"jmodguard-bot:latest:$OTHER"}"
promotion_fails 'rollback skipped ghcr.io/jatmn/jmodguard-bot:latest: changed since promotion' newer-publication
# A new tag that cannot be deleted goes back to the image, not an empty one.
expected_tags="$(printf '%s\n' "$before" "./jmodguard-"{bot,api,webui}":$head:$NEW" | sort)"
promotion_fails 'rollback failed' 'write-error delete-denied'
# A version listing that was cut off must not decide what to delete.
for cut in first-listing-cut later-listing-cut; do
  promotion_fails 'rollback failed' "write-error $cut"
  if traced '^gh .*--method DELETE'; then fail "$cut: a partial version listing led to a deletion"; fi
done

# An unchanged image is skipped only when latest is intact, signed and current.
# needs_build COMPONENT [VAR=VALUE...]
needs_build() {
  env "${@:2}" JMODGUARD_PUBLISH_IMAGE_LIB=1 bash -c '
    set -euo pipefail
    source scripts/publish-image.sh
    if changed_since_publication "$1" "$(git rev-parse HEAD)" "ghcr.io/jatmn/jmodguard-$1"; then echo build; else echo skip; fi
  ' _ "$1" 2>"$log"
}
new_registry
for component in bot api webui; do
  printf '%s' "$NEW" >"$REGISTRY/jmodguard-$component:latest"
  printf '%s' "$NEW" >"$REGISTRY/jmodguard-$component:$head"
done
[[ "$(needs_build api)" == skip ]] || fail "an unchanged image must be skipped: $(<"$log")"
[[ "$(needs_build api FAULT=verify)" == build ]] || fail 'an image with a bad signature must be rebuilt'
[[ "$(needs_build api PUBLISHED_AT=2000-01-01T00:00:00Z)" == build ]] || fail 'an image with an expired signature must be rebuilt'
[[ "$(needs_build api REVISION="$(printf 'f%.0s' {1..40})")" == build ]] || fail 'an image from an unknown commit must be rebuilt'
printf '%s' "$OTHER" >"$REGISTRY/jmodguard-api:$head"
[[ "$(needs_build api)" == build ]] || fail 'latest must match the image of its own commit'

while IFS='|' read -r path affected; do
  REVISION="$(git rev-parse HEAD)"
  commit_file "$path" changed
  actual=''
  for component in bot api webui; do
    printf '%s' "$NEW" >"$REGISTRY/jmodguard-$component:$REVISION"
    [[ "$(needs_build "$component")" == skip ]] || actual+="$component "
  done
  [[ "${actual% }" == "$affected" ]] || fail "$path rebuilds [$actual], expected [$affected]"
done <<'PATHS'
crates/bot/src/main.rs|bot
crates/api/src/web/api.rs|api
crates/api/tests/startup.rs|
crates/runtime/src/health.rs|bot api
src/db.rs|bot api webui
Cargo.lock|bot api
frontend/style.css|webui
Dockerfile.api|api
docs/INSTALL.md|
PATHS

echo 'publish-image-test: ok'
