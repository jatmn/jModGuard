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

# Display clipping (`Chars::take`, including prefix-preserving adapters) is
# enforced with full type resolution by the repo-owned Dylint `scalar_clip` lint
# (`-F scalar_clip` in `scripts/dylint.sh`). Here we scan Rust sources for inner
# `#![allow(...)]` attributes skipped by Clippy's `allow_attributes` lint.
inner_allow_hits() {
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
    FNR == 1 { inner_prefix = 0; in_inner_attr = 0; inner_depth = 0; ntok = 0; block_depth = 0; in_string = 0; in_raw = 0; raw_need = 0 }
    {
      code = strip_code($0)
      if (code ~ /^[[:space:]]*$/) next
      scan_inner_allow(code, FILENAME, FNR)
    }
    END { exit bad ? 1 : 0 }
  ' "$@"
}

inner_allow_fixture="$(mktemp)"
cat >"$inner_allow_fixture" <<'EOF'
/// #![allow(unused)] in doc comment
/** outer /* inner */ #![allow(unused)] still doc */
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
inner_allow_past="$(inner_allow_hits "$inner_allow_fixture" || true)"
rm -f "$inner_allow_fixture"
# 3, 4, and 7 are single-line and multiline inner #![allow(...)] attributes;
# 10 is #![r#allow(...)]; 11, 12, 16, and 18 are single-line, raw-identifier,
# multiline, and nested #![cfg_attr(..., allow(...))] attributes.
# 1-2 (comments), 9 and 19-23 (distinct identifiers, predicate-only `allow`,
# scoped tool paths, and raw-string docs) must not match.
inner_allow_lines="$(printf '%s\n' "$inner_allow_past" | cut -d: -f2 | paste -sd, -)"
if [ "$inner_allow_lines" != "3,4,7,10,11,12,16,18" ]; then
  printf '%s\n' "$inner_allow_past" >&2
  fail "inner-allow check no longer rejects expected fixtures (lines: ${inner_allow_lines:-none})"
fi
rust_tree=()
while IFS= read -r path; do
  # tools/dylint edits do not select the boundaries group. Scanning them
  # would fail a later full run after those PR checks had passed.
  case "$path" in
    vendor/*|tools/*) continue ;;
  esac
  rust_tree+=("$path")
done < <(git ls-files '*.rs')
if [ "${#rust_tree[@]}" -eq 0 ]; then
  fail 'inner-allow check found no Rust sources'
fi
inner_allow_now="$(inner_allow_hits "${rust_tree[@]}" || true)"
if [ -n "$inner_allow_now" ]; then
  printf '%s\n' "$inner_allow_now" >&2
  fail 'inner-allow check failed'
fi
echo 'No inner #![allow(...)] attributes in workspace Rust sources'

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

# Ratchet untyped `Json<Value>` / `Json<serde_json::Value>` success responses in
# `crates/api/src/web/`. Every newly added or already-typed web module is capped
# at 0; legacy files are capped at their current count and must be lowered as
# handlers are migrated to typed `Serialize` structs with wire contracts.
untyped_web_json_hits() {
  awk "$RUST_STRIP_CODE_AWK"'
    function is_ident(t) {
      return (t ~ /^[[:alpha:]_][[:alnum:]_]*$/)
    }
    function match_delim(start, limit, open_ch, close_ch,    i, d) {
      d = 0
      for (i = start; i <= limit; i++) {
        if (tok[i] == open_ch) d++
        else if (tok[i] == close_ch) {
          d--
          if (d == 0) return i
        }
      }
      return 0
    }
    function find_top_comma(s, e,    i, ad, pd, bd) {
      ad = 0; pd = 0; bd = 0
      for (i = s; i <= e; i++) {
        if (tok[i] == "<") ad++
        else if (tok[i] == ">") { if (ad > 0) ad-- }
        else if (tok[i] == "(") pd++
        else if (tok[i] == ")") { if (pd > 0) pd-- }
        else if (tok[i] == "[") bd++
        else if (tok[i] == "]") { if (bd > 0) bd-- }
        else if (tok[i] == "," && ad == 0 && pd == 0 && bd == 0) return i
      }
      return 0
    }
    function path_tail_idx(s, e,    i) {
      i = s
      if (i <= e && tok[i] == "::") i++
      if (i > e || !is_ident(tok[i])) return 0
      while (i + 2 <= e && tok[i + 1] == "::" && is_ident(tok[i + 2])) {
        i += 2
      }
      return i
    }
    function is_exact_path_in(s, e, set_arr,    tail) {
      tail = path_tail_idx(s, e)
      return (tail == e && (tok[tail] in set_arr))
    }
    function is_generic_path_in(s, e, set_arr,    tail, close_gt) {
      tail = path_tail_idx(s, e)
      if (!tail || !(tok[tail] in set_arr)) return 0
      if (tail == e) return 1
      if (tok[tail + 1] == "<") {
        close_gt = match_delim(tail + 1, e, "<", ">")
        return (close_gt == e)
      }
      return 0
    }
    function contains_val_name(s, e,    i) {
      for (i = s; i <= e; i++) {
        if ((tok[i] in val_names) && (i == e || tok[i + 1] != "::")) return 1
      }
      return 0
    }
    function is_json_value_expr(s, e,    tail, close_gt) {
      tail = path_tail_idx(s, e)
      if (!tail || !(tok[tail] in json_names)) return 0
      if (tail + 1 > e || tok[tail + 1] != "<") return 0
      close_gt = match_delim(tail + 1, e, "<", ">")
      if (close_gt != e) return 0
      return contains_val_name(tail + 2, close_gt - 1)
    }
    function is_bare_status_json_value_tuple(s, e,    comma, st_tail) {
      if (e - s < 4 || tok[s] != "(" || tok[e] != ")") return 0
      if (match_delim(s, e, "(", ")") != e) return 0
      comma = find_top_comma(s + 1, e - 1)
      if (!comma) return 0
      if (find_top_comma(comma + 1, e - 1)) return 0
      st_tail = path_tail_idx(s + 1, comma - 1)
      if (st_tail != comma - 1 || tok[st_tail] != "StatusCode") return 0
      return is_json_value_expr(comma + 1, e - 1)
    }
    function is_untyped_json_success(s, e, allow_err_tuple,    tail, close_gt, comma, i) {
      while (s <= e && tok[s] == "(" && tok[e] == ")" && match_delim(s, e, "(", ")") == e && !find_top_comma(s + 1, e - 1)) {
        s++; e--
      }
      if (s > e) return 0
      tail = path_tail_idx(s, e)
      if (tail && (tok[tail] in result_aliases) && tail + 1 <= e && tok[tail + 1] == "<") {
        close_gt = match_delim(tail + 1, e, "<", ">")
        if (close_gt == e) {
          comma = find_top_comma(tail + 2, close_gt - 1)
          if (comma) {
            return is_untyped_json_success(tail + 2, comma - 1, 0)
          }
          return is_untyped_json_success(tail + 2, close_gt - 1, 0)
        }
      }
      if (allow_err_tuple) {
        if (is_bare_status_json_value_tuple(s, e)) return 0
        if (is_exact_path_in(s, e, error_tuple_aliases)) return 0
      }
      for (i = s; i <= e; i++) {
        if ((tok[i] in result_aliases) && i + 1 <= e && tok[i + 1] == "<") {
          close_gt = match_delim(i + 1, e, "<", ">")
          if (close_gt) {
            comma = find_top_comma(i + 2, close_gt - 1)
            if (comma) {
              if (is_untyped_json_success(i + 2, comma - 1, 0)) return 1
              i = close_gt
              continue
            }
          }
        }
        if ((tok[i] in untyped_aliases) && (i == e || tok[i + 1] != "::")) return 1
        if (!allow_err_tuple && (tok[i] in error_tuple_aliases) && (i == e || tok[i + 1] != "::")) return 1
        if ((tok[i] in json_names) && i + 1 <= e && tok[i + 1] == "<") {
          close_gt = match_delim(i + 1, e, "<", ">")
          if (close_gt && contains_val_name(i + 2, close_gt - 1)) return 1
        }
      }
      return 0
    }
    function tokenize_line(code, lineno,    i, n, c, start, word) {
      n = length(code)
      i = 1
      while (i <= n) {
        c = substr(code, i, 1)
        if (c ~ /[[:space:]]/) { i++; continue }
        if (substr(code, i, 2) == "->") {
          tok[++ntok] = "->"; tline[ntok] = lineno; i += 2; continue
        }
        if (substr(code, i, 2) == "::") {
          tok[++ntok] = "::"; tline[ntok] = lineno; i += 2; continue
        }
        if (substr(code, i, 2) == "r#" && i + 2 <= n && substr(code, i + 2, 1) ~ /[[:alpha:]_]/) {
          i += 2
          start = i
          while (i <= n && substr(code, i, 1) ~ /[[:alnum:]_]/) i++
          word = substr(code, start, i - start)
          tok[++ntok] = word; tline[ntok] = lineno; continue
        }
        if (c ~ /[[:alpha:]_]/) {
          start = i
          while (i <= n && substr(code, i, 1) ~ /[[:alnum:]_]/) i++
          word = substr(code, start, i - start)
          tok[++ntok] = word; tline[ntok] = lineno; continue
        }
        tok[++ntok] = c; tline[ntok] = lineno; i++
      }
    }
    function analyze_file(fname,    k, j, brace_depth, skip_depth, pending_cfg_test, pending_base, attr_end,
                          semi, ta_count, ta_idx, changed, name, rhs_s, rhs_e, q, ad, pd, bd,
                          is_pub, is_async, p, ret_s, ret_e, allow_err) {
      if (fname == "" || ntok == 0) return
      split("", skip_tok)
      brace_depth = 0; skip_depth = 0; pending_cfg_test = 0; pending_base = 0
      for (k = 1; k <= ntok; k++) {
        if (skip_depth > 0) {
          skip_tok[k] = 1
          if (tok[k] == "{") brace_depth++
          else if (tok[k] == "}") {
            brace_depth--
            if (brace_depth < skip_depth) skip_depth = 0
          }
          continue
        }
        if (tok[k] == "#" && k + 1 <= ntok && tok[k + 1] == "[") {
          attr_end = match_delim(k + 1, ntok, "[", "]")
          if (attr_end) {
            if (pending_cfg_test) {
              for (j = k; j <= attr_end; j++) skip_tok[j] = 1
            } else if (attr_end == k + 6 && tok[k + 2] == "cfg" && tok[k + 3] == "(" && tok[k + 4] == "test" && tok[k + 5] == ")") {
              pending_cfg_test = 1
              pending_base = brace_depth
              for (j = k; j <= attr_end; j++) skip_tok[j] = 1
            }
            k = attr_end
            continue
          }
        }
        if (pending_cfg_test) {
          skip_tok[k] = 1
          if (tok[k] == "{") {
            brace_depth++
            if (brace_depth == pending_base + 1) {
              skip_depth = brace_depth
              pending_cfg_test = 0
            }
          } else if (tok[k] == "}") {
            brace_depth--
            if (brace_depth < pending_base) pending_cfg_test = 0
          } else if (tok[k] == ";" && brace_depth == pending_base) {
            pending_cfg_test = 0
          }
          continue
        }
        if (tok[k] == "{") brace_depth++
        else if (tok[k] == "}") { if (brace_depth > 0) brace_depth-- }
      }

      split("", val_names); val_names["Value"] = 1
      split("", json_names); json_names["Json"] = 1
      split("", result_aliases); result_aliases["Result"] = 1
      split("", untyped_aliases)
      split("", error_tuple_aliases)

      # Pass 1A: collect `use ... as ...` aliases.
      for (k = 1; k <= ntok; k++) {
        if (skip_tok[k] || tok[k] != "use") continue
        semi = k + 1
        while (semi <= ntok && tok[semi] != ";") semi++
        for (j = k + 2; j < semi; j++) {
          if (tok[j] == "as" && j + 1 < semi && is_ident(tok[j - 1]) && is_ident(tok[j + 1])) {
            if (tok[j - 1] in val_names) val_names[tok[j + 1]] = 1
            if (tok[j - 1] in json_names) json_names[tok[j + 1]] = 1
            if (tok[j - 1] in result_aliases) result_aliases[tok[j + 1]] = 1
          }
        }
        k = semi
      }

      # Pass 1B: collect `type Alias = ...;` declarations and resolve to fixed point.
      ta_count = 0
      split("", ta_name); split("", ta_s); split("", ta_e); split("", ta_gen)
      for (k = 1; k <= ntok; k++) {
        if (skip_tok[k] || tok[k] != "type" || k + 1 > ntok || !is_ident(tok[k + 1])) continue
        name = tok[k + 1]
        q = k + 2
        ta_gen[ta_count + 1] = 0
        if (q <= ntok && tok[q] == "<") {
          q = match_delim(q, ntok, "<", ">")
          if (!q) continue
          ta_gen[ta_count + 1] = 1
          q++
        }
        if (q > ntok || tok[q] != "=") continue
        rhs_s = q + 1
        ad = 0; pd = 0; bd = 0
        q = rhs_s
        while (q <= ntok) {
          if (tok[q] == "<") ad++
          else if (tok[q] == ">") { if (ad > 0) ad-- }
          else if (tok[q] == "(") pd++
          else if (tok[q] == ")") { if (pd > 0) pd-- }
          else if (tok[q] == "[") bd++
          else if (tok[q] == "]") { if (bd > 0) bd-- }
          else if (tok[q] == ";" && ad == 0 && pd == 0 && bd == 0) break
          q++
        }
        rhs_e = q - 1
        if (rhs_s <= rhs_e) {
          ta_count++
          ta_name[ta_count] = name
          ta_s[ta_count] = rhs_s
          ta_e[ta_count] = rhs_e
        }
        k = q
      }
      do {
        changed = 0
        for (ta_idx = 1; ta_idx <= ta_count; ta_idx++) {
          name = ta_name[ta_idx]
          rhs_s = ta_s[ta_idx]
          rhs_e = ta_e[ta_idx]
          if (!ta_gen[ta_idx] && !(name in val_names) && is_exact_path_in(rhs_s, rhs_e, val_names)) {
            val_names[name] = 1; changed = 1
          }
          if (ta_gen[ta_idx] && !(name in json_names) && is_generic_path_in(rhs_s, rhs_e, json_names)) {
            json_names[name] = 1; changed = 1
          }
          if (!(name in error_tuple_aliases) && is_bare_status_json_value_tuple(rhs_s, rhs_e)) {
            error_tuple_aliases[name] = 1; changed = 1
          } else if (!(name in error_tuple_aliases) && !(name in untyped_aliases) && is_untyped_json_success(rhs_s, rhs_e, 0)) {
            untyped_aliases[name] = 1; changed = 1
          } else if (ta_gen[ta_idx] && !(name in untyped_aliases) && !(name in result_aliases) && is_generic_path_in(rhs_s, rhs_e, result_aliases)) {
            result_aliases[name] = 1; changed = 1
          }
        }
      } while (changed)

      # Pass 2: inspect `fn <ident>(...) -> <Ret>` signatures.
      for (k = 1; k <= ntok; k++) {
        if (skip_tok[k] || tok[k] != "fn" || k + 1 > ntok || !is_ident(tok[k + 1])) continue
        is_pub = 0; is_async = 0
        p = k - 1
        while (p >= 1) {
          if (tok[p] == "async") { is_async = 1; p-- }
          else if (tok[p] == "unsafe" || tok[p] == "const" || tok[p] == "extern") { p-- }
          else if (tok[p] == "pub") { is_pub = 1; p-- }
          else if (tok[p] == ")") {
            j = p - 1; pd = 1
            while (j >= 1 && pd > 0) {
              if (tok[j] == ")") pd++
              else if (tok[j] == "(") pd--
              j--
            }
            if (j >= 1 && tok[j] == "pub") { is_pub = 1; p = j - 1 }
            else break
          } else break
        }
        q = k + 2
        if (q <= ntok && tok[q] == "<") {
          q = match_delim(q, ntok, "<", ">")
          if (!q) continue
          q++
        }
        if (q > ntok || tok[q] != "(") continue
        q = match_delim(q, ntok, "(", ")")
        if (!q) continue
        q++
        if (q > ntok || tok[q] != "->") continue
        ret_s = q + 1
        ad = 0; pd = 0; bd = 0
        q = ret_s
        while (q <= ntok) {
          if (tok[q] == "<") ad++
          else if (tok[q] == ">") { if (ad > 0) ad-- }
          else if (tok[q] == "(") pd++
          else if (tok[q] == ")") { if (pd > 0) pd-- }
          else if (tok[q] == "[") bd++
          else if (tok[q] == "]") { if (bd > 0) bd-- }
          else if (ad == 0 && pd == 0 && bd == 0 && (tok[q] == "{" || tok[q] == ";" || tok[q] == "where")) break
          q++
        }
        ret_e = q - 1
        allow_err = (!is_pub && !is_async) ? 1 : 0
        if (ret_s <= ret_e && is_untyped_json_success(ret_s, ret_e, allow_err)) {
          printf "%s:%d:%s\n", fname, tline[k], tok[k + 1]
        }
      }
    }
    FNR == 1 {
      if (prev_file != "") analyze_file(prev_file)
      prev_file = FILENAME
      ntok = 0
      block_depth = 0; in_string = 0; in_raw = 0; raw_need = 0
    }
    {
      code = strip_code($0)
      if (code ~ /^[[:space:]]*$/) next
      tokenize_line(code, FNR)
    }
    END {
      if (prev_file != "") analyze_file(prev_file)
    }
  ' "$@"
}

untyped_json_fixture="$(mktemp)"
cat >"$untyped_json_fixture" <<'EOF'
use serde_json::{Value as DynVal};
use axum::Json as AxumJson;
type LocalReply = Result<Json<Value>, ApiError>;
type SneakyReply<E> = Result<Json<Value>, E>;
type TypedReply = Result<Response, (StatusCode, Json<Value>)>;
type ErrTuple = (StatusCode, Json<Value>);
/// async fn in_doc() -> ApiResult<Json<Value>> {}
const TEXT: &str = "fn in_str() -> ApiResult<Json<Value>> {}";
fn error() -> (StatusCode, Json<Value>) { todo!() }
fn err_alias() -> ErrTuple { todo!() }
async fn typed_ok() -> Result<Json<Typed>, (StatusCode, Json<Value>)> { todo!() }
async fn typed_reply_ok() -> TypedReply { todo!() }
async fn direct_untyped() -> ApiResult<Json<Value>> { todo!() }
pub async fn multi_line_untyped() -> ApiResult<
    (StatusCode, axum::Json<serde_json::Value>),
> { todo!() }
async fn aliased_untyped() -> ApiResult<AxumJson<DynVal>> { todo!() }
async fn via_reply_alias() -> LocalReply { todo!() }
async fn via_generic_untyped_alias() -> SneakyReply<ApiError> { todo!() }
async fn async_tuple_untyped() -> (StatusCode, Json<Value>) { todo!() }
fn bare_json_untyped() -> Json<serde_json::Value> { todo!() }
#[cfg(test)]
mod tests {
    async fn test_only() -> ApiResult<Json<Value>> { todo!() }
}
pub async fn after_cfg_test() -> ApiResult<Json<serde_json::Value>> { todo!() }
EOF
untyped_json_self="$(untyped_web_json_hits "$untyped_json_fixture" | awk -F: '{ print $2 ":" $3 }' | paste -sd, -)"
rm -f "$untyped_json_fixture"
if [[ "$untyped_json_self" != "13:direct_untyped,14:multi_line_untyped,17:aliased_untyped,18:via_reply_alias,19:via_generic_untyped_alias,20:async_tuple_untyped,21:bare_json_untyped,26:after_cfg_test" ]]; then
  fail "untyped web JSON ratchet scanner self-test failed (hits: ${untyped_json_self:-none})"
fi

declare -A web_untyped_json_caps=(
  ["crates/api/src/web/api.rs"]=35
  ["crates/api/src/web/deletions.rs"]=17
  ["crates/api/src/web/cases.rs"]=9
  ["crates/api/src/web/backups.rs"]=7
  ["crates/api/src/web/members.rs"]=5
  ["crates/api/src/web/updates.rs"]=6
  ["crates/api/src/web/recovery.rs"]=4
  ["crates/api/src/web/platform.rs"]=2
  ["crates/api/src/web/usage.rs"]=2
  ["crates/api/src/web/directory.rs"]=1
)

web_prod_rs=()
while IFS= read -r -d '' path; do
  base="$(basename "$path")"
  case "$base" in
    *_tests.rs|tests.rs) continue ;;
  esac
  web_prod_rs+=("$path")
done < <(find "$root/crates/api/src/web" -name '*.rs' -print0 | sort -z)

if [ "${#web_prod_rs[@]}" -eq 0 ]; then
  fail 'untyped web JSON ratchet found no crates/api/src/web production Rust files'
fi

for cap_rel in "${!web_untyped_json_caps[@]}"; do
  if [[ ! -f "$root/$cap_rel" ]]; then
    fail "Stale untyped Json<Value> cap entry for missing file: $cap_rel (remove it from scripts/check-service-boundaries.sh)"
  fi
done

declare -A web_untyped_json_counts=()
while IFS= read -r hit; do
  [[ -z "$hit" ]] && continue
  hit_file="${hit%%:*}"
  rel="${hit_file#"$root"/}"
  web_untyped_json_counts["$rel"]=$(( ${web_untyped_json_counts["$rel"]:-0} + 1 ))
done < <(untyped_web_json_hits "${web_prod_rs[@]}")

web_untyped_total=0
for path in "${web_prod_rs[@]}"; do
  rel="${path#"$root"/}"
  count="${web_untyped_json_counts["$rel"]:-0}"
  cap="${web_untyped_json_caps["$rel"]:-0}"
  web_untyped_total=$((web_untyped_total + count))
  if (( count > cap )); then
    fail "Untyped Json<Value> response ratchet exceeded in ${rel} (${count} > cap ${cap}); return a typed Serialize struct with a wire contract instead"
  fi
  if (( count < cap )); then
    fail "Untyped Json<Value> response count dropped in ${rel} (${count} < cap ${cap}); lower its cap in scripts/check-service-boundaries.sh to lock in progress"
  fi
done
echo "Web API untyped Json<Value> ratchet passes (${web_untyped_total} legacy handlers across ${#web_untyped_json_caps[@]} files; all other modules locked at 0)"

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
  # Prefer --offline when ~/.cargo/registry is already populated, but fall back
  # to locked online resolution when boundaries runs alone on a cold CI cache.
  if ! output="$(
    cargo tree --locked --offline -p "$package" "${flags[@]}" \
      --edges normal,build --prefix none --format '{p}' 2>/dev/null
  )"; then
    output="$(
      cargo tree --locked -p "$package" "${flags[@]}" \
        --edges normal,build --prefix none --format '{p}'
    )"
  fi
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
