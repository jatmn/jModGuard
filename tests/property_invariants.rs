//! Deterministic property-based invariant suites encoding core historical
//! bug-fix classes without adding external dependencies.
//!
//! Each property tests hundreds of generated edge-case inputs from a fixed
//! SplitMix64 seed and prints the exact failing seed and input on failure.

use std::collections::BTreeMap;

use jmodguard::ban_reason::{BanAttemptTag, attempt_tag, discord_reason, without_tag};
use jmodguard::custom_rules::{everyone_attempt_matches, rule_scope_skips};
use jmodguard::known_spam::{CompiledList, Entry};
use jmodguard::normalize::{
    badword_literal, compact_normalized, compile_user_regex, literal_badword_pattern,
    matches_badword, normalize_compact, normalize_lenient,
};
use jmodguard::templates::{render, render_bounded};
use jmodguard::types::RuleDef;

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
    let mut rng = Rng::new(0x1001);
    for case in 0..512 {
        let input = gen_string(&mut rng, 48);
        let lenient = normalize_lenient(&input);
        let compact = normalize_compact(&input);

        assert_eq!(
            compact,
            compact_normalized(&lenient),
            "case {case}: normalize_compact drifted from compact_normalized(normalize_lenient) on {input:?}"
        );
        assert_eq!(
            normalize_lenient(&lenient),
            lenient,
            "case {case}: normalize_lenient not idempotent on {input:?}"
        );
        assert_eq!(
            normalize_compact(&compact),
            compact,
            "case {case}: normalize_compact not idempotent on {input:?}"
        );
        assert!(
            !compact
                .chars()
                .any(|c| c.is_whitespace() || c.is_ascii_uppercase() || ZERO_WIDTH.contains(&c)),
            "case {case}: normalize_compact retained forbidden chars on {input:?} -> {compact:?}"
        );
    }
}

#[test]
fn prop_literal_badword_roundtrip_and_obfuscated_matching() {
    let mut rng = Rng::new(0x2002);
    for case in 0..256 {
        let word = gen_ascii_word(&mut rng, 3, 12);
        let pat = literal_badword_pattern(&word).expect("valid ASCII word pattern");
        assert_eq!(
            badword_literal(&pat).as_deref(),
            Some(word.as_str()),
            "case {case}: badword_literal roundtrip failed for {word:?} ({pat:?})"
        );
        let re = compile_user_regex(&pat).expect("literal pattern must compile");

        // Exact word, uppercase, and spaced obfuscation must all match.
        let spaced: String = word
            .chars()
            .map(|c| c.to_string())
            .collect::<Vec<_>>()
            .join(" ");
        for variant in [word.clone(), word.to_ascii_uppercase(), spaced] {
            let norm = normalize_lenient(&variant);
            assert!(
                matches_badword(&variant, &norm, &re),
                "case {case}: failed to match {variant:?} against {pat:?}"
            );
        }
    }
}

#[test]
fn prop_known_spam_lazy_equals_eager_and_never_upgrades_malformed_schemes() {
    let mut rng = Rng::new(0x3003);
    for case in 0..256 {
        let host = format!("{}.example", gen_ascii_word(&mut rng, 3, 8));
        let path = gen_ascii_word(&mut rng, 2, 6);
        let phrase = gen_ascii_word(&mut rng, 4, 10);
        let rows = vec![
            Entry::new("sample", &phrase, None).unwrap(),
            Entry::new("url", &format!("https://{host}/{path}*"), None).unwrap(),
        ];
        let compiled = CompiledList::new(&rows);

        let (sample, must_match) = match case % 4 {
            0 => (gen_string(&mut rng, 40), false),
            1 => (format!("check https://{host}/{path}extra now"), true),
            2 => (phrase.clone(), true),
            _ => (
                format!("{} https://{host}/{path}x", gen_string(&mut rng, 12)),
                true,
            ),
        };
        let norm = normalize_lenient(&sample);
        let compact = compact_normalized(&norm);
        let eager = compiled.matches(&sample);
        let forms = compiled.matches_forms(&sample, &norm, &compact);
        let lazy = compiled.matches_lazy_forms(&sample, || &norm, || &compact);
        if must_match {
            assert!(eager, "case {case}: expected positive match on {sample:?}");
        }
        assert_eq!(eager, forms, "case {case}: eager != forms on {sample:?}");
        assert_eq!(eager, lazy, "case {case}: eager != lazy on {sample:?}");

        // Zero-width chars inside the scheme prefix must never turn a malformed
        // scheme into an HTTP(S) URL match.
        let malformed = format!("ht\u{200B}tps://{host}/{path}x");
        assert!(
            !compiled.matches(&malformed),
            "case {case}: malformed zero-width scheme matched {malformed:?}"
        );
    }
}

#[test]
fn prop_template_render_is_non_recursive_and_respects_scalar_bound() {
    let mut rng = Rng::new(0x4004);
    for case in 0..256 {
        let mut vars = BTreeMap::new();
        let injected = format!("{{secret}} {}", gen_string(&mut rng, 20));
        vars.insert("user".to_owned(), injected.clone());
        vars.insert("secret".to_owned(), "LEAKED_VALUE".to_owned());

        let tail = gen_string(&mut rng, 24);
        let template = format!("Notice for {{user}} {tail}");
        let expected = format!("Notice for {injected} {tail}");
        let rendered = render(&template, &vars);
        assert!(
            !rendered.contains("LEAKED_VALUE"),
            "case {case}: template value recursively expanded {{secret}}: {rendered:?}"
        );
        assert_eq!(
            rendered, expected,
            "case {case}: rendered output drifted from exact non-recursive expansion"
        );

        let limit = rng.usize(64);
        let bounded = render_bounded(&template, &vars, limit);
        assert!(
            bounded.encode_utf16().count() <= limit,
            "case {case}: render_bounded exceeded UTF-16 code-unit limit {limit}: len={} ({bounded:?})",
            bounded.encode_utf16().count()
        );
        if rendered.encode_utf16().count() <= limit {
            assert_eq!(
                bounded, rendered,
                "case {case}: render_bounded altered input that fit within {limit} UTF-16 units"
            );
        } else if limit == 0 {
            assert!(
                bounded.is_empty(),
                "case {case}: render_bounded must be empty when limit == 0"
            );
        } else {
            let prefix = bounded
                .strip_suffix('…')
                .expect("truncated render_bounded output with limit > 0 must end with '…'");
            assert!(
                rendered.starts_with(prefix),
                "case {case}: render_bounded prefix {prefix:?} does not match {rendered:?}"
            );
            let next_ch = rendered[prefix.len()..]
                .chars()
                .next()
                .expect("truncated string must have a following char");
            assert!(
                bounded.encode_utf16().count() + next_ch.len_utf16() > limit,
                "case {case}: render_bounded stopped early before UTF-16 limit {limit}"
            );
        }
    }
}

#[test]
fn prop_ban_reason_preserves_tag_and_discord_length_limit() {
    let mut rng = Rng::new(0x5005);
    for case in 0..256 {
        let reason = gen_string(&mut rng, 700);
        let id = format!("{:020x}", rng.next_u64() as u128);
        let tag = if rng.bool() {
            Some(BanAttemptTag::try_from(id).expect("20-hex tag"))
        } else {
            None
        };
        let out = discord_reason(&reason, tag.as_ref());
        assert!(
            out.chars().count() <= 512,
            "case {case}: discord_reason exceeded 512 scalars (got {})",
            out.chars().count()
        );
        if let Some(expected_tag) = &tag {
            assert_eq!(
                attempt_tag(&out),
                Some(expected_tag.as_str()),
                "case {case}: attempt_tag lost tag in {out:?}"
            );
            assert!(
                attempt_tag(without_tag(&out)).is_none(),
                "case {case}: without_tag retained tag prefix in {out:?}"
            );
        }
    }
}

#[test]
fn prop_custom_rule_scope_and_everyone_attempt_invariants() {
    let mut rng = Rng::new(0x6006);
    for case in 0..256 {
        let content = gen_string(&mut rng, 32);
        // Discord's mention_everyone flag must always trigger everyone_attempt.
        assert!(
            everyone_attempt_matches(&content, true),
            "case {case}: mention_everyone=true must always match on {content:?}"
        );

        let author = rng.next_u64() % 10 + 1;
        let channel = rng.next_u64() % 10 + 1;
        let roles = [rng.next_u64() % 10 + 1, rng.next_u64() % 10 + 1];
        let mut rule = RuleDef {
            name: "test".into(),
            description: String::new(),
            enabled: true,
            dry_run: false,
            params: serde_json::json!({}),
            actions: vec![],
            skip_moderators: rng.bool(),
            whitelist_channels: if rng.bool() { vec![channel] } else { vec![] },
            whitelist_roles: if rng.bool() { vec![roles[0]] } else { vec![] },
            whitelist_users: if rng.bool() { vec![author] } else { vec![] },
            include_channels: vec![],
            log_automod: true,
            open_case: true,
        };

        // Any explicit exemption or moderator-with-skip must skip the rule.
        let expected_skip = !rule.whitelist_channels.is_empty()
            || !rule.whitelist_roles.is_empty()
            || !rule.whitelist_users.is_empty();
        assert_eq!(
            rule_scope_skips(&rule, author, channel, &roles, false, true),
            expected_skip,
            "case {case}: non-moderator skip mismatch"
        );
        if rule.skip_moderators {
            assert!(
                rule_scope_skips(&rule, author, channel, &roles, true, true),
                "case {case}: moderator must be skipped when skip_moderators=true"
            );
        }
        // An include_channels list that excludes `channel` must always skip.
        rule.whitelist_channels.clear();
        rule.whitelist_roles.clear();
        rule.whitelist_users.clear();
        rule.include_channels = vec![channel + 100];
        assert!(
            rule_scope_skips(&rule, author, channel, &roles, false, true),
            "case {case}: channel outside include_channels must be skipped"
        );
    }
}
