use super::tenant_logs::scope;
use super::*;

pub(super) fn data(source: i64) -> CaseData {
    CaseData {
        redacted: Default::default(),
        ban_attempt_tag: None,
        source: CaseSource::DiscordAudit { entry_id: source },
        action: CaseAction::Ban,
        outcome: CaseOutcome::Succeeded,
        subject_id: i64::MAX,
        actor_id: None,
        occurred_at_ms: 1000,
        reason: Some("selected reason".into()),
        evidence: CaseEvidence::Text(vec![TextEvidence {
            channel_id: 10,
            message_id: 11,
            author_id: i64::MAX,
            occurred_at_ms: 900,
            text: "selected excerpt".into(),
        }]),
    }
}

#[tokio::test]
async fn cases_are_scoped_persistent_and_paginated_without_payloads() {
    let f = Fixture::new();
    let (reg, store) = f.shared_store().await;
    let a = scope(&f, &store, &reg, 10).await;
    let b = scope(&f, &store, &reg, 20).await;
    let limits = CaseLimits::default();
    let mut ids = Vec::new();
    for n in 1..=3 {
        let id = CaseId::new();
        assert_eq!(
            store
                .record_case(a.clone(), id.clone(), data(n), limits)
                .await
                .unwrap(),
            RecordCase::Created(id.clone())
        );
        ids.push(id);
    }
    ids.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    assert!(
        store
            .case(b.clone(), ids[0].clone(), limits)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .case_ids(b.clone(), None, 10, limits)
            .await
            .unwrap()
            .is_empty()
    );
    let first = store.case_ids(a.clone(), None, 2, limits).await.unwrap();
    assert_eq!(first, ids[..2]);
    assert_eq!(
        store
            .case_ids(a.clone(), Some(first[1].clone()), 2, limits)
            .await
            .unwrap(),
        ids[2..]
    );
    let reopened = GuildDataStore::open(f.options(), reg).unwrap();
    assert!(
        reopened
            .case(a.clone(), ids[0].clone(), limits)
            .await
            .unwrap()
            .is_some()
    );
    // Same local ID and source are allowed in another tenant; no shared payload identity.
    store
        .record_case(b.clone(), ids[0].clone(), data(1), limits)
        .await
        .unwrap();
    store.remove_case(a.clone(), ids[0].clone()).await.unwrap();
    assert!(
        store
            .case(b, ids[0].clone(), limits)
            .await
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn source_retries_conflicts_and_removed_replays_preserve_canonical_identity() {
    let f = Fixture::new();
    let (reg, store) = f.shared_store().await;
    let a = scope(&f, &store, &reg, 10).await;
    let limits = CaseLimits::default();
    let id = CaseId::new();
    let facts = data(1);
    store
        .record_case(a.clone(), id.clone(), facts.clone(), limits)
        .await
        .unwrap();
    assert_eq!(
        store
            .record_case(a.clone(), CaseId::new(), facts.clone(), limits)
            .await
            .unwrap(),
        RecordCase::Existing(id.clone())
    );
    let mut changed = facts.clone();
    changed.outcome = CaseOutcome::Failed;
    assert!(
        store
            .record_case(a.clone(), id.clone(), changed.clone(), limits)
            .await
            .is_err()
    );
    assert!(
        store
            .record_case(a.clone(), id.clone(), data(2), limits)
            .await
            .is_err()
    );
    assert!(store.remove_case(a.clone(), id.clone()).await.unwrap());
    assert!(!store.remove_case(a.clone(), id.clone()).await.unwrap());
    assert!(!store.remove_case(a.clone(), CaseId::new()).await.unwrap());
    assert!(
        store
            .case(a.clone(), id.clone(), limits)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        store
            .record_case(a.clone(), CaseId::new(), changed, limits)
            .await
            .unwrap(),
        RecordCase::Removed(id)
    );
    assert!(
        store
            .case_ids(a, None, 100, limits)
            .await
            .unwrap()
            .is_empty()
    );
    store
        .test_db()
        .with_conn(|c| {
            assert!(
                c.query_row("SELECT payload IS NULL FROM guild_cases", (), |r| Ok(
                    r.get::<bool>(0)?
                ))?
            );
            Ok(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn closed_memberships_deny_every_case_operation_and_cleanup_is_bounded() {
    let f = Fixture::new();
    let (reg, store) = f.shared_store().await;
    let a = scope(&f, &store, &reg, 10).await;
    let b = scope(&f, &store, &reg, 20).await;
    let limits = CaseLimits::default();
    let id = CaseId::new();
    for n in 1..=3 {
        store
            .record_case(a.clone(), CaseId::new(), data(n), limits)
            .await
            .unwrap();
    }
    store
        .record_case(b.clone(), id.clone(), data(1), limits)
        .await
        .unwrap();
    assert!(
        store
            .purge_closed_cases(a.clone(), 1, limits)
            .await
            .is_err()
    );
    let (_, closed) = tokio::join!(
        store.record_case(a.clone(), id.clone(), data(4), limits),
        store.close_membership(a.clone())
    );
    closed.unwrap();
    assert!(store.case(a.clone(), id.clone(), limits).await.is_err());
    assert!(store.case_ids(a.clone(), None, 1, limits).await.is_err());
    assert!(store.remove_case(a.clone(), id.clone()).await.is_err());
    assert!(
        store
            .record_case(a.clone(), id.clone(), data(1), limits)
            .await
            .is_err()
    );
    assert_eq!(
        store
            .purge_closed_cases(a.clone(), 2, limits)
            .await
            .unwrap(),
        2
    );
    let remaining = store
        .purge_closed_cases(a.clone(), 2, limits)
        .await
        .unwrap();
    assert!((1..=2).contains(&remaining));
    assert_eq!(
        store
            .purge_closed_cases(a.clone(), 2, limits)
            .await
            .unwrap(),
        0
    );
    assert!(store.bind_initial_membership(a).await.is_err());
    assert!(store.case(b, id, limits).await.unwrap().is_some());
}

#[tokio::test]
async fn tagged_attempt_survives_reopen_and_cannot_be_retagged_or_exposed() {
    use crate::ban_reason::{BanAttemptTag, discord_reason};
    let f = Fixture::new();
    let reg = f.registration(StoreId::new(), StorePolicy::Shared).await;
    // Exercise the immutable payload tag on a store upgraded from v0.2.0.
    GuildDataStore::create_historical_store(f.options(), reg.clone(), GUILD_BASELINE_VERSION)
        .unwrap();
    let store = GuildDataStore::initialize(f.options(), reg.clone()).unwrap();
    let captured = scope(&f, &store, &reg, 10).await;
    let limits = CaseLimits::default();
    let id = CaseId::new();
    let tag = BanAttemptTag::new();
    let copied = discord_reason("selected reason", Some(&BanAttemptTag::new()));
    let mut facts = data(1);
    facts.source = CaseSource::Application {
        operation_id: CaseId::new(),
    };
    facts.outcome = CaseOutcome::Attempted;
    facts.ban_attempt_tag = Some(tag.clone());
    facts.reason = Some(copied.clone());
    store
        .record_case(captured.clone(), id.clone(), facts.clone(), limits)
        .await
        .unwrap();
    assert_eq!(
        store
            .record_case(captured.clone(), id.clone(), facts, limits)
            .await
            .unwrap(),
        RecordCase::Existing(id.clone())
    );
    let id_for_update = id.as_str().to_owned();
    let error = store.test_db().with_conn(move |conn| {
        conn.execute_rows("UPDATE guild_cases SET payload=json_set(payload, '$.ban_attempt_tag', ?2) WHERE case_id=?1", params![id_for_update, "0".repeat(20)], 1)?;
        Ok(())
    }).await.unwrap_err();
    assert!(error.to_string().contains("immutable"), "{error:#}");
    drop(store);
    let store = GuildDataStore::open(f.options(), reg).unwrap();
    let saved = store
        .case(captured.clone(), id, limits)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(saved.ban_attempt_tag.as_ref(), Some(&tag));
    assert_eq!(saved.reason.as_deref(), Some("selected reason"));
    let public = serde_json::to_value(&saved).unwrap();
    assert!(public.get("ban_attempt_tag").is_none());
    assert!(!public.to_string().contains(tag.as_str()));
    let sent = discord_reason(&copied, Some(&tag));
    assert!(
        store
            .settle_tagged_application_ban(captured.clone(), 42, &sent, limits)
            .await
            .unwrap()
            .is_empty()
    );
    let settled = store
        .settle_tagged_application_ban(captured.clone(), i64::MAX, &sent, limits)
        .await
        .unwrap();
    assert_eq!(settled.len(), 1);
    assert_eq!(settled[0].1.outcome, CaseOutcome::Succeeded);
    assert_eq!(settled[0].1.ban_attempt_tag.as_ref(), Some(&tag));
    assert!(
        store
            .settle_tagged_application_ban(captured, i64::MAX, &sent, limits)
            .await
            .unwrap()
            .is_empty()
    );
}
