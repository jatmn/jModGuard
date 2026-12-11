#![cfg(test)]

use jmodguard::ban_reason::{self, BanAttemptTag};
use jmodguard::db::guild_data::{
    CaseAction, CaseData, CaseEvidence, CaseFilter, CaseId, CaseLimits, CaseListQuery, CaseOutcome,
    CaseRedaction, CaseSort, CaseSource, DeletionOrigin, DeletionRequestId, DeletionStep,
    GuildDataScope, GuildDataStore, GuildStoreOptions, VerificationMethod,
};
use jmodguard::db::guild_stores::{StoreId, StorePolicy, assign_initial_placement, register_store};
use jmodguard::db::{Db, GuildEnrollment, enroll_guild};
use std::collections::HashSet;
use std::path::PathBuf;

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "jmodguard_{prefix}_{:032x}",
            rand::random::<u128>()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Conformance with tests/models/case-pagination.smt2:
/// - Total ordering across tied sort keys + fixed-width hex case IDs
/// - Redacted subject_id = 0 produces a valid continuation cursor (`a >= 0`)
/// - Finite snapshot pagination terminates, advances every page, returns
///   exact `next_after.is_some() == (remaining > 0)` lookahead, and yields a
///   disjoint union equal to the full snapshot across all sorts, directions,
///   and page sizes
/// - Ban reason prefix (0 or 27 ASCII chars) distributes over 512-scalar truncation.
#[tokio::test]
async fn smt_case_pagination_total_order_redacted_cursor_and_ban_reason_prefix() {
    let dir = TempDir::new("smt_case_pagination");
    let core = Db::open(&dir.0.join("core.db"), 2).expect("open core db");
    let guild_id = 9_007_199_254_740_993_i64;
    let reg = register_store(&core, StoreId::new(), StorePolicy::Shared)
        .await
        .expect("register store");
    let enrollment: GuildEnrollment = enroll_guild(&core, guild_id, 100)
        .await
        .expect("enroll guild")
        .expect("active enrollment");
    let placement = assign_initial_placement(&core, guild_id, reg.id().clone())
        .await
        .expect("assign placement");
    let store = GuildDataStore::initialize(
        GuildStoreOptions {
            path: dir.0.join("guild.db"),
            url: String::new(),
            token: String::new(),
            pool_size: 2,
            read_only: false,
        },
        reg,
    )
    .expect("initialize guild store");
    store
        .bind_initial_placement(placement.clone())
        .await
        .expect("bind placement");
    let scope = GuildDataScope::new(placement, enrollment).expect("scope");
    store
        .bind_initial_membership(scope.clone())
        .await
        .expect("bind membership");

    // Seed 7 cases: first two belong to subject 777 and are redacted via the
    // real deletion-request pipeline so SQLite stores subject_id = 0
    // (SMT counterexample #3/#4), alongside tied timestamps, actions, outcomes,
    // and None/Some actors.
    let redacted_subject_id = 777_i64;
    let cases = [
        (
            "00000000000000000000000000000001",
            redacted_subject_id,
            None,
            1_700_000_000_000_i64,
            CaseAction::Ban,
            CaseOutcome::Succeeded,
        ),
        (
            "00000000000000000000000000000002",
            redacted_subject_id,
            Some(501),
            1_700_000_000_000,
            CaseAction::Ban,
            CaseOutcome::Succeeded,
        ),
        (
            "00000000000000000000000000000003",
            101,
            Some(501),
            1_700_000_000_000,
            CaseAction::Warning,
            CaseOutcome::Failed,
        ),
        (
            "00000000000000000000000000000004",
            101,
            None,
            1_700_000_000_100,
            CaseAction::Kick,
            CaseOutcome::Attempted,
        ),
        (
            "00000000000000000000000000000005",
            202,
            Some(502),
            1_700_000_000_100,
            CaseAction::Timeout,
            CaseOutcome::Uncertain,
        ),
        (
            "00000000000000000000000000000006",
            202,
            Some(502),
            1_700_000_000_200,
            CaseAction::Delete,
            CaseOutcome::Succeeded,
        ),
        (
            "00000000000000000000000000000007",
            303,
            Some(503),
            1_700_000_000_200,
            CaseAction::Unban,
            CaseOutcome::Succeeded,
        ),
    ];
    let expected_ids: HashSet<String> = cases.iter().map(|c| c.0.to_owned()).collect();
    let case_count = cases.len();
    #[derive(Clone)]
    struct OracleRow {
        id: String,
        subject_id: i64,
        actor_id: Option<i64>,
        occurred_at_ms: i64,
        action: &'static str,
        outcome: &'static str,
    }
    let oracle_rows: Vec<OracleRow> = cases
        .iter()
        .map(
            |(id, subject_id, actor_id, occurred_at_ms, action, outcome)| {
                let stored_subject = if *subject_id == redacted_subject_id {
                    0
                } else {
                    *subject_id
                };
                let action_str = match action {
                    CaseAction::Ban => "ban",
                    CaseAction::Delete => "delete",
                    CaseAction::Kick => "kick",
                    CaseAction::Warning => "warning",
                    CaseAction::Timeout => "timeout",
                    CaseAction::Unban => "unban",
                    CaseAction::TimeoutRemoval => "timeout_removal",
                };
                let outcome_str = match outcome {
                    CaseOutcome::Attempted => "attempted",
                    CaseOutcome::Succeeded => "succeeded",
                    CaseOutcome::Failed => "failed",
                    CaseOutcome::Uncertain => "uncertain",
                };
                OracleRow {
                    id: (*id).to_owned(),
                    subject_id: stored_subject,
                    actor_id: *actor_id,
                    occurred_at_ms: *occurred_at_ms,
                    action: action_str,
                    outcome: outcome_str,
                }
            },
        )
        .collect();
    let limits = CaseLimits::default();
    for (idx, (id, subject_id, actor_id, occurred_at_ms, action, outcome)) in
        cases.into_iter().enumerate()
    {
        let case_id = CaseId::try_from(id.to_owned()).expect("valid case id");
        let op_id = CaseId::try_from(format!("{:032x}", idx + 100)).expect("valid op id");
        let data = CaseData {
            ban_attempt_tag: None,
            source: CaseSource::Application {
                operation_id: op_id,
            },
            action,
            outcome,
            subject_id,
            actor_id,
            occurred_at_ms,
            reason: Some(format!("case {idx}")),
            evidence: CaseEvidence::Unavailable,
            redacted: CaseRedaction::default(),
        };
        store
            .record_case(scope.clone(), case_id, data, limits)
            .await
            .expect("record case");
    }

    let req_id = DeletionRequestId::new();
    let actor = 9_007_199_254_740_993_i64;
    let now_ms = 1_700_000_500_000_i64;
    store
        .create_deletion_request_at(
            scope.clone(),
            DeletionOrigin::Guild,
            req_id.clone(),
            redacted_subject_id,
            actor,
            now_ms,
            None,
        )
        .await
        .expect("create deletion request");
    store
        .step_deletion_request(
            scope.clone(),
            DeletionOrigin::Guild,
            req_id.clone(),
            DeletionStep::Verify(VerificationMethod::DiscordDm),
            actor,
            now_ms + 1,
        )
        .await
        .expect("verify deletion request");
    store
        .step_deletion_request(
            scope.clone(),
            DeletionOrigin::Guild,
            req_id.clone(),
            DeletionStep::Confirm,
            actor,
            now_ms + 2,
        )
        .await
        .expect("confirm deletion request");
    let mut redact_after = None;
    loop {
        redact_after = store
            .redact_subject_cases(
                scope.clone(),
                req_id.clone(),
                redacted_subject_id,
                redact_after,
                now_ms + 3,
            )
            .await
            .expect("redact subject cases");
        if redact_after.is_none() {
            break;
        }
    }

    // Confirm the redacted cases genuinely have subject_id == 0 in SQLite.
    let redacted_check = store
        .list_cases(
            scope.clone(),
            CaseListQuery {
                filter: CaseFilter::default(),
                search: None,
                from_ms: None,
                until_ms: None,
                sort: CaseSort::Subject,
                descending: false,
                after: None,
                include_total: false,
            },
            2,
            limits,
        )
        .await
        .expect("list redacted subject cases");
    assert_eq!(redacted_check.entries.len(), 2);
    assert!(
        redacted_check
            .entries
            .iter()
            .all(|(_, s)| s.subject_id == 0 && s.subject_redacted),
        "redacted cases must have subject_id = 0 for SMT cursor conformance"
    );

    let all_sorts = [
        CaseSort::Date,
        CaseSort::Case,
        CaseSort::Action,
        CaseSort::Subject,
        CaseSort::Actor,
        CaseSort::Outcome,
    ];
    for sort in all_sorts {
        for descending in [false, true] {
            let full = store
                .list_cases(
                    scope.clone(),
                    CaseListQuery {
                        filter: CaseFilter::default(),
                        search: None,
                        from_ms: None,
                        until_ms: None,
                        sort,
                        descending,
                        after: None,
                        include_total: true,
                    },
                    50,
                    limits,
                )
                .await
                .expect("list full snapshot");
            assert_eq!(full.total, Some(case_count as i64));
            assert!(full.next.is_none());
            let full_ids: Vec<String> = full
                .entries
                .iter()
                .map(|(c, _)| c.as_str().to_owned())
                .collect();
            let unique_full: HashSet<String> = full_ids.iter().cloned().collect();
            assert_eq!(unique_full, expected_ids);

            // Independently compute expected order for (sort, descending) using
            // the SMT total-order rule `(sort_key, case_id)` (tie-breaker shares direction).
            let mut expected_sorted = oracle_rows.clone();
            expected_sorted.sort_by(|a, b| {
                let ord = match sort {
                    CaseSort::Date => a
                        .occurred_at_ms
                        .cmp(&b.occurred_at_ms)
                        .then_with(|| a.id.cmp(&b.id)),
                    CaseSort::Case => a.id.cmp(&b.id),
                    CaseSort::Action => a.action.cmp(b.action).then_with(|| a.id.cmp(&b.id)),
                    CaseSort::Subject => a
                        .subject_id
                        .cmp(&b.subject_id)
                        .then_with(|| a.id.cmp(&b.id)),
                    CaseSort::Actor => a
                        .actor_id
                        .unwrap_or(0)
                        .cmp(&b.actor_id.unwrap_or(0))
                        .then_with(|| a.id.cmp(&b.id)),
                    CaseSort::Outcome => a.outcome.cmp(b.outcome).then_with(|| a.id.cmp(&b.id)),
                };
                if descending { ord.reverse() } else { ord }
            });
            let expected_order: Vec<String> = expected_sorted.into_iter().map(|r| r.id).collect();
            assert_eq!(
                full_ids, expected_order,
                "list_cases full snapshot order mismatch for sort={sort:?} desc={descending}"
            );

            for page_size in [1_u32, 2, 3, case_count as u32, case_count as u32 + 1] {
                let mut cursor = None;
                let mut collected = Vec::new();
                let mut seen = HashSet::new();
                let mut pages = 0_usize;
                loop {
                    pages += 1;
                    assert!(pages <= case_count + 1, "pagination failed to terminate");
                    let page = store
                        .list_cases(
                            scope.clone(),
                            CaseListQuery {
                                filter: CaseFilter::default(),
                                search: None,
                                from_ms: None,
                                until_ms: None,
                                sort,
                                descending,
                                after: cursor,
                                include_total: false,
                            },
                            page_size,
                            limits,
                        )
                        .await
                        .expect("list page");
                    let remaining_before = case_count - collected.len();
                    let expected_take = remaining_before.min(page_size as usize);
                    assert_eq!(page.entries.len(), expected_take);
                    assert_eq!(
                        page.next.is_some(),
                        remaining_before > page_size as usize,
                        "LIMIT size+1 lookahead mismatch for sort={sort:?} desc={descending} size={page_size}"
                    );
                    for (entry, _) in &page.entries {
                        let id = entry.as_str().to_owned();
                        assert!(
                            seen.insert(id.clone()),
                            "cursor revisited case {id} for sort={sort:?} desc={descending} size={page_size}"
                        );
                        collected.push(id);
                    }
                    match page.next {
                        Some(next) => cursor = Some(next),
                        None => break,
                    }
                }
                assert_eq!(collected, full_ids);
            }
        }
    }

    // SMT proof #6: ban_reason prefix (0 or 27 chars) distributes over 512-scalar truncation.
    let tag = BanAttemptTag::new();
    let tag_prefix = ban_reason::discord_reason("", Some(&tag));
    assert_eq!(tag_prefix.chars().count(), 27);
    assert!(tag_prefix.starts_with("[jmg:"));
    for (prefix_str, maybe_tag) in [("", None), (tag_prefix.as_str(), Some(&tag))] {
        let prefix_len = prefix_str.chars().count();
        for human_len in [0_usize, 1, 10, 484, 485, 486, 511, 512, 513, 600] {
            let human: String = (0..human_len)
                .map(|i| if i % 3 == 0 { 'é' } else { 'a' })
                .collect();
            let formatted = ban_reason::discord_reason(&human, maybe_tag);
            let (expected_suffix, _) = jmodguard::scalars::clip(&human, 512 - prefix_len);
            let expected = format!("{prefix_str}{expected_suffix}");
            assert_eq!(formatted, expected);
            let actual_chars = formatted.chars().count();
            let expected_total = (prefix_len + human_len).min(512);
            let expected_distributed = prefix_len + human_len.min(512 - prefix_len);
            assert_eq!(actual_chars, expected_total);
            assert_eq!(actual_chars, expected_distributed);
        }
    }
}
