use super::cases::data;
use super::tenant_logs::scope;
use super::*;

fn app() -> CaseSource {
    CaseSource::Application {
        operation_id: CaseId::new(),
    }
}
fn audit(entry_id: i64) -> CaseSource {
    CaseSource::DiscordAudit { entry_id }
}
fn facts(source: CaseSource) -> CaseData {
    CaseData { source, ..data(1) }
}
async fn record(store: &GuildDataStore, scope: &GuildDataScope, source: CaseSource) -> CaseId {
    let id = CaseId::new();
    assert_eq!(
        store
            .record_case(
                scope.clone(),
                id.clone(),
                facts(source),
                CaseLimits::default()
            )
            .await
            .unwrap(),
        RecordCase::Created(id.clone())
    );
    id
}
fn found(id: &CaseId, removed: bool) -> CaseSourceMatch {
    CaseSourceMatch {
        id: id.clone(),
        removed,
    }
}

#[tokio::test]
async fn sources_resolve_both_orders_without_replacing_original_facts() {
    let f = Fixture::new();
    let (reg, store) = f.shared_store().await;
    let a = scope(&f, &store, &reg, 10).await;
    for (original, counterpart) in [(app(), audit(10)), (audit(20), app())] {
        let id = record(&store, &a, original.clone()).await;
        assert_eq!(
            store
                .link_case_source(a.clone(), id.clone(), original.clone(), counterpart.clone())
                .await
                .unwrap(),
            LinkCaseSource::Linked(found(&id, false))
        );
        let reopened = GuildDataStore::open(f.options(), reg.clone()).unwrap();
        for source in [original.clone(), counterpart.clone()] {
            assert_eq!(
                reopened.case_for_source(a.clone(), source).await.unwrap(),
                Some(found(&id, false))
            );
        }
        assert_eq!(
            store
                .case(a.clone(), id.clone(), CaseLimits::default())
                .await
                .unwrap(),
            Some(facts(original.clone()))
        );
        assert_eq!(
            store
                .record_case(
                    a.clone(),
                    CaseId::new(),
                    facts(original),
                    CaseLimits::default()
                )
                .await
                .unwrap(),
            RecordCase::Existing(id.clone())
        );
        // A second producer must resolve and append selected history, not submit
        // different original facts under its newly linked source.
        assert!(
            store
                .record_case(
                    a.clone(),
                    CaseId::new(),
                    facts(counterpart),
                    CaseLimits::default()
                )
                .await
                .is_err()
        );
    }
    assert!(store.case_for_source(a, audit(99)).await.unwrap().is_none());
}

#[tokio::test]
async fn late_link_and_removal_race_preserve_replay_suppression_without_content() {
    let f = Fixture::new();
    let (reg, store) = f.shared_store().await;
    let a = scope(&f, &store, &reg, 10).await;
    for entry in [1, 2] {
        let original = app();
        let id = record(&store, &a, original.clone()).await;
        if entry == 1 {
            store.remove_case(a.clone(), id.clone()).await.unwrap();
            assert_eq!(
                store
                    .link_case_source(a.clone(), id.clone(), original.clone(), audit(entry))
                    .await
                    .unwrap(),
                LinkCaseSource::Linked(found(&id, true))
            );
        } else {
            let (link, remove) = tokio::join!(
                store.link_case_source(a.clone(), id.clone(), original.clone(), audit(entry)),
                store.remove_case(a.clone(), id.clone())
            );
            assert!(matches!(link.unwrap(), LinkCaseSource::Linked(_)));
            assert!(remove.unwrap());
        }
        for source in [original.clone(), audit(entry)] {
            assert_eq!(
                store
                    .case_for_source(a.clone(), source.clone())
                    .await
                    .unwrap(),
                Some(found(&id, true))
            );
            assert_eq!(
                store
                    .record_case(
                        a.clone(),
                        CaseId::new(),
                        facts(source),
                        CaseLimits::default()
                    )
                    .await
                    .unwrap(),
                RecordCase::Removed(id.clone())
            );
        }
        assert!(
            store
                .case(a.clone(), id.clone(), CaseLimits::default())
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            store
                .link_case_source(a.clone(), id.clone(), original, audit(entry))
                .await
                .unwrap(),
            LinkCaseSource::Existing(found(&id, true))
        );
    }
    store
        .test_db()
        .with_conn(|c| {
            let payloads: i64 = c.query_row(
                "SELECT COUNT(*) FROM guild_cases WHERE payload IS NOT NULL",
                (),
                |r| Ok(r.get(0)?),
            )?;
            assert_eq!(payloads, 0);
            Ok(())
        })
        .await
        .unwrap();
}
