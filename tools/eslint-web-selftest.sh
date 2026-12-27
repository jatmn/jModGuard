#!/bin/sh
# Lint the existing browser scripts, then prove each browser rule rejects a
# violation and accepts the normal form. Install first:
#   bun install --cwd tools/eslint --frozen-lockfile --ignore-scripts

set -eu

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
CONFIG="$REPO_ROOT/tools/eslint/eslint.config.js"

if ! bash "$REPO_ROOT/scripts/require-host-eslint-node.sh"; then
    echo "FAIL: host ESLint requires a supported Node.js and Bun (see require-host-eslint-node.sh)" >&2
    exit 1
fi
if [ ! -d "$REPO_ROOT/tools/eslint/node_modules/eslint" ]; then
    echo "FAIL: ESLint is not installed. Run: bun install --cwd tools/eslint --frozen-lockfile --ignore-scripts" >&2
    exit 1
fi
if [ -e "$REPO_ROOT/frontend/package.json" ] || [ -d "$REPO_ROOT/frontend/node_modules" ]; then
    echo "FAIL: host package files must not live in frontend/ (that tree is packaged and embedded)" >&2
    exit 1
fi

cd "$REPO_ROOT"
bun lint -c "$CONFIG" frontend scripts/check-test-flakes.mjs scripts/check-test-flakes.test.mjs scripts/ci-workflow-test.mjs scripts/frontend-test-assert.mjs scripts/package-webui.mjs scripts/pullfrog-command-check.mjs scripts/pullfrog-command-check.test.mjs tools/webui/build.mjs tools/eslint/*.js
echo "PASS: browser and host tooling JavaScript matches the ESLint rules"

# Bun also prints GitHub annotations for each diagnostic in Actions. Keep
# them on the real lint above, then count only the text in failing fixtures.
unset GITHUB_ACTIONS

# Lint standard input as the named file.
# Exit 1 is a reported rule error. Exit 0 means the code was allowed.
# Any other status is an ESLint failure, not proof that the rule ran.
rejects() {
    rule="$1" expected="$2" file="$3" status=0
    out="$(bun lint -c "$CONFIG" --stdin --stdin-filename "$file" 2>&1)" || status=$?
    hits="$(printf '%s\n' "$out" | grep -cE "$rule" || true)"
    if [ "$status" -ne 1 ] || [ "$hits" -ne "$expected" ]; then
        echo "FAIL: ESLint reported ${hits} ${rule} errors in ${file}, expected ${expected} (exit ${status})" >&2
        printf '%s\n' "$out" >&2
        exit 1
    fi
    echo "PASS: ESLint rejects ${rule}"
}

accepts() {
    if ! bun lint -c "$CONFIG" --stdin --stdin-filename "$1"; then
        echo "FAIL: ESLint rejected ordinary code in $1" >&2
        exit 1
    fi
    echo "PASS: ESLint accepts ordinary code in $1"
}

rejects no-undef 1 frontend/probe.js <<'JS'
void notDeclared;
JS

# #1190: a deletion reference containing 401 was treated as a lost session.
rejects no-auth-status-substring 3 frontend/probe.js <<'JS'
function isUnauthenticated(err) {
  const msg = String(err && err.message);
  return msg.includes("401") ||
    msg.includes(401) ||
    msg.search(/401/) >= 0;
}
void isUnauthenticated;
JS

# #1322-#1328 moved the tab screens out of app.js.
rejects no-app-tab 2 frontend/app.js <<'JS'
function tabCommands() { return null; }
const tabRules = () => null;
void tabCommands; void tabRules;
JS

# #1345 replaced copies of these probes with the api-client readers.
rejects no-ad-hoc-api-error 1 frontend/probe.js <<'JS'
function errorCodeOf(error) {
  return error && typeof error === "object" && "code" in error && typeof error.code === "string" ? error.code : null;
}
void errorCodeOf;
JS

rejects 'no-restricted-(properties|syntax)' 9 frontend/probe.js <<'JS'
function unsafeRender(el, raw) {
  el.innerHTML = raw;
  el.outerHTML = raw;
  el.insertAdjacentHTML("beforeend", raw);
  el["innerHTML"] = raw;
  el[`outerHTML`] = raw;
  return [
    { dangerouslySetInnerHTML: { __html: raw } },
    { "dangerouslySetInnerHTML": { __html: raw } },
    { ["dangerouslySetInnerHTML"]: { __html: raw } },
    { [`dangerouslySetInnerHTML`]: { __html: raw } },
  ];
}
void unsafeRender;
JS

accepts frontend/app.js <<'JS'
function isUnauthenticated(err, statuses) {
  return err.status === 401 || statuses.includes(401) || err.message === "session expired";
}
function tabAllowed(tab) { return Boolean(tab); }
function readCode(data) {
  return data && typeof data === "object" && "code" in data ? data.code : undefined;
}
function render(el, text) { el.textContent = text; }
void isUnauthenticated; void tabAllowed; void readCode; void render;
JS

accepts frontend/commands-ui.js <<'JS'
function tabCommands() { return null; }
void tabCommands;
JS

echo "ESLint web self-test: PASS"
