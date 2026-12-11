//! Deterministic property-based invariant suites encoding core historical
//! bug-fix classes with built-in counterexample shrinking and zero external
//! dependencies.
//!
//! Each property tests hundreds of generated edge-case inputs from a fixed
//! SplitMix64 seed. On failure, `check_property` shrinks the failing input to a
//! minimal counterexample and prints the exact seed, failing case, original
//! input, and shrunk counterexample.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Debug;
use std::path::{Path, PathBuf};

use jmodguard::ban_reason::{BanAttemptTag, attempt_tag, discord_reason, without_tag};
use jmodguard::custom_rules::{everyone_attempt_matches, rule_scope_skips};
use jmodguard::db::guild_data::{
    AccessLevel, AccessRole, CaseAction, CaseData, CaseError, CaseEvidence, CaseFilter, CaseId,
    CaseLimits, CaseListQuery, CaseOutcome, CaseRedaction, CaseSort, CaseSource, GuildDataScope,
    GuildDataStore, GuildStoreOptions, access_level_for_roles,
};
use jmodguard::db::guild_stores::{StoreId, StorePolicy, assign_initial_placement, register_store};
use jmodguard::db::{Db, GuildEnrollment, canonical_image_hash, safe_image_note};
use jmodguard::defaults::{command_permission_rank, default_commands, effective_builtin_command};
use jmodguard::image_spam::{self, ENFORCE_MODE, TEST_MODE, parse_hash};
use jmodguard::known_spam::{CompiledList, Entry};
use jmodguard::normalize::{
    badword_literal, compact_normalized, compile_user_regex, literal_badword_pattern,
    matches_badword, normalize_compact, normalize_lenient,
};
use jmodguard::templates::{
    AUTOMOD_CLEANUP_VARIABLES, format_compact_duration, format_duration, format_log_timestamps,
    render, render_bounded, template_keys, uses_automod_cleanup,
};
use jmodguard::types::{ActionDef, Behavior, RuleDef};

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn usize(&mut self, bound: usize) -> usize {
        (self.next_u64() as usize) % bound
    }

    fn bool(&mut self) -> bool {
        (self.next_u64() & 1) == 1
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.usize(items.len())]
    }
}

/// Deterministic counterexample shrinker for property-based tests.
///
/// Candidates must strictly decrease a well-founded complexity measure (for
/// example, `(v.unsigned_abs(), u8::from(v < 0))` for signed integers, and
/// byte-length / scalar value for strings) so greedy shrinking terminates.
trait Shrink: Clone + Debug {
    fn shrink(&self) -> Vec<Self>;
}

impl Shrink for bool {
    fn shrink(&self) -> Vec<Self> {
        if *self { vec![false] } else { Vec::new() }
    }
}

impl Shrink for u64 {
    fn shrink(&self) -> Vec<Self> {
        if *self == 0 {
            return Vec::new();
        }
        let mut out = vec![0];
        let mut step = *self / 2;
        while step > 0 {
            let candidate = *self - step;
            if candidate > 0 && candidate < *self && !out.contains(&candidate) {
                out.push(candidate);
            }
            step /= 2;
        }
        if *self > 1 && !out.contains(&(*self - 1)) {
            out.push(*self - 1);
        }
        out
    }
}

impl Shrink for usize {
    fn shrink(&self) -> Vec<Self> {
        (*self as u64)
            .shrink()
            .into_iter()
            .map(|v| v as usize)
            .collect()
    }
}

impl Shrink for i64 {
    fn shrink(&self) -> Vec<Self> {
        if *self == 0 {
            return Vec::new();
        }
        let mut out = vec![0];
        if *self < 0
            && let Some(pos) = self.checked_neg()
        {
            out.push(pos);
        }
        let mut step = *self / 2;
        while step != 0 {
            let candidate = *self - step;
            if candidate != 0 && candidate != *self && !out.contains(&candidate) {
                out.push(candidate);
            }
            step /= 2;
        }
        let toward_zero = if *self > 0 { *self - 1 } else { *self + 1 };
        if toward_zero != 0 && !out.contains(&toward_zero) {
            out.push(toward_zero);
        }
        out
    }
}

impl Shrink for String {
    fn shrink(&self) -> Vec<Self> {
        let chars: Vec<char> = self.chars().collect();
        let len = chars.len();
        if len == 0 {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut seen = BTreeSet::new();
        // Delta-debugging: try removing chunks from large (half) down to single chars.
        let mut chunk = len.div_ceil(2);
        while chunk >= 1 {
            let mut start = 0;
            while start < len {
                let end = (start + chunk).min(len);
                let mut candidate = String::with_capacity(self.len());
                for &ch in &chars[..start] {
                    candidate.push(ch);
                }
                for &ch in &chars[end..] {
                    candidate.push(ch);
                }
                if candidate.len() < self.len() && seen.insert(candidate.clone()) {
                    out.push(candidate);
                }
                start += chunk;
            }
            if chunk == 1 {
                break;
            }
            chunk /= 2;
        }
        // Simplify individual characters toward 'a' (strictly smaller scalar value).
        for (idx, &ch) in chars.iter().enumerate() {
            if ch > 'a' {
                let mut candidate = String::with_capacity(self.len());
                for (i, &c) in chars.iter().enumerate() {
                    candidate.push(if i == idx { 'a' } else { c });
                }
                if seen.insert(candidate.clone()) {
                    out.push(candidate);
                }
            }
        }
        out
    }
}

impl<T: Shrink> Shrink for Option<T> {
    fn shrink(&self) -> Vec<Self> {
        let Some(inner) = self else {
            return Vec::new();
        };
        let mut out = vec![None];
        out.extend(inner.shrink().into_iter().map(Some));
        out
    }
}

impl<T: Shrink> Shrink for Vec<T> {
    fn shrink(&self) -> Vec<Self> {
        let len = self.len();
        if len == 0 {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut chunk = len.div_ceil(2);
        while chunk >= 1 {
            let mut start = 0;
            while start < len {
                let end = (start + chunk).min(len);
                let mut candidate = Vec::with_capacity(len - (end - start));
                candidate.extend_from_slice(&self[..start]);
                candidate.extend_from_slice(&self[end..]);
                out.push(candidate);
                start += chunk;
            }
            if chunk == 1 {
                break;
            }
            chunk /= 2;
        }
        for (idx, item) in self.iter().enumerate() {
            for shrunk_item in item.shrink() {
                let mut candidate = self.clone();
                candidate[idx] = shrunk_item;
                out.push(candidate);
            }
        }
        out
    }
}

impl<A: Shrink, B: Shrink> Shrink for (A, B) {
    fn shrink(&self) -> Vec<Self> {
        let mut out = Vec::new();
        for a in self.0.shrink() {
            out.push((a, self.1.clone()));
        }
        for b in self.1.shrink() {
            out.push((self.0.clone(), b));
        }
        out
    }
}

impl<A: Shrink, B: Shrink, C: Shrink> Shrink for (A, B, C) {
    fn shrink(&self) -> Vec<Self> {
        let mut out = Vec::new();
        for a in self.0.shrink() {
            out.push((a, self.1.clone(), self.2.clone()));
        }
        for b in self.1.shrink() {
            out.push((self.0.clone(), b, self.2.clone()));
        }
        for c in self.2.shrink() {
            out.push((self.0.clone(), self.1.clone(), c));
        }
        out
    }
}

impl<A: Shrink, B: Shrink, C: Shrink, D: Shrink> Shrink for (A, B, C, D) {
    fn shrink(&self) -> Vec<Self> {
        let mut out = Vec::new();
        for a in self.0.shrink() {
            out.push((a, self.1.clone(), self.2.clone(), self.3.clone()));
        }
        for b in self.1.shrink() {
            out.push((self.0.clone(), b, self.2.clone(), self.3.clone()));
        }
        for c in self.2.shrink() {
            out.push((self.0.clone(), self.1.clone(), c, self.3.clone()));
        }
        for d in self.3.shrink() {
            out.push((self.0.clone(), self.1.clone(), self.2.clone(), d));
        }
        out
    }
}

#[derive(Debug)]
struct PropertyFailure<T> {
    seed: u64,
    case: usize,
    original_input: T,
    original_error: String,
    minimal_input: T,
    minimal_error: String,
    shrink_steps: usize,
    shrink_exhausted: bool,
}

const MAX_SHRINK_STEPS: usize = 4096;

fn shrink_counterexample<T, F>(
    initial: T,
    initial_error: String,
    check: &F,
) -> (T, String, usize, bool)
where
    T: Shrink,
    F: Fn(&T) -> Result<(), String>,
{
    let mut best = initial;
    let mut best_error = initial_error;
    let mut steps = 0;
    let mut exhausted = false;
    loop {
        let mut improved = false;
        for candidate in best.shrink() {
            if let Err(err) = check(&candidate) {
                if steps >= MAX_SHRINK_STEPS {
                    exhausted = true;
                    break;
                }
                best = candidate;
                best_error = err;
                steps += 1;
                improved = true;
                break;
            }
        }
        if !improved || exhausted {
            break;
        }
    }
    (best, best_error, steps, exhausted)
}

fn run_property<T, G, F>(
    seed: u64,
    cases: usize,
    mut generate: G,
    check: F,
) -> Result<(), PropertyFailure<T>>
where
    T: Shrink,
    G: FnMut(&mut Rng, usize) -> T,
    F: Fn(&T) -> Result<(), String>,
{
    let mut rng = Rng::new(seed);
    for case in 0..cases {
        let input = generate(&mut rng, case);
        if let Err(original_error) = check(&input) {
            let (minimal_input, minimal_error, shrink_steps, shrink_exhausted) =
                shrink_counterexample(input.clone(), original_error.clone(), &check);
            return Err(PropertyFailure {
                seed,
                case,
                original_input: input,
                original_error,
                minimal_input,
                minimal_error,
                shrink_steps,
                shrink_exhausted,
            });
        }
    }
    Ok(())
}

fn check_property<T, G, F>(
    name: &str,
    default_seed: u64,
    default_cases: usize,
    generate: G,
    check: F,
) where
    T: Shrink,
    G: FnMut(&mut Rng, usize) -> T,
    F: Fn(&T) -> Result<(), String>,
{
    let seed = match std::env::var("JMODGUARD_PROP_SEED") {
        Ok(raw) => raw
            .strip_prefix("0x")
            .map_or_else(|| raw.parse(), |hex| u64::from_str_radix(hex, 16))
            .unwrap_or_else(|err| panic!("invalid JMODGUARD_PROP_SEED={raw:?}: {err}")),
        Err(std::env::VarError::NotPresent) => default_seed,
        Err(err) => panic!("invalid JMODGUARD_PROP_SEED: {err}"),
    };
    let cases = match std::env::var("JMODGUARD_PROP_CASES") {
        Ok(raw) => {
            let parsed: usize = raw
                .parse()
                .unwrap_or_else(|err| panic!("invalid JMODGUARD_PROP_CASES={raw:?}: {err}"));
            assert!(parsed > 0, "JMODGUARD_PROP_CASES must be > 0");
            parsed
        }
        Err(std::env::VarError::NotPresent) => default_cases,
        Err(err) => panic!("invalid JMODGUARD_PROP_CASES: {err}"),
    };
    if let Err(failure) = run_property(seed, cases, generate, check) {
        let label = if failure.shrink_exhausted {
            "shrunk input (shrink budget exhausted; not locally minimal)"
        } else {
            "minimal input"
        };
        panic!(
            "property `{name}` failed (seed=0x{:x}, case={}, shrink_steps={})\n  {label}: {:?}\n  shrunk error: {}\n  original input: {:?}\n  original error: {}",
            failure.seed,
            failure.case,
            failure.shrink_steps,
            failure.minimal_input,
            failure.minimal_error,
            failure.original_input,
            failure.original_error,
        );
    }
}

macro_rules! prop_ensure {
    ($cond:expr, $($arg:tt)+) => {
        if !$cond {
            return Err(format!($($arg)+));
        }
    };
}

macro_rules! prop_ensure_eq {
    ($left:expr, $right:expr, $($arg:tt)+) => {
        if $left != $right {
            return Err(format!("{} (left={:?}, right={:?})", format_args!($($arg)+), $left, $right));
        }
    };
}

const ADVERSARIAL_ALPHABET: &[char] = &[
    'a', 'b', 'c', 'e', 'g', 'i', 'l', 'o', 's', 't', 'z', 'A', 'E', 'S', 'Z', '0', '1', '2', '3',
    '4', '5', '6', '7', '8', '9', '@', '$', '!', '|', '+', '€', '£', '¢', ' ', '\t', '\n',
    '\u{00A0}', '\u{200B}', '\u{200D}', '\u{FEFF}', '\u{00AD}', 'é', 'ñ', 'ü', 'ç', 'É',
    '\u{0301}', '\u{0308}', '🦀', '☕', '.', '-', '_', '/', ':',
];

const ZERO_WIDTH: &[char] = &[
    '\u{200B}', '\u{200C}', '\u{200D}', '\u{200E}', '\u{200F}', '\u{202A}', '\u{202B}', '\u{202C}',
    '\u{202D}', '\u{202E}', '\u{2060}', '\u{FEFF}', '\u{00AD}', '\u{034F}', '\u{180E}',
];

fn gen_string(rng: &mut Rng, max_len: usize) -> String {
    let len = rng.usize(max_len + 1);
    let mut s = String::with_capacity(len * 2);
    for _ in 0..len {
        s.push(*rng.pick(ADVERSARIAL_ALPHABET));
    }
    s
}

fn gen_ascii_word(rng: &mut Rng, min_len: usize, max_len: usize) -> String {
    const LETTERS: &[u8] = b"abcdefghijklmnopqrstuvwxyz";
    let len = min_len + rng.usize(max_len - min_len + 1);
    let mut out = String::with_capacity(len);
    for _ in 0..len {
        out.push(*rng.pick(LETTERS) as char);
    }
    out
}

#[test]
fn prop_normalize_compact_equivalence_and_idempotence() {
    check_property(
        "normalize_compact_equivalence_and_idempotence",
        0x1001,
        512,
        |rng, _| gen_string(rng, 48),
        |input| {
            let lenient = normalize_lenient(input);
            let compact = normalize_compact(input);

            prop_ensure_eq!(
                compact,
                compact_normalized(&lenient),
                "normalize_compact drifted from compact_normalized(normalize_lenient) on {input:?}"
            );
            prop_ensure_eq!(
                normalize_lenient(&lenient),
                lenient,
                "normalize_lenient not idempotent on {input:?}"
            );
            prop_ensure_eq!(
                normalize_compact(&compact),
                compact,
                "normalize_compact not idempotent on {input:?}"
            );
            prop_ensure!(
                !compact.chars().any(|c| c.is_whitespace()
                    || c.is_ascii_uppercase()
                    || ZERO_WIDTH.contains(&c)),
                "normalize_compact retained forbidden chars on {input:?} -> {compact:?}"
            );
            // Non-vacuity: every ASCII letter in `input` must survive as lowercase in both outputs.
            for ch in input.chars().filter(char::is_ascii_alphabetic) {
                let lower = ch.to_ascii_lowercase();
                prop_ensure!(
                    lenient.contains(lower) && compact.contains(lower),
                    "normalization dropped ASCII letter {lower:?} from {input:?} -> lenient={lenient:?}, compact={compact:?}"
                );
            }
            Ok(())
        },
    );
}

#[derive(Clone, Debug)]
struct AsciiWord {
    value: String,
    min_len: usize,
}

impl Shrink for AsciiWord {
    fn shrink(&self) -> Vec<Self> {
        self.value
            .shrink()
            .into_iter()
            .filter(|cand| {
                cand.len() >= self.min_len && cand.bytes().all(|b| b.is_ascii_lowercase())
            })
            .map(|value| Self {
                value,
                min_len: self.min_len,
            })
            .collect()
    }
}

#[test]
fn prop_literal_badword_roundtrip_and_obfuscated_matching() {
    check_property(
        "literal_badword_roundtrip_and_obfuscated_matching",
        0x2002,
        256,
        |rng, _| AsciiWord {
            value: gen_ascii_word(rng, 3, 12),
            min_len: 3,
        },
        |word| {
            let word = &word.value;
            let pat = literal_badword_pattern(word)
                .map_err(|err| format!("expected valid ASCII word pattern for {word:?}: {err}"))?;
            prop_ensure_eq!(
                badword_literal(&pat).as_deref(),
                Some(word.as_str()),
                "badword_literal roundtrip failed for {word:?} ({pat:?})"
            );
            let re = compile_user_regex(&pat)
                .map_err(|err| format!("literal pattern failed to compile: {err}"))?;

            // Exact word, uppercase, and spaced obfuscation must all match.
            let spaced: String = word
                .chars()
                .map(|c| c.to_string())
                .collect::<Vec<_>>()
                .join(" ");
            for variant in [word.clone(), word.to_ascii_uppercase(), spaced] {
                let norm = normalize_lenient(&variant);
                prop_ensure!(
                    matches_badword(&variant, &norm, &re),
                    "failed to match {variant:?} against {pat:?}"
                );
            }
            Ok(())
        },
    );
}

#[derive(Clone, Debug)]
enum KnownSpamSample {
    Random(String),
    UrlInContext { prefix: String, suffix: String },
    ExactPhrase,
}

impl Shrink for KnownSpamSample {
    fn shrink(&self) -> Vec<Self> {
        match self {
            Self::Random(s) => s.shrink().into_iter().map(Self::Random).collect(),
            Self::UrlInContext { prefix, suffix } => {
                let mut out = Vec::new();
                for p in prefix.shrink() {
                    out.push(Self::UrlInContext {
                        prefix: p,
                        suffix: suffix.clone(),
                    });
                }
                for s in suffix.shrink() {
                    out.push(Self::UrlInContext {
                        prefix: prefix.clone(),
                        suffix: s,
                    });
                }
                out
            }
            Self::ExactPhrase => Vec::new(),
        }
    }
}

#[derive(Clone, Debug)]
struct KnownSpamInput {
    host_label: AsciiWord,
    path: AsciiWord,
    phrase: AsciiWord,
    sample: KnownSpamSample,
}

impl Shrink for KnownSpamInput {
    fn shrink(&self) -> Vec<Self> {
        let mut out = Vec::new();
        for sample in self.sample.shrink() {
            out.push(Self {
                sample,
                ..self.clone()
            });
        }
        for host_label in self.host_label.shrink() {
            out.push(Self {
                host_label,
                ..self.clone()
            });
        }
        for path in self.path.shrink() {
            out.push(Self {
                path,
                ..self.clone()
            });
        }
        for phrase in self.phrase.shrink() {
            out.push(Self {
                phrase,
                ..self.clone()
            });
        }
        out
    }
}

#[test]
fn prop_known_spam_lazy_equals_eager_and_never_upgrades_malformed_schemes() {
    check_property(
        "known_spam_lazy_equals_eager_and_never_upgrades_malformed_schemes",
        0x3003,
        256,
        |rng, case| {
            let host_label = AsciiWord {
                value: gen_ascii_word(rng, 3, 8),
                min_len: 3,
            };
            let path = AsciiWord {
                value: gen_ascii_word(rng, 2, 6),
                min_len: 2,
            };
            let phrase = AsciiWord {
                value: gen_ascii_word(rng, 4, 10),
                min_len: 4,
            };
            let sample = match case % 4 {
                0 => KnownSpamSample::Random(gen_string(rng, 40)),
                1 => KnownSpamSample::UrlInContext {
                    prefix: "check".to_owned(),
                    suffix: "extra now".to_owned(),
                },
                2 => KnownSpamSample::ExactPhrase,
                _ => KnownSpamSample::UrlInContext {
                    prefix: gen_string(rng, 12),
                    suffix: "x".to_owned(),
                },
            };
            KnownSpamInput {
                host_label,
                path,
                phrase,
                sample,
            }
        },
        |input| {
            let host = format!("{}.example", input.host_label.value);
            let rows = vec![
                Entry::new("sample", &input.phrase.value, None)
                    .map_err(|err| format!("valid sample entry failed: {err}"))?,
                Entry::new(
                    "url",
                    &format!("https://{host}/{}*", input.path.value),
                    None,
                )
                .map_err(|err| format!("valid url entry failed: {err}"))?,
            ];
            let compiled = CompiledList::new(&rows);

            let (sample, must_match) = match &input.sample {
                KnownSpamSample::Random(s) => (s.clone(), false),
                KnownSpamSample::UrlInContext { prefix, suffix } => {
                    let sep = if prefix.is_empty() { "" } else { " " };
                    (
                        format!("{prefix}{sep}https://{host}/{}{suffix}", input.path.value),
                        true,
                    )
                }
                KnownSpamSample::ExactPhrase => (input.phrase.value.clone(), true),
            };
            let norm = normalize_lenient(&sample);
            let compact = compact_normalized(&norm);
            let eager = compiled.matches(&sample);
            let forms = compiled.matches_forms(&sample, &norm, &compact);
            let lazy = compiled.matches_lazy_forms(&sample, || &norm, || &compact);
            if must_match {
                prop_ensure!(eager, "expected positive match on {sample:?}");
            }
            prop_ensure_eq!(eager, forms, "eager != forms on {sample:?}");
            prop_ensure_eq!(eager, lazy, "eager != lazy on {sample:?}");

            // Zero-width chars inside the scheme prefix must never turn a malformed
            // scheme into an HTTP(S) URL match.
            let malformed = format!("ht\u{200B}tps://{host}/{}x", input.path.value);
            prop_ensure!(
                !compiled.matches(&malformed),
                "malformed zero-width scheme matched {malformed:?}"
            );
            Ok(())
        },
    );
}

#[test]
fn prop_template_render_is_non_recursive_and_respects_scalar_bound() {
    check_property(
        "template_render_is_non_recursive_and_respects_scalar_bound",
        0x4004,
        256,
        |rng, _| {
            let injected_suffix = gen_string(rng, 20);
            let tail = gen_string(rng, 24);
            let limit = rng.usize(64);
            (injected_suffix, tail, limit)
        },
        |(injected_suffix, tail, limit)| {
            let mut vars = BTreeMap::new();
            let injected = format!("{{secret}} {injected_suffix}");
            vars.insert("user".to_owned(), injected.clone());
            vars.insert("secret".to_owned(), "LEAKED_VALUE".to_owned());

            let template = format!("Notice for {{user}} {tail}");
            let expected = format!("Notice for {injected} {tail}");
            let rendered = render(&template, &vars);
            prop_ensure!(
                !rendered.contains("LEAKED_VALUE"),
                "template value recursively expanded {{secret}}: {rendered:?}"
            );
            prop_ensure_eq!(
                rendered,
                expected,
                "rendered output drifted from exact non-recursive expansion"
            );

            let bounded = render_bounded(&template, &vars, *limit);
            prop_ensure!(
                bounded.encode_utf16().count() <= *limit,
                "render_bounded exceeded UTF-16 code-unit limit {limit}: len={} ({bounded:?})",
                bounded.encode_utf16().count()
            );
            if rendered.encode_utf16().count() <= *limit {
                prop_ensure_eq!(
                    bounded,
                    rendered,
                    "render_bounded altered input that fit within {limit} UTF-16 units"
                );
            } else if *limit == 0 {
                prop_ensure!(
                    bounded.is_empty(),
                    "render_bounded must be empty when limit == 0"
                );
            } else {
                let prefix = bounded.strip_suffix('…').ok_or_else(|| {
                    "truncated render_bounded output with limit > 0 must end with '…'".to_owned()
                })?;
                prop_ensure!(
                    rendered.starts_with(prefix),
                    "render_bounded prefix {prefix:?} does not match {rendered:?}"
                );
                let next_ch = rendered[prefix.len()..]
                    .chars()
                    .next()
                    .ok_or_else(|| "truncated string must have a following char".to_owned())?;
                prop_ensure!(
                    bounded.encode_utf16().count() + next_ch.len_utf16() > *limit,
                    "render_bounded stopped early before UTF-16 limit {limit}"
                );
            }
            Ok(())
        },
    );
}

#[test]
fn prop_ban_reason_preserves_tag_and_discord_length_limit() {
    check_property(
        "ban_reason_preserves_tag_and_discord_length_limit",
        0x5005,
        256,
        |rng, _| {
            let reason = gen_string(rng, 700);
            let raw_id = rng.next_u64();
            let tag_seed = if rng.bool() { Some(raw_id) } else { None };
            (reason, tag_seed)
        },
        |(reason, tag_seed)| {
            let tag = tag_seed.map(|raw| {
                BanAttemptTag::try_from(format!("{:020x}", u128::from(raw))).expect("20-hex tag")
            });
            let out = discord_reason(reason, tag.as_ref());
            prop_ensure!(
                out.chars().count() <= 512,
                "discord_reason exceeded 512 scalars (got {})",
                out.chars().count()
            );
            let tag_prefix_len = if tag.is_some() { 27 } else { 0 };
            let stripped_input = without_tag(reason);
            let actual_body = without_tag(&out);
            let expected_len = stripped_input.chars().count().min(512 - tag_prefix_len);
            prop_ensure!(
                stripped_input.starts_with(actual_body),
                "without_tag(discord_reason) is not a prefix of without_tag(reason): body={actual_body:?}"
            );
            prop_ensure_eq!(
                actual_body.chars().count(),
                expected_len,
                "without_tag(discord_reason) dropped or truncated unexpected scalars"
            );
            if let Some(expected_tag) = &tag {
                prop_ensure_eq!(
                    attempt_tag(&out),
                    Some(expected_tag.as_str()),
                    "attempt_tag lost tag in {out:?}"
                );
                prop_ensure!(
                    attempt_tag(without_tag(&out)).is_none(),
                    "without_tag retained tag prefix in {out:?}"
                );
            }
            Ok(())
        },
    );
}

#[derive(Clone, Debug)]
struct CustomRuleScopeInput {
    content: String,
    author: u64,
    channel: u64,
    roles: [u64; 2],
    skip_moderators: bool,
    exempt_channel: bool,
    exempt_role: bool,
    exempt_user: bool,
}

impl Shrink for CustomRuleScopeInput {
    fn shrink(&self) -> Vec<Self> {
        let mut out = Vec::new();
        for content in self.content.shrink() {
            out.push(Self {
                content,
                ..self.clone()
            });
        }
        for author in self.author.shrink().into_iter().filter(|&id| id >= 1) {
            out.push(Self {
                author,
                ..self.clone()
            });
        }
        for channel in self.channel.shrink().into_iter().filter(|&id| id >= 1) {
            out.push(Self {
                channel,
                ..self.clone()
            });
        }
        for role0 in self.roles[0].shrink().into_iter().filter(|&id| id >= 1) {
            out.push(Self {
                roles: [role0, self.roles[1]],
                ..self.clone()
            });
        }
        for role1 in self.roles[1].shrink().into_iter().filter(|&id| id >= 1) {
            out.push(Self {
                roles: [self.roles[0], role1],
                ..self.clone()
            });
        }
        for skip_moderators in self.skip_moderators.shrink() {
            out.push(Self {
                skip_moderators,
                ..self.clone()
            });
        }
        for exempt_channel in self.exempt_channel.shrink() {
            out.push(Self {
                exempt_channel,
                ..self.clone()
            });
        }
        for exempt_role in self.exempt_role.shrink() {
            out.push(Self {
                exempt_role,
                ..self.clone()
            });
        }
        for exempt_user in self.exempt_user.shrink() {
            out.push(Self {
                exempt_user,
                ..self.clone()
            });
        }
        out
    }
}

#[test]
fn prop_custom_rule_scope_and_everyone_attempt_invariants() {
    check_property(
        "custom_rule_scope_and_everyone_attempt_invariants",
        0x6006,
        256,
        |rng, _| CustomRuleScopeInput {
            content: gen_string(rng, 32),
            author: rng.next_u64() % 10 + 1,
            channel: rng.next_u64() % 10 + 1,
            roles: [rng.next_u64() % 10 + 1, rng.next_u64() % 10 + 1],
            skip_moderators: rng.bool(),
            exempt_channel: rng.bool(),
            exempt_role: rng.bool(),
            exempt_user: rng.bool(),
        },
        |input| {
            // Discord's mention_everyone flag must always trigger everyone_attempt.
            prop_ensure!(
                everyone_attempt_matches(&input.content, true),
                "mention_everyone=true must always match on {:?}",
                input.content
            );

            let mut rule = RuleDef {
                name: "test".into(),
                description: String::new(),
                enabled: true,
                dry_run: false,
                params: serde_json::json!({}),
                actions: vec![],
                skip_moderators: input.skip_moderators,
                whitelist_channels: if input.exempt_channel {
                    vec![input.channel]
                } else {
                    vec![]
                },
                whitelist_roles: if input.exempt_role {
                    vec![input.roles[0]]
                } else {
                    vec![]
                },
                whitelist_users: if input.exempt_user {
                    vec![input.author]
                } else {
                    vec![]
                },
                include_channels: vec![],
                log_automod: true,
                open_case: true,
            };

            // Any explicit exemption or moderator-with-skip must skip the rule.
            let expected_skip = !rule.whitelist_channels.is_empty()
                || !rule.whitelist_roles.is_empty()
                || !rule.whitelist_users.is_empty();
            prop_ensure_eq!(
                rule_scope_skips(
                    &rule,
                    input.author,
                    input.channel,
                    &input.roles,
                    false,
                    true
                ),
                expected_skip,
                "non-moderator skip mismatch"
            );
            if rule.skip_moderators {
                prop_ensure!(
                    rule_scope_skips(&rule, input.author, input.channel, &input.roles, true, true),
                    "moderator must be skipped when skip_moderators=true"
                );
            }
            // An include_channels list that excludes `channel` must always skip.
            rule.whitelist_channels.clear();
            rule.whitelist_roles.clear();
            rule.whitelist_users.clear();
            rule.include_channels = vec![input.channel + 100];
            prop_ensure!(
                rule_scope_skips(
                    &rule,
                    input.author,
                    input.channel,
                    &input.roles,
                    false,
                    true
                ),
                "channel outside include_channels must be skipped"
            );
            Ok(())
        },
    );
}

struct TempTestDir(PathBuf);

impl TempTestDir {
    fn new(label: &str) -> Self {
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        let dir = std::env::temp_dir().join(format!(
            "jmodguard_prop_{label}_{}_{:032x}",
            std::process::id(),
            rand::random::<u128>()
        ));
        builder
            .create(&dir)
            .expect("create private temp test directory");
        Self(dir)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for TempTestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn store_options(path: &Path) -> GuildStoreOptions {
    GuildStoreOptions {
        read_only: false,
        path: path.to_owned(),
        url: String::new(),
        token: String::new(),
        pool_size: 2,
    }
}

fn action_key(action: &CaseAction) -> &'static str {
    match action {
        CaseAction::Ban => "ban",
        CaseAction::Delete => "delete",
        CaseAction::Kick => "kick",
        CaseAction::Warning => "warning",
        CaseAction::Timeout => "timeout",
        CaseAction::Unban => "unban",
        CaseAction::TimeoutRemoval => "timeout_removal",
    }
}

fn outcome_key(outcome: &CaseOutcome) -> &'static str {
    match outcome {
        CaseOutcome::Attempted => "attempted",
        CaseOutcome::Succeeded => "succeeded",
        CaseOutcome::Failed => "failed",
        CaseOutcome::Uncertain => "uncertain",
    }
}

#[derive(Clone)]
struct OracleCase {
    id: String,
    action: CaseAction,
    outcome: CaseOutcome,
    subject_id: i64,
    actor_id: Option<i64>,
    occurred_at_ms: i64,
    reason: Option<String>,
    deleted: bool,
}

fn oracle_matches(
    row: &OracleCase,
    filter: &CaseFilter,
    from_ms: Option<i64>,
    until_ms: Option<i64>,
    search: Option<&str>,
) -> bool {
    if row.deleted {
        return false;
    }
    if let Some(ref action) = filter.action
        && row.action != *action
    {
        return false;
    }
    if let Some(ref outcome) = filter.outcome
        && row.outcome != *outcome
    {
        return false;
    }
    if let Some(subject) = filter.subject_id
        && row.subject_id != subject
    {
        return false;
    }
    if let Some(actor) = filter.actor_id
        && row.actor_id != Some(actor)
    {
        return false;
    }
    if let Some(from) = from_ms
        && row.occurred_at_ms < from
    {
        return false;
    }
    if let Some(until) = until_ms
        && row.occurred_at_ms >= until
    {
        return false;
    }
    if let Some(needle) = search {
        let lower = needle.to_ascii_lowercase();
        let reason_hit = row
            .reason
            .as_deref()
            .unwrap_or("")
            .to_ascii_lowercase()
            .contains(&lower);
        let id_hit = row.id.contains(&lower);
        let action_hit = action_key(&row.action).contains(&lower);
        let outcome_hit = outcome_key(&row.outcome).contains(&lower);
        let subject_hit = row.subject_id.to_string().contains(needle);
        let actor_hit = row
            .actor_id
            .filter(|id| *id != 0)
            .is_some_and(|id| id.to_string().contains(needle));
        if !(reason_hit || id_hit || action_hit || outcome_hit || subject_hit || actor_hit) {
            return false;
        }
    }
    true
}

fn oracle_cmp(
    a: &OracleCase,
    b: &OracleCase,
    sort: CaseSort,
    descending: bool,
) -> std::cmp::Ordering {
    let base = match sort {
        CaseSort::Date => a
            .occurred_at_ms
            .cmp(&b.occurred_at_ms)
            .then_with(|| a.id.cmp(&b.id)),
        CaseSort::Case => a.id.cmp(&b.id),
        CaseSort::Action => action_key(&a.action)
            .cmp(action_key(&b.action))
            .then_with(|| a.id.cmp(&b.id)),
        CaseSort::Subject => a
            .subject_id
            .cmp(&b.subject_id)
            .then_with(|| a.id.cmp(&b.id)),
        CaseSort::Actor => a
            .actor_id
            .unwrap_or(0)
            .cmp(&b.actor_id.unwrap_or(0))
            .then_with(|| a.id.cmp(&b.id)),
        CaseSort::Outcome => outcome_key(&a.outcome)
            .cmp(outcome_key(&b.outcome))
            .then_with(|| a.id.cmp(&b.id)),
    };
    if descending { base.reverse() } else { base }
}

/// Historical bug cluster: keyset cursor pagination, sort tie-breaking,
/// boundary-row deletion resilience, cross-sort cursor rejection, and tenant
/// isolation in `GuildDataStore::list_cases`.
#[tokio::test]
async fn prop_case_list_keyset_pagination_matches_oracle_and_survives_boundary_deletes() {
    let mut rng = Rng::new(0x7007);
    let temp_dir = TempTestDir::new("cases");
    let catalog_path = temp_dir.path("catalog.db");
    let store_path = temp_dir.path("store.db");

    let catalog = Db::open(&catalog_path, 2).expect("open catalog");
    let reg = register_store(&catalog, StoreId::new(), StorePolicy::Shared)
        .await
        .expect("register shared store");
    let store = GuildDataStore::initialize(store_options(&store_path), reg.clone())
        .expect("initialize guild store");

    let placement_a = assign_initial_placement(&catalog, 1001, reg.id().clone())
        .await
        .expect("assign guild A");
    store
        .bind_initial_placement(placement_a.clone())
        .await
        .expect("bind guild A");
    let scope_a = GuildDataScope::new(
        placement_a,
        GuildEnrollment {
            guild_id: 1001,
            id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            joined_at_ns: 100,
        },
    )
    .expect("scope A");
    store
        .bind_initial_membership(scope_a.clone())
        .await
        .expect("bind membership A");

    // Second guild sharing the same physical store verifies strict tenant isolation.
    let placement_b = assign_initial_placement(&catalog, 2002, reg.id().clone())
        .await
        .expect("assign guild B");
    store
        .bind_initial_placement(placement_b.clone())
        .await
        .expect("bind guild B");
    let scope_b = GuildDataScope::new(
        placement_b,
        GuildEnrollment {
            guild_id: 2002,
            id: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into(),
            joined_at_ns: 200,
        },
    )
    .expect("scope B");
    store
        .bind_initial_membership(scope_b.clone())
        .await
        .expect("bind membership B");

    let actions = [
        CaseAction::Ban,
        CaseAction::Delete,
        CaseAction::Kick,
        CaseAction::Warning,
        CaseAction::Timeout,
        CaseAction::Unban,
        CaseAction::TimeoutRemoval,
    ];
    let outcomes = [
        CaseOutcome::Attempted,
        CaseOutcome::Succeeded,
        CaseOutcome::Failed,
        CaseOutcome::Uncertain,
    ];
    let timestamps = [
        1_700_000_000_000_i64,
        1_700_000_000_000,
        1_700_000_050_000,
        1_700_000_100_000,
    ];
    let subjects = [101_i64, 102, 103, 104];
    let actors = [None, Some(501_i64), Some(502), Some(503)];
    let reasons = [
        None,
        Some("spam wave alpha".to_owned()),
        Some("RAID link beta".to_owned()),
        Some("manual cleanup".to_owned()),
    ];
    let limits = CaseLimits::default();
    let mut oracle_rows = Vec::new();

    // Insert 28 cases in guild A with intentional ties on every sort column,
    // plus 4 deleted cases and 5 cases in guild B that must never leak.
    for idx in 0..32_u32 {
        let id_str = format!("{:016x}{:016x}", rng.next_u64(), u64::from(idx));
        let op_str = format!("{:016x}{:016x}", rng.next_u64(), u64::from(idx) + 1000);
        let action = rng.pick(&actions).clone();
        let outcome = rng.pick(&outcomes).clone();
        let subject_id = *rng.pick(&subjects);
        let actor_id = *rng.pick(&actors);
        let occurred_at_ms = *rng.pick(&timestamps);
        let reason = rng.pick(&reasons).clone();
        let case_id = CaseId::try_from(id_str.clone()).expect("valid case id");
        let op_id = CaseId::try_from(op_str).expect("valid op id");
        let data = CaseData {
            ban_attempt_tag: None,
            source: CaseSource::Application {
                operation_id: op_id,
            },
            action: action.clone(),
            outcome: outcome.clone(),
            subject_id,
            actor_id,
            occurred_at_ms,
            reason: reason.clone(),
            evidence: CaseEvidence::Unavailable,
            redacted: CaseRedaction::default(),
        };
        store
            .record_case(scope_a.clone(), case_id.clone(), data, limits)
            .await
            .expect("record guild A case");
        let deleted = idx >= 28;
        if deleted {
            assert!(
                store
                    .remove_case(scope_a.clone(), case_id)
                    .await
                    .expect("remove case"),
                "expected case removal to succeed"
            );
        }
        oracle_rows.push(OracleCase {
            id: id_str,
            action,
            outcome,
            subject_id,
            actor_id,
            occurred_at_ms,
            reason,
            deleted,
        });
    }

    for idx in 0..5_u32 {
        let id_str = format!(
            "f{:015x}{:016x}",
            rng.next_u64() & 0x0fff_ffff_ffff_ffff,
            u64::from(idx)
        );
        let op_str = format!(
            "e{:015x}{:016x}",
            rng.next_u64() & 0x0fff_ffff_ffff_ffff,
            u64::from(idx)
        );
        store
            .record_case(
                scope_b.clone(),
                CaseId::try_from(id_str).expect("valid B id"),
                CaseData {
                    ban_attempt_tag: None,
                    source: CaseSource::Application {
                        operation_id: CaseId::try_from(op_str).expect("valid B op"),
                    },
                    action: CaseAction::Ban,
                    outcome: CaseOutcome::Succeeded,
                    subject_id: 101,
                    actor_id: Some(501),
                    occurred_at_ms: 1_700_000_000_000,
                    reason: Some("spam wave alpha".into()),
                    evidence: CaseEvidence::Unavailable,
                    redacted: CaseRedaction::default(),
                },
                limits,
            )
            .await
            .expect("record guild B case");
    }

    let sorts = [
        CaseSort::Date,
        CaseSort::Case,
        CaseSort::Action,
        CaseSort::Subject,
        CaseSort::Actor,
        CaseSort::Outcome,
    ];
    // Use small page sizes (< row count) so every (sort, direction) pair exercises
    // multi-page keyset cursor resume and tie-breaking across page boundaries.
    let page_sizes = [1_u32, 3, 7];

    // 1. Exhaustive sort x direction sweep against the in-memory oracle.
    for sort in sorts {
        for descending in [false, true] {
            let page_size = *rng.pick(&page_sizes);
            let mut expected_rows: Vec<&OracleCase> = oracle_rows
                .iter()
                .filter(|row| oracle_matches(row, &CaseFilter::default(), None, None, None))
                .collect();
            expected_rows.sort_by(|a, b| oracle_cmp(a, b, sort, descending));
            let expected: Vec<String> = expected_rows.iter().map(|row| row.id.clone()).collect();

            let mut collected = Vec::new();
            let mut after = None;
            let mut pages = 0;
            loop {
                let page = store
                    .list_cases(
                        scope_a.clone(),
                        CaseListQuery {
                            filter: CaseFilter::default(),
                            search: None,
                            from_ms: None,
                            until_ms: None,
                            sort,
                            descending,
                            after,
                            include_total: pages == 0,
                        },
                        page_size,
                        limits,
                    )
                    .await
                    .expect("list_cases");
                if pages == 0 {
                    assert_eq!(
                        page.total,
                        Some(expected.len() as i64),
                        "sort={sort:?} desc={descending}: total mismatch"
                    );
                }
                assert!(
                    page.entries.len() <= page_size as usize,
                    "sort={sort:?} desc={descending}: page overflow"
                );
                collected.extend(
                    page.entries
                        .into_iter()
                        .map(|(id, _)| id.as_str().to_owned()),
                );
                after = page.next;
                pages += 1;
                assert!(
                    pages <= expected.len() + 2,
                    "cursor pagination did not terminate"
                );
                if after.is_none() {
                    break;
                }
            }
            assert_eq!(
                collected, expected,
                "sort={sort:?} desc={descending} page_size={page_size}: paginated order drifted from oracle"
            );
        }
    }

    // 2. Randomized filter + search + date-window queries against the oracle.
    let search_terms = [
        None,
        Some("alpha"),
        Some("RAID"),
        Some("101"),
        Some("501"),
        Some("ban"),
    ];
    for trial in 0..32 {
        let sort = *rng.pick(&sorts);
        let descending = rng.bool();
        let filter = CaseFilter {
            action: if rng.bool() {
                Some(rng.pick(&actions).clone())
            } else {
                None
            },
            outcome: if rng.bool() {
                Some(rng.pick(&outcomes).clone())
            } else {
                None
            },
            subject_id: if rng.bool() {
                Some(*rng.pick(&subjects))
            } else {
                None
            },
            actor_id: if rng.bool() {
                Some(*rng.pick(&[501_i64, 502, 503]))
            } else {
                None
            },
        };
        let from_ms = if rng.bool() {
            Some(*rng.pick(&timestamps))
        } else {
            None
        };
        let until_ms = if rng.bool() {
            Some(*rng.pick(&timestamps) + 1)
        } else {
            None
        };
        let search = (*rng.pick(&search_terms)).map(str::to_owned);
        let page_size = *rng.pick(&[1_u32, 2, 5]);

        let mut expected_rows: Vec<&OracleCase> = oracle_rows
            .iter()
            .filter(|row| oracle_matches(row, &filter, from_ms, until_ms, search.as_deref()))
            .collect();
        expected_rows.sort_by(|a, b| oracle_cmp(a, b, sort, descending));
        let expected: Vec<String> = expected_rows.iter().map(|r| r.id.clone()).collect();

        let mut collected = Vec::new();
        let mut after = None;
        let mut pages = 0;
        loop {
            let page = store
                .list_cases(
                    scope_a.clone(),
                    CaseListQuery {
                        filter: filter.clone(),
                        search: search.clone(),
                        from_ms,
                        until_ms,
                        sort,
                        descending,
                        after,
                        include_total: pages == 0,
                    },
                    page_size,
                    limits,
                )
                .await
                .expect("filtered list_cases");
            if pages == 0 {
                assert_eq!(
                    page.total,
                    Some(expected.len() as i64),
                    "trial {trial}: total mismatch"
                );
            }
            collected.extend(
                page.entries
                    .into_iter()
                    .map(|(id, _)| id.as_str().to_owned()),
            );
            after = page.next;
            pages += 1;
            assert!(
                pages <= expected.len() + 2,
                "trial {trial} (sort={sort:?} desc={descending}): filtered pagination did not terminate"
            );
            if after.is_none() {
                break;
            }
        }
        assert_eq!(
            collected, expected,
            "trial {trial}: filtered pagination drifted from oracle"
        );
    }

    // 3. Cross-domain DB cursor rejection: a numeric Date cursor must fail on
    //    text sorts (Case/Action/Outcome), and a text Action cursor must fail on
    //    numeric sorts (Date/Subject/Actor) as well as Case/Outcome.
    //    (Exact sort-enum binding across same-type sorts like Date vs Subject is
    //    enforced by the API cursor envelope in `web::list_controls::decode_cursor`.)
    let date_page = store
        .list_cases(
            scope_a.clone(),
            CaseListQuery {
                filter: CaseFilter::default(),
                search: None,
                from_ms: None,
                until_ms: None,
                sort: CaseSort::Date,
                descending: true,
                after: None,
                include_total: false,
            },
            3,
            limits,
        )
        .await
        .expect("date page");
    let date_cursor = date_page.next.expect("expected next cursor");
    for incompatible in [CaseSort::Case, CaseSort::Action, CaseSort::Outcome] {
        let cursor_json = serde_json::to_string(&date_cursor).expect("serialize cursor");
        let cloned_cursor = serde_json::from_str(&cursor_json).expect("deserialize cursor");
        let err = store
            .list_cases(
                scope_a.clone(),
                CaseListQuery {
                    filter: CaseFilter::default(),
                    search: None,
                    from_ms: None,
                    until_ms: None,
                    sort: incompatible,
                    descending: true,
                    after: Some(cloned_cursor),
                    include_total: false,
                },
                3,
                limits,
            )
            .await
            .err()
            .expect("incompatible sort cursor must fail");
        assert!(
            matches!(err.downcast_ref::<CaseError>(), Some(CaseError::Invalid)),
            "expected CaseError::Invalid for {incompatible:?}, got {err:#}"
        );
    }
    let action_page = store
        .list_cases(
            scope_a.clone(),
            CaseListQuery {
                filter: CaseFilter::default(),
                search: None,
                from_ms: None,
                until_ms: None,
                sort: CaseSort::Action,
                descending: false,
                after: None,
                include_total: false,
            },
            3,
            limits,
        )
        .await
        .expect("action page");
    let action_cursor = action_page.next.expect("expected next action cursor");
    for incompatible in [
        CaseSort::Date,
        CaseSort::Subject,
        CaseSort::Actor,
        CaseSort::Case,
        CaseSort::Outcome,
    ] {
        let cursor_json = serde_json::to_string(&action_cursor).expect("serialize action cursor");
        let cloned_cursor = serde_json::from_str(&cursor_json).expect("deserialize action cursor");
        let err = store
            .list_cases(
                scope_a.clone(),
                CaseListQuery {
                    filter: CaseFilter::default(),
                    search: None,
                    from_ms: None,
                    until_ms: None,
                    sort: incompatible,
                    descending: false,
                    after: Some(cloned_cursor),
                    include_total: false,
                },
                3,
                limits,
            )
            .await
            .err()
            .expect("incompatible action cursor must fail");
        assert!(
            matches!(err.downcast_ref::<CaseError>(), Some(CaseError::Invalid)),
            "expected CaseError::Invalid for action cursor on {incompatible:?}, got {err:#}"
        );
    }

    // 4. Boundary-row deletion resilience: deleting the anchor row before reading
    //    the next page must resume at the exact next surviving row with zero skips/dups.
    let first_page = store
        .list_cases(
            scope_a.clone(),
            CaseListQuery {
                filter: CaseFilter::default(),
                search: None,
                from_ms: None,
                until_ms: None,
                sort: CaseSort::Date,
                descending: true,
                after: None,
                include_total: false,
            },
            5,
            limits,
        )
        .await
        .expect("first page before boundary delete");
    let anchor_id = first_page.entries.last().expect("non-empty page").0.clone();
    let resume_cursor = first_page.next.expect("next cursor");
    assert!(
        store
            .remove_case(scope_a.clone(), anchor_id.clone())
            .await
            .expect("delete boundary row")
    );
    let mut full_before_delete: Vec<&OracleCase> =
        oracle_rows.iter().filter(|row| !row.deleted).collect();
    full_before_delete.sort_by(|a, b| oracle_cmp(a, b, CaseSort::Date, true));
    let expected_remainder: Vec<String> = full_before_delete[5..]
        .iter()
        .map(|row| row.id.clone())
        .collect();

    let mut remainder = Vec::new();
    let mut after = Some(resume_cursor);
    let mut resume_pages = 0;
    while let Some(cursor) = after {
        let page = store
            .list_cases(
                scope_a.clone(),
                CaseListQuery {
                    filter: CaseFilter::default(),
                    search: None,
                    from_ms: None,
                    until_ms: None,
                    sort: CaseSort::Date,
                    descending: true,
                    after: Some(cursor),
                    include_total: false,
                },
                4,
                limits,
            )
            .await
            .expect("resume after boundary delete");
        remainder.extend(
            page.entries
                .into_iter()
                .map(|(id, _)| id.as_str().to_owned()),
        );
        after = page.next;
        resume_pages += 1;
        assert!(
            resume_pages <= expected_remainder.len() + 2,
            "boundary-delete resume loop did not terminate after anchor {anchor_id:?}"
        );
    }
    assert_eq!(
        remainder, expected_remainder,
        "deleting anchor row {anchor_id:?} broke keyset resume"
    );
}

/// Historical bug cluster: RBAC access-level lattice invariants and built-in
/// command permission floor enforcement (`effective_builtin_command`).
#[test]
fn prop_rbac_access_level_lattice_and_builtin_permission_floor() {
    assert!(AccessLevel::Dashboard < AccessLevel::Moderator);
    assert!(AccessLevel::Moderator < AccessLevel::Settings);

    let levels = [
        AccessLevel::Dashboard,
        AccessLevel::Moderator,
        AccessLevel::Settings,
    ];
    let mut rng = Rng::new(0x8008);

    // Positive ground-truth check so a broken implementation returning None always fails.
    for (idx, level) in levels.iter().enumerate() {
        let role_id = (idx as i64) + 1;
        assert_eq!(
            access_level_for_roles(
                &[AccessRole {
                    role_id,
                    level: *level
                }],
                &[role_id]
            ),
            Some(*level),
            "known mapped role must grant {level:?}"
        );
    }

    let oracle_access = |mappings: &[AccessRole], roles: &[i64]| -> Option<AccessLevel> {
        let role_set: BTreeSet<i64> = roles.iter().copied().collect();
        let mut best: Option<AccessLevel> = None;
        for m in mappings {
            if role_set.contains(&m.role_id) {
                best = best.max(Some(m.level));
            }
        }
        best
    };

    check_property(
        "rbac_access_level_lattice",
        0x8008,
        256,
        |rng, _| {
            let map_len = rng.usize(10);
            let mut mappings = Vec::with_capacity(map_len);
            let mut used_ids = BTreeSet::new();
            for _ in 0..map_len {
                let role_id = (rng.next_u64() % 20 + 1) as i64;
                if used_ids.insert(role_id) {
                    let level_idx = rng.usize(levels.len());
                    mappings.push((role_id, level_idx));
                }
            }
            let roles_a: Vec<i64> = (0..rng.usize(8))
                .map(|_| (rng.next_u64() % 25 + 1) as i64)
                .collect();
            let roles_b: Vec<i64> = (0..rng.usize(8))
                .map(|_| (rng.next_u64() % 25 + 1) as i64)
                .collect();
            (mappings, roles_a, roles_b)
        },
        |(raw_mappings, roles_a, roles_b)| {
            // Preserve distinct positive role IDs across shrinks.
            let mut seen = BTreeSet::new();
            let mappings: Vec<AccessRole> = raw_mappings
                .iter()
                .filter(|&&(role_id, level_idx)| {
                    role_id > 0 && role_id < 100 && level_idx < levels.len() && seen.insert(role_id)
                })
                .map(|&(role_id, level_idx)| AccessRole {
                    role_id,
                    level: levels[level_idx],
                })
                .collect();

            let level_a = access_level_for_roles(&mappings, roles_a);
            let level_b = access_level_for_roles(&mappings, roles_b);
            prop_ensure_eq!(
                level_a,
                oracle_access(&mappings, roles_a),
                "level_a diverged from oracle"
            );
            prop_ensure_eq!(
                level_b,
                oracle_access(&mappings, roles_b),
                "level_b diverged from oracle"
            );
            let mut union = roles_a.clone();
            union.extend_from_slice(roles_b);
            let level_union = access_level_for_roles(&mappings, &union);

            // Join/supremum + monotonicity: union grants max(level_a, level_b) and never downgrades.
            prop_ensure_eq!(
                level_union,
                level_a.max(level_b),
                "access_level_for_roles failed join law"
            );
            prop_ensure!(
                level_union >= level_a && level_union >= level_b,
                "adding roles downgraded access"
            );

            // Duplicate-idempotence and permutation-invariance.
            let mut doubled = union.clone();
            doubled.extend_from_slice(&union);
            doubled.reverse();
            let mut rev_mappings = mappings.clone();
            rev_mappings.reverse();
            prop_ensure_eq!(
                access_level_for_roles(&rev_mappings, &doubled),
                level_union,
                "permutation or duplicate roles changed access level"
            );

            // Disjoint role IDs must always grant None.
            let disjoint = [100_i64, 200, 300];
            prop_ensure_eq!(
                access_level_for_roles(&mappings, &disjoint),
                Option::<AccessLevel>::None,
                "unmapped roles granted access"
            );
            Ok(())
        },
    );

    // Command permission rank total order & unknown rejection.
    assert_eq!(command_permission_rank("everyone"), Some(0));
    assert_eq!(command_permission_rank("mod"), Some(1));
    assert_eq!(command_permission_rank("admin"), Some(2));
    assert_eq!(command_permission_rank("owner"), Some(3));
    for bad in ["", "Everyone", "ADMIN", "moderator", "root", "system"] {
        assert_eq!(
            command_permission_rank(bad),
            None,
            "unexpected rank for {bad:?}"
        );
    }

    // Built-in override floor: guild overrides can never weaken shipped permission,
    // mutate identity/category/behavior kind, or override system-admin commands.
    let shipped = default_commands();
    let perms = ["everyone", "mod", "admin", "owner", "invalid_perm"];
    let all_names: Vec<String> = shipped.iter().map(|c| c.name.clone()).collect();
    let all_shipped_aliases: Vec<String> = shipped
        .iter()
        .flat_map(|c| c.aliases.iter().cloned())
        .collect();
    for cmd in &shipped {
        let shipped_rank = command_permission_rank(&cmd.permission).unwrap_or(0);
        let other_labels: BTreeSet<String> = shipped
            .iter()
            .filter(|other| other.name != cmd.name)
            .flat_map(|other| {
                std::iter::once(other.name.to_ascii_lowercase())
                    .chain(other.aliases.iter().map(|alias| alias.to_ascii_lowercase()))
            })
            .collect();
        let other_alias_only: Vec<String> = shipped
            .iter()
            .filter(|other| other.name != cmd.name)
            .flat_map(|other| other.aliases.iter().cloned())
            .collect();
        for trial in 0..16 {
            let mut override_def = cmd.clone();
            override_def.builtin_override = rng.bool();
            override_def.name = "hijacked_name".into();
            override_def.category = "hijacked_category".into();
            override_def.permission = (*rng.pick(&perms)).to_owned();
            override_def.behavior = match &cmd.behavior {
                Behavior::Warn { .. } => Behavior::Kick {
                    default_reason: "spoofed".into(),
                },
                _ => Behavior::Warn {
                    default_reason: "spoofed".into(),
                },
            };
            let mut candidate_aliases = vec![
                rng.pick(&all_names).clone(),
                format!("custom_alias_{trial}"),
            ];
            if !other_alias_only.is_empty() {
                candidate_aliases.push(rng.pick(&other_alias_only).clone());
            } else if !all_shipped_aliases.is_empty() {
                candidate_aliases.push(rng.pick(&all_shipped_aliases).clone());
            }
            override_def.aliases = candidate_aliases;

            let effective = effective_builtin_command(&cmd.name, Some(&override_def))
                .expect("shipped built-in must resolve");
            assert_eq!(effective.name, cmd.name, "built-in name drifted");
            assert_eq!(
                effective.category, cmd.category,
                "built-in category drifted"
            );
            assert_eq!(
                std::mem::discriminant(&effective.behavior),
                std::mem::discriminant(&cmd.behavior),
                "built-in behavior kind drifted for {}",
                cmd.name
            );
            let effective_rank = command_permission_rank(&effective.permission)
                .expect("effective permission must be valid");
            assert!(
                effective_rank >= shipped_rank,
                "built-in {} permission downgraded from {} to {}",
                cmd.name,
                cmd.permission,
                effective.permission
            );
            if !override_def.builtin_override || cmd.behavior.is_system_admin_only() {
                assert_eq!(
                    effective.aliases, cmd.aliases,
                    "unflagged or system-admin built-in {} accepted override",
                    cmd.name
                );
            } else {
                for alias in &effective.aliases {
                    assert!(
                        !other_labels.contains(&alias.to_ascii_lowercase()),
                        "built-in {} kept conflicting alias {alias:?}",
                        cmd.name
                    );
                }
            }
        }
    }
}

/// Historical bug cluster: image-spam SHA-256 hash canonicalization, safe note
/// redaction bounds, and fail-closed `image_spam::Policy::parse` validation.
#[test]
fn prop_image_spam_hash_notes_and_policy_fail_closed() {
    let mut rng = Rng::new(0x9009);
    let hex_lo = b"0123456789abcdef";
    let hex_hi = b"0123456789ABCDEF";

    for case in 0..256 {
        let mut bytes = [0u8; 32];
        let mut mixed = String::with_capacity(64);
        let mut expected_lower = String::with_capacity(64);
        for slot in &mut bytes {
            let b = (rng.next_u64() & 0xff) as u8;
            *slot = b;
            let hi = (b >> 4) as usize;
            let lo = (b & 0x0f) as usize;
            expected_lower.push(hex_lo[hi] as char);
            expected_lower.push(hex_lo[lo] as char);
            mixed.push((if rng.bool() { hex_hi[hi] } else { hex_lo[hi] }) as char);
            mixed.push((if rng.bool() { hex_hi[lo] } else { hex_lo[lo] }) as char);
        }

        assert_eq!(
            parse_hash(&mixed),
            Some(bytes),
            "case {case}: parse_hash failed on valid hex {mixed}"
        );
        let canonical = canonical_image_hash(&mixed).expect("canonical_image_hash");
        assert_eq!(canonical, expected_lower, "case {case}: canonical mismatch");
        assert_eq!(
            parse_hash(&canonical),
            Some(bytes),
            "case {case}: canonical roundtrip failed"
        );

        // Mutated length or non-hex byte must always fail closed.
        assert!(parse_hash(&mixed[..63]).is_none());
        assert!(canonical_image_hash(&format!("{mixed}0")).is_err());
        let mut bad = mixed.clone();
        bad.replace_range(0..1, "g");
        assert!(parse_hash(&bad).is_none());
        assert!(canonical_image_hash(&bad).is_err());
    }

    // Safe image note invariants: reject links, mentions, control chars, >256 chars,
    // and >=15 consecutive digits (Discord snowflakes).
    for case in 0..128 {
        let raw = gen_string(&mut rng, 40);
        let res = safe_image_note(Some(raw.clone()));
        if let Ok(Some(cleaned)) = res {
            assert!(
                cleaned.chars().count() <= 256,
                "case {case}: note exceeded 256 chars"
            );
            assert!(
                !cleaned.chars().any(char::is_control),
                "case {case}: control char leaked"
            );
            assert!(!cleaned.contains("://"), "case {case}: link leaked");
            assert!(
                !cleaned.contains("<@") && !cleaned.contains("<#"),
                "case {case}: mention leaked"
            );
        }
        assert!(safe_image_note(Some(format!("see https://example.com/{case}"))).is_err());
        assert!(safe_image_note(Some(format!("user <@{}>", 100_000 + case))).is_err());
        assert!(safe_image_note(Some(format!("chan <#{}>", 100_000 + case))).is_err());
        assert!(safe_image_note(Some(format!("id 123456789012345{case}"))).is_err());
        assert!(safe_image_note(Some("a".repeat(257))).is_err());
    }

    // Policy::parse object-vs-array equivalence and fail-closed bounds & actions.
    let modes = [TEST_MODE, ENFORCE_MODE, "invalid_mode"];
    let action_sets: &[&[&str]] = &[
        &["log"],
        &["delete", "ban"],
        &["delete", "ban", "log"],
        &["ban"],
        &["delete"],
        &["delete", "ban", "warn"],
        &["delete", "timeout"],
    ];
    let mut accepted_policies = 0_usize;
    for case in 0..256 {
        let mode = *rng.pick(&modes);
        let window_secs = *rng.pick(&[0_u64, 1, 60, 600, 601]);
        let min_channels = *rng.pick(&[0_u64, 1, 2, 5, 10, 11]);
        let min_attachments = *rng.pick(&[0_u64, 1, 4, 10, 11]);
        let dry_run = rng.bool();
        let chosen_actions = *rng.pick(action_sets);
        let actions: Vec<ActionDef> = chosen_actions
            .iter()
            .map(|a| ActionDef {
                at: 1,
                action: (*a).to_owned(),
                duration_minutes: 0,
                delete_days: 0,
                purge_last_hour: false,
                reason: String::new(),
            })
            .collect();

        let make_rule = |params| RuleDef {
            name: "image_spam".into(),
            description: String::new(),
            enabled: true,
            dry_run,
            params,
            actions: actions.clone(),
            skip_moderators: true,
            whitelist_channels: vec![],
            whitelist_roles: vec![],
            whitelist_users: vec![],
            include_channels: vec![],
            log_automod: true,
            open_case: true,
        };
        let obj_rule = make_rule(serde_json::json!({
            "mode": mode,
            "window_secs": window_secs,
            "min_channels": min_channels,
            "min_attachments": min_attachments,
        }));
        let arr_rule = make_rule(serde_json::json!([
            mode,
            window_secs,
            min_channels,
            min_attachments,
        ]));

        let obj_res = image_spam::Policy::parse(&obj_rule);
        let arr_res = image_spam::Policy::parse(&arr_rule);
        let bounds_ok = (1..=600).contains(&window_secs)
            && (2..=10).contains(&min_channels)
            && (1..=10).contains(&min_attachments);
        let mode_and_actions_ok = match mode {
            TEST_MODE => dry_run && chosen_actions.iter().all(|a| *a == "log"),
            ENFORCE_MODE if dry_run => chosen_actions.iter().all(|a| *a == "log"),
            ENFORCE_MODE => {
                chosen_actions.contains(&"delete")
                    && chosen_actions.contains(&"ban")
                    && chosen_actions
                        .iter()
                        .all(|a| matches!(*a, "delete" | "ban" | "log"))
            }
            _ => false,
        };
        let expected_ok = bounds_ok && mode_and_actions_ok;
        assert_eq!(
            obj_res.is_ok(),
            expected_ok,
            "case {case}: object Policy::parse acceptance drifted (mode={mode:?}, dry_run={dry_run}, actions={chosen_actions:?})"
        );
        assert_eq!(
            arr_res.is_ok(),
            expected_ok,
            "case {case}: array Policy::parse acceptance drifted (mode={mode:?}, dry_run={dry_run}, actions={chosen_actions:?})"
        );
        if let (Ok(obj_pol), Ok(arr_pol)) = (obj_res, arr_res) {
            accepted_policies += 1;
            assert!(
                mode == TEST_MODE || mode == ENFORCE_MODE,
                "case {case}: invalid mode {mode:?} accepted"
            );
            assert_eq!(obj_pol.mode, arr_pol.mode);
            assert_eq!(obj_pol.window_secs, arr_pol.window_secs);
            assert_eq!(obj_pol.min_channels, arr_pol.min_channels);
            assert_eq!(obj_pol.min_attachments, arr_pol.min_attachments);
            assert_eq!(obj_pol.enforce, arr_pol.enforce);
            assert_eq!(obj_pol.enforce, mode == ENFORCE_MODE && !dry_run);
        }
        // Extra unknown field must always fail closed.
        let extra_rule = make_rule(serde_json::json!({
            "mode": mode,
            "window_secs": window_secs,
            "min_channels": min_channels,
            "min_attachments": min_attachments,
            "unexpected": true,
        }));
        assert!(image_spam::Policy::parse(&extra_rule).is_err());
    }
    assert!(
        accepted_policies > 0,
        "expected randomized sweep to accept at least one valid policy"
    );

    // Explicit invalid_mode rejection even with valid bounds and valid enforcing actions.
    let invalid_mode_rule = |params| RuleDef {
        name: "image_spam".into(),
        description: String::new(),
        enabled: true,
        dry_run: false,
        params,
        actions: ["delete", "ban"]
            .into_iter()
            .map(|a| ActionDef {
                at: 1,
                action: a.to_owned(),
                duration_minutes: 0,
                delete_days: 0,
                purge_last_hour: false,
                reason: String::new(),
            })
            .collect(),
        skip_moderators: true,
        whitelist_channels: vec![],
        whitelist_roles: vec![],
        whitelist_users: vec![],
        include_channels: vec![],
        log_automod: true,
        open_case: true,
    };
    assert!(
        image_spam::Policy::parse(&invalid_mode_rule(serde_json::json!({
            "mode": "invalid_mode",
            "window_secs": 60,
            "min_channels": 3,
            "min_attachments": 2,
        })))
        .is_err()
    );
    assert!(
        image_spam::Policy::parse(&invalid_mode_rule(serde_json::json!([
            "invalid_mode",
            60,
            3,
            2,
        ])))
        .is_err()
    );
}

/// Historical bug cluster: Discord duration formatting bijective roundtrip,
/// canonical unit ordering, template key extraction, and timestamp boundaries.
#[test]
fn prop_duration_formatting_bijection_and_template_boundaries() {
    let units: [(&str, u64); 7] = [
        ("y", 31_104_000),
        ("mo", 2_592_000),
        ("w", 604_800),
        ("d", 86_400),
        ("h", 3_600),
        ("m", 60),
        ("s", 1),
    ];

    let parse_canonical_duration = |formatted: &str| -> Result<u64, String> {
        if formatted == "0s" {
            return Ok(0);
        }
        let tokens: Vec<&str> = formatted.split(' ').collect();
        prop_ensure!(!tokens.is_empty(), "empty duration string");
        let mut total = 0_u128;
        let mut prev_unit_idx: Option<usize> = None;
        for (pos, token) in tokens.iter().enumerate() {
            let (idx, (unit, weight)) = units
                .iter()
                .enumerate()
                .find(|(_, (u, _))| {
                    token.ends_with(u)
                        && !token[..token.len() - u.len()].is_empty()
                        && token[..token.len() - u.len()]
                            .bytes()
                            .all(|b| b.is_ascii_digit())
                })
                .ok_or_else(|| format!("invalid duration token {token:?} in {formatted:?}"))?;
            let count: u64 = token[..token.len() - unit.len()]
                .parse()
                .map_err(|err| format!("non-numeric duration count in {token:?}: {err}"))?;
            if pos == 0 || pos + 1 == tokens.len() {
                prop_ensure!(count > 0, "leading or trailing zero unit in {formatted:?}");
            }
            if let Some(prev) = prev_unit_idx {
                prop_ensure_eq!(
                    idx,
                    prev + 1,
                    "units must be contiguous descending in {formatted:?}"
                );
            }
            prev_unit_idx = Some(idx);
            total += u128::from(count) * u128::from(*weight);
        }
        u64::try_from(total)
            .map_err(|err| format!("duration sum overflow for {formatted:?}: {err}"))
    };

    let boundaries = [
        0_u64,
        1,
        59,
        60,
        61,
        3_599,
        3_600,
        86_399,
        86_400,
        86_438,
        604_799,
        604_800,
        2_591_999,
        2_592_000,
        31_103_999,
        31_104_000,
        31_104_001,
        u64::MAX - 1,
        u64::MAX,
    ];
    let mut rng = Rng::new(0xa00a);
    check_property(
        "duration_formatting_bijection",
        0xa00a,
        boundaries.len() + 512,
        |rng, case| {
            if let Some(&b) = boundaries.get(case) {
                b
            } else {
                match rng.usize(4) {
                    0 => rng.next_u64() % 100_000,
                    1 => rng.next_u64() % 100_000_000,
                    2 => rng.next_u64() % 10_000_000_000,
                    _ => rng.next_u64(),
                }
            }
        },
        |&secs| {
            let formatted = format_duration(secs);
            prop_ensure_eq!(
                format_compact_duration(secs),
                formatted,
                "compact duration diverged for {secs}"
            );
            prop_ensure_eq!(
                parse_canonical_duration(&formatted)?,
                secs,
                "duration roundtrip failed for {secs} -> {formatted:?}"
            );
            Ok(())
        },
    );

    // Template key extraction and presentation-boundary timestamp formatting.
    for case in 0..128 {
        let cleanup_var = *rng.pick(AUTOMOD_CLEANUP_VARIABLES);
        let prefix = gen_ascii_word(&mut rng, 1, 8);
        let suffix = gen_ascii_word(&mut rng, 1, 8);
        let with_cleanup = format!("{prefix} {{{cleanup_var}}} {{user}} {suffix}");
        assert!(
            uses_automod_cleanup(&with_cleanup),
            "case {case}: failed to detect cleanup var {cleanup_var}"
        );
        let keys: Vec<&str> = template_keys(&with_cleanup).collect();
        assert!(keys.contains(&cleanup_var) && keys.contains(&"user"));

        let without_cleanup = format!("{prefix} {{user}} {{reason}} {suffix}");
        assert!(
            !uses_automod_cleanup(&without_cleanup),
            "case {case}: false positive cleanup detection on {without_cleanup:?}"
        );

        let mut vars = BTreeMap::new();
        let day = (rng.next_u64() % 28 + 1) as u32;
        let hour = (rng.next_u64() % 24) as u32;
        let ts = format!("2026-04-{day:02}T{hour:02}:15:30.123456Z");
        vars.insert("time".into(), ts.clone());
        vars.insert("account_created".into(), "not-a-timestamp".into());
        vars.insert("joined".into(), ts);
        vars.insert("other_timestamp".into(), "2026-04-01T00:00:00Z".into());
        format_log_timestamps(&mut vars);
        assert!(vars["time"].ends_with(" UTC") && !vars["time"].contains('.'));
        assert_eq!(vars["time"], vars["joined"]);
        assert_eq!(vars["account_created"], "not-a-timestamp");
        assert_eq!(vars["other_timestamp"], "2026-04-01T00:00:00Z");
    }
}

#[test]
fn shrinker_minimizes_strings_numbers_vecs_and_tuples() {
    // 1. Adversarial Unicode string failing when it contains '🦀' shrinks to "🦀".
    let str_failure = run_property(
        0xbeef,
        64,
        |rng, _| format!("{}🦀{}", gen_string(rng, 24), gen_string(rng, 24)),
        |s| {
            prop_ensure!(!s.contains('🦀'), "found crab in {s:?}");
            Ok(())
        },
    )
    .expect_err("synthetic string property must fail");
    assert_eq!(str_failure.minimal_input, "🦀");
    assert!(str_failure.shrink_steps > 0);

    // 2. Tuple of (u64, Vec<i64>, Option<bool>) shrinks every component to its exact boundary.
    let tuple_failure = run_property(
        0xcafe,
        32,
        |rng, _| {
            let n = 500 + (rng.next_u64() % 10_000);
            let mut items: Vec<i64> = (0..12).map(|_| (rng.next_u64() % 100) as i64).collect();
            items.insert(5, 42);
            (n, items, Some(true))
        },
        |(n, items, flag)| {
            prop_ensure!(
                !(*n >= 17 && items.iter().any(|&v| v >= 9) && flag.is_some()),
                "synthetic threshold hit"
            );
            Ok(())
        },
    )
    .expect_err("synthetic tuple property must fail");
    assert_eq!(
        tuple_failure.minimal_input,
        (17_u64, vec![9_i64], Some(false))
    );
    assert!(tuple_failure.shrink_steps > 0);

    // 3. Negative i64 shrinks toward 0 without overflowing on i64::MIN.
    let neg_failure = run_property(
        0xdead,
        16,
        |_, _| i64::MIN,
        |&v| {
            prop_ensure!(v > -13, "too negative: {v}");
            Ok(())
        },
    )
    .expect_err("synthetic negative i64 property must fail");
    assert_eq!(neg_failure.minimal_input, -13_i64);
    assert!(neg_failure.shrink_steps > 0);
    assert!(!neg_failure.shrink_exhausted);
    assert!(!str_failure.shrink_exhausted);
    assert!(!tuple_failure.shrink_exhausted);
}
