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

# Discover external submodules proven to be declared solely under `#[cfg(test)]`
# (never skipping files by basename alone).
cfg_test_external_mods() {
  awk "$RUST_STRIP_CODE_AWK"'
    function is_ident(t) { return (t ~ /^[[:alpha:]_][[:alnum:]_]*$/) }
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
    function tokenize_line(code,    i, n, c, start, word) {
      n = length(code)
      i = 1
      while (i <= n) {
        c = substr(code, i, 1)
        if (c ~ /[[:space:]]/) { i++; continue }
        if (substr(code, i, 2) == "::") { tok[++ntok] = "::"; i += 2; continue }
        if (substr(code, i, 2) == "r#" && i + 2 <= n && substr(code, i + 2, 1) ~ /[[:alpha:]_]/) {
          i += 2; start = i
          while (i <= n && substr(code, i, 1) ~ /[[:alnum:]_]/) i++
          tok[++ntok] = substr(code, start, i - start); continue
        }
        if (c ~ /[[:alpha:]_]/) {
          start = i
          while (i <= n && substr(code, i, 1) ~ /[[:alnum:]_]/) i++
          tok[++ntok] = substr(code, start, i - start); continue
        }
        tok[++ntok] = c; i++
      }
    }
    function mod_base_dir(fname,    dir, base) {
      dir = fname
      sub(/\/[^\/]+$/, "", dir)
      base = fname
      sub(/^.*\//, "", base)
      if (base == "mod.rs" || base == "lib.rs" || base == "main.rs") return dir
      sub(/\.rs$/, "", base)
      return dir "/" base
    }
    function analyze_mods(fname,    k, j, brace_depth, skip_depth, pending_cfg_test, pending_base, attr_end,
                          in_test, q, mname, base_dir, t1, t2) {
      if (fname == "" || ntok == 0) return
      base_dir = mod_base_dir(fname)
      brace_depth = 0; skip_depth = 0; pending_cfg_test = 0; pending_base = 0
      for (k = 1; k <= ntok; k++) {
        if (tok[k] == "#" && k + 1 <= ntok && tok[k + 1] == "[") {
          attr_end = match_delim(k + 1, ntok, "[", "]")
          if (attr_end) {
            if (skip_depth == 0 && !pending_cfg_test && attr_end == k + 6 \
                && tok[k + 2] == "cfg" && tok[k + 3] == "(" && tok[k + 4] == "test" && tok[k + 5] == ")") {
              pending_cfg_test = 1
              pending_base = brace_depth
            }
            k = attr_end
            continue
          }
        }
        if (tok[k] == "mod" && k + 2 <= ntok && is_ident(tok[k + 1]) && tok[k + 2] == ";") {
          in_test = (skip_depth > 0 || pending_cfg_test) ? 1 : 0
          mname = tok[k + 1]
          t1 = base_dir "/" mname ".rs"
          t2 = base_dir "/" mname "/mod.rs"
          if (in_test) {
            cfg_test_target[t1] = 1
            cfg_test_target[t2] = 1
          } else {
            prod_target[t1] = 1
            prod_target[t2] = 1
          }
          if (pending_cfg_test && brace_depth == pending_base) pending_cfg_test = 0
          k += 2
          continue
        }
        if (tok[k] == "{") {
          brace_depth++
          if (skip_depth == 0 && pending_cfg_test && brace_depth == pending_base + 1) {
            skip_depth = brace_depth
            pending_cfg_test = 0
          }
          continue
        }
        if (tok[k] == "}") {
          if (brace_depth > 0) brace_depth--
          if (skip_depth > 0 && brace_depth < skip_depth) skip_depth = 0
          if (pending_cfg_test && brace_depth < pending_base) pending_cfg_test = 0
          continue
        }
        if (tok[k] == ";" && pending_cfg_test && brace_depth == pending_base) {
          pending_cfg_test = 0
        }
      }
    }
    FNR == 1 {
      if (prev_file != "") analyze_mods(prev_file)
      prev_file = FILENAME
      ntok = 0
      block_depth = 0; in_string = 0; in_raw = 0; raw_need = 0
    }
    {
      code = strip_code($0)
      if (code ~ /^[[:space:]]*$/) next
      tokenize_line(code)
    }
    END {
      if (prev_file != "") analyze_mods(prev_file)
      for (t in cfg_test_target) {
        if (!(t in prod_target)) print t
      }
    }
  ' "$@"
}

# Ratchet untyped `Json<Value>` / `Json<serde_json::Value>` success responses in
# `crates/api/src/web/`. Checks both declared return types (including cross-file
# imported aliases and generic wrappers such as `type JsonResult<T> = Result<Json<T>, E>`)
# and `Response` / `impl IntoResponse` handler bodies that construct untyped
# `Json(json!(...))` / `Json::<Value>(...)` success responses. Every newly added
# or already-typed web module is capped at 0; legacy files are capped at their
# exact current count and must be lowered as handlers are migrated to typed
# `Serialize` structs with wire contracts.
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
    function mod_key_for_path(p,    subp, idx) {
      idx = index(p, "/web/")
      if (idx > 0) {
        subp = substr(p, idx + 1)
      } else {
        subp = p
        sub(/^.*\//, "", subp)
      }
      sub(/\/mod\.rs$/, "", subp)
      sub(/\.rs$/, "", subp)
      gsub(/\//, "::", subp)
      return subp
    }
    function resolve_mod_prefix(f, prefix_str,    nsegs, segs, cur, i, cand) {
      if (prefix_str == "") return fmod[f]
      nsegs = split(prefix_str, segs, "::")
      cur = fmod[f]
      i = 1
      if (segs[1] == "crate") {
        if (nsegs >= 2 && segs[2] == "web") {
          cur = "web"
          i = 3
        } else {
          return ""
        }
      } else if (segs[1] == "self") {
        i = 2
      } else if (segs[1] == "super") {
        while (i <= nsegs && segs[i] == "super") {
          if (index(cur, "::") == 0) return ""
          sub(/::[^:]+$/, "", cur)
          i++
        }
      } else if ((f SUBSEP segs[1]) in mod_alias) {
        cur = mod_alias[f, segs[1]]
        i = 2
      } else {
        cand = cur "::" segs[1]
        if (cand in mod_to_file) {
          cur = cand
          i = 2
        } else {
          return ""
        }
      }
      while (i <= nsegs) {
        cur = cur "::" segs[i]
        i++
      }
      return cur
    }
    function resolve_item_file(f, s, tail,    i, prefix, target_mod) {
      if (s == tail) return f
      prefix = ""
      i = s
      if (tok[i] == "::") i++
      while (i + 2 <= tail && tok[i + 1] == "::") {
        prefix = (prefix == "" ? tok[i] : prefix "::" tok[i])
        i += 2
      }
      if (prefix == "") return f
      target_mod = resolve_mod_prefix(f, prefix)
      if (target_mod != "" && (target_mod in mod_to_file)) {
        return mod_to_file[target_mod]
      }
      return f
    }
    function parse_use_tree(f, s, e, prefix,    i, ad, pd, bd, seg_s, seg_e, cur_p, open_b, close_b, alias_pos, orig, loc, target_mod, target_f) {
      while (s <= e && (tok[s] == "::" || tok[s] == ",")) s++
      while (e >= s && tok[e] == ",") e--
      if (s > e) return
      # Split top-level comma-separated items inside braces if any.
      ad = 0; pd = 0; bd = 0
      seg_s = s
      for (i = s; i <= e + 1; i++) {
        if (i <= e) {
          if (tok[i] == "{") bd++
          else if (tok[i] == "}") { if (bd > 0) bd-- }
          else if (tok[i] == "(") pd++
          else if (tok[i] == ")") { if (pd > 0) pd-- }
        }
        if (i == e + 1 || (bd == 0 && pd == 0 && tok[i] == ",")) {
          seg_e = i - 1
          if (seg_s <= seg_e && seg_e < e) {
            parse_use_tree(f, seg_s, seg_e, prefix)
            seg_s = i + 1
          } else if (seg_s <= seg_e && seg_s > s) {
            parse_use_tree(f, seg_s, seg_e, prefix)
            return
          }
        }
      }
      # Check for `{ ... }` group at the end of a path.
      open_b = 0
      for (i = s; i <= e; i++) {
        if (tok[i] == "{") { open_b = i; break }
      }
      if (open_b > 0) {
        close_b = match_delim(open_b, e, "{", "}")
        if (!close_b) return
        cur_p = prefix
        for (i = s; i < open_b; i++) {
          if (is_ident(tok[i])) cur_p = (cur_p == "" ? tok[i] : cur_p "::" tok[i])
        }
        parse_use_tree(f, open_b + 1, close_b - 1, cur_p)
        return
      }
      # Single leaf: `[path::]orig [as loc]` or `[path::]*`
      alias_pos = 0
      for (i = s; i <= e; i++) {
        if (tok[i] == "as") { alias_pos = i; break }
      }
      if (alias_pos > s && alias_pos + 1 <= e && is_ident(tok[alias_pos + 1])) {
        loc = tok[alias_pos + 1]
        e = alias_pos - 1
      } else {
        loc = ""
      }
      if (s > e) return
      if (tok[e] == "*") {
        cur_p = prefix
        for (i = s; i < e; i++) {
          if (is_ident(tok[i])) cur_p = (cur_p == "" ? tok[i] : cur_p "::" tok[i])
        }
        if (cur_p != "") {
          use_count++
          use_file[use_count] = f
          use_prefix[use_count] = cur_p
          use_orig[use_count] = "*"
          use_loc[use_count] = "*"
        }
        return
      }
      orig = tok[e]
      if (!is_ident(orig)) return
      cur_p = prefix
      for (i = s; i < e; i++) {
        if (is_ident(tok[i])) cur_p = (cur_p == "" ? tok[i] : cur_p "::" tok[i])
      }
      if (orig == "self") {
        if (cur_p == "") return
        orig = cur_p
        sub(/^.*::/, "", orig)
        if (loc == "") loc = orig
        target_mod = resolve_mod_prefix(f, cur_p)
        if (target_mod != "") mod_alias[f, loc] = target_mod
        return
      }
      if (loc == "") loc = orig
      use_count++
      use_file[use_count] = f
      use_prefix[use_count] = cur_p
      use_orig[use_count] = orig
      use_loc[use_count] = loc
      # Record module alias if the imported path points to a web module.
      target_mod = resolve_mod_prefix(f, cur_p == "" ? orig : cur_p "::" orig)
      if (target_mod != "" && (target_mod in mod_to_file)) {
        mod_alias[f, loc] = target_mod
      }
    }
    function copy_symbol_props(src_f, src_name, dst_f, dst_name,    c) {
      c = 0
      if (((src_f SUBSEP src_name) in val_names) && !((dst_f SUBSEP dst_name) in val_names)) {
        val_names[dst_f, dst_name] = 1; c = 1
      }
      if (((src_f SUBSEP src_name) in json_names) && !((dst_f SUBSEP dst_name) in json_names)) {
        json_names[dst_f, dst_name] = 1; c = 1
      }
      if (((src_f SUBSEP src_name) in untyped_aliases) && !((dst_f SUBSEP dst_name) in untyped_aliases)) {
        untyped_aliases[dst_f, dst_name] = 1; c = 1
      }
      if (((src_f SUBSEP src_name) in error_tuple_aliases) && !((dst_f SUBSEP dst_name) in error_tuple_aliases)) {
        error_tuple_aliases[dst_f, dst_name] = 1; c = 1
      }
      if (((src_f SUBSEP src_name) in response_aliases) && !((dst_f SUBSEP dst_name) in response_aliases)) {
        response_aliases[dst_f, dst_name] = 1; c = 1
      }
      if (((src_f SUBSEP src_name) in json_wrapper_param) && !((dst_f SUBSEP dst_name) in json_wrapper_param)) {
        json_wrapper_param[dst_f, dst_name] = json_wrapper_param[src_f, src_name]; c = 1
      }
      if (((src_f SUBSEP src_name) in result_ok_param) && !((dst_f SUBSEP dst_name) in result_ok_param)) {
        result_ok_param[dst_f, dst_name] = result_ok_param[src_f, src_name]; c = 1
      }
      return c
    }
    function nth_generic_arg(open_lt, close_gt, want_idx, bounds_out,    i, ad, pd, bd, cur_idx, seg_s) {
      cur_idx = 1
      seg_s = open_lt + 1
      ad = 0; pd = 0; bd = 0
      for (i = open_lt + 1; i <= close_gt; i++) {
        if (i < close_gt) {
          if (tok[i] == "<") ad++
          else if (tok[i] == ">") { if (ad > 0) ad-- }
          else if (tok[i] == "(") pd++
          else if (tok[i] == ")") { if (pd > 0) pd-- }
          else if (tok[i] == "[") bd++
          else if (tok[i] == "]") { if (bd > 0) bd-- }
        }
        if (i == close_gt || (ad == 0 && pd == 0 && bd == 0 && tok[i] == ",")) {
          if (cur_idx == want_idx) {
            bounds_out[1] = seg_s
            bounds_out[2] = i - 1
            return (seg_s <= i - 1)
          }
          cur_idx++
          seg_s = i + 1
        }
      }
      return 0
    }
    function is_exact_val(f, s, e,    tail, rf) {
      tail = path_tail_idx(s, e)
      if (tail != e) return 0
      rf = resolve_item_file(f, s, tail)
      return ((rf SUBSEP tok[tail]) in val_names)
    }
    function is_exact_err_tuple_alias(f, s, e,    tail, rf) {
      tail = path_tail_idx(s, e)
      if (tail != e) return 0
      rf = resolve_item_file(f, s, tail)
      return ((rf SUBSEP tok[tail]) in error_tuple_aliases)
    }
    function contains_val_name(f, s, e,    i, path_s, rf) {
      for (i = s; i <= e; i++) {
        if (is_ident(tok[i]) && (i == e || tok[i + 1] != "::")) {
          path_s = i
          while (path_s - 2 >= s && tok[path_s - 1] == "::" && is_ident(tok[path_s - 2])) path_s -= 2
          rf = resolve_item_file(f, path_s, i)
          if ((rf SUBSEP tok[i]) in val_names) return 1
        }
      }
      return 0
    }
    function is_json_value_expr(f, s, e,    tail, rf, close_gt) {
      tail = path_tail_idx(s, e)
      if (!tail) return 0
      rf = resolve_item_file(f, s, tail)
      if (!((rf SUBSEP tok[tail]) in json_names)) return 0
      if (tail + 1 > e || tok[tail + 1] != "<") return 0
      close_gt = match_delim(tail + 1, e, "<", ">")
      if (close_gt != e) return 0
      return contains_val_name(f, tail + 2, close_gt - 1)
    }
    function is_bare_status_json_value_tuple(f, s, e,    comma, st_tail) {
      if (e - s < 4 || tok[s] != "(" || tok[e] != ")") return 0
      if (match_delim(s, e, "(", ")") != e) return 0
      comma = find_top_comma(s + 1, e - 1)
      if (!comma) return 0
      if (find_top_comma(comma + 1, e - 1)) return 0
      st_tail = path_tail_idx(s + 1, comma - 1)
      if (st_tail != comma - 1 || tok[st_tail] != "StatusCode") return 0
      return is_json_value_expr(f, comma + 1, e - 1)
    }
    function mentions_response_type(f, s, e,    i, path_s, rf) {
      for (i = s; i <= e; i++) {
        if (is_ident(tok[i]) && (i == e || tok[i + 1] != "::")) {
          if (tok[i] == "Response" || tok[i] == "IntoResponse") return 1
          path_s = i
          while (path_s - 2 >= s && tok[path_s - 1] == "::" && is_ident(tok[path_s - 2])) path_s -= 2
          rf = resolve_item_file(f, path_s, i)
          if ((rf SUBSEP tok[i]) in response_aliases) return 1
        }
      }
      return 0
    }
    function is_untyped_json_success(f, s, e, allow_err_tuple,    tail, rf, close_gt, i, path_s, p_idx, arg_b) {
      while (s <= e && tok[s] == "(" && tok[e] == ")" && match_delim(s, e, "(", ")") == e && !find_top_comma(s + 1, e - 1)) {
        s++; e--
      }
      if (s > e) return 0
      tail = path_tail_idx(s, e)
      if (tail) {
        rf = resolve_item_file(f, s, tail)
        if ((rf SUBSEP tok[tail]) in untyped_aliases) return 1
        if (tail + 1 <= e && tok[tail + 1] == "<") {
          close_gt = match_delim(tail + 1, e, "<", ">")
          if (close_gt == e) {
            if ((rf SUBSEP tok[tail]) in json_wrapper_param) {
              p_idx = json_wrapper_param[rf, tok[tail]]
              if (nth_generic_arg(tail + 1, close_gt, p_idx, arg_b)) {
                if (contains_val_name(f, arg_b[1], arg_b[2])) return 1
              }
              return 0
            }
            if ((rf SUBSEP tok[tail]) in result_ok_param) {
              p_idx = result_ok_param[rf, tok[tail]]
              if (nth_generic_arg(tail + 1, close_gt, p_idx, arg_b)) {
                return is_untyped_json_success(f, arg_b[1], arg_b[2], 0)
              }
              return 0
            }
          }
        }
      }
      if (allow_err_tuple) {
        if (is_bare_status_json_value_tuple(f, s, e)) return 0
        if (is_exact_err_tuple_alias(f, s, e)) return 0
      }
      for (i = s; i <= e; i++) {
        if (!is_ident(tok[i])) continue
        if (i < e && tok[i + 1] == "::") continue
        path_s = i
        while (path_s - 2 >= s && tok[path_s - 1] == "::" && is_ident(tok[path_s - 2])) path_s -= 2
        rf = resolve_item_file(f, path_s, i)
        if ((rf SUBSEP tok[i]) in untyped_aliases) return 1
        if (!allow_err_tuple && ((rf SUBSEP tok[i]) in error_tuple_aliases)) return 1
        if (i + 1 <= e && tok[i + 1] == "<") {
          close_gt = match_delim(i + 1, e, "<", ">")
          if (close_gt) {
            if ((rf SUBSEP tok[i]) in json_wrapper_param) {
              p_idx = json_wrapper_param[rf, tok[i]]
              if (nth_generic_arg(i + 1, close_gt, p_idx, arg_b) && contains_val_name(f, arg_b[1], arg_b[2])) {
                return 1
              }
              i = close_gt
              continue
            }
            if ((rf SUBSEP tok[i]) in result_ok_param) {
              p_idx = result_ok_param[rf, tok[i]]
              if (nth_generic_arg(i + 1, close_gt, p_idx, arg_b) && is_untyped_json_success(f, arg_b[1], arg_b[2], 0)) {
                return 1
              }
              i = close_gt
              continue
            }
          }
        }
      }
      return 0
    }
    function is_2xx_status(st) {
      return (st == "OK" || st == "CREATED" || st == "ACCEPTED" \
        || st == "NON_AUTHORITATIVE_INFORMATION" || st == "NO_CONTENT" \
        || st == "RESET_CONTENT" || st == "PARTIAL_CONTENT" \
        || st == "MULTI_STATUS" || st == "ALREADY_REPORTED" || st == "IM_USED")
    }
    function is_error_status_tuple_prefix(body_s, json_pos,    j, st_name) {
      # Check for `( StatusCode :: <NON_2XX> ,` immediately before `[path::]Json`
      j = json_pos - 1
      while (j >= body_s && tok[j] == "::" && j - 1 >= body_s && is_ident(tok[j - 1])) j -= 2
      if (j < body_s || tok[j] != ",") return 0
      j--
      if (j < body_s || !is_ident(tok[j])) return 0
      st_name = tok[j]
      if (is_2xx_status(st_name)) return 0
      if (j - 2 >= body_s && tok[j - 1] == "::" && tok[j - 2] == "StatusCode") {
        return 1
      }
      return 0
    }
    function expr_is_dynamic_json(f, s, e, local_val_vars,    i, bd, path_s, rf) {
      if (s > e) return 0
      if (s == e && is_ident(tok[s]) && (tok[s] in local_val_vars)) return 1
      bd = 0
      for (i = s; i <= e; i++) {
        if (tok[i] == "{") { bd++; continue }
        if (tok[i] == "}") { if (bd > 0) bd--; continue }
        if (bd > 0) continue
        if (tok[i] == "json" && i + 1 <= e && tok[i + 1] == "!") return 1
        if (tok[i] == "to_value" && i + 1 <= e && tok[i + 1] == "(") return 1
        if (is_ident(tok[i]) && i + 2 <= e && tok[i + 1] == "::" && is_ident(tok[i + 2])) {
          path_s = i
          while (path_s - 2 >= s && tok[path_s - 1] == "::" && is_ident(tok[path_s - 2])) path_s -= 2
          rf = resolve_item_file(f, path_s, i)
          if ((rf SUBSEP tok[i]) in val_names) return 1
        }
      }
      return 0
    }
    function body_constructs_untyped_json(f, body_s, body_e,    i, j, q, close_p, close_gt, path_s, rf, vname, eq_pos, semi, local_val_vars) {
      split("", local_val_vars)
      # Collect local `let [mut] v [: ... Value] = ...` bindings inside this body.
      for (i = body_s; i <= body_e; i++) {
        if (skip_tok[i] || tok[i] != "let") continue
        q = i + 1
        if (q <= body_e && tok[q] == "mut") q++
        if (q > body_e || !is_ident(tok[q])) continue
        vname = tok[q]
        q++
        # Find `=` or `;` at top level of the statement.
        eq_pos = 0
        semi = q
        while (semi <= body_e && tok[semi] != ";") {
          if (tok[semi] == "=" && eq_pos == 0) eq_pos = semi
          semi++
        }
        if (q < (eq_pos ? eq_pos : semi) && tok[q] == ":") {
          if (contains_val_name(f, q + 1, (eq_pos ? eq_pos : semi) - 1)) {
            local_val_vars[vname] = 1
          }
        }
        if (eq_pos > 0 && eq_pos + 1 < semi) {
          if (expr_is_dynamic_json(f, eq_pos + 1, semi - 1, local_val_vars)) {
            local_val_vars[vname] = 1
          }
        }
      }
      for (i = body_s; i <= body_e; i++) {
        if (skip_tok[i] || !is_ident(tok[i])) continue
        if (i > body_s && tok[i - 1] == ".") continue
        path_s = i
        while (path_s - 2 >= body_s && tok[path_s - 1] == "::" && is_ident(tok[path_s - 2])) path_s -= 2
        rf = resolve_item_file(f, path_s, i)
        if (!((rf SUBSEP tok[i]) in json_names)) continue
        # Turbofish `Json::<Value>(...)`
        if (i + 2 <= body_e && tok[i + 1] == "::" && tok[i + 2] == "<") {
          close_gt = match_delim(i + 2, body_e, "<", ">")
          if (close_gt && contains_val_name(f, i + 3, close_gt - 1)) {
            if (!is_error_status_tuple_prefix(body_s, path_s)) return 1
          }
          continue
        }
        # Constructor `Json(expr)`
        if (i + 1 <= body_e && tok[i + 1] == "(") {
          close_p = match_delim(i + 1, body_e, "(", ")")
          if (close_p && expr_is_dynamic_json(f, i + 2, close_p - 1, local_val_vars)) {
            if (!is_error_status_tuple_prefix(body_s, path_s)) return 1
          }
        }
      }
      return 0
    }
    function params_have_extractor(p_s, p_e,    i) {
      for (i = p_s; i <= p_e; i++) {
        if (tok[i] == "State" || tok[i] == "Session" || tok[i] == "Path" \
            || tok[i] == "Query" || tok[i] == "HeaderMap" || tok[i] == "Request" \
            || tok[i] == "Extension" || tok[i] == "Json") {
          return 1
        }
      }
      return 0
    }
    function is_known_error_builder_name(name) {
      return (name == "error" || name == "auth_error" || name == "owner_error" \
        || name == "problem" || name == "check_failure" || name == "enrollment_changed")
    }
    function tokenize_line(code, lineno,    i, n, c, start, word) {
      n = length(code)
      i = 1
      while (i <= n) {
        c = substr(code, i, 1)
        if (c ~ /[[:space:]]/) { i++; continue }
        if (substr(code, i, 2) == "->") {
          tok[++total_tok] = "->"; tline[total_tok] = lineno; i += 2; continue
        }
        if (substr(code, i, 2) == "::") {
          tok[++total_tok] = "::"; tline[total_tok] = lineno; i += 2; continue
        }
        if (substr(code, i, 2) == "r#" && i + 2 <= n && substr(code, i + 2, 1) ~ /[[:alpha:]_]/) {
          i += 2; start = i
          while (i <= n && substr(code, i, 1) ~ /[[:alnum:]_]/) i++
          word = substr(code, start, i - start)
          tok[++total_tok] = word; tline[total_tok] = lineno; continue
        }
        if (c ~ /[[:alpha:]_]/) {
          start = i
          while (i <= n && substr(code, i, 1) ~ /[[:alnum:]_]/) i++
          word = substr(code, start, i - start)
          tok[++total_tok] = word; tline[total_tok] = lineno; continue
        }
        tok[++total_tok] = c; tline[total_tok] = lineno; i++
      }
    }
    FNR == 1 {
      if (nfiles > 0) fend[nfiles] = total_tok
      nfiles++
      fname[nfiles] = FILENAME
      fmod[nfiles] = mod_key_for_path(FILENAME)
      mod_to_file[fmod[nfiles]] = nfiles
      fstart[nfiles] = total_tok + 1
      block_depth = 0; in_string = 0; in_raw = 0; raw_need = 0
    }
    {
      code = strip_code($0)
      if (code ~ /^[[:space:]]*$/) next
      tokenize_line(code, FNR)
    }
    END {
      if (nfiles > 0) fend[nfiles] = total_tok
      if (nfiles == 0) exit 0

      # Phase 0: mark `#[cfg(test)]` items per file and initialize built-in sets.
      use_count = 0
      ta_count = 0
      for (f = 1; f <= nfiles; f++) {
        val_names[f, "Value"] = 1
        json_names[f, "Json"] = 1
        json_wrapper_param[f, "Json"] = 1
        result_ok_param[f, "Result"] = 1
        fs = fstart[f]; fe = fend[f]
        brace_depth = 0; skip_depth = 0; pending_cfg_test = 0; pending_base = 0
        for (k = fs; k <= fe; k++) {
          if (skip_depth > 0) {
            skip_tok[k] = 1
            if (tok[k] == "{") brace_depth++
            else if (tok[k] == "}") {
              brace_depth--
              if (brace_depth < skip_depth) skip_depth = 0
            }
            continue
          }
          if (tok[k] == "#" && k + 1 <= fe && tok[k + 1] == "[") {
            attr_end = match_delim(k + 1, fe, "[", "]")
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

        # Collect `use ...;` statements, `type ...;` declarations, and routed fn names.
        for (k = fs; k <= fe; k++) {
          if (skip_tok[k]) continue
          if (tok[k] == "use") {
            semi = k + 1
            while (semi <= fe && tok[semi] != ";") semi++
            if (semi <= fe && k + 1 < semi) {
              parse_use_tree(f, k + 1, semi - 1, "")
            }
            k = semi
            continue
          }
          if (tok[k] == "type" && k + 1 <= fe && is_ident(tok[k + 1])) {
            name = tok[k + 1]
            q = k + 2
            np = 0
            gen_list = ""
            if (q <= fe && tok[q] == "<") {
              close_gt = match_delim(q, fe, "<", ">")
              if (!close_gt) continue
              # Extract generic type parameter names (skip lifetimes and trait bounds).
              ad = 0; pd = 0; bd = 0; expect_param = 1
              for (j = q + 1; j < close_gt; j++) {
                if (tok[j] == "<") ad++
                else if (tok[j] == ">") { if (ad > 0) ad-- }
                else if (tok[j] == "(") pd++
                else if (tok[j] == ")") { if (pd > 0) pd-- }
                else if (tok[j] == "[") bd++
                else if (tok[j] == "]") { if (bd > 0) bd-- }
                else if (ad == 0 && pd == 0 && bd == 0 && tok[j] == ",") {
                  expect_param = 1
                } else if (expect_param && ad == 0 && pd == 0 && bd == 0) {
                  if (tok[j] == sprintf("%c", 39)) {
                    expect_param = 0
                  } else if (is_ident(tok[j]) && tok[j] != "const") {
                    np++
                    gen_list = (gen_list == "" ? tok[j] : gen_list "," tok[j])
                    expect_param = 0
                  }
                }
              }
              q = close_gt + 1
            }
            if (q > fe || tok[q] != "=") continue
            rhs_s = q + 1
            ad = 0; pd = 0; bd = 0
            q = rhs_s
            while (q <= fe) {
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
              ta_file[ta_count] = f
              ta_name[ta_count] = name
              ta_s[ta_count] = rhs_s
              ta_e[ta_count] = rhs_e
              ta_np[ta_count] = np
              ta_params[ta_count] = gen_list
              file_defined_type[f, name] = 1
            }
            k = q
            continue
          }
          if ((tok[k] == "get" || tok[k] == "post" || tok[k] == "put" || tok[k] == "patch" \
              || tok[k] == "delete" || tok[k] == "any" || tok[k] == "on") \
              && k + 1 <= fe && tok[k + 1] == "(") {
            close_p = match_delim(k + 1, fe, "(", ")")
            if (close_p) {
              for (j = k + 2; j < close_p; j++) {
                if (is_ident(tok[j]) && (j + 1 == close_p || tok[j + 1] != "::")) {
                  routed_fns[f, tok[j]] = 1
                }
              }
            }
          }
        }
      }

      # Phase 1: resolve `use` imports and `type` aliases across all web files to fixed point.
      do {
        changed = 0
        for (u = 1; u <= use_count; u++) {
          uf = use_file[u]
          up = use_prefix[u]
          uo = use_orig[u]
          ul = use_loc[u]
          if (uo == "*") {
            target_mod = resolve_mod_prefix(uf, up)
            if (target_mod != "" && (target_mod in mod_to_file)) {
              tf = mod_to_file[target_mod]
              for (key in file_defined_type) {
                split(key, parts, SUBSEP)
                if (parts[1] == tf) {
                  if (copy_symbol_props(tf, parts[2], uf, parts[2])) changed = 1
                }
              }
            }
          } else {
            target_mod = resolve_mod_prefix(uf, up)
            if (target_mod != "" && (target_mod in mod_to_file)) {
              tf = mod_to_file[target_mod]
              if (copy_symbol_props(tf, uo, uf, ul)) changed = 1
            } else {
              # External crate imports like `use serde_json::Value as DynVal;` or `use axum::Json as J;`
              if (uo == "Value" && !((uf SUBSEP ul) in val_names)) {
                val_names[uf, ul] = 1; changed = 1
              }
              if (uo == "Json" && !((uf SUBSEP ul) in json_names)) {
                json_names[uf, ul] = 1
                json_wrapper_param[uf, ul] = 1
                changed = 1
              }
              if (uo == "Result" && !((uf SUBSEP ul) in result_ok_param)) {
                result_ok_param[uf, ul] = 1; changed = 1
              }
              if ((uo == "Response" || uo == "IntoResponse") && !((uf SUBSEP ul) in response_aliases)) {
                response_aliases[uf, ul] = 1; changed = 1
              }
            }
          }
        }

        for (ti = 1; ti <= ta_count; ti++) {
          tf = ta_file[ti]
          name = ta_name[ti]
          rhs_s = ta_s[ti]
          rhs_e = ta_e[ti]
          np = ta_np[ti]
          if (!((tf SUBSEP name) in response_aliases) && mentions_response_type(tf, rhs_s, rhs_e)) {
            response_aliases[tf, name] = 1; changed = 1
          }
          if (!((tf SUBSEP name) in error_tuple_aliases) && is_bare_status_json_value_tuple(tf, rhs_s, rhs_e)) {
            error_tuple_aliases[tf, name] = 1; changed = 1
          } else if (!((tf SUBSEP name) in error_tuple_aliases) && !((tf SUBSEP name) in untyped_aliases) \
              && is_untyped_json_success(tf, rhs_s, rhs_e, 0)) {
            untyped_aliases[tf, name] = 1; changed = 1
          } else if (np == 0 && !((tf SUBSEP name) in val_names) && is_exact_val(tf, rhs_s, rhs_e)) {
            val_names[tf, name] = 1; changed = 1
          } else if (np > 0 && !((tf SUBSEP name) in untyped_aliases)) {
            # Probe each generic type parameter to see if RHS wraps it in `Json<...>`
            # or passes it through in the success position of a Result-like wrapper.
            split(ta_params[ti], pnames, ",")
            for (pi = 1; pi <= np; pi++) {
              pname = pnames[pi]
              if (pname == "") continue
              if (!((tf SUBSEP name) in json_wrapper_param)) {
                had_v = ((tf SUBSEP pname) in val_names)
                val_names[tf, pname] = 1
                is_jw = is_untyped_json_success(tf, rhs_s, rhs_e, 0)
                if (!had_v) delete val_names[tf, pname]
                if (is_jw) {
                  json_wrapper_param[tf, name] = pi
                  # Direct Json<T> alias also counts as a json_name for body construction.
                  tail = path_tail_idx(rhs_s, rhs_e)
                  if (tail && ((resolve_item_file(tf, rhs_s, tail) SUBSEP tok[tail]) in json_names)) {
                    json_names[tf, name] = 1
                  }
                  changed = 1
                }
              }
              if (!((tf SUBSEP name) in json_wrapper_param) && !((tf SUBSEP name) in result_ok_param)) {
                had_u = ((tf SUBSEP pname) in untyped_aliases)
                untyped_aliases[tf, pname] = 1
                is_ok = is_untyped_json_success(tf, rhs_s, rhs_e, 0)
                if (!had_u) delete untyped_aliases[tf, pname]
                if (is_ok) {
                  result_ok_param[tf, name] = pi
                  changed = 1
                }
              }
            }
          }
        }
      } while (changed)

      # Phase 2: inspect every `fn <ident>(<params>) -> <Ret> { <body> }` across all web files.
      for (f = 1; f <= nfiles; f++) {
        fs = fstart[f]; fe = fend[f]
        for (k = fs; k <= fe; k++) {
          if (skip_tok[k] || tok[k] != "fn" || k + 1 > fe || !is_ident(tok[k + 1])) continue
          fn_name = tok[k + 1]
          is_pub = 0; is_async = 0
          p = k - 1
          while (p >= fs) {
            if (tok[p] == "async") { is_async = 1; p-- }
            else if (tok[p] == "unsafe" || tok[p] == "const" || tok[p] == "extern") { p-- }
            else if (tok[p] == "pub") { is_pub = 1; p-- }
            else if (tok[p] == ")") {
              j = p - 1; pd = 1
              while (j >= fs && pd > 0) {
                if (tok[j] == ")") pd++
                else if (tok[j] == "(") pd--
                j--
              }
              if (j >= fs && tok[j] == "pub") { is_pub = 1; p = j - 1 }
              else break
            } else break
          }
          q = k + 2
          if (q <= fe && tok[q] == "<") {
            q = match_delim(q, fe, "<", ">")
            if (!q) continue
            q++
          }
          if (q > fe || tok[q] != "(") continue
          params_s = q + 1
          q = match_delim(q, fe, "(", ")")
          if (!q) continue
          params_e = q - 1
          q++
          if (q > fe || tok[q] != "->") continue
          ret_s = q + 1
          ad = 0; pd = 0; bd = 0
          q = ret_s
          while (q <= fe) {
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
          if (ret_s > ret_e) continue
          # Only exempt explicitly allowlisted private sync error-builder helpers
          # that take no Axum extractors and are not registered as route handlers.
          allow_err = (!is_pub && !is_async \
            && is_known_error_builder_name(fn_name) \
            && !params_have_extractor(params_s, params_e) \
            && !((f SUBSEP fn_name) in routed_fns)) ? 1 : 0
          if (is_untyped_json_success(f, ret_s, ret_e, allow_err)) {
            printf "%s:%d:%s\n", fname[f], tline[k], fn_name
            continue
          }
          # For `Response` / `impl IntoResponse` functions (excluding error `into_response`),
          # also inspect the function body for constructed untyped `Json(json!(...))`
          # / `Json::<Value>(...)` success responses.
          if (fn_name != "into_response" && mentions_response_type(f, ret_s, ret_e)) {
            while (q <= fe && tok[q] != "{" && tok[q] != ";") q++
            if (q <= fe && tok[q] == "{") {
              body_end = match_delim(q, fe, "{", "}")
              if (body_end && body_constructs_untyped_json(f, q + 1, body_end - 1)) {
                printf "%s:%d:%s\n", fname[f], tline[k], fn_name
              }
            }
          }
        }
      }
    }
  ' "$@"
}

untyped_json_fixture_dir="$(mktemp -d)"
mkdir -p "$untyped_json_fixture_dir/web"
cat >"$untyped_json_fixture_dir/web/shared.rs" <<'EOF'
pub(super) type ImportedReply = Result<Json<Value>, ApiError>;
pub(super) type JsonResult<T> = Result<Json<T>, ApiError>;
EOF
cat >"$untyped_json_fixture_dir/web/mod.rs" <<'EOF'
#[cfg(test)]
mod only_tests;
mod prod_tests;
use serde_json::{Value as DynVal};
use axum::Json as AxumJson;
use self::shared::{ImportedReply, JsonResult};
type LocalReply = Result<Json<Value>, ApiError>;
type SneakyReply<E> = Result<Json<Value>, E>;
type TypedReply = Result<Response, (StatusCode, Json<Value>)>;
type ErrTuple = (StatusCode, Json<Value>);
/// async fn in_doc() -> ApiResult<Json<Value>> {}
const TEXT: &str = "fn in_str() -> ApiResult<Json<Value>> {}";
fn error() -> (StatusCode, Json<Value>) { todo!() }
fn problem() -> ErrTuple { todo!() }
fn sync_handler() -> (StatusCode, Json<Value>) { todo!() }
async fn typed_ok() -> Result<Json<Typed>, (StatusCode, Json<Value>)> { todo!() }
async fn typed_reply_ok() -> TypedReply { todo!() }
async fn typed_generic_ok() -> JsonResult<Typed> { todo!() }
async fn direct_untyped() -> ApiResult<Json<Value>> { todo!() }
pub async fn multi_line_untyped() -> ApiResult<
    (StatusCode, axum::Json<serde_json::Value>),
> { todo!() }
async fn aliased_untyped() -> ApiResult<AxumJson<DynVal>> { todo!() }
async fn via_reply_alias() -> LocalReply { todo!() }
async fn via_generic_untyped_alias() -> SneakyReply<ApiError> { todo!() }
async fn via_generic_json_wrapper() -> JsonResult<Value> { todo!() }
async fn via_imported_alias() -> ImportedReply { todo!() }
async fn async_tuple_untyped() -> (StatusCode, Json<Value>) { todo!() }
fn bare_json_untyped() -> Json<serde_json::Value> { todo!() }
async fn body_into_response_untyped() -> impl IntoResponse {
    Json(serde_json::json!({ "ok": true })).into_response()
}
async fn body_response_error_ok() -> Response {
    (StatusCode::CONFLICT, Json(serde_json::json!({ "error": "no" }))).into_response()
}
async fn body_response_val_var_untyped() -> Response {
    let payload: Value = serde_json::json!({ "ok": true });
    (StatusCode::OK, Json(payload)).into_response()
}
#[cfg(test)]
mod tests {
    async fn test_only() -> ApiResult<Json<Value>> { todo!() }
}
pub async fn after_cfg_test() -> ApiResult<Json<serde_json::Value>> { todo!() }
EOF
cfg_test_mods_self="$(cfg_test_external_mods "$untyped_json_fixture_dir/web/mod.rs" | LC_ALL=C sort | paste -sd, -)"
if [[ "$cfg_test_mods_self" != "$untyped_json_fixture_dir/web/only_tests.rs,$untyped_json_fixture_dir/web/only_tests/mod.rs" ]]; then
  rm -rf "$untyped_json_fixture_dir"
  fail "cfg_test_external_mods self-test failed (got: ${cfg_test_mods_self:-none})"
fi
untyped_json_self="$(untyped_web_json_hits "$untyped_json_fixture_dir/web/shared.rs" "$untyped_json_fixture_dir/web/mod.rs" | awk -F: '{ print $2 ":" $3 }' | paste -sd, -)"
rm -rf "$untyped_json_fixture_dir"
if [[ "$untyped_json_self" != "15:sync_handler,19:direct_untyped,20:multi_line_untyped,23:aliased_untyped,24:via_reply_alias,25:via_generic_untyped_alias,26:via_generic_json_wrapper,27:via_imported_alias,28:async_tuple_untyped,29:bare_json_untyped,30:body_into_response_untyped,36:body_response_val_var_untyped,44:after_cfg_test" ]]; then
  fail "untyped web JSON ratchet scanner self-test failed (hits: ${untyped_json_self:-none})"
fi

declare -A web_untyped_json_caps=(
  ["crates/api/src/web/api.rs"]=35
  ["crates/api/src/web/deletions.rs"]=17
  ["crates/api/src/web/cases.rs"]=9
  ["crates/api/src/web/backups.rs"]=7
  ["crates/api/src/web/updates.rs"]=6
  ["crates/api/src/web/members.rs"]=5
  ["crates/api/src/web/recovery.rs"]=4
  ["crates/api/src/web/platform.rs"]=2
  ["crates/api/src/web/usage.rs"]=2
  ["crates/api/src/web/directory.rs"]=1
  ["crates/api/src/web/mod.rs"]=1
)

web_all_rs=()
while IFS= read -r -d '' path; do
  web_all_rs+=("$path")
done < <(find "$root/crates/api/src/web" -name '*.rs' -print0 | sort -z)

declare -A web_cfg_test_files=()
while IFS= read -r test_path; do
  [[ -z "$test_path" ]] && continue
  web_cfg_test_files["$test_path"]=1
done < <(cfg_test_external_mods "${web_all_rs[@]}")

web_prod_rs=()
for path in "${web_all_rs[@]}"; do
  if [[ -n "${web_cfg_test_files["$path"]:-}" ]]; then
    continue
  fi
  web_prod_rs+=("$path")
done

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
