use super::*;
use crate::db::guild_stores::*;
use crate::db_compat::OptionalExtension;

pub(super) struct Fixture {
    catalog: Db,
    catalog_path: PathBuf,
    store_path: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        let catalog_path = path("catalog");
        Self {
            catalog: Db::open(&catalog_path, 2).unwrap(),
            catalog_path,
            store_path: path("store"),
        }
    }
    async fn shared_store(&self) -> (StoreRegistration, GuildDataStore) {
        let reg = self.registration(StoreId::new(), StorePolicy::Shared).await;
        let store = GuildDataStore::initialize(self.options(), reg.clone()).unwrap();
        (reg, store)
    }
    fn options(&self) -> GuildStoreOptions {
        options(&self.store_path)
    }
    fn open_reader(&self, registration: StoreRegistration) -> GuildDataStore {
        GuildDataStore::open(
            GuildStoreOptions {
                read_only: true,
                ..self.options()
            },
            registration,
        )
        .unwrap()
    }
    async fn registration(&self, id: StoreId, policy: StorePolicy) -> StoreRegistration {
        register_store(&self.catalog, id, policy).await.unwrap()
    }
    async fn placement(&self, registration: &StoreRegistration, guild: i64) -> GuildPlacement {
        assign_initial_placement(&self.catalog, guild, registration.id().clone())
            .await
            .unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        clean(&self.catalog_path);
        clean(&self.store_path);
    }
}
pub(super) async fn bound_guild_fixture() -> (Fixture, GuildDataStore, GuildDataScope) {
    let f = Fixture::new();
    let (reg, store) = f.shared_store().await;
    let placement = f.placement(&reg, 10).await;
    store
        .bind_initial_placement(placement.clone())
        .await
        .unwrap();
    let scope = GuildDataScope::new(
        placement,
        crate::db::GuildEnrollment {
            guild_id: 10,
            id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            joined_at_ns: 100,
        },
    )
    .unwrap();
    store.bind_initial_membership(scope.clone()).await.unwrap();
    (f, store, scope)
}

fn path(label: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "jmodguard_guild_{label}_{:032x}.db",
        rand::random::<u128>()
    ))
}
fn clean(path: &Path) {
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
}
fn options(path: &Path) -> GuildStoreOptions {
    GuildStoreOptions {
        read_only: false,
        path: path.to_owned(),
        url: String::new(),
        token: String::new(),
        pool_size: 2,
    }
}

// Exercise retired migration SQL explicitly before starting the current binary.
fn apply_guild_fixture(conn: &Connection, from: i64, to: i64) -> Result<()> {
    let tx = conn.transaction_immediate()?;
    historical_schema::apply(&tx, from, to)?;
    tx.pragma_update(None, "user_version", to)?;
    tx.commit()
}

#[tokio::test]
async fn writable_store_queues_for_the_writer_lock_like_the_bot_core() {
    async fn busy_timeout_ms(db: &Db) -> i64 {
        db.with_conn(|conn| {
            conn.query_row("SELECT * FROM pragma_busy_timeout", (), |row| {
                Ok(row.get(0)?)
            })
        })
        .await
        .unwrap()
    }
    let f = Fixture::new();
    let reg = f.registration(StoreId::new(), StorePolicy::Shared).await;
    let store = GuildDataStore::initialize(f.options(), reg.clone()).unwrap();
    let core = busy_timeout_ms(&f.catalog).await;
    assert_eq!(
        busy_timeout_ms(store.test_db()).await,
        core,
        "concurrent bot writes to one guild store must wait for each other like core writes"
    );
    let reader = f.open_reader(reg);
    assert!(
        busy_timeout_ms(reader.test_db()).await < core,
        "a read-only store keeps the short API wait"
    );
}

#[tokio::test]
async fn existing_registration_does_not_relabel_unreadable_identity_as_schema_mismatch() {
    let f = Fixture::new();
    {
        let raw = Connection::open(&f.store_path).unwrap();
        raw.execute_batch_bounded("CREATE TABLE sentinel(value TEXT)", 64 * 1024 * 1024)
            .unwrap();
    }
    let unmarked = format!(
        "{:#}",
        GuildDataStore::existing_registration(f.options()).unwrap_err()
    );
    assert!(
        unmarked.contains("unsupported guild-store schema")
            && unmarked.contains("no store identity marker")
            && unmarked.contains("user_version 0"),
        "{unmarked}"
    );
    // SQLite resolves table names case-insensitively, so a differently cased marker is present.
    for name in ["store_identity", "STORE_IDENTITY"] {
        {
            let raw = Connection::open(&f.store_path).unwrap();
            raw.execute_batch_bounded(
                &format!("CREATE TABLE {name}(singleton INTEGER, schema_family TEXT, store_id TEXT, dedicated_guild_id INTEGER)"),
                64 * 1024 * 1024,
            )
            .unwrap();
        }
        // A present but empty marker is a missing row, not an absent marker.
        let empty = format!(
            "{:#}",
            GuildDataStore::existing_registration(f.options()).unwrap_err()
        );
        assert!(
            empty.contains("no identity row") && !empty.contains("not a jModGuard guild store"),
            "{name}: {empty}"
        );
        let raw = Connection::open(&f.store_path).unwrap();
        raw.execute_batch_bounded(&format!("DROP TABLE {name}"), 64 * 1024 * 1024)
            .unwrap();
    }
    {
        let raw = Connection::open(&f.store_path).unwrap();
        raw.execute_batch_bounded(
            "CREATE TABLE store_identity(singleton INTEGER)",
            64 * 1024 * 1024,
        )
        .unwrap();
    }
    // The marker table exists but its read fails, as a remote read error would.
    let unreadable = format!(
        "{:#}",
        GuildDataStore::existing_registration(f.options()).unwrap_err()
    );
    assert!(
        !unreadable.contains("unsupported guild-store schema")
            && unreadable.contains("no such column"),
        "a failed identity read must surface its own cause: {unreadable}"
    );
}

#[tokio::test]
async fn store_refuses_foreign_core_newer_or_unmarked_schema_without_adoption() {
    let f = Fixture::new();
    let reg = f.registration(StoreId::new(), StorePolicy::Shared).await;
    assert!(GuildDataStore::initialize(options(&f.catalog_path), reg.clone()).is_err());
    assert_eq!(
        store_registration(&f.catalog, reg.id()).await.unwrap(),
        Some(reg.clone())
    );
    {
        let raw = Connection::open(&f.store_path).unwrap();
        raw.execute_batch_bounded(
            "CREATE TABLE sentinel(value TEXT); INSERT INTO sentinel VALUES('keep')",
            64 * 1024 * 1024,
        )
        .unwrap();
    }
    assert!(GuildDataStore::initialize(f.options(), reg.clone()).is_err());
    {
        let raw = Connection::open(&f.store_path).unwrap();
        assert_eq!(
            raw.query_row(
                "SELECT value FROM sentinel",
                (),
                |r| Ok(r.get::<String>(0)?)
            )
            .unwrap(),
            "keep"
        );
        raw.execute_batch_bounded("DROP TABLE sentinel", 64 * 1024 * 1024)
            .unwrap();
    }
    let store = GuildDataStore::initialize(f.options(), reg.clone()).unwrap();
    for version in [0, VERSION + 1] {
        store
            .test_db()
            .with_conn(move |c| c.pragma_update(None, "user_version", version))
            .await
            .unwrap();
        let refusals = [
            GuildDataStore::open(f.options(), reg.clone()).err(),
            GuildDataStore::initialize(f.options(), reg.clone()).err(),
        ];
        for refusal in refusals {
            let text = format!("{:#}", refusal.expect("mismatched version must be refused"));
            assert!(
                text.contains(reg.id().as_str())
                    && text.contains("shared")
                    && text.contains(&format!("version {version}"))
                    && text.contains(&format!("expects {VERSION}")),
                "refusal must name the store and both versions: {text}"
            );
            assert_eq!(
                text.contains("never downgraded"),
                version > VERSION,
                "only a newer store gets the newer-release action: {text}"
            );
            assert!(
                !text.contains("start the bot"),
                "a refused store must not be told the bot will migrate it: {text}"
            );
        }
    }
    store
        .test_db()
        .with_conn(|c| c.pragma_update(None, "user_version", VERSION))
        .await
        .unwrap();
    store
        .test_db()
        .with_conn(|c| {
            c.execute_batch_bounded("DROP TRIGGER guild_binding_owner", 64 * 1024 * 1024)
        })
        .await
        .unwrap();
    assert!(
        GuildDataStore::open(f.options(), reg).is_err(),
        "missing schema guard must fail verification"
    );
}

mod snapshots;
mod tenant_logs;
mod write_fences;

mod cases;

mod case_history;

mod case_sources;

mod case_evidence;

mod deletion_requests;

mod member_directory;

mod worker_lease_failover;

#[tokio::test]
async fn identity_memo_survives_pooled_checkout_reset() {
    let f = Fixture::new();
    let reg = f.registration(StoreId::new(), StorePolicy::Shared).await;
    let probe = std::sync::Arc::new(crate::db_compat::StartupProbe::default());
    let _guard = crate::db_compat::enter_startup_probe(Some(probe.clone()));
    let mut store = GuildDataStore::initialize(f.options(), reg.clone()).unwrap();
    crate::db::test_mark_connection_pool_remote(store.test_db_mut());

    store
        .test_db()
        .with_conn_sync(|conn| verify_identity(conn, &reg))
        .unwrap();
    let catalog = probe.catalog();
    let imm = probe.immediate();

    store
        .test_db()
        .with_conn_sync(|conn| verify_identity(conn, &reg))
        .unwrap();
    assert_eq!(probe.catalog() - catalog, 0);
    assert_eq!(probe.immediate() - imm, 0);
}

#[tokio::test]
async fn guild_mutation_commit_rechecks_the_core_lease() {
    let f = Fixture::new();
    let reg = f.registration(StoreId::new(), StorePolicy::Shared).await;
    let store = GuildDataStore::initialize(f.options(), reg.clone())
        .unwrap()
        .with_core_write_fence(f.catalog.clone());
    let open = f.placement(&reg, 10).await;
    let live = f.placement(&reg, 11).await;
    let released = f.placement(&reg, 12).await;
    let expired = f.placement(&reg, 13).await;
    let empty = f.placement(&reg, 14).await;
    store.bind_initial_placement(open.clone()).await.unwrap();
    store.verify_placement(open).await.unwrap();

    let owner = "ab".repeat(16);
    assert!(
        claim_active_bot(
            &f.catalog,
            &owner,
            crate::control::now_ms(),
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
        .await
        .unwrap()
    );
    raise_held(&store, &f.catalog).await;
    store.bind_initial_placement(live.clone()).await.unwrap();
    store.verify_placement(live).await.unwrap();

    release_active_bot(&f.catalog, &owner).await.unwrap();
    let error = store
        .bind_initial_placement(released.clone())
        .await
        .unwrap_err();
    assert!(lease_rejected(&error), "{error:#}");
    assert!(matches!(
        store
            .verify_placement(released)
            .await
            .unwrap_err()
            .downcast_ref::<StoreCheckError>(),
        Some(StoreCheckError::Unbound)
    ));

    f.catalog.clear_lease_owner();
    write_core_lease(
        &f.catalog,
        Some(format!("{owner} {}", crate::control::now_ms() - 1_000)),
    )
    .await;
    f.catalog.arm_lease_owner(&owner);
    let error = store
        .bind_initial_placement(expired.clone())
        .await
        .unwrap_err();
    assert!(lease_rejected(&error), "{error:#}");
    assert!(matches!(
        store
            .verify_placement(expired)
            .await
            .unwrap_err()
            .downcast_ref::<StoreCheckError>(),
        Some(StoreCheckError::Unbound)
    ));

    f.catalog.clear_lease_owner();
    write_core_lease(&f.catalog, None).await;
    store.bind_initial_placement(empty.clone()).await.unwrap();
    store.verify_placement(empty).await.unwrap();
}

#[tokio::test]
async fn guild_commit_does_not_land_when_the_lease_moves_before_the_final_reread() {
    let f = Fixture::new();
    let reg = f.registration(StoreId::new(), StorePolicy::Shared).await;
    let store = GuildDataStore::initialize(f.options(), reg.clone())
        .unwrap()
        .with_core_write_fence(f.catalog.clone());
    let placement = f.placement(&reg, 21).await;
    let owner = "ab".repeat(16);
    assert!(
        claim_active_bot(
            &f.catalog,
            &owner,
            crate::control::now_ms(),
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
        .await
        .unwrap()
    );
    let catalog = f.catalog.clone();
    f.catalog.arm_before_final_lease_reread(move || {
        catalog
            .with_conn_sync(|conn| {
                conn.set_expected_lease_owner(None);
                let mut tx = conn.transaction_primary_write()?;
                tx.ensure_mutation_receipt()?;
                let moved = format!(
                    "{} {}",
                    "cd".repeat(16),
                    crate::control::now_ms().saturating_add(60_000)
                );
                tx.execute_bounded(
                    "INSERT INTO meta (key, value) VALUES ('active_bot_lease', ?1)
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                    params![moved],
                    4096,
                )?;
                tx.commit()
            })
            .unwrap();
    });
    let error = store
        .bind_initial_placement(placement.clone())
        .await
        .unwrap_err();
    assert!(lease_rejected(&error), "{error:#}");
    assert!(matches!(
        store
            .verify_placement(placement)
            .await
            .unwrap_err()
            .downcast_ref::<StoreCheckError>(),
        Some(StoreCheckError::Unbound)
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn guild_commit_does_not_wait_for_the_core_writer() {
    let f = Fixture::new();
    let reg = f.registration(StoreId::new(), StorePolicy::Shared).await;
    let placement = f.placement(&reg, 24).await;
    let store = GuildDataStore::initialize(f.options(), reg)
        .unwrap()
        .with_core_write_fence(f.catalog.clone());
    assert!(
        claim_active_bot(
            &f.catalog,
            &"ab".repeat(16),
            crate::control::now_ms(),
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
        .await
        .unwrap()
    );
    raise_held(&store, &f.catalog).await;

    let (begin_tx, begin_rx) = tokio::sync::oneshot::channel();
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let (locked_tx, locked_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    f.catalog.arm_before_final_lease_reread(move || {
        begin_tx.send(()).unwrap();
        held_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
    });
    let core = f.catalog.clone();
    let writer = tokio::spawn(async move {
        tokio::time::timeout(std::time::Duration::from_secs(5), begin_rx)
            .await
            .expect("guild operation must reach its final lease check")
            .unwrap();
        core.with_conn(move |conn| {
            let tx = conn.transaction_primary_write()?;
            held_tx.send(()).unwrap();
            locked_tx.send(()).unwrap();
            release_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            tx.finish_read()
        })
        .await
    });
    let write_store = store.clone();
    let write_placement = placement.clone();
    let mut guild =
        tokio::spawn(async move { write_store.bind_initial_placement(write_placement).await });
    // Time only the commit, not how long the core writer took to lock.
    locked_rx.await.expect("core writer must take its lock");
    let finished = tokio::time::timeout(std::time::Duration::from_secs(1), &mut guild).await;
    release_tx.send(()).unwrap();
    writer.await.unwrap().unwrap();
    let independent = finished.is_ok();
    match finished {
        Ok(result) => result.unwrap().unwrap(),
        Err(_) => guild.await.unwrap().unwrap(),
    }
    store.verify_placement(placement).await.unwrap();
    assert!(independent, "guild commit waited for core's writer lock");
}

#[tokio::test(flavor = "multi_thread")]
async fn guild_commits_release_remote_core_for_concurrent_writes() {
    use crate::db::tests::remote_stream::HranaFixture;
    use std::time::Duration;

    const WRITE_PROBE_BUDGET: Duration = Duration::from_secs(5);

    let f = Fixture::new();
    let reg = f.registration(StoreId::new(), StorePolicy::Shared).await;
    let mut placements = Vec::new();
    for guild in 25..28 {
        placements.push(f.placement(&reg, guild).await);
    }
    let owner = "ab".repeat(16);
    assert!(
        claim_active_bot(
            &f.catalog,
            &owner,
            crate::control::now_ms(),
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
        .await
        .unwrap()
    );
    // Keep real HTTP/libSQL and the provider's single writer slot. Charge
    // requests against the modeled lifetime without counting host scheduling.
    let (fixture, core) = HranaFixture::modeled_latency_database(
        &f.catalog_path,
        Duration::from_millis(10),
        Duration::from_secs(2),
        Arc::default(),
    )
    .await;
    core.arm_writer_term(&owner, f.catalog.leased_generation().unwrap());
    let store = GuildDataStore::initialize(f.options(), reg)
        .unwrap()
        .with_core_write_fence(core.clone());
    raise_held(&store, &core).await;
    // Model a busy pool with only one connection left for these operations.
    let _occupied = core.permits.acquire().await.unwrap();
    for placement in placements {
        let (paused_tx, paused_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        core.arm_during_leased_guild_commit(move || {
            paused_tx.send(()).unwrap();
            release_rx.recv_timeout(2 * WRITE_PROBE_BUDGET).unwrap();
        });
        let write_store = store.clone();
        let write_placement = placement.clone();
        let guild =
            tokio::spawn(async move { write_store.bind_initial_placement(write_placement).await });
        tokio::time::timeout(Duration::from_secs(5), paused_rx)
            .await
            .expect("guild operation must reach its commit")
            .unwrap();
        let write_core = core.clone();
        let id = placement.guild_id();
        let mut writer = tokio::spawn(async move {
            write_core
                .with_conn(move |conn| {
                    let mut tx = conn.transaction_primary_write()?;
                    tx.ensure_mutation_receipt()?;
                    tx.execute_rows(
                        "INSERT INTO meta(key,value) VALUES('guild_commit_probe',?1)
                     ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                        params![id.to_string()],
                        1,
                    )?;
                    tx.commit()
                })
                .await
        });
        // Allow for transport and executor scheduling while the commit stays
        // paused. The writer still has to finish before we release the gate.
        let finished = tokio::time::timeout(WRITE_PROBE_BUDGET, &mut writer).await;
        release_tx.send(()).unwrap();
        guild.await.unwrap().unwrap();
        let independent = finished.is_ok();
        match finished {
            Ok(result) => result.unwrap().unwrap(),
            Err(_) => writer.await.unwrap().unwrap(),
        }
        store.verify_placement(placement).await.unwrap();
        assert!(independent, "core write waited for the paused guild commit");
    }
    fixture.assert_committed_within_lifetime(3);
    let stored: String = f
        .catalog
        .with_conn(|conn| {
            conn.query_row(
                "SELECT value FROM meta WHERE key='guild_commit_probe'",
                (),
                |r| Ok(r.get(0)?),
            )
        })
        .await
        .unwrap();
    assert_eq!(stored, "27", "all concurrent core writes must persist");
}

async fn raise_held(store: &GuildDataStore, catalog: &Db) {
    store
        .raise_writer_epoch(
            catalog
                .leased_generation()
                .expect("claim arms a generation"),
        )
        .await
        .unwrap();
}

fn lease_rejected(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<crate::db_compat::ActiveBotLeaseRejected>()
            .is_some()
    })
}

async fn epoch_generation(store: &GuildDataStore) -> i64 {
    store
        .test_db()
        .with_conn(|conn| {
            let tx = conn.transaction_primary_snapshot()?;
            let value: Option<i64> = tx
                .query_row(
                    "SELECT generation FROM guild_writer_epoch WHERE singleton=1",
                    (),
                    |row| Ok(row.get(0)?),
                )
                .optional()?;
            tx.finish_read()?;
            Ok(value.unwrap_or(0))
        })
        .await
        .unwrap()
}

async fn stored_generation(db: &Db) -> i64 {
    db.with_conn(|conn| {
        let value: Option<String> = conn
            .query_row(
                "SELECT value FROM meta WHERE key='active_bot_generation'",
                (),
                |row| Ok(row.get(0)?),
            )
            .optional()?;
        Ok(value.as_deref().unwrap_or("0").parse::<i64>().unwrap_or(0))
    })
    .await
    .unwrap()
}

async fn write_core_lease(db: &Db, value: Option<String>) {
    db.with_conn(move |conn| {
        conn.set_expected_lease_owner(None);
        let mut tx = conn.transaction_primary_write()?;
        tx.ensure_mutation_receipt()?;
        if let Some(value) = value {
            tx.execute_bounded(
                "INSERT INTO meta (key, value) VALUES ('active_bot_lease', ?1)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![value],
                4096,
            )?;
        } else {
            tx.execute_bounded(
                "DELETE FROM meta WHERE key='active_bot_lease'",
                params![],
                4096,
            )?;
        }
        tx.commit()
    })
    .await
    .unwrap();
}

const V0_2_1_GUILD_VERSION: i64 = 20;

#[test]
fn fresh_guild_matches_the_v0_2_1_replay_and_later_steps() {
    use crate::db::tests::migration_fixtures::{schema_dump, user_version};

    let registration = StoreRegistration::from_parts(StoreId::new(), StorePolicy::Shared);
    let fresh = path("guild_baseline_fresh");
    drop(GuildDataStore::initialize(options(&fresh), registration.clone()).unwrap());
    let replay = path("guild_full_replay");
    GuildDataStore::create_historical_store(options(&replay), registration, V0_2_1_GUILD_VERSION)
        .unwrap();
    let conn = Connection::open(&replay).unwrap();
    apply_guild_fixture(&conn, V0_2_1_GUILD_VERSION, VERSION).unwrap();
    let fresh_conn = Connection::open(&fresh).unwrap();
    assert_eq!(user_version(&fresh_conn), user_version(&conn));
    assert_eq!(schema_dump(&fresh_conn), schema_dump(&conn));
    drop((fresh_conn, conn));
    clean(&fresh);
    clean(&replay);
}

#[tokio::test]
async fn released_guild_stores_upgrade_with_data_and_reopen() {
    use crate::db::tests::migration_fixtures::{schema_dump, user_version};

    let f = Fixture::new();
    let registration = f.registration(StoreId::new(), StorePolicy::Shared).await;
    drop(GuildDataStore::initialize(f.options(), registration.clone()).unwrap());
    let expected = schema_dump(&Connection::open(&f.store_path).unwrap());
    let placement = f.placement(&registration, 10).await;
    let scope = GuildDataScope::new(
        placement.clone(),
        GuildEnrollment {
            guild_id: 10,
            id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            joined_at_ns: 100,
        },
    )
    .unwrap();

    let supported = (GUILD_BASELINE_VERSION..VERSION).map(|version| (version, false));
    for (released, draft_extension) in supported.chain([(23, true)]) {
        let historical = path("released_guild_upgrade");
        let opts = options(&historical);
        GuildDataStore::create_historical_store(opts.clone(), registration.clone(), released)
            .unwrap();
        let conn = Connection::open(&historical).unwrap();
        assert_eq!(user_version(&conn), released);
        conn.execute_bounded(
            "INSERT INTO guild_bindings VALUES (10, ?1)",
            params![placement.revision()],
            1024 * 1024,
        )
        .unwrap();
        conn.execute_batch_bounded(
            "INSERT INTO guild_memberships VALUES
             (10,'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',100,1,'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb');
             INSERT INTO guild_log_channels (guild_id, enrollment_id, event_type, channel_id)
             VALUES (10,'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa','system',12);",
            1024 * 1024,
        )
        .unwrap();
        if released >= 20 {
            conn.execute_bounded(
                "INSERT INTO guild_server_names(guild_id,enrollment_id,names,observed_at_ms)
                 VALUES(10,'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',?1,1000)",
                params![r#"{"roles":[],"channels":[]}"#],
                64 * 1024,
            )
            .unwrap();
        }
        if draft_extension {
            conn.execute_batch_bounded(ONBOARDING_TRAP_SCHEMA, 1024 * 1024)
                .unwrap();
            conn.execute_bounded(
                "UPDATE guild_server_names SET onboarding_trap=?1 WHERE guild_id=10",
                params![
                    r#"{"bot_can_kick":true,"roles_at_or_above_bot":[],"roles_with_grants":[]}"#
                ],
                64 * 1024,
            )
            .unwrap();
        }
        drop(conn);
        let reader = GuildStoreOptions {
            read_only: true,
            ..opts.clone()
        };
        let error = GuildDataStore::open(reader.clone(), registration.clone())
            .err()
            .unwrap();
        assert!(is_schema_not_ready(&error), "{error:#}");

        for _ in 0..2 {
            drop(GuildDataStore::initialize(opts.clone(), registration.clone()).unwrap());
            let store = GuildDataStore::open(reader.clone(), registration.clone()).unwrap();
            store.verify_placement(placement.clone()).await.unwrap();
            assert_eq!(
                store.log_channels(scope.clone()).await.unwrap().channels(),
                &[("system".into(), 12)]
            );
            let names = store.server_names(scope.clone()).await.unwrap();
            assert_eq!(names.observed_at_ms, (released >= 20).then_some(1_000));
            assert_eq!(
                names.onboarding_trap.and_then(|setup| setup.bot_can_kick),
                draft_extension.then_some(true)
            );
            let conn = Connection::open(&historical).unwrap();
            assert_eq!(user_version(&conn), VERSION);
            assert_eq!(schema_dump(&conn), expected);
        }
        clean(&historical);
    }
}
