use super::*;

fn enrollment(guild_id: i64, joined_at_ns: i64) -> GuildEnrollment {
    GuildEnrollment {
        guild_id,
        joined_at_ns,
        id: format!("{:032x}", rand::random::<u128>()),
    }
}
pub(super) async fn scope(
    f: &Fixture,
    store: &GuildDataStore,
    reg: &StoreRegistration,
    guild: i64,
) -> GuildDataScope {
    let placement = f.placement(reg, guild).await;
    store
        .bind_initial_placement(placement.clone())
        .await
        .unwrap();
    let scope = GuildDataScope::new(placement, enrollment(guild, 100)).unwrap();
    store.bind_initial_membership(scope.clone()).await.unwrap();
    scope
}

#[tokio::test]
async fn closing_a_membership_removes_mappings_and_cannot_be_reopened() {
    let f = Fixture::new();
    let (reg, store) = f.shared_store().await;
    let a = scope(&f, &store, &reg, 10).await;
    let b = scope(&f, &store, &reg, 20).await;
    for s in [&a, &b] {
        let r = store.log_channels(s.clone()).await.unwrap();
        store
            .set_log_channel(s.clone(), r.revision(), "system", Some(12))
            .await
            .unwrap();
    }
    let rev = store
        .log_channels(a.clone())
        .await
        .unwrap()
        .revision()
        .to_owned();
    // The writer and closure contend for the same primary lock. If it wins first,
    // closure removes its row; if it loses, it must reject the closed membership.
    let (_, closed) = tokio::join!(
        store.set_log_channel(a.clone(), &rev, "system", Some(13)),
        store.close_membership(a.clone())
    );
    closed.unwrap();
    assert!(store.log_channels(a.clone()).await.is_err());
    assert!(
        store
            .set_log_channel(a.clone(), &rev, "system", Some(14))
            .await
            .is_err()
    );
    assert!(store.bind_initial_membership(a.clone()).await.is_err());
    let new = GuildDataScope::new(f.placement(&reg, 10).await, enrollment(10, 200)).unwrap();
    assert!(store.bind_initial_membership(new).await.is_err());
    store.close_membership(a.clone()).await.unwrap();
    assert_eq!(
        store.log_channels(b).await.unwrap().channels(),
        &[("system".to_owned(), 12)]
    );
    store
        .test_db()
        .with_conn(|c| {
            assert_eq!(
                c.query_row(
                    "SELECT COUNT(*) FROM guild_log_channels WHERE guild_id=10",
                    (),
                    |r| Ok(r.get::<i64>(0)?)
                )?,
                0
            );
            Ok(())
        })
        .await
        .unwrap();
    let reopened = GuildDataStore::open(f.options(), reg).unwrap();
    assert!(reopened.log_channels(a).await.is_err());
}
