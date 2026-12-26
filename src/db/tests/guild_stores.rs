use super::*;
use crate::db::guild_stores::*;

#[tokio::test]
async fn unfenced_guild_capabilities_refuse_fenced_and_cross_guild_writes() {
    let f = DbFixture::new("guild_stores");
    let store = StoreId::parse(&format!("{:032x}", 12u128)).unwrap();
    register_store(&f.db, store.clone(), StorePolicy::Shared)
        .await
        .unwrap();
    let placement_20 = assign_initial_placement(&f.db, 20, store).await.unwrap();
    insert_write_fence(&f.db, 10).await;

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
