use super::*;

async fn freeze(f: &Fixture, store: &GuildDataStore, guild: i64) {
    let destination = f
        .registration(StoreId::new(), StorePolicy::Dedicated { guild_id: guild })
        .await;
    let generation = "ab".repeat(16);
    let revision = "cd".repeat(16);
    store
        .publish_guild_write_fence(
            guild,
            2_000,
            &generation,
            destination.id().as_str(),
            &revision,
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn frozen_enrollment_allows_settings_reads_but_refuses_changes_and_nickname_retries() {
    let f = Fixture::new();
    let (_, store) = f.shared_store().await;
    let store = store.with_core_write_fence(f.catalog.clone());
    let db = &f.catalog;
    let scope = ConfigurationScope::Guild(enroll_guild(db, 10, 100).await.unwrap().unwrap());
    let before = patch_settings(
        db,
        10,
        Some(Some("before".into())),
        Some(Some("original".into())),
        None,
    )
    .await
    .unwrap();

    // The dispatch query deliberately hides fenced guilds. Compare every
    // persisted column as well, including the job identity and generation.
    let stored_job = || {
        db.with_conn(|conn| {
            conn.query_row(
                "SELECT * FROM nickname_reconcile WHERE guild_id=10",
                (),
                |row| {
                    (0..row.column_count())
                        .map(|i| Ok(row.get_value(i)?))
                        .collect::<Result<Vec<_>>>()
                },
            )
        })
    };
    let job = stored_job().await.unwrap();
    assert_eq!(
        pending_nickname_reconciles(db, i64::MAX, 10)
            .await
            .unwrap()
            .len(),
        1
    );
    freeze(&f, &store, 10).await;
    assert!(
        pending_nickname_reconciles(db, i64::MAX, 10)
            .await
            .unwrap()
            .is_empty()
    );

    // Keep an unfenced job visible so the final comparison also detects
    // changes to another guild's work or a dispatcher that hides all jobs.
    let neighbor = enroll_guild(db, 20, 100).await.unwrap().unwrap();
    request_nickname_reconcile(db, neighbor.guild_id)
        .await
        .unwrap();
    let pending = pending_nickname_reconciles(db, i64::MAX, 10).await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].enrollment_id, neighbor.id);
    let version = get_primary_versions(db).await.unwrap().config_revision;
    let err = patch_settings(db, 10, Some(Some("blocked".into())), None, None)
        .await
        .unwrap_err();
    assert!(err.is::<GuildWriteFenced>(), "{err:#}");
    assert_eq!(stored_job().await.unwrap(), job);
    for (prefix, nickname, retry) in [
        (Some(Some("blocked".into())), None, false),
        (None, Some(Some("blocked".into())), false),
        (None, None, true),
    ] {
        let error = patch_enrolled_settings(db, scope.clone(), prefix, nickname, retry)
            .await
            .unwrap_err();
        assert!(error.is::<GuildWriteFenced>(), "{error:#}");
        assert_eq!(stored_job().await.unwrap(), job);
    }
    assert_eq!(
        patch_enrolled_settings(db, scope, None, None, false)
            .await
            .unwrap(),
        before
    );
    assert_eq!(
        get_primary_versions(db).await.unwrap().config_revision,
        version
    );
    assert_eq!(
        pending_nickname_reconciles(db, i64::MAX, 10).await.unwrap(),
        pending
    );
}
