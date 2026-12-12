use super::*;
use crate::config::{DbConfig, EvidenceConfig, GuildStoreConfig, GuildStoresConfig};
use crate::db::guild_data::{CaseAction, CaseData, CaseEvidence, CaseId, CaseOutcome, CaseSource};
use crate::db::guild_stores::{assign_initial_placement, guild_placement};
use crate::db::{self, Db, SqlExecutor};

struct Fixture {
    db: Db,
    path: PathBuf,
    tenant: TenantRuntime,
    extra_stores: Vec<PathBuf>,
}
impl Fixture {
    fn new() -> Self {
        Self::with_stores(
            GuildStoresConfig::default(),
            EvidenceConfig {
                backend: "none".into(),
                ..EvidenceConfig::default()
            },
        )
    }
    fn with_stores(stores: GuildStoresConfig, evidence: EvidenceConfig) -> Self {
        let extra_stores = stores
            .stores
            .iter()
            .map(|store| store.path.clone())
            .collect();
        let path = std::env::temp_dir().join(format!(
            "jmodguard_tenant_{:032x}.db",
            rand::random::<u128>()
        ));
        let db = Db::open(&path, 2).unwrap();
        let db_cfg = DbConfig {
            path: path.clone(),
            pool_size: 2,
            ..DbConfig::default()
        };
        let tenant = TenantRuntime::open(&db, &db_cfg, &stores, &evidence).unwrap();
        Self {
            db,
            path,
            tenant,
            extra_stores,
        }
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", self.path.display()));
        }
        remove_sidecars(&self.path);
        for path in &self.extra_stores {
            for suffix in ["", "-wal", "-shm"] {
                let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
            }
        }
    }
}

async fn enroll(f: &Fixture, guild: i64, joined: i64) -> crate::db::GuildEnrollment {
    let enrollment = db::enroll_guild(&f.db, guild, joined)
        .await
        .unwrap()
        .unwrap();
    f.tenant
        .activate(enrollment.clone())
        .await
        .unwrap()
        .unwrap();
    enrollment
}

fn case_data(subject: i64) -> CaseData {
    CaseData {
        redacted: Default::default(),
        ban_attempt_tag: None,
        source: CaseSource::Application {
            operation_id: CaseId::new(),
        },
        action: CaseAction::Warning,
        outcome: CaseOutcome::Succeeded,
        subject_id: subject,
        actor_id: None,
        occurred_at_ms: 1,
        reason: Some("test".into()),
        evidence: CaseEvidence::Unavailable,
    }
}

#[tokio::test]
async fn ordinary_store_open_does_not_migrate_onboarding_schema() {
    let old_path = std::env::temp_dir().join(format!(
        "jmodguard_onboarding_{:032x}.db",
        rand::random::<u128>()
    ));
    let mut f = Fixture::new();
    f.extra_stores.push(old_path.clone());
    let old = ResolvedStore {
        registration: StoreRegistration::from_parts(StoreId::new(), StorePolicy::Shared),
        options: GuildStoreOptions {
            path: old_path.clone(),
            url: String::new(),
            token: String::new(),
            pool_size: 2,
            read_only: false,
        },
    };
    GuildDataStore::create_historical_store(old.options.clone(), old.registration.clone(), 23)
        .unwrap();
    let raw = crate::db_compat::Connection::open(&old_path).unwrap();
    let versions = || {
        raw.query_row(
            "SELECT (SELECT user_version FROM pragma_user_version),
                    (SELECT schema_version FROM pragma_schema_version)",
            (),
            |row| Ok((row.get::<i64>(0)?, row.get::<i64>(1)?)),
        )
        .unwrap()
    };
    let before = versions();
    assert_eq!(before.0, 23);
    let error = open_runtime_store(&f.db, &old, StoreOpen::Runtime)
        .await
        .err()
        .expect("ordinary opens must wait for startup migration");
    assert!(db::is_schema_not_ready(&error), "{error:#}");
    assert_eq!(versions(), before, "ordinary open must leave schema intact");

    drop(
        open_runtime_store(&f.db, &old, StoreOpen::Startup)
            .await
            .unwrap(),
    );
    assert_eq!(versions().0, db::guild_data::SCHEMA_VERSION);
    assert_ne!(versions().1, before.1, "startup installs the migration");
    let upgraded = versions();
    drop(
        open_runtime_store(&f.db, &old, StoreOpen::Runtime)
            .await
            .unwrap(),
    );
    assert_eq!(versions(), upgraded);
}

#[tokio::test]
async fn shared_and_dedicated_guilds_keep_independent_cases() {
    let dedicated = std::env::temp_dir().join(format!(
        "jmodguard_tenant_{:032x}.dedicated.db",
        rand::random::<u128>()
    ));
    let stores = GuildStoresConfig {
        max_handles: 4,
        stores: vec![GuildStoreConfig {
            dedicated_guild_id: 20,
            path: dedicated.clone(),
            ..GuildStoreConfig::default()
        }],
    };
    let f = Fixture::with_stores(
        stores,
        EvidenceConfig {
            backend: "none".into(),
            ..EvidenceConfig::default()
        },
    );
    let shared = enroll(&f, 10, 100).await;
    let owned = enroll(&f, 20, 100).await;
    f.tenant
        .record_selected_case(shared.clone(), case_data(1))
        .await
        .unwrap();
    f.tenant
        .record_selected_case(owned.clone(), case_data(2))
        .await
        .unwrap();
    let (shared_store, shared_scope) = f.tenant.live(shared.clone()).await.unwrap();
    let (owned_store, owned_scope) = f.tenant.live(owned.clone()).await.unwrap();
    assert_eq!(
        shared_store
            .case_count(shared_scope.clone(), case_limits())
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        owned_store
            .case_count(owned_scope.clone(), case_limits())
            .await
            .unwrap(),
        1
    );
    let shared_ids = shared_store
        .case_ids(shared_scope, None, 10, case_limits())
        .await
        .unwrap();
    assert!(
        owned_store
            .case(owned_scope, shared_ids[0].clone(), case_limits())
            .await
            .unwrap()
            .is_none()
            || owned_store
                .case(
                    f.tenant.live(owned).await.unwrap().1,
                    shared_ids[0].clone(),
                    case_limits()
                )
                .await
                .is_err()
    );
    let _ = std::fs::remove_file(&dedicated);
}

#[tokio::test]
async fn stale_membership_does_not_read_or_write() {
    let f = Fixture::new();
    let live = enroll(&f, 10, 100).await;
    db::retire_guild_enrollment(&f.db, 10, 100).await.unwrap();
    f.tenant.schedule_erasure(live.clone()).await.unwrap();
    f.tenant.drive_erasure().await.unwrap();
    assert!(
        f.tenant
            .record_selected_case(live.clone(), case_data(1))
            .await
            .unwrap()
            .is_none()
    );
    let next = enroll(&f, 10, 101).await;
    assert_ne!(next.id, live.id);
    f.tenant
        .record_selected_case(next.clone(), case_data(3))
        .await
        .unwrap();
    assert!(
        f.tenant
            .record_selected_case(live, case_data(4))
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn erasure_clears_owned_rows_without_backup_jobs() {
    let probe = Arc::new(db::StartupProbe::default());
    let f = {
        let _probe = db::enter_startup_probe(Some(probe.clone()));
        Fixture::new()
    };
    let enrollment = enroll(&f, 10, 100).await;
    let transactions = probe.transactions();
    assert!(!f.tenant.drive_erasure().await.unwrap());
    assert_eq!(
        probe.transactions(),
        transactions,
        "an idle erasure tick opens no primary snapshot"
    );
    f.tenant
        .record_selected_case(enrollment.clone(), case_data(9))
        .await
        .unwrap();
    db::patch_settings(&f.db, 10, Some(Some("?".into())), None, None)
        .await
        .unwrap();
    db::retire_guild_enrollment(&f.db, 10, 100).await.unwrap();
    f.tenant.schedule_erasure(enrollment.clone()).await.unwrap();
    let config_version = db::get_config_version(&f.db).await.unwrap();
    assert!(f.tenant.drive_erasure().await.unwrap());
    assert!(!db::guild_erasure_queued(&f.db, 10).await.unwrap());
    assert!(guild_placement(&f.db, 10).await.unwrap().is_none());
    assert_eq!(db::get_settings(&f.db, 10).await.unwrap().prefix, "!");
    assert_eq!(
        db::get_config_version(&f.db).await.unwrap(),
        config_version + 1
    );
    assert!(!f.tenant.drive_erasure().await.unwrap());
    assert!(
        f.tenant
            .record_selected_case(enrollment, case_data(9))
            .await
            .unwrap()
            .is_none()
    );
    let intents: i64 =
        f.db.with_conn(|conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM backup_cleanup_intents WHERE kind='guild' AND guild_id=10",
                (),
                |r| Ok(r.get(0)?),
            )
        })
        .await
        .unwrap();
    assert_eq!(intents, 0);
}

async fn fence_guild_erasure(db: &Db, guild: i64) {
    let dest = StoreId::new();
    register_store(db, dest.clone(), StorePolicy::Dedicated { guild_id: guild })
        .await
        .unwrap();
    db.with_conn(move |conn| {
        conn.execute_bounded(
            "INSERT INTO guild_write_fences(
                guild_id,generation,phase,destination_store_id,destination_revision,created_at
             ) VALUES(?1,?2,'freeze',?3,?2,unixepoch())",
            db::params![guild, format!("{:032x}", 9u128), dest.as_str()],
            64 * 1024 * 1024,
        )
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn fenced_erasure_waits_without_primary_polling_or_blocking_other_guilds() {
    let probe = Arc::new(db::StartupProbe::default());
    let f = {
        let _probe = db::enter_startup_probe(Some(probe.clone()));
        Fixture::new()
    };
    enroll(&f, 10, 100).await;
    enroll(&f, 20, 100).await;
    db::retire_guild_enrollment(&f.db, 10, 100).await.unwrap();
    fence_guild_erasure(&f.db, 10).await;

    let queries = probe.queries();
    let transactions = probe.transactions();
    let first = f.tenant.drive_erasure().await.unwrap();
    let second = f.tenant.drive_erasure().await.unwrap();
    assert_eq!(
        probe.transactions() - transactions,
        0,
        "fenced-only polls must avoid the primary"
    );
    assert_eq!(probe.queries() - queries, 2, "one advisory per poll");
    assert!(
        !first && !second,
        "fenced jobs must not keep the drain running"
    );

    db::retire_guild_enrollment(&f.db, 20, 100).await.unwrap();
    assert!(f.tenant.drive_erasure().await.unwrap());
    assert!(!db::guild_erasure_queued(&f.db, 20).await.unwrap());
    assert!(db::guild_erasure_queued(&f.db, 10).await.unwrap());
    assert!(!f.tenant.drive_erasure().await.unwrap());

    f.db.with_conn(|conn| {
        conn.execute_bounded(
            "DELETE FROM guild_write_fences WHERE guild_id=10",
            (),
            64 * 1024 * 1024,
        )
    })
    .await
    .unwrap();
    assert!(f.tenant.drive_erasure().await.unwrap());
    assert!(!db::guild_erasure_queued(&f.db, 10).await.unwrap());
}

#[tokio::test]
async fn fence_after_erasure_selection_defers_completion_until_retry() {
    let f = Fixture::new();
    let enrollment = enroll(&f, 10, 100).await;
    let (store, scope) = f.tenant.live(enrollment.clone()).await.unwrap();
    f.tenant
        .record_selected_case(enrollment, case_data(9))
        .await
        .unwrap();
    db::patch_settings(&f.db, 10, Some(Some("?".into())), None, None)
        .await
        .unwrap();
    enroll(&f, 20, 100).await;
    db::retire_guild_enrollment(&f.db, 10, 100).await.unwrap();
    db::retire_guild_enrollment(&f.db, 20, 100).await.unwrap();

    let lock = f.tenant.lock(10);
    let guard = lock.lock().await;
    let mut drive = std::pin::pin!(f.tenant.drive_erasure());
    // Poll the worker first so it holds the cursor through selection. The
    // guild lock then pauses it before the execution-time fence check.
    tokio::select! {
        biased;
        result = &mut drive => panic!("erasure returned before taking the guild lock: {result:?}"),
        cursor = f.tenant.inner.erasure_cursor.lock() => {
            assert!(matches!(*cursor, ErasureCursor::After(10)));
        }
    }
    fence_guild_erasure(&f.db, 10).await;
    drop(guard);
    drop(lock);

    assert!(!drive.await.unwrap(), "a fenced attempt completed no job");
    assert!(db::guild_erasure_queued(&f.db, 10).await.unwrap());
    assert!(db::guild_erasure_queued(&f.db, 20).await.unwrap());
    assert_eq!(
        guild_placement(&f.db, 10).await.unwrap().as_ref(),
        Some(scope.placement())
    );
    assert_eq!(store.case_count(scope, case_limits()).await.unwrap(), 1);
    assert_eq!(db::get_settings(&f.db, 10).await.unwrap().prefix, "?");

    assert!(f.tenant.drive_erasure().await.unwrap());
    assert!(!db::guild_erasure_queued(&f.db, 20).await.unwrap());
    assert!(!f.tenant.drive_erasure().await.unwrap());
    assert!(db::guild_erasure_queued(&f.db, 10).await.unwrap());

    f.db.with_conn(|conn| {
        conn.execute_bounded(
            "DELETE FROM guild_write_fences WHERE guild_id=10",
            (),
            64 * 1024 * 1024,
        )
    })
    .await
    .unwrap();
    assert!(f.tenant.drive_erasure().await.unwrap());
    assert!(!db::guild_erasure_queued(&f.db, 10).await.unwrap());
    assert!(guild_placement(&f.db, 10).await.unwrap().is_none());
    assert_eq!(db::get_settings(&f.db, 10).await.unwrap().prefix, "!");
    assert!(!f.tenant.drive_erasure().await.unwrap());
}

tokio::task_local! {
    static FENCE_BEFORE_ERASURE_PHASE: ErasurePhase;
    static REJOIN_BEFORE_ERASURE_DIRECTORY: ();
}

pub(super) async fn before_erasure_phase(db: &Db, guild: i64, phase: &ErasurePhase) {
    if FENCE_BEFORE_ERASURE_PHASE
        .try_with(|target| target == phase)
        .unwrap_or(false)
    {
        fence_guild_erasure(db, guild).await;
    }
    if *phase == ErasurePhase::Core(ErasureCoreStep::Directory)
        && REJOIN_BEFORE_ERASURE_DIRECTORY.try_with(|()| ()).is_ok()
    {
        db::enroll_guild(db, guild, 101).await.unwrap().unwrap();
        db::patch_settings(db, guild, Some(Some("?".into())), None, None)
            .await
            .unwrap();
    }
}

async fn assert_late_erasure_fence_defers(phase: ErasurePhase) {
    let f = Fixture::new();
    let enrollment = enroll(&f, 10, 100).await;
    f.tenant
        .record_selected_case(enrollment, case_data(9))
        .await
        .unwrap();
    let placement = guild_placement(&f.db, 10).await.unwrap().unwrap();
    db::patch_settings(&f.db, 10, Some(Some("?".into())), None, None)
        .await
        .unwrap();
    db::retire_guild_enrollment(&f.db, 10, 100).await.unwrap();
    let config_version = db::get_config_version(&f.db).await.unwrap();
    let directory_done = phase != ErasurePhase::Core(ErasureCoreStep::Directory);
    let placement_done = phase == ErasurePhase::FinishJob;

    // Commit a real fence immediately before the selected core write.
    let completed = FENCE_BEFORE_ERASURE_PHASE
        .scope(phase, f.tenant.drive_erasure())
        .await
        .unwrap();
    assert_eq!(
        db::get_settings(&f.db, 10).await.unwrap().prefix,
        if directory_done { "!" } else { "?" }
    );
    assert_eq!(
        db::get_config_version(&f.db).await.unwrap(),
        config_version + u64::from(directory_done)
    );
    assert_eq!(
        guild_placement(&f.db, 10).await.unwrap(),
        (!placement_done).then_some(placement)
    );
    assert!(db::guild_erasure_queued(&f.db, 10).await.unwrap());
    assert!(!completed, "a fenced attempt completed no job");

    assert!(!f.tenant.drive_erasure().await.unwrap());
    f.db.with_conn(|conn| {
        conn.execute_bounded(
            "DELETE FROM guild_write_fences WHERE guild_id=10",
            (),
            64 * 1024 * 1024,
        )
    })
    .await
    .unwrap();
    let settled = if placement_done {
        // An already absent placement supersedes the suffix before FinishJob.
        FENCE_BEFORE_ERASURE_PHASE
            .scope(ErasurePhase::FinishJob, f.tenant.drive_erasure())
            .await
            .unwrap()
    } else {
        f.tenant.drive_erasure().await.unwrap()
    };
    assert!(settled);
    assert!(!db::guild_erasure_queued(&f.db, 10).await.unwrap());
    assert!(guild_placement(&f.db, 10).await.unwrap().is_none());
    assert_eq!(db::get_settings(&f.db, 10).await.unwrap().prefix, "!");
    assert_eq!(
        db::get_config_version(&f.db).await.unwrap(),
        config_version + 1,
        "directory cleanup advanced the configuration version only once"
    );
    assert!(!f.tenant.drive_erasure().await.unwrap());
}

#[tokio::test]
async fn late_erasure_fence_before_directory_preserves_directory_and_placement() {
    assert_late_erasure_fence_defers(ErasurePhase::Core(ErasureCoreStep::Directory)).await;
}

#[tokio::test]
async fn late_erasure_fence_before_placement_preserves_placement() {
    assert_late_erasure_fence_defers(ErasurePhase::Core(ErasureCoreStep::Placement)).await;
}

#[tokio::test]
async fn late_erasure_fence_before_finish_preserves_job() {
    assert_late_erasure_fence_defers(ErasurePhase::FinishJob).await;
}

#[tokio::test]
async fn erasure_supersedes_directory_wipe_when_guild_rejoins_mid_job() {
    let f = Fixture::new();
    let old = enroll(&f, 10, 100).await;
    let (_, old_scope) = f.tenant.live(old).await.unwrap();
    db::retire_guild_enrollment(&f.db, 10, 100).await.unwrap();

    assert!(
        REJOIN_BEFORE_ERASURE_DIRECTORY
            .scope((), f.tenant.drive_erasure())
            .await
            .unwrap()
    );
    assert_eq!(db::get_settings(&f.db, 10).await.unwrap().prefix, "?");
    assert_eq!(
        guild_placement(&f.db, 10).await.unwrap().as_ref(),
        Some(old_scope.placement())
    );
    assert!(!db::guild_erasure_queued(&f.db, 10).await.unwrap());
    assert!(!f.tenant.drive_erasure().await.unwrap());
    let rejoined = db::enroll_guild(&f.db, 10, 101).await.unwrap().unwrap();
    assert!(f.tenant.activate(rejoined).await.unwrap().is_some());
    assert!(f.tenant.live(old_scope.enrollment().clone()).await.is_err());
}

#[tokio::test]
async fn erasure_defers_when_placement_delete_changes_no_rows() {
    let f = Fixture::new();
    enroll(&f, 10, 100).await;
    db::patch_settings(&f.db, 10, Some(Some("?".into())), None, None)
        .await
        .unwrap();
    db::retire_guild_enrollment(&f.db, 10, 100).await.unwrap();
    let placement = guild_placement(&f.db, 10).await.unwrap();
    let version = db::get_config_version(&f.db).await.unwrap();
    f.db.with_conn(|conn| {
        conn.execute_batch_bounded(
            "CREATE TRIGGER ignore_placement_delete BEFORE DELETE ON guild_store_placements
             BEGIN SELECT RAISE(IGNORE); END",
            64 * 1024 * 1024,
        )
    })
    .await
    .unwrap();

    assert!(!f.tenant.drive_erasure().await.unwrap());
    assert!(db::guild_erasure_queued(&f.db, 10).await.unwrap());
    assert_eq!(guild_placement(&f.db, 10).await.unwrap(), placement);
    assert_eq!(db::get_settings(&f.db, 10).await.unwrap().prefix, "!");
    assert_eq!(db::get_config_version(&f.db).await.unwrap(), version + 1);

    f.db.with_conn(|conn| {
        conn.execute_batch_bounded("DROP TRIGGER ignore_placement_delete", 64 * 1024 * 1024)
    })
    .await
    .unwrap();
    assert!(f.tenant.drive_erasure().await.unwrap());
    assert!(!db::guild_erasure_queued(&f.db, 10).await.unwrap());
    assert!(guild_placement(&f.db, 10).await.unwrap().is_none());
    assert_eq!(db::get_config_version(&f.db).await.unwrap(), version + 1);
    assert!(!f.tenant.drive_erasure().await.unwrap());
}

#[tokio::test]
async fn erasure_defers_when_placement_revision_changes() {
    let f = Fixture::new();
    enroll(&f, 10, 100).await;
    db::retire_guild_enrollment(&f.db, 10, 100).await.unwrap();
    let original = guild_placement(&f.db, 10).await.unwrap().unwrap();
    let replacement = StoreId::new().as_str().to_owned();
    f.db.with_conn(move |conn| {
        conn.execute_bounded(
            "UPDATE guild_store_placements SET revision=?1 WHERE guild_id=10",
            db::params![replacement],
            64 * 1024 * 1024,
        )
    })
    .await
    .unwrap();
    let changed = guild_placement(&f.db, 10).await.unwrap();
    assert_ne!(changed.as_ref(), Some(&original));

    assert!(!f.tenant.drive_erasure().await.unwrap());
    assert!(db::guild_erasure_queued(&f.db, 10).await.unwrap());
    assert_eq!(guild_placement(&f.db, 10).await.unwrap(), changed);

    f.db.with_conn(move |conn| {
        conn.execute_bounded(
            "UPDATE guild_store_placements SET revision=?1 WHERE guild_id=10",
            db::params![original.revision()],
            64 * 1024 * 1024,
        )
    })
    .await
    .unwrap();
    assert!(f.tenant.drive_erasure().await.unwrap());
    assert!(!db::guild_erasure_queued(&f.db, 10).await.unwrap());
    assert!(guild_placement(&f.db, 10).await.unwrap().is_none());
    assert!(!f.tenant.drive_erasure().await.unwrap());
}

#[tokio::test]
async fn stale_erasure_does_not_wipe_a_rejoined_guilds_directory_data() {
    let f = Fixture::new();
    let departed = enroll(&f, 10, 100).await;
    f.tenant
        .record_selected_case(departed.clone(), case_data(9))
        .await
        .unwrap();
    let placement = guild_placement(&f.db, 10).await.unwrap().unwrap();
    db::retire_guild_enrollment(&f.db, 10, 100).await.unwrap();
    f.tenant.schedule_erasure(departed).await.unwrap();

    let rejoined = db::enroll_guild(&f.db, 10, 101).await.unwrap().unwrap();
    assert!(
        f.tenant.activate(rejoined.clone()).await.unwrap().is_none(),
        "new tenant activation waits for the departed scope to be erased"
    );
    db::patch_settings(&f.db, 10, Some(Some("?".into())), None, None)
        .await
        .unwrap();

    assert!(f.tenant.drive_erasure().await.unwrap());
    assert_eq!(db::get_settings(&f.db, 10).await.unwrap().prefix, "?");
    assert_eq!(guild_placement(&f.db, 10).await.unwrap(), Some(placement));
    assert!(
        f.tenant.activate(rejoined).await.unwrap().is_some(),
        "the current membership can bind after stale erasure completes"
    );
}

#[tokio::test]
async fn offline_store_does_not_record_or_disclose() {
    let f = Fixture::new();
    let enrollment = db::enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    let ghost = crate::db::guild_stores::StoreId::new();
    crate::db::guild_stores::register_store(
        &f.db,
        ghost.clone(),
        crate::db::guild_stores::StorePolicy::Shared,
    )
    .await
    .unwrap();
    crate::db::guild_stores::assign_initial_placement(&f.db, 10, ghost)
        .await
        .unwrap();
    let error = match f.tenant.live(enrollment.clone()).await {
        Ok(_) => panic!("offline store must not yield a live handle"),
        Err(error) => error,
    };
    assert!(matches!(
        error.downcast_ref::<TenantError>(),
        Some(TenantError::Offline)
    ));
    assert!(
        f.tenant
            .record_selected_case(enrollment, case_data(1))
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn handle_cache_stays_within_configured_bound() {
    let dedicated: Vec<_> = (0..3)
        .map(|_| {
            std::env::temp_dir().join(format!(
                "jmodguard_tenant_{:032x}.dedicated.db",
                rand::random::<u128>()
            ))
        })
        .collect();
    let stores = GuildStoresConfig {
        max_handles: 2,
        stores: dedicated
            .iter()
            .enumerate()
            .map(|(index, path)| GuildStoreConfig {
                dedicated_guild_id: 20 + index as i64,
                path: path.clone(),
                ..GuildStoreConfig::default()
            })
            .collect(),
    };
    let f = Fixture::with_stores(
        stores,
        EvidenceConfig {
            backend: "none".into(),
            ..EvidenceConfig::default()
        },
    );
    for guild in [10, 20, 21, 22] {
        enroll(&f, guild, 100).await;
    }
    assert!(f.tenant.cached_handle_count().await <= 2);
    let shared = db::guild_enrollment(&f.db, 10).await.unwrap().unwrap();
    f.tenant
        .record_selected_case(shared, case_data(1))
        .await
        .unwrap();
    for path in dedicated {
        let _ = std::fs::remove_file(path);
    }
}

#[tokio::test]
async fn empty_store_ids_stay_stable_across_runtime_reopen() {
    let shared = std::env::temp_dir().join(format!(
        "jmodguard_tenant_{:032x}.explicit.db",
        rand::random::<u128>()
    ));
    let dedicated = std::env::temp_dir().join(format!(
        "jmodguard_tenant_{:032x}.dedicated.db",
        rand::random::<u128>()
    ));
    let stores = GuildStoresConfig {
        max_handles: 4,
        stores: vec![
            GuildStoreConfig {
                path: shared.clone(),
                ..GuildStoreConfig::default()
            },
            GuildStoreConfig {
                dedicated_guild_id: 20,
                path: dedicated.clone(),
                ..GuildStoreConfig::default()
            },
        ],
    };
    let f = Fixture::with_stores(
        stores.clone(),
        EvidenceConfig {
            backend: "none".into(),
            ..EvidenceConfig::default()
        },
    );
    let shared_enrollment = enroll(&f, 10, 100).await;
    let dedicated_enrollment = enroll(&f, 20, 100).await;
    let shared_placement = guild_placement(&f.db, 10).await.unwrap().unwrap();
    let dedicated_placement = guild_placement(&f.db, 20).await.unwrap().unwrap();
    f.tenant
        .record_selected_case(shared_enrollment.clone(), case_data(1))
        .await
        .unwrap()
        .unwrap();
    f.tenant
        .record_selected_case(dedicated_enrollment.clone(), case_data(2))
        .await
        .unwrap()
        .unwrap();

    let db_cfg = DbConfig {
        path: f.path.clone(),
        pool_size: 2,
        ..DbConfig::default()
    };
    let reopened = TenantRuntime::open(
        &f.db,
        &db_cfg,
        &stores,
        &EvidenceConfig {
            backend: "none".into(),
            ..EvidenceConfig::default()
        },
    )
    .unwrap();
    let shared_again = guild_placement(&f.db, 10).await.unwrap().unwrap();
    let dedicated_again = guild_placement(&f.db, 20).await.unwrap().unwrap();
    assert_eq!(shared_placement.store_id(), shared_again.store_id());
    assert_eq!(dedicated_placement.store_id(), dedicated_again.store_id());
    assert_ne!(shared_again.store_id(), dedicated_again.store_id());
    reopened.live(shared_enrollment.clone()).await.unwrap();
    reopened.live(dedicated_enrollment.clone()).await.unwrap();
    assert!(
        reopened
            .record_selected_case(shared_enrollment, case_data(3))
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        reopened
            .record_selected_case(dedicated_enrollment, case_data(4))
            .await
            .unwrap()
            .is_some()
    );
    let catalog =
        f.db.with_conn(|c| {
            c.query_row("SELECT COUNT(*) FROM guild_store_catalog", (), |r| {
                Ok(r.get::<i64>(0)?)
            })
        })
        .await
        .unwrap();
    assert_eq!(
        catalog, 2,
        "reopen must not mint additional catalog identities"
    );
}

#[tokio::test]
async fn empty_implicit_shared_store_id_stays_stable_across_runtime_reopen() {
    let f = Fixture::new();
    let enrollment = enroll(&f, 10, 100).await;
    let placement = guild_placement(&f.db, 10).await.unwrap().unwrap();
    let db_cfg = DbConfig {
        path: f.path.clone(),
        pool_size: 2,
        ..DbConfig::default()
    };
    let reopened = TenantRuntime::open(
        &f.db,
        &db_cfg,
        &GuildStoresConfig::default(),
        &EvidenceConfig {
            backend: "none".into(),
            ..EvidenceConfig::default()
        },
    )
    .unwrap();
    assert_eq!(
        guild_placement(&f.db, 10)
            .await
            .unwrap()
            .unwrap()
            .store_id(),
        placement.store_id()
    );
    reopened.live(enrollment).await.unwrap();
    let catalog =
        f.db.with_conn(|c| {
            c.query_row("SELECT COUNT(*) FROM guild_store_catalog", (), |r| {
                Ok(r.get::<i64>(0)?)
            })
        })
        .await
        .unwrap();
    assert_eq!(catalog, 1);
}

#[tokio::test]
async fn erasure_resumes_after_core_failure_and_reopen() {
    for (operation, table) in [
        ("DELETE", "guild_settings"),
        ("DELETE", "guild_store_placements"),
        ("DELETE", "guild_erasure_jobs"),
    ] {
        let f = Fixture::new();
        let e = enroll(&f, 10, 100).await;
        db::patch_settings(&f.db, 10, Some(Some("old!".into())), None, None)
            .await
            .unwrap();
        db::retire_guild_enrollment(&f.db, 10, 100).await.unwrap();
        f.tenant.schedule_erasure(e).await.unwrap();
        f.db.with_conn(move |c| { c.execute_batch_bounded(&format!("CREATE TRIGGER review_fail BEFORE {operation} ON {table} BEGIN SELECT RAISE(ABORT,'injected core failure'); END"), 64 * 1024 * 1024)?; Ok(()) }).await.unwrap();
        let first = f.tenant.drive_erasure().await.unwrap_err();
        f.db.with_conn(|c| {
            c.execute_batch_bounded("DROP TRIGGER review_fail", 64 * 1024 * 1024)?;
            Ok(())
        })
        .await
        .unwrap();
        assert!(first.to_string().contains("injected core failure"));
        assert!(db::guild_erasure_queued(&f.db, 10).await.unwrap());
        let db_cfg = DbConfig {
            path: f.path.clone(),
            pool_size: 2,
            ..Default::default()
        };
        let reopened = TenantRuntime::open(
            &f.db,
            &db_cfg,
            &GuildStoresConfig::default(),
            &EvidenceConfig {
                backend: "none".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(reopened.drive_erasure().await.unwrap());
        assert!(!db::guild_erasure_queued(&f.db, 10).await.unwrap());
        assert!(!reopened.drive_erasure().await.unwrap());
        let next = db::enroll_guild(&f.db, 10, 101).await.unwrap().unwrap();
        assert!(reopened.activate(next).await.unwrap().is_some());
    }
}
#[tokio::test]
async fn disabled_backend_keeps_owned_cleanup_pending() {
    use crate::db::guild_data::{EvidenceCapture, EvidenceOrigin, EvidenceRequest, EvidenceState};
    let f = Fixture::new();
    let e = enroll(&f, 10, 100).await;
    let (s, scope) = f.tenant.live(e).await.unwrap();
    let c = CaseId::new();
    let id = CaseId::new();
    s.record_case(scope.clone(), c.clone(), case_data(1), case_limits())
        .await
        .unwrap();
    s.reserve_case_evidence(
        scope.clone(),
        c.clone(),
        id.clone(),
        EvidenceRequest {
            storage_id: CaseId::new(),
            bytes: 3,
            origin: EvidenceOrigin {
                channel_id: 1,
                message_id: 2,
                attachment_id: 3,
            },
        },
        evidence_limits(),
    )
    .await
    .unwrap();
    s.settle_evidence_capture(
        scope.clone(),
        c.clone(),
        id.clone(),
        EvidenceCapture::Stored {
            bytes: 3,
            sha256: "a".repeat(64),
        },
    )
    .await
    .unwrap();
    s.remove_case(scope.clone(), c.clone()).await.unwrap();
    assert!(f.tenant.cleanup_owned_evidence(&s, &scope).await.is_err());
    let job = s.evidence_transfer_job(scope, c, id).await.unwrap();
    assert_ne!(job.state, EvidenceState::Erased);
}

#[tokio::test]
async fn directory_wipe_advances_config_observation() {
    let f = Fixture::new();
    let e = enroll(&f, 10, 100).await;
    db::patch_settings(&f.db, 10, Some(Some("old!".into())), None, None)
        .await
        .unwrap();
    let command = crate::defaults::custom_command_fixture("removed-command");
    db::upsert_command(&f.db, 10, "removed-command", &command)
        .await
        .unwrap();
    let before = db::get_primary_versions_sync(&f.db).unwrap();
    db::retire_guild_enrollment(&f.db, 10, 100).await.unwrap();
    f.tenant.schedule_erasure(e).await.unwrap();
    f.tenant.drive_erasure().await.unwrap();
    let after = db::get_primary_versions_sync(&f.db).unwrap();
    assert!(after.config > before.config);
    assert_ne!(before.config_revision, after.config_revision);
    assert!(after.slash > before.slash);
    assert_ne!(after.slash_revision, before.slash_revision);
    let (version, revision, commands) = db::load_slash_commands_with_version_primary(&f.db, 10)
        .await
        .unwrap();
    assert_eq!(version, after.slash);
    assert_eq!(revision, after.slash_revision);
    assert!(!commands.contains_key("removed-command"));
    assert_eq!(db::get_settings(&f.db, 10).await.unwrap().prefix, "!");
}

#[tokio::test]
async fn retirement_and_erasure_admission_rollback_together() {
    let f = Fixture::new();
    let enrollment = enroll(&f, 10, 100).await;
    f.db.with_conn(|c| { c.execute_batch_bounded("CREATE TRIGGER fail_queue BEFORE INSERT ON guild_erasure_jobs BEGIN SELECT RAISE(ABORT,'queue unavailable'); END", 64 * 1024 * 1024)?; Ok(()) }).await.unwrap();
    assert!(db::retire_guild_enrollment(&f.db, 10, 100).await.is_err());
    assert_eq!(
        db::guild_enrollment(&f.db, 10).await.unwrap(),
        Some(enrollment.clone())
    );
    assert!(!db::guild_erasure_queued(&f.db, 10).await.unwrap());
    f.db.with_conn(|c| {
        c.execute_batch_bounded("DROP TRIGGER fail_queue", 64 * 1024 * 1024)?;
        Ok(())
    })
    .await
    .unwrap();
    db::retire_guild_enrollment(&f.db, 10, 100).await.unwrap();
    assert_eq!(
        db::next_guild_erasure(&f.db)
            .await
            .unwrap()
            .unwrap()
            .enrollment,
        enrollment
    );
    db::retire_guild_enrollment(&f.db, 10, 100).await.unwrap();
    assert!(f.tenant.drive_erasure().await.unwrap());
}

#[tokio::test]
async fn directory_wipe_preserves_active_guard_and_moderation_only_versions() {
    let f = Fixture::new();
    enroll(&f, 10, 100).await;
    db::patch_settings(&f.db, 10, Some(Some("keep!".into())), None, None)
        .await
        .unwrap();
    let before = db::get_primary_versions_sync(&f.db).unwrap();
    assert!(
        !db::wipe_departed_directory_guild_data(&f.db, 10)
            .await
            .unwrap()
    );
    let after = db::get_primary_versions_sync(&f.db).unwrap();
    assert_eq!(before.config_revision, after.config_revision);
    assert_eq!(db::get_settings(&f.db, 10).await.unwrap().prefix, "keep!");
    db::record_ban(&f.db, 20, 99, None, "test").await.unwrap();
    assert!(
        db::wipe_departed_directory_guild_data(&f.db, 20)
            .await
            .unwrap()
    );
    let after = db::get_primary_versions_sync(&f.db).unwrap();
    assert_eq!(before.config_revision, after.config_revision);
    assert_eq!(before.slash_revision, after.slash_revision);
}

#[tokio::test]
async fn departure_recovers_activation_before_membership_binding() {
    for bind in [false, true] {
        let f = Fixture::new();
        let enrollment = db::enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
        let placement = assign_initial_placement(&f.db, 10, f.tenant.store_for_guild(10).unwrap())
            .await
            .unwrap();
        let handle = f.tenant.handle(placement.store_id()).await.unwrap();
        if bind {
            handle.bind_initial_placement(placement).await.unwrap();
        }
        db::retire_guild_enrollment(&f.db, 10, 100).await.unwrap();
        assert_eq!(
            db::next_guild_erasure(&f.db)
                .await
                .unwrap()
                .unwrap()
                .enrollment,
            enrollment
        );
        assert!(f.tenant.drive_erasure().await.unwrap());
        assert!(
            db::guild_stores::guild_placement(&f.db, 10)
                .await
                .unwrap()
                .is_none()
        );
        let next = db::enroll_guild(&f.db, 10, 101).await.unwrap().unwrap();
        assert!(f.tenant.activate(next).await.unwrap().is_some());
    }
}

#[tokio::test]
async fn newer_departure_preserves_cleanup_of_last_known_membership() {
    let f = Fixture::new();
    let old = enroll(&f, 10, 100).await;
    // A newer membership was not observed before its confirmed departure.
    db::retire_guild_enrollment(&f.db, 10, 101).await.unwrap();
    assert_eq!(
        db::next_guild_erasure(&f.db)
            .await
            .unwrap()
            .unwrap()
            .enrollment,
        old
    );
    assert!(f.tenant.drive_erasure().await.unwrap());
    assert!(!db::guild_erasure_queued(&f.db, 10).await.unwrap());
}

#[tokio::test]
async fn stale_activation_cannot_recreate_or_erase_membership() {
    for stage in 0..3 {
        let f = Fixture::new();
        let old = db::enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
        if stage > 0 {
            f.tenant.activate(old.clone()).await.unwrap();
        }
        db::retire_guild_enrollment(&f.db, 10, 100).await.unwrap();
        if stage > 0 {
            assert!(f.tenant.drive_erasure().await.unwrap());
        }
        let current = if stage == 2 {
            let current = enroll(&f, 10, 101).await;
            f.tenant
                .record_selected_case(current.clone(), case_data(1))
                .await
                .unwrap();
            Some(current)
        } else {
            None
        };
        assert!(f.tenant.activate(old.clone()).await.unwrap().is_none());
        assert!(!db::guild_erasure_queued(&f.db, 10).await.unwrap());
        assert!(
            f.tenant
                .record_selected_case(old, case_data(2))
                .await
                .unwrap()
                .is_none()
        );
        if let Some(current) = current {
            let (store, scope) = f.tenant.live(current).await.unwrap();
            assert_eq!(store.case_count(scope, case_limits()).await.unwrap(), 1);
        } else {
            assert!(guild_placement(&f.db, 10).await.unwrap().is_none());
        }
    }
}

#[tokio::test]
async fn blocked_erasure_keeps_other_guilds_progressing_after_restart() {
    use crate::db::guild_data::{EvidenceCapture, EvidenceOrigin, EvidenceRequest};
    for offline in [false, true] {
        let f = Fixture::new();
        if offline {
            db::enroll_guild(&f.db, 10, 100).await.unwrap();
            let ghost = StoreId::new();
            register_store(
                &f.db,
                ghost.clone(),
                StorePolicy::Dedicated { guild_id: 10 },
            )
            .await
            .unwrap();
            assign_initial_placement(&f.db, 10, ghost).await.unwrap();
        } else {
            let old = enroll(&f, 10, 100).await;
            let (store, scope) = f.tenant.live(old).await.unwrap();
            let case = CaseId::new();
            let id = CaseId::new();
            store
                .record_case(scope.clone(), case.clone(), case_data(1), case_limits())
                .await
                .unwrap();
            store
                .reserve_case_evidence(
                    scope.clone(),
                    case.clone(),
                    id.clone(),
                    EvidenceRequest {
                        storage_id: CaseId::new(),
                        bytes: 3,
                        origin: EvidenceOrigin {
                            channel_id: 1,
                            message_id: 2,
                            attachment_id: 3,
                        },
                    },
                    evidence_limits(),
                )
                .await
                .unwrap();
            store
                .settle_evidence_capture(
                    scope,
                    case,
                    id,
                    EvidenceCapture::Stored {
                        bytes: 3,
                        sha256: "a".repeat(64),
                    },
                )
                .await
                .unwrap();
        }
        let healthy = enroll(&f, 20, 100).await;
        f.tenant
            .record_selected_case(healthy, case_data(2))
            .await
            .unwrap();
        db::retire_guild_enrollment(&f.db, 10, 100).await.unwrap();
        db::retire_guild_enrollment(&f.db, 20, 100).await.unwrap();
        assert!(f.tenant.drive_erasure().await.is_err());
        // A fresh process may retry the blocked guild, but must then advance.
        let reopened = TenantRuntime::open(
            &f.db,
            &DbConfig {
                path: f.path.clone(),
                pool_size: 2,
                ..Default::default()
            },
            &GuildStoresConfig::default(),
            &EvidenceConfig {
                backend: "none".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(reopened.drive_erasure().await.is_err());
        assert!(reopened.drive_erasure().await.unwrap());
        assert!(!db::guild_erasure_queued(&f.db, 20).await.unwrap());
        assert!(guild_placement(&f.db, 20).await.unwrap().is_none());
        assert!(db::guild_erasure_queued(&f.db, 10).await.unwrap());
        let rejoined = db::enroll_guild(&f.db, 20, 101).await.unwrap().unwrap();
        assert!(reopened.activate(rejoined).await.unwrap().is_some());
        // Wrap to a newly queued lower ID, then retry the still-durable failure.
        let lower = db::enroll_guild(&f.db, 5, 100).await.unwrap().unwrap();
        reopened.activate(lower).await.unwrap();
        db::retire_guild_enrollment(&f.db, 5, 100).await.unwrap();
        assert!(reopened.drive_erasure().await.unwrap());
        assert!(guild_placement(&f.db, 5).await.unwrap().is_none());
        assert!(reopened.drive_erasure().await.is_err());
        assert!(db::guild_erasure_queued(&f.db, 10).await.unwrap());
    }
}

#[tokio::test]
async fn retirement_after_activation_admission_has_a_durable_obligation() {
    let f = Fixture::new();
    let old = db::enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    let store = f.tenant.store_for_guild(10).unwrap();
    let placement = admit_tenant_placement(&f.db, old.clone(), store.clone())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        admit_tenant_placement(&f.db, old.clone(), store.clone())
            .await
            .unwrap(),
        Some(placement.clone())
    );
    db::retire_guild_enrollment(&f.db, 10, 100).await.unwrap();
    let job = db::next_guild_erasure(&f.db).await.unwrap().unwrap();
    assert_eq!(job.enrollment, old);
    assert_eq!(job.placement, placement);
    assert!(
        admit_tenant_placement(&f.db, old, store)
            .await
            .unwrap()
            .is_none()
    );
    assert!(f.tenant.drive_erasure().await.unwrap());
    assert!(!db::guild_erasure_queued(&f.db, 10).await.unwrap());
    assert!(guild_placement(&f.db, 10).await.unwrap().is_none());
}

#[tokio::test]
async fn departed_core_writers_cannot_restore_or_change_replacement_data() {
    let f = Fixture::new();
    let old = enroll(&f, 10, 100).await;
    db::record_enrolled_ban(&f.db, Some(old.clone()), 99, Some(42), "private")
        .await
        .unwrap();
    db::retire_guild_enrollment(&f.db, 10, 100).await.unwrap();
    assert!(f.tenant.drive_erasure().await.unwrap());
    for enrollment in [Some(old.clone()), None] {
        assert!(
            db::record_enrolled_ban(&f.db, enrollment.clone(), 99, Some(42), "late")
                .await
                .is_err()
        );
        assert!(
            db::add_enrolled_warn(&f.db, enrollment.clone(), 99, 42, "late")
                .await
                .is_err()
        );
        assert!(
            db::insert_enrolled_event(
                &f.db,
                enrollment,
                "mod_action",
                Some(99),
                Some(42),
                &serde_json::json!({"reason":"late"})
            )
            .await
            .is_err()
        );
    }
    assert!(db::list_bans(&f.db, 10, 10).await.unwrap().is_empty());
    let current = enroll(&f, 10, 101).await;
    db::record_enrolled_ban(&f.db, Some(current.clone()), 99, Some(42), "new")
        .await
        .unwrap();
    assert!(
        db::mark_enrolled_unbanned(&f.db, Some(old.clone()), 99)
            .await
            .is_err()
    );
    let bans = db::list_enrolled_bans(&f.db, current.clone(), 10)
        .await
        .unwrap();
    assert_eq!(bans.len(), 1);
    assert!(bans[0].active);
    db::add_enrolled_warn(&f.db, Some(current.clone()), 99, 42, "current")
        .await
        .unwrap();
    assert!(
        db::clear_enrolled_warns(&f.db, Some(old), 99)
            .await
            .is_err()
    );
    assert_eq!(db::list_warns(&f.db, 10, 99).await.unwrap().len(), 1);
    db::insert_enrolled_event(
        &f.db,
        Some(current.clone()),
        "mod_action",
        Some(99),
        Some(42),
        &serde_json::json!({"reason":"current"}),
    )
    .await
    .unwrap();
    db::mark_enrolled_unbanned(&f.db, Some(current.clone()), 99)
        .await
        .unwrap();
    assert!(!db::list_enrolled_bans(&f.db, current, 10).await.unwrap()[0].active);
}

#[tokio::test]
async fn departure_without_placement_settles_directory_in_retirement() {
    let f = Fixture::new();
    let old = db::enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    db::patch_settings(&f.db, 10, Some(Some("old!".into())), None, None)
        .await
        .unwrap();
    db::add_enrolled_warn(&f.db, Some(old.clone()), 99, 42, "private")
        .await
        .unwrap();
    f.db.with_conn(|conn| { conn.execute_batch_bounded("CREATE TRIGGER reject_empty_cleanup BEFORE DELETE ON warns BEGIN SELECT RAISE(ABORT,'fixture'); END;", 64 * 1024 * 1024)?; Ok(()) }).await.unwrap();
    assert!(db::retire_guild_enrollment(&f.db, 10, 100).await.is_err());
    assert_eq!(
        db::guild_enrollment(&f.db, 10).await.unwrap(),
        Some(old.clone())
    );
    f.db.with_conn(|conn| {
        conn.execute_batch_bounded("DROP TRIGGER reject_empty_cleanup;", 64 * 1024 * 1024)?;
        Ok(())
    })
    .await
    .unwrap();
    db::retire_guild_enrollment(&f.db, 10, 100).await.unwrap();
    assert!(db::list_warns(&f.db, 10, 99).await.unwrap().is_empty());
    assert_ne!(db::get_settings(&f.db, 10).await.unwrap().prefix, "old!");
    assert!(f.tenant.activate(old).await.unwrap().is_none());
    assert!(!f.tenant.drive_erasure().await.unwrap());
    let reminders: i64 =
        f.db.with_conn(|conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM backup_cleanup_intents WHERE guild_id=10",
                (),
                |r| Ok(r.get(0)?),
            )
        })
        .await
        .unwrap();
    assert_eq!(reminders, 0);
}

#[tokio::test]
async fn replacement_join_preserves_displaced_cleanup_before_activation() {
    let f = Fixture::new();
    let old = enroll(&f, 10, 100).await;
    f.tenant
        .record_selected_case(old.clone(), case_data(99))
        .await
        .unwrap();
    let replacement = db::enroll_guild(&f.db, 10, 101).await.unwrap().unwrap();
    assert_eq!(
        db::next_guild_erasure(&f.db)
            .await
            .unwrap()
            .unwrap()
            .enrollment,
        old
    );
    db::retire_guild_enrollment(&f.db, 10, 101).await.unwrap();
    assert_eq!(
        db::next_guild_erasure(&f.db)
            .await
            .unwrap()
            .unwrap()
            .enrollment,
        old
    );
    let reopened = TenantRuntime::open(
        &f.db,
        &DbConfig {
            path: f.path.clone(),
            pool_size: 2,
            ..Default::default()
        },
        &Default::default(),
        &EvidenceConfig {
            backend: "none".into(),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(reopened.drive_erasure().await.unwrap());
    assert!(reopened.activate(replacement).await.unwrap().is_none());
    let newest = db::enroll_guild(&f.db, 10, 102).await.unwrap().unwrap();
    assert!(reopened.activate(newest).await.unwrap().is_some());
}

#[tokio::test]
async fn settings_revision_composes_with_log_edits() {
    let f = Fixture::new();
    let enrollment = enroll(&f, 10, 100).await;
    let (store, scope) = f.tenant.live(enrollment).await.unwrap();
    let initial = store.tenant_settings(scope.clone()).await.unwrap();
    let roles = store
        .set_case_delete_roles(scope.clone(), &initial.revision, vec![1])
        .await
        .unwrap();
    let logs = store
        .set_log_channel(scope.clone(), &roles, "member_ban", Some(123))
        .await
        .unwrap();
    let fetched = store.tenant_settings(scope.clone()).await.unwrap();
    assert_eq!(fetched.revision, logs);
    assert_eq!(fetched.case_delete_roles, vec![1]);
    assert!(
        store
            .set_case_delete_roles(scope.clone(), &roles, vec![2])
            .await
            .is_err()
    );
    let next = store
        .set_case_delete_roles(scope.clone(), &fetched.revision, vec![2])
        .await
        .unwrap();
    assert_eq!(
        store
            .set_case_delete_roles(scope.clone(), &next, vec![2])
            .await
            .unwrap(),
        next
    );
    assert!(
        store
            .set_log_channel(scope, &next, "member_ban", Some(124))
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn note_intent_retries_keep_one_entry_and_original_timestamp() {
    use crate::db::guild_data::AppendCaseHistory;
    let f = Fixture::new();
    let enrollment = enroll(&f, 10, 100).await;
    let (store, scope) = f.tenant.live(enrollment).await.unwrap();
    let case = CaseId::new();
    store
        .record_case(scope.clone(), case.clone(), case_data(99), case_limits())
        .await
        .unwrap();
    let id = CaseId::new();
    let append = || {
        store.append_case_note(
            scope.clone(),
            case.clone(),
            id.clone(),
            Some(42),
            "note".into(),
            history_limits(),
        )
    };
    let (a, b) = tokio::join!(append(), append());
    assert!(matches!(
        (a.unwrap(), b.unwrap()),
        (
            AppendCaseHistory::Created(_),
            AppendCaseHistory::Existing(_)
        ) | (
            AppendCaseHistory::Existing(_),
            AppendCaseHistory::Created(_)
        )
    ));
    let original = store
        .case_history_entry(scope.clone(), case.clone(), id.clone(), history_limits())
        .await
        .unwrap();
    assert!(matches!(
        append().await.unwrap(),
        AppendCaseHistory::Existing(_)
    ));
    assert_eq!(
        store
            .case_history_entry(scope.clone(), case.clone(), id.clone(), history_limits())
            .await
            .unwrap(),
        original
    );
    assert!(
        store
            .append_case_note(
                scope.clone(),
                case.clone(),
                id.clone(),
                Some(42),
                "changed".into(),
                history_limits()
            )
            .await
            .is_err()
    );
    assert!(
        store
            .append_case_note(
                scope.clone(),
                case.clone(),
                id,
                Some(43),
                "note".into(),
                history_limits()
            )
            .await
            .is_err()
    );
    store
        .append_case_note(
            scope.clone(),
            case.clone(),
            CaseId::new(),
            Some(42),
            "note".into(),
            history_limits(),
        )
        .await
        .unwrap();
    assert_eq!(
        store
            .case_history_ids(scope, case, 0, 32, history_limits())
            .await
            .unwrap()
            .len(),
        2
    );
}

#[cfg(unix)]
#[tokio::test]
async fn cancelled_capture_cleanup_uses_backend_settlement_and_survives_restart() {
    use crate::db::guild_data::{EvidenceOrigin, EvidenceRequest, EvidenceState};
    for backend in ["local", "none"] {
        let f = Fixture::with_stores(
            Default::default(),
            EvidenceConfig {
                backend: backend.into(),
                ..Default::default()
            },
        );
        let e = enroll(&f, 10, 100).await;
        let (store, scope) = f.tenant.live(e).await.unwrap();
        let case = CaseId::new();
        let id = CaseId::new();
        store
            .record_case(scope.clone(), case.clone(), case_data(99), case_limits())
            .await
            .unwrap();
        let storage_id =
            CaseId::try_from(db::evidence_storage_id(&f.db, "").await.unwrap()).unwrap();
        store
            .reserve_case_evidence(
                scope.clone(),
                case.clone(),
                id.clone(),
                EvidenceRequest {
                    storage_id,
                    bytes: 3,
                    origin: EvidenceOrigin {
                        channel_id: 1,
                        message_id: 2,
                        attachment_id: 3,
                    },
                },
                evidence_limits(),
            )
            .await
            .unwrap();
        store
            .remove_case(scope.clone(), case.clone())
            .await
            .unwrap();
        let cleanup = f.tenant.cleanup_owned_evidence(&store, &scope).await;
        let job = store
            .evidence_transfer_job(scope.clone(), case, id)
            .await
            .unwrap();
        if backend == "local" {
            cleanup.unwrap();
            assert_eq!(job.state, EvidenceState::Erased);
        } else {
            assert!(cleanup.is_err());
            assert_eq!(job.state, EvidenceState::Capturing);
        }
        db::retire_guild_enrollment(&f.db, 10, 100).await.unwrap();
        let reopened = TenantRuntime::open(
            &f.db,
            &DbConfig {
                path: f.path.clone(),
                pool_size: 2,
                ..Default::default()
            },
            &Default::default(),
            &EvidenceConfig {
                backend: backend.into(),
                ..Default::default()
            },
        )
        .unwrap();
        if backend == "local" {
            assert!(reopened.drive_erasure().await.unwrap());
            assert!(!db::guild_erasure_queued(&f.db, 10).await.unwrap());
        } else {
            assert!(reopened.drive_erasure().await.is_err());
            assert!(db::guild_erasure_queued(&f.db, 10).await.unwrap());
        }
    }
}

#[tokio::test]
async fn missing_owned_store_cannot_be_recreated_as_erasure_proof() {
    let f = Fixture::new();
    let e = enroll(&f, 10, 100).await;
    f.tenant
        .record_selected_case(e, case_data(99))
        .await
        .unwrap();
    db::retire_guild_enrollment(&f.db, 10, 100).await.unwrap();
    let guild = PathBuf::from(format!("{}.guild.db", f.path.display()));
    f.tenant.inner.handles.lock().await.map.clear();
    let saved = guild.with_extension("saved");
    std::fs::rename(&guild, &saved).unwrap();
    let cfg = DbConfig {
        path: f.path.clone(),
        pool_size: 2,
        ..Default::default()
    };
    let evidence = EvidenceConfig {
        backend: "none".into(),
        ..Default::default()
    };
    assert!(TenantRuntime::open(&f.db, &cfg, &Default::default(), &evidence).is_err());
    assert!(!guild.exists(), "missing database must stay missing");
    std::fs::File::create(&guild).unwrap();
    assert!(
        TenantRuntime::open(&f.db, &cfg, &Default::default(), &evidence).is_err(),
        "an empty replacement is not cleanup proof either"
    );
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", guild.display()));
    }

    assert!(db::guild_erasure_queued(&f.db, 10).await.unwrap());
    assert!(guild_placement(&f.db, 10).await.unwrap().is_some());
    std::fs::rename(&saved, &guild).unwrap();
    let reopened = TenantRuntime::open(&f.db, &cfg, &Default::default(), &evidence).unwrap();
    assert!(reopened.drive_erasure().await.unwrap());
    assert!(!db::guild_erasure_queued(&f.db, 10).await.unwrap());
}

#[cfg(unix)]
#[tokio::test]
async fn missing_owned_evidence_cannot_be_reopened_as_cleanup_proof() {
    use crate::db::guild_data::{EvidenceOrigin, EvidenceRequest, EvidenceState};
    use crate::evidence_transfer::EvidenceUpload;
    use std::io::Cursor;
    use std::os::unix::fs::DirBuilderExt;
    use std::path::Path;

    let f = Fixture::with_stores(
        Default::default(),
        EvidenceConfig {
            backend: "local".into(),
            ..Default::default()
        },
    );
    let e = enroll(&f, 10, 100).await;
    let (store, scope) = f.tenant.live(e.clone()).await.unwrap();
    let case = CaseId::new();
    let evidence_id = CaseId::new();
    store
        .record_case(scope.clone(), case.clone(), case_data(99), case_limits())
        .await
        .unwrap();
    let storage = CaseId::try_from(db::evidence_storage_id(&f.db, "").await.unwrap()).unwrap();
    let local = f.tenant.local_evidence().expect("local evidence backend");
    let upload = EvidenceUpload {
        target: crate::evidence_transfer::EvidenceTarget {
            scope: scope.clone(),
            case_id: case.clone(),
            evidence_id: evidence_id.clone(),
        },
        request: EvidenceRequest {
            storage_id: storage,
            bytes: 3,
            origin: EvidenceOrigin {
                channel_id: 1,
                message_id: 2,
                attachment_id: 3,
            },
        },
        limits: evidence_limits(),
    };
    assert_eq!(
        local
            .capture(store.clone(), upload, Cursor::new(b"abc".to_vec()))
            .await
            .unwrap(),
        EvidenceState::Available
    );
    let visible = store
        .available_case_evidence(scope.clone(), case.clone(), evidence_id.clone())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        local.read_available(&visible.job, &visible.sha256).unwrap(),
        b"abc"
    );
    let data_relative = Path::new(&visible.job.object_key).with_extension("data");

    let evidence_root = PathBuf::from(format!("{}.evidence", f.path.display()));
    let saved = evidence_root.with_extension("saved");
    f.tenant.inner.handles.lock().await.map.clear();
    std::fs::rename(&evidence_root, &saved).unwrap();

    let cfg = DbConfig {
        path: f.path.clone(),
        pool_size: 2,
        ..Default::default()
    };
    let evidence_cfg = EvidenceConfig {
        backend: "local".into(),
        ..Default::default()
    };
    assert!(
        TenantRuntime::open(&f.db, &cfg, &Default::default(), &evidence_cfg).is_err(),
        "missing owned evidence must fail closed"
    );

    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&evidence_root)
        .unwrap();
    assert!(
        TenantRuntime::open(&f.db, &cfg, &Default::default(), &evidence_cfg).is_err(),
        "an empty replacement is not cleanup proof"
    );
    std::fs::remove_dir_all(&evidence_root).unwrap();

    assert_eq!(std::fs::read(saved.join(data_relative)).unwrap(), b"abc");

    std::fs::rename(&saved, &evidence_root).unwrap();
    let reopened = TenantRuntime::open(&f.db, &cfg, &Default::default(), &evidence_cfg).unwrap();
    let (store, scope) = reopened.live(e).await.unwrap();
    store
        .remove_case(scope.clone(), case.clone())
        .await
        .unwrap();
    assert!(
        reopened
            .cleanup_owned_evidence(&store, &scope)
            .await
            .is_ok()
    );
    assert_eq!(
        store
            .evidence_transfer_job(scope, case, evidence_id)
            .await
            .unwrap()
            .state,
        EvidenceState::Erased
    );
}

#[tokio::test]
async fn live_tenant_writes_fail_closed_while_the_guild_is_fenced() {
    let f = Fixture::new();
    let enrollment = enroll(&f, 10, 100).await;
    f.tenant
        .record_selected_case(enrollment.clone(), case_data(1))
        .await
        .unwrap()
        .unwrap();
    let dest = crate::db::guild_stores::StoreId::new();
    crate::db::guild_stores::register_store(
        &f.db,
        dest.clone(),
        crate::db::guild_stores::StorePolicy::Dedicated { guild_id: 10 },
    )
    .await
    .unwrap();
    {
        use crate::db::SqlExecutor as _;
        let destination = dest;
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
    let live = f.tenant.live(enrollment.clone()).await;
    assert!(
        live.err()
            .and_then(|error| error
                .downcast::<crate::db::guild_stores::GuildWriteFenced>()
                .ok())
            .is_some()
    );
    assert!(
        f.tenant
            .record_selected_case(enrollment, case_data(2))
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn guild_store_writes_after_live_respect_move_fence() {
    let f = Fixture::new();
    let enrollment = enroll(&f, 10, 100).await;
    let (store, scope) = f.tenant.live(enrollment.clone()).await.unwrap();
    let dest = crate::db::guild_stores::StoreId::new();
    crate::db::guild_stores::register_store(
        &f.db,
        dest.clone(),
        crate::db::guild_stores::StorePolicy::Dedicated { guild_id: 10 },
    )
    .await
    .unwrap();
    {
        use crate::db::SqlExecutor as _;
        let destination = dest;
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
    let error = store
        .record_case(
            scope,
            crate::db::guild_data::CaseId::new(),
            case_data(3),
            case_limits(),
        )
        .await
        .unwrap_err();
    assert!(
        error
            .downcast_ref::<crate::db::guild_stores::GuildWriteFenced>()
            .is_some()
    );
}

#[tokio::test]
async fn activate_follows_persisted_catalog_over_initial_configuration() {
    let dedicated = std::env::temp_dir().join(format!(
        "jmodguard_tenant_{:032x}.dedicated.db",
        rand::random::<u128>()
    ));
    let f = Fixture::with_stores(
        GuildStoresConfig {
            max_handles: 4,
            stores: vec![GuildStoreConfig {
                dedicated_guild_id: 10,
                path: dedicated,
                ..GuildStoreConfig::default()
            }],
        },
        EvidenceConfig {
            backend: "none".into(),
            ..EvidenceConfig::default()
        },
    );
    let enrollment = enroll(&f, 10, 100).await;
    let dedicated_id = f.tenant.store_for_guild(10).unwrap();
    let shared_id = f.tenant.store_for_guild(11).unwrap();
    assert_ne!(dedicated_id, shared_id);
    let current = guild_placement(&f.db, 10).await.unwrap().unwrap();
    assert_eq!(current.store_id(), &dedicated_id);

    // Represent an existing catalog assignment that differs from initial config.
    let persisted_id = shared_id.clone();
    f.db.with_conn(move |conn| {
        conn.execute_bounded(
            "UPDATE guild_store_placements SET store_id=?1, revision=?2 WHERE guild_id=10",
            libsql::params![persisted_id.as_str(), format!("{:032x}", 9u128)],
            64 * 1024 * 1024,
        )?;
        Ok(())
    })
    .await
    .unwrap();

    let scope = f
        .tenant
        .activate(enrollment.clone())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(scope.placement().store_id(), &shared_id);
    assert_eq!(f.tenant.store_for_guild(10).unwrap(), dedicated_id);
    assert_eq!(
        guild_placement(&f.db, 10)
            .await
            .unwrap()
            .unwrap()
            .store_id(),
        &shared_id
    );
}

#[test]
fn plan_case_evidence_captures_matches_journal_admission() {
    let limits = evidence_limits();
    let ten = vec![1u64; 10];
    let plan = plan_case_evidence_captures(&ten, limits);
    assert_eq!(plan.admitted.len(), 8);
    assert_eq!(plan.skipped_item_limit, 2);
    assert_eq!(plan.skipped_invalid, 0);
    assert_eq!(plan.skipped_byte_limit, 0);

    let oversize = vec![limits.max_file_bytes + 1];
    let plan = plan_case_evidence_captures(&oversize, limits);
    assert!(plan.admitted.is_empty());
    assert_eq!(plan.skipped_invalid, 1);

    let file = limits.max_file_bytes;
    let four = vec![file, file, file, file];
    let plan = plan_case_evidence_captures(&four, limits);
    assert_eq!(plan.admitted.len(), 4);
    assert_eq!(plan.skipped_byte_limit, 0);

    let five = vec![file, file, file, file, file];
    let plan = plan_case_evidence_captures(&five, limits);
    assert_eq!(plan.admitted.len(), 4);
    assert_eq!(plan.skipped_byte_limit, 1);
}

#[test]
fn attachment_evidence_id_is_stable_and_origin_bound() {
    use crate::db::guild_data::EvidenceOrigin;
    let origin = EvidenceOrigin {
        channel_id: 1,
        message_id: 2,
        attachment_id: 3,
    };
    let first = attachment_evidence_id(&origin).unwrap();
    assert_eq!(first, attachment_evidence_id(&origin).unwrap());
    assert_ne!(
        first,
        attachment_evidence_id(&EvidenceOrigin {
            channel_id: 1,
            message_id: 2,
            attachment_id: 4,
        })
        .unwrap()
    );
    assert!(
        attachment_evidence_id(&EvidenceOrigin {
            channel_id: 0,
            message_id: 2,
            attachment_id: 3,
        })
        .is_err()
    );
}

#[tokio::test]
async fn none_backend_skips_attachment_capture() {
    use crate::db::guild_data::{EvidenceOrigin, RecordCase};
    let f = Fixture::new();
    let e = enroll(&f, 10, 100).await;
    let RecordCase::Created(case) = f
        .tenant
        .record_selected_case(e.clone(), case_data(99))
        .await
        .unwrap()
        .unwrap()
    else {
        panic!("expected a created case");
    };
    assert!(
        f.tenant
            .capture_selected_attachment(
                e,
                case,
                EvidenceOrigin {
                    channel_id: 1,
                    message_id: 2,
                    attachment_id: 3,
                },
                3,
                PathBuf::from("/missing-capture-source"),
            )
            .await
            .unwrap()
            .is_none()
    );
}

#[cfg(unix)]
#[tokio::test]
async fn selected_attachment_capture_stores_bytes_and_skips_retries() {
    use crate::db::guild_data::{EvidenceOrigin, EvidenceState, RecordCase};
    use std::io::Write;

    let f = Fixture::with_stores(
        Default::default(),
        EvidenceConfig {
            backend: "local".into(),
            ..Default::default()
        },
    );
    let e = enroll(&f, 10, 100).await;
    let RecordCase::Created(case) = f
        .tenant
        .record_selected_case(e.clone(), case_data(99))
        .await
        .unwrap()
        .unwrap()
    else {
        panic!("expected a created case");
    };
    let origin = EvidenceOrigin {
        channel_id: 1,
        message_id: 2,
        attachment_id: 3,
    };
    let evidence_id = attachment_evidence_id(&origin).unwrap();
    let path = std::env::temp_dir().join(format!(
        "jmodguard-attach-src-{:032x}",
        rand::random::<u128>()
    ));
    {
        let mut file = std::fs::File::create(&path).unwrap();
        file.write_all(b"abc").unwrap();
        file.sync_all().unwrap();
    }
    assert_eq!(
        f.tenant
            .capture_selected_attachment(e.clone(), case.clone(), origin.clone(), 3, path.clone())
            .await
            .unwrap(),
        Some(EvidenceState::Available)
    );
    let (available, bytes) = f
        .tenant
        .read_available_evidence(e.clone(), case.clone(), evidence_id.clone())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(bytes, b"abc");
    assert_eq!(available.origin, origin);
    assert_eq!(
        f.tenant
            .capture_selected_attachment(e.clone(), case.clone(), origin.clone(), 3, path.clone())
            .await
            .unwrap(),
        None
    );
    let (_, bytes) = f
        .tenant
        .read_available_evidence(e.clone(), case.clone(), evidence_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(bytes, b"abc");

    db::retire_guild_enrollment(&f.db, 10, 100).await.unwrap();
    f.tenant.schedule_erasure(e.clone()).await.unwrap();
    f.tenant.drive_erasure().await.unwrap();
    assert!(
        f.tenant
            .capture_selected_attachment(
                e,
                case,
                EvidenceOrigin {
                    channel_id: 4,
                    message_id: 5,
                    attachment_id: 6,
                },
                3,
                path.clone(),
            )
            .await
            .unwrap()
            .is_none()
    );
    let _ = std::fs::remove_file(&path);
}

#[cfg(unix)]
#[tokio::test]
async fn selected_attachment_capture_surfaces_discarded_reservation() {
    use crate::db::guild_data::{EvidenceCapture, EvidenceOrigin, EvidenceRequest, RecordCase};
    use std::io::Write;

    let f = Fixture::with_stores(
        Default::default(),
        EvidenceConfig {
            backend: "local".into(),
            ..Default::default()
        },
    );
    let e = enroll(&f, 10, 100).await;
    let RecordCase::Created(case) = f
        .tenant
        .record_selected_case(e.clone(), case_data(99))
        .await
        .unwrap()
        .unwrap()
    else {
        panic!("expected a created case");
    };
    let origin = EvidenceOrigin {
        channel_id: 1,
        message_id: 2,
        attachment_id: 3,
    };
    let evidence_id = attachment_evidence_id(&origin).unwrap();
    let (store, scope) = f.tenant.live(e.clone()).await.unwrap();
    let storage_id = CaseId::try_from(db::evidence_storage_id(&f.db, "").await.unwrap()).unwrap();
    store
        .reserve_case_evidence(
            scope.clone(),
            case.clone(),
            evidence_id.clone(),
            EvidenceRequest {
                storage_id,
                bytes: 3,
                origin: origin.clone(),
            },
            evidence_limits(),
        )
        .await
        .unwrap();
    store
        .settle_evidence_capture(
            scope.clone(),
            case.clone(),
            evidence_id.clone(),
            EvidenceCapture::Discarded,
        )
        .await
        .unwrap();
    let path = std::env::temp_dir().join(format!(
        "jmodguard-attach-discarded-{:032x}",
        rand::random::<u128>()
    ));
    {
        let mut file = std::fs::File::create(&path).unwrap();
        file.write_all(b"abc").unwrap();
        file.sync_all().unwrap();
    }
    let error = f
        .tenant
        .capture_selected_attachment(e, case, origin, 3, path.clone())
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("attachment evidence origin was discarded and cannot be recaptured")
    );
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn link_selected_source_binds_the_supplied_identity() {
    let f = Fixture::new();
    let enrollment = enroll(&f, 10, 100).await;
    let mut data = case_data(1);
    let operation = CaseId::new();
    data.source = CaseSource::Application {
        operation_id: operation.clone(),
    };
    data.action = CaseAction::Ban;
    let recorded = f
        .tenant
        .record_selected_case(enrollment.clone(), data)
        .await
        .unwrap()
        .unwrap();
    let case_id = match recorded {
        crate::db::guild_data::RecordCase::Created(id)
        | crate::db::guild_data::RecordCase::Existing(id) => id,
        crate::db::guild_data::RecordCase::Removed(_) => panic!("expected a live case"),
    };
    let linked = f
        .tenant
        .link_selected_source(
            enrollment.clone(),
            case_id.clone(),
            CaseSource::Application {
                operation_id: operation.clone(),
            },
            CaseSource::DiscordAudit { entry_id: 44 },
        )
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        linked,
        crate::db::guild_data::LinkCaseSource::Linked(_)
    ));
    let (store, scope) = f.tenant.live(enrollment).await.unwrap();
    let found = store
        .case_for_source(scope, CaseSource::DiscordAudit { entry_id: 44 })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(found.id, case_id);
    assert!(!found.removed);
}

#[tokio::test]
async fn case_control_rejects_replaced_enrollment() {
    let f = Fixture::new();
    let first = enroll(&f, 10, 100).await;
    let op = db::ControlOp::CleanupEvidence {
        scope: db::ScopeWire {
            global: false,
            guild_id: first.guild_id,
            enrollment_id: first.id.clone(),
            joined_at_ns: first.joined_at_ns,
        },
    };
    db::retire_guild_enrollment(&f.db, 10, 100).await.unwrap();
    f.tenant.schedule_erasure(first).await.unwrap();
    f.tenant.drive_erasure().await.unwrap();
    let next = enroll(&f, 10, 101).await;
    f.tenant
        .record_selected_case(next.clone(), case_data(3))
        .await
        .unwrap()
        .unwrap();
    let before = {
        let (store, scope) = f.tenant.live(next.clone()).await.unwrap();
        store.case_count(scope, case_limits()).await.unwrap()
    };
    assert!(before >= 1);
    let error = db::apply_control(&f.db, Some(&f.tenant), op, None)
        .await
        .unwrap_err();
    assert!(
        error.downcast_ref::<db::EnrollmentChanged>().is_some(),
        "{error:#}"
    );
    let (store, scope) = f.tenant.live(next).await.unwrap();
    assert_eq!(
        store.case_count(scope, case_limits()).await.unwrap(),
        before
    );
}

#[tokio::test]
async fn ban_reason_edits_are_added_to_the_linked_case_history() {
    use crate::db::guild_data::{CaseHistoryBody, CaseReasonCorrection};
    let f = Fixture::new();
    let enrollment = enroll(&f, 10, 100).await;
    let (store, scope) = f.tenant.live(enrollment.clone()).await.unwrap();
    let ban_case = |subject, source| CaseData {
        action: CaseAction::Ban,
        source,
        ..case_data(subject)
    };
    // A queued or bot ban: the row keeps the case's operation ID.
    let operation = CaseId::new();
    let queued = CaseId::new();
    let source = CaseSource::Application {
        operation_id: operation.clone(),
    };
    store
        .record_case(
            scope.clone(),
            queued.clone(),
            ban_case(99, source),
            case_limits(),
        )
        .await
        .unwrap();
    // A ban made in Discord: its ban event keeps the audit entry its case uses.
    let old_manual = CaseId::new();
    let manual = CaseId::new();
    for (id, entry_id) in [(old_manual.clone(), 554), (manual.clone(), 555)] {
        store
            .record_case(
                scope.clone(),
                id,
                ban_case(98, CaseSource::DiscordAudit { entry_id }),
                case_limits(),
            )
            .await
            .unwrap();
    }
    let op: String = operation.into();
    let (queued_ban, old_ban, manual_ban, unlinked_ban) = f
        .db
        .with_conn(move |conn| {
            let insert = |user: i64, operation_id: Option<String>, active: bool| -> anyhow::Result<i64> {
                conn.execute_bounded(
                    "INSERT INTO bans (guild_id,user_id,moderator_id,reason,created_at,active,operation_id)
                     VALUES (10,?1,42,'raid','2020-01-01T00:00:00+00:00',?2,?3)",
                    db::params![user, active, operation_id],
                    65_536,
                )?;
                conn.query_row("SELECT last_insert_rowid()", (), |row| Ok(row.get(0)?))
            };
            let queued = insert(99, Some(op), true)?;
            let old_manual = insert(98, None, false)?;
            let manual = insert(98, None, true)?;
            let command = insert(97, None, true)?;
            for (ban_id, audit_entry_id) in [(old_manual, "554"), (manual, "555")] {
                conn.execute_bounded(
                    "INSERT INTO events (guild_id,event_type,user_id,data,created_at)
                     VALUES (10,'member_ban',98,?1,'2020-01-01T00:00:00+00:00')",
                    db::params![serde_json::json!({"ban_id": ban_id, "audit_entry_id": audit_entry_id}).to_string()],
                    65_536,
                )?;
            }
            Ok((queued, old_manual, manual, command))
        })
        .await
        .unwrap();
    let wire = db::ScopeWire {
        global: false,
        guild_id: 10,
        enrollment_id: enrollment.id.clone(),
        joined_at_ns: enrollment.joined_at_ns,
    };
    let edit = |ban_id: i64, reason: &str| {
        db::apply_control(
            &f.db,
            Some(&f.tenant),
            db::ControlOp::EditBanReason {
                scope: wire.clone(),
                ban_id,
                actor_id: 43,
                reason: reason.into(),
            },
            None,
        )
    };
    let history = |case: CaseId| {
        let (store, scope) = (store.clone(), scope.clone());
        async move {
            let mut out = Vec::new();
            for entry in store
                .case_history_ids(scope.clone(), case.clone(), 0, 32, history_limits())
                .await
                .unwrap()
            {
                out.push(
                    store
                        .case_history_entry(scope.clone(), case.clone(), entry.id, history_limits())
                        .await
                        .unwrap()
                        .unwrap(),
                );
            }
            out
        }
    };

    edit(queued_ban, "raid account").await.unwrap();
    let entries = history(queued.clone()).await;
    assert_eq!(entries.len(), 1, "each edit is one case history entry");
    assert_eq!(entries[0].actor_id, Some(43), "who");
    assert!(entries[0].recorded_at_ms > 1, "when");
    let CaseHistoryBody::Correction {
        outcome,
        reason,
        explanation,
    } = &entries[0].body
    else {
        panic!("{entries:?}");
    };
    assert_eq!(*outcome, None);
    assert_eq!(
        *reason,
        Some(CaseReasonCorrection::Set("raid account".into())),
        "new reason"
    );
    assert!(
        explanation.contains("Previous reason: raid"),
        "{explanation}"
    );
    // A retry of the same edit records nothing new; a further edit is a new entry.
    assert!(matches!(
        edit(queued_ban, "raid account").await.unwrap(),
        db::ControlReply::Unchanged { .. }
    ));
    assert_eq!(history(queued.clone()).await.len(), 1);
    edit(queued_ban, "raid bot").await.unwrap();
    let entries = history(queued.clone()).await;
    assert_eq!(entries.len(), 2);
    assert!(matches!(
        &entries[1].body,
        CaseHistoryBody::Correction { explanation, .. } if explanation.contains("Previous reason: raid account")
    ));
    let (store_check, scope_check) = (store.clone(), scope.clone());
    let original = store_check
        .case(scope_check, queued.clone(), case_limits())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        original.reason.as_deref(),
        Some("test"),
        "the case keeps its original reason"
    );

    edit(manual_ban, "phishing").await.unwrap();
    assert_eq!(history(manual.clone()).await.len(), 1);
    assert!(history(old_manual.clone()).await.is_empty());
    edit(old_ban, "prior raid").await.unwrap();
    let old_history = history(old_manual.clone()).await;
    assert_eq!(old_history.len(), 1);
    assert!(matches!(
        &old_history[0].body,
        CaseHistoryBody::Correction { reason: Some(CaseReasonCorrection::Set(reason)), .. }
            if reason == "prior raid"
    ));
    assert_eq!(history(manual.clone()).await.len(), 1);

    // No stored link: only the audit event records the edit.
    edit(unlinked_ban, "spam").await.unwrap();
    assert_eq!(history(queued).await.len(), 2);
    assert_eq!(history(old_manual).await.len(), 1);
    assert_eq!(history(manual).await.len(), 1);
    let (count, edited_ban, reason) =
        f.db.with_conn(|conn| {
            conn.query_row(
                "SELECT COUNT(*), json_extract(data, '$.ban_id'), json_extract(data, '$.reason')
             FROM events WHERE guild_id=10 AND user_id=97 AND event_type='ban_reason_edit'",
                (),
                |row| {
                    Ok((
                        row.get::<i64>(0)?,
                        row.get::<i64>(1)?,
                        row.get::<String>(2)?,
                    ))
                },
            )
        })
        .await
        .unwrap();
    assert_eq!(
        (count, edited_ban, reason.as_str()),
        (1, unlinked_ban, "spam")
    );
}

#[tokio::test]
async fn ban_reason_history_recovers_each_committed_edit_after_an_intervening_edit() {
    use crate::db::guild_data::{CaseHistoryBody, CaseReasonCorrection};
    let f = Fixture::new();
    let enrollment = enroll(&f, 10, 100).await;
    let (store, scope) = f.tenant.live(enrollment.clone()).await.unwrap();
    let operation = CaseId::new();
    let case = CaseId::new();
    store
        .record_case(
            scope.clone(),
            case.clone(),
            CaseData {
                action: CaseAction::Ban,
                source: CaseSource::Application {
                    operation_id: operation.clone(),
                },
                ..case_data(99)
            },
            case_limits(),
        )
        .await
        .unwrap();
    let operation: String = operation.into();
    let ban_id =
        f.db.with_conn(move |conn| {
            conn.execute_bounded(
                "INSERT INTO bans(guild_id,user_id,reason,created_at,active,operation_id)
            VALUES(10,99,'original','2020-01-01T00:00:00+00:00',1,?1)",
                db::params![operation],
                65_536,
            )?;
            conn.query_row(
                "SELECT id FROM bans WHERE guild_id=10 AND user_id=99",
                (),
                |r| Ok(r.get::<i64>(0)?),
            )
        })
        .await
        .unwrap();
    let wire = db::ScopeWire {
        global: false,
        guild_id: enrollment.guild_id,
        enrollment_id: enrollment.id.clone(),
        joined_at_ns: enrollment.joined_at_ns,
    };
    let edit = |reason: &str, actor_id| {
        db::apply_control(
            &f.db,
            Some(&f.tenant),
            db::ControlOp::EditBanReason {
                scope: wire.clone(),
                ban_id,
                actor_id,
                reason: reason.into(),
            },
            None,
        )
    };
    // Real tenant SQL rejects only the append. The production core event still commits.
    let fault_db = libsql::Builder::new_local(&f.tenant.inner.credentials[0].options.path)
        .build()
        .await
        .unwrap();
    let fault = fault_db.connect().unwrap();
    fault
        .execute_batch(
            "CREATE TRIGGER fail_reason_history BEFORE INSERT ON guild_case_history
        BEGIN SELECT RAISE(ABORT,'injected history outage'); END",
        )
        .await
        .unwrap();
    assert!(
        edit("A", 43)
            .await
            .unwrap_err()
            .to_string()
            .contains("injected history outage")
    );
    let (event_id, actor, at): (i64, Option<i64>, String) = f.db.with_conn(|conn| conn.query_row(
        "SELECT id,actor_id,created_at FROM events WHERE guild_id=10 AND event_type='ban_reason_edit' ORDER BY id LIMIT 1",
        (), |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )).await.unwrap();
    fault
        .execute_batch("DROP TRIGGER fail_reason_history")
        .await
        .unwrap();
    edit("B", 44).await.unwrap();
    // The bot's maintenance owner recovers the exact event without replaying
    // the failed writer-link request or changing the current reason B.
    let mut cursor = 0;
    db::recover_pending_ban_reason_history(&f.db, &f.tenant, &mut cursor)
        .await
        .unwrap();
    let entry_id = CaseId::try_from(format!(
        "{:016x}{:016x}",
        0xba7e_ed17_0000_0001u64, event_id as u64
    ))
    .unwrap();
    let recovered = store
        .case_history_entry(scope.clone(), case.clone(), entry_id, history_limits())
        .await
        .unwrap()
        .expect("the original committed A event must reach linked case history despite B");
    assert_eq!(recovered.actor_id, actor);
    assert_eq!(
        recovered.recorded_at_ms,
        chrono::DateTime::parse_from_rfc3339(&at)
            .unwrap()
            .timestamp_millis()
    );
    assert!(
        matches!(recovered.body, CaseHistoryBody::Correction { reason: Some(CaseReasonCorrection::Set(ref reason)), ref explanation, .. }
        if reason == "A" && explanation.contains("Previous reason: original"))
    );
    let events: i64 =
        f.db.with_conn(|conn| {
            conn.query_row(
                "SELECT count(*) FROM events WHERE guild_id=10 AND event_type='ban_reason_edit'",
                (),
                |r| Ok(r.get(0)?),
            )
        })
        .await
        .unwrap();
    assert_eq!(events, 2, "history recovery creates no new edit");
    assert_eq!(
        db::list_bans(&f.db, 10, 10).await.unwrap()[0]
            .edited_reason
            .as_deref(),
        Some("B")
    );
    assert_eq!(
        store
            .case_history_ids(scope.clone(), case.clone(), 0, 32, history_limits())
            .await
            .unwrap()
            .len(),
        2
    );
    assert!(matches!(
        edit("B", 44).await.unwrap(),
        db::ControlReply::Unchanged { .. }
    ));
    cursor = 0; // A fresh process/replayed scan acknowledges no duplicate entry.
    db::recover_pending_ban_reason_history(&f.db, &f.tenant, &mut cursor)
        .await
        .unwrap();
    assert_eq!(
        store
            .case_history_ids(scope.clone(), case.clone(), 0, 32, history_limits())
            .await
            .unwrap()
            .len(),
        2
    );
    // The tenant append can commit while the core acknowledgment fails. The
    // still-owned event must replay its stable entry, then clear its marker.
    f.db.with_conn(|conn| {
        conn.execute_batch_bounded(
            "CREATE TRIGGER fail_history_ack BEFORE UPDATE ON events
            WHEN OLD.event_type='ban_reason_edit' AND json_type(OLD.data,'$.case_history')='object'
              AND json_type(NEW.data,'$.case_history') IS NULL
            BEGIN SELECT RAISE(ABORT,'injected history acknowledgment outage'); END",
            65_536,
        )?;
        Ok(())
    })
    .await
    .unwrap();
    assert!(
        edit("C", 45)
            .await
            .unwrap_err()
            .to_string()
            .contains("injected history acknowledgment outage")
    );
    let pending: i64 = f.db.with_conn(|conn| conn.query_row(
        "SELECT count(*) FROM events WHERE event_type='ban_reason_edit' AND json_type(data,'$.case_history')='object'",
        (), |r| Ok(r.get(0)?),
    )).await.unwrap();
    assert_eq!(
        pending, 1,
        "the appended C event remains owned until acknowledgment"
    );
    f.db.with_conn(|conn| {
        conn.execute_batch_bounded("DROP TRIGGER fail_history_ack", 65_536)?;
        Ok(())
    })
    .await
    .unwrap();
    cursor = 0;
    db::recover_pending_ban_reason_history(&f.db, &f.tenant, &mut cursor)
        .await
        .unwrap();
    assert_eq!(
        store
            .case_history_ids(scope, case, 0, 32, history_limits())
            .await
            .unwrap()
            .len(),
        3,
        "acknowledgment recovery must not duplicate the already committed C history"
    );
    let (events, pending): (i64, i64) = f.db.with_conn(|conn| conn.query_row(
        "SELECT count(*),sum(CASE WHEN json_type(data,'$.case_history')='object' THEN 1 ELSE 0 END) FROM events WHERE event_type='ban_reason_edit'",
        (), |r| Ok((r.get(0)?,r.get(1)?)),
    )).await.unwrap();
    assert_eq!((events, pending), (3, 0));
    assert_eq!(
        db::list_bans(&f.db, 10, 10).await.unwrap()[0]
            .edited_reason
            .as_deref(),
        Some("C")
    );
}

#[cfg(unix)]
#[tokio::test]
async fn read_only_evidence_retries_until_storage_id_appears() {
    set_evidence_retry_cap_for_test(20);
    struct RestoreCap;
    impl Drop for RestoreCap {
        fn drop(&mut self) {
            set_evidence_retry_cap_for_test(60_000);
        }
    }
    let _restore_cap = RestoreCap;
    let path = std::env::temp_dir().join(format!(
        "jmodguard_evidence_retry_{:032x}.db",
        rand::random::<u128>()
    ));
    let writer = Db::open(&path, 2).unwrap();
    let db_cfg = DbConfig {
        path: path.clone(),
        pool_size: 2,
        ..DbConfig::default()
    };
    let prepared = TenantRuntime::open(
        &writer,
        &db_cfg,
        &GuildStoresConfig::default(),
        &EvidenceConfig {
            backend: "none".into(),
            ..EvidenceConfig::default()
        },
    )
    .unwrap();
    drop(prepared);
    let read_opts = crate::db::DbOpenOptions {
        path: path.clone(),
        url: String::new(),
        token: String::new(),
        pool_size: 2,
        migrate: false,
        read_only: true,
        default_prefix: "!".into(),
        retention_days: 7,
    };
    let reader = Db::open_with(read_opts).unwrap();
    assert!(reader.is_read_only());
    let reader_tenant = TenantRuntime::open(
        &reader,
        &db_cfg,
        &GuildStoresConfig::default(),
        &EvidenceConfig {
            backend: "local".into(),
            ..EvidenceConfig::default()
        },
    )
    .unwrap();
    assert!(
        !reader_tenant.evidence_enabled(),
        "evidence stays closed until the storage id exists"
    );
    let id = CaseId::try_from(db::evidence_storage_id(&writer, "").await.unwrap()).unwrap();
    let mut root = path.as_os_str().to_owned();
    root.push(".evidence");
    crate::evidence_transfer::LocalEvidenceStore::initialize(PathBuf::from(root), id, 65536)
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let mut retry = tokio::time::interval(evidence_retry_cap());
        retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            retry.tick().await;
            if reader_tenant.evidence_enabled() {
                break;
            }
        }
    })
    .await
    .expect("the reader must open evidence once the writer initializes it");
    drop(reader_tenant);
    drop(reader);
    drop(writer);
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
    remove_sidecars(&path);
}

// Stall a real libSQL request and observe the client closing the socket when
// the caller cancels the open. A blocking open gets the fallback HTTP error.
#[tokio::test]
async fn cold_store_open_yields_to_deadline_and_cancels_remote_probe() {
    use std::io::{Read, Write};
    use std::time::Duration;

    let f = Fixture::new();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let (request, received) = tokio::sync::oneshot::channel();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        let mut buffer = [0; 8192];
        assert_ne!(stream.read(&mut buffer).unwrap(), 0);
        request.send(()).unwrap();
        loop {
            match stream.read(&mut buffer) {
                Ok(0) => return true,
                Ok(_) => continue,
                Err(_) => {
                    let _ = stream.write_all(
                        b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                    return false;
                }
            }
        }
    });
    let resolved = ResolvedStore {
        registration: StoreRegistration::from_parts(StoreId::new(), StorePolicy::Shared),
        options: GuildStoreOptions {
            path: PathBuf::new(),
            url: format!("http://{address}"),
            token: "read-only-fixture".into(),
            pool_size: 2,
            read_only: true,
        },
    };
    let probe = Arc::new(db::StartupProbe::default());
    let _probe = db::enter_startup_probe(Some(probe.clone()));
    let exchange = async {
        let mut open = Box::pin(open_runtime_store(&f.db, &resolved, StoreOpen::Runtime));
        tokio::select! {
            _ = &mut open => panic!("cold open returned before cancellation"),
            started = received => started.expect("the real registration request reached the server"),
        }
        // Start the deadline only once cancellation has real remote work to abandon.
        let result = tokio::time::timeout(Duration::from_millis(100), open).await;
        assert!(result.is_err(), "cold open bypassed the caller deadline");
    };
    tokio::time::timeout(Duration::from_millis(500), exchange)
        .await
        .expect("the cold open failed to yield within the caller's outer bound");
    assert!(probe.queries() > 0, "cold-open work must remain observable");
    assert!(
        tokio::task::spawn_blocking(move || server.join().unwrap())
            .await
            .unwrap(),
        "abandoned cold-open HTTP work continued"
    );
}

#[tokio::test]
async fn startup_caches_guild_handle_activate_releases_lock_and_live_uses_one_core_snapshot() {
    let core_probe = Arc::new(db::StartupProbe::default());
    let path = std::env::temp_dir().join(format!(
        "jmodguard_tenant_{:032x}.db",
        rand::random::<u128>()
    ));
    let db = {
        let _guard = db::enter_startup_probe(Some(core_probe.clone()));
        Db::open(&path, 2).unwrap()
    };
    let db_cfg = DbConfig {
        path: path.clone(),
        pool_size: 2,
        ..DbConfig::default()
    };
    let guild_probe = Arc::new(db::StartupProbe::default());
    let tenant = {
        let _guard = db::enter_startup_probe(Some(guild_probe.clone()));
        TenantRuntime::open(
            &db,
            &db_cfg,
            &GuildStoresConfig::default(),
            &EvidenceConfig {
                backend: "none".into(),
                ..EvidenceConfig::default()
            },
        )
        .unwrap()
    };
    let f = Fixture {
        db,
        path,
        tenant,
        extra_stores: Vec::new(),
    };
    assert_eq!(
        f.tenant.cached_handle_count().await,
        1,
        "startup should retain the already-opened shared guild store handle"
    );
    let enrollment = enroll(&f, 77, 100).await;
    assert!(
        f.tenant.inner.locks.lock().is_empty(),
        "activate must release idle per-guild lock entries"
    );
    let core_before = core_probe.transactions();
    let guild_before = guild_probe.transactions();
    let (_store, _scope) = f.tenant.live(enrollment).await.unwrap();
    assert_eq!(
        core_probe.transactions() - core_before,
        1,
        "TenantRuntime::live must check write fence and placement in one core snapshot transaction"
    );
    assert_eq!(
        guild_probe.transactions() - guild_before,
        1,
        "TenantRuntime::live must reuse the startup-cached guild handle for one membership check"
    );
}

#[test]
fn rejected_foreign_local_guild_store_keeps_rollback_journal_mode() {
    let dir = std::env::temp_dir().join(format!(
        "jmodguard_foreign_journal_{:032x}",
        rand::random::<u128>()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let foreign = dir.join("foreign.db");
    let runtime = crate::db_compat::DbRuntime::new().unwrap();
    let database = Arc::new(
        runtime
            .block_on(libsql::Builder::new_local(&foreign).build())
            .unwrap(),
    );
    let conn = crate::db_compat::Connection::from_database(Arc::clone(&database), runtime.clone())
        .unwrap();
    conn.execute_batch("PRAGMA journal_mode=DELETE;").unwrap();
    conn.execute_batch_bounded("CREATE TABLE unrelated(x INTEGER);", 1024 * 1024)
        .unwrap();
    drop(conn);
    drop(database);
    drop(runtime);

    let registration = StoreRegistration::from_parts(
        StoreId::parse("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa").unwrap(),
        StorePolicy::Shared,
    );
    let err = GuildDataStore::open_checked(
        GuildStoreOptions {
            path: foreign.clone(),
            url: String::new(),
            token: String::new(),
            pool_size: 2,
            read_only: false,
        },
        registration,
        true,
        || Ok(()),
    )
    .err()
    .expect("foreign SQLite file must be rejected");
    assert!(
        err.to_string().contains("not a jModGuard guild store"),
        "unexpected error: {err:#}"
    );

    let runtime = crate::db_compat::DbRuntime::new().unwrap();
    let database = Arc::new(
        runtime
            .block_on(libsql::Builder::new_local(&foreign).build())
            .unwrap(),
    );
    let conn = crate::db_compat::Connection::from_database(Arc::clone(&database), runtime.clone())
        .unwrap();
    let mode: String = conn
        .query_row("SELECT journal_mode FROM pragma_journal_mode", (), |r| {
            Ok(r.get(0)?)
        })
        .unwrap();
    assert_eq!(
        mode.to_ascii_lowercase(),
        "delete",
        "rejected foreign database must not be switched to WAL"
    );
    drop(conn);
    drop(database);
    drop(runtime);
    let _ = std::fs::remove_dir_all(&dir);
}

mod user_erasure {
    use super::*;
    use crate::db::guild_data::{
        DeletionOrigin, DeletionState, DeletionStep, EvidenceCapture, EvidenceOrigin,
        EvidenceRequest, VerificationMethod,
    };

    const SUBJECT: i64 = 4_242_424_242;
    const MODERATOR: i64 = 555_000_222;

    async fn confirm(f: &Fixture, enrollment: &crate::db::GuildEnrollment) -> CaseId {
        let (store, scope) = f.tenant.live(enrollment.clone()).await.unwrap();
        let id = CaseId::new();
        store
            .create_deletion_request(
                scope.clone(),
                DeletionOrigin::Guild,
                id.clone(),
                SUBJECT,
                MODERATOR,
                1,
            )
            .await
            .unwrap();
        for step in [
            DeletionStep::Verify(VerificationMethod::DiscordDm),
            DeletionStep::Confirm,
        ] {
            f.tenant
                .step_deletion_request(
                    enrollment.clone(),
                    crate::tenant::DeletionStepInput {
                        origin: DeletionOrigin::Guild,
                        id: id.clone(),
                        step,
                        actor: MODERATOR,
                        now_ms: 1,
                        expect_subject: None,
                    },
                )
                .await
                .unwrap();
        }
        assert_eq!(
            db::pending_user_erasures(&f.db).await.unwrap().len(),
            1,
            "confirmation marks the guild"
        );
        id
    }

    async fn state(
        f: &Fixture,
        enrollment: &crate::db::GuildEnrollment,
        id: &CaseId,
    ) -> crate::db::guild_data::DeletionRequest {
        let (store, scope) = f.tenant.live(enrollment.clone()).await.unwrap();
        store
            .deletion_request(scope, DeletionOrigin::Guild, id.clone(), 1)
            .await
            .unwrap()
            .unwrap()
    }

    async fn core_count(f: &Fixture, sql: &str) -> i64 {
        let sql = sql.to_owned();
        f.db.with_conn(move |conn| conn.query_row(&sql, (), |r| Ok(r.get(0)?)))
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn confirmed_request_erases_one_guild_and_its_core_mirrors_only() {
        let f = Fixture::new();
        let ours = enroll(&f, 10, 100).await;
        let theirs = enroll(&f, 11, 100).await;
        for enrollment in [&ours, &theirs] {
            f.tenant
                .record_selected_case(enrollment.clone(), case_data(SUBJECT))
                .await
                .unwrap();
        }
        f.db.with_conn(|conn| {
            conn.execute_batch_bounded(
                &format!(
                    "INSERT INTO warns(guild_id,user_id,moderator_id,reason,created_at) VALUES(10,{SUBJECT},{MODERATOR},'w','now'),(11,{SUBJECT},{MODERATOR},'w','now'),(10,77,{SUBJECT},'by requester','now');
                     INSERT INTO bans(guild_id,user_id,moderator_id,reason,created_at,active,user_name) VALUES(10,{SUBJECT},{MODERATOR},'old','now',0,'requester');
                     INSERT INTO bans(guild_id,user_id,moderator_id,reason,created_at,active,user_name,expires_at) VALUES(10,{SUBJECT},{MODERATOR},'temp','now',1,'requester',4102444800);
                     INSERT INTO bans(guild_id,user_id,moderator_id,reason,created_at,active) VALUES(10,77,{MODERATOR},'alt of <@{SUBJECT}>','now',1);
                     INSERT INTO warns(guild_id,user_id,moderator_id,reason,created_at) VALUES(10,78,{MODERATOR},'reported by {SUBJECT}','now');
                     INSERT INTO events(guild_id,event_type,user_id,actor_id,data,created_at) VALUES(10,'warn',{SUBJECT},{MODERATOR},'{{}}','now'),(10,'warn',77,{SUBJECT},'{{}}','now'),(10,'note',77,{MODERATOR},'{{\"target\":\"{SUBJECT}\"}}','now'),(10,'ban_reason_edit',77,{MODERATOR},'{{\"ban_id\":1,\"previous_reason\":null,\"reason\":\"alt of {SUBJECT}\"}}','now'),(10,'ban_reason_edit',78,{MODERATOR},'{{\"ban_id\":2,\"previous_reason\":null,\"reason\":\"alt of 1{SUBJECT}0\"}}','now');"
                ),
                8 * 1024 * 1024,
            )
        })
        .await
        .unwrap();
        let id = confirm(&f, &ours).await;
        let forgotten = parking_lot::Mutex::new(Vec::new());
        let forget = |guild: i64, subject: i64| forgotten.lock().push((guild, subject));
        f.tenant.drive_user_erasures(&forget).await.unwrap();

        let done = state(&f, &ours, &id).await;
        assert_eq!(done.state, DeletionState::Complete, "{done:?}");
        assert_eq!(done.subject_id, None);
        assert_eq!(done.result.cases_redacted, 1);
        assert_eq!(done.result.retained_active_bans, 1);
        assert_eq!(*forgotten.lock(), vec![(10, SUBJECT)]);
        assert!(db::pending_user_erasures(&f.db).await.unwrap().is_empty());

        let (store, scope) = f.tenant.live(ours.clone()).await.unwrap();
        let ids = store
            .case_ids(scope.clone(), None, 10, case_limits())
            .await
            .unwrap();
        let case = store
            .case(scope, ids[0].clone(), case_limits())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(case.subject_id, 0);
        // Another server's data for the same account is untouched.
        let (store, scope) = f.tenant.live(theirs.clone()).await.unwrap();
        let ids = store
            .case_ids(scope.clone(), None, 10, case_limits())
            .await
            .unwrap();
        let case = store
            .case(scope, ids[0].clone(), case_limits())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(case.subject_id, SUBJECT);
        for (sql, expected) in [
            (
                format!("SELECT COUNT(*) FROM warns WHERE guild_id=10 AND user_id={SUBJECT}"),
                0,
            ),
            (
                format!("SELECT COUNT(*) FROM warns WHERE guild_id=11 AND user_id={SUBJECT}"),
                1,
            ),
            (
                "SELECT COUNT(*) FROM warns WHERE guild_id=10 AND user_id=77 AND moderator_id=0"
                    .to_owned(),
                1,
            ),
            (
                format!("SELECT COUNT(*) FROM bans WHERE guild_id=10 AND user_id={SUBJECT}"),
                1,
            ),
            (
                format!(
                    "SELECT COUNT(*) FROM bans WHERE guild_id=10 AND user_id={SUBJECT} AND active=1 AND user_name IS NULL AND reason IS NULL"
                ),
                1,
            ),
            (
                "SELECT COUNT(*) FROM bans WHERE guild_id=10 AND user_id=77 AND reason='alt of [removed]'".to_owned(),
                1,
            ),
            (
                "SELECT COUNT(*) FROM warns WHERE guild_id=10 AND user_id=78 AND reason='reported by [removed]'".to_owned(),
                1,
            ),
            (
                format!(
                    "SELECT COUNT(*) FROM events WHERE guild_id=10 AND (user_id={SUBJECT} OR actor_id={SUBJECT} OR (instr(data,'{SUBJECT}')>0 AND instr(data,'1{SUBJECT}0')=0))"
                ),
                0,
            ),
            (
                // Other members' entries stay, with the ID replaced, and a longer
                // ID that only contains the digits is someone else.
                "SELECT COUNT(*) FROM events WHERE guild_id=10".to_owned(),
                4,
            ),
            (
                "SELECT COUNT(*) FROM events WHERE guild_id=10 AND user_id=77 AND json_extract(data,'$.reason')='alt of [removed]'".to_owned(),
                1,
            ),
            (
                "SELECT COUNT(*) FROM events WHERE guild_id=10 AND user_id=77 AND json_extract(data,'$.target')='[removed]'".to_owned(),
                1,
            ),
        ] {
            assert_eq!(core_count(&f, &sql).await, expected, "{sql}");
        }
    }

    #[tokio::test]
    async fn pending_evidence_cleanup_needs_attention_and_a_retry_finishes() {
        let f = Fixture::new();
        let ours = enroll(&f, 10, 100).await;
        let (store, scope) = f.tenant.live(ours.clone()).await.unwrap();
        let case = CaseId::new();
        store
            .record_case(
                scope.clone(),
                case.clone(),
                case_data(SUBJECT),
                case_limits(),
            )
            .await
            .unwrap();
        let evidence = CaseId::new();
        store
            .reserve_case_evidence(
                scope.clone(),
                case.clone(),
                evidence.clone(),
                EvidenceRequest {
                    storage_id: CaseId::new(),
                    bytes: 3,
                    origin: EvidenceOrigin {
                        channel_id: 1,
                        message_id: 2,
                        attachment_id: 3,
                    },
                },
                evidence_limits(),
            )
            .await
            .unwrap();
        store
            .settle_evidence_capture(
                scope.clone(),
                case.clone(),
                evidence.clone(),
                EvidenceCapture::Stored {
                    bytes: 3,
                    sha256: "a".repeat(64),
                },
            )
            .await
            .unwrap();
        // A ban whose scheduled unban was already claimed (deadline consumed, still
        // active) keeps the row the unban dispatch rechecks.
        f.db.with_conn(|conn| {
            conn.execute_batch_bounded(
                &format!(
                    "INSERT INTO bans(guild_id,user_id,moderator_id,created_at,active,expires_at) VALUES(10,{SUBJECT},{MODERATOR},'now',1,NULL)"
                ),
                1024 * 1024,
            )
        })
        .await
        .unwrap();
        let id = confirm(&f, &ours).await;
        // The fixture has no evidence backend, so the stored file cannot be deleted yet.
        f.tenant.drive_user_erasures(&|_, _| {}).await.unwrap();
        let stopped = state(&f, &ours, &id).await;
        assert_eq!(stopped.state, DeletionState::Attention);
        assert_eq!(
            stopped.attention.as_deref(),
            Some("evidence_cleanup_pending")
        );
        assert_eq!(stopped.subject_id, Some(SUBJECT));
        assert_eq!(stopped.result.cases_redacted, 1);

        // The operator restores cleanup; the handler retries and the request completes.
        assert!(
            store
                .confirm_evidence_deleted(scope.clone(), case.clone(), evidence)
                .await
                .unwrap()
        );
        assert!(db::pending_user_erasures(&f.db).await.unwrap().is_empty());
        f.tenant
            .step_deletion_request(
                ours.clone(),
                crate::tenant::DeletionStepInput {
                    origin: DeletionOrigin::Guild,
                    id: id.clone(),
                    step: DeletionStep::Retry,
                    actor: MODERATOR,
                    now_ms: 2,
                    expect_subject: None,
                },
            )
            .await
            .unwrap();
        f.tenant.drive_user_erasures(&|_, _| {}).await.unwrap();
        let done = state(&f, &ours, &id).await;
        assert_eq!(done.state, DeletionState::Complete);
        assert_eq!(done.attempts, 1, "a retry restarts the attempt count");
        assert_eq!(
            done.result.cases_redacted, 1,
            "the retry does not count redactions twice"
        );
        assert_eq!(done.result.retained_active_bans, 1);
        assert_eq!(
            core_count(
                &f,
                &format!(
                    "SELECT COUNT(*) FROM bans WHERE guild_id=10 AND user_id={SUBJECT} AND active=1"
                )
            )
            .await,
            1
        );
    }

    #[tokio::test]
    async fn expired_requests_are_pruned_in_a_guild_with_no_new_requests() {
        let f = Fixture::new();
        let ours = enroll(&f, 10, 100).await;
        let (store, scope) = f.tenant.live(ours.clone()).await.unwrap();
        // Recorded long ago and never confirmed.
        store
            .create_deletion_request(
                scope.clone(),
                DeletionOrigin::Guild,
                CaseId::new(),
                SUBJECT,
                MODERATOR,
                1,
            )
            .await
            .unwrap();
        assert!(
            f.tenant
                .prune_user_erasure_requests(None)
                .await
                .unwrap()
                .is_empty()
        );
        let left = store
            .deletion_requests(scope, DeletionOrigin::Guild, 0)
            .await
            .unwrap();
        assert!(
            left.is_empty(),
            "the expired row and its Discord ID are gone"
        );
    }

    #[tokio::test]
    async fn a_step_expecting_another_account_is_refused_under_the_lock() {
        let f = Fixture::new();
        let enrollment = enroll(&f, 10, 100).await;
        let (store, scope) = f.tenant.live(enrollment.clone()).await.unwrap();
        let id = CaseId::new();
        store
            .create_deletion_request(
                scope,
                DeletionOrigin::Operator,
                id.clone(),
                SUBJECT,
                MODERATOR,
                1,
            )
            .await
            .unwrap();
        f.tenant
            .step_deletion_request(
                enrollment.clone(),
                crate::tenant::DeletionStepInput {
                    origin: DeletionOrigin::Operator,
                    id: id.clone(),
                    step: DeletionStep::Verify(VerificationMethod::DiscordDm),
                    actor: MODERATOR,
                    now_ms: 1,
                    expect_subject: Some(SUBJECT),
                },
            )
            .await
            .unwrap();
        let refused = f
            .tenant
            .step_deletion_request(
                enrollment.clone(),
                crate::tenant::DeletionStepInput {
                    origin: DeletionOrigin::Operator,
                    id: id.clone(),
                    step: DeletionStep::Confirm,
                    actor: MODERATOR,
                    now_ms: 1,
                    expect_subject: Some(SUBJECT + 1),
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(
            refused.downcast_ref(),
            Some(crate::db::guild_data::DeletionError::Conflict)
        ));
        assert!(
            db::pending_user_erasures(&f.db).await.unwrap().is_empty(),
            "nothing is queued for another account"
        );
        let queued = f
            .tenant
            .step_deletion_request(
                enrollment,
                crate::tenant::DeletionStepInput {
                    origin: DeletionOrigin::Operator,
                    id,
                    step: DeletionStep::Confirm,
                    actor: MODERATOR,
                    now_ms: 1,
                    expect_subject: Some(SUBJECT),
                },
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(queued.state, crate::db::guild_data::DeletionState::Queued);
    }

    #[tokio::test]
    async fn one_failing_guild_does_not_stop_retention_in_the_others() {
        let f = Fixture::new();
        let mut scopes = Vec::new();
        for guild in [61, 62] {
            let enrollment = enroll(&f, guild, 100).await;
            let (store, scope) = f.tenant.live(enrollment).await.unwrap();
            store
                .create_deletion_request(
                    scope.clone(),
                    DeletionOrigin::Guild,
                    CaseId::new(),
                    SUBJECT,
                    MODERATOR,
                    1,
                )
                .await
                .unwrap();
            scopes.push((store, scope));
        }
        // Guild 61 is swept first; its store reports a primary outage after
        // the membership check succeeds.
        super::super::user_erasure::PRUNE_OUTAGE_GUILD
            .store(61, std::sync::atomic::Ordering::Relaxed);
        // Guild 61 exposes whether the retry sweep visited it. Check both small
        // and large retry lists, including duplicates and unrelated guilds.
        let mut retries = Vec::new();
        for size in [1, 64] {
            let mut guilds = vec![999; size];
            retries.push(f.tenant.prune_user_erasure_requests(Some(&guilds)).await);
            guilds[size - 1] = 61;
            retries.push(f.tenant.prune_user_erasure_requests(Some(&guilds)).await);
        }
        let (store, scope) = &scopes[1];
        let before_full_sweep = store
            .deletion_requests(scope.clone(), DeletionOrigin::Guild, 0)
            .await;
        let failed = f.tenant.prune_user_erasure_requests(None).await;
        super::super::user_erasure::PRUNE_OUTAGE_GUILD
            .store(0, std::sync::atomic::Ordering::Relaxed);
        for (result, expected) in retries.into_iter().zip([&[][..], &[61], &[], &[61]]) {
            assert_eq!(result.unwrap(), expected);
        }
        assert_eq!(
            before_full_sweep.unwrap().len(),
            1,
            "the retry lists excluded guild 62"
        );
        assert_eq!(failed.unwrap(), [61]);
        let left = store
            .deletion_requests(scope.clone(), DeletionOrigin::Guild, 0)
            .await
            .unwrap();
        assert!(left.is_empty(), "the later guild is still swept");
    }

    #[tokio::test]
    async fn an_audit_row_naming_the_requester_twice_counts_once() {
        let f = Fixture::new();
        let ours = enroll(&f, 10, 100).await;
        // The requester acted on another member and is named in the stored data.
        f.db.with_conn(|conn| {
            conn.execute_batch_bounded(
                &format!(
                    "INSERT INTO events(guild_id,event_type,user_id,actor_id,data,created_at) VALUES(10,'note',79,{SUBJECT},'{{\"by\":\"{SUBJECT}\"}}','now')"
                ),
                1024 * 1024,
            )
        })
        .await
        .unwrap();
        let id = confirm(&f, &ours).await;
        f.tenant.drive_user_erasures(&|_, _| {}).await.unwrap();
        let done = state(&f, &ours, &id).await;
        assert_eq!(done.state, DeletionState::Complete);
        assert_eq!(done.result.core_records, 1);
        assert_eq!(
            core_count(&f, "SELECT COUNT(*) FROM events WHERE actor_id IS NULL AND json_extract(data,'$.by')='[removed]'").await,
            1
        );
    }
}

async fn put_core_lease(db: &Db, value: String) {
    db.with_conn(move |conn| {
        conn.set_expected_lease_owner(None);
        let mut tx = conn.transaction_primary_write()?;
        tx.ensure_mutation_receipt()?;
        tx.execute_bounded(
            "INSERT INTO meta (key, value) VALUES ('active_bot_lease', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            crate::db::params![value],
            4096,
        )?;
        tx.commit()
    })
    .await
    .unwrap();
}

/// Conformance with tests/models/worker-lease-failover.smt2 item 8: the real
/// deferred epoch retry of a displaced generation stops at the replacement's
/// newer epoch and leaves it in place. The old owner's core row is put back
/// first, so only the epoch refuses the retry.
#[tokio::test(start_paused = true)]
async fn smt_worker_lease_failover_deferred_epoch_retry_cannot_lower_the_epoch() {
    let f = Fixture::new();
    let refuse = || std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let old_owner = "a".repeat(32);
    let old_at = 1_900_000_000_000;
    assert!(
        db::claim_active_bot(&f.db, &old_owner, old_at, refuse())
            .await
            .unwrap()
    );
    assert_eq!(f.db.leased_generation(), Some(1));
    f.tenant.raise_held_writer_epoch().await.unwrap();
    let store = f.tenant.store_for_guild(10).unwrap();
    let old_handle = f.tenant.handle(&store).await.unwrap();

    // A replacement process claims after the old row expires and raises.
    let new_db = Db::open(&f.path, 2).unwrap();
    let new_tenant = TenantRuntime::open(
        &new_db,
        &DbConfig {
            path: f.path.clone(),
            pool_size: 2,
            ..DbConfig::default()
        },
        &GuildStoresConfig::default(),
        &EvidenceConfig {
            backend: "none".into(),
            ..EvidenceConfig::default()
        },
    )
    .unwrap();
    let new_at = old_at + 10 * db::ACTIVE_BOT_LEASE_TTL_MS;
    assert!(
        db::claim_active_bot(&new_db, &"c".repeat(32), new_at, refuse())
            .await
            .unwrap()
    );
    assert_eq!(new_db.leased_generation(), Some(2));
    new_tenant.raise_held_writer_epoch().await.unwrap();

    put_core_lease(&f.db, format!("{old_owner} {new_at}")).await;
    assert_eq!(f.db.leased_generation(), Some(1));
    let end = tokio::time::timeout(
        std::time::Duration::from_secs(600),
        f.tenant.clone().retry_epoch_raise(1),
    )
    .await
    .expect("the retry stops once it sees the newer epoch");
    // Only the raise attempt's newer-epoch rejection ends it this way.
    assert_eq!(end, EpochRetryEnd::NewerEpoch);

    // A raise to 1 is refused only while the stored epoch is still above it.
    let error = old_handle.raise_writer_epoch(1).await.unwrap_err();
    assert!(writer_lease_rejected(&error), "{error:#}");
}
