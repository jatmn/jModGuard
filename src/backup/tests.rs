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
    EvidenceOrigin, GUILD_SCHEMA_FAMILY, GuildDataStore, GuildStoreOptions, RecordCase,
};
use crate::db::{CORE_SCHEMA_FAMILY, CORE_SCHEMA_VERSION, Db, DbOpenOptions};
use crate::tenant::TenantRuntime;
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufReader, BufWriter};
use std::path::{Path, PathBuf};

struct TempFixtureDir {
    path: PathBuf,
}

impl TempFixtureDir {
    fn new(label: &str) -> Self {
        let base = std::env::temp_dir().join(format!(
            "jmg-backup-test-{label}-{:016x}",
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(&base).unwrap();
        Self { path: base }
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

const RESTORE_OWNER: &str = "restore:bot:fixture";

fn open_fixture_deployment(dir: &TempFixtureDir, with_evidence: bool) -> (Db, TenantRuntime) {
    let core_path = dir.join("core.db");
    let db = Db::open(&core_path, 4).unwrap();
    let db_cfg = DbConfig {
        path: core_path,
        url: String::new(),
        token: String::new(),
        pool_size: 4,
    };
    let stores_cfg = GuildStoresConfig::default();
    let evidence_cfg = if with_evidence {
        let ev_root = dir.join("evidence");
        std::fs::create_dir_all(&ev_root).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&ev_root, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        EvidenceConfig {
            backend: "local".to_owned(),
            root: ev_root,
            storage_id: String::new(),
            ..EvidenceConfig::default()
        }
    } else {
        EvidenceConfig {
            backend: "none".to_owned(),
            ..EvidenceConfig::default()
        }
    };
    let tenant = TenantRuntime::open(&db, &db_cfg, &stores_cfg, &evidence_cfg).unwrap();
    (db, tenant)
}

fn sample_case(subject_id: i64, reason: &str) -> CaseData {
    CaseData {
        ban_attempt_tag: None,
        source: CaseSource::Application {
            operation_id: CaseId::new(),
        },
        action: CaseAction::Warning,
        outcome: CaseOutcome::Succeeded,
        subject_id,
        actor_id: Some(42),
        occurred_at_ms: 1_733_220_001_000,
        reason: Some(reason.to_owned()),
        evidence: CaseEvidence::Unavailable,
        redacted: CaseRedaction::default(),
    }
}

async fn collect_schema_objects(db: &libsql::Database) -> BTreeMap<(String, String), String> {
    let conn = db.connect().unwrap();
    let mut rows = conn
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

#[tokio::test]
async fn round_trip_preserves_schema_triggers_indexes_blobs_autoincrement_without_rowid_and_evidence()
 {
    let dir = TempFixtureDir::new("roundtrip");
    let (core, tenant) = open_fixture_deployment(&dir, true);

    // Populate core:
    // 1. events (AUTOINCREMENT + virtual generated columns list_date & list_id)
    // 2. bunny_cost_snapshots (WITHOUT ROWID + 32-byte BLOB source_digest)
    // 3. active guild enrollment
    let blob_digest: Vec<u8> = (0u8..32u8)
        .map(|i| i.wrapping_mul(7).wrapping_add(3))
        .collect();
    {
        let conn = core.raw_database().connect().unwrap();
        for i in 1..=5 {
            conn.execute(
                "INSERT INTO events (guild_id, event_type, data, created_at)
                 VALUES (?1, 'warn', ?2, '2026-12-03 10:00:00')",
                libsql::params![777_i64, format!(r#"{{"n":{i}}}"#)],
            )
            .await
            .unwrap();
        }
        // Delete trailing row so sqlite_sequence.seq (5) > MAX(id) (4)!
        conn.execute("DELETE FROM events WHERE id = 5", ())
            .await
            .unwrap();
        conn.execute(
            "INSERT INTO bunny_cost_snapshots (service, month, source_digest, fetched_at, data)
             VALUES ('database', 202612, ?1, 1733220000, '{\"rows\":123}')",
            libsql::params![blob_digest.clone()],
        )
        .await
        .unwrap();
    }

    // Enroll guild 777, record a case and capture real binary evidence in local backend.
    let enrollment = crate::db::enroll_guild(&core, 777, 1_733_220_000_000)
        .await
        .unwrap()
        .expect("enrolled");
    let scope = tenant
        .activate(enrollment.clone())
        .await
        .unwrap()
        .expect("live scope");
    let RecordCase::Created(case_id) = tenant
        .record_selected_case(enrollment.clone(), sample_case(9001, "round-trip case"))
        .await
        .unwrap()
        .expect("case recorded")
    else {
        panic!("expected Created case");
    };
    let evidence_bytes: Vec<u8> = (0u8..255u8).cycle().take(4096).collect();
    let ev_src_path = dir.join("attachment.bin");
    std::fs::write(&ev_src_path, &evidence_bytes).unwrap();
    let origin = EvidenceOrigin {
        channel_id: 1001,
        message_id: 2002,
        attachment_id: 3003,
    };
    let ev_id = crate::tenant::attachment_evidence_id(&origin).unwrap();
    let ev_state = tenant
        .capture_selected_attachment(
            enrollment.clone(),
            case_id.clone(),
            origin,
            evidence_bytes.len() as u64,
            ev_src_path,
        )
        .await
        .unwrap();
    assert_eq!(
        ev_state,
        Some(crate::db::guild_data::EvidenceState::Available)
    );

    // Snapshot original schema objects for core and guild store.
    let orig_core_objects = collect_schema_objects(&core.raw_database()).await;
    let store_id = tenant.configured_stores()[0].id().clone();
    let (store_raw, _) = tenant
        .open_store_raw_for_backup(&store_id, true)
        .await
        .unwrap();
    let orig_guild_objects = collect_schema_objects(&store_raw).await;
    assert!(
        orig_guild_objects
            .keys()
            .filter(|(t, _)| t == "trigger")
            .count()
            >= 30,
        "fixture must exercise real guild triggers"
    );

    // Export complete backup (unencrypted, evidence included by default).
    let archive_path = dir.join("backup.jmgbak");
    let exported =
        export_deployment_to_file(&core, &tenant, &archive_path, ExportOptions::default())
            .await
            .unwrap();
    assert!(exported.evidence_included);
    assert_eq!(exported.evidence_objects, 1);
    assert_eq!(exported.evidence_bytes, evidence_bytes.len() as u64);
    assert_eq!(exported.core_schema_version, CORE_SCHEMA_VERSION);
    assert!(!peek_archive_encryption(&archive_path).unwrap());

    // Verify no secrets or config markers leaked into archive.
    let archive_raw = std::fs::read(&archive_path).unwrap();
    let archive_text = String::from_utf8_lossy(&archive_raw);
    assert!(!archive_text.contains("JMODGUARD_DB_TOKEN"));
    assert!(!archive_text.contains("client_secret"));

    // Mutate live core + guild + evidence so restore must genuinely replace them.
    {
        let conn = core.raw_database().connect().unwrap();
        conn.execute("DELETE FROM bunny_cost_snapshots", ())
            .await
            .unwrap();
        conn.execute("DELETE FROM events", ()).await.unwrap();
    }
    // Remove the original evidence object and replace the guild store with a newer
    // case/evidence so both SQL and evidence diverge cleanly before restore.
    let obj_key = format!(
        "evidence/{}/{}/{}/{}",
        scope.guild_id(),
        scope.enrollment().id,
        case_id.as_str(),
        ev_id.as_str()
    );
    let _ = tenant
        .store(&scope)
        .await
        .unwrap()
        .remove_case(scope.clone(), case_id.clone())
        .await
        .unwrap();
    tenant
        .cleanup_owned_evidence(&tenant.store(&scope).await.unwrap(), &scope)
        .await
        .unwrap();
    assert!(
        tenant
            .read_evidence_for_backup(
                &obj_key,
                evidence_bytes.len() as u64,
                &sha256_hex(&evidence_bytes)
            )
            .await
            .is_err(),
        "evidence object must be gone before restore"
    );

    // Preview restore.
    let preview = preview_restore_archive(&core, &tenant, &archive_path, None)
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

    core.set_restore_fence(RESTORE_OWNER, true).await.unwrap();
    // Apply restore with automatic pre-restore backup.
    let pre_restore_path = dir.join("pre-restore.jmgbak");
    let outcome = apply_restore_to_deployment(
        &core,
        &tenant,
        RestoreOptions {
            fence_owner: RESTORE_OWNER,
            archive_path: &archive_path,
            pre_restore_path: &pre_restore_path,
            password: None,
            default_prefix: "!",
            retention_days: 30,
        },
        |_, _| {},
    )
    .await
    .unwrap();
    assert_eq!(outcome.evidence_restored, 1);
    assert!(pre_restore_path.exists());
    let pre_verified = verify_archive_file(&pre_restore_path, None).unwrap();
    assert_eq!(
        pre_verified.archive_sha256,
        outcome.pre_restore_backup.archive_sha256
    );

    // Assert exact schema object parity (tables, indexes, triggers, views)!
    let restored_core_objects = collect_schema_objects(&core.raw_database()).await;
    assert_eq!(restored_core_objects, orig_core_objects);
    let (restored_store_raw, _) = tenant
        .open_store_raw_for_backup(&store_id, true)
        .await
        .unwrap();
    let restored_guild_objects = collect_schema_objects(&restored_store_raw).await;
    assert_eq!(restored_guild_objects, orig_guild_objects);

    // Assert exact BLOB bytes, generated columns, and AUTOINCREMENT sqlite_sequence!
    let (restored_blob, event_count, seq_val, generated_id) = core
        .with_conn(|conn| {
            let tx = conn.transaction_primary_snapshot()?;
            let blob: Vec<u8> = tx.query_row(
                "SELECT source_digest FROM bunny_cost_snapshots WHERE service='database' AND month=202612",
                (),
                |r| Ok(r.get(0)?),
            )?;
            let count: i64 = tx.query_row("SELECT COUNT(*) FROM events", (), |r| Ok(r.get(0)?))?;
            let seq: i64 = tx.query_row(
                "SELECT seq FROM sqlite_sequence WHERE name='events'",
                (),
                |r| Ok(r.get(0)?),
            )?;
            let gen_id: i64 = tx.query_row(
                "SELECT list_id FROM events WHERE id = 4",
                (),
                |r| Ok(r.get(0)?),
            )?;
            tx.finish_read()?;
            Ok((blob, count, seq, gen_id))
        })
        .await
        .unwrap();
    assert_eq!(
        restored_blob, blob_digest,
        "BLOB bytes must round-trip identically"
    );
    assert_eq!(event_count, 4);
    assert_eq!(
        seq_val, 5,
        "AUTOINCREMENT sqlite_sequence must be preserved"
    );
    assert_eq!(
        generated_id, 4,
        "virtual generated column must evaluate after restore"
    );

    // Assert restored evidence bytes match original byte-for-byte via production reader!
    let (_, restored_ev_bytes) = tenant
        .read_available_evidence(enrollment, case_id, ev_id)
        .await
        .unwrap()
        .expect("evidence available");
    assert_eq!(restored_ev_bytes, evidence_bytes);
}

#[tokio::test]
async fn encryption_round_trip_wrong_password_and_tamper_refusal() {
    let dir = TempFixtureDir::new("encrypted");
    let (core, tenant) = open_fixture_deployment(&dir, false);
    let archive_path = dir.join("secret.jmgbak");

    let exported = export_deployment_to_file(
        &core,
        &tenant,
        &archive_path,
        ExportOptions {
            include_evidence: false,
            password: Some("correct-horse-battery-staple".to_owned()),
        },
    )
    .await
    .unwrap();
    assert!(exported.encrypted);
    assert!(peek_archive_encryption(&archive_path).unwrap());

    // Missing password must fail.
    assert!(verify_archive_file(&archive_path, None).is_err());
    // Wrong password must fail.
    assert!(verify_archive_file(&archive_path, Some("wrong-password")).is_err());
    // Correct password succeeds.
    let verified =
        verify_archive_file(&archive_path, Some("correct-horse-battery-staple")).unwrap();
    assert!(verified.encrypted);
    assert!(!verified.manifest.evidence.included);

    // Flip one byte in ciphertext -> AEAD verification must fail.
    let mut bytes = std::fs::read(&archive_path).unwrap();
    let idx = bytes.len() - 10;
    bytes[idx] ^= 0x01;
    let tampered = dir.join("tampered.jmgbak");
    std::fs::write(&tampered, &bytes).unwrap();
    assert!(verify_archive_file(&tampered, Some("correct-horse-battery-staple")).is_err());
}

#[tokio::test]
async fn cross_version_older_archive_migrates_forward_while_newer_and_foreign_are_refused() {
    let dir = TempFixtureDir::new("cross-version");
    let (core, tenant) = open_fixture_deployment(&dir, false);
    let store_id = tenant.configured_stores()[0].id().clone();

    // Create a real older-version core (v33) and older guild store (v24) in a separate fixture,
    // export them, then restore into the live current deployment and verify normal migration runs!
    let old_core_path = dir.join("old-core.db");
    let old_core_raw = libsql::Builder::new_local(&old_core_path)
        .build()
        .await
        .unwrap();
    {
        let conn = old_core_raw.connect().unwrap();
        let steps: &[(i64, &str)] = &[
            (23, include_str!("../../migrations/0023_baseline.sql")),
            (24, include_str!("../../migrations/0024_known_spam.sql")),
            (
                25,
                include_str!("../../migrations/0025_analytics_member_daily.sql"),
            ),
            (
                26,
                include_str!("../../migrations/0026_guild_join_info.sql"),
            ),
            (27, include_str!("../../migrations/0027_ban_list.sql")),
            (
                28,
                include_str!("../../migrations/0028_resource_rollups.sql"),
            ),
            (
                29,
                include_str!("../../migrations/0029_cleanup_delete_journal.sql"),
            ),
            (30, include_str!("../../migrations/0030_audit_log_date.sql")),
            (
                31,
                include_str!("../../migrations/0031_bunny_cost_snapshots.sql"),
            ),
            (32, include_str!("../../migrations/0032_server_admins.sql")),
            (33, include_str!("../../migrations/0033_system_admins.sql")),
        ];
        for &(ver, sql) in steps {
            conn.execute_batch(sql).await.unwrap();
            conn.execute(&format!("PRAGMA user_version = {ver}"), ())
                .await
                .unwrap();
        }
        conn.execute(
            "INSERT INTO events (guild_id, event_type, data, created_at)
             VALUES (555, 'warn', '{\"from\":\"v33\"}', '2026-12-01 00:00:00')",
            (),
        )
        .await
        .unwrap();
    }

    // Build an older guild store at v24 using the production historical fixture helper.
    let old_guild_path = dir.join("old-guild.db");
    let expected_reg = tenant.configured_stores()[0].clone();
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
    let old_guild_raw = libsql::Builder::new_local(&old_guild_path)
        .build()
        .await
        .unwrap();

    // Package v33 core + v24 guild store into a valid archive using our real exporter.
    let old_archive = dir.join("old-v33-g24.jmgbak");
    {
        let file = File::create(&old_archive).unwrap();
        let mut writer = ArchiveFrameWriter::new(BufWriter::new(file), None).unwrap();
        let header = ArchiveHeader {
            format_version: 1,
            product: "jmodguard".to_owned(),
            release_version: "0.2.3".to_owned(),
            created_at: "2026-12-01T00:00:00Z".to_owned(),
            created_at_unix: 1764547200,
            core_schema_family: CORE_SCHEMA_FAMILY.to_owned(),
            core_schema_version: 33,
            guild_stores: vec![ArchiveStoreMeta {
                store_id: store_id.as_str().to_owned(),
                policy: StorePolicyWire::from(expected_reg.policy()),
                schema_family: GUILD_SCHEMA_FAMILY.to_owned(),
                schema_version: 24,
            }],
            evidence_included: false,
            evidence_storage_id: None,
        };
        let _ = writer.write_json_frame(TAG_HEADER, &header, true).unwrap();
        let core_conn = old_core_raw.connect().unwrap();
        let core_part =
            super::sql::export_database_part(&core_conn, DbTarget::Core, true, &mut writer)
                .await
                .unwrap();
        let guild_conn = old_guild_raw.connect().unwrap();
        let guild_part = super::sql::export_database_part(
            &guild_conn,
            DbTarget::GuildStore {
                store_id: store_id.as_str().to_owned(),
            },
            false,
            &mut writer,
        )
        .await
        .unwrap();
        let manifest = ArchiveManifest {
            core: DbInventoryEntry {
                target: DbTarget::Core,
                schema_family: core_part.schema.schema_family,
                schema_version: core_part.schema.schema_version,
                tables: core_part.schema.tables.len(),
                indexes: core_part.schema.indexes.len(),
                triggers: core_part.schema.triggers.len(),
                views: core_part.schema.views.len(),
                rows: core_part.summary.row_count,
                part_sha256: core_part.summary.part_sha256,
            },
            guild_stores: vec![DbInventoryEntry {
                target: DbTarget::GuildStore {
                    store_id: store_id.as_str().to_owned(),
                },
                schema_family: guild_part.schema.schema_family,
                schema_version: guild_part.schema.schema_version,
                tables: guild_part.schema.tables.len(),
                indexes: guild_part.schema.indexes.len(),
                triggers: guild_part.schema.triggers.len(),
                views: guild_part.schema.views.len(),
                rows: guild_part.summary.row_count,
                part_sha256: guild_part.summary.part_sha256,
            }],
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

    // Preview confirms compatibility + will_migrate flags!
    let preview = preview_restore_archive(&core, &tenant, &old_archive, None)
        .await
        .unwrap();
    assert!(preview.compatible, "refusal: {:?}", preview.refusal_reason);
    assert!(preview.core.will_migrate);
    assert_eq!(preview.core.archive_version, 33);
    assert!(preview.guild_stores[0].will_migrate);
    assert_eq!(preview.guild_stores[0].archive_version, 24);

    // Apply restores and runs normal core (33 -> 36) + guild (24 -> 25) migrations!
    core.set_restore_fence(RESTORE_OWNER, true).await.unwrap();
    let pre = dir.join("pre-cross.jmgbak");
    let outcome = apply_restore_to_deployment(
        &core,
        &tenant,
        RestoreOptions {
            fence_owner: RESTORE_OWNER,
            archive_path: &old_archive,
            pre_restore_path: &pre,
            password: None,
            default_prefix: "!",
            retention_days: 30,
        },
        |_, _| {},
    )
    .await
    .unwrap();
    assert_eq!(outcome.restored_core_version, CORE_SCHEMA_VERSION);
    assert_eq!(
        outcome.restored_guild_versions.get(store_id.as_str()),
        Some(&crate::db::guild_data::SCHEMA_VERSION)
    );

    // Verify migrated core has the v33 row AND new tables (backup_audit_log)
    // and passes a fresh read-only API open!
    let restored_data: String = core
        .with_conn(|conn| {
            let tx = conn.transaction_primary_snapshot()?;
            let v: String =
                tx.query_row("SELECT data FROM events WHERE guild_id = 555", (), |r| {
                    Ok(r.get(0)?)
                })?;
            let _: i64 = tx.query_row("SELECT COUNT(*) FROM backup_audit_log", (), |r| {
                Ok(r.get(0)?)
            })?;
            tx.finish_read()?;
            Ok(v)
        })
        .await
        .unwrap();
    assert_eq!(restored_data, r#"{"from":"v33"}"#);
    let api_check = Db::open_with(DbOpenOptions {
        path: core.path().to_path_buf(),
        url: String::new(),
        token: String::new(),
        pool_size: 2,
        migrate: false,
        read_only: true,
        default_prefix: "!".to_owned(),
        retention_days: 30,
    });
    assert!(
        api_check.is_ok(),
        "API read-only open must succeed after post-restore bootstrap"
    );

    // Now test REFUSAL for newer-than-binary core version AND foreign schema family!
    let newer_archive = rewrite_archive_header_versions(
        &old_archive,
        &dir.join("newer.jmgbak"),
        CORE_SCHEMA_FAMILY,
        CORE_SCHEMA_VERSION + 1,
    );
    let newer_preview = preview_restore_archive(&core, &tenant, &newer_archive, None)
        .await
        .unwrap();
    assert!(!newer_preview.compatible);
    assert!(
        newer_preview
            .refusal_reason
            .as_deref()
            .unwrap()
            .contains("newer than this binary")
    );
    assert!(
        apply_restore_to_deployment(
            &core,
            &tenant,
            RestoreOptions {
                fence_owner: RESTORE_OWNER,
                archive_path: &newer_archive,
                pre_restore_path: &dir.join("never-created.jmgbak"),
                password: None,
                default_prefix: "!",
                retention_days: 30,
            },
            |_, _| {},
        )
        .await
        .is_err()
    );

    let foreign_archive = rewrite_archive_header_versions(
        &old_archive,
        &dir.join("foreign.jmgbak"),
        "foreign-schema-family-9",
        CORE_SCHEMA_VERSION,
    );
    let foreign_preview = preview_restore_archive(&core, &tenant, &foreign_archive, None)
        .await
        .unwrap();
    assert!(!foreign_preview.compatible);
    assert!(
        foreign_preview
            .refusal_reason
            .as_deref()
            .unwrap()
            .contains("does not match")
    );
    // Live core still intact with v33-migrated row and original family!
    let still_here: String = core
        .with_conn(|conn| {
            let tx = conn.transaction_primary_snapshot()?;
            let v: String =
                tx.query_row("SELECT data FROM events WHERE guild_id = 555", (), |r| {
                    Ok(r.get(0)?)
                })?;
            tx.finish_read()?;
            Ok(v)
        })
        .await
        .unwrap();
    assert_eq!(still_here, r#"{"from":"v33"}"#);
}

fn rewrite_archive_header_versions(
    src: &Path,
    dst: &Path,
    new_core_family: &str,
    new_core_version: i64,
) -> PathBuf {
    let mut reader =
        ArchiveFrameReader::open(BufReader::new(File::open(src).unwrap()), None).unwrap();
    let mut writer =
        ArchiveFrameWriter::new(BufWriter::new(File::create(dst).unwrap()), None).unwrap();
    let mut core_part_hash = ring::digest::Context::new(&ring::digest::SHA256);
    let mut in_core = false;
    let mut new_core_sha = String::new();
    while let Some((tag, payload)) = reader.next_frame().unwrap() {
        match tag {
            TAG_HEADER => {
                let mut h: ArchiveHeader = serde_json::from_slice(&payload).unwrap();
                h.core_schema_family = new_core_family.to_owned();
                h.core_schema_version = new_core_version;
                let _ = writer.write_json_frame(TAG_HEADER, &h, true).unwrap();
            }
            TAG_DB_SCHEMA => {
                let mut s: DbSchemaPart = serde_json::from_slice(&payload).unwrap();
                in_core = s.target == DbTarget::Core;
                if in_core {
                    s.schema_family = new_core_family.to_owned();
                    s.schema_version = new_core_version;
                    let bytes = writer.write_json_frame(TAG_DB_SCHEMA, &s, true).unwrap();
                    core_part_hash = ring::digest::Context::new(&ring::digest::SHA256);
                    core_part_hash.update(&[TAG_DB_SCHEMA]);
                    core_part_hash.update(&bytes);
                } else {
                    writer.write_frame(tag, &payload, true).unwrap();
                }
            }
            TAG_DB_ROW_BATCH | TAG_DB_SEQUENCES => {
                writer.write_frame(tag, &payload, true).unwrap();
                if in_core {
                    core_part_hash.update(&[tag]);
                    core_part_hash.update(&payload);
                }
            }
            TAG_DB_PART_END => {
                if in_core {
                    let mut summary: DbPartSummary = serde_json::from_slice(&payload).unwrap();
                    new_core_sha = super::crypto::digest_to_hex(core_part_hash.clone().finish());
                    summary.part_sha256 = new_core_sha.clone();
                    let _ = writer
                        .write_json_frame(TAG_DB_PART_END, &summary, true)
                        .unwrap();
                    in_core = false;
                } else {
                    writer.write_frame(tag, &payload, true).unwrap();
                }
            }
            TAG_MANIFEST_FOOTER => {
                let mut m: ArchiveManifest = serde_json::from_slice(&payload).unwrap();
                m.core.schema_family = new_core_family.to_owned();
                m.core.schema_version = new_core_version;
                m.core.part_sha256 = new_core_sha.clone();
                m.content_sha256 = writer.current_content_sha256();
                let _ = writer
                    .write_json_frame(TAG_MANIFEST_FOOTER, &m, false)
                    .unwrap();
            }
            other => {
                writer.write_frame(other, &payload, true).unwrap();
            }
        }
    }
    writer.finish().unwrap();
    dst.to_path_buf()
}

#[tokio::test]
async fn mid_apply_failure_rolls_back_and_leaves_live_db_and_evidence_untouched() {
    let dir = TempFixtureDir::new("rollback");
    let (core, tenant) = open_fixture_deployment(&dir, true);

    // Seed distinctive live core row and live evidence object.
    {
        let conn = core.raw_database().connect().unwrap();
        conn.execute(
            "INSERT INTO events (guild_id, event_type, data, created_at)
             VALUES (888, 'warn', '{\"live\":\"original\"}', '2026-12-03 12:00:00')",
            (),
        )
        .await
        .unwrap();
    }
    let enrollment = crate::db::enroll_guild(&core, 888, 1_733_220_000_000)
        .await
        .unwrap()
        .expect("enrolled");
    let _ = tenant.activate(enrollment.clone()).await.unwrap().unwrap();
    let RecordCase::Created(case_id) = tenant
        .record_selected_case(enrollment.clone(), sample_case(123, "live case"))
        .await
        .unwrap()
        .unwrap()
    else {
        panic!("expected Created case");
    };
    let live_ev_bytes = b"live-evidence-payload-must-survive".to_vec();
    let src = dir.join("live-ev.bin");
    std::fs::write(&src, &live_ev_bytes).unwrap();
    let origin = EvidenceOrigin {
        channel_id: 90,
        message_id: 91,
        attachment_id: 92,
    };
    let ev_id = crate::tenant::attachment_evidence_id(&origin).unwrap();
    tenant
        .capture_selected_attachment(
            enrollment.clone(),
            case_id.clone(),
            origin,
            live_ev_bytes.len() as u64,
            src,
        )
        .await
        .unwrap();

    // Export a valid archive, then inject a duplicate PRIMARY KEY row into the
    // guild store batch (so validation/checksums pass, core is overwritten, and
    // apply fails mid-way while inserting guild store rows -> triggering automatic rollback!).
    let base_archive = dir.join("base.jmgbak");
    export_deployment_to_file(&core, &tenant, &base_archive, ExportOptions::default())
        .await
        .unwrap();
    let failing_archive = dir.join("fail-mid-apply.jmgbak");
    {
        let mut reader =
            ArchiveFrameReader::open(BufReader::new(File::open(&base_archive).unwrap()), None)
                .unwrap();
        let mut writer = ArchiveFrameWriter::new(
            BufWriter::new(File::create(&failing_archive).unwrap()),
            None,
        )
        .unwrap();
        let mut part_hash = ring::digest::Context::new(&ring::digest::SHA256);
        let mut cur_target: Option<DbTarget> = None;
        let mut extra_rows = 0u64;
        let mut new_shas: BTreeMap<DbTarget, (String, u64)> = BTreeMap::new();
        while let Some((tag, payload)) = reader.next_frame().unwrap() {
            match tag {
                TAG_DB_SCHEMA => {
                    let s: DbSchemaPart = serde_json::from_slice(&payload).unwrap();
                    cur_target = Some(s.target);
                    extra_rows = 0;
                    part_hash = ring::digest::Context::new(&ring::digest::SHA256);
                    part_hash.update(&[TAG_DB_SCHEMA]);
                    part_hash.update(&payload);
                    writer.write_frame(tag, &payload, true).unwrap();
                }
                TAG_DB_ROW_BATCH => {
                    let mut b: DbRowBatch = serde_json::from_slice(&payload).unwrap();
                    if b.target != DbTarget::Core
                        && b.table == "store_identity"
                        && !b.rows.is_empty()
                    {
                        // Duplicate the singleton=1 row to guarantee a mid-apply UNIQUE constraint failure!
                        let dup = b.rows[0].clone();
                        b.rows.push(dup);
                        extra_rows += 1;
                    }
                    let bytes = writer.write_json_frame(TAG_DB_ROW_BATCH, &b, true).unwrap();
                    part_hash.update(&[TAG_DB_ROW_BATCH]);
                    part_hash.update(&bytes);
                }
                TAG_DB_SEQUENCES => {
                    part_hash.update(&[TAG_DB_SEQUENCES]);
                    part_hash.update(&payload);
                    writer.write_frame(tag, &payload, true).unwrap();
                }
                TAG_DB_PART_END => {
                    let mut summary: DbPartSummary = serde_json::from_slice(&payload).unwrap();
                    summary.row_count += extra_rows;
                    summary.part_sha256 = super::crypto::digest_to_hex(part_hash.clone().finish());
                    if let Some(t) = cur_target.take() {
                        new_shas.insert(t, (summary.part_sha256.clone(), summary.row_count));
                    }
                    let _ = writer
                        .write_json_frame(TAG_DB_PART_END, &summary, true)
                        .unwrap();
                }
                TAG_MANIFEST_FOOTER => {
                    let mut m: ArchiveManifest = serde_json::from_slice(&payload).unwrap();
                    if let Some((sha, rows)) = new_shas.get(&DbTarget::Core) {
                        m.core.part_sha256 = sha.clone();
                        m.core.rows = *rows;
                    }
                    for gs in &mut m.guild_stores {
                        if let Some((sha, rows)) = new_shas.get(&gs.target) {
                            gs.part_sha256 = sha.clone();
                            gs.rows = *rows;
                        }
                    }
                    m.content_sha256 = writer.current_content_sha256();
                    let _ = writer
                        .write_json_frame(TAG_MANIFEST_FOOTER, &m, false)
                        .unwrap();
                }
                other => {
                    writer.write_frame(other, &payload, true).unwrap();
                }
            }
        }
        writer.finish().unwrap();
    }

    core.set_restore_fence(RESTORE_OWNER, true).await.unwrap();
    let pre_path = dir.join("rollback-pre.jmgbak");
    let err = apply_restore_to_deployment(
        &core,
        &tenant,
        RestoreOptions {
            fence_owner: RESTORE_OWNER,
            archive_path: &failing_archive,
            pre_restore_path: &pre_path,
            password: None,
            default_prefix: "!",
            retention_days: 30,
        },
        |_, _| {},
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, RestoreApplyError::RolledBack { .. }),
        "expected RolledBack error with verified pre-restore summary, got: {err}"
    );
    assert!(
        err.pre_restore_backup().is_some(),
        "failed apply must retain verified pre-restore summary"
    );

    // Live core row and live evidence bytes must be completely intact!
    let live_event: String = core
        .with_conn(|conn| {
            let tx = conn.transaction_primary_snapshot()?;
            let v: String =
                tx.query_row("SELECT data FROM events WHERE guild_id = 888", (), |r| {
                    Ok(r.get(0)?)
                })?;
            tx.finish_read()?;
            Ok(v)
        })
        .await
        .unwrap();
    assert_eq!(live_event, r#"{"live":"original"}"#);
    let (_, surviving_ev) = tenant
        .read_available_evidence(enrollment, case_id, ev_id)
        .await
        .unwrap()
        .expect("live evidence must survive rollback");
    assert_eq!(surviving_ev, live_ev_bytes);
}

#[test]
fn ddl_validator_rejects_injection_and_internal_tables() {
    assert!(
        validate_ddl_statement(
            "table",
            "demo",
            "CREATE TABLE demo (id INTEGER PRIMARY KEY)"
        )
        .is_ok()
    );
    assert!(
        validate_ddl_statement("index", "idx_demo", "CREATE INDEX idx_demo ON demo(id)").is_ok()
    );
    assert!(
        validate_ddl_statement(
            "table",
            "sqlite_sequence",
            "CREATE TABLE sqlite_sequence(name,seq)"
        )
        .is_err()
    );
    assert!(
        validate_ddl_statement(
            "table",
            "demo",
            "CREATE TABLE demo(id INT); DROP TABLE meta"
        )
        .is_err()
    );
    assert!(validate_ddl_statement("table", "demo", "DROP TABLE demo").is_err());
    assert!(validate_ddl_statement("trigger", "t", "CREATE TABLE t(x INT)").is_err());
}

#[test]
fn adaptive_error_classifier_handles_provider_limits() {
    assert_eq!(
        classify_adaptive_error(&anyhow::anyhow!(
            "api error: `status=429 Too Many Requests`"
        )),
        Some(AdaptiveRetryClass::RateLimited)
    );
    assert_eq!(
        classify_adaptive_error(&anyhow::anyhow!("too many SQL variables")),
        Some(AdaptiveRetryClass::Oversize)
    );
    assert_eq!(
        classify_adaptive_error(&anyhow::anyhow!("HTTP status=413 Payload Too Large")),
        Some(AdaptiveRetryClass::Oversize)
    );
    assert_eq!(
        classify_adaptive_error(&anyhow::anyhow!("TRANSACTION_TIMEOUT")),
        Some(AdaptiveRetryClass::Transient)
    );
    assert_eq!(
        classify_adaptive_error(&anyhow::anyhow!("UNIQUE constraint failed: t.id")),
        None
    );
}

#[tokio::test]
async fn older_restore_preserves_audit_history_and_cleans_up_orphaned_live_only_evidence() {
    older_restore_orphan_cleanup(false).await;
    // A store whose restored evidence cannot be listed skips the cleanup
    // instead of deleting objects it could not account for.
    older_restore_orphan_cleanup(true).await;
}

async fn older_restore_orphan_cleanup(listing_fails: bool) {
    use super::engine::{RESTORE_TEST_HOOKS, RestoreTestHooks};

    let dir = TempFixtureDir::new("audit-and-orphan-ev");
    let (core, tenant) = open_fixture_deployment(&dir, true);

    // Export an earlier baseline archive with zero evidence and no preview audit row yet.
    let older_archive = dir.join("older.jmgbak");
    export_deployment_to_file(&core, &tenant, &older_archive, ExportOptions::default())
        .await
        .unwrap();

    // Capture new live-only evidence and write a restore_previewed audit row AFTER the backup.
    let enrollment = crate::db::enroll_guild(&core, 919, 1_733_220_000_000)
        .await
        .unwrap()
        .expect("enrolled");
    let scope = tenant.activate(enrollment.clone()).await.unwrap().unwrap();
    let RecordCase::Created(case_id) = tenant
        .record_selected_case(enrollment.clone(), sample_case(55, "live only"))
        .await
        .unwrap()
        .unwrap()
    else {
        panic!("expected Created case");
    };
    let live_only_bytes = b"live-only-evidence-must-be-cleaned-up".to_vec();
    let src = dir.join("live-only.bin");
    std::fs::write(&src, &live_only_bytes).unwrap();
    let origin = EvidenceOrigin {
        channel_id: 501,
        message_id: 502,
        attachment_id: 503,
    };
    let ev_id = crate::tenant::attachment_evidence_id(&origin).unwrap();
    tenant
        .capture_selected_attachment(
            enrollment.clone(),
            case_id.clone(),
            origin,
            live_only_bytes.len() as u64,
            src,
        )
        .await
        .unwrap();
    let live_only_key = format!(
        "evidence/{}/{}/{}/{}",
        scope.guild_id(),
        scope.enrollment().id,
        case_id.as_str(),
        ev_id.as_str()
    );
    crate::db::record_backup_audit(
        &core,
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

    // Restore the older archive.
    core.set_restore_fence(RESTORE_OWNER, true).await.unwrap();
    let pre_path = dir.join("pre-orphan.jmgbak");
    let hooks = RestoreTestHooks {
        fail_post_restore_evidence_listing: listing_fails,
        ..RestoreTestHooks::default()
    };
    let outcome = RESTORE_TEST_HOOKS
        .scope(
            hooks,
            apply_restore_to_deployment(
                &core,
                &tenant,
                RestoreOptions {
                    fence_owner: RESTORE_OWNER,
                    archive_path: &older_archive,
                    pre_restore_path: &pre_path,
                    password: None,
                    default_prefix: "!",
                    retention_days: 30,
                },
                |_, _| {},
            ),
        )
        .await
        .unwrap();
    assert_eq!(
        outcome.pre_restore_backup.evidence_objects, 1,
        "pre-restore backup retains live-only evidence for undo"
    );

    // Orphaned live-only evidence object must be deleted from private storage,
    // unless the restored evidence could not be listed.
    let still_stored = tenant
        .read_evidence_for_backup(
            &live_only_key,
            live_only_bytes.len() as u64,
            &sha256_hex(&live_only_bytes),
        )
        .await
        .is_ok();
    assert_eq!(
        still_stored, listing_fails,
        "live-only evidence orphaned by older restore is removed only after a complete listing"
    );

    // Preserved restore_previewed audit row must still be present in backup_audit_log!
    let audit = crate::db::list_backup_audit(&core, 20).await.unwrap();
    assert!(
        audit.iter().any(|e| {
            e.action == crate::db::BackupAuditAction::RestorePreviewed
                && e.detail.as_deref() == Some("preview must survive restore")
        }),
        "backup_audit_log history must survive restore: {audit:?}"
    );
}

#[tokio::test]
async fn startup_recovery_replays_verified_pre_restore_after_interrupted_destructive_apply() {
    // Crash after bootstrap cleared the fence, crash with `meta` gone, and a
    // recovery whose journal cannot be removed at first.
    startup_recovery_after_crash(false, false).await;
    startup_recovery_after_crash(true, false).await;
    startup_recovery_after_crash(false, true).await;
}

/// Before-open recovery marks its journal finished while still fenced and
/// keeps it until the fence is clear. A failed fence clear refuses startup
/// once; the next start clears the fence and removes the journal without
/// replaying it, so writes accepted in between survive and the bot is not
/// left behind a fence with no journal to clear it.
#[tokio::test]
async fn startup_recovery_finishes_its_journal_before_clearing_the_fence() {
    startup_recovery_after_crash_with(false, false, true, false, false).await;
}

/// Recreating a missing core `meta` and arming its fence is one transaction:
/// when the fence insert fails, `meta` stays absent, so fence-gated writers
/// keep failing instead of reading a missing fence row as clear.
#[tokio::test]
async fn startup_recovery_recreates_meta_and_its_fence_together() {
    startup_recovery_after_crash_with(true, false, false, true, false).await;
}

/// The core restore_fence value read straight from the database file.
async fn raw_restore_fence(core_path: &std::path::Path) -> Option<String> {
    let raw = libsql::Builder::new_local(core_path).build().await.unwrap();
    raw.connect()
        .unwrap()
        .query("SELECT value FROM meta WHERE key = 'restore_fence'", ())
        .await
        .ok()?
        .next()
        .await
        .unwrap()
        .map(|row| row.get::<String>(0).unwrap())
}

async fn startup_recovery_after_crash(drop_meta: bool, journal_fails: bool) {
    startup_recovery_after_crash_with(drop_meta, journal_fails, false, false, false).await;
}

/// An earlier attempt recreated `meta` and stopped before restoring the
/// writer generation: the retry finds `meta` present without it and still
/// restores the archived generation.
#[tokio::test]
async fn startup_recovery_restores_a_writer_generation_an_earlier_attempt_lost() {
    startup_recovery_after_crash_with(false, false, false, false, true).await;
}

async fn startup_recovery_after_crash_with(
    drop_meta: bool,
    journal_fails: bool,
    clear_fails: bool,
    meta_arm_fails: bool,
    drop_generation: bool,
) {
    let dir = TempFixtureDir::new("startup-recovery");
    let (core, tenant) = open_fixture_deployment(&dir, true);
    let ev_root = dir.join("evidence");
    {
        let conn = core.raw_database().connect().unwrap();
        conn.execute(
            "INSERT INTO events (guild_id, event_type, data, created_at)
             VALUES (4242, 'warn', '{\"survive\":\"crash\"}', '2026-12-03 10:00:00')",
            (),
        )
        .await
        .unwrap();
    }
    // Populate default local guild store (`core.db.guild.db`) and local evidence too.
    let enrollment = crate::db::enroll_guild(&core, 4242, 1_733_220_000_000)
        .await
        .unwrap()
        .expect("enrolled");
    let scope = tenant.activate(enrollment.clone()).await.unwrap().unwrap();
    let RecordCase::Created(case_id) = tenant
        .record_selected_case(enrollment.clone(), sample_case(88, "crash case"))
        .await
        .unwrap()
        .unwrap()
    else {
        panic!("expected Created case");
    };
    let ev_bytes = b"startup-recovery-evidence-bytes".to_vec();
    let ev_src = dir.join("crash-ev.bin");
    std::fs::write(&ev_src, &ev_bytes).unwrap();
    let origin = EvidenceOrigin {
        channel_id: 71,
        message_id: 72,
        attachment_id: 73,
    };
    let ev_id = crate::tenant::attachment_evidence_id(&origin).unwrap();
    tenant
        .capture_selected_attachment(
            enrollment.clone(),
            case_id.clone(),
            origin,
            ev_bytes.len() as u64,
            ev_src,
        )
        .await
        .unwrap();
    let obj_key = format!(
        "evidence/{}/{}/{}/{}",
        scope.guild_id(),
        scope.enrollment().id,
        case_id.as_str(),
        ev_id.as_str()
    );

    // The live writer generation guild stores are stamped with.
    core.raw_database()
        .connect()
        .unwrap()
        .execute(
            "INSERT INTO meta (key, value) VALUES ('active_bot_generation', '5')
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            (),
        )
        .await
        .unwrap();
    // Persist a verified pre-restore snapshot and durable pending-restore journal.
    let recovery_dir = persistent_recovery_dir(core.path(), &dir.path);
    let pre_path = recovery_dir.join("pre-restore-crash.jmgbak");
    let pre = export_deployment_to_file(&core, &tenant, &pre_path, ExportOptions::default())
        .await
        .unwrap();
    let journal = PendingRestoreJournal {
        id: "crash-test-1".to_owned(),
        started_at: 1_733_220_000,
        pre_restore_path: pre_path.clone(),
        pre_restore_sha256: pre.archive_sha256,
        status: "applying".to_owned(),
    };
    std::fs::write(
        recovery_dir.join("pending-restore.json"),
        serde_json::to_vec(&journal).unwrap(),
    )
    .unwrap();

    // Simulate a crash mid-replay after dropping core tables and deleting local evidence!
    {
        let conn = core.raw_database().connect().unwrap();
        if drop_meta {
            conn.execute("DROP TABLE meta", ()).await.unwrap();
        } else {
            conn.execute("DELETE FROM meta WHERE key = 'restore_fence'", ())
                .await
                .unwrap();
        }
        if drop_generation {
            conn.execute("DELETE FROM meta WHERE key = 'active_bot_generation'", ())
                .await
                .unwrap();
        }
        conn.execute("DROP TABLE events", ()).await.unwrap();
    }
    tenant.delete_evidence_for_rollback(&obj_key).await.unwrap();
    let core_path = core.path().to_path_buf();
    let storage_id = tenant.backup_evidence_storage_id().unwrap();
    drop(tenant);
    drop(core);

    // Production startup recovery hook runs before Db::open_with and restores core,
    // default local guild store (`core.db.guild.db`), and evidence cleanly!
    let db_cfg = DbConfig {
        path: core_path.clone(),
        url: String::new(),
        token: String::new(),
        pool_size: 4,
    };
    let ev_cfg = EvidenceConfig {
        backend: "local".to_owned(),
        root: ev_root,
        storage_id,
        ..EvidenceConfig::default()
    };
    if !drop_meta && !journal_fails {
        // A journal whose backup fails verification is refused, and the fence
        // was armed before that verification.
        let mismatched = PendingRestoreJournal {
            pre_restore_sha256: "0".repeat(64),
            ..journal.clone()
        };
        let journal_file = recovery_dir.join("pending-restore.json");
        std::fs::write(&journal_file, serde_json::to_vec(&mismatched).unwrap()).unwrap();
        let error = recover_interrupted_restore_before_open(
            &db_cfg,
            &GuildStoresConfig::default(),
            &ev_cfg,
            &recovery_dir,
        )
        .await
        .unwrap_err();
        assert!(
            format!("{error:#}").contains("checksum mismatch"),
            "{error:#}"
        );
        assert_eq!(raw_restore_fence(&core_path).await.as_deref(), Some("1"));
        std::fs::write(&journal_file, serde_json::to_vec(&journal).unwrap()).unwrap();
    }
    if clear_fails {
        let hooks = super::engine::RestoreTestHooks {
            fail_fence_clear_after_commit: true,
            ..super::engine::RestoreTestHooks::default()
        };
        let error = super::engine::RESTORE_TEST_HOOKS
            .scope(
                hooks,
                recover_interrupted_restore_before_open(
                    &db_cfg,
                    &GuildStoresConfig::default(),
                    &ev_cfg,
                    &recovery_dir,
                ),
            )
            .await
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("injected restore_fence clear failure"),
            "{error:#}"
        );
        // The journal was marked finished while the fence was armed, and it
        // stays until the fence is clear (here the clear itself committed
        // before the reported failure).
        let finished = super::engine::parse_journal_file(
            &std::fs::read(recovery_dir.join("pending-restore.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(finished.status, "finished");
        assert_eq!(raw_restore_fence(&core_path).await, None);
        // A write accepted after the clear must survive the next start, and a
        // fence whose clear did not commit must not outlive it: the finished
        // journal is completed, never replayed.
        {
            let raw = libsql::Builder::new_local(&core_path)
                .build()
                .await
                .unwrap();
            let conn = raw.connect().unwrap();
            conn.execute(
                "INSERT INTO events (guild_id, event_type, data, created_at)
                 VALUES (4343, 'warn', 'after-finish', '2026-12-03 11:00:00')",
                (),
            )
            .await
            .unwrap();
            conn.execute(
                "INSERT INTO meta (key, value) VALUES ('restore_fence', '1')",
                (),
            )
            .await
            .unwrap();
        }
        assert!(
            !recover_interrupted_restore_before_open(
                &db_cfg,
                &GuildStoresConfig::default(),
                &ev_cfg,
                &recovery_dir,
            )
            .await
            .unwrap()
        );
        assert!(!recovery_dir.join("pending-restore.json").exists());
        assert_eq!(raw_restore_fence(&core_path).await, None);
        let after: i64 = libsql::Builder::new_local(&core_path)
            .build()
            .await
            .unwrap()
            .connect()
            .unwrap()
            .query(
                "SELECT COUNT(*) FROM events WHERE data = 'after-finish'",
                (),
            )
            .await
            .unwrap()
            .next()
            .await
            .unwrap()
            .unwrap()
            .get(0)
            .unwrap();
        assert_eq!(after, 1, "a finished journal must not be replayed");
        return;
    }
    if meta_arm_fails {
        let hooks = super::engine::RestoreTestHooks {
            fail_meta_fence_insert: true,
            ..super::engine::RestoreTestHooks::default()
        };
        let error = super::engine::RESTORE_TEST_HOOKS
            .scope(
                hooks,
                recover_interrupted_restore_before_open(
                    &db_cfg,
                    &GuildStoresConfig::default(),
                    &ev_cfg,
                    &recovery_dir,
                ),
            )
            .await
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("failed to recreate core meta"),
            "{error:#}"
        );
        let raw = libsql::Builder::new_local(&core_path)
            .build()
            .await
            .unwrap();
        let meta_tables: i64 = raw
            .connect()
            .unwrap()
            .query(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'meta'",
                (),
            )
            .await
            .unwrap()
            .next()
            .await
            .unwrap()
            .unwrap()
            .get(0)
            .unwrap();
        assert_eq!(meta_tables, 0, "meta must not exist without its fence row");
        assert!(recovery_dir.join("pending-restore.json").exists());
    }
    if journal_fails {
        // Startup fails closed and keeps the unfinished journal; the next
        // start replays again.
        let hooks = super::engine::RestoreTestHooks {
            fail_journal_finish: true,
            ..super::engine::RestoreTestHooks::default()
        };
        let error = super::engine::RESTORE_TEST_HOOKS
            .scope(
                hooks,
                recover_interrupted_restore_before_open(
                    &db_cfg,
                    &GuildStoresConfig::default(),
                    &ev_cfg,
                    &recovery_dir,
                ),
            )
            .await
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("could not be marked finished"),
            "{error:#}"
        );
        assert!(recovery_dir.join("pending-restore.json").exists());
        // The fence is still on, so nothing writes before the retry.
        assert_eq!(raw_restore_fence(&core_path).await.as_deref(), Some("1"));
    }
    let hooks = super::engine::RestoreTestHooks::default();
    let recovered = super::engine::RESTORE_TEST_HOOKS
        .scope(
            hooks.clone(),
            recover_interrupted_restore_before_open(
                &db_cfg,
                &GuildStoresConfig::default(),
                &ev_cfg,
                &recovery_dir,
            ),
        )
        .await
        .unwrap();
    assert!(recovered);
    // With `meta` present the fence is armed before the first recovery write.
    let expected_fence = if drop_meta { None } else { Some("1") };
    assert_eq!(
        hooks.fence_at_recovery.lock().as_deref(),
        expected_fence,
        "startup recovery must arm restore_fence before replaying"
    );
    // Even when `meta` was missing, the core database is not prepared, and
    // no core row is restored, unfenced.
    assert_eq!(
        hooks.fence_at_core_prepare.lock().as_deref(),
        Some("1"),
        "the core database must be prepared fenced"
    );
    assert_eq!(
        hooks.fence_at_journal_clear.lock().as_deref(),
        Some("1"),
        "the journal must be removed while fenced"
    );
    assert_eq!(
        *hooks.journal_steps.lock(),
        ["finished", "fence cleared", "removed"],
        "the journal is marked finished, then the fence cleared, then the journal removed"
    );
    // The writer generation survives, even when `meta` had to be recreated.
    let generation: Option<String> = libsql::Builder::new_local(&core_path)
        .build()
        .await
        .unwrap()
        .connect()
        .unwrap()
        .query(
            "SELECT value FROM meta WHERE key = 'active_bot_generation'",
            (),
        )
        .await
        .unwrap()
        .next()
        .await
        .unwrap()
        .map(|row| row.get::<String>(0).unwrap());
    assert_eq!(generation.as_deref(), Some("5"));
    assert_eq!(
        hooks.fence_at_core_rows.lock().as_deref(),
        Some("1"),
        "the first restored core row must be written fenced"
    );
    assert!(!recovery_dir.join("pending-restore.json").exists());

    // Normal Db::open + TenantRuntime::open succeed and core, guild store, and evidence are intact!
    let reopened = Db::open(&core_path, 4).unwrap();
    let reopened_tenant =
        TenantRuntime::open(&reopened, &db_cfg, &GuildStoresConfig::default(), &ev_cfg).unwrap();
    let restored_data: String = reopened
        .with_conn(|conn| {
            let tx = conn.transaction_primary_snapshot()?;
            let v: String =
                tx.query_row("SELECT data FROM events WHERE guild_id = 4242", (), |r| {
                    Ok(r.get(0)?)
                })?;
            tx.finish_read()?;
            Ok(v)
        })
        .await
        .unwrap();
    assert_eq!(restored_data, r#"{"survive":"crash"}"#);
    let (_, restored_ev) = reopened_tenant
        .read_available_evidence(enrollment, case_id, ev_id)
        .await
        .unwrap()
        .expect("evidence must be recovered on startup");
    assert_eq!(restored_ev, ev_bytes);
}

/// A bot killed mid-export leaves its fence armed with no journal. Startup
/// releases it only once that bot's writer lease has expired, then the
/// restarted bot opens the database and claims the lease. Legacy, restore
/// and API-local fences are never released this way.
#[tokio::test]
async fn startup_releases_an_export_fence_once_its_bot_lease_expired() {
    let dir = TempFixtureDir::new("abandoned-export");
    let core_path = dir.join("core.db");
    let recovery_dir = dir.join("recovery");
    std::fs::create_dir_all(&recovery_dir).unwrap();
    let killed = "a".repeat(32);
    let export = export_pause_owner(&killed, "pause");
    let refuse = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    // A lease that expired long before the wall clock startup recovery reads.
    let expired_at = 1_733_220_000_000;
    let claimed_at = expired_at - crate::db::ACTIVE_BOT_LEASE_TTL_MS;
    let core = Db::open(&core_path, 4).unwrap();
    assert!(
        crate::db::claim_active_bot(&core, &killed, claimed_at, refuse.clone())
            .await
            .unwrap()
    );
    drop(core);
    let raw = libsql::Builder::new_local(&core_path);
    let conn = raw.build().await.unwrap().connect().unwrap();
    let db_cfg = DbConfig {
        path: core_path.clone(),
        url: String::new(),
        token: String::new(),
        pool_size: 4,
    };
    let (stores_cfg, evidence_cfg) = (GuildStoresConfig::default(), EvidenceConfig::default());
    let recover = || {
        recover_interrupted_restore_before_open(&db_cfg, &stores_cfg, &evidence_cfg, &recovery_dir)
    };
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
        assert_eq!(raw_restore_fence(&core_path).await.as_deref(), Some("1"));
        conn.execute("DELETE FROM meta WHERE key LIKE 'restore_fence%'", ())
            .await
            .unwrap();
    }

    // While the pausing bot holds its lease, its pause is left for it to end.
    crate::db::set_raw_restore_fence(&conn, &export, true)
        .await
        .unwrap();
    let held = super::engine::release_abandoned_export_fence(&conn, expired_at - 1).await;
    assert_eq!(held.unwrap(), super::engine::ExportFence::Held(expired_at));

    // A finished journal left on disk does not block the release; it is removed.
    let finished = PendingRestoreJournal {
        id: "restore:bot:earlier".to_owned(),
        started_at: 1,
        pre_restore_path: dir.join("pre.jmgbak"),
        pre_restore_sha256: "0".repeat(64),
        status: "finished".to_owned(),
    };
    let journal = serde_json::json!({ "finished": finished });
    let journal_path = recovery_dir.join("pending-restore.json");
    std::fs::write(&journal_path, serde_json::to_vec(&journal).unwrap()).unwrap();
    assert!(!recover().await.unwrap());
    assert_eq!(raw_restore_fence(&core_path).await, None);
    assert!(!journal_path.exists());

    // Without a journal, the restarted bot opens and takes the lease.
    crate::db::set_raw_restore_fence(&conn, &export, true)
        .await
        .unwrap();
    assert!(!recover().await.unwrap());
    let restarted = Db::open(&core_path, 4).unwrap();
    let now = expired_at + 1;
    let claimed = crate::db::claim_active_bot(&restarted, &"b".repeat(32), now, refuse).await;
    assert!(claimed.unwrap());
    // No owner row is left to block the next pause.
    restarted
        .set_restore_fence(RESTORE_OWNER, true)
        .await
        .unwrap();
}

#[tokio::test]
async fn restore_replay_keeps_meta_lease_and_fence_live_against_competing_writer_past_expiry() {
    let dir = TempFixtureDir::new("lease-during-replay");
    let (core, tenant) = open_fixture_deployment(&dir, false);
    let owner_a = "a".repeat(32);
    let owner_b = "b".repeat(32);
    let t0 = 1_733_220_000_000_i64;
    let refuse = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));

    // Owner A claims a real production writer lease.
    assert!(
        crate::db::claim_active_bot(&core, &owner_a, t0, refuse.clone())
            .await
            .unwrap()
    );
    let gen_a = core.leased_generation().expect("generation armed");

    // Export an archive while owner A holds the lease (archive contains meta rows).
    let archive = dir.join("lease-snap.jmgbak");
    export_deployment_to_file(&core, &tenant, &archive, ExportOptions::default())
        .await
        .unwrap();

    // Arm restore_fence as during maintenance replay.
    core.set_restore_fence(RESTORE_OWNER, true).await.unwrap();

    // Even past the original lease TTL, a competing writer B CANNOT claim the lease
    // because restore_fence='1' stays live in `meta` throughout replay!
    let past_ttl = t0 + crate::db::ACTIVE_BOT_LEASE_TTL_MS + 10_000;
    let competitor = crate::db::claim_active_bot(&core, &owner_b, past_ttl, refuse.clone()).await;
    assert!(
        competitor.is_err() || matches!(competitor, Ok(false)),
        "competing writer must not claim lease while restore_fence='1' is active: {competitor:?}"
    );

    // Owner A's maintenance renewal extends the live lease in `meta` before expiry.
    assert!(
        crate::db::renew_active_bot_during_backup_maintenance(&core, &owner_a, t0 + 5_000)
            .await
            .unwrap()
    );

    // Run full restore replay + post-restore bootstrap.
    let pre = dir.join("pre-lease.jmgbak");
    apply_restore_to_deployment(
        &core,
        &tenant,
        RestoreOptions {
            fence_owner: RESTORE_OWNER,
            archive_path: &archive,
            pre_restore_path: &pre,
            password: None,
            default_prefix: "!",
            retention_days: 30,
        },
        |_, _| {},
    )
    .await
    .unwrap();

    // Owner A retains the exact same generation and space-delimited lease in `meta`!
    assert_eq!(core.leased_generation(), Some(gen_a));
    let lease_row: String = core
        .with_conn(|conn| {
            let tx = conn.transaction_primary_snapshot()?;
            let v = crate::db::meta_string_conn(&tx, "active_bot_lease")?.unwrap();
            tx.finish_read()?;
            Ok(v)
        })
        .await
        .unwrap();
    assert!(lease_row.starts_with(&format!("{owner_a} ")));
}

#[tokio::test]
async fn restore_succeeds_when_archive_guild_writer_epoch_exceeds_destination_generation() {
    let dir = TempFixtureDir::new("higher-guild-epoch");
    let (core, tenant) = open_fixture_deployment(&dir, false);
    let store_id = tenant.configured_stores()[0].id().clone();

    // Stamp a high guild_writer_epoch (99) in the guild store before export,
    // simulating an older long-running source deployment.
    {
        let (store_raw, _) = tenant
            .open_store_raw_for_backup(&store_id, false)
            .await
            .unwrap();
        let conn = store_raw.connect().unwrap();
        conn.execute(
            "INSERT INTO guild_writer_epoch(singleton, generation) VALUES (1, 99)
             ON CONFLICT(singleton) DO UPDATE SET generation = excluded.generation",
            (),
        )
        .await
        .unwrap();
    }
    let archive = dir.join("high-epoch.jmgbak");
    export_deployment_to_file(&core, &tenant, &archive, ExportOptions::default())
        .await
        .unwrap();

    // Reset live destination to a fresh writer term at generation 1 (lower than 99!).
    {
        let (store_raw, _) = tenant
            .open_store_raw_for_backup(&store_id, false)
            .await
            .unwrap();
        let conn = store_raw.connect().unwrap();
        conn.execute("DELETE FROM guild_writer_epoch", ())
            .await
            .unwrap();
    }
    let owner = "c".repeat(32);
    let refuse = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    assert!(
        crate::db::claim_active_bot(&core, &owner, 2_000_000_000_000, refuse)
            .await
            .unwrap()
    );
    assert_eq!(core.leased_generation(), Some(1));
    tenant.raise_held_writer_epoch().await.unwrap();

    // Restore the high-epoch archive onto the generation-1 destination -> must succeed
    // and stamp guild_writer_epoch to the destination's live generation (1)!
    core.set_restore_fence(RESTORE_OWNER, true).await.unwrap();
    let pre = dir.join("pre-high-epoch.jmgbak");
    apply_restore_to_deployment(
        &core,
        &tenant,
        RestoreOptions {
            fence_owner: RESTORE_OWNER,
            archive_path: &archive,
            pre_restore_path: &pre,
            password: None,
            default_prefix: "!",
            retention_days: 30,
        },
        |_, _| {},
    )
    .await
    .unwrap();

    let (store_raw, _) = tenant
        .open_store_raw_for_backup(&store_id, true)
        .await
        .unwrap();
    let conn = store_raw.connect().unwrap();
    let mut rows = conn
        .query(
            "SELECT generation FROM guild_writer_epoch WHERE singleton = 1",
            (),
        )
        .await
        .unwrap();
    let epoch: i64 = rows.next().await.unwrap().unwrap().get(0).unwrap();
    assert_eq!(
        epoch, 1,
        "restored guild_writer_epoch must match destination's confirmed writer generation"
    );
}

/// A core part without `meta` would make replay drop the live fence, writer
/// lease and generation, so verification refuses it before any change.
#[tokio::test]
async fn core_archive_without_meta_is_refused_at_verification() {
    let dir = TempFixtureDir::new("no-core-meta");
    let (core, tenant) = open_fixture_deployment(&dir, false);
    let base = dir.join("base.jmgbak");
    export_deployment_to_file(&core, &tenant, &base, ExportOptions::default())
        .await
        .unwrap();
    verify_archive_file(&base, None).unwrap();
    let stripped = dir.join("no-meta.jmgbak");
    {
        let mut reader =
            ArchiveFrameReader::open(BufReader::new(File::open(&base).unwrap()), None).unwrap();
        let mut writer =
            ArchiveFrameWriter::new(BufWriter::new(File::create(&stripped).unwrap()), None)
                .unwrap();
        while let Some((tag, payload)) = reader.next_frame().unwrap() {
            if tag == TAG_DB_SCHEMA {
                let mut schema: DbSchemaPart = serde_json::from_slice(&payload).unwrap();
                if schema.target == DbTarget::Core {
                    schema.tables.retain(|table| table.name != "meta");
                }
                let _ = writer.write_json_frame(tag, &schema, true).unwrap();
            } else {
                writer.write_frame(tag, &payload, true).unwrap();
            }
        }
        writer.finish().unwrap();
    }
    let Err(error) = verify_archive_file(&stripped, None) else {
        panic!("a core part without meta must be refused");
    };
    assert!(
        format!("{error:#}").contains("core database part has no meta table"),
        "{error:#}"
    );
}

/// Conformance with tests/models/backup-restore-lifecycle.smt2 item 3: a
/// restore whose recovery journal cannot be marked finished is not reported
/// as a success and keeps the fence on, because the next start replays the
/// pre-restore backup. Once the journal is finished and the fence clear, a
/// failed removal is harmless: the restore succeeds, the next start removes
/// the journal without a replay, and a new restore is not blocked by it.
#[tokio::test]
async fn smt_backup_restore_lifecycle_stuck_journal_is_not_success() {
    use super::engine::{RESTORE_TEST_HOOKS, RestoreTestHooks};

    // The second run also fails the fence arm before the mark: the engine
    // retries it after the failed mark, so the fence still ends up armed.
    // (first arm fails, mark fails, what follows a failed removal)
    for (first_arm_fails, mark_fails, then_restore) in [
        (false, true, false),
        (true, true, false),
        (false, false, false),
        (false, false, true),
    ] {
        let dir = TempFixtureDir::new("stuck-journal");
        let (core, tenant) = open_fixture_deployment(&dir, false);
        let journal_path = dir.join("pending-restore.json");
        insert_event(&core, "archived").await;
        let archive = dir.join("stuck-journal.jmgbak");
        export_deployment_to_file(&core, &tenant, &archive, ExportOptions::default())
            .await
            .unwrap();
        insert_event(&core, "live-only").await;
        let pre = dir.join("pre-stuck-journal.jmgbak");
        core.set_restore_fence(RESTORE_OWNER, true).await.unwrap();
        let hooks = RestoreTestHooks {
            fail_journal_finish: mark_fails,
            fail_journal_clear: !mark_fails,
            ..RestoreTestHooks::default()
        };
        hooks
            .fail_first_journal_arm
            .store(first_arm_fails, std::sync::atomic::Ordering::SeqCst);
        let result = RESTORE_TEST_HOOKS
            .scope(
                hooks,
                apply_restore_to_deployment(
                    &core,
                    &tenant,
                    restore_options(&archive, &pre),
                    |_, _| {},
                ),
            )
            .await;
        if mark_fails {
            let error = result.unwrap_err();
            assert!(
                matches!(error, RestoreApplyError::JournalNotCleared { .. }),
                "{error}"
            );
            assert!(error.requires_manual_recovery());
            assert!(error.pre_restore_backup().is_some());
        } else {
            // Finished and fenced off cleanly; the leftover journal is not
            // reported, so callers don't re-arm a fence no journal would clear.
            result.unwrap();
        }
        assert!(journal_path.exists());
        let kept =
            super::engine::parse_journal_file(&std::fs::read(&journal_path).unwrap()).unwrap();
        assert_eq!(event_data(&core).await, "archived");
        if mark_fails {
            // The unfinished journal is guarded: the fence is on.
            assert_eq!(kept.status, "applying");
            assert!(core.is_restore_fenced().await.unwrap());
            continue;
        }
        // Marked finished and the fence cleared; only the removal failed. A
        // later write survives the next start, which removes the journal.
        assert_eq!(kept.status, "finished");
        // A binary from before the finish step parses the journal as a bare
        // PendingRestoreJournal and would replay it; the finished shape must
        // fail that parse so a downgrade refuses to start instead.
        assert!(
            serde_json::from_slice::<PendingRestoreJournal>(&std::fs::read(&journal_path).unwrap())
                .is_err()
        );
        assert!(!core.is_restore_fenced().await.unwrap());
        insert_event(&core, "after").await;
        if then_restore {
            // A new restore treats the finished journal as done and replaces it.
            core.set_restore_fence(RESTORE_OWNER, true).await.unwrap();
            apply_restore_to_deployment(
                &core,
                &tenant,
                restore_options(&archive, &dir.join("pre-stuck-journal-2.jmgbak")),
                |_, _| {},
            )
            .await
            .unwrap();
            assert!(!journal_path.exists());
            assert_eq!(event_data(&core).await, "archived");
            continue;
        }
        assert!(
            !recover_interrupted_restore_on_startup(&core, &tenant, &dir.path, "!", 30)
                .await
                .unwrap()
        );
        assert!(!journal_path.exists());
        assert_eq!(event_data(&core).await, "archived,after");
    }
}

/// A rollback that cannot re-arm the fence rolls nothing back, evidence
/// included: the restored rows still reference the evidence the failed
/// restore wrote, so that evidence must survive.
#[tokio::test]
async fn rollback_without_the_fence_keeps_the_evidence_the_restore_wrote() {
    use super::engine::{RESTORE_TEST_HOOKS, RestoreTestHooks};

    let dir = TempFixtureDir::new("rollback-no-fence-evidence");
    let (core, tenant) = open_fixture_deployment(&dir, true);
    let enrollment = crate::db::enroll_guild(&core, 929, 1_733_220_000_000)
        .await
        .unwrap()
        .expect("enrolled");
    let scope = tenant.activate(enrollment.clone()).await.unwrap().unwrap();
    let RecordCase::Created(case_id) = tenant
        .record_selected_case(enrollment.clone(), sample_case(56, "archived evidence"))
        .await
        .unwrap()
        .unwrap()
    else {
        panic!("expected Created case");
    };
    let bytes = b"evidence-the-failed-restore-wrote".to_vec();
    let src = dir.join("archived-ev.bin");
    std::fs::write(&src, &bytes).unwrap();
    let origin = EvidenceOrigin {
        channel_id: 601,
        message_id: 602,
        attachment_id: 603,
    };
    let ev_id = crate::tenant::attachment_evidence_id(&origin).unwrap();
    tenant
        .capture_selected_attachment(
            enrollment.clone(),
            case_id.clone(),
            origin,
            bytes.len() as u64,
            src,
        )
        .await
        .unwrap();
    let key = format!(
        "evidence/{}/{}/{}/{}",
        scope.guild_id(),
        scope.enrollment().id,
        case_id.as_str(),
        ev_id.as_str()
    );
    let archive = dir.join("rollback-no-fence-evidence.jmgbak");
    export_deployment_to_file(&core, &tenant, &archive, ExportOptions::default())
        .await
        .unwrap();
    // Make the object one the restore writes rather than one that already
    // existed: drop it from the live store and its journal.
    tenant.delete_evidence_for_rollback(&key).await.unwrap();
    let store_id = tenant.configured_stores()[0].id().clone();
    let (store_raw, _) = tenant
        .open_store_raw_for_backup(&store_id, false)
        .await
        .unwrap();
    store_raw
        .connect()
        .unwrap()
        .execute_batch(
            "DROP TRIGGER IF EXISTS guild_evidence_delete; DELETE FROM guild_case_evidence;",
        )
        .await
        .unwrap();
    let stored = |tenant: &TenantRuntime| {
        let key = key.clone();
        let sha = sha256_hex(&bytes);
        let len = bytes.len() as u64;
        let tenant = tenant.clone();
        async move {
            tenant
                .read_evidence_for_backup(&key, len, &sha)
                .await
                .is_ok()
        }
    };
    assert!(!stored(&tenant).await);

    let hooks = RestoreTestHooks {
        fail_rollback_rearm: true,
        ..RestoreTestHooks::default()
    };
    hooks
        .fail_after_bootstrap
        .store(true, std::sync::atomic::Ordering::SeqCst);
    core.set_restore_fence(RESTORE_OWNER, true).await.unwrap();
    let pre = dir.join("pre-rollback-no-fence-evidence.jmgbak");
    let error = RESTORE_TEST_HOOKS
        .scope(
            hooks,
            apply_restore_to_deployment(&core, &tenant, restore_options(&archive, &pre), |_, _| {}),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(error, RestoreApplyError::RollbackFailed { .. }),
        "{error}"
    );
    assert!(
        stored(&tenant).await,
        "the evidence the failed restore wrote must survive a rollback that could not re-arm the fence"
    );
}

/// Conformance with tests/models/backup-restore-lifecycle.smt2 items 5 and 6:
/// a failure after bootstrap has cleared restore_fence re-arms it before the
/// rollback replay. When the re-arm fails nothing is replayed; the journal is
/// kept as recovery_required and startup recovery restores the pre-restore
/// content.
#[tokio::test]
async fn smt_backup_restore_lifecycle_rollback_rearms_the_fence_after_bootstrap() {
    use super::engine::{RESTORE_TEST_HOOKS, RestoreTestHooks};

    for (rearm_fails, journal_fails) in [(false, false), (true, false), (false, true)] {
        let dir = TempFixtureDir::new("rollback-fence");
        let (core, tenant) = open_fixture_deployment(&dir, false);
        let journal_path = dir.join("pending-restore.json");
        insert_event(&core, "archived").await;
        let archive = dir.join("rollback-fence.jmgbak");
        export_deployment_to_file(&core, &tenant, &archive, ExportOptions::default())
            .await
            .unwrap();
        insert_event(&core, "live-only").await;
        let pre = dir.join("pre-rollback-fence.jmgbak");

        let hooks = RestoreTestHooks {
            fail_rollback_rearm: rearm_fails,
            fail_journal_finish: journal_fails,
            ..RestoreTestHooks::default()
        };
        hooks
            .fail_after_bootstrap
            .store(true, std::sync::atomic::Ordering::SeqCst);
        core.set_restore_fence(RESTORE_OWNER, true).await.unwrap();
        let error = RESTORE_TEST_HOOKS
            .scope(
                hooks.clone(),
                apply_restore_to_deployment(
                    &core,
                    &tenant,
                    restore_options(&archive, &pre),
                    |_, _| {},
                ),
            )
            .await
            .unwrap_err();
        assert!(
            format!("{error}").contains("injected failure after post-restore core bootstrap"),
            "{error}"
        );

        if rearm_fails {
            assert!(
                matches!(error, RestoreApplyError::RollbackFailed { .. }),
                "{error}"
            );
            assert_eq!(*hooks.fence_at_rollback.lock(), None, "no rollback replay");
            assert_eq!(
                *hooks.fence_at_evidence_rollback.lock(),
                None,
                "no evidence cleanup without the fence"
            );
            // Bootstrap cleared the fence and the re-arm failed, so it is down.
            assert!(!core.is_restore_fenced().await.unwrap());
            let journal =
                super::engine::parse_journal_file(&std::fs::read(&journal_path).unwrap()).unwrap();
            assert_eq!(journal.status, "recovery_required");
            assert_eq!(event_data(&core).await, "archived");
            // A recovery that fails after its bootstrap cleared the fence puts
            // the fence back and keeps the journal.
            let failing_hooks = RestoreTestHooks::default();
            failing_hooks
                .fail_after_bootstrap
                .store(true, std::sync::atomic::Ordering::SeqCst);
            let failed = RESTORE_TEST_HOOKS
                .scope(
                    failing_hooks,
                    recover_interrupted_restore_on_startup(&core, &tenant, &dir.path, "!", 30),
                )
                .await
                .unwrap_err();
            assert!(
                format!("{failed:#}")
                    .contains("injected failure after post-restore core bootstrap"),
                "{failed:#}"
            );
            assert!(core.is_restore_fenced().await.unwrap());
            assert!(journal_path.exists());
            // The next attempt cannot mark its journal finished: it must
            // refuse to start and leave the fence armed for the retry.
            let recovery_hooks = RestoreTestHooks {
                fail_journal_finish: true,
                ..RestoreTestHooks::default()
            };
            let stuck = RESTORE_TEST_HOOKS
                .scope(
                    recovery_hooks.clone(),
                    recover_interrupted_restore_on_startup(&core, &tenant, &dir.path, "!", 30),
                )
                .await
                .unwrap_err();
            assert!(
                format!("{stuck:#}").contains("could not be marked finished"),
                "{stuck:#}"
            );
            assert_eq!(
                recovery_hooks.fence_at_journal_clear.lock().as_deref(),
                Some("1")
            );
            // Recovery armed the fence before its first core row.
            assert_eq!(
                recovery_hooks.fence_at_core_rows.lock().as_deref(),
                Some("1")
            );
            assert!(core.is_restore_fenced().await.unwrap());
            assert!(journal_path.exists());
            assert!(
                recover_interrupted_restore_on_startup(&core, &tenant, &dir.path, "!", 30)
                    .await
                    .unwrap()
            );
            assert!(!core.is_restore_fenced().await.unwrap());
            assert!(!journal_path.exists());
        } else if journal_fails {
            // Rolled back, but a kept journal would replay over later writes.
            assert!(
                matches!(
                    error,
                    RestoreApplyError::JournalNotCleared { cause: Some(_), .. }
                ),
                "{error}"
            );
            assert!(error.requires_manual_recovery());
            assert_eq!(*hooks.fence_at_rollback.lock(), Some(true));
            assert!(journal_path.exists());
        } else {
            assert!(
                matches!(error, RestoreApplyError::RolledBack { .. }),
                "{error}"
            );
            assert_eq!(
                *hooks.fence_at_rollback.lock(),
                Some(true),
                "the rollback replay must start fenced"
            );
            assert_eq!(
                *hooks.fence_at_evidence_rollback.lock(),
                Some(true),
                "rollback evidence cleanup must start fenced"
            );
            assert_eq!(hooks.fence_at_journal_clear.lock().as_deref(), Some("1"));
            assert_eq!(
                *hooks.journal_steps.lock(),
                ["finished", "fence cleared", "removed"],
                "the journal is marked finished, then the fence cleared, then the journal removed"
            );
            assert!(!core.is_restore_fenced().await.unwrap());
            assert!(!journal_path.exists());
        }
        assert_eq!(event_data(&core).await, "archived,live-only");
    }
}

/// The finished wrapper is accepted only around a `finished` journal; a
/// wrapped journal with any other status is corrupt, not finished, so startup
/// fails closed instead of skipping a replay.
#[test]
fn wrapped_journal_must_say_finished() {
    use super::engine::parse_journal_file;

    let journal = |status: &str| PendingRestoreJournal {
        id: "rst-wrapped".to_owned(),
        started_at: 1,
        pre_restore_path: "pre.jmgbak".into(),
        pre_restore_sha256: "0".repeat(64),
        status: status.to_owned(),
    };
    let wrapped =
        |status: &str| serde_json::to_vec(&serde_json::json!({ "finished": journal(status) }));
    assert_eq!(
        parse_journal_file(&wrapped("finished").unwrap())
            .unwrap()
            .status,
        "finished"
    );
    let error = parse_journal_file(&wrapped("applying").unwrap()).unwrap_err();
    assert!(format!("{error:#}").contains("corrupt"), "{error:#}");
    // The bare shape still reads as written.
    assert_eq!(
        parse_journal_file(&serde_json::to_vec(&journal("applying")).unwrap())
            .unwrap()
            .status,
        "applying"
    );
    // Only the wrapped shape can be finished: a bare `finished` is corrupt.
    let error = parse_journal_file(&serde_json::to_vec(&journal("finished")).unwrap()).unwrap_err();
    assert!(
        format!("{error:#}").contains("a bare journal cannot be finished"),
        "{error:#}"
    );
}

/// A bare pre-restore file name keeps its journal in the current directory,
/// which can be opened and synced; its empty parent cannot.
#[test]
fn journal_dir_of_a_bare_file_name_is_the_current_directory() {
    use super::engine::journal_dir_of;
    use std::path::Path;

    assert_eq!(journal_dir_of(Path::new("pre.jmgbak")), Path::new("."));
    assert_eq!(journal_dir_of(Path::new("/")), Path::new("."));
    assert_eq!(
        journal_dir_of(Path::new("backups/pre.jmgbak")),
        Path::new("backups")
    );
    assert!(std::fs::File::open(journal_dir_of(Path::new("pre.jmgbak"))).is_ok());
}

/// A restore that still needs recovery keeps its journal. A second restore
/// must refuse before it takes a pre-restore backup of the partial state and
/// replaces that journal, which would lose the original recovery point.
#[tokio::test]
async fn restore_refuses_while_an_earlier_restore_needs_recovery() {
    let dir = TempFixtureDir::new("pending-journal");
    let (core, tenant) = open_fixture_deployment(&dir, false);
    insert_event(&core, "archived").await;
    let archive = dir.join("pending-journal.jmgbak");
    export_deployment_to_file(&core, &tenant, &archive, ExportOptions::default())
        .await
        .unwrap();
    insert_event(&core, "live-only").await;
    let journal_path = dir.join("pending-restore.json");
    let pre = dir.join("pre-pending-journal.jmgbak");
    // A valid journal of an earlier restore that is still applying.
    let earlier = serde_json::to_vec(&PendingRestoreJournal {
        id: "rst-earlier".to_owned(),
        started_at: 1_733_220_000,
        pre_restore_path: dir.join("pre-earlier.jmgbak"),
        pre_restore_sha256: "00".repeat(32),
        status: "applying".to_owned(),
    })
    .unwrap();
    std::fs::write(&journal_path, &earlier).unwrap();
    core.set_restore_fence(RESTORE_OWNER, true).await.unwrap();

    let error =
        apply_restore_to_deployment(&core, &tenant, restore_options(&archive, &pre), |_, _| {})
            .await
            .unwrap_err();
    assert!(
        matches!(error, RestoreApplyError::EarlierRestorePending(_)),
        "{error}"
    );
    // Callers keep maintenance and the fence for a manual-recovery error;
    // an ordinary refusal would resume writes with the journal pending.
    assert!(error.requires_manual_recovery());
    assert!(error.pre_restore_backup().is_none());
    assert!(
        format!("{error}").contains("an earlier restore still needs recovery"),
        "{error}"
    );
    assert_eq!(std::fs::read(&journal_path).unwrap(), earlier);
    assert!(!pre.exists(), "no pre-restore backup of the partial state");
    assert_eq!(event_data(&core).await, "archived,live-only");
}

/// Conformance with tests/models/backup-restore-lifecycle.smt2 items 8 and 10:
/// an archive taken under an older writer generation does not bring that
/// generation back. The live `active_bot_generation` survives replay and the
/// guild epoch is stamped with it.
#[tokio::test]
async fn restore_keeps_the_live_writer_generation_over_an_older_archive() {
    let dir = TempFixtureDir::new("live-generation");
    let (core, tenant) = open_fixture_deployment(&dir, false);
    let refuse = || std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let old_owner = "a".repeat(32);
    assert!(
        crate::db::claim_active_bot(&core, &old_owner, 1_900_000_000_000, refuse())
            .await
            .unwrap()
    );
    assert_eq!(core.leased_generation(), Some(1));
    tenant.raise_held_writer_epoch().await.unwrap();
    let archive = dir.join("older-generation.jmgbak");
    export_deployment_to_file(&core, &tenant, &archive, ExportOptions::default())
        .await
        .unwrap();

    // Both claims lie in the future, so each row is held when its epoch is
    // raised. The old row expires long before the replacement claims.
    let new_owner = "c".repeat(32);
    assert!(
        crate::db::claim_active_bot(&core, &new_owner, 2_000_000_000_000, refuse())
            .await
            .unwrap()
    );
    assert_eq!(core.leased_generation(), Some(2));
    tenant.raise_held_writer_epoch().await.unwrap();

    core.set_restore_fence(RESTORE_OWNER, true).await.unwrap();
    let pre = dir.join("pre-older-generation.jmgbak");
    apply_restore_to_deployment(&core, &tenant, restore_options(&archive, &pre), |_, _| {})
        .await
        .unwrap();

    let generation = core
        .with_conn(|conn| {
            let tx = conn.transaction_primary_snapshot()?;
            let value: Option<String> = tx.query_row(
                "SELECT value FROM meta WHERE key = 'active_bot_generation'",
                (),
                |row| Ok(row.get(0)?),
            )?;
            tx.finish_read()?;
            Ok(value)
        })
        .await
        .unwrap();
    assert_eq!(generation.as_deref(), Some("2"));

    let store_id = tenant.configured_stores()[0].id().clone();
    let (store_raw, _) = tenant
        .open_store_raw_for_backup(&store_id, true)
        .await
        .unwrap();
    let conn = store_raw.connect().unwrap();
    let mut rows = conn
        .query(
            "SELECT generation FROM guild_writer_epoch WHERE singleton = 1",
            (),
        )
        .await
        .unwrap();
    let epoch: i64 = rows.next().await.unwrap().unwrap().get(0).unwrap();
    assert_eq!(epoch, 2);
}

#[tokio::test]
async fn preview_refuses_mismatched_evidence_storage_identity() {
    let dir1 = TempFixtureDir::new("ev-id-src");
    let (core1, tenant1) = open_fixture_deployment(&dir1, true);
    let enrollment = crate::db::enroll_guild(&core1, 616, 1_733_220_000_000)
        .await
        .unwrap()
        .expect("enrolled");
    let _ = tenant1.activate(enrollment.clone()).await.unwrap().unwrap();
    let RecordCase::Created(case_id) = tenant1
        .record_selected_case(enrollment.clone(), sample_case(77, "ev-id"))
        .await
        .unwrap()
        .unwrap()
    else {
        panic!("expected Created case");
    };
    let src_file = dir1.join("a.bin");
    std::fs::write(&src_file, b"payload").unwrap();
    tenant1
        .capture_selected_attachment(
            enrollment,
            case_id,
            EvidenceOrigin {
                channel_id: 1,
                message_id: 2,
                attachment_id: 3,
            },
            7,
            src_file,
        )
        .await
        .unwrap();
    let archive = dir1.join("with-ev.jmgbak");
    export_deployment_to_file(&core1, &tenant1, &archive, ExportOptions::default())
        .await
        .unwrap();

    // Open a second deployment with a distinct local evidence storage_id.
    let dir2 = TempFixtureDir::new("ev-id-dst");
    let (core2, tenant2) = open_fixture_deployment(&dir2, true);
    assert_ne!(
        tenant1.backup_evidence_storage_id(),
        tenant2.backup_evidence_storage_id()
    );
    let preview = preview_restore_archive(&core2, &tenant2, &archive, None)
        .await
        .unwrap();
    assert!(!preview.compatible);
    assert!(
        preview
            .refusal_reason
            .as_deref()
            .unwrap()
            .contains("evidence storage identity")
    );
}

async fn insert_event(core: &Db, data: &str) {
    let conn = core.raw_database().connect().unwrap();
    conn.execute(
        "INSERT INTO events (guild_id, event_type, data, created_at)
         VALUES (5151, 'warn', ?1, '2026-12-03 10:00:00')",
        libsql::params![data],
    )
    .await
    .unwrap();
}

async fn event_data(core: &Db) -> String {
    core.with_conn(|conn| {
        let tx = conn.transaction_primary_snapshot()?;
        let rows: Option<String> = tx.query_row(
            "SELECT group_concat(data, ',') FROM
             (SELECT data FROM events WHERE guild_id = 5151 ORDER BY id)",
            (),
            |row| Ok(row.get(0)?),
        )?;
        tx.finish_read()?;
        Ok(rows.unwrap_or_default())
    })
    .await
    .unwrap()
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

/// Conformance with tests/models/backup-restore-lifecycle.smt2:
/// - (1, 2) without `restore_fence` armed the engine refuses before any
///   mutation: no pre-restore backup, no journal, live rows untouched
/// - (3) while replay and bootstrap run, the journal is on disk and names the
///   verified pre-restore backup; it goes only after the restore finished,
///   and bootstrap has cleared the fence by then
/// - (5) a journal whose checksum does not match is refused and kept, so
///   startup keeps failing closed instead of serving live content
#[tokio::test]
async fn smt_backup_restore_lifecycle_fence_journal_and_recovery_conformance() {
    let dir = TempFixtureDir::new("smt-lifecycle");
    let (core, tenant) = open_fixture_deployment(&dir, false);
    let journal_path = dir.join("pending-restore.json");
    insert_event(&core, "archived").await;
    let archive = dir.join("lifecycle.jmgbak");
    export_deployment_to_file(&core, &tenant, &archive, ExportOptions::default())
        .await
        .unwrap();
    insert_event(&core, "live-only").await;
    let unfenced_pre = dir.join("pre-unfenced.jmgbak");
    let pre = dir.join("pre-fenced.jmgbak");

    // (1, 2) Unfenced: refused before the pre-restore backup or the journal.
    let refused = apply_restore_to_deployment(
        &core,
        &tenant,
        restore_options(&archive, &unfenced_pre),
        |_, _| {},
    )
    .await
    .unwrap_err();
    assert!(
        matches!(refused, RestoreApplyError::RejectedBeforeMutation(_)),
        "{refused}"
    );
    assert!(refused.to_string().contains("restore_fence is not armed"));
    assert!(!unfenced_pre.exists());
    assert!(!journal_path.exists());
    assert_eq!(event_data(&core).await, "archived,live-only");

    // (3) Fenced: the journal names the verified pre-restore backup throughout.
    core.set_restore_fence(RESTORE_OWNER, true).await.unwrap();
    for arm in [true, false] {
        assert!(
            core.set_restore_fence("export:other:pause", arm)
                .await
                .is_err()
        );
        assert!(core.owns_restore_fence(RESTORE_OWNER).await.unwrap());
    }
    let mut observed = Vec::new();
    let hooks = super::engine::RestoreTestHooks {
        journal_path: Some(journal_path.clone()),
        ..super::engine::RestoreTestHooks::default()
    };
    super::engine::RESTORE_TEST_HOOKS
        .scope(
            hooks.clone(),
            apply_restore_to_deployment(
                &core,
                &tenant,
                restore_options(&archive, &pre),
                |phase, _| {
                    if matches!(
                        phase,
                        RestorePhase::ApplyingDatabases | RestorePhase::Bootstrapping
                    ) {
                        let journal = super::engine::parse_journal_file(
                            &std::fs::read(&journal_path).unwrap(),
                        )
                        .unwrap();
                        assert_eq!(journal.status, "applying");
                        assert_eq!(journal.pre_restore_path, pre);
                        assert_eq!(
                            journal.pre_restore_sha256,
                            verify_archive_file(&pre, None).unwrap().archive_sha256
                        );
                    }
                    observed.push(phase);
                },
            ),
        )
        .await
        .unwrap();
    // The journal stays until bootstrap, the audit merge and every guild
    // store migration have finished.
    assert_eq!(*hooks.journal_at_finalize.lock(), Some(true));
    // Bootstrap cleared the fence for finalization; it is back on for the
    // journal removal and cleared afterwards.
    assert_eq!(hooks.fence_at_journal_clear.lock().as_deref(), Some("1"));
    assert_eq!(
        *hooks.journal_steps.lock(),
        ["finished", "fence cleared", "removed"],
        "the journal is marked finished, then the fence cleared, then the journal removed"
    );
    assert!(observed.contains(&RestorePhase::Bootstrapping));
    assert_eq!(observed.last(), Some(&RestorePhase::Complete));
    assert!(!journal_path.exists());
    assert!(!core.is_restore_fenced().await.unwrap());
    // A retried clear whose first attempt committed still succeeds.
    core.set_restore_fence(RESTORE_OWNER, false).await.unwrap();
    assert_eq!(event_data(&core).await, "archived");

    // (5) A journal that does not match its pre-restore backup is refused and kept.
    let mismatched = PendingRestoreJournal {
        id: "rst-mismatch".to_owned(),
        started_at: 1_733_220_000,
        pre_restore_path: pre.clone(),
        pre_restore_sha256: "0".repeat(64),
        status: "recovery_required".to_owned(),
    };
    std::fs::write(&journal_path, serde_json::to_vec(&mismatched).unwrap()).unwrap();
    let error = recover_interrupted_restore_on_startup(&core, &tenant, &dir.path, "!", 30)
        .await
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("checksum mismatch"),
        "{error:#}"
    );
    assert!(journal_path.exists());
    // The fence went up before the backup was verified, and stays up.
    assert!(core.is_restore_fenced().await.unwrap());
    assert_eq!(event_data(&core).await, "archived");
}

/// A guild store whose evidence journal cannot be listed refuses the restore
/// before any write: a later rollback would otherwise treat that store's
/// existing evidence as new and delete it.
#[tokio::test]
async fn restore_refuses_when_existing_evidence_cannot_be_listed() {
    // An archive without evidence writes and cleans up no evidence, so it
    // restores without the listing.
    evidence_listing_fails(true, true).await;
    evidence_listing_fails(false, false).await;
    // Neither does an archive whose evidence set is empty, restored where
    // evidence is disabled: nothing is written or cleaned up there either.
    evidence_listing_fails(true, false).await;
}

async fn evidence_listing_fails(archive_has_evidence: bool, evidence_here: bool) {
    let dir = TempFixtureDir::new("evidence-list-fails");
    let (core, tenant) = open_fixture_deployment(&dir, archive_has_evidence);
    insert_event(&core, "archived").await;
    let archive = dir.join("evidence-list-fails.jmgbak");
    let exported = export_deployment_to_file(&core, &tenant, &archive, ExportOptions::default())
        .await
        .unwrap();
    assert_eq!(exported.evidence_included, archive_has_evidence);
    insert_event(&core, "live-only").await;
    let tenant = if archive_has_evidence && !evidence_here {
        drop(tenant);
        let db_cfg = DbConfig {
            path: dir.join("core.db"),
            url: String::new(),
            token: String::new(),
            pool_size: 4,
        };
        let evidence_cfg = EvidenceConfig {
            backend: "none".to_owned(),
            ..EvidenceConfig::default()
        };
        TenantRuntime::open(&core, &db_cfg, &GuildStoresConfig::default(), &evidence_cfg).unwrap()
    } else {
        tenant
    };

    let store_id = tenant.configured_stores()[0].id().clone();
    let (store_raw, _) = tenant
        .open_store_raw_for_backup(&store_id, false)
        .await
        .unwrap();
    store_raw
        .connect()
        .unwrap()
        .execute_batch(
            "ALTER TABLE guild_case_evidence RENAME TO guild_case_evidence_moved;
             CREATE TABLE guild_case_evidence (unrelated INTEGER);",
        )
        .await
        .unwrap();

    let pre = dir.join("pre-evidence-list-fails.jmgbak");
    core.set_restore_fence(RESTORE_OWNER, true).await.unwrap();
    let result =
        apply_restore_to_deployment(&core, &tenant, restore_options(&archive, &pre), |_, _| {})
            .await;
    if !(archive_has_evidence && evidence_here) {
        result.unwrap();
        assert_eq!(event_data(&core).await, "archived");
        return;
    }
    let error = result.unwrap_err();
    assert!(
        matches!(error, RestoreApplyError::RejectedBeforeMutation(_)),
        "{error}"
    );
    assert!(
        format!("{error:#}").contains("failed to list existing evidence"),
        "{error:#}"
    );
    assert!(!pre.exists(), "no pre-restore export after the refusal");
    assert!(!dir.join("pending-restore.json").exists());
    assert_eq!(event_data(&core).await, "archived,live-only");
}

/// A pre-apply journal whose directory sync fails is removed again before the
/// refusal, so the next start cannot replay the pre-restore backup over
/// writes accepted after it. If it cannot be removed, the restore needs
/// manual recovery instead of a plain refusal, and the journal stays (or is
/// put back after an unlink whose sync failed), so the next start replays the
/// untouched state and clears the fence rather than finding a fence with
/// nothing to clear it.
#[tokio::test]
async fn unsynced_pre_apply_journal_is_not_left_behind() {
    use super::engine::{RESTORE_TEST_HOOKS, RestoreTestHooks};

    // What the job error must say about the journal when its removal fails.
    #[derive(Clone, Copy, PartialEq)]
    enum Left {
        /// Removed and synced: a plain refusal.
        Nothing,
        /// Written back and synced: the next start replays it.
        WrittenBack,
        /// On disk, its sync failed: the next start replays it.
        Unsynced,
        /// Gone: the fence must be cleared by hand.
        Gone,
        /// Could not be checked (it is gone here).
        Unknown,
    }
    // (sync fails once only, removal fails, removal sync fails,
    //  put-back fails, re-check fails, expected)
    for (sync_once, removal_fails, removal_sync_fails, put_back_fails, recheck_fails, left) in [
        (false, false, false, false, false, Left::Nothing),
        (true, true, false, false, false, Left::WrittenBack),
        (false, true, false, false, false, Left::Unsynced),
        (false, false, true, false, false, Left::Unsynced),
        (false, false, true, true, false, Left::Gone),
        (false, false, true, true, true, Left::Unknown),
    ] {
        let dir = TempFixtureDir::new("unsynced-journal");
        let (core, tenant) = open_fixture_deployment(&dir, false);
        insert_event(&core, "archived").await;
        let archive = dir.join("unsynced-journal.jmgbak");
        export_deployment_to_file(&core, &tenant, &archive, ExportOptions::default())
            .await
            .unwrap();
        insert_event(&core, "live-only").await;
        let pre = dir.join("pre-unsynced-journal.jmgbak");
        let journal_path = dir.join("pending-restore.json");
        let hooks = RestoreTestHooks {
            fail_journal_write_sync: !sync_once,
            fail_journal_clear: removal_fails,
            fail_journal_clear_sync: removal_sync_fails,
            fail_journal_put_back: put_back_fails,
            fail_journal_recheck: recheck_fails,
            ..RestoreTestHooks::default()
        };
        hooks
            .fail_journal_write_sync_once
            .store(sync_once, std::sync::atomic::Ordering::SeqCst);
        core.set_restore_fence(RESTORE_OWNER, true).await.unwrap();
        let error = RESTORE_TEST_HOOKS
            .scope(
                hooks,
                apply_restore_to_deployment(
                    &core,
                    &tenant,
                    restore_options(&archive, &pre),
                    |_, _| {},
                ),
            )
            .await
            .unwrap_err();
        let message = format!("{error}");
        assert!(
            message.contains("injected journal directory sync failure"),
            "{message}"
        );
        if left == Left::Nothing {
            assert!(
                matches!(error, RestoreApplyError::RejectedBeforeMutation(_)),
                "{message}"
            );
            assert!(!journal_path.exists());
            assert_eq!(event_data(&core).await, "archived,live-only");
            continue;
        }
        assert!(
            matches!(error, RestoreApplyError::JournalNotCleared { .. }),
            "{message}"
        );
        assert!(error.requires_manual_recovery());
        assert!(core.is_restore_fenced().await.unwrap());
        let expected = match left {
            Left::WrittenBack => "the journal was written back",
            Left::Unsynced => "is on disk but could not be synced",
            Left::Gone => "could not be written back either",
            Left::Unknown => "could not be checked",
            Left::Nothing => unreachable!(),
        };
        assert!(message.contains(expected), "{message}");
        if matches!(left, Left::Gone | Left::Unknown) {
            // No journal is left to clear the fence: no replay is promised,
            // and an unchecked journal is not reported as gone.
            assert!(!journal_path.exists());
            if left == Left::Gone {
                assert!(!message.contains("next start replays"), "{message}");
            } else {
                assert!(message.contains("only if it is not"), "{message}");
            }
        } else {
            // The next start finds the journal, replays the untouched
            // pre-restore state and clears the fence.
            assert!(journal_path.exists());
            assert!(
                recover_interrupted_restore_on_startup(&core, &tenant, &dir.path, "!", 30)
                    .await
                    .unwrap()
            );
            assert!(!core.is_restore_fenced().await.unwrap());
            assert!(!journal_path.exists());
        }
        assert_eq!(event_data(&core).await, "archived,live-only");
    }
}

/// A refused restore that cannot remove or replace an earlier restore's
/// leftover finished journal must release its own fence. Startup cannot
/// use the old journal to clear a different owner's fence.
#[tokio::test]
async fn refused_restore_reports_a_leftover_finished_journal() {
    use super::engine::{RESTORE_TEST_HOOKS, RestoreTestHooks};

    let dir = TempFixtureDir::new("leftover-finished");
    let (core, tenant) = open_fixture_deployment(&dir, false);
    insert_event(&core, "archived").await;
    let archive = dir.join("leftover-finished.jmgbak");
    export_deployment_to_file(&core, &tenant, &archive, ExportOptions::default())
        .await
        .unwrap();
    insert_event(&core, "live-only").await;
    let journal_path = dir.join("pending-restore.json");
    let earlier = serde_json::to_vec(&serde_json::json!({ "finished": PendingRestoreJournal {
        id: "rst-earlier-finished".to_owned(),
        started_at: 1_733_220_000,
        pre_restore_path: dir.join("pre-earlier.jmgbak"),
        pre_restore_sha256: "00".repeat(32),
        status: "finished".to_owned(),
    } }))
    .unwrap();
    std::fs::write(&journal_path, &earlier).unwrap();
    let hooks = RestoreTestHooks {
        fail_journal_write_before_rename: true,
        fail_journal_clear: true,
        ..RestoreTestHooks::default()
    };
    core.set_restore_fence(RESTORE_OWNER, true).await.unwrap();
    let pre = dir.join("pre-leftover-finished.jmgbak");
    let error = RESTORE_TEST_HOOKS
        .scope(
            hooks,
            apply_restore_to_deployment(&core, &tenant, restore_options(&archive, &pre), |_, _| {}),
        )
        .await
        .unwrap_err();
    let message = format!("{error}");
    assert!(
        matches!(error, RestoreApplyError::RejectedBeforeMutation(_)),
        "{message}"
    );
    assert!(
        message.contains("an earlier restore's finished journal"),
        "{message}"
    );
    assert!(!message.contains("next start replays"), "{message}");
    assert_eq!(std::fs::read(&journal_path).unwrap(), earlier);
    assert!(
        recover_interrupted_restore_on_startup(&core, &tenant, &dir.path, "!", 30)
            .await
            .is_err()
    );
    assert!(core.owns_restore_fence(RESTORE_OWNER).await.unwrap());
    core.set_restore_fence(RESTORE_OWNER, false).await.unwrap();
    recover_interrupted_restore_on_startup(&core, &tenant, &dir.path, "!", 30)
        .await
        .unwrap();
    assert!(!core.is_restore_fenced().await.unwrap());
    assert!(!journal_path.exists());
    assert_eq!(event_data(&core).await, "archived,live-only");
}

/// On-startup recovery that could not clear the fence refuses to start
/// instead of reporting a usable start with ordinary writes still blocked. It
/// keeps its journal, marked finished, so the next start clears the fence
/// (here one whose clear never committed) without replaying.
#[tokio::test]
async fn on_startup_recovery_refuses_when_it_cannot_clear_the_fence() {
    use super::engine::{RESTORE_TEST_HOOKS, RestoreTestHooks};

    let dir = TempFixtureDir::new("startup-clear-fails");
    let (core, tenant) = open_fixture_deployment(&dir, false);
    insert_event(&core, "archived").await;
    let pre = dir.join("pre-startup-clear.jmgbak");
    let summary = export_deployment_to_file(&core, &tenant, &pre, ExportOptions::default())
        .await
        .unwrap();
    let journal_path = dir.join("pending-restore.json");
    let journal = PendingRestoreJournal {
        id: "rst-clear-fails".to_owned(),
        started_at: 1_733_220_000,
        pre_restore_path: pre.clone(),
        pre_restore_sha256: summary.archive_sha256,
        status: "applying".to_owned(),
    };
    std::fs::write(&journal_path, serde_json::to_vec(&journal).unwrap()).unwrap();
    let hooks = RestoreTestHooks {
        fail_fence_clear_after_commit: true,
        ..RestoreTestHooks::default()
    };
    let error = RESTORE_TEST_HOOKS
        .scope(
            hooks,
            recover_interrupted_restore_on_startup(&core, &tenant, &dir.path, "!", 30),
        )
        .await
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("restore_fence could not be cleared"),
        "{error:#}"
    );
    let kept = super::engine::parse_journal_file(&std::fs::read(&journal_path).unwrap()).unwrap();
    assert_eq!(kept.status, "finished");
    assert_eq!(event_data(&core).await, "archived");
    insert_event(&core, "after").await;
    core.set_restore_fence(&journal.id, true).await.unwrap();
    assert!(
        !recover_interrupted_restore_on_startup(&core, &tenant, &dir.path, "!", 30)
            .await
            .unwrap()
    );
    assert!(!core.is_restore_fenced().await.unwrap());
    assert!(!journal_path.exists());
    assert_eq!(event_data(&core).await, "archived,after");
}

#[tokio::test]
async fn archived_evidence_key_must_be_canonical_and_match_the_journal() {
    let dir = TempFixtureDir::new("evidence-key");
    let (core, tenant) = open_fixture_deployment(&dir, true);
    let enrollment = crate::db::enroll_guild(&core, 5150, 1_733_220_000_000)
        .await
        .unwrap()
        .expect("enrolled");
    tenant.activate(enrollment.clone()).await.unwrap().unwrap();
    let RecordCase::Created(case_id) = tenant
        .record_selected_case(enrollment.clone(), sample_case(77, "key case"))
        .await
        .unwrap()
        .unwrap()
    else {
        panic!("expected Created case");
    };
    let bytes = b"evidence-key-control".to_vec();
    let src = dir.join("key.bin");
    std::fs::write(&src, &bytes).unwrap();
    tenant
        .capture_selected_attachment(
            enrollment,
            case_id,
            EvidenceOrigin {
                channel_id: 81,
                message_id: 82,
                attachment_id: 83,
            },
            bytes.len() as u64,
            src,
        )
        .await
        .unwrap();
    let base = dir.join("base.jmgbak");
    export_deployment_to_file(&core, &tenant, &base, ExportOptions::default())
        .await
        .unwrap();
    verify_archive_file(&base, None).unwrap();
    let crafted = dir.join("crafted.jmgbak");
    for segment in [
        "%2e%2e",
        "5150?",
        "5150#",
        "",
        ".",
        "5150\nforged log line",
        "5151",
    ] {
        let mut reader =
            ArchiveFrameReader::open(BufReader::new(File::open(&base).unwrap()), None).unwrap();
        let mut writer =
            ArchiveFrameWriter::new(BufWriter::new(File::create(&crafted).unwrap()), None).unwrap();
        let mut evidence = ring::digest::Context::new(&ring::digest::SHA256);
        while let Some((tag, mut payload)) = reader.next_frame().unwrap() {
            // Keep both keys and the archive checksums consistent. Only the
            // generated key format or the archived journal can rule this out.
            match tag {
                TAG_EVIDENCE_META | TAG_EVIDENCE_END => {
                    let mut frame: serde_json::Value = serde_json::from_slice(&payload).unwrap();
                    let key = frame["object_key"].as_str().unwrap();
                    frame["object_key"] = key.replacen("/5150/", &format!("/{segment}/"), 1).into();
                    if tag == TAG_EVIDENCE_META && segment == "5151" {
                        frame["guild_id"] = 5151.into();
                    }
                    payload = serde_json::to_vec(&frame).unwrap();
                    evidence.update(&[tag]);
                    evidence.update(&payload);
                }
                TAG_EVIDENCE_CHUNK => evidence.update(&payload),
                TAG_MANIFEST_FOOTER => {
                    let mut manifest: ArchiveManifest = serde_json::from_slice(&payload).unwrap();
                    manifest.content_sha256 = writer.current_content_sha256();
                    manifest.evidence.part_sha256 =
                        super::crypto::digest_to_hex(evidence.clone().finish());
                    writer.write_json_frame(tag, &manifest, false).unwrap();
                    break;
                }
                _ => {}
            }
            writer.write_frame(tag, &payload, true).unwrap();
        }
        writer.finish().unwrap();
        let Err(error) = verify_archive_file(&crafted, None) else {
            panic!("unexpectedly accepted guild segment {segment:?}");
        };
        let expected = if segment == "5151" {
            "does not match guild_case_evidence"
        } else {
            "invalid archived evidence object key"
        };
        assert!(
            format!("{error:#}").contains(expected),
            "{segment:?}: {error:#}"
        );
    }
}

/// A journal that cannot be parsed is refused with the fence already armed,
/// on both startup recovery paths: it still means a replay may be needed.
#[tokio::test]
async fn corrupt_journal_is_refused_with_the_fence_armed() {
    let dir = TempFixtureDir::new("corrupt-journal");
    let (core, tenant) = open_fixture_deployment(&dir, false);
    let journal_path = dir.join("pending-restore.json");
    std::fs::write(&journal_path, b"{not json").unwrap();
    let error = recover_interrupted_restore_on_startup(&core, &tenant, &dir.path, "!", 30)
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("corrupt"), "{error:#}");
    assert!(core.is_restore_fenced().await.unwrap());

    core.raw_database()
        .connect()
        .unwrap()
        .execute("DELETE FROM meta WHERE key='restore_fence'", ())
        .await
        .unwrap();
    let core_path = core.path().to_path_buf();
    drop(tenant);
    drop(core);
    let db_cfg = DbConfig {
        path: core_path.clone(),
        url: String::new(),
        token: String::new(),
        pool_size: 4,
    };
    let error = recover_interrupted_restore_before_open(
        &db_cfg,
        &GuildStoresConfig::default(),
        &EvidenceConfig::default(),
        &dir.path,
    )
    .await
    .unwrap_err();
    assert!(format!("{error:#}").contains("corrupt"), "{error:#}");
    assert_eq!(raw_restore_fence(&core_path).await.as_deref(), Some("1"));
    assert!(journal_path.exists());
}

/// A recovery path whose journal cannot be checked fails startup closed
/// instead of reading as "no journal". The path is a regular file, so the
/// check fails with `NotADirectory` (not `NotFound`) for every user; a
/// permission change would not stop root.
#[tokio::test]
async fn uncheckable_recovery_journal_fails_startup_closed() {
    let dir = TempFixtureDir::new("uncheckable-recovery");
    let (core, tenant) = open_fixture_deployment(&dir, false);
    let recovery = dir.join("recovery");
    std::fs::write(&recovery, b"not a directory").unwrap();
    let error = recover_interrupted_restore_on_startup(&core, &tenant, &recovery, "!", 30)
        .await
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("cannot check for restore recovery journal"),
        "{error:#}"
    );
}
