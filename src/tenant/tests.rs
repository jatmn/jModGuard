use super::*;
use crate::config::{DbConfig, EvidenceConfig, GuildStoreConfig, GuildStoresConfig};
use crate::db::guild_data::{
    AppendCaseHistory, CaseAction, CaseData, CaseEvidence, CaseHistoryBody, CaseHistoryData,
    CaseId, CaseOutcome, CaseReasonCorrection, CaseSource, EvidenceCapture, EvidenceOrigin,
    EvidenceRequest, EvidenceState, LinkCaseSource, RecordCase,
};
use crate::db::guild_stores::{
    GuildPlacement, GuildWriteFenced, assign_initial_placement, guild_placement,
};
use crate::db::{self, Db, GuildEnrollment, GuildErasureJob, SqlExecutor};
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

fn evidence_cfg(backend: &str) -> EvidenceConfig {
    EvidenceConfig {
        backend: backend.into(),
        ..EvidenceConfig::default()
    }
}

fn store_cfg(dedicated_guild_id: i64, tag: &str) -> GuildStoreConfig {
    GuildStoreConfig {
        dedicated_guild_id,
        path: tmp_path(tag),
        ..Default::default()
    }
}

fn stores_cfg(max_handles: u32, stores: Vec<GuildStoreConfig>) -> GuildStoresConfig {
    GuildStoresConfig {
        max_handles,
        stores,
    }
}

fn local_store_opts(path: PathBuf) -> GuildStoreOptions {
    GuildStoreOptions {
        path,
        url: String::new(),
        token: String::new(),
        pool_size: 2,
        read_only: false,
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

fn copy_closed_sqlite(src: &Path, dst: &Path) {
    std::fs::copy(src, dst).unwrap();
    let wal = format!("{}-wal", src.display());
    if Path::new(&wal).exists() {
        std::fs::copy(wal, format!("{}-wal", dst.display())).unwrap();
    }
}

#[cfg(unix)]
fn copy_private_dir(src: &Path, dst: &Path) {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    let mode = std::fs::metadata(src).unwrap().permissions().mode() & 0o777;
    std::fs::DirBuilder::new().mode(mode).create(dst).unwrap();
    for entry in std::fs::read_dir(src).unwrap().map(Result::unwrap) {
        let (sp, dp) = (entry.path(), dst.join(entry.file_name()));
        if sp.is_dir() {
            copy_private_dir(&sp, &dp);
        } else {
            std::fs::copy(&sp, &dp).unwrap();
            let perms = std::fs::metadata(&sp).unwrap().permissions();
            std::fs::set_permissions(&dp, perms).unwrap();
        }
    }
}

/// Pre-migrated core + guild DB (and optional local evidence root) closed cleanly
/// and copied per isolated matrix row to avoid replaying full schema bootstrap.
struct TenantTemplate {
    path: PathBuf,
    backend: &'static str,
}

impl TenantTemplate {
    fn new(backend: &'static str) -> Self {
        let path = tmp_path("tenant_tpl");
        let db = Db::open(&path, 2).unwrap();
        let cfg = db_cfg(&path);
        let ev = evidence_cfg(backend);
        let tenant = TenantRuntime::open(&db, &cfg, &Default::default(), &ev).unwrap();
        drop((tenant, db));
        Self { path, backend }
    }

    fn open(&self) -> Fixture {
        let path = tmp_path("tenant_copy");
        copy_closed_sqlite(&self.path, &path);
        copy_closed_sqlite(
            &sidecar(&self.path, ".guild.db"),
            &sidecar(&path, ".guild.db"),
        );
        #[cfg(unix)]
        if self.backend == "local" {
            copy_private_dir(
                &sidecar(&self.path, ".evidence"),
                &sidecar(&path, ".evidence"),
            );
        }
        Fixture::from_path(path, Default::default(), evidence_cfg(self.backend))
    }
}

impl Drop for TenantTemplate {
    fn drop(&mut self) {
        remove_sqlite(&self.path);
        remove_sidecars(&self.path);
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

    async fn record(&self, id: &CaseId, data: CaseData) {
        self.0
            .record_case(self.1.clone(), id.clone(), data, case_limits())
            .await
            .unwrap();
    }

    async fn remove(&self, case: &CaseId) {
        self.0
            .remove_case(self.1.clone(), case.clone())
            .await
            .unwrap();
    }

    async fn reserve_ev(
        &self,
        case: &CaseId,
        id: &CaseId,
        storage_id: CaseId,
        settle: Option<EvidenceCapture>,
    ) {
        let req = EvidenceRequest {
            storage_id,
            bytes: 3,
            origin: default_origin(),
        };
        let (s, sc) = (&self.0, &self.1);
        s.reserve_case_evidence(sc.clone(), case.clone(), id.clone(), req, evidence_limits())
            .await
            .unwrap();
        if let Some(cap) = settle {
            s.settle_evidence_capture(sc.clone(), case.clone(), id.clone(), cap)
                .await
                .unwrap();
        }
    }

    async fn ev_state(&self, case: &CaseId, id: &CaseId) -> EvidenceState {
        self.0
            .evidence_transfer_job(self.1.clone(), case.clone(), id.clone())
            .await
            .unwrap()
            .state
    }

    async fn hist_len(&self, case: &CaseId) -> usize {
        self.0
            .case_history_ids(self.1.clone(), case.clone(), 0, 32, history_limits())
            .await
            .unwrap()
            .len()
    }

    async fn hist_entry(&self, case: &CaseId, id: &CaseId) -> Option<CaseHistoryData> {
        self.0
            .case_history_entry(self.1.clone(), case.clone(), id.clone(), history_limits())
            .await
            .unwrap()
    }

    async fn hist(&self, case: &CaseId) -> Vec<CaseHistoryData> {
        let ids = self
            .0
            .case_history_ids(self.1.clone(), case.clone(), 0, 32, history_limits())
            .await
            .unwrap();
        let mut out = Vec::with_capacity(ids.len());
        for e in ids {
            out.push(self.hist_entry(case, &e.id).await.unwrap());
        }
        out
    }
}

struct Fixture {
    db: Db,
    path: PathBuf,
    tenant: TenantRuntime,
    extra_stores: Vec<PathBuf>,
    extra_files: Vec<PathBuf>,
}

impl Fixture {
    fn new() -> Self {
        Self::with_stores(Default::default(), evidence_cfg("none"))
    }

    fn with_stores(stores: GuildStoresConfig, evidence: EvidenceConfig) -> Self {
        Self::from_path(tmp_path("tenant"), stores, evidence)
    }

    fn new_with_probe() -> (Self, Arc<db::StartupProbe>) {
        let probe = Arc::new(db::StartupProbe::default());
        let f = {
            let _guard = db::enter_startup_probe(Some(probe.clone()));
            Self::new()
        };
        (f, probe)
    }

    fn from_path(path: PathBuf, stores: GuildStoresConfig, evidence: EvidenceConfig) -> Self {
        let extra_stores = stores.stores.iter().map(|s| s.path.clone()).collect();
        let db = Db::open(&path, 2).unwrap();
        let tenant = TenantRuntime::open(&db, &db_cfg(&path), &stores, &evidence).unwrap();
        Self {
            db,
            path,
            tenant,
            extra_stores,
            extra_files: Vec::new(),
        }
    }

    fn try_reopen(&self, backend: &str) -> Result<TenantRuntime> {
        let cfg = db_cfg(&self.path);
        TenantRuntime::open(&self.db, &cfg, &Default::default(), &evidence_cfg(backend))
    }

    fn reopen_default(&self, backend: &str) -> TenantRuntime {
        self.try_reopen(backend).unwrap()
    }

    async fn enrollment(&self, guild: i64) -> Option<GuildEnrollment> {
        db::guild_enrollment(&self.db, guild).await.unwrap()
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

    async fn next_erasure(&self) -> GuildErasureJob {
        db::next_guild_erasure(&self.db).await.unwrap().unwrap()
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

    #[cfg(unix)]
    async fn storage_id(&self) -> CaseId {
        CaseId::try_from(db::evidence_storage_id(&self.db, "").await.unwrap()).unwrap()
    }

    #[cfg(unix)]
    async fn read_ev(
        &self,
        e: &GuildEnrollment,
        case: &CaseId,
        id: &CaseId,
    ) -> (EvidenceOrigin, Vec<u8>) {
        let (avail, bytes) = self
            .tenant
            .read_available_evidence(e.clone(), case.clone(), id.clone())
            .await
            .unwrap()
            .unwrap();
        (avail.origin, bytes)
    }

    async fn record_case(&self, e: &GuildEnrollment, subject: i64) -> Option<RecordCase> {
        self.tenant
            .record_selected_case(e.clone(), case_data(subject))
            .await
            .unwrap()
    }

    async fn record_created(&self, e: &GuildEnrollment, subject: i64) -> CaseId {
        match self.record_case(e, subject).await.unwrap() {
            RecordCase::Created(id) => id,
            other => panic!("expected Created case, got {other:?}"),
        }
    }

    async fn capture_attach(
        &self,
        e: &GuildEnrollment,
        case: &CaseId,
        origin: EvidenceOrigin,
        path: &Path,
    ) -> Result<Option<EvidenceState>> {
        self.tenant
            .capture_selected_attachment(e.clone(), case.clone(), origin, 3, path.to_path_buf())
            .await
    }

    async fn cleanup_ev(&self, live: &Live) -> Result<()> {
        self.tenant.cleanup_owned_evidence(&live.0, &live.1).await
    }

    async fn seed_evidence(
        &self,
        e: &GuildEnrollment,
        subject: i64,
        storage_id: CaseId,
        settle: Option<EvidenceCapture>,
    ) -> (Live, CaseId, CaseId) {
        let live = self.live(e).await;
        let (case, id) = (CaseId::new(), CaseId::new());
        live.record(&case, case_data(subject)).await;
        live.reserve_ev(&case, &id, storage_id, settle).await;
        (live, case, id)
    }

    async fn register_offline(&self, guild: i64, policy: StorePolicy) -> GuildEnrollment {
        let e = self.enroll_only(guild, 100).await;
        let ghost = StoreId::new();
        register_store(&self.db, ghost.clone(), policy)
            .await
            .unwrap();
        assign_initial_placement(&self.db, guild, ghost)
            .await
            .unwrap();
        e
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

    async fn trigger(&self, name: &str, when: &str, raise: &str) {
        self.exec_sql(&format!(
            "CREATE TRIGGER {name} {when} BEGIN SELECT RAISE({raise}); END"
        ))
        .await;
    }

    async fn drop_trigger(&self, name: &str) {
        self.exec_sql(&format!("DROP TRIGGER {name}")).await;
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

    async fn insert_ban(
        &self,
        user: i64,
        reason: &'static str,
        active: bool,
        op: Option<String>,
    ) -> i64 {
        self.db
            .with_conn(move |c| {
                c.execute_bounded(
                    "INSERT INTO bans (guild_id,user_id,moderator_id,reason,created_at,active,operation_id)
                     VALUES (10,?1,42,?2,'2020-01-01T00:00:00+00:00',?3,?4)",
                    db::params![user, reason, active, op],
                    65_536,
                )?;
                c.query_row("SELECT last_insert_rowid()", (), |r| Ok(r.get::<i64>(0)?))
            })
            .await
            .unwrap()
    }

    async fn edit_ban(
        &self,
        e: &GuildEnrollment,
        ban_id: i64,
        actor_id: i64,
        reason: &str,
    ) -> Result<db::ControlReply> {
        let op = db::ControlOp::EditBanReason {
            scope: scope_wire(e),
            ban_id,
            actor_id,
            reason: reason.into(),
        };
        db::apply_control(&self.db, Some(&self.tenant), op, None).await
    }

    #[cfg(unix)]
    fn write_temp_file(&mut self, tag: &str, bytes: &[u8]) -> PathBuf {
        use std::io::Write;
        let path = tmp_path(tag);
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(bytes).unwrap();
        f.sync_all().unwrap();
        self.extra_files.push(path.clone());
        path
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        remove_sqlite(&self.path);
        remove_sidecars(&self.path);
        for p in &self.extra_stores {
            remove_sqlite(p);
        }
        for p in &self.extra_files {
            let _ = std::fs::remove_file(p);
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

fn default_origin() -> EvidenceOrigin {
    EvidenceOrigin {
        channel_id: 1,
        message_id: 2,
        attachment_id: 3,
    }
}

fn stored_capture() -> EvidenceCapture {
    EvidenceCapture::Stored {
        bytes: 3,
        sha256: "a".repeat(64),
    }
}

fn scope_wire(e: &GuildEnrollment) -> db::ScopeWire {
    db::ScopeWire {
        global: false,
        guild_id: e.guild_id,
        enrollment_id: e.id.clone(),
        joined_at_ns: e.joined_at_ns,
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
async fn ordinary_store_open_does_not_migrate_onboarding_schema() {
    let old_path = tmp_path("onboarding");
    let mut f = Fixture::new();
    f.extra_stores.push(old_path.clone());
    let old = ResolvedStore {
        registration: StoreRegistration::from_parts(StoreId::new(), StorePolicy::Shared),
        options: local_store_opts(old_path.clone()),
    };
    GuildDataStore::create_historical_store(old.options.clone(), old.registration.clone(), 23)
        .unwrap();
    let raw = crate::db_compat::Connection::open(&old_path).unwrap();
    let versions = || {
        raw.query_row(
            "SELECT (SELECT user_version FROM pragma_user_version),
                    (SELECT schema_version FROM pragma_schema_version)",
            (),
            |r| Ok((r.get::<i64>(0)?, r.get::<i64>(1)?)),
        )
        .unwrap()
    };
    let before = versions();
    assert_eq!(before.0, 23);
    let err = open_runtime_store(&f.db, &old, StoreOpen::Runtime)
        .await
        .err()
        .expect("ordinary opens must wait for startup migration");
    assert!(db::is_schema_not_ready(&err), "{err:#}");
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
async fn store_routing_isolation_and_reopen_identity_stability() {
    // 1) Explicit shared + dedicated stores isolate cases and keep empty store IDs stable on reopen.
    let stores = stores_cfg(
        4,
        vec![store_cfg(0, "explicit"), store_cfg(20, "dedicated")],
    );
    let f = Fixture::with_stores(stores.clone(), evidence_cfg("none"));
    let (shared_e, owned_e) = (f.enroll(10, 100).await, f.enroll(20, 100).await);
    let (shared_p, owned_p) = (
        f.placement(10).await.unwrap(),
        f.placement(20).await.unwrap(),
    );
    f.record_case(&shared_e, 1).await.unwrap();
    f.record_case(&owned_e, 2).await.unwrap();

    let (shared_l, owned_l) = (f.live(&shared_e).await, f.live(&owned_e).await);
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

    let reopened =
        TenantRuntime::open(&f.db, &db_cfg(&f.path), &stores, &evidence_cfg("none")).unwrap();
    let (shared_a, owned_a) = (
        f.placement(10).await.unwrap(),
        f.placement(20).await.unwrap(),
    );
    assert_eq!(shared_p.store_id(), shared_a.store_id());
    assert_eq!(owned_p.store_id(), owned_a.store_id());
    assert_ne!(shared_a.store_id(), owned_a.store_id());
    for (e, subject) in [(shared_e, 3), (owned_e, 4)] {
        reopened.live(e.clone()).await.unwrap();
        let rec = reopened.record_selected_case(e, case_data(subject)).await;
        assert!(rec.unwrap().is_some());
    }
    assert_eq!(
        f.count("guild_store_catalog", "1=1").await,
        2,
        "reopen must not mint catalog identities"
    );
    drop((reopened, f));

    // 2) Implicit default shared store keeps its catalog identity stable across reopen.
    let f = Fixture::new();
    let e = f.enroll(10, 100).await;
    let p = f.placement(10).await.unwrap();
    let reopened = f.reopen_default("none");
    assert_eq!(f.placement(10).await.unwrap().store_id(), p.store_id());
    reopened.live(e).await.unwrap();
    assert_eq!(f.count("guild_store_catalog", "1=1").await, 1);
    drop((reopened, f));

    // 3) Activate follows a persisted catalog placement over initial dedicated config.
    let stores = stores_cfg(4, vec![store_cfg(10, "dedicated")]);
    let f = Fixture::with_stores(stores, evidence_cfg("none"));
    let e = f.enroll(10, 100).await;
    let dedicated_id = f.tenant.store_for_guild(10).unwrap();
    let shared_id = f.tenant.store_for_guild(11).unwrap();
    assert_ne!(dedicated_id, shared_id);
    assert_eq!(f.placement(10).await.unwrap().store_id(), &dedicated_id);
    f.exec_sql(&format!(
        "UPDATE guild_store_placements SET store_id='{}', revision='{:032x}' WHERE guild_id=10",
        shared_id.as_str(),
        9u128
    ))
    .await;
    let scope = f.activate(&e).await.unwrap();
    assert_eq!(scope.placement().store_id(), &shared_id);
    assert_eq!(f.tenant.store_for_guild(10).unwrap(), dedicated_id);
    assert_eq!(f.placement(10).await.unwrap().store_id(), &shared_id);
}

#[tokio::test]
async fn handle_cache_stays_within_configured_bound() {
    let stores = stores_cfg(2, (0..3).map(|i| store_cfg(20 + i, "dedicated")).collect());
    let f = Fixture::with_stores(stores, evidence_cfg("none"));
    for guild in [10, 20, 21, 22] {
        f.enroll(guild, 100).await;
    }
    assert!(f.tenant.cached_handle_count().await <= 2);
    let shared = f.enrollment(10).await.unwrap();
    f.record_case(&shared, 1).await;
}

#[tokio::test]
async fn tenant_access_guards_reject_stale_offline_and_fenced_scopes() {
    let tpl = TenantTemplate::new("none");

    // 1) Stale/replaced membership cannot read, write, or execute case control operations.
    let f = tpl.open();
    let live = f.enroll(10, 100).await;
    let stale_op = db::ControlOp::CleanupEvidence {
        scope: scope_wire(&live),
    };
    f.retire(10, 100).await;
    f.schedule_erasure(&live).await;
    f.drive().await;
    assert!(f.record_case(&live, 1).await.is_none());
    let next = f.enroll(10, 101).await;
    assert_ne!(next.id, live.id);
    f.record_case(&next, 3).await.unwrap();
    let next_live = f.live(&next).await;
    let before = next_live.count().await;
    assert!(before >= 1);
    assert!(f.record_case(&live, 4).await.is_none());
    let err = db::apply_control(&f.db, Some(&f.tenant), stale_op, None)
        .await
        .unwrap_err();
    assert!(
        err.downcast_ref::<db::EnrollmentChanged>().is_some(),
        "{err:#}"
    );
    assert_eq!(next_live.count().await, before);
    drop((next_live, f));

    // 2) Offline store does not yield a live handle or record cases.
    let f = tpl.open();
    let e = f.register_offline(10, StorePolicy::Shared).await;
    let err = f
        .tenant
        .live(e.clone())
        .await
        .err()
        .expect("offline store must fail");
    assert!(matches!(
        err.downcast_ref::<TenantError>(),
        Some(TenantError::Offline)
    ));
    assert!(f.record_case(&e, 1).await.is_none());
    drop(f);

    // 3) Move write fence rejects both fresh live/tenant writes and writes on an already-acquired handle.
    let f = tpl.open();
    let e = f.enroll(10, 100).await;
    let live = f.live(&e).await;
    f.record_case(&e, 1).await.unwrap();
    fence_guild(&f.db, 10).await;

    let live_err = f.tenant.live(e.clone()).await.err().unwrap();
    assert!(
        live_err.downcast_ref::<GuildWriteFenced>().is_some(),
        "{live_err:#}"
    );
    assert!(f.record_case(&e, 2).await.is_none());
    let store_err = live
        .0
        .record_case(live.1, CaseId::new(), case_data(3), case_limits())
        .await
        .unwrap_err();
    assert!(
        store_err.downcast_ref::<GuildWriteFenced>().is_some(),
        "{store_err:#}"
    );
}

#[tokio::test]
async fn erasure_clears_owned_data_and_advances_observation() {
    // 1) Idle tick opens no primary tx; full erasure clears cases/settings/commands and bumps versions.
    let (f, probe) = Fixture::new_with_probe();
    let e = f.enroll(10, 100).await;
    let txs = probe.transactions();
    assert!(!f.drive().await);
    assert_eq!(
        probe.transactions(),
        txs,
        "an idle erasure tick opens no primary snapshot"
    );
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
    drop(f);

    // 2) Active guild directory wipe is refused; moderation-only wipe leaves config/slash revisions intact.
    let f = Fixture::new();
    f.enroll(10, 100).await;
    f.patch_prefix(10, "keep!").await;
    let before = f.versions();
    assert!(
        !db::wipe_departed_directory_guild_data(&f.db, 10)
            .await
            .unwrap()
    );
    assert_eq!(before.config_revision, f.versions().config_revision);
    assert_eq!(f.prefix(10).await, "keep!");

    db::record_ban(&f.db, 20, 99, None, "test").await.unwrap();
    assert!(
        db::wipe_departed_directory_guild_data(&f.db, 20)
            .await
            .unwrap()
    );
    let after = f.versions();
    assert_eq!(before.config_revision, after.config_revision);
    assert_eq!(before.slash_revision, after.slash_revision);
}

#[tokio::test]
async fn erasure_fencing_defers_across_selection_and_core_phases() {
    // 1) Fenced erasure waits without opening primary tx or blocking other guilds.
    let (f, probe) = Fixture::new_with_probe();
    f.enroll(10, 100).await;
    f.enroll(20, 100).await;
    f.retire(10, 100).await;
    fence_guild(&f.db, 10).await;

    let (queries, txs) = (probe.queries(), probe.transactions());
    let first = f.drive().await;
    let second = f.drive().await;
    assert_eq!(
        probe.transactions() - txs,
        0,
        "fenced-only polls must avoid the primary"
    );
    assert_eq!(probe.queries() - queries, 2, "one advisory per poll");
    assert!(!first, "first fenced poll must not keep drain running");
    assert!(!second, "second fenced poll must not keep drain running");

    f.retire(20, 100).await;
    assert!(f.drive().await);
    assert!(!f.queued(20).await);
    f.assert_deferred(10, "after_guild_20_drain").await;

    f.unfence(10).await;
    assert!(f.drive().await);
    assert!(!f.queued(10).await);
    drop(f);

    let tpl = TenantTemplate::new("none");

    // 2) Fence installed after erasure selection defers completion until retry while other guilds drain.
    let f = tpl.open();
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

    f.unfence(10).await;
    f.assert_erased(10, "after_selection").await;
    assert_eq!(f.prefix(10).await, "!");
    drop((live, f));

    // 3) Late fences immediately before each core erasure phase defer cleanly and resume once unfenced.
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
        let f = tpl.open();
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
    let tpl = TenantTemplate::new("none");

    // 1) Rejoin mid-job supersedes directory wipe while retiring old scope.
    let f = tpl.open();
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

    // 2) Stale erasure does not wipe a rejoined guild's directory data and unblocks activation.
    let f = tpl.open();
    let departed = f.enroll(10, 100).await;
    f.record_case(&departed, 9).await;
    let placement = f.placement(10).await.unwrap();
    f.retire(10, 100).await;
    f.schedule_erasure(&departed).await;
    let rejoined = f.enroll_only(10, 101).await;
    assert!(f.activate(&rejoined).await.is_none());
    f.patch_prefix(10, "?").await;
    assert!(f.drive().await);
    assert_eq!(f.prefix(10).await, "?");
    assert_eq!(f.placement(10).await, Some(placement));
    assert!(f.activate(&rejoined).await.is_some());
    drop(f);

    // 3) Placement delete returning 0 rows defers job without losing directory progress.
    let f = tpl.open();
    f.enroll(10, 100).await;
    f.patch_prefix(10, "?").await;
    f.retire(10, 100).await;
    let (placement, version) = (f.placement(10).await, f.config_version().await);
    f.trigger(
        "ignore_placement_delete",
        "BEFORE DELETE ON guild_store_placements",
        "IGNORE",
    )
    .await;
    f.assert_deferred(10, "placement_delete_noop").await;
    assert_eq!(f.placement(10).await, placement);
    assert_eq!(f.prefix(10).await, "!");
    assert_eq!(f.config_version().await, version + 1);
    f.drop_trigger("ignore_placement_delete").await;
    f.assert_erased(10, "placement_delete_noop").await;
    assert_eq!(f.config_version().await, version + 1);
    drop(f);

    // 4) Placement revision mismatch defers erasure until original revision matches.
    let f = tpl.open();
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

    // 5) Core SQL failures at each delete step preserve the queued job and resume cleanly on reopen.
    for table in [
        "guild_settings",
        "guild_store_placements",
        "guild_erasure_jobs",
    ] {
        let f = tpl.open();
        let e = f.enroll(10, 100).await;
        f.patch_prefix(10, "old!").await;
        f.retire(10, 100).await;
        f.schedule_erasure(&e).await;
        let when = format!("BEFORE DELETE ON {table}");
        f.trigger("review_fail", &when, "ABORT,'injected core failure'")
            .await;
        let first = f.tenant.drive_erasure().await.unwrap_err();
        f.drop_trigger("review_fail").await;
        assert!(
            first.to_string().contains("injected core failure"),
            "{table}: {first:#}"
        );
        assert!(f.queued(10).await, "{table}: still queued");
        let reopened = f.reopen_default("none");
        assert!(reopened.drive_erasure().await.unwrap(), "{table}: resumes");
        assert!(!f.queued(10).await, "{table}: dequeued");
        assert!(!reopened.drive_erasure().await.unwrap(), "{table}: idle");
        let next = f.enroll_only(10, 101).await;
        assert!(
            reopened.activate(next).await.unwrap().is_some(),
            "{table}: reactivated"
        );
    }
}

#[tokio::test]
async fn enrollment_retirement_and_activation_lifecycle_matrix() {
    let tpl = TenantTemplate::new("none");

    // 1) Retirement and erasure admission roll back together when queue insert fails.
    let f = tpl.open();
    let e = f.enroll(10, 100).await;
    f.trigger(
        "fail_queue",
        "BEFORE INSERT ON guild_erasure_jobs",
        "ABORT,'queue unavailable'",
    )
    .await;
    assert!(db::retire_guild_enrollment(&f.db, 10, 100).await.is_err());
    assert_eq!(f.enrollment(10).await, Some(e.clone()));
    assert!(!f.queued(10).await);
    f.drop_trigger("fail_queue").await;
    f.retire(10, 100).await;
    assert_eq!(f.next_erasure().await.enrollment, e);
    f.retire(10, 100).await;
    assert!(f.drive().await);
    drop(f);

    // 2) Departure without placement settles directory data atomically during retirement.
    let f = tpl.open();
    let old = f.enroll_only(10, 100).await;
    f.patch_prefix(10, "old!").await;
    db::add_enrolled_warn(&f.db, Some(old.clone()), 99, 42, "private")
        .await
        .unwrap();
    f.trigger(
        "reject_empty_cleanup",
        "BEFORE DELETE ON warns",
        "ABORT,'fixture'",
    )
    .await;
    assert!(db::retire_guild_enrollment(&f.db, 10, 100).await.is_err());
    assert_eq!(f.enrollment(10).await, Some(old.clone()));
    f.drop_trigger("reject_empty_cleanup").await;
    f.retire(10, 100).await;
    assert!(db::list_warns(&f.db, 10, 99).await.unwrap().is_empty());
    assert_ne!(f.prefix(10).await, "old!");
    assert!(f.activate(&old).await.is_none());
    assert!(!f.drive().await);
    assert_eq!(f.count("backup_cleanup_intents", "guild_id=10").await, 0);
    drop(f);

    // 3) Departure recovers partial activation both before and after initial placement binding.
    for bind in [false, true] {
        let f = tpl.open();
        let e = f.enroll_only(10, 100).await;
        let store = f.tenant.store_for_guild(10).unwrap();
        let p = assign_initial_placement(&f.db, 10, store).await.unwrap();
        if bind {
            let handle = f.tenant.handle(p.store_id()).await.unwrap();
            handle.bind_initial_placement(p).await.unwrap();
        }
        f.retire(10, 100).await;
        assert_eq!(f.next_erasure().await.enrollment, e, "bind={bind}: queued");
        f.assert_erased(10, &format!("bind={bind}")).await;
        let next = f.enroll_only(10, 101).await;
        assert!(
            f.activate(&next).await.is_some(),
            "bind={bind}: reactivates"
        );
    }

    // 4) Retirement after activation admission keeps a durable cleanup obligation.
    let f = tpl.open();
    let old = f.enroll_only(10, 100).await;
    let store = f.tenant.store_for_guild(10).unwrap();
    let p = admit_tenant_placement(&f.db, old.clone(), store.clone())
        .await
        .unwrap()
        .unwrap();
    let again = admit_tenant_placement(&f.db, old.clone(), store.clone())
        .await
        .unwrap();
    assert_eq!(again, Some(p.clone()));
    f.retire(10, 100).await;
    let job = f.next_erasure().await;
    assert_eq!((job.enrollment, job.placement), (old.clone(), p));
    assert!(
        admit_tenant_placement(&f.db, old, store)
            .await
            .unwrap()
            .is_none()
    );
    f.assert_erased(10, "admit_obligation").await;
    drop(f);

    // 5) A newer unobserved departure preserves cleanup of the last known membership.
    let f = tpl.open();
    let old = f.enroll(10, 100).await;
    f.retire(10, 101).await;
    assert_eq!(f.next_erasure().await.enrollment, old);
    f.assert_erased(10, "newer_departure").await;
    drop(f);

    // 6) Replacement join preserves displaced cleanup across retirement and process reopen.
    let f = tpl.open();
    let old = f.enroll(10, 100).await;
    f.record_case(&old, 99).await;
    let replacement = f.enroll_only(10, 101).await;
    assert_eq!(f.next_erasure().await.enrollment, old);
    f.retire(10, 101).await;
    assert_eq!(f.next_erasure().await.enrollment, old);
    let reopened = f.reopen_default("none");
    assert!(reopened.drive_erasure().await.unwrap());
    assert!(reopened.activate(replacement).await.unwrap().is_none());
    let newest = f.enroll_only(10, 102).await;
    assert!(reopened.activate(newest).await.unwrap().is_some());
    drop((reopened, f));

    // 7) Stale activation cannot recreate or erase membership across retirement/rejoin stages.
    for stage in 0..3 {
        let f = tpl.open();
        let old = f.enroll_only(10, 100).await;
        if stage > 0 {
            f.activate(&old).await.expect("fixture guild must activate");
        }
        f.retire(10, 100).await;
        if stage > 0 {
            assert!(f.drive().await, "stage={stage}: drive erasure");
        }
        let current = if stage == 2 {
            let current = f.enroll(10, 101).await;
            f.record_case(&current, 1).await;
            Some(current)
        } else {
            None
        };
        assert!(
            f.activate(&old).await.is_none(),
            "stage={stage}: stale activate"
        );
        assert!(!f.queued(10).await, "stage={stage}: no erasure queued");
        assert!(
            f.record_case(&old, 2).await.is_none(),
            "stage={stage}: stale record"
        );
        if let Some(current) = current {
            assert_eq!(
                f.live(&current).await.count().await,
                1,
                "stage={stage}: preserved"
            );
        } else {
            assert!(f.placement(10).await.is_none(), "stage={stage}: unplaced");
        }
    }
}

#[tokio::test]
async fn departed_core_writers_cannot_restore_or_change_replacement_data() {
    let f = Fixture::new();
    let old = f.enroll(10, 100).await;
    let ban = |e, r| db::record_enrolled_ban(&f.db, e, 99, Some(42), r);
    let warn = |e, r| db::add_enrolled_warn(&f.db, e, 99, 42, r);
    let ev = |e, d| db::insert_enrolled_event(&f.db, e, "mod_action", Some(99), Some(42), d);

    ban(Some(old.clone()), "private").await.unwrap();
    f.retire(10, 100).await;
    assert!(f.drive().await);
    let late = serde_json::json!({"reason": "late"});
    for e in [Some(old.clone()), None] {
        assert!(ban(e.clone(), "late").await.is_err());
        assert!(warn(e.clone(), "late").await.is_err());
        assert!(ev(e, &late).await.is_err());
    }
    assert!(db::list_bans(&f.db, 10, 10).await.unwrap().is_empty());

    let cur = f.enroll(10, 101).await;
    ban(Some(cur.clone()), "new").await.unwrap();
    assert!(
        db::mark_enrolled_unbanned(&f.db, Some(old.clone()), 99)
            .await
            .is_err()
    );
    let bans = db::list_enrolled_bans(&f.db, cur.clone(), 10)
        .await
        .unwrap();
    assert_eq!(bans.len(), 1);
    assert!(bans[0].active);

    warn(Some(cur.clone()), "current").await.unwrap();
    assert!(
        db::clear_enrolled_warns(&f.db, Some(old), 99)
            .await
            .is_err()
    );
    assert_eq!(db::list_warns(&f.db, 10, 99).await.unwrap().len(), 1);

    let current_json = serde_json::json!({"reason": "current"});
    ev(Some(cur.clone()), &current_json).await.unwrap();
    db::mark_enrolled_unbanned(&f.db, Some(cur.clone()), 99)
        .await
        .unwrap();
    assert!(!db::list_enrolled_bans(&f.db, cur, 10).await.unwrap()[0].active);
}

#[test]
fn evidence_capture_planning_and_origin_identity() {
    let limits = evidence_limits();
    let file = limits.max_file_bytes;
    for (label, sizes, admitted, invalid, item_limit, byte_limit) in [
        ("ten_small", vec![1u64; 10], 8, 0, 2, 0),
        ("oversize", vec![file + 1], 0, 1, 0, 0),
        ("four_max", vec![file; 4], 4, 0, 0, 0),
        ("five_max", vec![file; 5], 4, 0, 0, 1),
    ] {
        let plan = plan_case_evidence_captures(&sizes, limits);
        assert_eq!(plan.admitted.len(), admitted, "{label}: admitted");
        assert_eq!(plan.skipped_invalid, invalid, "{label}: skipped_invalid");
        assert_eq!(plan.skipped_item_limit, item_limit, "{label}: item_limit");
        assert_eq!(plan.skipped_byte_limit, byte_limit, "{label}: byte_limit");
    }

    let origin = default_origin();
    let first = attachment_evidence_id(&origin).unwrap();
    assert_eq!(first, attachment_evidence_id(&origin).unwrap());
    let diff = EvidenceOrigin {
        attachment_id: 4,
        ..origin
    };
    assert_ne!(first, attachment_evidence_id(&diff).unwrap());
    let zero = EvidenceOrigin {
        channel_id: 0,
        ..origin
    };
    assert!(attachment_evidence_id(&zero).is_err());
}

#[tokio::test]
async fn evidence_cleanup_pending_and_blocked_erasure_progress() {
    let tpl = TenantTemplate::new("none");

    // 1) Disabled evidence backend keeps stored evidence cleanup pending and skips attachment capture.
    let f = tpl.open();
    let e = f.enroll(10, 100).await;
    let (live, case, id) = f
        .seed_evidence(&e, 1, CaseId::new(), Some(stored_capture()))
        .await;
    live.remove(&case).await;
    assert!(f.cleanup_ev(&live).await.is_err());
    assert_ne!(live.ev_state(&case, &id).await, EvidenceState::Erased);
    let case2 = f.record_created(&e, 99).await;
    let cap = f.capture_attach(
        &e,
        &case2,
        default_origin(),
        Path::new("/missing-capture-source"),
    );
    assert!(cap.await.unwrap().is_none());
    drop((live, f));

    // 2) A guild blocked by uncleaned evidence or an offline store does not stall other guilds across restart.
    for offline in [false, true] {
        let f = tpl.open();
        if offline {
            f.register_offline(10, StorePolicy::Dedicated { guild_id: 10 })
                .await;
        } else {
            let old = f.enroll(10, 100).await;
            f.seed_evidence(&old, 1, CaseId::new(), Some(stored_capture()))
                .await;
        }
        let healthy = f.enroll(20, 100).await;
        f.record_case(&healthy, 2).await;
        f.retire(10, 100).await;
        f.retire(20, 100).await;
        assert!(
            f.tenant.drive_erasure().await.is_err(),
            "offline={offline}: blocked"
        );

        let reopened = f.reopen_default("none");
        assert!(
            reopened.drive_erasure().await.is_err(),
            "offline={offline}: retries 10"
        );
        assert!(
            reopened.drive_erasure().await.unwrap(),
            "offline={offline}: drains 20"
        );
        assert!(!f.queued(20).await, "offline={offline}: 20 dequeued");
        assert!(
            f.placement(20).await.is_none(),
            "offline={offline}: 20 unplaced"
        );
        assert!(f.queued(10).await, "offline={offline}: 10 still queued");
        let rejoined = f.enroll_only(20, 101).await;
        assert!(
            reopened.activate(rejoined).await.unwrap().is_some(),
            "offline={offline}: 20 rejoins"
        );

        let lower = f.enroll_only(5, 100).await;
        reopened
            .activate(lower)
            .await
            .unwrap()
            .expect("fixture guild must activate");
        f.retire(5, 100).await;
        assert!(
            reopened.drive_erasure().await.unwrap(),
            "offline={offline}: wraps to 5"
        );
        assert!(
            f.placement(5).await.is_none(),
            "offline={offline}: 5 unplaced"
        );
        assert!(
            reopened.drive_erasure().await.is_err(),
            "offline={offline}: retries durable 10"
        );
        assert!(f.queued(10).await, "offline={offline}: 10 durable");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn local_evidence_capture_retry_discard_and_cancelled_cleanup() {
    let local_tpl = TenantTemplate::new("local");

    // 1) Cancelled capture cleanup settles on local backend, stays pending on none, and survives restart.
    for backend in ["local", "none"] {
        let f = if backend == "local" {
            local_tpl.open()
        } else {
            Fixture::new()
        };
        let e = f.enroll(10, 100).await;
        let storage_id = f.storage_id().await;
        let (live, case, id) = f.seed_evidence(&e, 99, storage_id, None).await;
        live.remove(&case).await;

        let cleanup = f.cleanup_ev(&live).await;
        let state = live.ev_state(&case, &id).await;
        if backend == "local" {
            cleanup.unwrap();
            assert_eq!(state, EvidenceState::Erased, "{backend}: erased");
        } else {
            assert!(cleanup.is_err(), "{backend}: cleanup errs");
            assert_eq!(
                state,
                EvidenceState::Capturing,
                "{backend}: stays capturing"
            );
        }
        f.retire(10, 100).await;
        let reopened = f.reopen_default(backend);
        if backend == "local" {
            assert!(
                reopened.drive_erasure().await.unwrap(),
                "{backend}: completes"
            );
            assert!(!f.queued(10).await, "{backend}: dequeued");
        } else {
            assert!(
                reopened.drive_erasure().await.is_err(),
                "{backend}: stays blocked"
            );
            assert!(f.queued(10).await, "{backend}: still queued");
        }
    }

    // 2) Selected attachment capture stores bytes, skips duplicate retries, and stops after erasure.
    let mut f = local_tpl.open();
    let e = f.enroll(10, 100).await;
    let case = f.record_created(&e, 99).await;
    let origin = default_origin();
    let ev_id = attachment_evidence_id(&origin).unwrap();
    let path = f.write_temp_file("attach-src", b"abc");

    let first = f
        .capture_attach(&e, &case, origin.clone(), &path)
        .await
        .unwrap();
    assert_eq!(first, Some(EvidenceState::Available));
    let (avail_origin, bytes) = f.read_ev(&e, &case, &ev_id).await;
    assert_eq!(bytes, b"abc");
    assert_eq!(avail_origin, origin);
    assert_eq!(
        f.capture_attach(&e, &case, origin, &path).await.unwrap(),
        None
    );
    assert_eq!(f.read_ev(&e, &case, &ev_id).await.1, b"abc");

    f.retire(10, 100).await;
    f.schedule_erasure(&e).await;
    f.drive().await;
    let next_origin = EvidenceOrigin {
        channel_id: 4,
        message_id: 5,
        attachment_id: 6,
    };
    assert!(
        f.capture_attach(&e, &case, next_origin, &path)
            .await
            .unwrap()
            .is_none()
    );
    drop(f);

    // 3) Discarded reservation surfaces a clear error rather than recapturing.
    let mut f = local_tpl.open();
    let e = f.enroll(10, 100).await;
    let case = f.record_created(&e, 99).await;
    let origin = default_origin();
    let ev_id = attachment_evidence_id(&origin).unwrap();
    let live = f.live(&e).await;
    let storage_id = f.storage_id().await;
    live.reserve_ev(&case, &ev_id, storage_id, Some(EvidenceCapture::Discarded))
        .await;
    let path = f.write_temp_file("attach-discarded", b"abc");
    let err = f
        .capture_attach(&e, &case, origin, &path)
        .await
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("attachment evidence origin was discarded and cannot be recaptured")
    );
}

#[tokio::test]
async fn missing_owned_resources_fail_closed_without_recreating_proof() {
    // 1) Missing or empty replacement owned guild store cannot stand in as erasure proof.
    let f = Fixture::new();
    let e = f.enroll(10, 100).await;
    f.record_case(&e, 99).await;
    f.retire(10, 100).await;
    let guild = sidecar(&f.path, ".guild.db");
    let saved = guild.with_extension("saved");
    f.tenant.inner.handles.lock().await.map.clear();
    std::fs::rename(&guild, &saved).unwrap();

    assert!(f.try_reopen("none").is_err());
    assert!(!guild.exists(), "missing database must stay missing");
    std::fs::File::create(&guild).unwrap();
    assert!(
        f.try_reopen("none").is_err(),
        "empty replacement is not cleanup proof"
    );
    remove_sqlite(&guild);

    assert!(f.queued(10).await);
    assert!(f.placement(10).await.is_some());
    std::fs::rename(&saved, &guild).unwrap();
    let reopened = f.reopen_default("none");
    assert!(reopened.drive_erasure().await.unwrap());
    assert!(!f.queued(10).await);
    drop((reopened, f));

    // 2) Missing or empty replacement local evidence root fails closed until the original is restored.
    #[cfg(unix)]
    {
        use crate::evidence_transfer::{EvidenceTarget, EvidenceUpload};
        use std::io::Cursor;
        use std::os::unix::fs::DirBuilderExt;

        let f = Fixture::with_stores(Default::default(), evidence_cfg("local"));
        let e = f.enroll(10, 100).await;
        let live = f.live(&e).await;
        let (case, ev_id) = (CaseId::new(), CaseId::new());
        live.record(&case, case_data(99)).await;
        let storage_id = f.storage_id().await;
        let local = f.tenant.local_evidence().expect("local evidence backend");
        let target = EvidenceTarget {
            scope: live.1.clone(),
            case_id: case.clone(),
            evidence_id: ev_id.clone(),
        };
        let request = EvidenceRequest {
            storage_id,
            bytes: 3,
            origin: default_origin(),
        };
        let upload = EvidenceUpload {
            target,
            request,
            limits: evidence_limits(),
        };
        let state = local
            .capture(live.0.clone(), upload, Cursor::new(b"abc".to_vec()))
            .await
            .unwrap();
        assert_eq!(state, EvidenceState::Available);
        let visible = live
            .0
            .available_case_evidence(live.1.clone(), case.clone(), ev_id.clone())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            local.read_available(&visible.job, &visible.sha256).unwrap(),
            b"abc"
        );
        let data_rel = Path::new(&visible.job.object_key).with_extension("data");

        let root = sidecar(&f.path, ".evidence");
        let saved = root.with_extension("saved");
        f.tenant.inner.handles.lock().await.map.clear();
        std::fs::rename(&root, &saved).unwrap();

        assert!(
            f.try_reopen("local").is_err(),
            "missing owned evidence must fail closed"
        );
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&root)
            .unwrap();
        assert!(
            f.try_reopen("local").is_err(),
            "empty replacement is not cleanup proof"
        );
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(std::fs::read(saved.join(data_rel)).unwrap(), b"abc");

        std::fs::rename(&saved, &root).unwrap();
        let reopened = f.reopen_default("local");
        let (store, scope) = reopened.live(e).await.unwrap();
        let live2 = Live(store, scope);
        live2.remove(&case).await;
        assert!(
            reopened
                .cleanup_owned_evidence(&live2.0, &live2.1)
                .await
                .is_ok()
        );
        assert_eq!(live2.ev_state(&case, &ev_id).await, EvidenceState::Erased);
    }
}

#[tokio::test]
async fn tenant_settings_notes_and_source_linking() {
    let tpl = TenantTemplate::new("none");

    // 1) Settings revisions compose across case-delete-role and log-channel edits.
    let f = tpl.open();
    let e = f.enroll(10, 100).await;
    let live = f.live(&e).await;
    let initial = live.0.tenant_settings(live.1.clone()).await.unwrap();
    let roles = live
        .0
        .set_case_delete_roles(live.1.clone(), &initial.revision, vec![1])
        .await
        .unwrap();
    let logs = live
        .0
        .set_log_channel(live.1.clone(), &roles, "member_ban", Some(123))
        .await
        .unwrap();
    let fetched = live.0.tenant_settings(live.1.clone()).await.unwrap();
    assert_eq!(fetched.revision, logs);
    assert_eq!(fetched.case_delete_roles, vec![1]);
    assert!(
        live.0
            .set_case_delete_roles(live.1.clone(), &roles, vec![2])
            .await
            .is_err()
    );
    let next = live
        .0
        .set_case_delete_roles(live.1.clone(), &fetched.revision, vec![2])
        .await
        .unwrap();
    assert_eq!(
        live.0
            .set_case_delete_roles(live.1.clone(), &next, vec![2])
            .await
            .unwrap(),
        next
    );
    assert!(
        live.0
            .set_log_channel(live.1.clone(), &next, "member_ban", Some(124))
            .await
            .is_ok()
    );
    drop((live, f));

    // 2) Concurrent and repeated note intents keep one entry and original timestamp, rejecting conflicts.
    let f = tpl.open();
    let e = f.enroll(10, 100).await;
    let live = f.live(&e).await;
    let (case, id) = (CaseId::new(), CaseId::new());
    live.record(&case, case_data(99)).await;
    let note = |eid: CaseId, actor, body: &str| {
        live.0.append_case_note(
            live.1.clone(),
            case.clone(),
            eid,
            actor,
            body.into(),
            history_limits(),
        )
    };
    let (a, b) = tokio::join!(
        note(id.clone(), Some(42), "note"),
        note(id.clone(), Some(42), "note")
    );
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
    let original = live.hist_entry(&case, &id).await;
    assert!(matches!(
        note(id.clone(), Some(42), "note").await.unwrap(),
        AppendCaseHistory::Existing(_)
    ));
    assert_eq!(live.hist_entry(&case, &id).await, original);
    assert!(note(id.clone(), Some(42), "changed").await.is_err());
    assert!(note(id, Some(43), "note").await.is_err());
    note(CaseId::new(), Some(42), "note").await.unwrap();
    assert_eq!(live.hist_len(&case).await, 2);
    drop((live, f));

    // 3) Linking a Discord audit source binds the supplied application case identity.
    let f = tpl.open();
    let e = f.enroll(10, 100).await;
    let app_src = CaseSource::Application {
        operation_id: CaseId::new(),
    };
    let audit_src = CaseSource::DiscordAudit { entry_id: 44 };
    let data = CaseData {
        source: app_src.clone(),
        action: CaseAction::Ban,
        ..case_data(1)
    };
    let case_id = match f
        .tenant
        .record_selected_case(e.clone(), data)
        .await
        .unwrap()
        .unwrap()
    {
        RecordCase::Created(id) | RecordCase::Existing(id) => id,
        RecordCase::Removed(_) => panic!("expected a live case"),
    };
    let linked = f
        .tenant
        .link_selected_source(e.clone(), case_id.clone(), app_src, audit_src.clone())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(linked, LinkCaseSource::Linked(_)));
    let live = f.live(&e).await;
    let found = live
        .0
        .case_for_source(live.1, audit_src)
        .await
        .unwrap()
        .unwrap();
    assert_eq!((found.id, found.removed), (case_id, false));
}

#[tokio::test]
async fn ban_reason_case_history_and_crash_recovery() {
    let tpl = TenantTemplate::new("none");
    let ban_case = |subject, source| CaseData {
        action: CaseAction::Ban,
        source,
        ..case_data(subject)
    };
    let check_corr = |entry: &CaseHistoryData, want: &str, prev: &str| {
        let CaseHistoryBody::Correction {
            outcome,
            reason,
            explanation,
        } = &entry.body
        else {
            panic!("{entry:?}");
        };
        assert_eq!(*outcome, None);
        assert_eq!(*reason, Some(CaseReasonCorrection::Set(want.into())));
        assert!(explanation.contains(prev), "{explanation}");
    };

    // 1) Queued, manual-audit, and unlinked ban reason edits route to the right linked case history.
    let f = tpl.open();
    let e = f.enroll(10, 100).await;
    let live = f.live(&e).await;
    let (op_id, queued, old_manual, manual) =
        (CaseId::new(), CaseId::new(), CaseId::new(), CaseId::new());
    let app_src = CaseSource::Application {
        operation_id: op_id.clone(),
    };
    for (id, subject, src) in [
        (&queued, 99, app_src),
        (&old_manual, 98, CaseSource::DiscordAudit { entry_id: 554 }),
        (&manual, 98, CaseSource::DiscordAudit { entry_id: 555 }),
    ] {
        live.record(id, ban_case(subject, src)).await;
    }
    let queued_ban = f.insert_ban(99, "raid", true, Some(op_id.into())).await;
    let old_ban = f.insert_ban(98, "raid", false, None).await;
    let manual_ban = f.insert_ban(98, "raid", true, None).await;
    let unlinked_ban = f.insert_ban(97, "raid", true, None).await;
    for (ban_id, audit_id) in [(old_ban, "554"), (manual_ban, "555")] {
        f.exec_sql(&format!(
            "INSERT INTO events (guild_id,event_type,user_id,data,created_at)
             VALUES (10,'member_ban',98,'{{\"ban_id\":{ban_id},\"audit_entry_id\":\"{audit_id}\"}}','2020-01-01T00:00:00+00:00')"
        ))
        .await;
    }

    let edit = |ban, reason| f.edit_ban(&e, ban, 43, reason);
    edit(queued_ban, "raid account").await.unwrap();
    let entries = live.hist(&queued).await;
    assert_eq!(entries.len(), 1, "each edit is one case history entry");
    assert_eq!(entries[0].actor_id, Some(43), "who");
    assert!(entries[0].recorded_at_ms > 1, "when");
    check_corr(&entries[0], "raid account", "Previous reason: raid");

    let dup = edit(queued_ban, "raid account").await.unwrap();
    assert!(matches!(dup, db::ControlReply::Unchanged { .. }));
    assert_eq!(live.hist_len(&queued).await, 1);
    edit(queued_ban, "raid bot").await.unwrap();
    let entries = live.hist(&queued).await;
    assert_eq!(entries.len(), 2);
    check_corr(&entries[1], "raid bot", "Previous reason: raid account");
    let orig = live
        .0
        .case(live.1.clone(), queued.clone(), case_limits())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        orig.reason.as_deref(),
        Some("test"),
        "case keeps original reason"
    );

    edit(manual_ban, "phishing").await.unwrap();
    assert_eq!(live.hist_len(&manual).await, 1);
    assert_eq!(live.hist_len(&old_manual).await, 0);
    edit(old_ban, "prior raid").await.unwrap();
    let old_hist = live.hist(&old_manual).await;
    assert_eq!(old_hist.len(), 1);
    check_corr(&old_hist[0], "prior raid", "Previous reason: raid");
    assert_eq!(live.hist_len(&manual).await, 1);

    edit(unlinked_ban, "spam").await.unwrap();
    assert_eq!(live.hist_len(&queued).await, 2);
    assert_eq!(live.hist_len(&old_manual).await, 1);
    assert_eq!(live.hist_len(&manual).await, 1);
    let (count, edited_ban, reason) =
        f.db.with_conn(|conn| {
            conn.query_row(
                "SELECT COUNT(*), json_extract(data, '$.ban_id'), json_extract(data, '$.reason') \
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
    drop((live, f));

    // 2) History recovery replays missed tenant appends and missed core acknowledgments without duplication.
    let f = tpl.open();
    let e = f.enroll(10, 100).await;
    let live = f.live(&e).await;
    let (op_id, case) = (CaseId::new(), CaseId::new());
    let src = CaseSource::Application {
        operation_id: op_id.clone(),
    };
    live.record(&case, ban_case(99, src)).await;
    let ban_id = f.insert_ban(99, "original", true, Some(op_id.into())).await;
    let edit = |actor, reason| f.edit_ban(&e, ban_id, actor, reason);
    let recover = || async {
        let mut cursor = 0;
        db::recover_pending_ban_reason_history(&f.db, &f.tenant, &mut cursor)
            .await
            .unwrap();
    };
    let latest_edited = || async {
        db::list_bans(&f.db, 10, 10).await.unwrap()[0]
            .edited_reason
            .clone()
    };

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
    let err = edit(43, "A").await.unwrap_err();
    assert!(err.to_string().contains("injected history outage"));
    let (event_id, actor, at): (i64, Option<i64>, String) = f
        .db
        .with_conn(|c| {
            c.query_row(
                "SELECT id,actor_id,created_at FROM events WHERE guild_id=10 AND event_type='ban_reason_edit' ORDER BY id LIMIT 1",
                (),
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
        })
        .await
        .unwrap();
    fault
        .execute_batch("DROP TRIGGER fail_reason_history")
        .await
        .unwrap();
    edit(44, "B").await.unwrap();

    recover().await;
    let entry_id = CaseId::try_from(format!(
        "{:016x}{:016x}",
        0xba7e_ed17_0000_0001u64, event_id as u64
    ))
    .unwrap();
    let recovered = live
        .hist_entry(&case, &entry_id)
        .await
        .expect("committed A event must reach linked case history despite B");
    assert_eq!(recovered.actor_id, actor);
    assert_eq!(
        recovered.recorded_at_ms,
        chrono::DateTime::parse_from_rfc3339(&at)
            .unwrap()
            .timestamp_millis()
    );
    check_corr(&recovered, "A", "Previous reason: original");
    assert_eq!(
        f.count("events", "guild_id=10 AND event_type='ban_reason_edit'")
            .await,
        2,
        "recovery creates no new edit"
    );
    assert_eq!(latest_edited().await.as_deref(), Some("B"));
    assert_eq!(live.hist_len(&case).await, 2);
    assert!(matches!(
        edit(44, "B").await.unwrap(),
        db::ControlReply::Unchanged { .. }
    ));
    recover().await;
    assert_eq!(live.hist_len(&case).await, 2);

    // Tenant append commits while core acknowledgment fails; recovery replays and clears marker.
    f.trigger(
        "fail_history_ack",
        "BEFORE UPDATE ON events WHEN OLD.event_type='ban_reason_edit' AND json_type(OLD.data,'$.case_history')='object' AND json_type(NEW.data,'$.case_history') IS NULL",
        "ABORT,'injected history acknowledgment outage'",
    )
    .await;
    let ack_err = edit(45, "C").await.unwrap_err();
    assert!(
        ack_err
            .to_string()
            .contains("injected history acknowledgment outage")
    );
    let pending_cond = "event_type='ban_reason_edit' AND json_type(data,'$.case_history')='object'";
    assert_eq!(
        f.count("events", pending_cond).await,
        1,
        "C stays owned until ack"
    );
    f.drop_trigger("fail_history_ack").await;
    recover().await;
    assert_eq!(
        live.hist_len(&case).await,
        3,
        "ack recovery must not duplicate C"
    );
    assert_eq!(f.count("events", "event_type='ban_reason_edit'").await, 3);
    assert_eq!(f.count("events", pending_cond).await, 0);
    assert_eq!(latest_edited().await.as_deref(), Some("C"));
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
    let path = tmp_path("evidence_retry");
    let writer = Db::open(&path, 2).unwrap();
    let cfg = db_cfg(&path);
    drop(TenantRuntime::open(&writer, &cfg, &Default::default(), &evidence_cfg("none")).unwrap());
    let reader = Db::open_with(crate::db::DbOpenOptions {
        path: path.clone(),
        url: String::new(),
        token: String::new(),
        pool_size: 2,
        migrate: false,
        read_only: true,
        default_prefix: "!".into(),
        retention_days: 7,
    })
    .unwrap();
    assert!(reader.is_read_only());
    let reader_tenant =
        TenantRuntime::open(&reader, &cfg, &Default::default(), &evidence_cfg("local")).unwrap();
    assert!(
        !reader_tenant.evidence_enabled(),
        "evidence stays closed until the storage id exists"
    );
    let id = CaseId::try_from(db::evidence_storage_id(&writer, "").await.unwrap()).unwrap();
    crate::evidence_transfer::LocalEvidenceStore::initialize(
        sidecar(&path, ".evidence"),
        id,
        65536,
    )
    .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let mut retry = tokio::time::interval(evidence_retry_cap());
        retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        while !reader_tenant.evidence_enabled() {
            retry.tick().await;
        }
    })
    .await
    .expect("the reader must open evidence once the writer initializes it");
    drop((reader_tenant, reader, writer));
    remove_sqlite(&path);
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
    let path = tmp_path("tenant");
    let db = {
        let _guard = db::enter_startup_probe(Some(core_probe.clone()));
        Db::open(&path, 2).unwrap()
    };
    let guild_probe = Arc::new(db::StartupProbe::default());
    let tenant = {
        let _guard = db::enter_startup_probe(Some(guild_probe.clone()));
        let cfg = db_cfg(&path);
        TenantRuntime::open(&db, &cfg, &Default::default(), &evidence_cfg("none")).unwrap()
    };
    let f = Fixture {
        db,
        path,
        tenant,
        extra_stores: Vec::new(),
        extra_files: Vec::new(),
    };
    assert_eq!(
        f.tenant.cached_handle_count().await,
        1,
        "startup should retain the already-opened shared guild store handle"
    );
    let e = f.enroll(77, 100).await;
    assert!(
        f.tenant.inner.locks.lock().is_empty(),
        "activate must release idle per-guild lock entries"
    );
    let (core_before, guild_before) = (core_probe.transactions(), guild_probe.transactions());
    let _ = f.live(&e).await;
    assert_eq!(
        core_probe.transactions() - core_before,
        1,
        "live must check write fence and placement in one core snapshot tx"
    );
    assert_eq!(
        guild_probe.transactions() - guild_before,
        1,
        "live must reuse the startup-cached guild handle for one check"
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
    let with_raw = |action: &dyn Fn(&crate::db_compat::Connection)| {
        let rt = crate::db_compat::DbRuntime::new().unwrap();
        let db = Arc::new(
            rt.block_on(libsql::Builder::new_local(&foreign).build())
                .unwrap(),
        );
        let conn =
            crate::db_compat::Connection::from_database(Arc::clone(&db), rt.clone()).unwrap();
        action(&conn);
    };
    with_raw(&|c| {
        c.execute_batch("PRAGMA journal_mode=DELETE;").unwrap();
        c.execute_batch_bounded("CREATE TABLE unrelated(x INTEGER);", 1024 * 1024)
            .unwrap();
    });
    let reg = StoreRegistration::from_parts(
        StoreId::parse("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa").unwrap(),
        StorePolicy::Shared,
    );
    let err = GuildDataStore::open_checked(local_store_opts(foreign.clone()), reg, true, || Ok(()))
        .err()
        .expect("foreign SQLite file must be rejected");
    assert!(
        err.to_string().contains("not a jModGuard guild store"),
        "unexpected error: {err:#}"
    );
    with_raw(&|c| {
        let mode: String = c
            .query_row("SELECT journal_mode FROM pragma_journal_mode", (), |r| {
                Ok(r.get(0)?)
            })
            .unwrap();
        assert_eq!(
            mode.to_ascii_lowercase(),
            "delete",
            "rejected foreign database must not be switched to WAL"
        );
    });
    let _ = std::fs::remove_dir_all(&dir);
}

mod user_erasure {
    use super::*;
    use crate::db::guild_data::{
        DeletionError, DeletionOrigin, DeletionRequest, DeletionState, DeletionStep,
        VerificationMethod,
    };

    const SUBJECT: i64 = 4_242_424_242;
    const MODERATOR: i64 = 555_000_222;

    struct Req<'a> {
        f: &'a Fixture,
        e: &'a GuildEnrollment,
        origin: DeletionOrigin,
        id: CaseId,
    }

    impl<'a> Req<'a> {
        async fn seed(
            f: &'a Fixture,
            e: &'a GuildEnrollment,
            origin: DeletionOrigin,
        ) -> (Self, Live) {
            let live = f.live(e).await;
            let id = CaseId::new();
            live.0
                .create_deletion_request(live.1.clone(), origin, id.clone(), SUBJECT, MODERATOR, 1)
                .await
                .unwrap();
            (Self { f, e, origin, id }, live)
        }

        async fn step(
            &self,
            step: DeletionStep,
            now_ms: i64,
            expect_subject: Option<i64>,
        ) -> Result<Option<DeletionRequest>> {
            let input = crate::tenant::DeletionStepInput {
                origin: self.origin,
                id: self.id.clone(),
                step,
                actor: MODERATOR,
                now_ms,
                expect_subject,
            };
            self.f
                .tenant
                .step_deletion_request(self.e.clone(), input)
                .await
        }

        async fn confirm(f: &'a Fixture, e: &'a GuildEnrollment) -> Self {
            let (req, _) = Self::seed(f, e, DeletionOrigin::Guild).await;
            for s in [
                DeletionStep::Verify(VerificationMethod::DiscordDm),
                DeletionStep::Confirm,
            ] {
                req.step(s, 1, None).await.unwrap();
            }
            assert_eq!(db::pending_user_erasures(&f.db).await.unwrap().len(), 1);
            req
        }

        async fn drive_quiet(&self) {
            self.f.tenant.drive_user_erasures(&|_, _| {}).await.unwrap();
        }

        async fn state(&self) -> DeletionRequest {
            let live = self.f.live(self.e).await;
            live.0
                .deletion_request(live.1, self.origin, self.id.clone(), 1)
                .await
                .unwrap()
                .unwrap()
        }
    }

    async fn remaining_guild(live: &Live) -> usize {
        live.0
            .deletion_requests(live.1.clone(), DeletionOrigin::Guild, 0)
            .await
            .unwrap()
            .len()
    }

    #[tokio::test]
    async fn drive_erases_guild_mirrors_handles_attention_and_deduplicates_audit() {
        let tpl = TenantTemplate::new("none");

        // 1) Confirmed request erases only the target guild and its core mirrors while retaining active bans.
        let f = tpl.open();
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
        let req = Req::confirm(&f, &ours).await;
        let forgotten = parking_lot::Mutex::new(Vec::new());
        f.tenant
            .drive_user_erasures(&|g, s| forgotten.lock().push((g, s)))
            .await
            .unwrap();

        let done = req.state().await;
        assert_eq!(done.state, DeletionState::Complete, "{done:?}");
        assert_eq!(done.subject_id, None);
        assert_eq!(
            (done.result.cases_redacted, done.result.retained_active_bans),
            (1, 1)
        );
        assert_eq!(*forgotten.lock(), vec![(10, SUBJECT)]);
        assert!(db::pending_user_erasures(&f.db).await.unwrap().is_empty());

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
        drop(f);

        // 2) An audit row naming the requester in both actor_id and data counts as one core record.
        let f = tpl.open();
        let ours = f.enroll(10, 100).await;
        f.exec_sql(&format!(
            "INSERT INTO events(guild_id,event_type,user_id,actor_id,data,created_at)
             VALUES(10,'note',79,{SUBJECT},'{{\"by\":\"{SUBJECT}\"}}','now')"
        ))
        .await;
        let req = Req::confirm(&f, &ours).await;
        req.drive_quiet().await;
        let done = req.state().await;
        assert_eq!(done.state, DeletionState::Complete);
        assert_eq!(done.result.core_records, 1);
        assert_eq!(
            f.count(
                "events",
                "actor_id IS NULL AND json_extract(data,'$.by')='[removed]'"
            )
            .await,
            1
        );
        drop(f);

        // 3) Pending evidence cleanup pauses in Attention until deleted, then retry finishes cleanly.
        let f = tpl.open();
        let ours = f.enroll(10, 100).await;
        let (live, case, ev) = f
            .seed_evidence(&ours, SUBJECT, CaseId::new(), Some(stored_capture()))
            .await;
        f.exec_sql(&format!(
            "INSERT INTO bans(guild_id,user_id,moderator_id,created_at,active,expires_at)
             VALUES(10,{SUBJECT},{MODERATOR},'now',1,NULL)"
        ))
        .await;
        let req = Req::confirm(&f, &ours).await;
        req.drive_quiet().await;
        let stopped = req.state().await;
        assert_eq!(stopped.state, DeletionState::Attention);
        assert_eq!(
            stopped.attention.as_deref(),
            Some("evidence_cleanup_pending")
        );
        assert_eq!(stopped.subject_id, Some(SUBJECT));
        assert_eq!(stopped.result.cases_redacted, 1);

        assert!(
            live.0
                .confirm_evidence_deleted(live.1, case, ev)
                .await
                .unwrap()
        );
        assert!(db::pending_user_erasures(&f.db).await.unwrap().is_empty());
        req.step(DeletionStep::Retry, 2, None).await.unwrap();
        req.drive_quiet().await;
        let done = req.state().await;
        assert_eq!(done.state, DeletionState::Complete);
        assert_eq!(done.attempts, 1, "a retry restarts the attempt count");
        assert_eq!(done.result.cases_redacted, 1, "retry does not count twice");
        assert_eq!(done.result.retained_active_bans, 1);
        let cond = format!("guild_id=10 AND user_id={SUBJECT} AND active=1");
        assert_eq!(f.count("bans", &cond).await, 1);
    }

    #[tokio::test]
    async fn subject_lock_guard_and_retention_pruning() {
        let tpl = TenantTemplate::new("none");

        // 1) A step expecting another account is refused under the guild lock without queueing.
        let f = tpl.open();
        let e = f.enroll(10, 100).await;
        let (req, _) = Req::seed(&f, &e, DeletionOrigin::Operator).await;
        req.step(
            DeletionStep::Verify(VerificationMethod::DiscordDm),
            1,
            Some(SUBJECT),
        )
        .await
        .unwrap();
        let refused = req
            .step(DeletionStep::Confirm, 1, Some(SUBJECT + 1))
            .await
            .unwrap_err();
        assert!(matches!(
            refused.downcast_ref(),
            Some(DeletionError::Conflict)
        ));
        assert!(db::pending_user_erasures(&f.db).await.unwrap().is_empty());
        let queued = req
            .step(DeletionStep::Confirm, 1, Some(SUBJECT))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(queued.state, DeletionState::Queued);
        drop(f);

        // 2) Expired unconfirmed requests are pruned even in guilds with no new requests.
        let f = tpl.open();
        let ours = f.enroll(10, 100).await;
        let (_, live) = Req::seed(&f, &ours, DeletionOrigin::Guild).await;
        assert!(
            f.tenant
                .prune_user_erasure_requests(None)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(remaining_guild(&live).await, 0, "expired row is gone");
        drop((live, f));

        // 3) One failing guild during retention sweep does not prevent sweeping later guilds.
        struct ResetOutage;
        impl Drop for ResetOutage {
            fn drop(&mut self) {
                super::super::user_erasure::PRUNE_OUTAGE_GUILD
                    .store(0, std::sync::atomic::Ordering::Relaxed);
            }
        }
        let f = tpl.open();
        let mut lives = Vec::new();
        for guild in [61, 62] {
            let e = f.enroll(guild, 100).await;
            lives.push(Req::seed(&f, &e, DeletionOrigin::Guild).await.1);
        }
        super::super::user_erasure::PRUNE_OUTAGE_GUILD
            .store(61, std::sync::atomic::Ordering::Relaxed);
        let _reset = ResetOutage;
        let mut retries = Vec::new();
        for size in [1, 64] {
            let mut guilds = vec![999; size];
            retries.push(f.tenant.prune_user_erasure_requests(Some(&guilds)).await);
            guilds[size - 1] = 61;
            retries.push(f.tenant.prune_user_erasure_requests(Some(&guilds)).await);
        }
        let before_full_sweep = remaining_guild(&lives[1]).await;
        let failed = f.tenant.prune_user_erasure_requests(None).await;
        drop(_reset);
        for (result, expected) in retries.into_iter().zip([&[][..], &[61], &[], &[61]]) {
            assert_eq!(result.unwrap(), expected);
        }
        assert_eq!(before_full_sweep, 1, "the retry lists excluded guild 62");
        assert_eq!(failed.unwrap(), [61]);
        assert_eq!(remaining_guild(&lives[1]).await, 0, "later guild is swept");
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
        TenantRuntime::open(&new_db, &cfg, &Default::default(), &evidence_cfg("none")).unwrap();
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
