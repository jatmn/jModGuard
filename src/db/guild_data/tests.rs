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
async fn separate_store_initialization_reopen_and_no_core_tables() {
    let f = Fixture::new();
    let reg = f.registration(StoreId::new(), StorePolicy::Shared).await;
    assert!(GuildDataStore::open(f.options(), reg.clone()).is_err());
    let store = GuildDataStore::initialize(f.options(), reg.clone()).unwrap();
    let placement = f.placement(&reg, 10).await;
    assert!(matches!(
        store
            .verify_placement(placement.clone())
            .await
            .unwrap_err()
            .downcast_ref::<StoreCheckError>(),
        Some(StoreCheckError::Unbound)
    ));
    store
        .bind_initial_placement(placement.clone())
        .await
        .unwrap();
    store.verify_placement(placement.clone()).await.unwrap();
    let reopened = GuildDataStore::open(f.options(), reg.clone()).unwrap();
    reopened.verify_placement(placement.clone()).await.unwrap();
    GuildDataStore::initialize(f.options(), reg)
        .unwrap()
        .verify_placement(placement)
        .await
        .unwrap();
    store.test_db().with_conn(|c| {
        let count: i64 = c.query_row("SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name NOT GLOB 'sqlite_*'", (), |r| Ok(r.get(0)?))?;
        assert_eq!(
            count,
            30,
            "store contains tenant tables, transient snapshots, member-directory tables, the local write fence, the writer epoch, server names, deletion requests and erasure grants"
        );
        Ok(())
    }).await.unwrap();
    assert!(
        Db::open(&f.store_path, 2).is_err(),
        "core bootstrap must not adopt a guild store"
    );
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
async fn existing_registration_reads_stamped_identity_without_creating() {
    let f = Fixture::new();
    let probe = std::sync::Arc::new(crate::db::StartupProbe::default());
    let _guard = crate::db::enter_startup_probe(Some(probe.clone()));
    assert!(
        GuildDataStore::existing_registration(f.options())
            .unwrap()
            .is_none()
    );
    assert!(!f.store_path.exists());
    assert_eq!(probe.connection_opens(), 0);
    let reg = f
        .registration(StoreId::new(), StorePolicy::Dedicated { guild_id: 20 })
        .await;
    drop(GuildDataStore::initialize(f.options(), reg.clone()).unwrap());
    assert_registration_open_counts(f.options(), reg, &probe);
    assert!(
        GuildDataStore::existing_registration(options(&f.catalog_path)).is_err(),
        "core databases are not empty guild stores"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn existing_registration_reads_stamped_identity_over_hrana() {
    let f = Fixture::new();
    let reg = f
        .registration(StoreId::new(), StorePolicy::Dedicated { guild_id: 20 })
        .await;
    drop(GuildDataStore::initialize(f.options(), reg.clone()).unwrap());
    let (fixture, db) = crate::db::tests::remote_stream::HranaFixture::delayed_database(
        &f.store_path,
        std::time::Duration::ZERO,
        std::time::Duration::from_secs(5),
    )
    .await;
    drop(db);

    let probe = std::sync::Arc::new(crate::db::StartupProbe::default());
    let _guard = crate::db::enter_startup_probe(Some(probe.clone()));
    for read_only in [true, false] {
        let options = GuildStoreOptions {
            url: fixture.url(),
            token: "test".into(),
            read_only,
            ..f.options()
        };
        assert_registration_open_counts(options, reg.clone(), &probe);
    }
}

fn assert_registration_open_counts(
    mut options: GuildStoreOptions,
    reg: StoreRegistration,
    probe: &crate::db::StartupProbe,
) {
    const CAPACITY: usize = 3;
    options.pool_size = CAPACITY as u32;
    let before = probe.connection_opens();
    let stamped = GuildDataStore::existing_registration(options.clone())
        .unwrap()
        .expect("stamped identity");
    assert_eq!(stamped, reg);
    assert_eq!(probe.connection_opens() - before, 1, "stamp connection");

    let before = probe.connection_opens();
    let runtimes = probe.runtime_starts();
    let store = GuildDataStore::open(options, reg).unwrap();
    assert_eq!(store.test_db().permits.available_permits(), CAPACITY);
    assert_eq!(store.test_db().connections.idle.lock().len(), CAPACITY);
    assert_eq!(
        probe.connection_opens() - before,
        CAPACITY as u64 + 1,
        "three pooled connections and one bootstrap; guild stores never renew a lease"
    );
    assert_eq!(
        probe.runtime_starts() - runtimes,
        1,
        "only the pool runtime"
    );
    assert!(store.test_db().lease_runtime.is_none());
    assert!(store.test_db().lease_connection.lock().is_none());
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
async fn existing_registration_escapes_untrusted_identity_text_in_refusals() {
    let f = Fixture::new();
    {
        let raw = Connection::open(&f.store_path).unwrap();
        raw.execute_batch_bounded(
            "CREATE TABLE store_identity(singleton INTEGER, schema_family TEXT, store_id TEXT, dedicated_guild_id INTEGER);
             INSERT INTO store_identity VALUES(1, 'other-family', 'a' || char(10) || 'ERROR forged', NULL)",
            64 * 1024 * 1024,
        )
        .unwrap();
    }
    let text = format!(
        "{:#}",
        GuildDataStore::existing_registration(f.options()).unwrap_err()
    );
    assert!(
        text.contains("other-family") && text.contains("forged") && !text.contains('\n'),
        "stored identity text must not forge log lines: {text:?}"
    );
}

#[test]
fn version_mismatch_advice_follows_the_migratable_range() {
    let advice = |found| version_mismatch("store", None, found, VERSION).to_string();
    let newer = advice(VERSION + 1);
    assert!(newer.contains("never downgraded") && !newer.contains("start the bot"));
    let older = advice(GUILD_BASELINE_VERSION);
    assert!(older.contains("start the bot") && !older.contains("never downgraded"));
    assert!(advice(GUILD_BASELINE_VERSION - 1).contains("upgrade to v0.2.0 first"));
    for unrecognized in [0, -1] {
        let text = advice(unrecognized);
        assert!(
            text.contains("no recognized schema version") && !text.contains("start the bot"),
            "{text}"
        );
    }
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

#[tokio::test]
async fn expected_identity_and_policy_are_checked_again_after_open() {
    let f = Fixture::new();
    let reg = f.registration(StoreId::new(), StorePolicy::Shared).await;
    let store = GuildDataStore::initialize(f.options(), reg.clone()).unwrap();
    let p = f.placement(&reg, 10).await;
    store.bind_initial_placement(p.clone()).await.unwrap();
    let other = f.registration(StoreId::new(), StorePolicy::Shared).await;
    assert!(GuildDataStore::open(f.options(), other.clone()).is_err());
    assert!(GuildDataStore::initialize(f.options(), other).is_err());
    let alternate = Fixture::new();
    let different_policy = alternate
        .registration(reg.id().clone(), StorePolicy::Dedicated { guild_id: 10 })
        .await;
    assert!(GuildDataStore::open(f.options(), different_policy).is_err());
    // Simulate a restored different identity, bypassing the immutable trigger explicitly.
    store.test_db().with_conn(|c| {
        c.execute_batch_bounded("DROP TRIGGER store_identity_no_update; UPDATE store_identity SET store_id='00000000000000000000000000000000'; CREATE TRIGGER store_identity_no_update BEFORE UPDATE ON store_identity BEGIN SELECT RAISE(ABORT,'immutable'); END", 64 * 1024 * 1024)
    }).await.unwrap();
    assert!(matches!(
        store
            .verify_placement(p.clone())
            .await
            .unwrap_err()
            .downcast_ref::<StoreCheckError>(),
        Some(StoreCheckError::Identity)
    ));
    assert!(store.bind_initial_placement(p).await.is_err());
}

#[tokio::test]
async fn shared_dedicated_and_revision_boundaries_refuse_rebinding() {
    let f = Fixture::new();
    let reg = f.registration(StoreId::new(), StorePolicy::Shared).await;
    let store = GuildDataStore::initialize(f.options(), reg.clone()).unwrap();
    for guild in [10, 20] {
        let p = f.placement(&reg, guild).await;
        store.bind_initial_placement(p.clone()).await.unwrap();
        store.verify_placement(p).await.unwrap();
    }
    let other_catalog = Fixture::new();
    let same_store = other_catalog
        .registration(reg.id().clone(), StorePolicy::Shared)
        .await;
    let stale = other_catalog.placement(&same_store, 10).await;
    assert!(store.verify_placement(stale.clone()).await.is_err());
    assert!(store.bind_initial_placement(stale).await.is_err());
    let dedicated = Fixture::new();
    let dedicated_reg = dedicated
        .registration(StoreId::new(), StorePolicy::Dedicated { guild_id: 30 })
        .await;
    let dedicated_store =
        GuildDataStore::initialize(dedicated.options(), dedicated_reg.clone()).unwrap();
    let own = dedicated.placement(&dedicated_reg, 30).await;
    dedicated_store
        .bind_initial_placement(own.clone())
        .await
        .unwrap();
    assert!(store.verify_placement(own).await.is_err());
    // A stale directory claiming this dedicated store is shared must not admit guild31.
    let alias = other_catalog
        .registration(dedicated_reg.id().clone(), StorePolicy::Shared)
        .await;
    let foreign = other_catalog.placement(&alias, 31).await;
    assert!(
        dedicated_store
            .bind_initial_placement(foreign.clone())
            .await
            .is_err()
    );
    assert!(dedicated_store.verify_placement(foreign).await.is_err());
}

#[tokio::test]
async fn matching_bindings_and_initialization_do_not_write() {
    let f = Fixture::new();
    let reg = f.registration(StoreId::new(), StorePolicy::Shared).await;
    let store = GuildDataStore::initialize(f.options(), reg.clone()).unwrap();
    let p = f.placement(&reg, 10).await;
    store.bind_initial_placement(p.clone()).await.unwrap();
    store.test_db().with_conn(|c| c.execute_batch_bounded("CREATE TRIGGER reject_binding_insert BEFORE INSERT ON guild_bindings BEGIN SELECT RAISE(ABORT,'unexpected binding'); END; CREATE TRIGGER reject_receipt_insert BEFORE INSERT ON mutation_receipts BEGIN SELECT RAISE(ABORT,'unexpected receipt'); END", 64 * 1024 * 1024)).await.unwrap();
    store.bind_initial_placement(p.clone()).await.unwrap();
    store.verify_placement(p.clone()).await.unwrap();
    GuildDataStore::initialize(f.options(), reg.clone())
        .unwrap()
        .verify_placement(p)
        .await
        .unwrap();
    let new = f.placement(&reg, 20).await;
    assert!(store.bind_initial_placement(new.clone()).await.is_err());
    assert!(matches!(
        store
            .verify_placement(new)
            .await
            .unwrap_err()
            .downcast_ref::<StoreCheckError>(),
        Some(StoreCheckError::Unbound)
    ));
}

#[tokio::test]
async fn concurrent_conflicting_bindings_choose_one_revision() {
    let f = Fixture::new();
    let reg = f.registration(StoreId::new(), StorePolicy::Shared).await;
    let store = GuildDataStore::initialize(f.options(), reg.clone()).unwrap();
    let other = Fixture::new();
    let alias = other
        .registration(reg.id().clone(), StorePolicy::Shared)
        .await;
    let a = f.placement(&reg, 10).await;
    let b = other.placement(&alias, 10).await;
    let (one, two) = tokio::join!(
        store.bind_initial_placement(a.clone()),
        store.bind_initial_placement(b.clone())
    );
    assert_eq!(usize::from(one.is_ok()) + usize::from(two.is_ok()), 1);
    assert_ne!(
        store.verify_placement(a).await.is_ok(),
        store.verify_placement(b).await.is_ok()
    );
}

#[tokio::test]
async fn store_sql_protects_identity_bindings_and_dedicated_ownership_without_foreign_keys() {
    let f = Fixture::new();
    let reg = f
        .registration(StoreId::new(), StorePolicy::Dedicated { guild_id: 10 })
        .await;
    let store = GuildDataStore::initialize(f.options(), reg.clone()).unwrap();
    let p = f.placement(&reg, 10).await;
    store.bind_initial_placement(p.clone()).await.unwrap();
    store
        .bind_initial_membership(
            GuildDataScope::new(
                p.clone(),
                crate::db::GuildEnrollment {
                    guild_id: 10,
                    id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
                    joined_at_ns: 100,
                },
            )
            .unwrap(),
        )
        .await
        .unwrap();
    store.test_db().with_conn(|c| {
        c.execute_batch("PRAGMA foreign_keys=OFF; PRAGMA recursive_triggers=OFF")?;
        for sql in [
            "UPDATE store_identity SET dedicated_guild_id=NULL",
            "DELETE FROM store_identity",
            "INSERT OR REPLACE INTO store_identity SELECT * FROM store_identity",
            "UPDATE guild_bindings SET revision='11111111111111111111111111111111'",
            "DELETE FROM guild_bindings",
            "INSERT OR REPLACE INTO guild_bindings VALUES(10,'11111111111111111111111111111111')",
            "INSERT INTO guild_bindings VALUES(20,'11111111111111111111111111111111')",
        ] { assert!(c.execute_batch_bounded(sql, 64 * 1024 * 1024).is_err(),"accepted {sql}"); }
        Ok(())
    }).await.unwrap();
    store.verify_placement(p).await.unwrap();
}

#[tokio::test]
async fn remote_option_mistakes_never_fall_back_to_local() {
    let f = Fixture::new();
    let reg = f.registration(StoreId::new(), StorePolicy::Shared).await;
    let mut opts = f.options();
    opts.token = "secret".into();
    assert!(GuildDataStore::initialize(opts, reg.clone()).is_err());
    let mut opts = f.options();
    opts.url = "https://invalid.example".into();
    assert!(GuildDataStore::initialize(opts, reg).is_err());
    assert!(!f.store_path.exists());
}

#[tokio::test]
async fn version_seven_upgrade_adds_erasure_and_tenant_settings() {
    use crate::db_compat::Connection;
    let f = Fixture::new();
    let reg = f.registration(StoreId::new(), StorePolicy::Shared).await;
    let p = f.placement(&reg, 10).await;
    let raw = Connection::open(&f.store_path).unwrap();
    apply_guild_fixture(&raw, 0, 7).unwrap();
    raw.execute_bounded(
        "INSERT INTO store_identity VALUES(1,?1,?2,NULL)",
        params![FAMILY, reg.id().as_str()],
        64 * 1024 * 1024,
    )
    .unwrap();
    raw.execute_bounded(
        "INSERT INTO guild_bindings VALUES(10,?1)",
        params![p.revision()],
        64 * 1024 * 1024,
    )
    .unwrap();
    raw.execute_batch_bounded("INSERT INTO guild_memberships VALUES(10,'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',100,1,'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb')", 64 * 1024 * 1024).unwrap();
    apply_guild_fixture(&raw, 7, GUILD_BASELINE_VERSION).unwrap();
    let store = GuildDataStore::initialize(f.options(), reg).unwrap();
    assert_eq!(
        raw.query_row("PRAGMA user_version", (), |r| Ok(r.get::<i64>(0)?))
            .unwrap(),
        VERSION
    );
    let scope = GuildDataScope::new(
        p,
        crate::db::GuildEnrollment {
            guild_id: 10,
            id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            joined_at_ns: 100,
        },
    )
    .unwrap();
    let settings = store.tenant_settings(scope).await.unwrap();
    assert!(settings.case_delete_roles.is_empty());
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

mod server_names;

mod worker_lease_failover;

#[cfg(unix)]
mod bunny_transfer;

#[tokio::test]
async fn guild_store_primary_work_is_classified_from_its_first_statement() {
    let f = Fixture::new();
    let reg = f.registration(StoreId::new(), StorePolicy::Shared).await;
    let probe = std::sync::Arc::new(crate::db_compat::StartupProbe::default());
    {
        let _guard = crate::db_compat::enter_startup_probe(Some(probe.clone()));
        // Initialization and the later verified open both run their identity
        // check and schema work on the bootstrap connection.
        GuildDataStore::initialize(f.options(), reg.clone()).unwrap();
        let store = GuildDataStore::open(f.options(), reg.clone()).unwrap();
        assert!(
            GuildDataStore::existing_registration(f.options())
                .unwrap()
                .is_some()
        );
        store.raise_writer_epoch(1).await.unwrap();
    }
    let labels = probe.primary_labels();
    assert!(!labels.is_empty());
    assert!(
        labels.iter().all(|label| label.starts_with("guild ")),
        "guild-store work counted as core: {labels:?}"
    );
}

#[tokio::test]
async fn identity_check_runs_once_and_again_after_reconnect_or_schema_change() {
    let f = Fixture::new();
    let reg = f.registration(StoreId::new(), StorePolicy::Shared).await;
    let probe = std::sync::Arc::new(crate::db_compat::StartupProbe::default());
    let _guard = crate::db_compat::enter_startup_probe(Some(probe.clone()));
    let store = GuildDataStore::initialize(f.options(), reg.clone()).unwrap();
    let conn = crate::db_compat::Connection::open(&f.store_path).unwrap();

    let mut catalog = probe.catalog();
    let mut imm = probe.immediate();
    verify_identity(&conn, &reg).unwrap();
    assert_eq!(probe.catalog() - catalog, 1);
    assert_eq!(probe.immediate() - imm, 0);
    catalog = probe.catalog();
    imm = probe.immediate();

    verify_identity(&conn, &reg).unwrap();
    assert_eq!(probe.catalog() - catalog, 0);
    assert_eq!(probe.immediate() - imm, 0);
    catalog = probe.catalog();
    imm = probe.immediate();

    // Remote checkout resets the stream before every operation. That reset is
    // not a reconnect and must keep the memo.
    conn.reset_remote_stream().unwrap();
    verify_identity(&conn, &reg).unwrap();
    assert_eq!(probe.catalog() - catalog, 0);
    assert_eq!(probe.immediate() - imm, 0);

    conn.execute_batch_bounded("CREATE TABLE identity_cache_probe (id INTEGER)", 32_000_000)
        .unwrap();
    catalog = probe.catalog();
    verify_identity(&conn, &reg).unwrap();
    assert_eq!(probe.catalog() - catalog, 1);
    catalog = probe.catalog();
    verify_identity(&conn, &reg).unwrap();
    assert_eq!(probe.catalog() - catalog, 0);

    let pool_probe = probe.clone();
    let pool_reg = reg.clone();
    store
        .test_db()
        .with_conn(move |conn| {
            verify_identity(conn, &pool_reg)?;
            conn.reset_remote_stream()?;
            let cat = pool_probe.catalog();
            let start_imm = pool_probe.immediate();
            verify_identity(conn, &pool_reg)?;
            assert_eq!(pool_probe.catalog() - cat, 0);
            assert_eq!(pool_probe.immediate() - start_imm, 0);
            Ok(())
        })
        .await
        .unwrap();

    conn.execute_batch_bounded("DROP TRIGGER store_identity_no_update", 32_000_000)
        .unwrap();
    catalog = probe.catalog();
    assert!(verify_identity(&conn, &reg).is_err());
    assert_eq!(probe.catalog() - catalog, 1);

    drop(conn);
    catalog = probe.catalog();
    let conn = crate::db_compat::Connection::open(&f.store_path).unwrap();
    assert!(verify_identity(&conn, &reg).is_err());
    assert_eq!(probe.catalog() - catalog, 1);
}

#[tokio::test]
async fn identity_memo_rereads_store_row_and_rejects_swapped_identity() {
    let f = Fixture::new();
    let reg = f.registration(StoreId::new(), StorePolicy::Shared).await;
    let other = f.registration(StoreId::new(), StorePolicy::Shared).await;
    let probe = std::sync::Arc::new(crate::db_compat::StartupProbe::default());
    let _guard = crate::db_compat::enter_startup_probe(Some(probe.clone()));
    GuildDataStore::initialize(f.options(), reg.clone()).unwrap();
    let conn = crate::db_compat::Connection::open(&f.store_path).unwrap();

    verify_identity(&conn, &reg).unwrap();
    verify_identity(&conn, &reg).unwrap();

    let (schema_before, user_before): (i64, i64) = conn
        .query_row(
            "SELECT (SELECT schema_version FROM pragma_schema_version), (SELECT user_version FROM pragma_user_version)",
            (),
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    // Disable triggers only on a separate connection so the warmed connection's
    // memo stays eligible: no schema objects or version cookies change.
    {
        struct SwapConnection(*mut libsql::ffi::sqlite3);
        impl Drop for SwapConnection {
            fn drop(&mut self) {
                // SAFETY: this scope owns the handle and leaves no statements open.
                unsafe { libsql::ffi::sqlite3_close_v2(self.0) };
            }
        }
        let path = std::ffi::CString::new(f.store_path.to_str().unwrap()).unwrap();
        let mut swap = SwapConnection(std::ptr::null_mut());
        let update = std::ffi::CString::new(format!(
            "UPDATE store_identity SET store_id='{}' WHERE singleton=1",
            other.id().as_str()
        ))
        .unwrap();
        // SAFETY: all C strings live through their calls; the handle is owned by
        // swap, used on this thread only, and closed before verification resumes.
        unsafe {
            assert_eq!(
                libsql::ffi::sqlite3_open_v2(
                    path.as_ptr(),
                    &mut swap.0,
                    libsql::ffi::SQLITE_OPEN_READWRITE,
                    std::ptr::null(),
                ),
                libsql::ffi::SQLITE_OK
            );
            assert_eq!(
                libsql::ffi::sqlite3_db_config(
                    swap.0,
                    libsql::ffi::SQLITE_DBCONFIG_ENABLE_TRIGGER,
                    0_i32,
                    std::ptr::null_mut::<std::ffi::c_int>(),
                ),
                libsql::ffi::SQLITE_OK
            );
            assert_eq!(
                libsql::ffi::sqlite3_exec(
                    swap.0,
                    update.as_ptr(),
                    None,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                ),
                libsql::ffi::SQLITE_OK
            );
        }
    }
    let (schema_after, user_after): (i64, i64) = conn
        .query_row(
            "SELECT (SELECT schema_version FROM pragma_schema_version), (SELECT user_version FROM pragma_user_version)",
            (),
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(schema_after, schema_before);
    assert_eq!(user_after, user_before);

    let catalog = probe.catalog();
    let imm = probe.immediate();
    let error = verify_identity(&conn, &reg).unwrap_err();
    assert!(matches!(
        error.downcast_ref::<StoreCheckError>(),
        Some(StoreCheckError::Identity)
    ));
    assert_eq!(
        probe.catalog() - catalog,
        0,
        "memo hit must re-read store_identity without scanning sqlite_master"
    );
    assert_eq!(probe.immediate() - imm, 0);

    let catalog = probe.catalog();
    let imm = probe.immediate();
    let error = verify_identity(&conn, &reg).unwrap_err();
    assert!(matches!(
        error.downcast_ref::<StoreCheckError>(),
        Some(StoreCheckError::Identity)
    ));
    assert_eq!(probe.catalog() - catalog, 1);
    assert_eq!(probe.immediate() - imm, 0);
}

#[tokio::test]
async fn identity_memo_hit_still_avoids_catalog_reads() {
    let f = Fixture::new();
    let reg = f.registration(StoreId::new(), StorePolicy::Shared).await;
    let probe = std::sync::Arc::new(crate::db_compat::StartupProbe::default());
    let _guard = crate::db_compat::enter_startup_probe(Some(probe.clone()));
    GuildDataStore::initialize(f.options(), reg.clone()).unwrap();
    let conn = crate::db_compat::Connection::open(&f.store_path).unwrap();

    verify_identity(&conn, &reg).unwrap();
    let catalog = probe.catalog();
    let imm = probe.immediate();
    verify_identity(&conn, &reg).unwrap();
    assert_eq!(probe.catalog() - catalog, 0);
    assert_eq!(probe.immediate() - imm, 0);
}

#[tokio::test]
async fn identity_memo_miss_for_different_expected_registration_rescans_catalog() {
    let f = Fixture::new();
    let reg = f.registration(StoreId::new(), StorePolicy::Shared).await;
    let other = f.registration(StoreId::new(), StorePolicy::Shared).await;
    let probe = std::sync::Arc::new(crate::db_compat::StartupProbe::default());
    let _guard = crate::db_compat::enter_startup_probe(Some(probe.clone()));
    GuildDataStore::initialize(f.options(), reg.clone()).unwrap();
    let conn = crate::db_compat::Connection::open(&f.store_path).unwrap();

    verify_identity(&conn, &reg).unwrap();
    let catalog = probe.catalog();
    assert!(verify_identity(&conn, &other).is_err());
    assert_eq!(probe.catalog() - catalog, 1);
}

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
async fn identity_verification_uses_one_catalog_read_and_rechecks_schema() {
    let f = Fixture::new();
    let reg = f.registration(StoreId::new(), StorePolicy::Shared).await;
    let store = GuildDataStore::initialize(f.options(), reg.clone()).unwrap();
    let probe = std::sync::Arc::new(crate::db_compat::StartupProbe::default());
    let _guard = crate::db_compat::enter_startup_probe(Some(probe.clone()));
    let conn = crate::db_compat::Connection::open(&f.store_path).unwrap();
    let before = probe.queries();
    verify_identity(&conn, &reg).unwrap();
    assert!(
        probe.queries() - before <= 4,
        "identity must use one catalog read"
    );
    assert_eq!(
        probe.immediate(),
        0,
        "identity reads must not reserve the writer"
    );
    conn.execute_batch_bounded("DROP TRIGGER store_identity_no_update", 32_000_000)
        .unwrap();
    assert!(verify_identity(&conn, &reg).is_err());
    drop(store);
    assert!(GuildDataStore::open(f.options(), reg).is_err());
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn guild_epoch_handover_waits_for_in_flight_commit() {
    use std::time::Duration;

    let f = Fixture::new();
    let reg = f.registration(StoreId::new(), StorePolicy::Shared).await;
    let store = GuildDataStore::initialize(f.options(), reg.clone())
        .unwrap()
        .with_core_write_fence(f.catalog.clone());
    let placement = f.placement(&reg, 21).await;
    let replacement_core = Db::open(&f.catalog_path, 2).unwrap();
    let replacement = GuildDataStore::open(f.options(), reg)
        .unwrap()
        .with_core_write_fence(replacement_core.clone());
    let owner = "ab".repeat(16);
    let refuse = || std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    assert!(
        claim_active_bot(&f.catalog, &owner, crate::control::now_ms(), refuse())
            .await
            .unwrap()
    );
    raise_held(&store, &f.catalog).await;

    // Pause after the final core read, while the guild transaction holds its
    // writer lock. A core takeover is allowed; an epoch raise must serialize.
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    f.catalog.arm_during_leased_guild_commit(move || {
        entered_tx.send(()).unwrap();
        release_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    });
    let write_store = store.clone();
    let write_placement = placement.clone();
    let writer =
        tokio::spawn(async move { write_store.bind_initial_placement(write_placement).await });
    tokio::time::timeout(Duration::from_secs(10), entered_rx)
        .await
        .unwrap()
        .unwrap();
    crate::db::release_active_bot(&f.catalog, &owner)
        .await
        .unwrap();
    assert!(
        claim_active_bot(
            &replacement_core,
            &"cd".repeat(16),
            crate::control::now_ms(),
            refuse()
        )
        .await
        .unwrap()
    );
    assert_eq!(replacement_core.leased_generation(), Some(2));

    // Force an actual lock attempt to return instead of relying on scheduling
    // or a sleep to infer that the replacement reached BEGIN IMMEDIATE.
    for conn in replacement.test_db().connections.idle.lock().iter() {
        conn.execute_batch("PRAGMA busy_timeout=0").unwrap();
    }
    let blocked = replacement.raise_writer_epoch(2).await;
    let epoch_before_commit = epoch_generation(&replacement).await;
    release_tx.send(()).unwrap();
    writer
        .await
        .unwrap()
        .expect("the admitted old transaction may finish before the epoch raise");
    let error = blocked.expect_err("epoch raise must contend with the old transaction");
    assert!(
        error.chain().any(|cause| matches!(
            cause.downcast_ref::<libsql::Error>(),
            Some(libsql::Error::SqliteFailure(code, _)) if code & 0xff == 5
        )),
        "{error:#}"
    );
    assert_eq!(epoch_before_commit, 1);
    replacement.raise_writer_epoch(2).await.unwrap();
    assert_eq!(epoch_generation(&replacement).await, 2);
    replacement.verify_placement(placement).await.unwrap();
}

#[tokio::test]
async fn slow_guild_commit_still_lets_the_same_owner_renew() {
    let f = Fixture::new();
    let reg = f.registration(StoreId::new(), StorePolicy::Shared).await;
    let store = GuildDataStore::initialize(f.options(), reg.clone())
        .unwrap()
        .with_core_write_fence(f.catalog.clone());
    let placement = f.placement(&reg, 22).await;
    let owner = "ab".repeat(16);
    let initial = 1_000_000;
    let clock = crate::db_compat::ManualClock::with_epoch(Some(initial));
    f.catalog.runtime.install_manual_clock(Some(clock.clone()));
    let refuse = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    assert!(
        claim_active_bot(&f.catalog, &owner, initial, refuse.clone())
            .await
            .unwrap()
    );
    raise_held(&store, &f.catalog).await;
    let generation = f.catalog.leased_generation();
    // Leave only one core connection available, so retaining the final core
    // snapshot across the guild commit really would block this renewal.
    let _occupied = f.catalog.permits.acquire().await.unwrap();
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    f.catalog.arm_during_leased_guild_commit(move || {
        ready_tx.send(()).unwrap();
        release_rx.recv().unwrap();
    });
    let write_store = store.clone();
    let write_placement = placement.clone();
    let mut writer =
        tokio::spawn(async move { write_store.bind_initial_placement(write_placement).await });
    tokio::select! {
        ready = ready_rx => ready.expect("guild writer must enter its commit"),
        result = &mut writer => panic!("guild writer finished before its commit hook: {result:?}"),
    }
    // One renewal interval has passed, but the original 20s lease is live.
    clock.advance(std::time::Duration::from_secs(6));
    let renewed = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        claim_active_bot(&f.catalog, &owner, initial + 6_000, refuse),
    )
    .await;
    release_tx.send(()).unwrap();
    writer.await.unwrap().unwrap();
    assert!(
        renewed
            .expect("renewal waited for the guild commit")
            .unwrap()
    );
    assert_eq!(f.catalog.leased_generation(), generation);
    store.verify_placement(placement).await.unwrap();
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

#[tokio::test]
async fn replacement_epoch_rejects_a_stale_guild_commit() {
    assert_replacement_epoch_fences_writes(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replacement_epoch_rejects_a_stale_guild_commit_over_http() {
    assert_replacement_epoch_fences_writes(true).await;
}

async fn assert_replacement_epoch_fences_writes(http: bool) {
    let f = Fixture::new();
    let reg = f.registration(StoreId::new(), StorePolicy::Shared).await;
    let placement = f.placement(&reg, 31).await;
    let old_core = Db::open(&f.catalog_path, 2).unwrap();
    let new_core = Db::open(&f.catalog_path, 2).unwrap();
    let old_store = GuildDataStore::initialize(f.options(), reg.clone())
        .unwrap()
        .with_core_write_fence(old_core.clone());
    let (_fixture, old_store) = if http {
        let (fixture, db) = crate::db::tests::remote_stream::HranaFixture::delayed_database(
            &f.store_path,
            std::time::Duration::ZERO,
            std::time::Duration::from_secs(5),
        )
        .await;
        (
            Some(fixture),
            GuildDataStore::from_parts_for_test(db, reg.clone(), None)
                .with_core_write_fence(old_core.clone()),
        )
    } else {
        (None, old_store)
    };
    let new_store = GuildDataStore::open(f.options(), reg.clone())
        .unwrap()
        .with_core_write_fence(new_core.clone());
    let old_owner = "ab".repeat(16);
    let new_owner = "cd".repeat(16);
    let now = crate::control::now_ms();
    let refuse = || std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    assert!(
        claim_active_bot(&old_core, &old_owner, now, refuse())
            .await
            .unwrap()
    );
    raise_held(&old_store, &old_core).await;
    assert!(
        claim_active_bot(
            &new_core,
            &new_owner,
            now.saturating_add(crate::db::ACTIVE_BOT_LEASE_TTL_MS + 1_000),
            refuse(),
        )
        .await
        .unwrap()
    );
    // A successful core claim is insufficient while this store is deferred.
    let error = new_store
        .bind_initial_placement(placement.clone())
        .await
        .unwrap_err();
    assert!(lease_rejected(&error), "{error:#}");
    assert!(matches!(
        new_store
            .verify_placement(placement.clone())
            .await
            .unwrap_err()
            .downcast_ref::<StoreCheckError>(),
        Some(StoreCheckError::Unbound)
    ));
    raise_held(&new_store, &new_core).await;
    assert_eq!(epoch_generation(&new_store).await, 2);
    // BEGIN IMMEDIATE already holds the guild writer lock when the core
    // re-read hooks run, so the replacement cannot raise until that
    // transaction ends. Start the stale commit after the raise, and put the
    // lease row back so the core re-read passes and the epoch rejects it.
    write_core_lease(
        &old_core,
        Some(format!(
            "{old_owner} {}",
            crate::control::now_ms().saturating_add(60_000)
        )),
    )
    .await;
    let error = old_store
        .bind_initial_placement(placement.clone())
        .await
        .unwrap_err();
    assert!(lease_rejected(&error), "{error:#}");
    assert!(
        error
            .chain()
            .any(|cause| cause.to_string().contains("active bot lease")),
        "{error:#}"
    );
    assert!(matches!(
        old_store
            .verify_placement(placement.clone())
            .await
            .unwrap_err()
            .downcast_ref::<StoreCheckError>(),
        Some(StoreCheckError::Unbound)
    ));
    write_core_lease(
        &new_core,
        Some(format!(
            "{new_owner} {}",
            crate::control::now_ms().saturating_add(60_000)
        )),
    )
    .await;
    new_store
        .bind_initial_placement(placement.clone())
        .await
        .unwrap();
    new_store.verify_placement(placement).await.unwrap();
}

#[tokio::test]
async fn older_epoch_raise_does_not_lower_the_stored_generation() {
    let f = Fixture::new();
    let reg = f.registration(StoreId::new(), StorePolicy::Shared).await;
    let store = GuildDataStore::initialize(f.options(), reg)
        .unwrap()
        .with_core_write_fence(f.catalog.clone());
    let now = crate::control::now_ms();
    let refuse = || std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    assert!(
        claim_active_bot(&f.catalog, &"ab".repeat(16), now, refuse())
            .await
            .unwrap()
    );
    raise_held(&store, &f.catalog).await;
    assert!(
        claim_active_bot(
            &f.catalog,
            &"cd".repeat(16),
            now.saturating_add(crate::db::ACTIVE_BOT_LEASE_TTL_MS + 1_000),
            refuse(),
        )
        .await
        .unwrap()
    );
    raise_held(&store, &f.catalog).await;
    assert_eq!(epoch_generation(&store).await, 2);
    let error = store.raise_writer_epoch(1).await.unwrap_err();
    assert!(lease_rejected(&error), "{error:#}");
    assert_eq!(epoch_generation(&store).await, 2);
}

#[tokio::test]
async fn renewal_keeps_the_generation_and_a_fresh_claim_increments_it() {
    let f = Fixture::new();
    let owner = "ab".repeat(16);
    let now = crate::control::now_ms();
    let refuse = || std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    assert!(
        claim_active_bot(&f.catalog, &owner, now, refuse())
            .await
            .unwrap()
    );
    assert_eq!(f.catalog.leased_generation(), Some(1));
    assert_eq!(stored_generation(&f.catalog).await, 1);
    assert!(
        claim_active_bot(&f.catalog, &owner, now.saturating_add(1_000), refuse())
            .await
            .unwrap()
    );
    assert_eq!(f.catalog.leased_generation(), Some(1));
    assert_eq!(stored_generation(&f.catalog).await, 1);
    assert!(
        claim_active_bot(
            &f.catalog,
            &"cd".repeat(16),
            now.saturating_add(crate::db::ACTIVE_BOT_LEASE_TTL_MS + 1_000),
            refuse(),
        )
        .await
        .unwrap()
    );
    assert_eq!(f.catalog.leased_generation(), Some(2));
    assert_eq!(stored_generation(&f.catalog).await, 2);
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

#[test]
fn pre_v0_2_0_guild_store_is_refused_without_schema_or_data_changes() {
    use crate::db::tests::migration_fixtures::{schema_dump, user_version};

    let path = path("unsupported_guild_version");
    let opts = options(&path);
    let registration = StoreRegistration::from_parts(StoreId::new(), StorePolicy::Shared);
    let older = GUILD_BASELINE_VERSION - 1;
    GuildDataStore::create_historical_store(opts.clone(), registration.clone(), older).unwrap();
    let conn = Connection::open(&path).unwrap();
    let before = schema_dump(&conn);
    for error in [
        GuildDataStore::initialize(opts.clone(), registration.clone())
            .err()
            .unwrap(),
        GuildDataStore::open(opts, registration.clone())
            .err()
            .unwrap(),
    ] {
        assert!(StoreCheckError::is_schema_refusal(&error), "{error:#}");
        assert!(
            format!("{error:#}").contains("upgrade to v0.2.0 first"),
            "{error:#}"
        );
    }
    assert_eq!(schema_dump(&conn), before);
    assert_eq!(user_version(&conn), older);
    assert_eq!(
        read_existing_registration(&conn).unwrap(),
        Some(registration)
    );
    drop(conn);
    clean(&path);
}
