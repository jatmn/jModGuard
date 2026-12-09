#!/bin/sh
# Prove host ESLint accepts the existing browser scripts and rejects an
# undefined name with the no-undef rule. Install first:
#   npm ci --ignore-scripts --prefix tools/eslint

set -eu

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
ESLINT="$REPO_ROOT/tools/eslint/node_modules/.bin/eslint"
CONFIG="$REPO_ROOT/tools/eslint/eslint.config.js"

if ! bash "$REPO_ROOT/scripts/require-host-eslint-node.sh"; then
    echo "FAIL: host ESLint requires a supported Node.js and npm (see require-host-eslint-node.sh)" >&2
    exit 1
fi
if [ ! -x "$ESLINT" ]; then
    echo "FAIL: ESLint is not installed. Run: npm ci --ignore-scripts --prefix tools/eslint" >&2
    exit 1
fi
if [ -e "$REPO_ROOT/frontend/package.json" ] || [ -d "$REPO_ROOT/frontend/node_modules" ]; then
    echo "FAIL: host npm files must not live in frontend/ (that tree is packaged and embedded)" >&2
    exit 1
fi

cd "$REPO_ROOT"
"$ESLINT" -c "$CONFIG" frontend
echo "PASS: browser JavaScript matches the ESLint rules"

# Exit 1 is a reported rule error. Exit 0 means the name was allowed.
# Any other status is an ESLint failure, not proof that the rule ran.
probe_status=0
probe_out="$(printf '%s\n' 'void notDeclared;' \
    | "$ESLINT" -c "$CONFIG" --stdin --stdin-filename frontend/eslint-selftest-probe.js 2>&1)" || probe_status=$?
if [ "$probe_status" -ne 1 ] || ! printf '%s\n' "$probe_out" | grep -q 'no-undef'; then
    echo "FAIL: ESLint did not reject an undefined name (exit ${probe_status})" >&2
    printf '%s\n' "$probe_out" >&2
    exit 1
fi
echo "PASS: ESLint rejects an undefined name (frontend pattern)"

if ! printf '%s\n' 'const ready = true;' 'void ready;' \
    | "$ESLINT" -c "$CONFIG" --stdin --stdin-filename frontend/eslint-selftest-ok.js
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
    | "$ESLINT" -c "$CONFIG" --stdin --stdin-filename frontend/eslint-auth-401-probe.js 2>&1)" || auth_probe_status=$?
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

regex_probe_status=0
regex_probe_out="$(printf '%s\n' \
    'function isUnauthenticated(err) {' \
    '  const msg = String(err && err.message);' \
    '  return msg.search(/401/) >= 0 || Boolean(msg.match(/AB401CDE/)) || msg.search(new RegExp("401")) >= 0 || msg.search(new RegExp(401)) >= 0;' \
    '}' \
    'void isUnauthenticated;' \
    | "$ESLINT" -c "$CONFIG" --stdin --stdin-filename frontend/eslint-auth-401-regex.js 2>&1)" || regex_probe_status=$?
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
    | "$ESLINT" -c "$CONFIG" --stdin --stdin-filename frontend/eslint-auth-401-status-list.js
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
    | "$ESLINT" -c "$CONFIG" --stdin --stdin-filename frontend/eslint-auth-401-string-number.js 2>&1)" || string_number_status=$?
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
    | "$ESLINT" -c "$CONFIG" --stdin --stdin-filename frontend/eslint-auth-401-status-scopes.js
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
    | "$ESLINT" -c "$CONFIG" --stdin --stdin-filename frontend/eslint-auth-401-block-string.js 2>&1)" || scope_string_status=$?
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
    | "$ESLINT" -c "$CONFIG" --stdin --stdin-filename frontend/eslint-auth-401-deferred-message.js 2>&1)" || deferred_message_status=$?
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
    | "$ESLINT" -c "$CONFIG" --stdin --stdin-filename frontend/eslint-auth-401-deferred-status.js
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
    | "$ESLINT" -c "$CONFIG" --stdin --stdin-filename frontend/eslint-auth-401-callback-write.js 2>&1)" || callback_write_status=$?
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
    | "$ESLINT" -c "$CONFIG" --stdin --stdin-filename frontend/eslint-auth-401-ok.js
then
    echo "FAIL: ESLint rejected an HTTP status comparison" >&2
    exit 1
fi
echo "PASS: ESLint accepts err.status === 401"
echo "ESLint web self-test: PASS"
