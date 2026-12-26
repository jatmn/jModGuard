use super::*;
use crate::config::{DbConfig, EvidenceConfig, GuildStoreConfig, GuildStoresConfig};
use crate::db::guild_data::{
    CaseAction, CaseData, CaseEvidence, CaseId, CaseOutcome, CaseSource, RecordCase,
};
use crate::db::guild_stores::{GuildPlacement, guild_placement};
use crate::db::{self, Db, GuildEnrollment, SqlExecutor};
use std::path::Path;

const SQL_CAP: u64 = 64 * 1024 * 1024;

fn tmp_path(tag: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "jmodguard_{tag}_{:032x}.db",
        rand::random::<u128>()
    ))
}

fn db_cfg(path: &Path) -> DbConfig {
    DbConfig {
        path: path.to_path_buf(),
        pool_size: 2,
        ..DbConfig::default()
    }
}

fn evidence_cfg() -> EvidenceConfig {
    EvidenceConfig {
        backend: "none".into(),
        ..EvidenceConfig::default()
    }
}

fn sidecar(core: &Path, suffix: &str) -> PathBuf {
    let mut path = core.as_os_str().to_owned();
    path.push(suffix);
    PathBuf::from(path)
}

fn remove_sqlite(path: &Path) {
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
}

struct Live(GuildDataStore, GuildDataScope);

impl Live {
    async fn count(&self) -> i64 {
        self.0
            .case_count(self.1.clone(), case_limits())
            .await
            .unwrap()
    }
}

struct Fixture {
    db: Db,
    path: PathBuf,
    tenant: TenantRuntime,
    extra_stores: Vec<PathBuf>,
}

impl Fixture {
    fn new() -> Self {
        Self::with_stores(Default::default())
    }

    fn with_stores(stores: GuildStoresConfig) -> Self {
        let path = tmp_path("tenant");
        let extra_stores = stores.stores.iter().map(|s| s.path.clone()).collect();
        let db = Db::open(&path, 2).unwrap();
        let tenant = TenantRuntime::open(&db, &db_cfg(&path), &stores, &evidence_cfg()).unwrap();
        Self {
            db,
            path,
            tenant,
            extra_stores,
        }
    }

    fn try_reopen(&self) -> Result<TenantRuntime> {
        let cfg = db_cfg(&self.path);
        TenantRuntime::open(&self.db, &cfg, &Default::default(), &evidence_cfg())
    }

    async fn enroll_only(&self, guild: i64, joined: i64) -> GuildEnrollment {
        db::enroll_guild(&self.db, guild, joined)
            .await
            .unwrap()
            .unwrap()
    }

    async fn enroll(&self, guild: i64, joined: i64) -> GuildEnrollment {
        let e = self.enroll_only(guild, joined).await;
        self.activate(&e)
            .await
            .expect("fixture guild must activate");
        e
    }

    async fn activate(&self, e: &GuildEnrollment) -> Option<GuildDataScope> {
        self.tenant.activate(e.clone()).await.unwrap()
    }

    async fn live(&self, e: &GuildEnrollment) -> Live {
        let (store, scope) = self.tenant.live(e.clone()).await.unwrap();
        Live(store, scope)
    }

    async fn retire(&self, guild: i64, joined: i64) {
        db::retire_guild_enrollment(&self.db, guild, joined)
            .await
            .unwrap();
    }

    async fn schedule_erasure(&self, e: &GuildEnrollment) {
        self.tenant.schedule_erasure(e.clone()).await.unwrap();
    }

    async fn drive(&self) -> bool {
        self.tenant.drive_erasure().await.unwrap()
    }

    async fn queued(&self, guild: i64) -> bool {
        db::guild_erasure_queued(&self.db, guild).await.unwrap()
    }

    async fn placement(&self, guild: i64) -> Option<GuildPlacement> {
        guild_placement(&self.db, guild).await.unwrap()
    }

    async fn prefix(&self, guild: i64) -> String {
        db::get_settings(&self.db, guild).await.unwrap().prefix
    }

    async fn patch_prefix(&self, guild: i64, prefix: &str) {
        db::patch_settings(&self.db, guild, Some(Some(prefix.into())), None, None)
            .await
            .unwrap();
    }

    async fn config_version(&self) -> u64 {
        db::get_config_version(&self.db).await.unwrap()
    }

    fn versions(&self) -> db::VersionState {
        db::get_primary_versions_sync(&self.db).unwrap()
    }

    async fn unfence(&self, guild: i64) {
        self.exec_sql(&format!(
            "DELETE FROM guild_write_fences WHERE guild_id={guild}"
        ))
        .await;
    }

    async fn record_case(&self, e: &GuildEnrollment, subject: i64) -> Option<RecordCase> {
        self.tenant
            .record_selected_case(e.clone(), case_data(subject))
            .await
            .unwrap()
    }

    async fn exec_sql(&self, sql: &str) {
        let sql = sql.to_owned();
        self.db
            .with_conn(move |c| c.execute_batch_bounded(&sql, SQL_CAP))
            .await
            .unwrap();
    }

    async fn count(&self, table: &str, cond: &str) -> i64 {
        let sql = format!("SELECT COUNT(*) FROM {table} WHERE {cond}");
        self.db
            .with_conn(move |c| c.query_row(&sql, (), |r| Ok(r.get(0)?)))
            .await
            .unwrap()
    }

    async fn assert_deferred(&self, guild: i64, label: &str) {
        assert!(!self.drive().await, "{label}: stays deferred");
        assert!(self.queued(guild).await, "{label}: still queued");
    }

    async fn assert_erased(&self, guild: i64, label: &str) {
        assert!(self.drive().await, "{label}: drive erasure");
        assert!(!self.queued(guild).await, "{label}: dequeued");
        assert!(self.placement(guild).await.is_none(), "{label}: unplaced");
        assert!(!self.drive().await, "{label}: idle after erasure");
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        remove_sqlite(&self.path);
        remove_sidecars(&self.path);
        for p in &self.extra_stores {
            remove_sqlite(p);
        }
    }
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

async fn fence_guild(db: &Db, guild: i64) {
    let dest = StoreId::new();
    register_store(db, dest.clone(), StorePolicy::Dedicated { guild_id: guild })
        .await
        .unwrap();
    db.with_conn(move |c| {
        c.execute_bounded(
            "INSERT INTO guild_write_fences(guild_id,generation,phase,destination_store_id,destination_revision,created_at)
             VALUES(?1,?2,'freeze',?3,?2,unixepoch())",
            db::params![guild, format!("{:032x}", 9u128), dest.as_str()],
            SQL_CAP,
        )
    })
    .await
    .unwrap();
}

tokio::task_local! {
    static FENCE_BEFORE_ERASURE_PHASE: ErasurePhase;
    static REJOIN_BEFORE_ERASURE_DIRECTORY: ();
}

pub(super) async fn before_erasure_phase(db: &Db, guild: i64, phase: &ErasurePhase) {
    if FENCE_BEFORE_ERASURE_PHASE
        .try_with(|t| t == phase)
        .unwrap_or(false)
    {
        fence_guild(db, guild).await;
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

#[tokio::test]
async fn shared_and_dedicated_stores_isolate_cases() {
    let store = |dedicated_guild_id, tag| GuildStoreConfig {
        dedicated_guild_id,
        path: tmp_path(tag),
        ..Default::default()
    };
    let stores = GuildStoresConfig {
        max_handles: 4,
        stores: vec![store(0, "explicit"), store(20, "dedicated")],
    };
    let f = Fixture::with_stores(stores);
    let (shared_e, owned_e) = (f.enroll(10, 100).await, f.enroll(20, 100).await);
    f.record_case(&shared_e, 1).await.unwrap();
    f.record_case(&owned_e, 2).await.unwrap();

    let (shared_l, owned_l) = (f.live(&shared_e).await, f.live(&owned_e).await);
    let stores = f.tenant.configured_stores();
    let policy = |live: &Live| {
        let id = live.1.placement().store_id();
        stores.iter().find(|s| s.id() == id).unwrap().policy()
    };
    assert_eq!(policy(&shared_l), StorePolicy::Shared);
    assert_eq!(policy(&owned_l), StorePolicy::Dedicated { guild_id: 20 });
    assert_eq!((shared_l.count().await, owned_l.count().await), (1, 1));
    let shared_ids = shared_l
        .0
        .case_ids(shared_l.1, None, 10, case_limits())
        .await
        .unwrap();
    assert!(matches!(
        owned_l
            .0
            .case(owned_l.1, shared_ids[0].clone(), case_limits())
            .await,
        Ok(None) | Err(_)
    ));
}

#[tokio::test]
async fn erasure_clears_owned_data_and_advances_observation() {
    let f = Fixture::new();
    let e = f.enroll(10, 100).await;
    f.record_case(&e, 9).await;
    f.patch_prefix(10, "old!").await;
    let cmd = crate::defaults::custom_command_fixture("removed-command");
    db::upsert_command(&f.db, 10, "removed-command", &cmd)
        .await
        .unwrap();
    let before = f.versions();
    let cfg_ver = f.config_version().await;

    f.retire(10, 100).await;
    f.schedule_erasure(&e).await;
    f.assert_erased(10, "full erasure").await;
    assert_eq!(f.prefix(10).await, "!");
    assert_eq!(f.config_version().await, cfg_ver + 1);

    let after = f.versions();
    assert!(after.config > before.config);
    assert_ne!(before.config_revision, after.config_revision);
    assert!(after.slash > before.slash);
    assert_ne!(after.slash_revision, before.slash_revision);
    let (ver, rev, cmds) = db::load_slash_commands_with_version_primary(&f.db, 10)
        .await
        .unwrap();
    assert_eq!((ver, rev), (after.slash, after.slash_revision));
    assert!(!cmds.contains_key("removed-command"));
    assert!(f.record_case(&e, 9).await.is_none());
    assert_eq!(
        f.count("backup_cleanup_intents", "kind='guild' AND guild_id=10")
            .await,
        0
    );
}

#[tokio::test]
async fn erasure_fencing_defers_across_selection_and_core_phases() {
    // 1) Fence installed after erasure selection defers completion until retry while other guilds drain.
    let probe = Arc::new(db::StartupProbe::default());
    let f = {
        let _probe = db::enter_startup_probe(Some(probe.clone()));
        Fixture::new()
    };
    let e = f.enroll(10, 100).await;
    let live = f.live(&e).await;
    f.record_case(&e, 9).await;
    f.patch_prefix(10, "?").await;
    f.enroll(20, 100).await;
    f.retire(10, 100).await;
    f.retire(20, 100).await;

    let completed = {
        let lock = f.tenant.lock(10);
        let guard = lock.lock().await;
        let mut drive = std::pin::pin!(f.tenant.drive_erasure());
        tokio::select! {
            biased;
            res = &mut drive => panic!("erasure returned before taking the guild lock: {res:?}"),
            cursor = f.tenant.inner.erasure_cursor.lock() => {
                assert!(matches!(*cursor, ErasureCursor::After(10)));
            }
        }
        fence_guild(&f.db, 10).await;
        drop(guard);
        drop(lock);
        drive.await.unwrap()
    };

    assert!(!completed, "a fenced attempt completed no job");
    assert!(f.queued(10).await);
    assert!(f.queued(20).await);
    assert_eq!(f.placement(10).await.as_ref(), Some(live.1.placement()));
    assert_eq!(live.count().await, 1);
    assert_eq!(f.prefix(10).await, "?");

    assert!(f.drive().await);
    assert!(!f.queued(20).await);
    f.assert_deferred(10, "selection_fenced_after_20").await;
    let transactions = probe.transactions();
    for _ in 0..2 {
        f.drive().await;
    }
    assert_eq!(
        probe.transactions(),
        transactions,
        "fenced-only polls must avoid the primary"
    );

    f.unfence(10).await;
    f.assert_erased(10, "after_selection").await;
    assert_eq!(f.prefix(10).await, "!");
    drop((live, f));

    // 2) Late fences immediately before each core erasure phase defer cleanly and resume once unfenced.
    for (label, phase) in [
        (
            "before_directory",
            ErasurePhase::Core(ErasureCoreStep::Directory),
        ),
        (
            "before_placement",
            ErasurePhase::Core(ErasureCoreStep::Placement),
        ),
        ("before_finish", ErasurePhase::FinishJob),
    ] {
        let f = Fixture::new();
        let e = f.enroll(10, 100).await;
        f.record_case(&e, 9).await;
        let placement = f.placement(10).await.unwrap();
        f.patch_prefix(10, "?").await;
        f.retire(10, 100).await;
        let cfg_ver = f.config_version().await;
        let dir_done = phase != ErasurePhase::Core(ErasureCoreStep::Directory);
        let plc_done = phase == ErasurePhase::FinishJob;

        let done = FENCE_BEFORE_ERASURE_PHASE
            .scope(phase, f.tenant.drive_erasure())
            .await
            .unwrap();
        let expected_prefix = if dir_done { "!" } else { "?" };
        assert_eq!(f.prefix(10).await, expected_prefix, "{label}: prefix");
        assert_eq!(
            f.config_version().await,
            cfg_ver + u64::from(dir_done),
            "{label}: version"
        );
        assert_eq!(
            f.placement(10).await,
            (!plc_done).then_some(placement),
            "{label}: placement"
        );
        assert!(!done, "{label}: fenced attempt completed no job");
        f.assert_deferred(10, label).await;

        f.unfence(10).await;
        let settled = if plc_done {
            // An already absent placement supersedes the suffix before FinishJob.
            FENCE_BEFORE_ERASURE_PHASE
                .scope(ErasurePhase::FinishJob, f.tenant.drive_erasure())
                .await
                .unwrap()
        } else {
            f.drive().await
        };
        assert!(settled, "{label}: settles after unfence");
        assert!(!f.queued(10).await, "{label}: dequeued");
        assert!(f.placement(10).await.is_none(), "{label}: placement gone");
        assert_eq!(f.prefix(10).await, "!", "{label}: default prefix");
        assert_eq!(f.config_version().await, cfg_ver + 1, "{label}: version");
        assert!(!f.drive().await, "{label}: idle after settle");
    }
}

#[tokio::test]
async fn erasure_recovery_handles_rejoins_placement_guards_and_core_faults() {
    // 1) Rejoin mid-job supersedes directory wipe while retiring old scope.
    let f = Fixture::new();
    let old = f.enroll(10, 100).await;
    let old_live = f.live(&old).await;
    f.retire(10, 100).await;
    let done = REJOIN_BEFORE_ERASURE_DIRECTORY
        .scope((), f.tenant.drive_erasure())
        .await
        .unwrap();
    assert!(done);
    assert_eq!(f.prefix(10).await, "?");
    assert_eq!(f.placement(10).await.as_ref(), Some(old_live.1.placement()));
    assert!(!f.queued(10).await);
    assert!(!f.drive().await);
    let rejoined = f.enroll_only(10, 101).await;
    assert!(f.activate(&rejoined).await.is_some());
    assert!(
        f.tenant
            .live(old_live.1.enrollment().clone())
            .await
            .is_err()
    );
    drop((old_live, f));

    // 2) Placement delete returning 0 rows defers job without losing directory progress.
    let f = Fixture::new();
    f.enroll(10, 100).await;
    f.patch_prefix(10, "?").await;
    f.retire(10, 100).await;
    let (placement, version) = (f.placement(10).await, f.config_version().await);
    f.exec_sql(
        "CREATE TRIGGER ignore_placement_delete BEFORE DELETE ON guild_store_placements
         BEGIN SELECT RAISE(IGNORE); END",
    )
    .await;
    f.assert_deferred(10, "placement_delete_noop").await;
    assert_eq!(f.placement(10).await, placement);
    assert_eq!(f.prefix(10).await, "!");
    assert_eq!(f.config_version().await, version + 1);
    f.exec_sql("DROP TRIGGER ignore_placement_delete").await;
    f.assert_erased(10, "placement_delete_noop").await;
    assert_eq!(f.config_version().await, version + 1);
    drop(f);

    // 3) Placement revision mismatch defers erasure until original revision matches.
    let f = Fixture::new();
    f.enroll(10, 100).await;
    f.retire(10, 100).await;
    let original = f.placement(10).await.unwrap();
    let new_rev = StoreId::new();
    f.exec_sql(&format!(
        "UPDATE guild_store_placements SET revision='{}' WHERE guild_id=10",
        new_rev.as_str()
    ))
    .await;
    let changed = f.placement(10).await;
    assert_ne!(changed.as_ref(), Some(&original));
    f.assert_deferred(10, "placement_revision").await;
    assert_eq!(f.placement(10).await, changed);
    f.exec_sql(&format!(
        "UPDATE guild_store_placements SET revision='{}' WHERE guild_id=10",
        original.revision()
    ))
    .await;
    f.assert_erased(10, "placement_revision").await;
    drop(f);

    // 4) A missing store, or an empty one in its place, is not proof of erasure.
    let f = Fixture::new();
    let e = f.enroll(10, 100).await;
    f.record_case(&e, 99).await;
    f.retire(10, 100).await;
    let guild = sidecar(&f.path, ".guild.db");
    let saved = guild.with_extension("saved");
    f.tenant.inner.handles.lock().await.map.clear();
    std::fs::rename(&guild, &saved).unwrap();
    assert!(f.try_reopen().is_err());
    assert!(!guild.exists(), "missing database must stay missing");
    std::fs::File::create(&guild).unwrap();
    assert!(
        f.try_reopen().is_err(),
        "empty replacement is not cleanup proof"
    );
    remove_sqlite(&guild);
    assert!(f.queued(10).await);
    assert!(f.placement(10).await.is_some());
    std::fs::rename(&saved, &guild).unwrap();
    assert!(f.try_reopen().unwrap().drive_erasure().await.unwrap());
    assert!(!f.queued(10).await);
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

mod user_erasure {
    use super::*;
    use crate::db::guild_data::{
        DeletionError, DeletionOrigin, DeletionState, DeletionStep, VerificationMethod,
    };

    const SUBJECT: i64 = 4_242_424_242;
    const MODERATOR: i64 = 555_000_222;

    #[tokio::test]
    async fn confirmed_request_erases_only_its_account_and_guild() {
        let f = Fixture::new();
        let (ours, theirs) = (f.enroll(10, 100).await, f.enroll(11, 100).await);
        for e in [&ours, &theirs] {
            f.record_case(e, SUBJECT).await;
        }
        f.exec_sql(&format!(
            "INSERT INTO warns(guild_id,user_id,moderator_id,reason,created_at) VALUES
                (10,{SUBJECT},{MODERATOR},'w','now'),(11,{SUBJECT},{MODERATOR},'w','now'),
                (10,77,{SUBJECT},'by requester','now'),(10,78,{MODERATOR},'reported by {SUBJECT}','now');
             INSERT INTO bans(guild_id,user_id,moderator_id,reason,created_at,active,user_name)
                VALUES(10,{SUBJECT},{MODERATOR},'old','now',0,'requester');
             INSERT INTO bans(guild_id,user_id,moderator_id,reason,created_at,active,user_name,expires_at)
                VALUES(10,{SUBJECT},{MODERATOR},'temp','now',1,'requester',4102444800);
             INSERT INTO bans(guild_id,user_id,moderator_id,reason,created_at,active)
                VALUES(10,77,{MODERATOR},'alt of <@{SUBJECT}>','now',1);
             INSERT INTO events(guild_id,event_type,user_id,actor_id,data,created_at) VALUES
                (10,'warn',{SUBJECT},{MODERATOR},'{{}}','now'),(10,'warn',77,{SUBJECT},'{{}}','now'),
                (10,'note',77,{MODERATOR},'{{\"target\":\"{SUBJECT}\"}}','now'),
                (10,'ban_reason_edit',77,{MODERATOR},'{{\"ban_id\":1,\"previous_reason\":null,\"reason\":\"alt of {SUBJECT}\"}}','now'),
                (10,'ban_reason_edit',78,{MODERATOR},'{{\"ban_id\":2,\"previous_reason\":null,\"reason\":\"alt of 1{SUBJECT}0\"}}','now');"
        ))
        .await;

        // A confirmation for another account is refused and queues nothing.
        let (live, id) = (f.live(&ours).await, CaseId::new());
        let origin = DeletionOrigin::Guild;
        live.0
            .create_deletion_request(live.1.clone(), origin, id.clone(), SUBJECT, MODERATOR, 1)
            .await
            .unwrap();
        let step = |step, expect_subject| {
            let input = crate::tenant::DeletionStepInput {
                origin,
                id: id.clone(),
                step,
                actor: MODERATOR,
                now_ms: 1,
                expect_subject,
            };
            f.tenant.step_deletion_request(ours.clone(), input)
        };
        let pending = async || db::pending_user_erasures(&f.db).await.unwrap().len();
        let verify = DeletionStep::Verify(VerificationMethod::DiscordDm);
        step(verify, None).await.unwrap();
        let refused = step(DeletionStep::Confirm, Some(SUBJECT + 1)).await;
        assert!(matches!(
            refused.unwrap_err().downcast_ref(),
            Some(DeletionError::Conflict)
        ));
        assert_eq!(pending().await, 0);
        step(DeletionStep::Confirm, Some(SUBJECT)).await.unwrap();
        assert_eq!(pending().await, 1);

        let forgotten = parking_lot::Mutex::new(Vec::new());
        f.tenant
            .drive_user_erasures(&|g, s| forgotten.lock().push((g, s)))
            .await
            .unwrap();

        let done = live
            .0
            .deletion_request(live.1, origin, id.clone(), 1)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(done.state, DeletionState::Complete, "{done:?}");
        assert_eq!(done.subject_id, None);
        assert_eq!(
            (done.result.cases_redacted, done.result.retained_active_bans),
            (1, 1)
        );
        assert_eq!(*forgotten.lock(), vec![(10, SUBJECT)]);
        assert_eq!(pending().await, 0);

        for (label, e, expected) in [("ours", &ours, 0), ("theirs", &theirs, SUBJECT)] {
            let live = f.live(e).await;
            let ids = live
                .0
                .case_ids(live.1.clone(), None, 10, case_limits())
                .await
                .unwrap();
            let case = live
                .0
                .case(live.1, ids[0].clone(), case_limits())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(case.subject_id, expected, "{label}: case subject_id");
        }
        let s = SUBJECT.to_string();
        for (tbl, cond, expected) in [
            ("warns", "guild_id=10 AND user_id={S}", 0),
            ("warns", "guild_id=11 AND user_id={S}", 1),
            ("warns", "guild_id=10 AND user_id=77 AND moderator_id=0", 1),
            ("bans", "guild_id=10 AND user_id={S}", 1),
            (
                "bans",
                "guild_id=10 AND user_id={S} AND active=1 AND user_name IS NULL AND reason IS NULL",
                1,
            ),
            (
                "bans",
                "guild_id=10 AND user_id=77 AND reason='alt of [removed]'",
                1,
            ),
            (
                "warns",
                "guild_id=10 AND user_id=78 AND reason='reported by [removed]'",
                1,
            ),
            (
                "events",
                "guild_id=10 AND (user_id={S} OR actor_id={S} OR (instr(data,'{S}')>0 AND instr(data,'1{S}0')=0))",
                0,
            ),
            ("events", "guild_id=10", 4),
            (
                "events",
                "guild_id=10 AND user_id=77 AND json_extract(data,'$.reason')='alt of [removed]'",
                1,
            ),
            (
                "events",
                "guild_id=10 AND user_id=77 AND json_extract(data,'$.target')='[removed]'",
                1,
            ),
        ] {
            let cond = cond.replace("{S}", &s);
            assert_eq!(f.count(tbl, &cond).await, expected, "{tbl}: {cond}");
        }
    }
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
    let cfg = db_cfg(&f.path);
    let new_tenant =
        TenantRuntime::open(&new_db, &cfg, &Default::default(), &evidence_cfg()).unwrap();
    let new_at = old_at + 10 * db::ACTIVE_BOT_LEASE_TTL_MS;
    assert!(
        db::claim_active_bot(&new_db, &"c".repeat(32), new_at, refuse())
            .await
            .unwrap()
    );
    assert_eq!(new_db.leased_generation(), Some(2));
    new_tenant.raise_held_writer_epoch().await.unwrap();

    let lease_val = format!("{old_owner} {new_at}");
    f.db.with_conn(move |conn| {
        conn.set_expected_lease_owner(None);
        let mut tx = conn.transaction_primary_write()?;
        tx.ensure_mutation_receipt()?;
        tx.execute_bounded(
            "INSERT INTO meta (key, value) VALUES ('active_bot_lease', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            crate::db::params![lease_val],
            4096,
        )?;
        tx.commit()
    })
    .await
    .unwrap();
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
