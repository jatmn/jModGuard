#!/usr/bin/env bash
# Guard runtime state ownership and the shared runtime dependency boundary.
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root"

fail() {
  echo "check-service-boundaries: $*" >&2
  exit 1
}

# Outer `#[allow(...)]` attributes are enforced at compile time via
# `[workspace.lints.clippy] allow_attributes = "warn"` in Cargo.toml.
# Clippy's `allow_attributes` skips inner `#![allow(...)]` attributes, so the
# single-pass Rust scanner below rejects inner `#![allow(...)]`, raw-identifier
# `#![r#allow(...)]`, and conditional `#![cfg_attr(..., allow(...))]` as well.

# Shared AWK helper to strip Rust comments, strings, raw strings, and char literals.
RUST_STRIP_CODE_AWK="$(cat <<'AWK'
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
        if (clen) { in_raw = 0; out = out " "; i += clen; continue }
        i++
        continue
      }
      if (block_depth > 0) {
        if (substr(line, i, 2) == "/*") { block_depth++; i += 2; continue }
        if (substr(line, i, 2) == "*/") {
          block_depth--
          if (block_depth == 0) out = out " "
          i += 2
          continue
        }
        i++
        continue
      }
      if (in_string) {
        c = substr(line, i, 1)
        if (c == "\\") { i += 2; continue }
        if (c == "\"") { in_string = 0; out = out " "; i++; continue }
        i++
        continue
      }
      if (substr(line, i, 2) == "//") break
      if (substr(line, i, 2) == "/*") { block_depth = 1; i += 2; continue }
      if (substr(line, i, 1) == apos) {
        clen = char_len(line, i)
        if (clen) { out = out " "; i += clen; continue }
      }
      c = substr(line, i, 1)
      if (c == "\"") {
        hashes = opening_raw_hashes(line, i)
        if (hashes >= 0) {
          if (hashes > 0) out = substr(out, 1, length(out) - hashes)
          in_raw = 1
          raw_need = hashes
          i++
          continue
        }
        in_string = 1
        i++
        continue
      }
      out = out c
      i++
    }
    return out
  }
AWK
)"

# Display clipping goes through jmodguard::scalars::clip. #1226 and #1229 each
# grew a private prefix instead, and other call sites kept the old iterator.
# Comments between `.chars()` and `.take(` are still the call. Doc text is not.
scalar_clip_hits() {
  awk "$RUST_STRIP_CODE_AWK"'
    function find_allow_in_attr(start, end,    i, depth, close_idx, seg_start, seg_end, seen_pred, hit, t) {
      if (start > end) return 0
      # Direct `allow(...)` (raw `r#allow(...)` is normalized to `allow` during tokenization).
      if (tok_val[start] == "allow" && start + 1 <= end && tok_val[start + 1] == "(") {
        return tok_line[start]
      }
      # Conditional `cfg_attr(predicate, attr1, attr2, ...)` (including `r#cfg_attr` and nesting).
      if (tok_val[start] == "cfg_attr" && start + 1 <= end && tok_val[start + 1] == "(") {
        depth = 0
        close_idx = 0
        for (i = start + 1; i <= end; i++) {
          t = tok_val[i]
          if (t == "(" || t == "[" || t == "{") depth++
          else if (t == ")" || t == "]" || t == "}") {
            depth--
            if (depth == 0) {
              close_idx = i
              break
            }
          }
        }
        if (close_idx == 0) return 0
        depth = 0
        seen_pred = 0
        seg_start = start + 2
        for (i = start + 2; i <= close_idx; i++) {
          t = (i < close_idx) ? tok_val[i] : ","
          if (i < close_idx) {
            if (t == "(" || t == "[" || t == "{") { depth++; continue }
            if (t == ")" || t == "]" || t == "}") { depth--; continue }
          }
          if (depth == 0 && t == ",") {
            seg_end = i - 1
            if (seen_pred && seg_start <= seg_end) {
              hit = find_allow_in_attr(seg_start, seg_end)
              if (hit > 0) return hit
            }
            seen_pred = 1
            seg_start = i + 1
          }
        }
      }
      return 0
    }
    function scan_inner_allow(code, fname, lineno,    i, n, c, start, word, hit_line) {
      n = length(code)
      i = 1
      while (i <= n) {
        c = substr(code, i, 1)
        if (c ~ /[[:space:]]/) { i++; continue }
        if (!in_inner_attr) {
          if (inner_prefix == 0) {
            if (c == "#") inner_prefix = 1
            i++
            continue
          }
          if (inner_prefix == 1) {
            if (c == "!") { inner_prefix = 2; i++; continue }
            inner_prefix = (c == "#") ? 1 : 0
            i++
            continue
          }
          if (inner_prefix == 2) {
            if (c == "[") {
              in_inner_attr = 1
              inner_depth = 1
              ntok = 0
              inner_prefix = 0
              i++
              continue
            }
            inner_prefix = (c == "#") ? 1 : 0
            i++
            continue
          }
        }
        if (c == "[") {
          inner_depth++
          tok_val[++ntok] = "["
          tok_line[ntok] = lineno
          i++
          continue
        }
        if (c == "]") {
          inner_depth--
          if (inner_depth == 0) {
            hit_line = find_allow_in_attr(1, ntok)
            if (hit_line > 0) {
              printf "%s:%d: do not use inner #![allow(...)]; use item-scoped #[expect(...)] instead\n", fname, hit_line
              bad = 1
            }
            in_inner_attr = 0
            ntok = 0
            inner_prefix = 0
            i++
            continue
          }
          tok_val[++ntok] = "]"
          tok_line[ntok] = lineno
          i++
          continue
        }
        if (substr(code, i, 2) == "r#" && i + 2 <= n && substr(code, i + 2, 1) ~ /[[:alpha:]_]/) {
          i += 2
          start = i
          while (i <= n && substr(code, i, 1) ~ /[[:alnum:]_]/) i++
          word = substr(code, start, i - start)
          tok_val[++ntok] = word
          tok_line[ntok] = lineno
          continue
        }
        if (c ~ /[[:alpha:]_]/) {
          start = i
          while (i <= n && substr(code, i, 1) ~ /[[:alnum:]_]/) i++
          word = substr(code, start, i - start)
          tok_val[++ntok] = word
          tok_line[ntok] = lineno
          continue
        }
        if (substr(code, i, 2) == "::") {
          tok_val[++ntok] = "::"
          tok_line[ntok] = lineno
          i += 2
          continue
        }
        tok_val[++ntok] = c
        tok_line[ntok] = lineno
        i++
      }
    }
    FNR == 1 { pending_paren = 0; pending_bare = 0; inner_prefix = 0; in_inner_attr = 0; inner_depth = 0; ntok = 0; block_depth = 0; in_string = 0; in_raw = 0; raw_need = 0 }
    {
      code = strip_code($0)
      if (code ~ /^[[:space:]]*$/) next
      scan_inner_allow(code, FILENAME, FNR)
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
#![allow(clippy::too_many_arguments)]
#![allow // split across lines
    (clippy::too_many_arguments)]
#![
    allow(clippy::too_many_arguments)
]
#![allow_custom(foo)]
#![r#allow(clippy::unwrap_used)]
#![cfg_attr(unix, allow(clippy::unwrap_used))]
#![r#cfg_attr(unix, r#allow(clippy::unwrap_used))]
#![cfg_attr(
    all(unix, not(windows)),
    warn(unused),
    allow(clippy::unwrap_used)
)]
#![cfg_attr(unix, cfg_attr(debug_assertions, allow(clippy::unwrap_used)))]
#![cfg_attr(allow, warn(unused))]
#![cfg_attr(feature = "allow", warn(unused))]
#![cfg_attr(unix, allow_custom(foo))]
#![cfg_attr(unix, my_tool::allow(foo))]
#![doc = r#"#![allow(unused)]"#]
EOF
scalar_past="$(scalar_clip_hits "$scalar_fixture" || true)"
rm -f "$scalar_fixture"
# 2 and 5 are the #1226 / #1229 prefixes. 15 and 19 hide take() behind a comment.
# 22 hides () behind a comment between chars and take. 33 is the call after a
# character quote. iterator_field is std::iter::Chars::take, not chars().take().
# Doc text, raw docs, and the call after an inner */ inside an outer block comment
# must not be reported. 39, 40, and 43 are single-line and multiline inner
# #![allow(...)] attributes; 46 is #![r#allow(...)]; 47, 48, 52, and 54 are
# single-line, raw-identifier, multiline, and nested #![cfg_attr(..., allow(...))]
# attributes. 45 and 55-59 are distinct identifiers, predicate-only `allow`,
# scoped tool paths, or raw-string docs and must not match.
scalar_lines="$(printf '%s\n' "$scalar_past" | cut -d: -f2 | paste -sd, -)"
if [ "$scalar_lines" != "2,5,15,19,22,33,39,40,43,46,47,48,52,54" ]; then
  printf '%s\n' "$scalar_past" >&2
  fail "scalar clip and inner-allow check no longer rejects expected fixtures (lines: ${scalar_lines:-none})"
fi
scalar_tree=()
while IFS= read -r path; do
  # tools/dylint edits do not select the boundaries group. Scanning them
  # would fail a later full run after those PR checks had passed.
  case "$path" in
    vendor/*|tools/*) continue ;;
  esac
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

# Crate-local Clippy configs enforce type-resolved DB service boundaries for
# `jmodguard-api` and `jmodguard-bot` (including aliased imports and re-exports).
# Verify the configs exist, preserve test unwrap/expect settings (since crate-local
# clippy.toml overrides the workspace clippy.toml), and declare every required path.
TOML_STRIP_COMMENT_AWK="$(cat <<'AWK'
  function strip_toml_comment(line,    i, n, c, in_dq, in_sq, out) {
    n = length(line)
    in_dq = 0
    in_sq = 0
    out = ""
    for (i = 1; i <= n; i++) {
      c = substr(line, i, 1)
      if (in_dq) {
        out = out c
        if (c == "\\" && i < n) {
          i++
          out = out substr(line, i, 1)
        } else if (c == "\"") {
          in_dq = 0
        }
        continue
      }
      if (in_sq) {
        out = out c
        if (c == sprintf("%c", 39)) in_sq = 0
        continue
      }
      if (c == "#") break
      if (c == "\"") in_dq = 1
      else if (c == sprintf("%c", 39)) in_sq = 1
      out = out c
    }
    return out
  }
AWK
)"

parse_clippy_toml() {
  awk "$TOML_STRIP_COMMENT_AWK"'
    function update_brackets(s,    i, n, c, in_dq, in_sq) {
      n = length(s)
      in_dq = 0
      in_sq = 0
      for (i = 1; i <= n; i++) {
        c = substr(s, i, 1)
        if (in_dq) {
          if (c == "\\" && i < n) { i++; continue }
          if (c == "\"") in_dq = 0
          continue
        }
        if (in_sq) {
          if (c == sprintf("%c", 39)) in_sq = 0
          continue
        }
        if (c == "\"") in_dq = 1
        else if (c == sprintf("%c", 39)) in_sq = 1
        else if (c == "[") bracket_depth++
        else if (c == "]") bracket_depth--
      }
    }
    {
      line = strip_toml_comment($0)
      if (line ~ /^[[:space:]]*$/) next
      if (section == "") {
        if (line ~ /^[[:space:]]*(allow-unwrap-in-tests|allow-expect-in-tests)[[:space:]]*=[[:space:]]*(true|false)[[:space:]]*$/) {
          key = line
          sub(/^[[:space:]]*/, "", key)
          sub(/[[:space:]]*=.*/, "", key)
          val = line
          sub(/^[^=]*=[[:space:]]*/, "", val)
          sub(/[[:space:]]*$/, "", val)
          printf "setting:%s=%s\n", key, val
          next
        }
        if (line ~ /^[[:space:]]*(disallowed-methods|disallowed-types)[[:space:]]*=[[:space:]]*\[/) {
          section = line
          sub(/^[[:space:]]*/, "", section)
          sub(/[[:space:]]*=.*/, "", section)
          bracket_depth = 0
          rest = line
          sub(/^[^=]*=[[:space:]]*/, "", rest)
          update_brackets(rest)
          line = rest
        } else {
          next
        }
      } else {
        update_brackets(line)
      }
      if (section != "") {
        s = line
        while (match(s, /path[[:space:]]*=[[:space:]]*"[^"]+"/)) {
          chunk = substr(s, RSTART, RLENGTH)
          sub(/^path[[:space:]]*=[[:space:]]*"/, "", chunk)
          sub(/"$/, "", chunk)
          printf "%s:%s\n", section, chunk
          s = substr(s, RSTART + RLENGTH)
        }
        if (bracket_depth <= 0) {
          section = ""
          bracket_depth = 0
        }
      }
    }
  ' "$1"
}

clippy_fixture="$(mktemp)"
cat >"$clippy_fixture" <<'EOF'
allow-unwrap-in-tests = false # overridden below? no, checked verbatim
# allow-expect-in-tests = true
disallowed-types = [
    # { path = "jmodguard::db::commented_out" },
    { path = "jmodguard::db::enrollments::ConfigurationScope", reason = "test" },
]
disallowed-methods = [
    { path = "jmodguard::db::enrollments::enroll_guild", reason = "test # not a comment" },
]
EOF
clippy_parsed="$(parse_clippy_toml "$clippy_fixture")"
rm -f "$clippy_fixture"
clippy_expected="$(printf '%s\n' \
  'setting:allow-unwrap-in-tests=false' \
  'disallowed-types:jmodguard::db::enrollments::ConfigurationScope' \
  'disallowed-methods:jmodguard::db::enrollments::enroll_guild')"
if [[ "$clippy_parsed" != "$clippy_expected" ]]; then
  printf '%s\n' "$clippy_parsed" >&2
  fail 'clippy.toml parser self-test failed'
fi

require_clippy_entries() {
  local config="$1"
  shift
  [[ -f "$root/$config" ]] || fail "Missing crate Clippy boundary config: $config"
  local parsed entry
  parsed="$(parse_clippy_toml "$root/$config")"
  for entry in "$@"; do
    if ! printf '%s\n' "$parsed" | grep -Fxq -- "$entry"; then
      fail "$config must declare $entry"
    fi
  done
}

require_clippy_entries crates/api/clippy.toml \
  'setting:allow-unwrap-in-tests=true' \
  'setting:allow-expect-in-tests=true' \
  'disallowed-methods:jmodguard::db::enrollments::enroll_guild' \
  'disallowed-methods:jmodguard::db::enrollments::retire_guild_enrollment' \
  'disallowed-methods:jmodguard::db::bot_actions::enqueue_bot_action' \
  'disallowed-methods:jmodguard::db::bot_actions::bot_action' \
  'disallowed-methods:jmodguard::db::bot_actions::recent_bot_actions' \
  'disallowed-methods:jmodguard::db::bot_actions::cancel_bot_action' \
  'disallowed-methods:jmodguard::db::bot_actions::bot_work_due' \
  'disallowed-methods:jmodguard::db::bot_actions::claim_bot_action' \
  'disallowed-methods:jmodguard::db::bot_actions::claim_advised_bot_action' \
  'disallowed-methods:jmodguard::db::bot_actions::begin_bot_action' \
  'disallowed-methods:jmodguard::db::bot_actions::finish_bot_action' \
  'disallowed-methods:jmodguard::db::bot_actions::finish_dispatched_bot_action' \
  'disallowed-methods:jmodguard::db::bot_actions::bot_action_can_dispatch' \
  'disallowed-methods:jmodguard::db::bot_actions::bot_action_dispatch' \
  'disallowed-methods:jmodguard::db::bot_actions::prune_bot_action_history' \
  'disallowed-methods:jmodguard::db::moderation::query_events' \
  'disallowed-methods:jmodguard::db::moderation::list_bans' \
  'disallowed-methods:jmodguard::db::moderation::guild_stats' \
  'disallowed-methods:jmodguard::db::configuration::get_rule' \
  'disallowed-methods:jmodguard::db::configuration::list_rules' \
  'disallowed-methods:jmodguard::db::configuration::list_badwords' \
  'disallowed-methods:jmodguard::db::configuration::list_commands' \
  'disallowed-methods:jmodguard::db::configuration::get_command_row' \
  'disallowed-methods:jmodguard::db::configuration::list_templates' \
  'disallowed-methods:jmodguard::db::configuration::get_template_row' \
  'disallowed-methods:jmodguard::db::configuration::list_log_channels' \
  'disallowed-methods:jmodguard::db::configuration::load_web_config_snapshot'

require_clippy_entries crates/bot/clippy.toml \
  'setting:allow-unwrap-in-tests=true' \
  'setting:allow-expect-in-tests=true' \
  'disallowed-types:jmodguard::db::enrollments::ConfigurationScope' \
  'disallowed-types:jmodguard::db::enrollments::ConfigurationWriteScope' \
  'disallowed-methods:jmodguard::db::settings::patch_enrolled_settings' \
  'disallowed-methods:jmodguard::db::configuration::copy_enrolled_guild_config' \
  'disallowed-methods:jmodguard::db::configuration::upsert_enrolled_rule' \
  'disallowed-methods:jmodguard::db::configuration::delete_enrolled_rule' \
  'disallowed-methods:jmodguard::db::configuration::upsert_enrolled_command' \
  'disallowed-methods:jmodguard::db::configuration::delete_enrolled_command' \
  'disallowed-methods:jmodguard::db::configuration::upsert_enrolled_template' \
  'disallowed-methods:jmodguard::db::configuration::delete_enrolled_template' \
  'disallowed-methods:jmodguard::db::configuration::add_enrolled_badword' \
  'disallowed-methods:jmodguard::db::configuration::delete_enrolled_badword'

# Ensure service crates do not bypass `crates/{api,bot}/clippy.toml` with
# `#[expect(clippy::disallowed_methods|disallowed_types|all|default|style|restriction)]`
# (other than the single `#[cfg(test)] mod enrollment_tests;` module in
# `crates/api/src/web/mod.rs`).
disallowed_suppression_hits() {
  awk "$RUST_STRIP_CODE_AWK"'
    FNR == 1 { block_depth = 0; in_string = 0; in_raw = 0; raw_need = 0 }
    {
      code = strip_code($0)
      if (code ~ /(^|[^[:alnum:]_])(r#)?disallowed_methods([^[:alnum:]_]|$)/) {
        printf "%s:%d:disallowed_methods\n", FILENAME, FNR
      }
      if (code ~ /(^|[^[:alnum:]_])(r#)?disallowed_types([^[:alnum:]_]|$)/) {
        printf "%s:%d:disallowed_types\n", FILENAME, FNR
      }
      if (code ~ /(^|[^[:alnum:]_])(r#)?clippy[[:space:]]*::[[:space:]]*(r#)?(all|default|style|restriction)([^[:alnum:]_]|$)/) {
        printf "%s:%d:clippy_group\n", FILENAME, FNR
      }
    }
  ' "$@"
}

suppression_fixture="$(mktemp)"
cat >"$suppression_fixture" <<'EOF'
/// Mentioning clippy::disallowed_methods in docs is fine.
const MSG: &str = "clippy::disallowed_types";
#[expect(clippy::disallowed_methods)]
fn bypass_methods() {}
#[expect(clippy::r#disallowed_types)]
fn bypass_types() {}
#[expect(clippy::all)]
fn bypass_all() {}
#[expect(clippy::default)]
fn bypass_default() {}
#[expect(clippy::style)]
fn bypass_style() {}
#[expect(clippy::restriction)]
fn bypass_restriction() {}
#[expect(clippy::disallowed_methods, clippy::all)]
fn bypass_both() {}
EOF
suppression_past="$(disallowed_suppression_hits "$suppression_fixture" | awk -F: '{ print $2 ":" $3 }' | paste -sd, -)"
rm -f "$suppression_fixture"
if [[ "$suppression_past" != "3:disallowed_methods,5:disallowed_types,7:clippy_group,9:clippy_group,11:clippy_group,13:clippy_group,15:disallowed_methods,15:clippy_group" ]]; then
  fail "disallowed-lint suppression scanner self-test failed (hits: ${suppression_past:-none})"
fi

is_enrollment_tests_expect() {
  local file="$1"
  local target_line="$2"
  awk -v target="$target_line" '
    NR >= (target > 3 ? target - 3 : 1) && NR <= target + 4 {
      raw[NR] = $0
    }
    END {
      start = 0
      for (i = target; i >= (target > 3 ? target - 3 : 1); i--) {
        line = raw[i]
        gsub(/^[[:space:]]+|[[:space:]]+$/, "", line)
        if (line == "#[cfg(test)]") { start = i; break }
      }
      if (!start) exit 1
      end = 0
      for (i = target; i <= target + 4; i++) {
        line = raw[i]
        gsub(/^[[:space:]]+|[[:space:]]+$/, "", line)
        if (line == "mod enrollment_tests;") { end = i; break }
      }
      if (!end) exit 1
      joined = ""
      for (i = start; i <= end; i++) {
        line = raw[i]
        gsub(/^[[:space:]]+|[[:space:]]+$/, "", line)
        if (line != "") joined = (joined == "" ? line : joined " " line)
      }
      exit !(joined ~ /^#\[cfg\(test\)\][[:space:]]+#\[expect\([[:space:]]*clippy::disallowed_methods,[[:space:]]*reason[[:space:]]*=[[:space:]]*"[^"]+"[[:space:]]*,?[[:space:]]*\)\][[:space:]]+mod enrollment_tests;$/)
    }
  ' "$file"
}

service_rs=()
while IFS= read -r -d '' path; do
  service_rs+=("$path")
done < <(find "$root/crates/api" "$root/crates/bot" -name '*.rs' -print0 | sort -z)
suppression_hits="$(disallowed_suppression_hits "${service_rs[@]}")"
allowed_enrollment_hits=0
while IFS= read -r hit; do
  [[ -z "$hit" ]] && continue
  hit_file="${hit%%:*}"
  rest="${hit#*:}"
  hit_line="${rest%%:*}"
  hit_kind="${rest#*:}"
  rel="${hit_file#"$root"/}"
  if [[ "$rel" == "crates/api/src/web/mod.rs" && "$hit_kind" == "disallowed_methods" ]] \
    && is_enrollment_tests_expect "$hit_file" "$hit_line"; then
    allowed_enrollment_hits=$((allowed_enrollment_hits + 1))
    continue
  fi
  fail "Unexpected Clippy boundary-lint suppression (${hit_kind}) in ${rel}:${hit_line}"
done <<<"$suppression_hits"
if [[ "$allowed_enrollment_hits" -gt 1 ]]; then
  fail "Expected at most one enrollment_tests disallowed_methods suppression in crates/api/src/web/mod.rs (found $allowed_enrollment_hits)"
fi

# Verify Cargo manifests cannot weaken the boundary lints or `allow_attributes`:
# - `Cargo.toml` must keep `[workspace.lints.clippy]` enforcing `allow_attributes`
#   and must not set boundary lints or covering lint groups to `"allow"`.
# - `crates/api/Cargo.toml` and `crates/bot/Cargo.toml` must inherit `[lints] workspace = true`
#   without crate-local `[lints.clippy]` overrides.
check_workspace_lint_manifest() {
  awk "$TOML_STRIP_COMMENT_AWK"'
    BEGIN {
      guarded = "^(disallowed_methods|disallowed-methods|disallowed_types|disallowed-types|all|default|style|restriction)$"
      allow_attr = "^(allow_attributes|allow-attributes)$"
    }
    {
      line = strip_toml_comment($0)
      gsub(/^[[:space:]]+|[[:space:]]+$/, "", line)
      if (line == "") next
      if (line ~ /^\[/) {
        section = line
        sub_lint = ""
        if (section ~ /^\[workspace\.lints\.clippy\.[^]]+\]$/) {
          sub_lint = section
          sub(/^\[workspace\.lints\.clippy\./, "", sub_lint)
          sub(/\]$/, "", sub_lint)
        }
        next
      }
      if (sub_lint != "" && line ~ /^level[[:space:]]*=/) {
        if (sub_lint ~ allow_attr) {
          if (line ~ /=[[:space:]]*"(warn|deny|forbid)"/) has_allow_attr = 1
          else bad = "allow_attributes must be warn/deny/forbid"
        } else if (sub_lint ~ guarded && line ~ /=[[:space:]]*"allow"/) {
          bad = "forbidden allow level in " section
        }
        next
      }
      if (section == "[workspace.lints]" || section == "[workspace.lints.clippy]") {
        key = line
        sub(/[[:space:]]*=.*$/, "", key)
        if (section == "[workspace.lints]") {
          if (key !~ /^clippy\./) next
          sub(/^clippy\./, "", key)
        }
        lint_name = key
        sub(/\.level$/, "", lint_name)
        if (lint_name ~ allow_attr) {
          if (line ~ /=[[:space:]]*"(warn|deny|forbid)"/ || line ~ /level[[:space:]]*=[[:space:]]*"(warn|deny|forbid)"/) {
            has_allow_attr = 1
          } else {
            bad = "allow_attributes must be warn/deny/forbid"
          }
        }
        if (lint_name ~ guarded) {
          if (line ~ /=[[:space:]]*"allow"/ || line ~ /level[[:space:]]*=[[:space:]]*"allow"/) {
            bad = "forbidden allow level in " section ": " line
          }
        }
      }
    }
    END {
      if (bad != "") { print bad; exit 1 }
      if (!has_allow_attr) { print "missing allow_attributes in [workspace.lints.clippy]"; exit 1 }
    }
  ' "$1"
}

check_crate_lint_inheritance() {
  awk "$TOML_STRIP_COMMENT_AWK"'
    {
      line = strip_toml_comment($0)
      gsub(/^[[:space:]]+|[[:space:]]+$/, "", line)
      if (line == "") next
      if (line ~ /^\[/) {
        section = line
        if (section ~ /^\[lints\./) {
          bad = "crate-local lint override section not allowed: " section
        }
        next
      }
      if (section == "[lints]") {
        if (line ~ /^workspace[[:space:]]*=[[:space:]]*true$/) has_workspace = 1
        else bad = "unexpected [lints] entry: " line
      } else if (section == "" && line ~ /^lints\./) {
        if (line ~ /^lints\.workspace[[:space:]]*=[[:space:]]*true$/) has_workspace = 1
        else bad = "unexpected top-level lints entry: " line
      }
    }
    END {
      if (bad != "") { print bad; exit 1 }
      if (!has_workspace) { print "missing [lints] workspace = true"; exit 1 }
    }
  ' "$1"
}

manifest_fixture="$(mktemp)"
cat >"$manifest_fixture" <<'EOF'
[workspace.lints.clippy]
allow_attributes = "warn"
disallowed_methods = { level = "allow", priority = 1 }
EOF
if check_workspace_lint_manifest "$manifest_fixture" >/dev/null 2>&1; then
  rm -f "$manifest_fixture"
  fail 'workspace lint manifest guard self-test failed to reject disallowed_methods = allow'
fi
cat >"$manifest_fixture" <<'EOF'
[workspace.lints.clippy]
allow_attributes = "warn"
[workspace.lints.clippy.disallowed_types]
level = "allow"
EOF
if check_workspace_lint_manifest "$manifest_fixture" >/dev/null 2>&1; then
  rm -f "$manifest_fixture"
  fail 'workspace lint manifest guard self-test failed to reject subtable disallowed_types = allow'
fi
cat >"$manifest_fixture" <<'EOF'
[lints]
workspace = true
[lints.clippy]
disallowed_methods = "allow"
EOF
if check_crate_lint_inheritance "$manifest_fixture" >/dev/null 2>&1; then
  rm -f "$manifest_fixture"
  fail 'crate lint inheritance guard self-test failed to reject [lints.clippy]'
fi
rm -f "$manifest_fixture"

if ! manifest_err="$(check_workspace_lint_manifest "$root/Cargo.toml")"; then
  fail "Cargo.toml: $manifest_err"
fi
for crate_manifest in crates/api/Cargo.toml crates/bot/Cargo.toml; do
  if ! manifest_err="$(check_crate_lint_inheritance "$root/$crate_manifest")"; then
    fail "$crate_manifest: $manifest_err"
  fi
done
echo 'API and bot Clippy DB service-boundary configs pass'

scoped_config='\<(ConfigurationScope|ConfigurationWriteScope|patch_enrolled_settings|copy_enrolled_guild_config|(upsert|delete)_enrolled_(rule|command|template)|(add|delete)_enrolled_badword)\>'
while IFS= read -r -d '' path; do
  rel="${path#"$root"/}"
  case "$rel" in
    src/db/*) continue ;;
  esac
  if grep -Eq -- "$scoped_config" "$path"; then
    fail "Captured configuration outside the DB/API boundary: $rel"
  fi
done < <(find "$root/src" -name '*.rs' -print0 | sort -z)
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
