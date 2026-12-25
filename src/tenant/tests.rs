use super::*;
use crate::config::{DbConfig, EvidenceConfig, GuildStoreConfig, GuildStoresConfig};
use crate::db::guild_data::{
    AppendCaseHistory, CaseAction, CaseData, CaseEvidence, CaseHistoryBody, CaseHistoryData,
    CaseId, CaseOutcome, CaseReasonCorrection, CaseSource, EvidenceCapture, EvidenceOrigin,
    EvidenceRequest, EvidenceState, RecordCase,
};
use crate::db::guild_stores::{GuildPlacement, assign_initial_placement, guild_placement};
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

#[tokio::test]
async fn note_intent_retries_keep_one_entry_and_original_timestamp() {
    let tpl = TenantTemplate::new("none");

    // Concurrent and repeated note intents keep one entry and original timestamp, rejecting conflicts.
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
        DeletionOrigin, DeletionRequest, DeletionState, DeletionStep, VerificationMethod,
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
