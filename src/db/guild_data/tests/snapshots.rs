use super::*;
use crate::db::tests::remote_stream::HranaFixture;
use std::time::Duration;

fn at(offset_ms: i64) -> i64 {
    static START: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
    let start = START.get_or_init(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64
            - 60_000
    });
    start + offset_ms
}

fn observation(
    message_id: i64,
    text: Option<&str>,
    edit_at_ms: Option<i64>,
    epoch: u64,
) -> SnapshotObservation {
    SnapshotObservation {
        channel_id: 20,
        message_id,
        created_at_ms: at(0),
        observed_at_ms: edit_at_ms.unwrap_or(at(1)),
        edit_at_ms,
        coverage_epoch: epoch,
        fields: SnapshotFields {
            content: text.map(str::to_owned),
            author_id: Some(30),
            ..Default::default()
        },
    }
}

#[tokio::test]
async fn expiry_scope_and_erasure_keep_other_guild_rows() {
    let f = Fixture::new();
    let (reg, store) = f.shared_store().await;
    let other = scope(&f, &store, &reg, 11).await;
    let scope = scope(&f, &store, &reg, 10).await;
    store
        .observe_snapshot(scope.clone(), observation(41, Some("private"), None, 1))
        .await
        .unwrap();
    store
        .observe_snapshot(other.clone(), observation(41, Some("other"), None, 1))
        .await
        .unwrap();
    for (tenant, expected) in [(other.clone(), "other"), (scope.clone(), "private")] {
        let snapshot = store
            .take_snapshot(tenant, 20, 41, at(5))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(snapshot.fields.content.as_deref(), Some(expected));
    }
    let mut other_later = observation(42, Some("other"), None, 1);
    other_later.created_at_ms = at(1000);
    store
        .observe_snapshot(other.clone(), other_later)
        .await
        .unwrap();
    store
        .observe_snapshot(scope.clone(), observation(45, Some("expire"), None, 1))
        .await
        .unwrap();
    store
        .observe_snapshot(scope.clone(), observation(46, Some("boundary"), None, 1))
        .await
        .unwrap();
    assert!(
        store
            .take_snapshot(scope.clone(), 20, 46, at(86_400_000))
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        store.expire_snapshots(100, at(86_400_000)).await.unwrap(),
        1
    );
    store
        .observe_snapshot(scope.clone(), observation(43, Some("erase"), None, 1))
        .await
        .unwrap();
    store.close_membership(scope.clone()).await.unwrap();
    assert!(!store.erase_closed_scope(scope.clone()).await.unwrap());
    assert!(store.erase_closed_scope(scope.clone()).await.unwrap());
    assert!(
        store
            .observe_snapshot(scope, observation(44, Some("stale"), None, 1))
            .await
            .is_err()
    );
    assert!(
        store
            .take_snapshot(other, 20, 42, at(5))
            .await
            .unwrap()
            .is_some()
    );
}

// Slow preflight reads must not leave the first write only the rest of the read budget (#1039).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_capture_promotes_after_slow_reads_within_the_write_deadline() {
    let (f, local, scope) = bound_guild_fixture().await;
    let limit = Duration::from_secs(5);
    let (fixture, _) = HranaFixture::modeled_latency_database(
        &f.store_path,
        Duration::ZERO,
        limit,
        Default::default(),
    )
    .await;
    let remote = GuildDataStore::from_parts_for_test(
        fixture.db_with_operation_timeout(limit),
        local.expected.clone(),
        None,
    );
    fixture.delay_client_requests(
        remote.test_db(),
        vec![
            (
                "SELECT ENROLLMENT_ID,JOINED_AT_NS,ACTIVE,CONFIG_REVISION",
                Duration::from_millis(3700),
            ),
            ("INSERT INTO MUTATION_RECEIPTS", Duration::from_millis(600)),
        ],
    );
    assert_eq!(
        remote
            .observe_snapshot(scope, observation(41, Some("saved"), None, 1))
            .await
            .unwrap(),
        SnapshotOutcome::Stored
    );
    fixture.assert_client_delays_used();
}

#[tokio::test(start_paused = true)]
async fn remote_capture_permit_wait_uses_the_captured_write_deadline() {
    let (f, local, scope) = bound_guild_fixture().await;
    let (fixture, _) = HranaFixture::modeled_latency_database(
        &f.store_path,
        Duration::ZERO,
        Duration::from_secs(5),
        Default::default(),
    )
    .await;
    for millis in [2, 100, 251] {
        let write_limit = Duration::from_millis(millis);
        let remote = GuildDataStore::from_parts_for_test(
            fixture.db_with_operation_timeout(write_limit),
            local.expected.clone(),
            None,
        );
        let capture =
            remote.observe_snapshot(scope.clone(), observation(41, Some("queued"), None, 1));
        fixture
            .assert_checkout_deadline(remote.test_db(), write_limit, capture)
            .await;
    }
}
