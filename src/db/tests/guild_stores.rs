use super::*;
use crate::db::guild_stores::*;

fn fixture() -> DbFixture {
    DbFixture::new("guild_stores")
}

#[tokio::test]
async fn guild_configuration_writers_fail_inside_the_move_fence_transaction() {
    let f = fixture();
    upsert_template(&f.db, 10, "ban", "before").await.unwrap();
    upsert_log_channel(&f.db, 10, "automod", 55).await.unwrap();
    let destination = StoreId::new();
    register_store(
        &f.db,
        destination.clone(),
        StorePolicy::Dedicated { guild_id: 10 },
    )
    .await
    .unwrap();
    {
        use crate::db::SqlExecutor as _;
        f.db.with_conn(move |conn| {
            conn.execute_bounded(
                "INSERT INTO guild_write_fences(
                    guild_id,generation,phase,destination_store_id,destination_revision,created_at
                 ) VALUES(?1,?2,'freeze',?3,?2,unixepoch())",
                libsql::params![10, format!("{:032x}", 9u128), destination.as_str()],
                64 * 1024 * 1024,
            )?;
            Ok(())
        })
    }
    .await
    .unwrap();

    assert!(upsert_template(&f.db, 10, "ban", "blocked").await.is_err());
    assert!(delete_template(&f.db, 10, "ban").await.is_err());
    assert!(upsert_log_channel(&f.db, 10, "automod", 66).await.is_err());
    assert!(delete_log_channel(&f.db, 10, "automod").await.is_err());
    upsert_template(&f.db, 0, "ban", "global remains writable")
        .await
        .unwrap();
}

#[tokio::test]
async fn unfenced_guild_capabilities_refuse_fenced_and_cross_guild_writes() {
    let f = fixture();
    let store = StoreId::parse(&format!("{:032x}", 12u128)).unwrap();
    register_store(&f.db, store.clone(), StorePolicy::Shared)
        .await
        .unwrap();
    let placement_20 = assign_initial_placement(&f.db, 20, store).await.unwrap();
    let destination = StoreId::parse(&format!("{:032x}", 13u128)).unwrap();
    register_store(&f.db, destination, StorePolicy::Shared)
        .await
        .unwrap();
    f.db.with_conn(|conn| {
        conn.execute_bounded(
            "INSERT INTO guild_write_fences(guild_id,generation,phase,destination_store_id,destination_revision,created_at)
             VALUES(10,?1,'freeze',?2,?1,unixepoch())",
            params![format!("{:032x}", 14u128), format!("{:032x}", 13u128)],
            65_536,
        )?;
        Ok(())
    })
    .await
    .unwrap();

    f.db.with_conn(move |conn| {
        let mut tx = conn.transaction_primary_write()?;
        let fenced_err = super::super::guild_stores::authorize_guild_write(&tx, 10)
            .err()
            .expect("fenced guild must be rejected");
        assert!(fenced_err.downcast_ref::<GuildWriteFenced>().is_some());
        assert!(
            super::super::guild_stores::try_authorize_guild_write(&tx, 10)?.is_none(),
            "try_authorize_guild_write must return None when fenced"
        );
        let clear = super::super::guild_stores::try_authorize_guild_write(&tx, 20)?
            .expect("unfenced guild must succeed");
        assert_eq!(clear.guild_id(), 20);

        let mut unfenced_for_30 =
            super::super::guild_stores::authorize_guild_write_mut(&mut tx, 30)?;
        let mismatch = super::super::guild_stores::clear_erased_placement_conn(
            &mut unfenced_for_30,
            &placement_20,
        )
        .unwrap_err();
        assert!(
            mismatch.downcast_ref::<GuildWriteFenced>().is_none(),
            "cross-guild mismatch is an invariant error, not a GuildWriteFenced: {mismatch:#}"
        );
        assert!(
            mismatch.to_string().contains("does not match target guild"),
            "unexpected mismatch error: {mismatch:#}"
        );
        tx.finish_read()?;
        Ok(())
    })
    .await
    .unwrap();
}
