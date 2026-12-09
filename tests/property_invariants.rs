//! Deterministic property-based invariant suites encoding core historical
//! bug-fix classes without adding external dependencies.
//!
//! Each property tests hundreds of generated edge-case inputs from a fixed
//! SplitMix64 seed and prints the exact failing seed and input on failure.

use std::collections::{BTreeMap, BTreeSet};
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

    for case in 0..256 {
        let map_len = rng.usize(10);
        let mut mappings = Vec::with_capacity(map_len);
        let mut used_ids = BTreeSet::new();
        for _ in 0..map_len {
            let role_id = (rng.next_u64() % 20 + 1) as i64;
            if used_ids.insert(role_id) {
                mappings.push(AccessRole {
                    role_id,
                    level: *rng.pick(&levels),
                });
            }
        }
        let roles_a: Vec<i64> = (0..rng.usize(8))
            .map(|_| (rng.next_u64() % 25 + 1) as i64)
            .collect();
        let roles_b: Vec<i64> = (0..rng.usize(8))
            .map(|_| (rng.next_u64() % 25 + 1) as i64)
            .collect();

        let level_a = access_level_for_roles(&mappings, &roles_a);
        let level_b = access_level_for_roles(&mappings, &roles_b);
        assert_eq!(
            level_a,
            oracle_access(&mappings, &roles_a),
            "case {case}: level_a diverged from oracle"
        );
        assert_eq!(
            level_b,
            oracle_access(&mappings, &roles_b),
            "case {case}: level_b diverged from oracle"
        );
        let mut union = roles_a.clone();
        union.extend_from_slice(&roles_b);
        let level_union = access_level_for_roles(&mappings, &union);

        // Join/supremum + monotonicity: union grants max(level_a, level_b) and never downgrades.
        assert_eq!(
            level_union,
            level_a.max(level_b),
            "case {case}: access_level_for_roles failed join law"
        );
        assert!(
            level_union >= level_a && level_union >= level_b,
            "case {case}: adding roles downgraded access"
        );

        // Duplicate-idempotence and permutation-invariance.
        let mut doubled = union.clone();
        doubled.extend_from_slice(&union);
        doubled.reverse();
        let mut rev_mappings = mappings.clone();
        rev_mappings.reverse();
        assert_eq!(
            access_level_for_roles(&rev_mappings, &doubled),
            level_union,
            "case {case}: permutation or duplicate roles changed access level"
        );

        // Disjoint role IDs must always grant None.
        let disjoint = [100_i64, 200, 300];
        assert_eq!(
            access_level_for_roles(&mappings, &disjoint),
            None,
            "case {case}: unmapped roles granted access"
        );
    }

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

    let parse_canonical_duration = |formatted: &str| -> u64 {
        if formatted == "0s" {
            return 0;
        }
        let tokens: Vec<&str> = formatted.split(' ').collect();
        assert!(!tokens.is_empty(), "empty duration string");
        let mut total = 0_u128;
        let mut prev_unit_idx: Option<usize> = None;
        for (pos, token) in tokens.iter().enumerate() {
            let (idx, (unit, weight)) = units
                .iter()
                .enumerate()
                .find(|(_, (u, _))| {
                    token.ends_with(u)
                        && token[..token.len() - u.len()]
                            .bytes()
                            .all(|b| b.is_ascii_digit())
                })
                .unwrap_or_else(|| panic!("invalid duration token {token:?} in {formatted:?}"));
            let count: u64 = token[..token.len() - unit.len()]
                .parse()
                .expect("numeric count");
            if pos == 0 || pos + 1 == tokens.len() {
                assert!(count > 0, "leading or trailing zero unit in {formatted:?}");
            }
            if let Some(prev) = prev_unit_idx {
                assert_eq!(
                    idx,
                    prev + 1,
                    "units must be contiguous descending in {formatted:?}"
                );
            }
            prev_unit_idx = Some(idx);
            total += u128::from(count) * u128::from(*weight);
        }
        u64::try_from(total).expect("duration sum fits u64")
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
    let mut samples: Vec<u64> = boundaries.to_vec();
    for _ in 0..512 {
        let v = match rng.usize(4) {
            0 => rng.next_u64() % 100_000,
            1 => rng.next_u64() % 100_000_000,
            2 => rng.next_u64() % 10_000_000_000,
            _ => rng.next_u64(),
        };
        samples.push(v);
    }

    for secs in samples {
        let formatted = format_duration(secs);
        assert_eq!(
            format_compact_duration(secs),
            formatted,
            "compact duration diverged for {secs}"
        );
        assert_eq!(
            parse_canonical_duration(&formatted),
            secs,
            "duration roundtrip failed for {secs} -> {formatted:?}"
        );
    }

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
