use super::engine::{RESTORE_TEST_HOOKS, RestoreTestHooks, journal_dir_of, parse_journal_file};
use super::*;
use crate::backup::crypto::{
    ArchiveFrameReader, ArchiveFrameWriter, TAG_DB_PART_END, TAG_DB_ROW_BATCH, TAG_DB_SCHEMA,
    TAG_DB_SEQUENCES, TAG_EVIDENCE_CHUNK, TAG_EVIDENCE_END, TAG_EVIDENCE_META, TAG_HEADER,
    TAG_MANIFEST_FOOTER,
};
use crate::backup::format::{
    ArchiveHeader, ArchiveManifest, ArchiveStoreMeta, DbInventoryEntry, DbPartSummary, DbRowBatch,
    DbSchemaPart, EvidenceInventory,
};
use crate::backup::sql::{AdaptiveRetryClass, classify_adaptive_error};
use crate::config::{DbConfig, EvidenceConfig, GuildStoresConfig};
use crate::db::guild_data::{
    CaseAction, CaseData, CaseEvidence, CaseId, CaseOutcome, CaseRedaction, CaseSource,
    EvidenceOrigin, EvidenceState, GUILD_SCHEMA_FAMILY, GuildDataStore, GuildStoreOptions,
    RecordCase,
};
use crate::db::{CORE_SCHEMA_FAMILY, CORE_SCHEMA_VERSION, Db, DbOpenOptions, GuildEnrollment};
use crate::tenant::TenantRuntime;
use std::collections::BTreeMap;
use std::fmt::Display;
use std::fs::File;
use std::io::{BufReader, BufWriter};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

const RESTORE_OWNER: &str = "restore:bot:fixture";
const DEFAULT_GUILD: i64 = 5151;

struct TempFixtureDir {
    path: PathBuf,
}

impl TempFixtureDir {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "jmg-backup-test-{label}-{:016x}",
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn join(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }
}

impl Drop for TempFixtureDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn copy_dir_contents(src: &Path, dst: &Path) {
    for entry in std::fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let target = dst.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            std::fs::create_dir_all(&target).unwrap();
            copy_dir_contents(&entry.path(), &target);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = entry.metadata().unwrap().permissions().mode();
                std::fs::set_permissions(&target, std::fs::Permissions::from_mode(mode)).unwrap();
            }
        } else {
            std::fs::copy(entry.path(), &target).unwrap();
        }
    }
}

fn open_core_db(path: &Path, migrate: bool, read_only: bool) -> anyhow::Result<Db> {
    Db::open_with(DbOpenOptions {
        path: path.to_path_buf(),
        url: String::new(),
        token: String::new(),
        pool_size: 2,
        migrate,
        read_only,
        default_prefix: "!".to_owned(),
        retention_days: 30,
    })
}

fn local_db_cfg(path: PathBuf) -> DbConfig {
    DbConfig {
        path,
        url: String::new(),
        token: String::new(),
        pool_size: 2,
    }
}

fn local_evidence_cfg(dir: &Path, with_evidence: bool, storage_id: String) -> EvidenceConfig {
    if !with_evidence {
        return EvidenceConfig {
            backend: "none".to_owned(),
            ..EvidenceConfig::default()
        };
    }
    let root = dir.join("evidence");
    std::fs::create_dir_all(&root).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    EvidenceConfig {
        backend: "local".to_owned(),
        root,
        storage_id,
        ..EvidenceConfig::default()
    }
}

fn restore_options<'a>(archive: &'a Path, pre: &'a Path) -> RestoreOptions<'a> {
    RestoreOptions {
        fence_owner: RESTORE_OWNER,
        archive_path: archive,
        pre_restore_path: pre,
        password: None,
        default_prefix: "!",
        retention_days: 30,
    }
}

fn origin(channel_id: i64, message_id: i64, attachment_id: i64) -> EvidenceOrigin {
    EvidenceOrigin {
        channel_id,
        message_id,
        attachment_id,
    }
}

fn assert_err(err: impl Display, needle: &str, ctx: &str) {
    let msg = format!("{err:#}");
    assert!(
        msg.contains(needle),
        "{ctx}: expected `{needle}` in `{msg}`"
    );
}

fn assert_journal_finish_steps(hooks: &RestoreTestHooks, ctx: &str) {
    assert_eq!(
        hooks.fence_at_journal_clear.lock().as_deref(),
        Some("1"),
        "{ctx}"
    );
    assert_eq!(
        *hooks.journal_steps.lock(),
        ["finished", "fence cleared", "removed"],
        "{ctx}"
    );
}

async fn claim_bot(core: &Db, owner: &str, now_ms: i64) -> bool {
    crate::db::claim_active_bot(core, owner, now_ms, Arc::new(AtomicBool::new(false)))
        .await
        .unwrap()
}

#[derive(Clone)]
struct CapturedEvidence {
    enrollment: GuildEnrollment,
    case_id: CaseId,
    evidence_id: CaseId,
    object_key: String,
    bytes: Vec<u8>,
}

struct BackupFixture {
    dir: TempFixtureDir,
    core: Db,
    tenant: TenantRuntime,
    with_evidence: bool,
}

impl BackupFixture {
    fn open(label: &str, with_evidence: bool) -> Self {
        Self::open_dir(
            TempFixtureDir::new(label),
            with_evidence,
            true,
            String::new(),
        )
    }

    fn open_dir(
        dir: TempFixtureDir,
        with_evidence: bool,
        migrate: bool,
        storage_id: String,
    ) -> Self {
        let core_path = dir.join("core.db");
        let core = open_core_db(&core_path, migrate, false).unwrap();
        let tenant = TenantRuntime::open(
            &core,
            &local_db_cfg(core_path),
            &GuildStoresConfig::default(),
            &local_evidence_cfg(&dir.path, with_evidence, storage_id),
        )
        .unwrap();
        Self {
            dir,
            core,
            tenant,
            with_evidence,
        }
    }

    fn join(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    fn journal_path(&self) -> PathBuf {
        self.join("pending-restore.json")
    }

    fn write_journal(
        &self,
        id: &str,
        pre: &str,
        sha: &str,
        status: &str,
        wrapped: bool,
    ) -> Vec<u8> {
        let j = make_journal(id, self.join(pre), sha.to_owned(), status);
        write_journal(&self.journal_path(), &j, wrapped)
    }

    fn close(self) -> TempFixtureDir {
        drop(self.tenant);
        drop(self.core);
        self.dir
    }

    fn into_template(self) -> DeploymentTemplate {
        let with_evidence = self.with_evidence;
        DeploymentTemplate {
            dir: self.close(),
            with_evidence,
        }
    }

    async fn export(&self, name: &str) -> (PathBuf, ExportArtifactSummary) {
        let path = self.join(name);
        let summary =
            export_deployment_to_file(&self.core, &self.tenant, &path, ExportOptions::default())
                .await
                .unwrap();
        (path, summary)
    }

    async fn arm_fence(&self) {
        self.core
            .set_restore_fence(RESTORE_OWNER, true)
            .await
            .unwrap();
    }

    async fn is_fenced(&self) -> bool {
        self.core.is_restore_fenced().await.unwrap()
    }

    async fn restore(
        &self,
        archive: &str,
        pre: &str,
        hooks: Option<RestoreTestHooks>,
    ) -> Result<RestoreApplyOutcome, RestoreApplyError> {
        let (archive_path, pre_path) = (self.join(archive), self.join(pre));
        let fut = apply_restore_to_deployment(
            &self.core,
            &self.tenant,
            restore_options(&archive_path, &pre_path),
            |_, _| {},
        );
        match hooks {
            Some(h) => RESTORE_TEST_HOOKS.scope(h, fut).await,
            None => fut.await,
        }
    }

    async fn recover_startup(&self, hooks: Option<RestoreTestHooks>) -> anyhow::Result<bool> {
        let fut = recover_interrupted_restore_on_startup(
            &self.core,
            &self.tenant,
            &self.dir.path,
            "!",
            30,
        );
        match hooks {
            Some(h) => RESTORE_TEST_HOOKS.scope(h, fut).await,
            None => fut.await,
        }
    }

    async fn exec_core(&self, sql: &str) {
        self.core
            .raw_database()
            .connect()
            .unwrap()
            .execute_batch(sql)
            .await
            .unwrap();
    }

    async fn guild_raw(&self, read_only: bool) -> libsql::Database {
        let store_id = self.tenant.configured_stores()[0].id().clone();
        self.tenant
            .open_store_raw_for_backup(&store_id, read_only)
            .await
            .unwrap()
            .0
    }

    async fn exec_guild(&self, sql: &str) {
        self.guild_raw(false)
            .await
            .connect()
            .unwrap()
            .execute_batch(sql)
            .await
            .unwrap();
    }

    async fn insert_event(&self, guild_id: i64, data: &str) {
        self.core
            .raw_database()
            .connect()
            .unwrap()
            .execute(
                "INSERT INTO events (guild_id, event_type, data, created_at)
                 VALUES (?1, 'warn', ?2, '2026-12-03 10:00:00')",
                libsql::params![guild_id, data],
            )
            .await
            .unwrap();
    }

    async fn add_event(&self, data: &str) {
        self.insert_event(DEFAULT_GUILD, data).await;
    }

    async fn event_data(&self, guild_id: i64) -> String {
        let mut rows = self
            .core
            .raw_database()
            .connect()
            .unwrap()
            .query(
                "SELECT group_concat(data, ',') FROM
                 (SELECT data FROM events WHERE guild_id = ?1 ORDER BY id)",
                libsql::params![guild_id],
            )
            .await
            .unwrap();
        rows.next()
            .await
            .unwrap()
            .and_then(|r| r.get::<Option<String>>(0).unwrap())
            .unwrap_or_default()
    }

    async fn events(&self) -> String {
        self.event_data(DEFAULT_GUILD).await
    }

    async fn guild_writer_epoch(&self) -> i64 {
        let mut rows = self
            .guild_raw(true)
            .await
            .connect()
            .unwrap()
            .query(
                "SELECT generation FROM guild_writer_epoch WHERE singleton = 1",
                (),
            )
            .await
            .unwrap();
        rows.next().await.unwrap().unwrap().get(0).unwrap()
    }

    async fn seed_evidence(
        &self,
        guild_id: i64,
        origin: EvidenceOrigin,
        bytes: &[u8],
    ) -> CapturedEvidence {
        let enrollment = crate::db::enroll_guild(&self.core, guild_id, 1_733_220_000_000)
            .await
            .unwrap()
            .expect("enrolled");
        let scope = self
            .tenant
            .activate(enrollment.clone())
            .await
            .unwrap()
            .unwrap();
        let case = CaseData {
            ban_attempt_tag: None,
            source: CaseSource::Application {
                operation_id: CaseId::new(),
            },
            action: CaseAction::Warning,
            outcome: CaseOutcome::Succeeded,
            subject_id: guild_id + 1,
            actor_id: Some(42),
            occurred_at_ms: 1_733_220_001_000,
            reason: Some("fixture case".to_owned()),
            evidence: CaseEvidence::Unavailable,
            redacted: CaseRedaction::default(),
        };
        let RecordCase::Created(case_id) = self
            .tenant
            .record_selected_case(enrollment.clone(), case)
            .await
            .unwrap()
            .unwrap()
        else {
            panic!("expected Created case");
        };
        let src = self.join(&format!("ev-{}.bin", origin.attachment_id));
        std::fs::write(&src, bytes).unwrap();
        let evidence_id = crate::tenant::attachment_evidence_id(&origin).unwrap();
        let state = self
            .tenant
            .capture_selected_attachment(
                enrollment.clone(),
                case_id.clone(),
                origin,
                bytes.len() as u64,
                src,
            )
            .await
            .unwrap();
        assert_eq!(state, Some(EvidenceState::Available));
        let object_key = format!(
            "evidence/{}/{}/{}/{}",
            scope.guild_id(),
            scope.enrollment().id,
            case_id.as_str(),
            evidence_id.as_str()
        );
        CapturedEvidence {
            enrollment,
            case_id,
            evidence_id,
            object_key,
            bytes: bytes.to_vec(),
        }
    }

    async fn evidence_stored(&self, ev: &CapturedEvidence) -> bool {
        self.tenant
            .read_evidence_for_backup(
                &ev.object_key,
                ev.bytes.len() as u64,
                &sha256_hex(&ev.bytes),
            )
            .await
            .is_ok()
    }

    async fn read_evidence(&self, ev: &CapturedEvidence) -> Vec<u8> {
        self.tenant
            .read_available_evidence(
                ev.enrollment.clone(),
                ev.case_id.clone(),
                ev.evidence_id.clone(),
            )
            .await
            .unwrap()
            .expect("evidence available")
            .1
    }
}

/// Pre-migrated quiescent deployment directory copied per isolated test row.
struct DeploymentTemplate {
    dir: TempFixtureDir,
    with_evidence: bool,
}

impl DeploymentTemplate {
    fn empty(label: &str, with_evidence: bool) -> Self {
        BackupFixture::open(label, with_evidence).into_template()
    }

    async fn seeded_events(label: &str) -> Self {
        let f = BackupFixture::open(label, false);
        f.add_event("archived").await;
        f.export("archive.jmgbak").await;
        f.add_event("live-only").await;
        f.into_template()
    }

    fn clone_dir(&self, label: &str) -> TempFixtureDir {
        let dst = TempFixtureDir::new(label);
        copy_dir_contents(&self.dir.path, &dst.path);
        dst
    }

    fn clone_fixture(&self, label: &str) -> BackupFixture {
        BackupFixture::open_dir(
            self.clone_dir(label),
            self.with_evidence,
            false,
            String::new(),
        )
    }
}

fn make_journal(
    id: &str,
    pre_restore_path: PathBuf,
    sha: String,
    status: &str,
) -> PendingRestoreJournal {
    PendingRestoreJournal {
        id: id.to_owned(),
        started_at: 1_733_220_000,
        pre_restore_path,
        pre_restore_sha256: sha,
        status: status.to_owned(),
    }
}

fn write_journal(path: &Path, journal: &PendingRestoreJournal, wrapped: bool) -> Vec<u8> {
    let bytes = if wrapped {
        serde_json::to_vec(&serde_json::json!({ "finished": journal })).unwrap()
    } else {
        serde_json::to_vec(journal).unwrap()
    };
    std::fs::write(path, &bytes).unwrap();
    bytes
}

fn read_journal(path: &Path) -> PendingRestoreJournal {
    parse_journal_file(&std::fs::read(path).unwrap()).unwrap()
}

async fn raw_conn(core_path: &Path) -> libsql::Connection {
    libsql::Builder::new_local(core_path)
        .build()
        .await
        .unwrap()
        .connect()
        .unwrap()
}

async fn raw_exec(core_path: &Path, sql: &str) {
    raw_conn(core_path).await.execute_batch(sql).await.unwrap();
}

async fn raw_meta(core_path: &Path, key: &str) -> Option<String> {
    raw_conn(core_path)
        .await
        .query("SELECT value FROM meta WHERE key = ?1", [key])
        .await
        .ok()?
        .next()
        .await
        .unwrap()
        .map(|row| row.get::<String>(0).unwrap())
}

async fn raw_query_i64(core_path: &Path, sql: &str) -> i64 {
    raw_conn(core_path)
        .await
        .query(sql, ())
        .await
        .unwrap()
        .next()
        .await
        .unwrap()
        .unwrap()
        .get(0)
        .unwrap()
}

async fn collect_schema_objects(db: &libsql::Database) -> BTreeMap<(String, String), String> {
    let mut rows = db
        .connect()
        .unwrap()
        .query(
            "SELECT type, name, sql FROM sqlite_master WHERE name NOT GLOB 'sqlite_*' AND sql IS NOT NULL ORDER BY type, name",
            (),
        )
        .await
        .unwrap();
    let mut map = BTreeMap::new();
    while let Some(row) = rows.next().await.unwrap() {
        map.insert(
            (row.get::<String>(0).unwrap(), row.get::<String>(1).unwrap()),
            row.get::<String>(2).unwrap(),
        );
    }
    map
}

/// Rewrites an archive while automatically recomputing per-part SHA-256 hashes,
/// row counts, schema metadata, evidence hashes, and manifest `content_sha256`.
fn rewrite_archive(
    src: &Path,
    dst: &Path,
    mut transform: impl FnMut(u8, Vec<u8>) -> Vec<u8>,
) -> PathBuf {
    let mut reader =
        ArchiveFrameReader::open(BufReader::new(File::open(src).unwrap()), None).unwrap();
    let mut writer =
        ArchiveFrameWriter::new(BufWriter::new(File::create(dst).unwrap()), None).unwrap();
    let mut part_hash = ring::digest::Context::new(&ring::digest::SHA256);
    let mut ev_hash = ring::digest::Context::new(&ring::digest::SHA256);
    let mut saw_evidence = false;
    let mut cur_schema: Option<(DbTarget, String, i64, usize)> = None;
    let mut cur_rows = 0u64;
    let mut parts: BTreeMap<DbTarget, (String, i64, usize, u64, String)> = BTreeMap::new();

    while let Some((tag, raw)) = reader.next_frame().unwrap() {
        let payload = transform(tag, raw);
        match tag {
            TAG_DB_SCHEMA | TAG_DB_ROW_BATCH | TAG_DB_SEQUENCES => {
                if tag == TAG_DB_SCHEMA {
                    let s: DbSchemaPart = serde_json::from_slice(&payload).unwrap();
                    cur_schema =
                        Some((s.target, s.schema_family, s.schema_version, s.tables.len()));
                    cur_rows = 0;
                    part_hash = ring::digest::Context::new(&ring::digest::SHA256);
                } else if tag == TAG_DB_ROW_BATCH {
                    let b: DbRowBatch = serde_json::from_slice(&payload).unwrap();
                    cur_rows += b.rows.len() as u64;
                }
                part_hash.update(&[tag]);
                part_hash.update(&payload);
                writer.write_frame(tag, &payload, true).unwrap();
            }
            TAG_DB_PART_END => {
                let mut summary: DbPartSummary = serde_json::from_slice(&payload).unwrap();
                summary.row_count = cur_rows;
                summary.part_sha256 = super::crypto::digest_to_hex(part_hash.clone().finish());
                if let Some((target, fam, ver, tables)) = cur_schema.take() {
                    parts.insert(
                        target,
                        (fam, ver, tables, cur_rows, summary.part_sha256.clone()),
                    );
                }
                let _ = writer.write_json_frame(tag, &summary, true).unwrap();
            }
            TAG_EVIDENCE_META | TAG_EVIDENCE_END | TAG_EVIDENCE_CHUNK => {
                saw_evidence = true;
                if tag != TAG_EVIDENCE_CHUNK {
                    ev_hash.update(&[tag]);
                }
                ev_hash.update(&payload);
                writer.write_frame(tag, &payload, true).unwrap();
            }
            TAG_MANIFEST_FOOTER => {
                let mut m: ArchiveManifest = serde_json::from_slice(&payload).unwrap();
                let patch = |e: &mut DbInventoryEntry| {
                    if let Some((fam, ver, tables, rows, sha)) = parts.get(&e.target) {
                        e.schema_family = fam.clone();
                        e.schema_version = *ver;
                        e.tables = *tables;
                        e.rows = *rows;
                        e.part_sha256 = sha.clone();
                    }
                };
                patch(&mut m.core);
                m.guild_stores.iter_mut().for_each(patch);
                if saw_evidence {
                    m.evidence.part_sha256 = super::crypto::digest_to_hex(ev_hash.clone().finish());
                }
                m.content_sha256 = writer.current_content_sha256();
                let _ = writer.write_json_frame(tag, &m, false).unwrap();
            }
            other => writer.write_frame(other, &payload, true).unwrap(),
        }
    }
    writer.finish().unwrap();
    dst.to_path_buf()
}

#[tokio::test]
async fn round_trip_preserves_schema_triggers_indexes_blobs_autoincrement_without_rowid_and_evidence()
 {
    let f = BackupFixture::open("roundtrip", true);
    let blob_digest: Vec<u8> = (0u8..32u8)
        .map(|i| i.wrapping_mul(7).wrapping_add(3))
        .collect();
    // 1. events (AUTOINCREMENT + virtual generated columns + sqlite_sequence 5 > MAX 4)
    // 2. bunny_cost_snapshots (WITHOUT ROWID + 32-byte BLOB source_digest)
    f.exec_core(
        "INSERT INTO events (guild_id, event_type, data, created_at) VALUES
         (777, 'warn', '{\"n\":1}', '2026-12-03 10:00:00'),
         (777, 'warn', '{\"n\":2}', '2026-12-03 10:00:00'),
         (777, 'warn', '{\"n\":3}', '2026-12-03 10:00:00'),
         (777, 'warn', '{\"n\":4}', '2026-12-03 10:00:00'),
         (777, 'warn', '{\"n\":5}', '2026-12-03 10:00:00');
         DELETE FROM events WHERE id = 5;",
    )
    .await;
    f.core
        .raw_database()
        .connect()
        .unwrap()
        .execute(
            "INSERT INTO bunny_cost_snapshots (service, month, source_digest, fetched_at, data)
             VALUES ('database', 202612, ?1, 1733220000, '{\"rows\":123}')",
            libsql::params![blob_digest.clone()],
        )
        .await
        .unwrap();

    let evidence_bytes: Vec<u8> = (0u8..255u8).cycle().take(4096).collect();
    let ev = f
        .seed_evidence(777, origin(1001, 2002, 3003), &evidence_bytes)
        .await;

    let orig_core = collect_schema_objects(&f.core.raw_database()).await;
    let orig_guild = collect_schema_objects(&f.guild_raw(true).await).await;
    assert!(orig_guild.keys().filter(|(t, _)| t == "trigger").count() >= 30);

    let (archive_path, exported) = f.export("backup.jmgbak").await;
    assert!(exported.evidence_included);
    assert_eq!(exported.evidence_objects, 1);
    assert_eq!(exported.evidence_bytes, evidence_bytes.len() as u64);
    assert_eq!(exported.core_schema_version, CORE_SCHEMA_VERSION);
    assert!(!peek_archive_encryption(&archive_path).unwrap());

    let archive_raw = std::fs::read(&archive_path).unwrap();
    let archive_text = String::from_utf8_lossy(&archive_raw);
    assert!(!archive_text.contains("JMODGUARD_DB_TOKEN"));
    assert!(!archive_text.contains("client_secret"));

    // Mutate live core + guild + evidence so restore must genuinely replace them.
    f.exec_core("DELETE FROM bunny_cost_snapshots; DELETE FROM events;")
        .await;
    let scope = f
        .tenant
        .activate(ev.enrollment.clone())
        .await
        .unwrap()
        .unwrap();
    let store = f.tenant.store(&scope).await.unwrap();
    let _ = store
        .remove_case(scope.clone(), ev.case_id.clone())
        .await
        .unwrap();
    f.tenant
        .cleanup_owned_evidence(&store, &scope)
        .await
        .unwrap();
    assert!(!f.evidence_stored(&ev).await);

    let preview = preview_restore_archive(&f.core, &f.tenant, &archive_path, None)
        .await
        .unwrap();
    assert!(
        preview.compatible,
        "preview refusal: {:?}",
        preview.refusal_reason
    );
    assert!(preview.confirmation_phrase.starts_with("RESTORE "));
    assert!(preview.warnings.iter().any(|w| w.contains("EVERY hosted")));
    assert_eq!(preview.evidence.object_count, 1);

    f.arm_fence().await;
    let pre = f.join("pre-restore.jmgbak");
    let outcome = f
        .restore("backup.jmgbak", "pre-restore.jmgbak", None)
        .await
        .unwrap();
    assert_eq!(outcome.evidence_restored, 1);
    assert!(pre.exists());
    assert_eq!(
        verify_archive_file(&pre, None).unwrap().archive_sha256,
        outcome.pre_restore_backup.archive_sha256
    );
    assert_eq!(
        collect_schema_objects(&f.core.raw_database()).await,
        orig_core
    );
    assert_eq!(
        collect_schema_objects(&f.guild_raw(true).await).await,
        orig_guild
    );

    let mut blob_rows = raw_conn(f.core.path())
        .await
        .query(
            "SELECT source_digest FROM bunny_cost_snapshots WHERE service='database' AND month=202612",
            (),
        )
        .await
        .unwrap();
    let restored_blob: Vec<u8> = blob_rows.next().await.unwrap().unwrap().get(0).unwrap();
    assert_eq!(restored_blob, blob_digest);
    assert_eq!(
        raw_query_i64(f.core.path(), "SELECT COUNT(*) FROM events").await,
        4
    );
    assert_eq!(
        raw_query_i64(
            f.core.path(),
            "SELECT seq FROM sqlite_sequence WHERE name='events'"
        )
        .await,
        5
    );
    assert_eq!(
        raw_query_i64(f.core.path(), "SELECT list_id FROM events WHERE id = 4").await,
        4
    );

    assert_eq!(f.read_evidence(&ev).await, evidence_bytes);
}

#[tokio::test]
async fn encryption_round_trip_wrong_password_and_tamper_refusal() {
    let f = BackupFixture::open("encrypted", false);
    let pass = "correct-horse-battery-staple";
    let archive_path = f.join("secret.jmgbak");
    let opts = ExportOptions {
        include_evidence: false,
        password: Some(pass.to_owned()),
    };
    let exported = export_deployment_to_file(&f.core, &f.tenant, &archive_path, opts)
        .await
        .unwrap();
    assert!(exported.encrypted);
    assert!(peek_archive_encryption(&archive_path).unwrap());
    assert!(verify_archive_file(&archive_path, None).is_err());
    assert!(verify_archive_file(&archive_path, Some("wrong-password")).is_err());
    let verified = verify_archive_file(&archive_path, Some(pass)).unwrap();
    assert!(verified.encrypted);
    assert!(!verified.manifest.evidence.included);

    let mut bytes = std::fs::read(&archive_path).unwrap();
    let idx = bytes.len() - 10;
    bytes[idx] ^= 0x01;
    let tampered = f.join("tampered.jmgbak");
    std::fs::write(&tampered, &bytes).unwrap();
    assert!(verify_archive_file(&tampered, Some(pass)).is_err());
}

#[tokio::test]
async fn cross_version_older_archive_migrates_forward_while_newer_and_foreign_are_refused() {
    let f = BackupFixture::open("cross-version", false);
    let expected_reg = f.tenant.configured_stores()[0].clone();
    let store_id = expected_reg.id().as_str().to_owned();

    let old_core_conn = raw_conn(&f.join("old-core.db")).await;
    let migrations: &[&str] = &[
        include_str!("../../migrations/0023_baseline.sql"),
        include_str!("../../migrations/0024_known_spam.sql"),
        include_str!("../../migrations/0025_analytics_member_daily.sql"),
        include_str!("../../migrations/0026_guild_join_info.sql"),
        include_str!("../../migrations/0027_ban_list.sql"),
        include_str!("../../migrations/0028_resource_rollups.sql"),
        include_str!("../../migrations/0029_cleanup_delete_journal.sql"),
        include_str!("../../migrations/0030_audit_log_date.sql"),
        include_str!("../../migrations/0031_bunny_cost_snapshots.sql"),
        include_str!("../../migrations/0032_server_admins.sql"),
        include_str!("../../migrations/0033_system_admins.sql"),
    ];
    for (idx, sql) in migrations.iter().enumerate() {
        old_core_conn.execute_batch(sql).await.unwrap();
        old_core_conn
            .execute(&format!("PRAGMA user_version = {}", 23 + idx), ())
            .await
            .unwrap();
    }
    old_core_conn
        .execute(
            "INSERT INTO events (guild_id, event_type, data, created_at)
             VALUES (555, 'warn', '{\"from\":\"v33\"}', '2026-12-01 00:00:00')",
            (),
        )
        .await
        .unwrap();

    let old_guild_path = f.join("old-guild.db");
    GuildDataStore::create_historical_store(
        GuildStoreOptions {
            path: old_guild_path.clone(),
            url: String::new(),
            token: String::new(),
            pool_size: 2,
            read_only: false,
        },
        expected_reg.clone(),
        24,
    )
    .unwrap();
    let old_guild_conn = raw_conn(&old_guild_path).await;

    let old_archive = f.join("old-v33-g24.jmgbak");
    {
        let mut writer =
            ArchiveFrameWriter::new(BufWriter::new(File::create(&old_archive).unwrap()), None)
                .unwrap();
        let guild_target = DbTarget::GuildStore {
            store_id: store_id.clone(),
        };
        let header = ArchiveHeader {
            format_version: 1,
            product: "jmodguard".to_owned(),
            release_version: "0.2.3".to_owned(),
            created_at: "2026-12-01T00:00:00Z".to_owned(),
            created_at_unix: 1764547200,
            core_schema_family: CORE_SCHEMA_FAMILY.to_owned(),
            core_schema_version: 33,
            guild_stores: vec![ArchiveStoreMeta {
                store_id: store_id.clone(),
                policy: StorePolicyWire::from(expected_reg.policy()),
                schema_family: GUILD_SCHEMA_FAMILY.to_owned(),
                schema_version: 24,
            }],
            evidence_included: false,
            evidence_storage_id: None,
        };
        let _ = writer.write_json_frame(TAG_HEADER, &header, true).unwrap();
        let core_part =
            super::sql::export_database_part(&old_core_conn, DbTarget::Core, true, &mut writer)
                .await
                .unwrap();
        let guild_part = super::sql::export_database_part(
            &old_guild_conn,
            guild_target.clone(),
            false,
            &mut writer,
        )
        .await
        .unwrap();
        let inv = |target, p: super::sql::ExportedDbPart| DbInventoryEntry {
            target,
            schema_family: p.schema.schema_family,
            schema_version: p.schema.schema_version,
            tables: p.schema.tables.len(),
            indexes: p.schema.indexes.len(),
            triggers: p.schema.triggers.len(),
            views: p.schema.views.len(),
            rows: p.summary.row_count,
            part_sha256: p.summary.part_sha256,
        };
        let manifest = ArchiveManifest {
            core: inv(DbTarget::Core, core_part),
            guild_stores: vec![inv(guild_target, guild_part)],
            evidence: EvidenceInventory {
                included: false,
                object_count: 0,
                total_bytes: 0,
                part_sha256: sha256_hex(&[]),
            },
            content_sha256: writer.current_content_sha256(),
        };
        let _ = writer
            .write_json_frame(TAG_MANIFEST_FOOTER, &manifest, false)
            .unwrap();
        writer.finish().unwrap();
    }

    let preview = preview_restore_archive(&f.core, &f.tenant, &old_archive, None)
        .await
        .unwrap();
    assert!(preview.compatible, "refusal: {:?}", preview.refusal_reason);
    assert!(preview.core.will_migrate);
    assert_eq!(preview.core.archive_version, 33);
    assert!(preview.guild_stores[0].will_migrate);
    assert_eq!(preview.guild_stores[0].archive_version, 24);

    f.arm_fence().await;
    let outcome = f
        .restore("old-v33-g24.jmgbak", "pre-cross.jmgbak", None)
        .await
        .unwrap();
    assert_eq!(outcome.restored_core_version, CORE_SCHEMA_VERSION);
    assert_eq!(
        outcome.restored_guild_versions.get(&store_id),
        Some(&crate::db::guild_data::SCHEMA_VERSION)
    );
    assert_eq!(f.event_data(555).await, r#"{"from":"v33"}"#);
    assert_eq!(
        raw_query_i64(f.core.path(), "SELECT COUNT(*) FROM backup_audit_log").await,
        0
    );
    assert!(open_core_db(f.core.path(), false, true).is_ok());

    for (label, fam, ver, needle, test_apply) in [
        (
            "newer",
            CORE_SCHEMA_FAMILY,
            CORE_SCHEMA_VERSION + 1,
            "newer than this binary",
            true,
        ),
        (
            "foreign",
            "foreign-schema-family-9",
            CORE_SCHEMA_VERSION,
            "does not match",
            false,
        ),
    ] {
        let name = format!("{label}.jmgbak");
        let rewritten = rewrite_archive(&old_archive, &f.join(&name), |tag, raw| match tag {
            TAG_HEADER => {
                let mut h: ArchiveHeader = serde_json::from_slice(&raw).unwrap();
                h.core_schema_family = fam.to_owned();
                h.core_schema_version = ver;
                serde_json::to_vec(&h).unwrap()
            }
            TAG_DB_SCHEMA => {
                let mut s: DbSchemaPart = serde_json::from_slice(&raw).unwrap();
                if s.target == DbTarget::Core {
                    s.schema_family = fam.to_owned();
                    s.schema_version = ver;
                    return serde_json::to_vec(&s).unwrap();
                }
                raw
            }
            _ => raw,
        });
        let p = preview_restore_archive(&f.core, &f.tenant, &rewritten, None)
            .await
            .unwrap();
        assert!(!p.compatible, "{label}");
        assert_err(p.refusal_reason.as_deref().unwrap(), needle, label);
        if test_apply {
            assert!(
                f.restore(&name, "never-created.jmgbak", None)
                    .await
                    .is_err(),
                "{label}"
            );
            assert!(!f.join("never-created.jmgbak").exists());
        }
    }
    assert_eq!(f.event_data(555).await, r#"{"from":"v33"}"#);
}

/// Core archives without `meta`, non-canonical/journal-mismatched evidence keys,
/// and mismatched destination evidence storage identities are refused cleanly.
#[tokio::test]
async fn archive_verification_and_storage_identity_refusals() {
    let f = BackupFixture::open("verify-rejects", true);
    f.seed_evidence(5150, origin(81, 82, 83), b"evidence-key-control")
        .await;
    let (base, _) = f.export("base.jmgbak").await;
    verify_archive_file(&base, None).unwrap();

    // 1. Missing core `meta` table is refused at verification.
    let stripped = rewrite_archive(&base, &f.join("no-meta.jmgbak"), |tag, raw| {
        if tag == TAG_DB_SCHEMA {
            let mut s: DbSchemaPart = serde_json::from_slice(&raw).unwrap();
            if s.target == DbTarget::Core {
                s.tables.retain(|t| t.name != "meta");
            }
            return serde_json::to_vec(&s).unwrap();
        }
        raw
    });
    let no_meta_err = verify_archive_file(&stripped, None)
        .err()
        .expect("missing meta refused");
    assert_err(
        no_meta_err,
        "core database part has no meta table",
        "no_meta",
    );

    // 2. Non-canonical or journal-mismatched evidence keys are refused at verification.
    let crafted = f.join("crafted.jmgbak");
    for seg in [
        "%2e%2e",
        "5150?",
        "5150#",
        "",
        ".",
        "5150\nforged log line",
        "5151",
    ] {
        rewrite_archive(&base, &crafted, |tag, raw| {
            if matches!(tag, TAG_EVIDENCE_META | TAG_EVIDENCE_END) {
                let mut frame: serde_json::Value = serde_json::from_slice(&raw).unwrap();
                let key = frame["object_key"].as_str().unwrap();
                frame["object_key"] = key.replacen("/5150/", &format!("/{seg}/"), 1).into();
                if tag == TAG_EVIDENCE_META && seg == "5151" {
                    frame["guild_id"] = 5151.into();
                }
                return serde_json::to_vec(&frame).unwrap();
            }
            raw
        });
        let err = verify_archive_file(&crafted, None)
            .err()
            .unwrap_or_else(|| panic!("unexpectedly accepted guild segment {seg:?}"));
        let needle = if seg == "5151" {
            "does not match guild_case_evidence"
        } else {
            "invalid archived evidence object key"
        };
        assert_err(&err, needle, seg);
    }

    // 3. Preview refuses an archive exported from a different evidence storage_id.
    let f2 = BackupFixture::open("ev-id-dst", true);
    assert_ne!(
        f.tenant.backup_evidence_storage_id(),
        f2.tenant.backup_evidence_storage_id()
    );
    let preview = preview_restore_archive(&f2.core, &f2.tenant, &base, None)
        .await
        .unwrap();
    assert!(!preview.compatible);
    assert_err(
        preview.refusal_reason.as_deref().unwrap(),
        "evidence storage identity",
        "mismatched_storage_id",
    );
}

#[tokio::test]
async fn mid_apply_failure_rolls_back_and_leaves_live_db_and_evidence_untouched() {
    let f = BackupFixture::open("rollback", true);
    f.insert_event(888, r#"{"live":"original"}"#).await;
    let ev = f
        .seed_evidence(
            888,
            origin(90, 91, 92),
            b"live-evidence-payload-must-survive",
        )
        .await;

    // Duplicate singleton=1 in guild `store_identity` so checksums pass and apply fails mid-way.
    let (base, _) = f.export("base.jmgbak").await;
    rewrite_archive(&base, &f.join("fail-mid-apply.jmgbak"), |tag, raw| {
        if tag == TAG_DB_ROW_BATCH {
            let mut b: DbRowBatch = serde_json::from_slice(&raw).unwrap();
            if b.target != DbTarget::Core && b.table == "store_identity" && !b.rows.is_empty() {
                b.rows.push(b.rows[0].clone());
                return serde_json::to_vec(&b).unwrap();
            }
        }
        raw
    });

    f.arm_fence().await;
    let err = f
        .restore("fail-mid-apply.jmgbak", "rollback-pre.jmgbak", None)
        .await
        .unwrap_err();
    assert!(matches!(err, RestoreApplyError::RolledBack { .. }), "{err}");
    assert!(err.pre_restore_backup().is_some());
    assert_eq!(f.event_data(888).await, r#"{"live":"original"}"#);
    assert_eq!(f.read_evidence(&ev).await, ev.bytes);
}

#[test]
fn ddl_and_adaptive_error_validation() {
    use AdaptiveRetryClass::*;

    for (kind, name, sql) in [
        (
            "table",
            "demo",
            "CREATE TABLE demo (id INTEGER PRIMARY KEY)",
        ),
        ("index", "idx_demo", "CREATE INDEX idx_demo ON demo(id)"),
    ] {
        assert!(validate_ddl_statement(kind, name, sql).is_ok(), "{sql}");
    }
    for (kind, name, sql) in [
        (
            "table",
            "sqlite_sequence",
            "CREATE TABLE sqlite_sequence(name,seq)",
        ),
        (
            "table",
            "demo",
            "CREATE TABLE demo(id INT); DROP TABLE meta",
        ),
        ("table", "demo", "DROP TABLE demo"),
        ("trigger", "t", "CREATE TABLE t(x INT)"),
    ] {
        assert!(validate_ddl_statement(kind, name, sql).is_err(), "{sql}");
    }

    for (msg, expected) in [
        (
            "api error: `status=429 Too Many Requests`",
            Some(RateLimited),
        ),
        ("too many SQL variables", Some(Oversize)),
        ("HTTP status=413 Payload Too Large", Some(Oversize)),
        ("TRANSACTION_TIMEOUT", Some(Transient)),
        ("UNIQUE constraint failed: t.id", None),
    ] {
        assert_eq!(
            classify_adaptive_error(&anyhow::anyhow!("{msg}")),
            expected,
            "{msg}"
        );
    }
}

#[test]
fn journal_parsing_and_dir_resolution() {
    let parse = |status: &str, wrapped: bool| {
        let j = make_journal("rst-wrapped", "pre.jmgbak".into(), "0".repeat(64), status);
        let raw = if wrapped {
            serde_json::to_vec(&serde_json::json!({ "finished": j }))
        } else {
            serde_json::to_vec(&j)
        };
        parse_journal_file(&raw.unwrap())
    };
    assert_eq!(parse("finished", true).unwrap().status, "finished");
    assert_err(parse("applying", true).unwrap_err(), "corrupt", "wrapped");
    assert_eq!(parse("applying", false).unwrap().status, "applying");
    assert_err(
        parse("finished", false).unwrap_err(),
        "a bare journal cannot be finished",
        "bare",
    );

    for (input, expected) in [
        ("pre.jmgbak", "."),
        ("/", "."),
        ("backups/pre.jmgbak", "backups"),
    ] {
        assert_eq!(
            journal_dir_of(Path::new(input)),
            Path::new(expected),
            "{input}"
        );
    }
    assert!(File::open(journal_dir_of(Path::new("pre.jmgbak"))).is_ok());
}

#[tokio::test]
async fn older_restore_preserves_audit_history_and_cleans_up_orphaned_live_only_evidence() {
    let base = BackupFixture::open("audit-orphan-base", true);
    base.export("older.jmgbak").await;
    let ev = base
        .seed_evidence(
            919,
            origin(501, 502, 503),
            b"live-only-evidence-must-be-cleaned-up",
        )
        .await;
    crate::db::record_backup_audit(
        &base.core,
        crate::db::BackupAuditInsert {
            created_at: 1_733_220_500,
            actor_user_id: 42,
            action: crate::db::BackupAuditAction::RestorePreviewed,
            core_schema_version: Some(CORE_SCHEMA_VERSION),
            guild_schema_versions: BTreeMap::new(),
            archive_checksum: Some("a".repeat(64)),
            outcome: crate::db::BackupAuditOutcome::Success,
            detail: Some("preview must survive restore".to_owned()),
        },
    )
    .await
    .unwrap();
    let template = base.into_template();

    for (label, listing_fails) in [("listing_ok", false), ("listing_fails", true)] {
        let f = template.clone_fixture(label);
        f.arm_fence().await;
        let hooks = RestoreTestHooks {
            fail_post_restore_evidence_listing: listing_fails,
            ..Default::default()
        };
        let outcome = f
            .restore("older.jmgbak", "pre-orphan.jmgbak", Some(hooks))
            .await
            .unwrap();
        assert_eq!(outcome.pre_restore_backup.evidence_objects, 1, "{label}");
        assert_eq!(f.evidence_stored(&ev).await, listing_fails, "{label}");
        let audit = crate::db::list_backup_audit(&f.core, 20).await.unwrap();
        assert!(
            audit.iter().any(|e| {
                e.action == crate::db::BackupAuditAction::RestorePreviewed
                    && e.detail.as_deref() == Some("preview must survive restore")
            }),
            "{label}: {audit:?}"
        );
    }
}

#[tokio::test]
async fn startup_recovery_replays_verified_pre_restore_after_interrupted_destructive_apply() {
    let base = BackupFixture::open("startup-recovery-base", true);
    base.insert_event(4242, r#"{"survive":"crash"}"#).await;
    let ev = base
        .seed_evidence(4242, origin(71, 72, 73), b"startup-recovery-evidence-bytes")
        .await;
    base.exec_core(
        "INSERT INTO meta (key, value) VALUES ('active_bot_generation', '5')
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .await;
    let base_recovery_dir = persistent_recovery_dir(base.core.path(), &base.dir.path);
    let pre_summary = export_deployment_to_file(
        &base.core,
        &base.tenant,
        &base_recovery_dir.join("pre-restore-crash.jmgbak"),
        ExportOptions::default(),
    )
    .await
    .unwrap();
    base.exec_core("DROP TABLE events").await;
    base.tenant
        .delete_evidence_for_rollback(&ev.object_key)
        .await
        .unwrap();
    let storage_id = base.tenant.backup_evidence_storage_id().unwrap();
    let template = base.into_template();

    // (label, [drop_meta, journal_fails, clear_fails, meta_arm_fails, drop_generation])
    for (
        label,
        [
            drop_meta,
            journal_fails,
            clear_fails,
            meta_arm_fails,
            drop_gen,
        ],
    ) in [
        ("base_replay", [false; 5]),
        ("drop_meta", [true, false, false, false, false]),
        ("journal_finish_fails", [false, true, false, false, false]),
        ("fence_clear_fails", [false, false, true, false, false]),
        ("meta_recreate_arm_fails", [true, false, false, true, false]),
        ("lost_writer_generation", [false, false, false, false, true]),
    ] {
        let dir = template.clone_dir(label);
        let core_path = dir.join("core.db");
        let recovery_dir = persistent_recovery_dir(&core_path, &dir.path);
        let journal_file = recovery_dir.join("pending-restore.json");
        let journal = make_journal(
            "crash-test-1",
            recovery_dir.join("pre-restore-crash.jmgbak"),
            pre_summary.archive_sha256.clone(),
            "applying",
        );
        write_journal(&journal_file, &journal, false);

        let meta_sql = match (drop_meta, drop_gen) {
            (true, _) => "DROP TABLE meta;",
            (false, true) => {
                "DELETE FROM meta WHERE key IN ('restore_fence', 'active_bot_generation');"
            }
            (false, false) => "DELETE FROM meta WHERE key = 'restore_fence';",
        };
        raw_exec(&core_path, meta_sql).await;

        let db_cfg = local_db_cfg(core_path.clone());
        let stores_cfg = GuildStoresConfig::default();
        let ev_cfg = local_evidence_cfg(&dir.path, true, storage_id.clone());
        let recover = |hooks: RestoreTestHooks| {
            RESTORE_TEST_HOOKS.scope(
                hooks,
                recover_interrupted_restore_before_open(
                    &db_cfg,
                    &stores_cfg,
                    &ev_cfg,
                    &recovery_dir,
                ),
            )
        };
        let fence = || raw_meta(&core_path, "restore_fence");

        if label == "base_replay" {
            let bad = PendingRestoreJournal {
                pre_restore_sha256: "0".repeat(64),
                ..journal.clone()
            };
            write_journal(&journal_file, &bad, false);
            let err = recover(Default::default()).await.unwrap_err();
            assert_err(&err, "checksum mismatch", label);
            assert_eq!(fence().await.as_deref(), Some("1"));
            write_journal(&journal_file, &journal, false);
        }

        if clear_fails {
            let hooks = RestoreTestHooks {
                fail_fence_clear_after_commit: true,
                ..Default::default()
            };
            let err = recover(hooks).await.unwrap_err();
            assert_err(&err, "injected restore_fence clear failure", label);
            assert_eq!(read_journal(&journal_file).status, "finished");
            assert_eq!(fence().await, None);
            raw_exec(
                &core_path,
                "INSERT INTO events (guild_id, event_type, data, created_at)
                 VALUES (4343, 'warn', 'after-finish', '2026-12-03 11:00:00');
                 INSERT INTO meta (key, value) VALUES ('restore_fence', '1');",
            )
            .await;
            assert!(!recover(Default::default()).await.unwrap());
            assert!(!journal_file.exists());
            assert_eq!(fence().await, None);
            let after_cnt = raw_query_i64(
                &core_path,
                "SELECT COUNT(*) FROM events WHERE data='after-finish'",
            )
            .await;
            assert_eq!(after_cnt, 1, "{label}");
            continue;
        }

        if meta_arm_fails {
            let hooks = RestoreTestHooks {
                fail_meta_fence_insert: true,
                ..Default::default()
            };
            let err = recover(hooks).await.unwrap_err();
            assert_err(&err, "failed to recreate core meta", label);
            let meta_cnt = raw_query_i64(
                &core_path,
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='meta'",
            )
            .await;
            assert_eq!(meta_cnt, 0, "{label}");
            assert!(journal_file.exists());
        }

        if journal_fails {
            let hooks = RestoreTestHooks {
                fail_journal_finish: true,
                ..Default::default()
            };
            let err = recover(hooks).await.unwrap_err();
            assert_err(&err, "could not be marked finished", label);
            assert!(journal_file.exists());
            assert_eq!(fence().await.as_deref(), Some("1"));
        }

        let hooks = RestoreTestHooks::default();
        assert!(recover(hooks.clone()).await.unwrap(), "{label}");
        let expected_fence = (!drop_meta).then_some("1");
        assert_eq!(
            hooks.fence_at_recovery.lock().as_deref(),
            expected_fence,
            "{label}"
        );
        assert_eq!(
            hooks.fence_at_core_prepare.lock().as_deref(),
            Some("1"),
            "{label}"
        );
        assert_journal_finish_steps(&hooks, label);
        let bot_gen = raw_meta(&core_path, "active_bot_generation").await;
        assert_eq!(bot_gen.as_deref(), Some("5"), "{label}");
        assert_eq!(
            hooks.fence_at_core_rows.lock().as_deref(),
            Some("1"),
            "{label}"
        );
        assert!(!journal_file.exists());

        let restored = BackupFixture::open_dir(dir, true, true, storage_id.clone());
        assert_eq!(restored.event_data(4242).await, r#"{"survive":"crash"}"#);
        assert_eq!(restored.read_evidence(&ev).await, ev.bytes);
    }
}

/// A bot killed mid-export leaves its fence armed with no journal. Startup
/// releases it only once that bot's writer lease has expired; legacy, restore
/// and API-local fences are never released this way.
#[tokio::test]
async fn startup_releases_an_export_fence_once_its_bot_lease_expired() {
    let dir = TempFixtureDir::new("abandoned-export");
    let core_path = dir.join("core.db");
    let recovery_dir = dir.join("recovery");
    std::fs::create_dir_all(&recovery_dir).unwrap();
    let killed = "a".repeat(32);
    let export = export_pause_owner(&killed, "pause");
    let expired_at = 1_733_220_000_000;
    {
        let core = Db::open(&core_path, 2).unwrap();
        assert!(
            claim_bot(
                &core,
                &killed,
                expired_at - crate::db::ACTIVE_BOT_LEASE_TTL_MS
            )
            .await
        );
    }
    let conn = raw_conn(&core_path).await;
    let db_cfg = local_db_cfg(core_path.clone());
    let (stores_cfg, ev_cfg) = (GuildStoresConfig::default(), EvidenceConfig::default());
    let recover =
        || recover_interrupted_restore_before_open(&db_cfg, &stores_cfg, &ev_cfg, &recovery_dir);

    for kept in ["", RESTORE_OWNER, "export:local:pause"] {
        conn.execute(
            "INSERT INTO meta (key, value) SELECT 'restore_fence_owner', ?1 WHERE ?1 != ''",
            [kept],
        )
        .await
        .unwrap();
        conn.execute(
            "INSERT INTO meta (key, value) VALUES ('restore_fence', '1')",
            (),
        )
        .await
        .unwrap();
        assert!(!recover().await.unwrap());
        assert_eq!(
            raw_meta(&core_path, "restore_fence").await.as_deref(),
            Some("1"),
            "{kept:?}"
        );
        conn.execute("DELETE FROM meta WHERE key LIKE 'restore_fence%'", ())
            .await
            .unwrap();
    }

    crate::db::set_raw_restore_fence(&conn, &export, true)
        .await
        .unwrap();
    assert_eq!(
        super::engine::release_abandoned_export_fence(&conn, expired_at - 1)
            .await
            .unwrap(),
        super::engine::ExportFence::Held(expired_at)
    );

    let journal_path = recovery_dir.join("pending-restore.json");
    let finished = make_journal(
        "restore:bot:earlier",
        dir.join("pre.jmgbak"),
        "0".repeat(64),
        "finished",
    );
    write_journal(&journal_path, &finished, true);
    assert!(!recover().await.unwrap());
    assert_eq!(raw_meta(&core_path, "restore_fence").await, None);
    assert!(!journal_path.exists());

    crate::db::set_raw_restore_fence(&conn, &export, true)
        .await
        .unwrap();
    assert!(!recover().await.unwrap());
    let restarted = Db::open(&core_path, 2).unwrap();
    assert!(claim_bot(&restarted, &"b".repeat(32), expired_at + 1).await);
    restarted
        .set_restore_fence(RESTORE_OWNER, true)
        .await
        .unwrap();
}

#[tokio::test]
async fn restore_succeeds_when_archive_guild_writer_epoch_exceeds_destination_generation() {
    let f = BackupFixture::open("higher-guild-epoch", false);
    f.exec_guild(
        "INSERT INTO guild_writer_epoch(singleton, generation) VALUES (1, 99)
         ON CONFLICT(singleton) DO UPDATE SET generation = excluded.generation",
    )
    .await;
    f.export("high-epoch.jmgbak").await;

    f.exec_guild("DELETE FROM guild_writer_epoch").await;
    assert!(claim_bot(&f.core, &"c".repeat(32), 2_000_000_000_000).await);
    assert_eq!(f.core.leased_generation(), Some(1));
    f.tenant.raise_held_writer_epoch().await.unwrap();

    f.arm_fence().await;
    f.restore("high-epoch.jmgbak", "pre-high-epoch.jmgbak", None)
        .await
        .unwrap();
    assert_eq!(f.guild_writer_epoch().await, 1);
}

/// Conformance with tests/models/backup-restore-lifecycle.smt2 items 8 and 10:
/// restore keeps live writer lease/fence intact against a competing writer past
/// TTL, and an older archive never downgrades the live writer generation or
/// guild writer epoch.
#[tokio::test]
async fn restore_keeps_the_live_writer_generation_over_an_older_archive() {
    let owner_a = "a".repeat(32);
    let t0 = 1_900_000_000_000_i64;

    let base = BackupFixture::open("live-gen-base", false);
    assert!(claim_bot(&base.core, &owner_a, t0).await);
    assert_eq!(base.core.leased_generation(), Some(1));
    base.tenant.raise_held_writer_epoch().await.unwrap();
    base.export("gen1.jmgbak").await;
    let template = base.into_template();

    // Case 1: active writer keeps lease & fence live past TTL against a competing writer.
    {
        let f = template.clone_fixture("lease-during-replay");
        assert!(claim_bot(&f.core, &owner_a, t0 + 1_000).await);
        let gen_a = f.core.leased_generation().expect("generation armed");
        f.arm_fence().await;
        let past_ttl = t0 + crate::db::ACTIVE_BOT_LEASE_TTL_MS + 10_000;
        let competitor = crate::db::claim_active_bot(
            &f.core,
            &"b".repeat(32),
            past_ttl,
            Arc::new(AtomicBool::new(false)),
        )
        .await;
        assert!(
            competitor.is_err() || matches!(competitor, Ok(false)),
            "{competitor:?}"
        );
        assert!(
            crate::db::renew_active_bot_during_backup_maintenance(&f.core, &owner_a, t0 + 5_000)
                .await
                .unwrap()
        );
        f.restore("gen1.jmgbak", "pre-lease.jmgbak", None)
            .await
            .unwrap();
        assert_eq!(f.core.leased_generation(), Some(gen_a));
        let lease = raw_meta(f.core.path(), "active_bot_lease").await.unwrap();
        assert!(lease.starts_with(&format!("{owner_a} ")));
    }

    // Case 2: newer destination writer generation (2) survives restoring a gen-1 archive.
    {
        let f = template.clone_fixture("newer-live-gen");
        assert!(claim_bot(&f.core, &"c".repeat(32), 2_000_000_000_000).await);
        assert_eq!(f.core.leased_generation(), Some(2));
        f.tenant.raise_held_writer_epoch().await.unwrap();
        f.arm_fence().await;
        f.restore("gen1.jmgbak", "pre-gen2.jmgbak", None)
            .await
            .unwrap();
        assert_eq!(
            raw_meta(f.core.path(), "active_bot_generation")
                .await
                .as_deref(),
            Some("2")
        );
        assert_eq!(f.guild_writer_epoch().await, 2);
    }
}

/// Conformance with tests/models/backup-restore-lifecycle.smt2 item 3: stuck
/// journal on finish keeps fence armed and fails closed; once finished and
/// unfenced, failed removal is harmless and cleared on next start or restore.
#[tokio::test]
async fn smt_backup_restore_lifecycle_stuck_journal_is_not_success() {
    use RestoreApplyError::JournalNotCleared;

    let template = DeploymentTemplate::seeded_events("stuck-journal-base").await;

    for (label, first_arm_fails, mark_fails, then_restore) in [
        ("mark_fails", false, true, false),
        ("first_arm_and_mark_fail", true, true, false),
        ("clear_fails_then_startup", false, false, false),
        ("clear_fails_then_restore", false, false, true),
    ] {
        let f = template.clone_fixture(label);
        let journal_path = f.journal_path();
        f.arm_fence().await;
        let hooks = RestoreTestHooks {
            fail_journal_finish: mark_fails,
            fail_journal_clear: !mark_fails,
            ..Default::default()
        };
        hooks
            .fail_first_journal_arm
            .store(first_arm_fails, Ordering::SeqCst);
        let result = f
            .restore("archive.jmgbak", "pre-stuck.jmgbak", Some(hooks))
            .await;

        if mark_fails {
            let err = result.unwrap_err();
            assert!(matches!(err, JournalNotCleared { .. }), "{label}: {err}");
            assert!(err.requires_manual_recovery());
            assert!(err.pre_restore_backup().is_some());
            assert!(journal_path.exists());
            assert_eq!(read_journal(&journal_path).status, "applying");
            assert_eq!(f.events().await, "archived");
            assert!(f.is_fenced().await);
            continue;
        }

        result.unwrap();
        assert!(journal_path.exists());
        assert_eq!(read_journal(&journal_path).status, "finished");
        let raw = std::fs::read(&journal_path).unwrap();
        assert!(serde_json::from_slice::<PendingRestoreJournal>(&raw).is_err());
        assert!(!f.is_fenced().await);
        assert_eq!(f.events().await, "archived");
        f.add_event("after").await;

        if then_restore {
            f.arm_fence().await;
            f.restore("archive.jmgbak", "pre-stuck-2.jmgbak", None)
                .await
                .unwrap();
            assert!(!journal_path.exists());
            assert_eq!(f.events().await, "archived");
        } else {
            assert!(!f.recover_startup(None).await.unwrap());
            assert!(!journal_path.exists());
            assert_eq!(f.events().await, "archived,after");
        }
    }
}

/// A rollback that cannot re-arm the fence rolls nothing back, evidence
/// included, so evidence written by the failed restore survives.
#[tokio::test]
async fn rollback_without_the_fence_keeps_the_evidence_the_restore_wrote() {
    let f = BackupFixture::open("rollback-no-fence-ev", true);
    let ev = f
        .seed_evidence(
            929,
            origin(601, 602, 603),
            b"evidence-the-failed-restore-wrote",
        )
        .await;
    f.export("ev.jmgbak").await;

    f.tenant
        .delete_evidence_for_rollback(&ev.object_key)
        .await
        .unwrap();
    f.exec_guild("DROP TRIGGER IF EXISTS guild_evidence_delete; DELETE FROM guild_case_evidence;")
        .await;
    assert!(!f.evidence_stored(&ev).await);

    let hooks = RestoreTestHooks {
        fail_rollback_rearm: true,
        ..Default::default()
    };
    hooks.fail_after_bootstrap.store(true, Ordering::SeqCst);
    f.arm_fence().await;
    let err = f
        .restore("ev.jmgbak", "pre-ev.jmgbak", Some(hooks))
        .await
        .unwrap_err();
    assert!(
        matches!(err, RestoreApplyError::RollbackFailed { .. }),
        "{err}"
    );
    assert!(f.evidence_stored(&ev).await);
}

/// Conformance with tests/models/backup-restore-lifecycle.smt2 items 5 and 6:
/// failure after bootstrap re-arms the fence before rollback; if re-arm fails,
/// nothing is replayed, journal stays `recovery_required`, and startup recovers.
#[tokio::test]
async fn smt_backup_restore_lifecycle_rollback_rearms_the_fence_after_bootstrap() {
    use RestoreApplyError::*;

    let template = DeploymentTemplate::seeded_events("rollback-fence-base").await;

    for (label, rearm_fails, journal_fails) in [
        ("rollback_ok", false, false),
        ("rearm_fails_then_startup_recovers", true, false),
        ("journal_finish_fails_on_rollback", false, true),
    ] {
        let f = template.clone_fixture(label);
        let journal_path = f.journal_path();
        let hooks = RestoreTestHooks {
            fail_rollback_rearm: rearm_fails,
            fail_journal_finish: journal_fails,
            ..Default::default()
        };
        hooks.fail_after_bootstrap.store(true, Ordering::SeqCst);
        f.arm_fence().await;
        let err = f
            .restore("archive.jmgbak", "pre-rb.jmgbak", Some(hooks.clone()))
            .await
            .unwrap_err();
        assert_err(
            &err,
            "injected failure after post-restore core bootstrap",
            label,
        );

        if rearm_fails {
            assert!(matches!(err, RollbackFailed { .. }), "{label}: {err}");
            assert_eq!(*hooks.fence_at_rollback.lock(), None);
            assert_eq!(*hooks.fence_at_evidence_rollback.lock(), None);
            assert!(!f.is_fenced().await);
            assert_eq!(read_journal(&journal_path).status, "recovery_required");
            assert_eq!(f.events().await, "archived");

            let fail_boot = RestoreTestHooks::default();
            fail_boot.fail_after_bootstrap.store(true, Ordering::SeqCst);
            let e1 = f.recover_startup(Some(fail_boot)).await.unwrap_err();
            assert_err(
                e1,
                "injected failure after post-restore core bootstrap",
                "startup_boot",
            );
            assert!(f.is_fenced().await);
            assert!(journal_path.exists());

            let fail_finish = RestoreTestHooks {
                fail_journal_finish: true,
                ..Default::default()
            };
            let e2 = f
                .recover_startup(Some(fail_finish.clone()))
                .await
                .unwrap_err();
            assert_err(e2, "could not be marked finished", "startup_finish");
            assert_eq!(
                fail_finish.fence_at_journal_clear.lock().as_deref(),
                Some("1")
            );
            assert_eq!(fail_finish.fence_at_core_rows.lock().as_deref(), Some("1"));
            assert!(f.is_fenced().await);
            assert!(journal_path.exists());

            assert!(f.recover_startup(None).await.unwrap());
            assert!(!f.is_fenced().await);
            assert!(!journal_path.exists());
        } else if journal_fails {
            assert!(
                matches!(err, JournalNotCleared { cause: Some(_), .. }),
                "{label}: {err}"
            );
            assert!(err.requires_manual_recovery());
            assert_eq!(*hooks.fence_at_rollback.lock(), Some(true));
            assert!(journal_path.exists());
        } else {
            assert!(matches!(err, RolledBack { .. }), "{label}: {err}");
            assert_eq!(*hooks.fence_at_rollback.lock(), Some(true));
            assert_eq!(*hooks.fence_at_evidence_rollback.lock(), Some(true));
            assert_journal_finish_steps(&hooks, label);
            assert!(!f.is_fenced().await);
            assert!(!journal_path.exists());
        }
        assert_eq!(f.events().await, "archived,live-only");
    }
}

/// Conformance with tests/models/backup-restore-lifecycle.smt2:
/// - (1, 2) unfenced restore refuses before any mutation, pre-restore, or journal
/// - (3) fenced restore keeps the journal naming verified pre-restore until finalization
/// - (5) mismatched journal checksum fails closed and leaves the fence armed
/// - pre-existing `applying` and leftover `finished` journals refuse safely
#[tokio::test]
async fn smt_backup_restore_lifecycle_fence_journal_and_recovery_conformance() {
    use RestoreApplyError::*;

    let template = DeploymentTemplate::seeded_events("smt-lifecycle-base").await;

    // 1. Main lifecycle: unfenced refusal, fence ownership, fenced apply, checksum mismatch.
    {
        let f = template.clone_fixture("lifecycle-main");
        let journal_path = f.journal_path();
        let pre = f.join("pre-fenced.jmgbak");

        let refused = f
            .restore("archive.jmgbak", "pre-unfenced.jmgbak", None)
            .await
            .unwrap_err();
        assert!(matches!(refused, RejectedBeforeMutation(_)), "{refused}");
        assert_err(&refused, "restore_fence is not armed", "unfenced");
        assert!(!f.join("pre-unfenced.jmgbak").exists());
        assert!(!journal_path.exists());
        assert_eq!(f.events().await, "archived,live-only");

        f.arm_fence().await;
        for arm in [true, false] {
            assert!(
                f.core
                    .set_restore_fence("export:other:pause", arm)
                    .await
                    .is_err()
            );
            assert!(f.core.owns_restore_fence(RESTORE_OWNER).await.unwrap());
        }
        let mut observed = Vec::new();
        let hooks = RestoreTestHooks {
            journal_path: Some(journal_path.clone()),
            ..Default::default()
        };
        RESTORE_TEST_HOOKS
            .scope(
                hooks.clone(),
                apply_restore_to_deployment(
                    &f.core,
                    &f.tenant,
                    restore_options(&f.join("archive.jmgbak"), &pre),
                    |phase, _| {
                        if matches!(
                            phase,
                            RestorePhase::ApplyingDatabases | RestorePhase::Bootstrapping
                        ) {
                            let j = read_journal(&journal_path);
                            assert_eq!(j.status, "applying");
                            assert_eq!(j.pre_restore_path, pre);
                            assert_eq!(
                                j.pre_restore_sha256,
                                verify_archive_file(&pre, None).unwrap().archive_sha256
                            );
                        }
                        observed.push(phase);
                    },
                ),
            )
            .await
            .unwrap();
        assert_eq!(*hooks.journal_at_finalize.lock(), Some(true));
        assert_journal_finish_steps(&hooks, "fenced_lifecycle");
        assert!(observed.contains(&RestorePhase::Bootstrapping));
        assert_eq!(observed.last(), Some(&RestorePhase::Complete));
        assert!(!journal_path.exists());
        assert!(!f.is_fenced().await);
        f.core
            .set_restore_fence(RESTORE_OWNER, false)
            .await
            .unwrap();
        assert_eq!(f.events().await, "archived");

        f.write_journal(
            "rst-mismatch",
            "pre-fenced.jmgbak",
            &"0".repeat(64),
            "recovery_required",
            false,
        );
        assert_err(
            f.recover_startup(None).await.unwrap_err(),
            "checksum mismatch",
            "mismatch",
        );
        assert!(journal_path.exists());
        assert!(f.is_fenced().await);
        assert_eq!(f.events().await, "archived");
    }

    // 2. Pre-existing `applying` journal refuses before taking a pre-restore backup.
    {
        let f = template.clone_fixture("pending-applying");
        let earlier = f.write_journal(
            "rst-earlier",
            "pre-earlier.jmgbak",
            &"00".repeat(32),
            "applying",
            false,
        );
        f.arm_fence().await;
        let err = f
            .restore("archive.jmgbak", "pre-pending.jmgbak", None)
            .await
            .unwrap_err();
        assert!(matches!(err, EarlierRestorePending(_)), "{err}");
        assert!(err.requires_manual_recovery());
        assert!(err.pre_restore_backup().is_none());
        assert_err(&err, "an earlier restore still needs recovery", "applying");
        assert_eq!(std::fs::read(f.journal_path()).unwrap(), earlier);
        assert!(!f.join("pre-pending.jmgbak").exists());
        assert_eq!(f.events().await, "archived,live-only");
    }

    // 3. Leftover `finished` journal that cannot be replaced is reported cleanly.
    {
        let f = template.clone_fixture("leftover-finished");
        let earlier = f.write_journal(
            "rst-earlier-finished",
            "pre-earlier.jmgbak",
            &"00".repeat(32),
            "finished",
            true,
        );
        let hooks = RestoreTestHooks {
            fail_journal_write_before_rename: true,
            fail_journal_clear: true,
            ..Default::default()
        };
        f.arm_fence().await;
        let err = f
            .restore("archive.jmgbak", "pre-leftover.jmgbak", Some(hooks))
            .await
            .unwrap_err();
        let msg = format!("{err}");
        assert!(matches!(err, RejectedBeforeMutation(_)), "{msg}");
        assert_err(&msg, "an earlier restore's finished journal", "leftover");
        assert!(!msg.contains("next start replays"), "{msg}");
        assert_eq!(std::fs::read(f.journal_path()).unwrap(), earlier);
        assert!(f.recover_startup(None).await.is_err());
        assert!(f.core.owns_restore_fence(RESTORE_OWNER).await.unwrap());
        f.core
            .set_restore_fence(RESTORE_OWNER, false)
            .await
            .unwrap();
        f.recover_startup(None).await.unwrap();
        assert!(!f.is_fenced().await);
        assert!(!f.journal_path().exists());
        assert_eq!(f.events().await, "archived,live-only");
    }
}

/// A guild store whose evidence journal cannot be listed refuses the restore
/// before any write when both archive and destination use evidence; archives
/// without evidence or destinations with evidence disabled restore cleanly.
#[tokio::test]
async fn restore_refuses_when_existing_evidence_cannot_be_listed() {
    let base = BackupFixture::open("ev-list-base", true);
    base.add_event("archived").await;
    assert!(base.export("with-ev.jmgbak").await.1.evidence_included);
    base.add_event("live-only").await;
    let template = base.into_template();

    let no_ev = BackupFixture::open("ev-list-no-ev", false);
    no_ev.add_event("archived").await;
    assert!(!no_ev.export("without-ev.jmgbak").await.1.evidence_included);
    no_ev.add_event("live-only").await;

    for (label, f, archive_name, expect_refusal) in [
        (
            "with_ev_on_ev_dest",
            BackupFixture::open_dir(
                template.clone_dir("with_ev_on_ev_dest"),
                true,
                false,
                String::new(),
            ),
            "with-ev.jmgbak",
            true,
        ),
        ("no_ev_on_no_ev_dest", no_ev, "without-ev.jmgbak", false),
        (
            "with_ev_on_no_ev_dest",
            BackupFixture::open_dir(
                template.clone_dir("with_ev_on_no_ev_dest"),
                false,
                false,
                String::new(),
            ),
            "with-ev.jmgbak",
            false,
        ),
    ] {
        f.exec_guild(
            "ALTER TABLE guild_case_evidence RENAME TO guild_case_evidence_moved;
             CREATE TABLE guild_case_evidence (unrelated INTEGER);",
        )
        .await;

        f.arm_fence().await;
        let result = f
            .restore(archive_name, "pre-evidence-list-fails.jmgbak", None)
            .await;
        if !expect_refusal {
            result.unwrap();
            assert_eq!(f.events().await, "archived", "{label}");
            continue;
        }
        let err = result.unwrap_err();
        assert!(
            matches!(err, RestoreApplyError::RejectedBeforeMutation(_)),
            "{label}: {err}"
        );
        assert_err(&err, "failed to list existing evidence", label);
        assert!(!f.join("pre-evidence-list-fails.jmgbak").exists());
        assert!(!f.journal_path().exists());
        assert_eq!(f.events().await, "archived,live-only");
    }
}

/// A pre-apply journal whose directory sync fails is removed before refusal;
/// when removal/put-back/recheck fails, the error accurately reports journal
/// disposition and preserves manual-recovery fencing.
#[tokio::test]
async fn unsynced_pre_apply_journal_is_not_left_behind() {
    use RestoreApplyError::*;

    #[derive(Clone, Copy, PartialEq)]
    enum Left {
        Nothing,
        WrittenBack,
        Unsynced,
        Gone,
        Unknown,
    }
    use Left::*;

    let template = DeploymentTemplate::seeded_events("unsynced-journal-base").await;

    // (label, [sync_once, rm, rm_sync, put_back, recheck], expected)
    for (label, [sync_once, rm, rm_sync, put_back, recheck], left) in [
        ("removed", [false; 5], Nothing),
        (
            "written_back",
            [true, true, false, false, false],
            WrittenBack,
        ),
        ("rm_unsynced", [false, true, false, false, false], Unsynced),
        ("unlink_sync", [false, false, true, false, false], Unsynced),
        ("gone", [false, false, true, true, false], Gone),
        ("unknown", [false, false, true, true, true], Unknown),
    ] {
        let f = template.clone_fixture(label);
        let journal_path = f.journal_path();
        let hooks = RestoreTestHooks {
            fail_journal_write_sync: !sync_once,
            fail_journal_clear: rm,
            fail_journal_clear_sync: rm_sync,
            fail_journal_put_back: put_back,
            fail_journal_recheck: recheck,
            ..Default::default()
        };
        hooks
            .fail_journal_write_sync_once
            .store(sync_once, Ordering::SeqCst);
        f.arm_fence().await;
        let err = f
            .restore("archive.jmgbak", "pre-unsynced.jmgbak", Some(hooks))
            .await
            .unwrap_err();
        let message = format!("{err}");
        assert_err(&message, "injected journal directory sync failure", label);

        if left == Nothing {
            assert!(
                matches!(err, RejectedBeforeMutation(_)),
                "{label}: {message}"
            );
            assert!(!journal_path.exists());
            assert_eq!(f.events().await, "archived,live-only");
            continue;
        }
        assert!(
            matches!(err, JournalNotCleared { .. }),
            "{label}: {message}"
        );
        assert!(err.requires_manual_recovery());
        assert!(f.is_fenced().await);
        let expected = match left {
            WrittenBack => "the journal was written back",
            Unsynced => "is on disk but could not be synced",
            Gone => "could not be written back either",
            Unknown => "could not be checked",
            Nothing => unreachable!(),
        };
        assert_err(&message, expected, label);
        if matches!(left, Gone | Unknown) {
            assert!(!journal_path.exists());
            if left == Gone {
                assert!(
                    !message.contains("next start replays"),
                    "{label}: {message}"
                );
            } else {
                assert_err(&message, "only if it is not", label);
            }
        } else {
            assert!(journal_path.exists());
            assert!(f.recover_startup(None).await.unwrap());
            assert!(!f.is_fenced().await);
            assert!(!journal_path.exists());
        }
        assert_eq!(f.events().await, "archived,live-only");
    }
}

/// On-startup recovery error & fence-clear edges: uncheckable recovery path,
/// corrupt journal on both recovery entrypoints, and failed fence clear after
/// commit marking the journal finished so the next start clears without replay.
#[tokio::test]
async fn startup_recovery_error_and_fence_clear_edges() {
    let template = DeploymentTemplate::empty("startup-edges-base", false);

    // Case 1: uncheckable recovery path (regular file -> NotADirectory) fails closed.
    {
        let f = template.clone_fixture("uncheckable-recovery");
        let recovery = f.join("recovery");
        std::fs::write(&recovery, b"not a directory").unwrap();
        let err = recover_interrupted_restore_on_startup(&f.core, &f.tenant, &recovery, "!", 30)
            .await
            .unwrap_err();
        assert_err(
            &err,
            "cannot check for restore recovery journal",
            "uncheckable",
        );
    }

    // Case 2: corrupt journal is refused with fence armed on both recovery paths.
    {
        let f = template.clone_fixture("corrupt-journal");
        let journal_path = f.journal_path();
        std::fs::write(&journal_path, b"{not json").unwrap();
        assert_err(
            f.recover_startup(None).await.unwrap_err(),
            "corrupt",
            "corrupt_on_startup",
        );
        assert!(f.is_fenced().await);

        f.exec_core("DELETE FROM meta WHERE key='restore_fence'")
            .await;
        let dir = f.close();
        let core_path = dir.join("core.db");
        let err = recover_interrupted_restore_before_open(
            &local_db_cfg(core_path.clone()),
            &GuildStoresConfig::default(),
            &EvidenceConfig::default(),
            &dir.path,
        )
        .await
        .unwrap_err();
        assert_err(&err, "corrupt", "corrupt_before_open");
        assert_eq!(
            raw_meta(&core_path, "restore_fence").await.as_deref(),
            Some("1")
        );
        assert!(journal_path.exists());
    }

    // Case 3: on-startup recovery refusing when fence clear fails after commit marks
    // journal finished; next start clears the fence without replaying over new writes.
    {
        let f = template.clone_fixture("startup-clear-fails");
        f.add_event("archived").await;
        let (_, summary) = f.export("pre-startup-clear.jmgbak").await;
        let journal_path = f.journal_path();
        f.write_journal(
            "rst-clear-fails",
            "pre-startup-clear.jmgbak",
            &summary.archive_sha256,
            "applying",
            false,
        );

        let hooks = RestoreTestHooks {
            fail_fence_clear_after_commit: true,
            ..Default::default()
        };
        let err = f.recover_startup(Some(hooks)).await.unwrap_err();
        assert_err(&err, "restore_fence could not be cleared", "clear_fails");
        assert_eq!(read_journal(&journal_path).status, "finished");
        assert_eq!(f.events().await, "archived");
        f.add_event("after").await;
        f.core
            .set_restore_fence("rst-clear-fails", true)
            .await
            .unwrap();
        assert!(!f.recover_startup(None).await.unwrap());
        assert!(!f.is_fenced().await);
        assert!(!journal_path.exists());
        assert_eq!(f.events().await, "archived,after");
    }
}
