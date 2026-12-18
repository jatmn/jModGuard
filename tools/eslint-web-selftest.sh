#!/bin/sh
# Prove host ESLint accepts the existing browser scripts and rejects an
# undefined name with the no-undef rule. Install first:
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

# Exit 1 is a reported rule error. Exit 0 means the name was allowed.
# Any other status is an ESLint failure, not proof that the rule ran.
probe_status=0
probe_out="$(printf '%s\n' 'void notDeclared;' \
    | bun lint -c "$CONFIG" --stdin --stdin-filename frontend/eslint-selftest-probe.js 2>&1)" || probe_status=$?
if [ "$probe_status" -ne 1 ] || ! printf '%s\n' "$probe_out" | grep -q 'no-undef'; then
    echo "FAIL: ESLint did not reject an undefined name (exit ${probe_status})" >&2
    printf '%s\n' "$probe_out" >&2
    exit 1
fi
echo "PASS: ESLint rejects an undefined name (frontend pattern)"

if ! printf '%s\n' 'const ready = true;' 'void ready;' \
    | bun lint -c "$CONFIG" --stdin --stdin-filename frontend/eslint-selftest-ok.js
then
    echo "FAIL: ESLint rejected an ordinary browser script" >&2
    exit 1
fi
echo "PASS: ESLint accepts an ordinary browser script"

# #1190: a deletion reference containing 401 was treated as a lost session.
auth_probe_status=0
auth_probe_out="$(printf '%s\n' \
    'function isUnauthenticated(err) {' \
    '  const msg = String(err && err.message);' \
    '  return err.status === 401 || msg === "session expired" || msg.includes("401");' \
    '}' \
    'void isUnauthenticated;' \
    | bun lint -c "$CONFIG" --stdin --stdin-filename frontend/eslint-auth-401-probe.js 2>&1)" || auth_probe_status=$?
if [ "$auth_probe_status" -ne 1 ] || ! printf '%s\n' "$auth_probe_out" | grep -q 'no-auth-status-substring'; then
    echo "FAIL: ESLint did not reject a message search for 401 (exit ${auth_probe_status})" >&2
    printf '%s\n' "$auth_probe_out" >&2
    exit 1
fi
if ! printf '%s\n' "$auth_probe_out" | grep -q 'err.status === 401'; then
    echo "FAIL: 401 search error does not name err.status === 401" >&2
    printf '%s\n' "$auth_probe_out" >&2
    exit 1
fi
echo "PASS: ESLint rejects a message search for 401"

# #1322-#1328 removed function tabDashboard, tabRules, tabCommands, and the other tab screens from app.js.
tab_probe_status=0
tab_probe_out="$(printf '%s\n' \
    'function tabCommands() { return null; }' \
    'const tabRules = () => null;' \
    'void tabCommands; void tabRules;' \
    | bun lint -c "$CONFIG" --stdin --stdin-filename frontend/app.js 2>&1)" || tab_probe_status=$?
if [ "$tab_probe_status" -ne 1 ] || ! printf '%s\n' "$tab_probe_out" | grep -q 'no-app-tab'; then
    echo "FAIL: ESLint did not reject a tab screen in frontend/app.js (exit ${tab_probe_status})" >&2
    printf '%s\n' "$tab_probe_out" >&2
    exit 1
fi
if ! printf '%s\n' "$tab_probe_out" | grep -q 'frontend/\*-ui.js'; then
    echo "FAIL: tab screen error does not name frontend/*-ui.js" >&2
    printf '%s\n' "$tab_probe_out" >&2
    exit 1
fi
tab_hits="$(printf '%s\n' "$tab_probe_out" | grep -c 'no-app-tab' || true)"
if [ "$tab_hits" -ne 2 ]; then
    echo "FAIL: expected 2 tab screen errors, got ${tab_hits}" >&2
    printf '%s\n' "$tab_probe_out" >&2
    exit 1
fi
for tab_name in tabCommands tabRules; do
    name_hits="$(printf '%s\n' "$tab_probe_out" | grep -c "$tab_name" || true)"
    if [ "$name_hits" -ne 1 ]; then
        echo "FAIL: expected one diagnostic for ${tab_name}, got ${name_hits}" >&2
        printf '%s\n' "$tab_probe_out" >&2
        exit 1
    fi
done
assign_probe_status=0
assign_probe_out="$(printf '%s\n' \
    'let tabAudit;' \
    'tabAudit = () => null;' \
    'void tabAudit;' \
    | bun lint -c "$CONFIG" --stdin --stdin-filename frontend/app.js 2>&1)" || assign_probe_status=$?
if [ "$assign_probe_status" -ne 1 ] || ! printf '%s\n' "$assign_probe_out" | grep -q 'tabAudit'; then
    echo "FAIL: ESLint did not reject a later tab screen assignment in frontend/app.js (exit ${assign_probe_status})" >&2
    printf '%s\n' "$assign_probe_out" >&2
    exit 1
fi
if ! printf '%s\n' \
    'function tabAllowed(tab) { return Boolean(tab); }' \
    'function tabNeedsGuildConfig() { return false; }' \
    'void tabAllowed; void tabNeedsGuildConfig;' \
    | bun lint -c "$CONFIG" --stdin --stdin-filename frontend/app.js
then
    echo "FAIL: ESLint rejected tabAllowed or tabNeedsGuildConfig in frontend/app.js" >&2
    exit 1
fi
if ! printf '%s\n' \
    'function tabCommands() { return null; }' \
    'void tabCommands;' \
    | bun lint -c "$CONFIG" --stdin --stdin-filename frontend/commands-ui.js
then
    echo "FAIL: ESLint rejected tabCommands outside frontend/app.js" >&2
    exit 1
fi
echo "PASS: ESLint rejects tab screens in frontend/app.js"

# #1315, #1318, #1321, #1326, and #1328 copied this probe into each extracted UI module.
api_error_probe_status=0
api_error_probe_out="$(printf '%s\n' \
    'function errorCodeOf(error) {' \
    '  return error && typeof error === "object" && "code" in error && typeof error.code === "string" ? error.code : null;' \
    '}' \
    'function errorStatusOf(error) {' \
    '  return error && typeof error === "object" && "status" in error && typeof error.status === "number" ? error.status : null;' \
    '}' \
    'function retryAfterMsOf(error) {' \
    '  return error && typeof error === "object" && "retryAfterMs" in error && typeof error.retryAfterMs === "number" ? error.retryAfterMs : 0;' \
    '}' \
    'function messageOf(e) {' \
    '  return e && typeof e === "object" && "message" in e && e.message ? String(e.message) : String(e);' \
    '}' \
    'function resultMessage(result) {' \
    '  return result.error && typeof result.error === "object" && "message" in result.error ? result.error.message : "";' \
    '}' \
    'void errorCodeOf; void errorStatusOf; void retryAfterMsOf; void messageOf; void resultMessage;' \
    | bun lint -c "$CONFIG" --stdin --stdin-filename frontend/members-ui.js 2>&1)" || api_error_probe_status=$?
if [ "$api_error_probe_status" -ne 1 ] || ! printf '%s\n' "$api_error_probe_out" | grep -q 'no-ad-hoc-api-error'; then
    echo "FAIL: ESLint did not reject an ad hoc API error probe (exit ${api_error_probe_status})" >&2
    printf '%s\n' "$api_error_probe_out" >&2
    exit 1
fi
for pair in \
    'code apiErrorCode' \
    'status apiErrorStatus' \
    'retryAfterMs apiErrorRetryAfterMs' \
    'message apiErrorMessage'
do
    field="${pair%% *}"
    reader="${pair#* }"
    if ! printf '%s\n' "$api_error_probe_out" | grep -q "Read ${field} with ${reader}"; then
        echo "FAIL: API error probe for ${field} does not name ${reader}" >&2
        printf '%s\n' "$api_error_probe_out" >&2
        exit 1
    fi
done
if ! printf '%s\n' \
    'function readCode(data) {' \
    '  const code = data && typeof data === "object" && "code" in data ? data.code : undefined;' \
    '  return code;' \
    '}' \
    'void readCode;' \
    | bun lint -c "$CONFIG" --stdin --stdin-filename frontend/app.js
then
    echo "FAIL: ESLint rejected a response-body code probe" >&2
    exit 1
fi
echo "PASS: ESLint rejects ad hoc API error field probes"

regex_probe_status=0
regex_probe_out="$(printf '%s\n' \
    'function isUnauthenticated(err) {' \
    '  const msg = String(err && err.message);' \
    '  return msg.search(/401/) >= 0 || Boolean(msg.match(/AB401CDE/)) || msg.search(new RegExp("401")) >= 0 || msg.search(new RegExp(401)) >= 0;' \
    '}' \
    'void isUnauthenticated;' \
    | bun lint -c "$CONFIG" --stdin --stdin-filename frontend/eslint-auth-401-regex.js 2>&1)" || regex_probe_status=$?
if [ "$regex_probe_status" -ne 1 ] || ! printf '%s\n' "$regex_probe_out" | grep -q 'no-auth-status-substring'; then
    echo "FAIL: ESLint did not reject a regex search for 401 (exit ${regex_probe_status})" >&2
    printf '%s\n' "$regex_probe_out" >&2
    exit 1
fi
regex_hits="$(printf '%s\n' "$regex_probe_out" | grep -c 'no-auth-status-substring' || true)"
if [ "$regex_hits" -ne 4 ]; then
    echo "FAIL: ESLint reported ${regex_hits} regex 401 searches, expected 4" >&2
    printf '%s\n' "$regex_probe_out" >&2
    exit 1
fi
echo "PASS: ESLint rejects a regex search for 401"

if ! printf '%s\n' \
    'function sawStatus(recentStatuses) {' \
    '  return recentStatuses.includes(401) || recentStatuses.indexOf(401) >= 0;' \
    '}' \
    'void sawStatus;' \
    | bun lint -c "$CONFIG" --stdin --stdin-filename frontend/eslint-auth-401-status-list.js
then
    echo "FAIL: ESLint rejected a numeric status lookup" >&2
    exit 1
fi
echo "PASS: ESLint accepts a numeric status lookup"

string_number_status=0
string_number_out="$(printf '%s\n' \
    'function isUnauthenticated(err) {' \
    '  const msg = String(err && err.message);' \
    '  return msg.includes(401) || msg.indexOf(401) >= 0 || err.message.includes(401);' \
    '}' \
    'void isUnauthenticated;' \
    | bun lint -c "$CONFIG" --stdin --stdin-filename frontend/eslint-auth-401-string-number.js 2>&1)" || string_number_status=$?
if [ "$string_number_status" -ne 1 ] || ! printf '%s\n' "$string_number_out" | grep -q 'no-auth-status-substring'; then
    echo "FAIL: ESLint did not reject a numeric search of message text (exit ${string_number_status})" >&2
    printf '%s\n' "$string_number_out" >&2
    exit 1
fi
string_number_hits="$(printf '%s\n' "$string_number_out" | grep -c 'no-auth-status-substring' || true)"
if [ "$string_number_hits" -ne 3 ]; then
    echo "FAIL: ESLint reported ${string_number_hits} numeric message searches, expected 3" >&2
    printf '%s\n' "$string_number_out" >&2
    exit 1
fi
echo "PASS: ESLint rejects a numeric search of message text"

if ! printf '%s\n' \
    'function sawStatus(err) {' \
    '  const values = [200, 401];' \
    '  { const values = String(err.message); void values; }' \
    '  return values.includes(401);' \
    '}' \
    'function sawCallback(lists) {' \
    '  const values = String(lists);' \
    '  void values;' \
    '  return lists.some(values => values.includes(401));' \
    '}' \
    'function sawAlias(statuses) {' \
    '  const cached = statuses;' \
    '  statuses = cached;' \
    '  return statuses.includes(401);' \
    '}' \
    'void sawStatus; void sawCallback; void sawAlias;' \
    | bun lint -c "$CONFIG" --stdin --stdin-filename frontend/eslint-auth-401-status-scopes.js
then
    echo "FAIL: ESLint rejected a scoped numeric status lookup" >&2
    exit 1
fi
echo "PASS: ESLint keeps numeric status lookups across blocks, callbacks, and aliases"

scope_string_status=0
scope_string_out="$(printf '%s\n' \
    'function isUnauthenticated(err) {' \
    '  const values = [200, 401];' \
    '  { const values = String(err.message); return values.includes(401); }' \
    '}' \
    'void isUnauthenticated;' \
    | bun lint -c "$CONFIG" --stdin --stdin-filename frontend/eslint-auth-401-block-string.js 2>&1)" || scope_string_status=$?
if [ "$scope_string_status" -ne 1 ] || ! printf '%s\n' "$scope_string_out" | grep -q 'no-auth-status-substring'; then
    echo "FAIL: ESLint did not reject a block-local message search (exit ${scope_string_status})" >&2
    printf '%s\n' "$scope_string_out" >&2
    exit 1
fi
echo "PASS: ESLint rejects a block-local numeric message search"

deferred_message_status=0
deferred_message_out="$(printf '%s\n' \
    'function isUnauthenticated(err) {' \
    '  let message = String(err && err.message);' \
    '  queueMicrotask(() => { message = null; });' \
    '  return message.includes(401);' \
    '}' \
    'void isUnauthenticated;' \
    | bun lint -c "$CONFIG" --stdin --stdin-filename frontend/eslint-auth-401-deferred-message.js 2>&1)" || deferred_message_status=$?
if [ "$deferred_message_status" -ne 1 ] || ! printf '%s\n' "$deferred_message_out" | grep -q 'no-auth-status-substring'; then
    echo "FAIL: ESLint did not reject a sync message search after a deferred callback (exit ${deferred_message_status})" >&2
    printf '%s\n' "$deferred_message_out" >&2
    exit 1
fi
echo "PASS: ESLint still flags a sync message search after a deferred callback"

if ! printf '%s\n' \
    'function sawStatus(statuses) {' \
    '  queueMicrotask(() => { statuses = String(statuses); });' \
    '  return statuses.includes(401);' \
    '}' \
    'void sawStatus;' \
    | bun lint -c "$CONFIG" --stdin --stdin-filename frontend/eslint-auth-401-deferred-status.js
then
    echo "FAIL: ESLint rejected a sync status lookup before a deferred callback formats it" >&2
    exit 1
fi
echo "PASS: ESLint keeps a sync status lookup before a deferred callback"

callback_write_status=0
callback_write_out="$(printf '%s\n' \
    'function sawInCallback() {' \
    '  let message;' \
    '  [new Error("Deletion request AB401CDE")].some(err => { message = String(err.message); return message.includes(401); });' \
    '}' \
    'void sawInCallback;' \
    | bun lint -c "$CONFIG" --stdin --stdin-filename frontend/eslint-auth-401-callback-write.js 2>&1)" || callback_write_status=$?
if [ "$callback_write_status" -ne 1 ] || ! printf '%s\n' "$callback_write_out" | grep -q 'no-auth-status-substring'; then
    echo "FAIL: ESLint did not reject a message search after assignment in the same callback (exit ${callback_write_status})" >&2
    printf '%s\n' "$callback_write_out" >&2
    exit 1
fi
echo "PASS: ESLint rejects a message search after assignment in the same callback"

if ! printf '%s\n' \
    'function isUnauthenticated(err) {' \
    '  const msg = String(err && err.message);' \
    '  return err.status === 401 || err.code === "auth_lost" || msg === "session expired";' \
    '}' \
    'void isUnauthenticated;' \
    | bun lint -c "$CONFIG" --stdin --stdin-filename frontend/eslint-auth-401-ok.js
then
    echo "FAIL: ESLint rejected an HTTP status comparison" >&2
    exit 1
fi
echo "PASS: ESLint accepts err.status === 401"

regex_method_status=0
regex_method_out="$(printf '%s\n' \
    'function isUnauthenticated(err) {' \
    '  return /401/.test(err.message) || (() => { const re = /401/; return re.exec(err.message) !== null; })();' \
    '}' \
    'void isUnauthenticated;' \
    | bun lint -c "$CONFIG" --stdin --stdin-filename frontend/eslint-auth-401-regex-methods.js 2>&1)" || regex_method_status=$?
if [ "$regex_method_status" -ne 1 ] || ! printf '%s\n' "$regex_method_out" | grep -q 'no-auth-status-substring'; then
    echo "FAIL: ESLint did not reject regex test/exec on message text (exit ${regex_method_status})" >&2
    printf '%s\n' "$regex_method_out" >&2
    exit 1
fi
regex_method_hits="$(printf '%s\n' "$regex_method_out" | grep -c 'no-auth-status-substring' || true)"
if [ "$regex_method_hits" -lt 2 ]; then
    echo "FAIL: ESLint reported ${regex_method_hits} regex method hits, expected at least 2" >&2
    printf '%s\n' "$regex_method_out" >&2
    exit 1
fi
echo "PASS: ESLint rejects regex test and exec on message text"

to_string_status=0
to_string_out="$(printf '%s\n' \
    'function isUnauthenticated(err) {' \
    '  return err.toString().includes(401);' \
    '}' \
    'void isUnauthenticated;' \
    | bun lint -c "$CONFIG" --stdin --stdin-filename frontend/eslint-auth-401-to-string.js 2>&1)" || to_string_status=$?
if [ "$to_string_status" -ne 1 ] || ! printf '%s\n' "$to_string_out" | grep -q 'no-auth-status-substring'; then
    echo "FAIL: ESLint did not reject toString().includes(401) (exit ${to_string_status})" >&2
    printf '%s\n' "$to_string_out" >&2
    exit 1
fi
echo "PASS: ESLint rejects a 401 search on err.toString()"

if ! printf '%s\n' \
    'const needle = 401;' \
    'function search(err, needle) {' \
    '  void needle;' \
    '  return err.message.includes(needle);' \
    '}' \
    'void needle; void search;' \
    | bun lint -c "$CONFIG" --stdin --stdin-filename frontend/eslint-auth-401-needle-param.js
then
    echo "FAIL: ESLint rejected a parameter needle unrelated to 401" >&2
    exit 1
fi
echo "PASS: ESLint does not inherit an outer 401 needle into an inner parameter"

compound_needle_status=0
compound_needle_out="$(printf '%s\n' \
    'function sawStatus() {' \
    '  let needle = 401;' \
    '  needle += 3;' \
    '  return String(needle).includes(needle);' \
    '}' \
    'void sawStatus;' \
    | bun lint -c "$CONFIG" --stdin --stdin-filename frontend/eslint-auth-401-needle-plus.js 2>&1)" || compound_needle_status=$?
if [ "$compound_needle_status" -ne 0 ] || printf '%s\n' "$compound_needle_out" | grep -q 'no-auth-status-substring'; then
    echo "FAIL: ESLint should not treat compound-updated needle as 401 (exit ${compound_needle_status})" >&2
    printf '%s\n' "$compound_needle_out" >&2
    exit 1
fi
echo "PASS: ESLint drops a 401 needle after compound assignment"

if ! printf '%s\n' \
    'function sawStatus(err) {' \
    '  let values = String(err.message);' \
    '  if (!values) return false;' \
    '  values = [200, 401];' \
    '  return values.includes(401);' \
    '}' \
    'void sawStatus;' \
    | bun lint -c "$CONFIG" --stdin --stdin-filename frontend/eslint-auth-401-array-reassign.js
then
    echo "FAIL: ESLint rejected a numeric lookup after an array reassignment" >&2
    exit 1
fi
echo "PASS: ESLint keeps status lookup after a definite array reassignment"

if ! printf '%s\n' \
    'function sawStatus(statuses) {' \
    '  window.setTimeout(() => { statuses = String(statuses); }, 0);' \
    '  return statuses.includes(401);' \
    '}' \
    'function sawPromise(statuses) {' \
    '  Promise.resolve().catch(() => { statuses = String(statuses); });' \
    '  return statuses.includes(401);' \
    '}' \
    'void sawStatus; void sawPromise;' \
    | bun lint -c "$CONFIG" --stdin --stdin-filename frontend/eslint-auth-401-deferred-window.js
then
    echo "FAIL: ESLint rejected sync status lookups after window.setTimeout or promise.catch" >&2
    exit 1
fi
echo "PASS: ESLint keeps sync status lookups with deferred window or catch callbacks"

deferred_then_status=0
deferred_then_out="$(printf '%s\n' \
    'function isUnauthenticated(err) {' \
    '  let message = "";' \
    '  return Promise.resolve().then(() => { message = String(err.message); return message.includes(401); });' \
    '}' \
    'void isUnauthenticated;' \
    | bun lint -c "$CONFIG" --stdin --stdin-filename frontend/eslint-auth-401-deferred-then-message.js 2>&1)" || deferred_then_status=$?
if [ "$deferred_then_status" -ne 1 ] || ! printf '%s\n' "$deferred_then_out" | grep -q 'no-auth-status-substring'; then
    echo "FAIL: ESLint did not reject a message search inside a deferred then callback (exit ${deferred_then_status})" >&2
    printf '%s\n' "$deferred_then_out" >&2
    exit 1
fi
echo "PASS: ESLint rejects a message search inside a deferred then callback"

conditional_needle_status=0
conditional_needle_out="$(printf '%s\n' \
    'function isUnauthenticated(err, useOtherCode) {' \
    '  let needle = 401;' \
    '  if (useOtherCode) needle = 404;' \
    '  return err.message.includes(needle);' \
    '}' \
    'void isUnauthenticated;' \
    | bun lint -c "$CONFIG" --stdin --stdin-filename frontend/eslint-auth-401-conditional-needle.js 2>&1)" || conditional_needle_status=$?
if [ "$conditional_needle_status" -ne 1 ] || ! printf '%s\n' "$conditional_needle_out" | grep -q 'no-auth-status-substring'; then
    echo "FAIL: ESLint did not reject includes(needle) when one branch still holds 401 (exit ${conditional_needle_status})" >&2
    printf '%s\n' "$conditional_needle_out" >&2
    exit 1
fi
echo "PASS: ESLint rejects message search with a conditionally updated 401 needle"

if printf '%s\n' \
    'function isUnauthenticated(err, use404) {' \
    '  let needle = 401;' \
    '  if (use404) {' \
    '    needle = 404;' \
    '    return err.message.includes(needle);' \
    '  }' \
    '  return false;' \
    '}' \
    'void isUnauthenticated;' \
    | bun lint -c "$CONFIG" --stdin --stdin-filename frontend/eslint-auth-401-definite-404-branch.js 2>&1 \
    | grep -q 'no-auth-status-substring'
then
    echo "FAIL: ESLint rejected a message search that can only see 404" >&2
    exit 1
fi
echo "PASS: ESLint accepts a message search after a definite 404 assignment in the same branch"

deferred_branch_message_status=0
deferred_branch_message_out="$(printf '%s\n' \
    'function isUnauthenticated(err, hasResponse) {' \
    '  let message = "";' \
    '  return Promise.resolve().then(() => {' \
    '    if (hasResponse) message = err.responseText;' \
    '    else message = err.message;' \
    '    return message.includes(401);' \
    '  });' \
    '}' \
    'void isUnauthenticated;' \
    | bun lint -c "$CONFIG" --stdin --stdin-filename frontend/eslint-auth-401-deferred-branch-message.js 2>&1)" || deferred_branch_message_status=$?
if [ "$deferred_branch_message_status" -ne 1 ] || ! printf '%s\n' "$deferred_branch_message_out" | grep -q 'no-auth-status-substring'; then
    echo "FAIL: ESLint did not reject message search after nested branches in deferred callback (exit ${deferred_branch_message_status})" >&2
    printf '%s\n' "$deferred_branch_message_out" >&2
    exit 1
fi
echo "PASS: ESLint rejects message search after nested branches in a deferred callback"

nullish_message_status=0
nullish_message_out="$(printf '%s\n' \
    'function isUnauthenticated(err) {' \
    '  return (err?.message ?? err?.responseText)?.includes(401);' \
    '}' \
    'void isUnauthenticated;' \
    | bun lint -c "$CONFIG" --stdin --stdin-filename frontend/eslint-auth-401-nullish-message.js 2>&1)" || nullish_message_status=$?
if [ "$nullish_message_status" -ne 1 ] || ! printf '%s\n' "$nullish_message_out" | grep -q 'no-auth-status-substring'; then
    echo "FAIL: ESLint did not reject nullish-coalesced message search (exit ${nullish_message_status})" >&2
    printf '%s\n' "$nullish_message_out" >&2
    exit 1
fi
echo "PASS: ESLint rejects nullish-coalesced message text searches"

branch_message_status=0
branch_message_out="$(printf '%s\n' \
    'function isUnauthenticated(err) {' \
    '  let message;' \
    '  if (err) { message = err.message; return message.includes(401); }' \
    '  return false;' \
    '}' \
    'function caughtMessage(run) {' \
    '  try { run(); } catch ({ message }) { return message.includes(401); }' \
    '  return false;' \
    '}' \
    'function objectDefault(err) {' \
    '  const { detail = err.message } = err;' \
    '  return detail.includes(401);' \
    '}' \
    'function arrayDefault(err, args) {' \
    '  const [detail = err.message] = args;' \
    '  return detail.includes(401);' \
    '}' \
    'function laterCallback(err) {' \
    '  const { message, check } = { message: err.message, check: () => message.includes(401) };' \
    '  void message;' \
    '  return check();' \
    '}' \
    'void isUnauthenticated; void caughtMessage; void objectDefault; void arrayDefault; void laterCallback;' \
    | bun lint -c "$CONFIG" --stdin --stdin-filename frontend/eslint-auth-401-branch-message.js 2>&1)" || branch_message_status=$?
branch_message_hits="$(printf '%s\n' "$branch_message_out" | grep -c 'no-auth-status-substring' || true)"
if [ "$branch_message_status" -ne 1 ] || [ "$branch_message_hits" -ne 5 ]; then
    echo "FAIL: ESLint reported ${branch_message_hits} message searches after an if-branch assignment, a destructured catch, a destructured default, or a callback defined in a destructuring source, expected 5 (exit ${branch_message_status})" >&2
    printf '%s\n' "$branch_message_out" >&2
    exit 1
fi
echo "PASS: ESLint rejects a message search after an if-branch assignment, a destructured catch, a destructured default, or in a callback defined in the destructuring source"

branch_needle_status=0
branch_needle_out="$(printf '%s\n' \
    'function eitherArm(err, use401) {' \
    '  let needle;' \
    '  if (use401) needle = 401; else needle = 404;' \
    '  return err.message.includes(needle);' \
    '}' \
    'function oneArm(err, use401) {' \
    '  let needle = 404;' \
    '  if (use401) needle = 401;' \
    '  return err.message.includes(needle);' \
    '}' \
    'const shadowed = 404;' \
    'function blockLocal(err) {' \
    '  { const shadowed = 401; return err.message.includes(shadowed); }' \
    '}' \
    'function readInCatch(err, parse) {' \
    '  let needle = 404;' \
    '  try { needle = 401; return parse(err); } catch { return err.message.includes(needle); }' \
    '}' \
    'function breakBeforeReturn(err, items) {' \
    '  let needle = 404;' \
    '  for (const item of items) { needle = 401; if (item) break; return false; }' \
    '  return err.message.includes(needle);' \
    '}' \
    'void eitherArm; void oneArm; void shadowed; void blockLocal; void readInCatch; void breakBeforeReturn;' \
    | bun lint -c "$CONFIG" --stdin --stdin-filename frontend/eslint-auth-401-branch-needle.js 2>&1)" || branch_needle_status=$?
branch_needle_hits="$(printf '%s\n' "$branch_needle_out" | grep -c 'no-auth-status-substring' || true)"
if [ "$branch_needle_status" -ne 1 ] || [ "$branch_needle_hits" -ne 5 ]; then
    echo "FAIL: ESLint reported ${branch_needle_hits} 401 needles after branches, in a shadowing block, in a catch, or after a break, expected 5 (exit ${branch_needle_status})" >&2
    printf '%s\n' "$branch_needle_out" >&2
    exit 1
fi
echo "PASS: ESLint rejects a 401 needle that reaches a search from either branch, a shadowing block, a catch, or a break"

if ! printf '%s\n' \
    'function bothArms(err, useA) {' \
    '  let needle = 401;' \
    '  void needle;' \
    '  if (useA) needle = 404; else needle = 405;' \
    '  return err.message.includes(needle);' \
    '}' \
    'const shadowed = 401;' \
    'function blockLocal(err) {' \
    '  { const shadowed = 404; return err.message.includes(shadowed); }' \
    '}' \
    'function earlyReturn(err, structured) {' \
    '  let needle = 404;' \
    '  let values = [200, 401];' \
    '  if (structured) { needle = 401; values = err.message; return err.status === needle || values === ""; }' \
    '  return err.message.includes(needle) || values.includes(401);' \
    '}' \
    'function enclosingDefault(data) {' \
    '  let result = { statuses: [404] };' \
    '  ({ payload: { statuses: result } = result } = data);' \
    '  return result.includes(401);' \
    '}' \
    'function lookupInSource(err, statuses) {' \
    '  ({ statuses = err.message } = { statuses: statuses.includes(401) ? [401] : [] });' \
    '  return statuses;' \
    '}' \
    'function lookupInSourceCall(err) {' \
    '  let message = [401];' \
    '  ({ message } = (() => message.includes(401) ? err : {})());' \
    '  return message;' \
    '}' \
    'function lookupInSourceCallback(err, list) {' \
    '  let message = [401];' \
    '  ({ message } = { message: list.some(() => message.includes(401)) ? err.message : "" });' \
    '  return message;' \
    '}' \
    'void bothArms; void shadowed; void blockLocal; void earlyReturn; void enclosingDefault; void lookupInSource;' \
    'void lookupInSourceCall; void lookupInSourceCallback;' \
    | bun lint -c "$CONFIG" --stdin --stdin-filename frontend/eslint-auth-401-branch-overwrite.js
then
    echo "FAIL: ESLint rejected (or crashed on) a search whose 401 value is overwritten, shadowed, set only on a returning branch, or read in a destructuring source" >&2
    exit 1
fi
echo "PASS: ESLint accepts a search whose 401 value is overwritten, shadowed, set only on a returning branch, or read in a destructuring source"

html_sink_status=0
html_sink_out="$(printf '%s\n' \
    'function unsafeRender(el, raw) {' \
    '  el.innerHTML = raw;' \
    '  el.outerHTML = raw;' \
    '  el.insertAdjacentHTML("beforeend", raw);' \
    '  el["innerHTML"] = raw;' \
    '  el[`outerHTML`] = raw;' \
    '  return [' \
    '    { dangerouslySetInnerHTML: { __html: raw } },' \
    '    { "dangerouslySetInnerHTML": { __html: raw } },' \
    '    { ["dangerouslySetInnerHTML"]: { __html: raw } },' \
    '    { [`dangerouslySetInnerHTML`]: { __html: raw } },' \
    '  ];' \
    '}' \
    'void unsafeRender;' \
    | bun lint -c "$CONFIG" --stdin --stdin-filename frontend/eslint-html-sink-probe.js 2>&1)" || html_sink_status=$?
html_sink_hits="$(printf '%s\n' "$html_sink_out" | grep -cE 'no-restricted-(properties|syntax)' || true)"
if [ "$html_sink_status" -ne 1 ] || [ "$html_sink_hits" -ne 9 ]; then
    echo "FAIL: ESLint reported ${html_sink_hits} HTML sink violations, expected 9 (exit ${html_sink_status})" >&2
    printf '%s\n' "$html_sink_out" >&2
    exit 1
fi
echo "PASS: ESLint rejects direct, bracket, quoted, computed, and template raw HTML sinks"

unused_probe_status=0
unused_probe_out="$(printf '%s\n' \
    'function leadingUnused(unusedFirst, usedSecond) {' \
    '  try { return usedSecond; } catch (unusedErr) { return 0; }' \
    '}' \
    'void leadingUnused;' \
    | bun lint -c "$CONFIG" --stdin --stdin-filename frontend/eslint-unused-probe.js 2>&1)" || unused_probe_status=$?
unused_probe_hits="$(printf '%s\n' "$unused_probe_out" | grep -c 'no-unused-vars' || true)"
if [ "$unused_probe_status" -ne 1 ] || [ "$unused_probe_hits" -ne 2 ]; then
    echo "FAIL: ESLint reported ${unused_probe_hits} unused-var violations for leading arg + catch binding, expected 2 (exit ${unused_probe_status})" >&2
    printf '%s\n' "$unused_probe_out" >&2
    exit 1
fi
echo "PASS: ESLint rejects unused leading parameters and unused catch bindings unless underscore-prefixed"

echo "ESLint web self-test: PASS"
