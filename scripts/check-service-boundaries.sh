#!/usr/bin/env bash
# Guard runtime state ownership and the shared runtime dependency boundary.
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root"

fail() {
  echo "check-service-boundaries: $*" >&2
  exit 1
}

# #[allow(clippy::too_many_arguments)] never fails when the function shrinks.
# #1164 added three of those on the backup restore path. #[expect] is the budget:
# the lint must still fire, or the arguments belong in a struct.
argument_budget_hits() {
  awk '
    function report() {
      printf "%s:%d: use #[expect(clippy::too_many_arguments)] so a function that fits the threshold fails the build, or group the arguments into a struct\n", FILENAME, start_line
      bad = 1
    }
    function finish_allow() {
      normalized = body
      gsub(/[[:space:]]+/, "", normalized)
      if (normalized ~ /clippy::too_many_arguments([^[:alnum:]_]|$)/) report()
      capturing = 0
      body = ""
    }
    function end_word() {
      if (word == "allow" && bracket_before_word) want_allow_paren = 1
      if (word != "") bracket_before_word = 0
      word = ""
    }
    function feed(c) {
      if (c == ";" || c == "#") want_allow_paren = 0
      if (c == "[") bracket_before_word = 1
      if (want_allow_paren && !capturing) {
        if (c ~ /[[:space:]]/) return
        if (c == "(") {
          want_allow_paren = 0
          capturing = 1
          depth = 1
          body = ""
          start_line = FNR
          return
        }
        if (c ~ /[[:alnum:]_]/) want_allow_paren = 0
        return
      }
      if (capturing) {
        if (c == "(") { depth++; return }
        if (c == ")") {
          depth--
          if (depth == 0) finish_allow()
          return
        }
        body = body c
        return
      }
      if (c ~ /[[:alnum:]_]/) { word = word c; return }
      end_word()
      if (want_allow_paren && c == "(") {
        want_allow_paren = 0
        capturing = 1
        depth = 1
        body = ""
        start_line = FNR
      }
    }
    function char_len(s, i,    n, c, j, q) {
      q = sprintf("%c", 39)
      n = length(s)
      if (substr(s, i, 1) != q || i >= n) return 0
      c = substr(s, i + 1, 1)
      if (c == "" || c == q) return 0
      if (c != "\\") return substr(s, i + 2, 1) == q ? 3 : 0
      c = substr(s, i + 2, 1)
      if (c == "u") {
        if (substr(s, i + 3, 1) != "{") return 0
        j = i + 4
        if (substr(s, j, 1) !~ /[0-9a-fA-F]/) return 0
        while (j <= n && substr(s, j, 1) ~ /[0-9a-fA-F]/) j++
        if (substr(s, j, 1) != "}" || substr(s, j + 1, 1) != q) return 0
        return j + 2 - i
      }
      if (c == "x") {
        if (substr(s, i + 3, 2) ~ /^[0-9a-fA-F][0-9a-fA-F]$/ && substr(s, i + 5, 1) == q) return 6
        return 0
      }
      return substr(s, i + 3, 1) == q ? 4 : 0
    }
    function opening_raw_hashes(s, q,    k, hashes) {
      k = q - 1
      hashes = 0
      while (k >= 1 && substr(s, k, 1) == "#") { hashes++; k-- }
      if (k < 1 || substr(s, k, 1) != "r") return -1
      k--
      if (k >= 1 && (substr(s, k, 1) == "b" || substr(s, k, 1) == "c")) k--
      if (k >= 1 && substr(s, k, 1) ~ /[[:alnum:]_]/) return -1
      return hashes
    }
    function raw_close_len(s, i,    h) {
      if (substr(s, i, 1) != "\"") return 0
      for (h = 1; h <= raw_need; h++) if (substr(s, i + h, 1) != "#") return 0
      return 1 + raw_need
    }
    FNR == 1 {
      block_depth = 0; in_string = 0; in_raw = 0; raw_need = 0
      capturing = 0; want_allow_paren = 0; bracket_before_word = 0
      depth = 0; body = ""; word = ""
    }
    {
      line = $0
      n = length(line)
      i = 1
      while (i <= n) {
        if (in_raw) {
          clen = raw_close_len(line, i)
          if (clen) { in_raw = 0; i += clen; continue }
          i++
          continue
        }
        if (block_depth > 0) {
          if (substr(line, i, 2) == "/*") { block_depth++; i += 2; continue }
          if (substr(line, i, 2) == "*/") { block_depth--; i += 2; continue }
          i++
          continue
        }
        if (in_string) {
          if (substr(line, i, 1) == "\\") { i += 2; continue }
          if (substr(line, i, 1) == "\"") { in_string = 0; i++; continue }
          i++
          continue
        }
        if (substr(line, i, 2) == "//") break
        if (substr(line, i, 2) == "/*") { block_depth = 1; i += 2; continue }
        clen = char_len(line, i)
        if (clen) { i += clen; continue }
        if (substr(line, i, 1) == "\"") {
          hashes = opening_raw_hashes(line, i)
          if (hashes >= 0) { in_raw = 1; raw_need = hashes; i++; continue }
          in_string = 1
          i++
          continue
        }
        feed(substr(line, i, 1))
        i++
      }
      if (!in_string && !in_raw && block_depth == 0 && !capturing) end_word()
    }
    END { exit bad ? 1 : 0 }
  ' "$@"
}


# Display clipping goes through jmodguard::scalars::clip. #1226 and #1229 each
# grew a private prefix instead, and other call sites kept the old iterator.
# Comments between `.chars()` and `.take(` are still the call. Doc text is not.
scalar_clip_hits() {
  awk '
    BEGIN { apos = sprintf("%c", 39) }
    function char_len(s, i,    n, c, j, q) {
      q = apos
      n = length(s)
      if (substr(s, i, 1) != q || i >= n) return 0
      c = substr(s, i + 1, 1)
      if (c == "" || c == q) return 0
      if (c != "\\") return substr(s, i + 2, 1) == q ? 3 : 0
      c = substr(s, i + 2, 1)
      if (c == "u") {
        if (substr(s, i + 3, 1) != "{") return 0
        j = i + 4
        if (substr(s, j, 1) !~ /[0-9a-fA-F]/) return 0
        while (j <= n && substr(s, j, 1) ~ /[0-9a-fA-F]/) j++
        if (substr(s, j, 1) != "}" || substr(s, j + 1, 1) != q) return 0
        return j + 2 - i
      }
      if (c == "x") {
        if (substr(s, i + 3, 2) ~ /^[0-9a-fA-F][0-9a-fA-F]$/ && substr(s, i + 5, 1) == q) return 6
        return 0
      }
      return substr(s, i + 3, 1) == q ? 4 : 0
    }
    function opening_raw_hashes(s, q,    k, hashes) {
      k = q - 1
      hashes = 0
      while (k >= 1 && substr(s, k, 1) == "#") { hashes++; k-- }
      if (k < 1 || substr(s, k, 1) != "r") return -1
      k--
      if (k >= 1 && (substr(s, k, 1) == "b" || substr(s, k, 1) == "c")) k--
      if (k >= 1 && substr(s, k, 1) ~ /[[:alnum:]_]/) return -1
      return hashes
    }
    function raw_close_len(s, i,    h) {
      if (substr(s, i, 1) != "\"") return 0
      for (h = 1; h <= raw_need; h++) if (substr(s, i + h, 1) != "#") return 0
      return 1 + raw_need
    }
    function strip_code(line,    i, n, c, out, clen, hashes) {
      n = length(line)
      out = ""
      i = 1
      while (i <= n) {
        if (in_raw) {
          clen = raw_close_len(line, i)
          if (clen) { in_raw = 0; i += clen; continue }
          i++
          continue
        }
        if (block_depth > 0) {
          if (substr(line, i, 2) == "/*") { block_depth++; i += 2; continue }
          if (substr(line, i, 2) == "*/") { block_depth--; i += 2; continue }
          i++
          continue
        }
        if (in_string) {
          c = substr(line, i, 1)
          if (c == "\\") { i += 2; continue }
          if (c == "\"") { in_string = 0; i++; continue }
          i++
          continue
        }
        if (substr(line, i, 2) == "//") break
        if (substr(line, i, 2) == "/*") { block_depth = 1; i += 2; continue }
        if (substr(line, i, 1) == apos) {
          clen = char_len(line, i)
          if (clen) { i += clen; continue }
        }
        c = substr(line, i, 1)
        if (c == "\"") {
          hashes = opening_raw_hashes(line, i)
          if (hashes >= 0) { in_raw = 1; raw_need = hashes; i++; continue }
          in_string = 1
          i++
          continue
        }
        out = out c
        i++
      }
      return out
    }
    FNR == 1 { pending_paren = 0; pending_bare = 0; block_depth = 0; in_string = 0; in_raw = 0; raw_need = 0 }
    {
      code = strip_code($0)
      if (code ~ /^[[:space:]]*$/) next
      if (pending_paren && code ~ /^[[:space:]]*\.take\(/) {
        printf "%s:%d: clip text with jmodguard::scalars::clip; do not build a prefix with chars().take()\n", FILENAME, FNR
        bad = 1
      }
      if (pending_bare && code ~ /^[[:space:]]*\([[:space:]]*\)[[:space:]]*\.take\(/) {
        printf "%s:%d: clip text with jmodguard::scalars::clip; do not build a prefix with chars().take()\n", FILENAME, FNR
        bad = 1
      }
      pending_paren = 0
      pending_bare = 0
      if (code ~ /\.chars\(\)[[:space:]]*\.take\(/ ||
          code ~ /\.chars[[:space:]]*\([[:space:]]*\)[[:space:]]*\.take\(/) {
        printf "%s:%d: clip text with jmodguard::scalars::clip; do not build a prefix with chars().take()\n", FILENAME, FNR
        bad = 1
      } else if (code ~ /\.chars[[:space:]]*\([[:space:]]*\)[[:space:]]*$/) {
        pending_paren = 1
      } else if (code ~ /\.chars[[:space:]]*$/) {
        pending_bare = 1
      }
    }
    END { exit bad ? 1 : 0 }
  ' "$@"
}

argument_fixture="$(mktemp)"
cat >"$argument_fixture" <<'EOF'
#[allow(clippy::too_many_arguments)]
pub async fn apply_restore_to_deployment() {}
    #[allow(clippy::too_many_arguments)]
    async fn send_req() {}
#[allow(clippy::too_many_arguments, reason = "Existing signature")]
fn with_reason() {}
#[allow(dead_code, clippy::too_many_arguments)]
fn listed() {}
#[allow(
    clippy::too_many_arguments,
    reason = "Existing signature"
)]
fn multiline() {}
#[expect(clippy::too_many_arguments)]
fn budgeted() {}
#[expect(clippy::too_many_arguments, reason = "Existing signature")]
fn budgeted_reason() {}
/// allow(clippy::too_many_arguments)
fn documented() {}
#[allow(clippy::too_many_lines)]
fn other_lint() {}
#[allow(clippy::too_many_arguments)] // Private bounded admission tuple, no external API.
fn commented() {}
const QUOTE: char = '"';
#[allow(clippy::too_many_arguments)]
fn after_char_quote() {}
const SAMPLE: &str = r#"#[allow(clippy::too_many_arguments)]"#;
fn raw_string_is_not_an_attribute() {}
const NESTED: &str = r##"say "#[allow(clippy::too_many_arguments)]" please"##;
#[allow(clippy::too_many_arguments)]
fn after_raw() {}
/* outer /* #[allow(clippy::too_many_arguments)] */ still a comment */
#[allow(clippy::too_many_arguments)]
fn after_nested_comment() {}
#[allow /* mid */ (clippy::too_many_arguments)]
fn comment_before_paren() {}
#[allow(clippy :: too_many_arguments)]
fn spaced_colons() {}
use self::permit as allow;
#[allow(clippy::too_many_arguments)]
fn after_use_allow_alias() {}
EOF
argument_past="$(argument_budget_hits "$argument_fixture" || true)"
rm -f "$argument_fixture"
argument_lines="$(printf '%s\n' "$argument_past" | cut -d: -f2 | paste -sd, -)"
if [ "$argument_lines" != "1,3,5,7,9,22,25,30,33,35,37,40" ]; then
  printf '%s\n' "$argument_past" >&2
  fail "argument budget no longer rejects the allows added in #1164 (0659b2d), including a reason, a lint list, a split attribute, and an allow after a character quote (lines: ${argument_lines:-none})"
fi
argument_tree=()
while IFS= read -r path; do
  # tools/dylint edits do not select the boundaries group. Scanning them
  # would fail a later full run after those PR checks had passed.
  case "$path" in
    vendor/*|tools/*) continue ;;
  esac
  argument_tree+=("$path")
done < <(git ls-files '*.rs')
if [ "${#argument_tree[@]}" -eq 0 ]; then
  fail 'argument budget found no Rust sources'
fi
set +e
argument_now="$(argument_budget_hits "${argument_tree[@]}" 2>&1)"
argument_scan_status=$?
set -e
if [ -n "$argument_now" ]; then
  printf '%s\n' "$argument_now" >&2
  fail 'argument budget failed'
fi
if [ "$argument_scan_status" -ne 0 ]; then
  fail 'argument budget scanner failed'
fi

scalar_fixture="$(mktemp)"
cat >"$scalar_fixture" <<'EOF'
fn short(name: &str) -> String {
    name.chars().take(NAME_CHARS).collect()
}
fn truncate(s: &str, max: usize) -> String {
    let t: String = s.chars().take(max).collect();
    if t.chars().count() >= max {
        format!("{t}…")
    } else {
        t
    }
}
fn commented(label: &str) -> String {
    label
        .chars() // prefix
        .take(3)
        .collect()
}
fn blocked(label: &str) -> String {
    label.chars() /* mid */ .take(3).collect()
}
fn spaced_paren(label: &str) -> String {
    label.chars /* mid */ ().take(3).collect()
}
fn iterator_field(input: &str) -> String {
    input.chars /* cap the iterator */ .take(3).collect()
}
/// Do not use `label.chars().take(limit)`.
fn documented() {}
#[doc = "label.chars().take(limit)"]
fn documented_attr() {}
fn after_quote(text: &str) -> String {
    let trimmed = text.trim_matches('"');
    trimmed.chars().take(3).collect()
}
#[doc = r#"Avoid writing "text.chars().take(3)" here."#]
fn raw_doc() {}
/** outer /* inner */ text.chars().take(3) still doc */
fn nested_doc() {}
EOF
scalar_past="$(scalar_clip_hits "$scalar_fixture" || true)"
rm -f "$scalar_fixture"
# 2 and 5 are the #1226 / #1229 prefixes. 15 and 19 hide take() behind a comment.
# 22 hides () behind a comment between chars and take. 33 is the call after a
# character quote. iterator_field is std::iter::Chars::take, not chars().take().
# Doc text, raw docs, and the call after an inner */ inside an outer block comment
# must not be reported.
scalar_lines="$(printf '%s\n' "$scalar_past" | cut -d: -f2 | paste -sd, -)"
if [ "$scalar_lines" != "2,5,15,19,22,33" ]; then
  printf '%s\n' "$scalar_past" >&2
  fail "scalar clip check no longer rejects the prefixes from #1226 (70f557d^) and #1229 (9b4c33a^), including a comment between chars() and take() (lines: ${scalar_lines:-none})"
fi
argument_tree=()
scalar_tree=()
while IFS= read -r path; do
  # tools/dylint edits do not select the boundaries group. Scanning them
  # would fail a later full run after those PR checks had passed.
  case "$path" in
    vendor/*|tools/*) continue ;;
  esac
  argument_tree+=("$path")
  scalar_tree+=("$path")
done < <(git ls-files '*.rs')
if [ "${#scalar_tree[@]}" -eq 0 ]; then
  fail 'scalar clip check found no Rust sources'
fi
scalar_now="$(scalar_clip_hits "${scalar_tree[@]}" || true)"
if [ -n "$scalar_now" ]; then
  printf '%s\n' "$scalar_now" >&2
  fail 'scalar clip check failed'
fi
echo 'Scalar prefixes use jmodguard::scalars::clip'

if [ "${#argument_tree[@]}" -eq 0 ]; then
  fail 'argument budget found no Rust sources'
fi
set +e
argument_now="$(argument_budget_hits "${argument_tree[@]}" 2>&1)"
argument_scan_status=$?
set -e
if [ -n "$argument_now" ]; then
  printf '%s
' "$argument_now" >&2
  fail 'argument budget failed'
fi
if [ "$argument_scan_status" -ne 0 ]; then
  fail 'argument budget scanner failed'
fi
echo 'Argument-count suppressions use #[expect(clippy::too_many_arguments)]'

api_paths=()
while IFS= read -r -d '' path; do
  api_paths+=("$path")
done < <(find "$root/crates/api/src" -name '*.rs' -print0 | sort -z)

for path in "${api_paths[@]}"; do
  [[ "$(basename "$path")" == enrollment_tests.rs ]] && continue
  for forbidden in \
    'crate::state::' \
    'jmodguard::state::' \
    'jmodguard_bot::' \
    'enrollment_repair::' \
    'enroll_guild(' \
    'retire_guild_enrollment(' \
    'nickname_worker::' \
    'action_worker::' \
    'discord_http' \
    'serenity::http' \
    'cfg.discord'
  do
    if grep -Fq -- "$forbidden" "$path"; then
      fail "Bot state dependency in API: ${path#"$root"/}: $forbidden"
    fi
  done
done

for name in crates/bot/src/state.rs crates/bot/src/main.rs; do
  for forbidden in 'crate::web::' 'jmodguard::web::' 'jmodguard_api::'; do
    if grep -Fq -- "$forbidden" "$root/$name"; then
      fail "Dashboard state dependency in bot: $name: $forbidden"
    fi
  done
done
echo 'Bot/API runtime state boundaries pass'

forbidden_api='\<(enqueue_bot_action|bot_action|recent_bot_actions|cancel_bot_action|bot_work_due|claim_bot_action|claim_advised_bot_action|begin_bot_action|finish_bot_action|finish_dispatched_bot_action|bot_action_can_dispatch|bot_action_dispatch|prune_bot_action_history)\>'
for path in "${api_paths[@]}"; do
  [[ "$(basename "$path")" == enrollment_tests.rs ]] && continue
  if grep -Eq -- "$forbidden_api" "$path"; then
    fail "Unscoped queue access or worker operation in API: ${path#"$root"/}"
  fi
done
echo 'API captured admission and bot dispatch boundaries pass'

unscoped_moderation='\<(query_events|list_bans|guild_stats)[[:space:]]*\('
for path in "${api_paths[@]}"; do
  [[ "$(basename "$path")" == enrollment_tests.rs ]] && continue
  if grep -Eq -- "$unscoped_moderation" "$path"; then
    fail "Unscoped moderation read in API: ${path#"$root"/}"
  fi
done
echo 'API moderation reads retain captured membership'

unscoped_config='\<db::(get_rule|list_rules|list_badwords|list_commands|get_command_row|list_templates|get_template_row|list_log_channels|load_web_config_snapshot)\>'
for path in "${api_paths[@]}"; do
  [[ "$(basename "$path")" == enrollment_tests.rs ]] && continue
  if grep -Eq -- "$unscoped_config" "$path"; then
    fail "Unscoped configuration read in API: ${path#"$root"/}"
  fi
done
echo 'API configuration reads retain captured membership'

scoped_config='\<(ConfigurationScope|ConfigurationWriteScope|patch_enrolled_settings|copy_enrolled_guild_config|(upsert|delete)_enrolled_(rule|command|template)|(add|delete)_enrolled_badword)\>'
while IFS= read -r -d '' path; do
  rel="${path#"$root"/}"
  case "$rel" in
    src/db/*) continue ;;
  esac
  if grep -Eq -- "$scoped_config" "$path"; then
    fail "Captured configuration outside the DB/API boundary: $rel"
  fi
done < <(find "$root/src" "$root/crates/bot/src" -name '*.rs' -print0 | sort -z)
echo 'Captured configuration is confined to DB/API code'

extract_handler() {
  local event="$1"
  awk -v event="$event" '
    $0 ~ "^    async fn " event "\\(" { grab = 1 }
    grab && seen && $0 ~ /^    async fn / { exit }
    grab {
      print
      seen = 1
    }
    grab && /^}/ { exit }
  ' "$root/crates/bot/src/handlers.rs"
}

extract_persistence() {
  local receiver="$1"
  awk -v receiver="$receiver" '
    $0 ~ "^pub\\(crate\\) fn " receiver "\\(" { grab = 1 }
    grab { print }
    grab && /^}/ { exit }
  ' "$root/crates/bot/src/gateway_ban_persistence.rs"
}

for event in guild_ban_addition guild_ban_removal; do
  function="$(extract_handler "$event")"
  [[ -n "$function" ]] || fail "Missing gateway handler: $event"
  suppression='consume_gateway_case_suppression'
  receiver='receive_unban'
  case_guard='record_unresolved_gateway_observation(suppressed)'
  if [[ "$event" == guild_ban_addition ]]; then
    suppression='consume_gateway_ban_echo'
    receiver='receive_ban'
    case_guard='record_unresolved_gateway_observation(echo.suppress_case)'
  fi
  # Match in the shell: piping a multi-KB function into grep -q can end in
  # SIGPIPE (141) under pipefail when grep exits before printf finishes.
  [[ "$function" == *"$suppression"* ]] \
    || fail "Gateway $event must capture bot echo suppression"
  [[ "$function" == *"gateway_ban_persistence::$receiver("* ]] \
    || fail "Gateway $event must delegate to its retained persistence owner"
  owner="$(extract_persistence "$receiver")"
  for required in 'tokio::spawn(async move' "$case_guard" 'gateway_case(' 'RetainedDelivery(delivery).save(&app.db).await?'; do
    [[ "$owner" == *"$required"* ]] \
      || fail "Gateway $event retained owner must suppress echoes and durably retain external cases: $required"
  done
done
sed -n '/^async fn apply(/,/^}/p' "$root/crates/bot/src/gateway_ban_persistence.rs" \
  | grep -Fq '.record_selected_case(delivery.enrollment.clone(), case)' \
  || fail 'Saved gateway deliveries must record their original selected case'
echo 'Gateway ban events suppress bot echoes and durably retain external cases'

# Capture ownership before any await; await the retained owner's durable payload
# before audit lookup can enrich the handler. Case projection may finish later.
extract_handler guild_ban_addition | awk '
  /consume_gateway_ban_echo/ { suppression = NR }
  /\.await/ && !first_await { first_await = NR }
  /gateway_ban_persistence::receive_ban\(/ { owner = NR }
  /persistence.await/ { saved = NR }
  /logging::lookup_member_audit\(/ { audit = NR }
  END { exit !(suppression && first_await && owner && saved && audit && suppression < first_await && owner < saved && saved < audit) }
' || fail 'Gateway ban capture must precede awaits and durable ownership must precede audit lookup'

# Resolve the captured echo after initial SQL waits, then freeze its ownership
# and external case in the payload before the first save. No intervening await.
extract_persistence receive_ban | awk '
  /let echo = echo\.resolve\(\);/ { resolved = NR }
  /let delivery = db::GatewayBanDelivery/ { payload = NR }
  /case:.*record_unresolved_gateway_observation/ { external_case = NR }
  /let delivery = RetainedDelivery\(delivery\)\.save\(/ { saved = NR }
  /\.await/ && !resolved { last_initial_await = NR }
  /\.await/ && resolved && !saved { intervening_await = 1 }
  END { exit !(last_initial_await && resolved && payload && external_case && saved && last_initial_await < resolved && resolved < payload && payload < external_case && external_case < saved && !intervening_await) }
' || fail 'Retained ban owner must resolve ownership after initial waits and save its immutable external case'

check_tree() {
  local package="$1"
  shift
  local -a flags=()
  local -a forbidden=()
  local seeing_forbidden=0
  local arg
  for arg in "$@"; do
    if [[ "$arg" == -- ]]; then
      seeing_forbidden=1
      continue
    fi
    if [[ "$seeing_forbidden" -eq 1 ]]; then
      forbidden+=("$arg")
    else
      flags+=("$arg")
    fi
  done
  local output names found
  output="$(
    cargo tree --locked --offline -p "$package" "${flags[@]}" \
      --edges normal,build --prefix none --format '{p}'
  )"
  names="$(printf '%s\n' "$output" | awk 'NF { print $1 }' | sort -u)"
  found="$(
    comm -12 <(printf '%s\n' "${forbidden[@]}" | sort -u) <(printf '%s\n' "$names")
  )"
  if [[ -n "$found" ]]; then
    fail "$package: forbidden production dependencies: $(printf '%s' "$found" | paste -sd' ' -)"
  fi
  local count
  count="$(printf '%s\n' "$names" | grep -c . || true)"
  echo "$package ${flags[*]}: dependency boundary passes ($count package names)"
}

services=(jmodguard-bot jmodguard-api jmodguard-integration-tests)
bot_stack=(serenity tokio-tungstenite tungstenite)
api_stack=(axum tower-sessions tower-sessions-core tower-sessions-memory-store)

check_tree jmodguard -- "${services[@]}" "${bot_stack[@]}" "${api_stack[@]}"
check_tree jmodguard-bot -- jmodguard-api jmodguard-integration-tests "${api_stack[@]}"
check_tree jmodguard-api -- jmodguard-bot jmodguard-integration-tests "${bot_stack[@]}"
check_tree jmodguard-api --no-default-features -- jmodguard-bot jmodguard-integration-tests "${bot_stack[@]}"
check_tree jmodguard-runtime -- "${services[@]}" "${bot_stack[@]}" "${api_stack[@]}" jmodguard
