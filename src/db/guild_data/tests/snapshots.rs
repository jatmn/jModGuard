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

async fn ready() -> (Fixture, StoreRegistration, GuildDataStore, GuildDataScope) {
    let f = Fixture::new();
    let (reg, store) = f.shared_store().await;
    let placement = f.placement(&reg, 10).await;
    store
        .bind_initial_placement(placement.clone())
        .await
        .unwrap();
    let scope = GuildDataScope::new(
        placement,
        GuildEnrollment {
            guild_id: 10,
            id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            joined_at_ns: 100,
        },
    )
    .unwrap();
    store.bind_initial_membership(scope.clone()).await.unwrap();
    (f, reg, store, scope)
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
async fn latest_edit_partial_duplicate_restart_and_reopen_delete() {
    let (f, reg, store, scope) = ready().await;
    assert_eq!(
        store
            .observe_snapshot(scope.clone(), observation(40, Some("A"), None, 1))
            .await
            .unwrap(),
        SnapshotOutcome::Stored
    );
    assert_eq!(
        store
            .observe_snapshot(scope.clone(), observation(40, Some("late create"), None, 1))
            .await
            .unwrap(),
        SnapshotOutcome::Duplicate
    );
    let first = store
        .apply_snapshot_edit(scope.clone(), observation(40, Some("B"), Some(at(100)), 1))
        .await
        .unwrap();
    assert_eq!(first.outcome, SnapshotOutcome::Stored);
    assert_eq!(first.before.unwrap().fields.content.as_deref(), Some("A"));
    assert_eq!(first.after.unwrap().fields.content.as_deref(), Some("B"));

    let mut partial = observation(40, None, Some(at(100)), 1);
    partial.fields.attachments = Some(vec![]);
    let same = store
        .apply_snapshot_edit(scope.clone(), partial)
        .await
        .unwrap();
    assert_eq!(same.outcome, SnapshotOutcome::Duplicate);
    assert!(same.before.is_none());
    let merged = same.after.unwrap();
    assert_eq!(merged.fields.content.as_deref(), Some("B"));
    assert_eq!(merged.fields.attachments, Some(vec![]));
    assert!(merged.continuous);
    assert_eq!(
        store
            .apply_snapshot_edit(
                scope.clone(),
                observation(40, Some("stale"), Some(at(50)), 1)
            )
            .await
            .unwrap()
            .outcome,
        SnapshotOutcome::Stale
    );

    let restart = store
        .apply_snapshot_edit(scope.clone(), observation(40, Some("C"), Some(at(200)), 2))
        .await
        .unwrap();
    assert_eq!(restart.before.unwrap().fields.content.as_deref(), Some("B"));
    assert!(!restart.after.unwrap().continuous);
    drop(store);
    let reopened = GuildDataStore::open(f.options(), reg).unwrap();
    let taken = reopened
        .take_snapshot(scope.clone(), 20, 40, at(300))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(taken.fields.content.as_deref(), Some("C"));
    assert_eq!(taken.expires_at_ms, at(86_400_000));
    assert!(
        reopened
            .take_snapshot(scope, 20, 40, at(301))
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn expiry_scope_and_erasure_keep_other_guild_rows() {
    let (f, reg, store, scope) = ready().await;
    let other_placement = f.placement(&reg, 11).await;
    store
        .bind_initial_placement(other_placement.clone())
        .await
        .unwrap();
    let other = GuildDataScope::new(
        other_placement,
        GuildEnrollment {
            guild_id: 11,
            id: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into(),
            joined_at_ns: 200,
        },
    )
    .unwrap();
    store.bind_initial_membership(other.clone()).await.unwrap();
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

#[tokio::test]
async fn capture_batch_pressure_split_makes_no_partial_writes() {
    let (_fixture, _registration, store, scope) = ready().await;
    store
        .test_db()
        .with_conn(|conn| {
            let mut tx = conn.transaction_primary_write()?;
            tx.ensure_mutation_receipt()?;
            tx.execute_bounded(
                "UPDATE guild_snapshot_health SET estimated_snapshot_bytes=?1 WHERE singleton=1",
                params![crate::capacity::SNAPSHOT_BUDGET_BYTES as i64 - 5000],
                1_000_000,
            )?;
            tx.commit()
        })
        .await
        .unwrap();
    let error = store
        .observe_snapshots(
            scope.clone(),
            vec![
                observation(970, Some("fits"), None, 1),
                observation(971, Some("does not fit"), None, 1),
            ],
        )
        .await
        .unwrap_err();
    assert!(matches!(
        error.downcast_ref::<SnapshotError>(),
        Some(SnapshotError::BatchCapacity)
    ));
    assert!(
        store
            .take_snapshot(scope.clone(), 20, 970, at(100))
            .await
            .unwrap()
            .is_none()
    );
    let outcomes = vec![
        store
            .observe_snapshot(scope.clone(), observation(970, Some("fits"), None, 1))
            .await
            .unwrap(),
        store
            .observe_snapshot(
                scope.clone(),
                observation(971, Some("does not fit"), None, 1),
            )
            .await
            .unwrap(),
    ];
    assert_eq!(
        outcomes,
        vec![SnapshotOutcome::Stored, SnapshotOutcome::CapacityRefused]
    );
    let rows = store
        .take_snapshots(scope, 20, vec![970, 971], at(100))
        .await
        .unwrap();
    assert_eq!(
        rows[0].as_ref().unwrap().fields.content.as_deref(),
        Some("fits")
    );
    assert!(rows[1].is_none());
}

const SNAPSHOT_MEMBERSHIP_READ: &str = "SELECT ENROLLMENT_ID,JOINED_AT_NS,ACTIVE,CONFIG_REVISION";

async fn remote_capture_fixture(
    f: &Fixture,
    local: &GuildDataStore,
) -> (HranaFixture, GuildDataStore) {
    let (fixture, _) = HranaFixture::modeled_latency_database(
        &f.store_path,
        Duration::ZERO,
        Duration::from_secs(5),
        Default::default(),
    )
    .await;
    let remote = GuildDataStore::from_parts_for_test(
        fixture.db_with_operation_timeout(Duration::from_secs(5)),
        local.expected.clone(),
        None,
    );
    (fixture, remote)
}

async fn capture_receipt_count(local: &GuildDataStore) -> i64 {
    local
        .test_db()
        .with_conn(|conn| {
            conn.query_row("SELECT COUNT(*) FROM mutation_receipts", (), |row| {
                Ok(row.get(0)?)
            })
        })
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_capture_reconciles_lost_commit_without_replay() {
    for fail_reconciliation in [false, true] {
        let (f, _, local, scope) = ready().await;
        let (fixture, remote) = remote_capture_fixture(&f, &local).await;
        fixture.drop_next_commit_response();
        if fail_reconciliation {
            fixture.delay_client_requests(
                remote.test_db(),
                vec![("SELECT 1 FROM MUTATION_RECEIPTS", Duration::from_secs(6))],
            );
        }
        let result = remote
            .observe_snapshot(scope.clone(), observation(41, Some("saved"), None, 1))
            .await;
        if fail_reconciliation {
            let error = result.unwrap_err();
            assert!(
                crate::db_compat::is_database_commit_indeterminate(&error),
                "{error:#}"
            );
            fixture.assert_client_delays_used();
        } else {
            assert_eq!(result.unwrap(), SnapshotOutcome::Stored);
            fixture.assert_committed_within_lifetime(1);
        }
        assert_eq!(fixture.read_begins(), 1);
        assert_eq!(
            fixture.immediate_begins(),
            1,
            "only receipt reconciliation opens an immediate transaction"
        );
        assert_eq!(capture_receipt_count(&local).await, 1);
        let retained = local
            .retained_snapshot(scope, 20, 41)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(retained.fields.content.as_deref(), Some("saved"));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_capture_expired_before_commit_rolls_back_without_reconciliation() {
    let (f, _, local, scope) = ready().await;
    let (fixture, remote) = remote_capture_fixture(&f, &local).await;
    let clock = fixture.delay_client_requests(
        remote.test_db(),
        vec![("SELECT 1 FROM MUTATION_RECEIPTS", Duration::from_secs(6))],
    );
    // Expire at timer setup, after the final capacity check has returned.
    clock.advance_at_operation("commit transaction", Duration::from_secs(5));

    let error = remote
        .observe_snapshot(scope.clone(), observation(41, Some("late"), None, 1))
        .await
        .unwrap_err();
    assert!(
        !crate::db_compat::is_database_commit_indeterminate(&error),
        "{error:#}"
    );
    assert!(
        crate::db_compat::is_database_operation_timeout(&error),
        "{error:#}"
    );
    assert!(error.to_string().contains("commit transaction"));
    let statements = fixture.take_statements();
    assert!(statements.iter().all(|sql| !sql.starts_with("COMMIT")));
    assert_eq!(
        statements
            .iter()
            .filter(|sql| sql.starts_with("ROLLBACK"))
            .count(),
        1
    );
    assert_eq!(fixture.read_begins(), 1);
    assert_eq!(fixture.immediate_begins(), 0);
    assert_eq!(capture_receipt_count(&local).await, 0);
    assert!(
        local
            .retained_snapshot(scope, 20, 41)
            .await
            .unwrap()
            .is_none()
    );
    fixture.assert_committed_within_lifetime(0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_capture_keeps_the_pooled_write_deadline_through_commit_and_retry() {
    for retry in [false, true] {
        let (f, _, local, scope) = ready().await;
        // Give the fixture a longer provider lifetime so only the original
        // client deadline can prevent the late mutation from committing.
        let (fixture, _) = HranaFixture::modeled_latency_database(
            &f.store_path,
            Duration::ZERO,
            Duration::from_secs(10),
            Default::default(),
        )
        .await;
        let mut opts = f.options();
        opts.url = fixture.url();
        opts.token = "test".into();
        let expected = local.expected.clone();
        let remote = tokio::task::spawn_blocking(move || GuildDataStore::open(opts, expected))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            remote.test_db().runtime.operation_limit(),
            Some(Duration::from_secs(75))
        );
        assert_eq!(
            remote.test_db().connections.runtime.operation_limit(),
            Some(Duration::from_secs(5))
        );
        let startup_reads = fixture.read_begins();
        let delayed_request = if retry {
            let writer_path = f.store_path.clone();
            fixture.before_next_receipt(move || {
                let writer = Connection::open(&writer_path).unwrap();
                writer
                    .execute_bounded(
                        "UPDATE guild_snapshot_health SET lost_count=1 WHERE singleton=1",
                        (),
                        1_000_000,
                    )
                    .unwrap();
            });
            "BEGIN IMMEDIATE"
        } else {
            "UPDATE MUTATION_RECEIPTS"
        };
        fixture.delay_client_requests(
            remote.test_db(),
            vec![
                (SNAPSHOT_MEMBERSHIP_READ, Duration::from_millis(3700)),
                (delayed_request, Duration::from_secs(2)),
            ],
        );

        let error = remote
            .observe_snapshot(scope.clone(), observation(41, Some("late"), None, 1))
            .await
            .unwrap_err();
        assert!(
            crate::db_compat::is_database_operation_timeout(&error),
            "{error:#}"
        );
        assert!(
            !crate::db_compat::is_database_commit_indeterminate(&error),
            "{error:#}"
        );
        fixture.assert_client_delays_used();
        assert_eq!(fixture.read_begins(), startup_reads + 1);
        assert_eq!(fixture.immediate_begins(), usize::from(retry));
        assert_eq!(capture_receipt_count(&local).await, 0);
        assert!(
            local
                .retained_snapshot(scope, 20, 41)
                .await
                .unwrap()
                .is_none()
        );
        fixture.assert_committed_within_lifetime(0);
    }
}

#[tokio::test(start_paused = true)]
async fn remote_capture_permit_wait_uses_the_captured_write_deadline() {
    let (f, _, local, scope) = ready().await;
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
