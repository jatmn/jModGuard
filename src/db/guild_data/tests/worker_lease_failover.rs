use super::*;
use crate::db::{
    ACTIVE_BOT_LEASE_TTL_MS, claim_active_bot, meta_string_conn, release_active_bot,
    renew_active_bot,
};
use crate::db_compat::reject_active_bot_lease;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

fn refuse() -> Arc<AtomicBool> {
    Arc::new(AtomicBool::new(false))
}

async fn lease_row(db: &Db) -> String {
    db.with_conn(|conn| meta_string_conn(conn, "active_bot_lease"))
        .await
        .unwrap()
        .expect("lease row")
}

fn expiry(row: &str) -> i64 {
    row.rsplit_once(' ')
        .and_then(|(_, expires)| expires.parse().ok())
        .expect("lease expiry")
}

/// Conformance with tests/models/worker-lease-failover.smt2:
/// - (4) a delayed renewal from an earlier clock read keeps the later expiry
/// - (6) the commit re-read and a rival claim split exactly at the expiry
/// - (12, 13) the old row was never released, as after a crash, so the rival
///   is blocked one millisecond before the expiry and claims at it
/// - (7) a displaced owner's renewal never matches, even with its id back in
///   the row, because the fresh claim raised the generation
/// - (8) once the replacement raises the guild epoch, the old generation's
///   commit is refused by the epoch check (its core row is put back, so the
///   lease re-read passes), and its deferred epoch retry cannot lower it
/// - (10) the old owner's exit release leaves the replacement's row
/// - (11) a graceful release lets a replacement claim before the old expiry
#[tokio::test]
async fn smt_worker_lease_failover_claim_renew_release_and_epoch_conformance() {
    let f = Fixture::new();
    let reg = f.registration(StoreId::new(), StorePolicy::Shared).await;
    let placement = f.placement(&reg, 41).await;
    let before_expiry = f.placement(&reg, 42).await;
    let at_expiry = f.placement(&reg, 43).await;
    let old_core = Db::open(&f.catalog_path, 2).unwrap();
    let new_core = Db::open(&f.catalog_path, 2).unwrap();
    let old_store = GuildDataStore::initialize(f.options(), reg.clone())
        .unwrap()
        .with_core_write_fence(old_core.clone());
    let new_store = GuildDataStore::open(f.options(), reg)
        .unwrap()
        .with_core_write_fence(new_core.clone());
    let old_owner = "ab".repeat(16);
    let new_owner = "cd".repeat(16);
    let now = crate::control::now_ms();
    let far = now.saturating_add(10 * ACTIVE_BOT_LEASE_TTL_MS);
    // The old owner's commit re-read and renewal deadline use this clock.
    let clock = crate::db_compat::ManualClock::with_epoch(Some(now));
    old_core.runtime.install_manual_clock(Some(clock.clone()));
    if let Some(lease_runtime) = old_core.lease_runtime.as_ref() {
        lease_runtime.install_manual_clock(Some(clock.clone()));
    }
    let deadline = || clock.now().into_std() + std::time::Duration::from_secs(60);

    assert!(
        claim_active_bot(&old_core, &old_owner, now, refuse())
            .await
            .unwrap()
    );
    assert_eq!(old_core.leased_generation(), Some(1));
    raise_held(&old_store, &old_core).await;

    // (4) The newer renewal lands first; the late one matches but keeps its expiry.
    assert!(
        renew_active_bot(&old_core, &old_owner, now + 10_000, deadline(), refuse())
            .await
            .unwrap()
    );
    let renewed = expiry(&lease_row(&old_core).await);
    assert_eq!(renewed, now + 10_000 + ACTIVE_BOT_LEASE_TTL_MS);
    assert!(
        renew_active_bot(&old_core, &old_owner, now + 2_000, deadline(), refuse())
            .await
            .unwrap(),
        "a matching late renewal is a successful no-op"
    );
    assert_eq!(lease_row(&old_core).await, format!("{old_owner} {renewed}"));

    // (6) One millisecond before the expiry the owner may commit and the rival
    // is blocked; at the expiry the owner's commit fails and the rival claims.
    // The guild commits go through the real core re-read.
    clock.advance(std::time::Duration::from_millis(
        u64::try_from(renewed - 1 - now).unwrap(),
    ));
    old_store
        .bind_initial_placement(before_expiry)
        .await
        .unwrap();
    clock.advance(std::time::Duration::from_millis(1));
    let error = old_store
        .bind_initial_placement(at_expiry)
        .await
        .unwrap_err();
    assert!(lease_rejected(&error), "{error:#}");
    let row = lease_row(&old_core).await;
    assert!(reject_active_bot_lease(Some(&row), &old_owner, || renewed - 1).is_ok());
    assert!(reject_active_bot_lease(Some(&row), &old_owner, || renewed).is_err());
    assert!(
        !claim_active_bot(&new_core, &new_owner, renewed - 1, refuse())
            .await
            .unwrap()
    );
    assert!(
        claim_active_bot(&new_core, &new_owner, renewed, refuse())
            .await
            .unwrap()
    );
    assert_eq!(new_core.leased_generation(), Some(2));

    // (7) The displaced owner cannot renew, even with a clock that finds its old
    // row unexpired, and not even with its own id written back into the row.
    assert!(
        !renew_active_bot(&old_core, &old_owner, renewed - 1, deadline(), refuse())
            .await
            .unwrap()
    );
    write_core_lease(&new_core, Some(format!("{old_owner} {far}"))).await;
    assert!(
        !renew_active_bot(&old_core, &old_owner, now, deadline(), refuse())
            .await
            .unwrap(),
        "generation 2 fences the owner armed at generation 1"
    );
    write_core_lease(&new_core, Some(format!("{new_owner} {far}"))).await;

    // (10) The old owner's exit release leaves the replacement's row.
    release_active_bot(&old_core, &old_owner).await.unwrap();
    assert_eq!(lease_row(&new_core).await, format!("{new_owner} {far}"));
    assert_eq!(stored_generation(&new_core).await, 2);

    // (8) The replacement raises the epoch. With the old owner's row put back so
    // the core re-read passes, only the epoch refuses the old owner's deferred
    // retry and then its stale commit.
    raise_held(&new_store, &new_core).await;
    assert_eq!(epoch_generation(&new_store).await, 2);
    write_core_lease(&old_core, Some(format!("{old_owner} {far}"))).await;
    let error = old_store.raise_writer_epoch(1).await.unwrap_err();
    assert!(lease_rejected(&error), "{error:#}");
    assert_eq!(epoch_generation(&old_store).await, 2);
    let error = old_store
        .bind_initial_placement(placement.clone())
        .await
        .unwrap_err();
    assert!(lease_rejected(&error), "{error:#}");
    write_core_lease(&new_core, Some(format!("{new_owner} {far}"))).await;
    new_store.bind_initial_placement(placement).await.unwrap();

    // (11) A graceful release hands over at once, long before the old expiry.
    release_active_bot(&new_core, &new_owner).await.unwrap();
    assert!(
        claim_active_bot(&f.catalog, &"ef".repeat(16), now, refuse())
            .await
            .unwrap()
    );
    assert_eq!(f.catalog.leased_generation(), Some(3));
}
