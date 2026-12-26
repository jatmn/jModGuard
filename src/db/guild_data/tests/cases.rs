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
