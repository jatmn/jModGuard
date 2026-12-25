use super::cases::data;
use super::tenant_logs::scope;
use super::*;

fn limits() -> CaseHistoryLimits {
    CaseHistoryLimits {
        entry: CaseLimits::default(),
        max_entries: 10,
        max_total_bytes: 10000,
    }
}
fn note(text: &str) -> CaseHistoryData {
    CaseHistoryData {
        actor_id: Some(i64::MAX),
        recorded_at_ms: 100,
        actor_removed: false,
        body: CaseHistoryBody::Note { text: text.into() },
    }
}
async fn parent(store: &GuildDataStore, scope: &GuildDataScope, source: i64) -> CaseId {
    let id = CaseId::new();
    store
        .record_case(
            scope.clone(),
            id.clone(),
            data(source),
            CaseLimits::default(),
        )
        .await
        .unwrap();
    id
}
fn created(result: AppendCaseHistory) -> CaseHistoryRef {
    match result {
        AppendCaseHistory::Created(r) => r,
        _ => panic!("expected new history"),
    }
}

#[tokio::test]
async fn ordered_history_preserves_original_and_isolates_parent_and_guild() {
    let probe = std::sync::Arc::new(crate::db_compat::StartupProbe::default());
    let _guard = crate::db_compat::enter_startup_probe(Some(probe.clone()));
    let f = Fixture::new();
    let (reg, store) = f.shared_store().await;
    let a = scope(&f, &store, &reg, 10).await;
    let b = scope(&f, &store, &reg, 20).await;
    let case = parent(&store, &a, 1).await;
    let other = parent(&store, &a, 2).await;
    let first = created(
        store
            .append_case_history(
                a.clone(),
                case.clone(),
                CaseId::new(),
                note("context"),
                limits(),
            )
            .await
            .unwrap(),
    );
    let correction = CaseHistoryData {
        body: CaseHistoryBody::Correction {
            outcome: Some(CaseOutcome::Uncertain),
            reason: Some(CaseReasonCorrection::Clear),
            explanation: "late evidence".into(),
        },
        ..note("unused")
    };
    let second = created(
        store
            .append_case_history(
                a.clone(),
                case.clone(),
                CaseId::new(),
                correction.clone(),
                limits(),
            )
            .await
            .unwrap(),
    );
    assert_eq!((first.sequence, second.sequence), (1, 2));
    assert_eq!(
        store
            .case(a.clone(), case.clone(), CaseLimits::default())
            .await
            .unwrap(),
        Some(data(1))
    );
    assert_eq!(
        store
            .case_history_ids(a.clone(), case.clone(), 0, 1, limits())
            .await
            .unwrap(),
        vec![first.clone()]
    );
    assert_eq!(
        store
            .case_history_ids(a.clone(), case.clone(), first.sequence, 1, limits())
            .await
            .unwrap(),
        vec![second.clone()]
    );
    let before = probe.transactions();
    assert_eq!(
        store
            .case_history_page(a.clone(), case.clone(), 0, 2, limits())
            .await
            .unwrap(),
        vec![
            (first.clone(), note("context")),
            (second.clone(), correction.clone())
        ]
    );
    assert_eq!(probe.transactions() - before, 1);
    let reopened = GuildDataStore::open(f.options(), reg).unwrap();
    assert_eq!(
        reopened
            .case_history_entry(a.clone(), case.clone(), second.id.clone(), limits())
            .await
            .unwrap(),
        Some(correction)
    );
    assert!(
        store
            .case_history_entry(a.clone(), other.clone(), first.id.clone(), limits())
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .case_history_ids(b.clone(), case.clone(), 0, 1, limits())
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .append_case_history(b, case.clone(), CaseId::new(), note("foreign"), limits())
            .await
            .is_err()
    );
    // Same opaque entry ID belongs to another case independently.
    store
        .append_case_history(a, other, first.id, note("other case"), limits())
        .await
        .unwrap();
}

#[tokio::test]
async fn deletion_racing_append_erases_history_and_prevents_replay() {
    let f = Fixture::new();
    let (reg, store) = f.shared_store().await;
    let a = scope(&f, &store, &reg, 10).await;
    let case = parent(&store, &a, 1).await;
    let other = parent(&store, &a, 2).await;
    let id = CaseId::new();
    store
        .append_case_history(a.clone(), case.clone(), id.clone(), note("erase"), limits())
        .await
        .unwrap();
    store
        .append_case_history(a.clone(), other.clone(), id.clone(), note("keep"), limits())
        .await
        .unwrap();
    let (_, removed) = tokio::join!(
        store.append_case_history(
            a.clone(),
            case.clone(),
            CaseId::new(),
            note("race"),
            limits()
        ),
        store.remove_case(a.clone(), case.clone())
    );
    assert!(removed.unwrap());
    assert!(
        store
            .case_history_entry(a.clone(), case.clone(), id.clone(), limits())
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .case_history_ids(a.clone(), case.clone(), 0, 10, limits())
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .append_case_history(a.clone(), case.clone(), id.clone(), note("erase"), limits())
            .await
            .is_err()
    );
    assert_eq!(
        store
            .record_case(a.clone(), case.clone(), data(1), CaseLimits::default())
            .await
            .unwrap(),
        RecordCase::Removed(case.clone())
    );
    let sql_id = case.as_str().to_owned();
    store
        .test_db()
        .with_conn(move |c| {
            assert_eq!(
                c.query_row(
                    "SELECT COUNT(*) FROM guild_case_history WHERE case_id=?1",
                    params![sql_id],
                    |r| Ok(r.get::<i64>(0)?)
                )?,
                0
            );
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(
        store
            .case_history_entry(a, other, id, limits())
            .await
            .unwrap(),
        Some(note("keep"))
    );
}

#[tokio::test]
async fn failed_child_removal_rolls_back_parent_and_closed_cleanup_cascades() {
    let f = Fixture::new();
    let (reg, store) = f.shared_store().await;
    let a = scope(&f, &store, &reg, 10).await;
    let b = scope(&f, &store, &reg, 20).await;
    let case = parent(&store, &a, 1).await;
    let other = parent(&store, &b, 1).await;
    let id = CaseId::new();
    for (s, c) in [(&a, &case), (&b, &other)] {
        store
            .append_case_history(s.clone(), c.clone(), id.clone(), note("retained"), limits())
            .await
            .unwrap();
    }
    store.test_db().with_conn(|c|c.execute_batch_bounded("CREATE TRIGGER reject_history_delete BEFORE DELETE ON guild_case_history BEGIN SELECT RAISE(ABORT,'test failed removal'); END", 64 * 1024 * 1024)).await.unwrap();
    assert!(store.remove_case(a.clone(), case.clone()).await.is_err());
    assert!(
        store
            .case(a.clone(), case.clone(), CaseLimits::default())
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(
        store
            .case_history_entry(a.clone(), case.clone(), id.clone(), limits())
            .await
            .unwrap(),
        Some(note("retained"))
    );
    store.close_membership(a.clone()).await.unwrap();
    assert!(matches!(
        store
            .case_history_page(a.clone(), case.clone(), 1, 1, limits())
            .await
            .unwrap_err()
            .downcast_ref::<TenantDataError>(),
        Some(TenantDataError::Membership)
    ));
    assert!(
        store
            .purge_closed_cases(a.clone(), 1, CaseLimits::default())
            .await
            .is_err()
    );
    assert!(
        store
            .case_history_ids(a.clone(), case.clone(), 0, 1, limits())
            .await
            .is_err()
    );
    store
        .test_db()
        .with_conn(|c| {
            c.execute_batch_bounded("DROP TRIGGER reject_history_delete", 64 * 1024 * 1024)
        })
        .await
        .unwrap();
    assert_eq!(
        store
            .purge_closed_cases(a.clone(), 1, CaseLimits::default())
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        store
            .purge_closed_cases(a, 1, CaseLimits::default())
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        store
            .case_history_entry(b, other, id, limits())
            .await
            .unwrap(),
        Some(note("retained"))
    );
    store
        .test_db()
        .with_conn(|c| {
            assert_eq!(
                c.query_row(
                    "SELECT COUNT(*) FROM guild_case_history WHERE guild_id=10",
                    (),
                    |r| Ok(r.get::<i64>(0)?)
                )?,
                0
            );
            Ok(())
        })
        .await
        .unwrap();
}
