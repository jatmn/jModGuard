//! High-level backup export, archive validation, dry-run preview, and
//! rollback-protected restore orchestration across core, guild stores, and evidence.

use super::crypto::{
    ArchiveFrameReader, ArchiveFrameWriter, TAG_DB_PART_END, TAG_DB_ROW_BATCH, TAG_DB_SCHEMA,
    TAG_DB_SEQUENCES, TAG_EVIDENCE_CHUNK, TAG_EVIDENCE_END, TAG_EVIDENCE_META, TAG_HEADER,
    TAG_MANIFEST_FOOTER, digest_to_hex, sha256_file_hex,
};
use super::format::{
    ArchiveHeader, ArchiveManifest, ArchiveStoreMeta, BackupPreview, DbInventoryEntry,
    DbPartSummary, DbRowBatch, DbSchemaPart, DbSequences, DbTarget, EvidenceInventory,
    EvidenceObjectEnd, EvidenceObjectHeader, ExportArtifactSummary, PreviewDbSummary,
    PreviewEvidenceSummary, PreviewStoreSummary, StorePolicyWire, deployment_archive_size_cap,
    validate_ddl_statement,
};
use super::sql::{
    export_database_part, finalize_database_restore, inspect_live_database,
    list_available_evidence_journal, prepare_database_for_restore, restore_row_batch,
};
use crate::db::guild_data::{self, GUILD_SCHEMA_FAMILY};
use crate::db::guild_stores::StoreId;
use crate::db::{
    CORE_MIN_SUPPORTED_VERSION, CORE_SCHEMA_FAMILY, CORE_SCHEMA_VERSION, Db,
    GUILD_MIN_SUPPORTED_VERSION,
};
use crate::tenant::TenantRuntime;
use anyhow::{Context, Result, bail, ensure};
use ring::digest::{Context as DigestContext, SHA256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{BufReader, BufWriter};
use std::path::Path;

/// Test-only fault injection for the restore lifecycle, scoped to one task.
#[cfg(test)]
#[derive(Clone, Default)]
pub(crate) struct RestoreTestHooks {
    /// One-shot: fail the next apply right after its core bootstrap.
    pub(crate) fail_after_bootstrap: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Make the rollback's fence re-arm report an error.
    pub(crate) fail_rollback_rearm: bool,
    /// Whether restore_fence was armed when the rollback replay started.
    pub(crate) fence_at_rollback: std::sync::Arc<parking_lot::Mutex<Option<bool>>>,
    /// Whether restore_fence was armed when rollback evidence cleanup started.
    pub(crate) fence_at_evidence_rollback: std::sync::Arc<parking_lot::Mutex<Option<bool>>>,
    /// Make removing the pending-restore journal fail.
    pub(crate) fail_journal_clear: bool,
    /// Make the directory sync after a journal removal fail (the unlink
    /// itself lands).
    pub(crate) fail_journal_clear_sync: bool,
    /// Make putting back a refused restore's pre-apply journal fail before
    /// its rename.
    pub(crate) fail_journal_put_back: bool,
    /// Make marking the pending-restore journal finished fail.
    pub(crate) fail_journal_finish: bool,
    /// Make the directory sync after the pre-apply journal rename fail.
    pub(crate) fail_journal_write_sync: bool,
    /// Make every journal write fail before its rename.
    pub(crate) fail_journal_write_before_rename: bool,
    /// One-shot: make only the next journal write's directory sync fail.
    pub(crate) fail_journal_write_sync_once: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Make the existence check after a refused restore's journal put-back
    /// fail.
    pub(crate) fail_journal_recheck: bool,
    /// The core restore_fence value when before-open recovery is about to
    /// prepare the core database.
    pub(crate) fence_at_core_prepare: std::sync::Arc<parking_lot::Mutex<Option<String>>>,
    /// Make before-open recovery's fence clear report an error after it
    /// committed, like a timeout that fires after the write landed.
    pub(crate) fail_fence_clear_after_commit: bool,
    /// One-shot: make the first fence arm before a journal removal fail.
    pub(crate) fail_first_journal_arm: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// The order of the journal finish steps as they happened: `finished`
    /// (journal marked finished), `fence cleared`, `removed`.
    pub(crate) journal_steps: std::sync::Arc<parking_lot::Mutex<Vec<&'static str>>>,
    /// The core restore_fence value right before the journal is removed.
    pub(crate) fence_at_journal_clear: std::sync::Arc<parking_lot::Mutex<Option<String>>>,
    /// Make the fence insert that follows recreating a missing core `meta` fail.
    pub(crate) fail_meta_fence_insert: bool,
    /// Make listing a store's evidence after a successful restore fail.
    pub(crate) fail_post_restore_evidence_listing: bool,
    /// The core restore_fence value when startup recovery began replaying.
    pub(crate) fence_at_recovery: std::sync::Arc<parking_lot::Mutex<Option<String>>>,
    /// The core restore_fence value when startup recovery wrote its first
    /// core row batch.
    pub(crate) fence_at_core_rows: std::sync::Arc<parking_lot::Mutex<Option<String>>>,
    /// Journal to look for once every post-restore step has finished.
    pub(crate) journal_path: Option<std::path::PathBuf>,
    /// Whether that journal still existed at that point.
    pub(crate) journal_at_finalize: std::sync::Arc<parking_lot::Mutex<Option<bool>>>,
}

#[cfg(test)]
tokio::task_local! {
    pub(crate) static RESTORE_TEST_HOOKS: RestoreTestHooks;
}

const EVIDENCE_STREAM_CHUNK: usize = 64 * 1024;

#[derive(Debug, Clone)]
pub struct ExportOptions {
    pub include_evidence: bool,
    pub password: Option<String>,
}

impl Default for ExportOptions {
    fn default() -> Self {
        Self {
            include_evidence: true,
            password: None,
        }
    }
}

/// Write a complete deployment backup (core + every configured guild store +
/// optional private evidence objects walked from each guild store's journal)
/// to `dest_path` using constant streaming memory.
pub async fn export_deployment_to_file(
    core: &Db,
    tenant: &TenantRuntime,
    dest_path: &Path,
    options: ExportOptions,
) -> Result<ExportArtifactSummary> {
    let configured = tenant.configured_stores();
    let size_cap = deployment_archive_size_cap(configured.len());

    // Open direct connections without consuming interactive API pool permits.
    let core_raw = core.raw_database();
    let core_conn = core_raw
        .connect()
        .context("failed to connect to core database for backup export")?;
    let core_live = inspect_live_database(&core_conn, true).await?;

    let mut store_conns = Vec::with_capacity(configured.len());
    let mut store_metas = Vec::with_capacity(configured.len());
    let mut guild_schema_versions = BTreeMap::new();

    for reg in &configured {
        let (db, _remote) = tenant.open_store_raw_for_backup(reg.id(), true).await?;
        let conn = db
            .connect()
            .with_context(|| format!("failed to connect to guild store {}", reg.id().as_str()))?;
        let live = inspect_live_database(&conn, false).await?;
        guild_schema_versions.insert(reg.id().as_str().to_owned(), live.schema_version);
        store_metas.push(ArchiveStoreMeta {
            store_id: reg.id().as_str().to_owned(),
            policy: StorePolicyWire::from(reg.policy()),
            schema_family: live.schema_family,
            schema_version: live.schema_version,
        });
        store_conns.push((reg.clone(), db, conn));
    }

    let now = chrono::Utc::now();
    let evidence_enabled = options.include_evidence && tenant.evidence_enabled();
    let header = ArchiveHeader {
        format_version: super::crypto::ARCHIVE_FORMAT_VERSION,
        product: "jmodguard".to_owned(),
        release_version: env!("CARGO_PKG_VERSION").to_owned(),
        created_at: now.to_rfc3339(),
        created_at_unix: now.timestamp(),
        core_schema_family: core_live.schema_family.clone(),
        core_schema_version: core_live.schema_version,
        guild_stores: store_metas,
        evidence_included: evidence_enabled,
        evidence_storage_id: if evidence_enabled {
            tenant.backup_evidence_storage_id()
        } else {
            None
        },
    };

    let tmp_path = dest_path.with_extension("jmgbak.tmp");
    let file = create_private_file(&tmp_path)?;
    let buffered = BufWriter::with_capacity(128 * 1024, file);
    let mut writer = ArchiveFrameWriter::new(buffered, options.password.as_deref())?;
    let encrypted = writer.is_encrypted();

    let export_result: Result<ArchiveManifest> = async {
        let _ = writer.write_json_frame(TAG_HEADER, &header, true)?;

        // 1. Export Core database.
        let core_exported =
            export_database_part(&core_conn, DbTarget::Core, true, &mut writer).await?;
        let core_inv = DbInventoryEntry {
            target: DbTarget::Core,
            schema_family: core_exported.schema.schema_family,
            schema_version: core_exported.schema.schema_version,
            tables: core_exported.schema.tables.len(),
            indexes: core_exported.schema.indexes.len(),
            triggers: core_exported.schema.triggers.len(),
            views: core_exported.schema.views.len(),
            rows: core_exported.summary.row_count,
            part_sha256: core_exported.summary.part_sha256,
        };

        // 2. Export every configured guild store.
        let mut store_invs = Vec::with_capacity(store_conns.len());
        for (reg, _db, conn) in &store_conns {
            let exported = export_database_part(
                conn,
                DbTarget::GuildStore {
                    store_id: reg.id().as_str().to_owned(),
                },
                false,
                &mut writer,
            )
            .await?;
            store_invs.push(DbInventoryEntry {
                target: DbTarget::GuildStore {
                    store_id: reg.id().as_str().to_owned(),
                },
                schema_family: exported.schema.schema_family,
                schema_version: exported.schema.schema_version,
                tables: exported.schema.tables.len(),
                indexes: exported.schema.indexes.len(),
                triggers: exported.schema.triggers.len(),
                views: exported.schema.views.len(),
                rows: exported.summary.row_count,
                part_sha256: exported.summary.part_sha256,
            });
        }

        // 3. Export evidence objects by walking each guild store's journal (never directory/zone listing).
        let mut ev_hash = DigestContext::new(&SHA256);
        let mut ev_count = 0u64;
        let mut ev_bytes = 0u64;
        if evidence_enabled {
            for (reg, _db, conn) in &store_conns {
                let journal = list_available_evidence_journal(conn).await?;
                for item in journal {
                    let bytes = tenant
                        .read_evidence_for_backup(
                            &item.object_key,
                            item.reserved_bytes,
                            &item.sha256,
                        )
                        .await
                        .with_context(|| {
                            format!(
                                "failed to read evidence object {} for backup",
                                item.object_key
                            )
                        })?;
                    let meta = EvidenceObjectHeader {
                        store_id: reg.id().as_str().to_owned(),
                        guild_id: item.guild_id,
                        enrollment_id: item.enrollment_id,
                        case_id: item.case_id,
                        evidence_id: item.evidence_id,
                        storage_id: item.storage_id,
                        object_key: item.object_key.clone(),
                        bytes: item.reserved_bytes,
                        sha256: item.sha256.clone(),
                    };
                    let meta_bytes = writer.write_json_frame(TAG_EVIDENCE_META, &meta, true)?;
                    ev_hash.update(&[TAG_EVIDENCE_META]);
                    ev_hash.update(&meta_bytes);
                    for chunk in bytes.chunks(EVIDENCE_STREAM_CHUNK) {
                        writer.write_frame(TAG_EVIDENCE_CHUNK, chunk, true)?;
                        ev_hash.update(chunk);
                    }
                    let end = EvidenceObjectEnd {
                        object_key: item.object_key,
                        bytes: item.reserved_bytes,
                        sha256: item.sha256,
                    };
                    let end_bytes = writer.write_json_frame(TAG_EVIDENCE_END, &end, true)?;
                    ev_hash.update(&[TAG_EVIDENCE_END]);
                    ev_hash.update(&end_bytes);
                    ev_count = ev_count.saturating_add(1);
                    ev_bytes = ev_bytes.saturating_add(item.reserved_bytes);
                }
            }
        }

        let content_sha256 = writer.current_content_sha256();
        let manifest = ArchiveManifest {
            core: core_inv,
            guild_stores: store_invs,
            evidence: EvidenceInventory {
                included: evidence_enabled,
                object_count: ev_count,
                total_bytes: ev_bytes,
                part_sha256: digest_to_hex(ev_hash.finish()),
            },
            content_sha256,
        };
        let _ = writer.write_json_frame(TAG_MANIFEST_FOOTER, &manifest, false)?;
        Ok(manifest)
    }
    .await;

    let manifest = match export_result {
        Ok(manifest) => {
            let buffered = writer.finish()?;
            let file = buffered
                .into_inner()
                .map_err(|e| anyhow::anyhow!("flush failed: {}", e.error()))?;
            file.sync_all()?;
            manifest
        }
        Err(error) => {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(error);
        }
    };

    let (archive_sha256, archive_bytes) = sha256_file_hex(&tmp_path)?;
    if archive_bytes > size_cap {
        let _ = std::fs::remove_file(&tmp_path);
        bail!(
            "backup archive size ({archive_bytes} bytes) exceeds deployment cap ({size_cap} bytes)"
        );
    }
    std::fs::rename(&tmp_path, dest_path)?;

    let guild_rows = manifest.guild_stores.iter().map(|s| s.rows).sum();
    Ok(ExportArtifactSummary {
        archive_sha256,
        content_sha256: manifest.content_sha256,
        archive_bytes,
        encrypted,
        created_at: header.created_at,
        created_at_unix: header.created_at_unix,
        core_schema_version: manifest.core.schema_version,
        guild_schema_versions,
        evidence_included: manifest.evidence.included,
        evidence_objects: manifest.evidence.object_count,
        evidence_bytes: manifest.evidence.total_bytes,
        core_rows: manifest.core.rows,
        guild_rows,
    })
}

/// Verified metadata produced by streaming a full archive and validating all
/// checksums, encryption tags, DDL ASTs, and per-part integrity.
pub struct VerifiedArchive {
    pub archive_sha256: String,
    pub archive_bytes: u64,
    pub encrypted: bool,
    pub header: ArchiveHeader,
    pub manifest: ArchiveManifest,
}

// SQL rows and object frames need not have the same order. Keep only the
// digest of each expected header while streaming the archive.
fn evidence_header_digest(meta: &EvidenceObjectHeader) -> Result<[u8; 32]> {
    let digest = ring::digest::digest(&SHA256, &serde_json::to_vec(meta)?);
    Ok(digest.as_ref().try_into()?)
}

fn collect_evidence_headers(batch: &DbRowBatch, expected: &mut HashSet<[u8; 32]>) -> Result<()> {
    use super::format::SqlTypedValue::{Int, Text};

    let DbTarget::GuildStore { store_id } = &batch.target else {
        bail!("evidence journal outside a guild store");
    };
    StoreId::parse(store_id)?;
    for row in &batch.rows {
        let value = |name: &str| {
            batch
                .columns
                .iter()
                .position(|c| c.eq_ignore_ascii_case(name))
                .and_then(|i| row.get(i))
        };
        let integer = |name| match value(name) {
            Some(Int(n)) => Ok(*n),
            _ => bail!("invalid evidence journal column {name}"),
        };
        let text = |name| match value(name) {
            Some(Text(s)) => Ok(s.clone()),
            _ => bail!("invalid evidence journal column {name}"),
        };
        if integer("state")? != 1 || integer("cancelled")? != 0 {
            continue;
        }
        let guild_id = integer("guild_id")?;
        let enrollment_id = text("enrollment_id")?;
        let case_id = text("case_id")?;
        let evidence_id = text("evidence_id")?;
        let object_key =
            guild_data::evidence_object_key(guild_id, &enrollment_id, &case_id, &evidence_id);
        expected.insert(evidence_header_digest(&EvidenceObjectHeader {
            store_id: store_id.clone(),
            guild_id,
            enrollment_id,
            case_id,
            evidence_id,
            storage_id: text("storage_id")?,
            object_key,
            bytes: u64::try_from(integer("reserved_bytes")?)?,
            sha256: text("sha256")?,
        })?);
    }
    Ok(())
}

/// Stream-read and cryptographically verify every frame, per-part SHA-256,
/// whole-archive `content_sha256`, and DDL AST without modifying any live state.
pub fn verify_archive_file(archive_path: &Path, password: Option<&str>) -> Result<VerifiedArchive> {
    let (archive_sha256, archive_bytes) = sha256_file_hex(archive_path)?;
    let file = File::open(archive_path)
        .with_context(|| format!("failed to open archive {}", archive_path.display()))?;
    let mut reader =
        ArchiveFrameReader::open(BufReader::with_capacity(128 * 1024, file), password)?;
    let encrypted = reader.is_encrypted();

    let (first_tag, first_payload) = reader
        .next_frame()?
        .context("backup archive is empty (missing header)")?;
    ensure!(
        first_tag == TAG_HEADER,
        "backup archive does not start with header frame"
    );
    let header: ArchiveHeader =
        serde_json::from_slice(&first_payload).context("corrupt archive header JSON")?;
    ensure!(
        header.product == "jmodguard",
        "archive product {:?} is not jmodguard",
        header.product
    );
    ensure!(
        header.format_version == super::crypto::ARCHIVE_FORMAT_VERSION,
        "unsupported archive header format version {}",
        header.format_version
    );

    let mut active_db: Option<(DbTarget, HashSet<String>, DigestContext, u64)> = None;
    let mut finished_dbs: HashMap<DbTarget, DbPartSummary> = HashMap::new();
    let mut ev_hash = DigestContext::new(&SHA256);
    let mut expected_evidence = HashSet::new();
    let mut active_ev: Option<(EvidenceObjectHeader, DigestContext, u64)> = None;
    let mut ev_count = 0u64;
    let mut ev_bytes = 0u64;
    let mut manifest: Option<ArchiveManifest> = None;
    let max_ev_file_bytes = crate::tenant::evidence_limits().max_file_bytes;

    while let Some((tag, payload)) = reader.next_frame()? {
        ensure!(
            manifest.is_none(),
            "unexpected trailing frame after archive manifest footer"
        );
        match tag {
            TAG_DB_SCHEMA => {
                ensure!(
                    active_db.is_none(),
                    "nested database schema frame in archive"
                );
                let schema: DbSchemaPart =
                    serde_json::from_slice(&payload).context("corrupt db schema frame")?;
                // Validate every DDL statement via AST parser before preview or restore.
                let mut declared_tables = HashSet::with_capacity(schema.tables.len());
                for t in &schema.tables {
                    validate_ddl_statement("table", &t.name, &t.sql)?;
                    declared_tables.insert(t.name.clone());
                }
                // Replay keeps the live core `meta` (restore_fence, writer lease
                // and generation) only when the archive declares it; a core part
                // without it would drop those rows.
                ensure!(
                    schema.target != DbTarget::Core || declared_tables.contains("meta"),
                    "core database part has no meta table"
                );
                for idx in &schema.indexes {
                    validate_ddl_statement("index", &idx.name, &idx.sql)?;
                }
                for trg in &schema.triggers {
                    validate_ddl_statement("trigger", &trg.name, &trg.sql)?;
                }
                for view in &schema.views {
                    validate_ddl_statement("view", &view.name, &view.sql)?;
                }
                let mut h = DigestContext::new(&SHA256);
                h.update(&[TAG_DB_SCHEMA]);
                h.update(&payload);
                active_db = Some((schema.target, declared_tables, h, 0));
            }
            TAG_DB_ROW_BATCH => {
                let (target, declared_tables, h, row_count) = active_db
                    .as_mut()
                    .context("row batch frame outside database part")?;
                let batch: DbRowBatch =
                    serde_json::from_slice(&payload).context("corrupt row batch frame")?;
                ensure!(batch.target == *target, "row batch target mismatch");
                ensure!(
                    declared_tables.contains(&batch.table),
                    "row batch references undeclared table {:?}",
                    batch.table
                );
                if header.evidence_included && batch.table == "guild_case_evidence" {
                    collect_evidence_headers(&batch, &mut expected_evidence)?;
                }
                *row_count = row_count.saturating_add(batch.rows.len() as u64);
                h.update(&[TAG_DB_ROW_BATCH]);
                h.update(&payload);
            }
            TAG_DB_SEQUENCES => {
                let (target, declared_tables, h, _) = active_db
                    .as_mut()
                    .context("sequence frame outside database part")?;
                let seq: DbSequences =
                    serde_json::from_slice(&payload).context("corrupt sequence frame")?;
                ensure!(seq.target == *target, "sequence frame target mismatch");
                for (tbl, _) in &seq.sequences {
                    ensure!(
                        declared_tables.contains(tbl),
                        "sqlite_sequence entry references undeclared table {tbl:?}"
                    );
                }
                h.update(&[TAG_DB_SEQUENCES]);
                h.update(&payload);
            }
            TAG_DB_PART_END => {
                let (target, _, h, row_count) = active_db
                    .take()
                    .context("db part end without active database part")?;
                let summary: DbPartSummary =
                    serde_json::from_slice(&payload).context("corrupt db part summary")?;
                ensure!(summary.target == target, "db part summary target mismatch");
                ensure!(
                    summary.row_count == row_count,
                    "db part row count mismatch for {}",
                    target.label()
                );
                let actual = digest_to_hex(h.finish());
                ensure!(
                    actual == summary.part_sha256,
                    "per-part SHA-256 mismatch for {}",
                    target.label()
                );
                ensure!(
                    finished_dbs.insert(target, summary).is_none(),
                    "duplicate database part in archive"
                );
            }
            TAG_EVIDENCE_META => {
                ensure!(
                    active_ev.is_none(),
                    "nested evidence metadata frame in archive"
                );
                let meta: EvidenceObjectHeader =
                    serde_json::from_slice(&payload).context("corrupt evidence metadata")?;
                ensure!(
                    guild_data::valid_evidence_object_key(&meta.object_key),
                    "invalid archived evidence object key"
                );
                ensure!(
                    expected_evidence.remove(&evidence_header_digest(&meta)?),
                    "archived evidence object does not match guild_case_evidence"
                );
                ensure!(
                    meta.bytes > 0 && meta.bytes <= max_ev_file_bytes,
                    "archived evidence object {} size {} exceeds limit {}",
                    meta.object_key,
                    meta.bytes,
                    max_ev_file_bytes
                );
                ev_hash.update(&[TAG_EVIDENCE_META]);
                ev_hash.update(&payload);
                active_ev = Some((meta, DigestContext::new(&SHA256), 0));
            }
            TAG_EVIDENCE_CHUNK => {
                let (meta, obj_hash, seen) = active_ev
                    .as_mut()
                    .context("evidence chunk outside evidence object")?;
                ev_hash.update(&payload);
                obj_hash.update(&payload);
                *seen = seen.saturating_add(payload.len() as u64);
                ensure!(
                    *seen <= meta.bytes,
                    "evidence object {} exceeds declared byte length",
                    meta.object_key
                );
            }
            TAG_EVIDENCE_END => {
                let (meta, obj_hash, seen) = active_ev
                    .take()
                    .context("evidence end frame without active evidence object")?;
                let end: EvidenceObjectEnd =
                    serde_json::from_slice(&payload).context("corrupt evidence end frame")?;
                ensure!(
                    end.object_key == meta.object_key
                        && end.bytes == meta.bytes
                        && seen == meta.bytes,
                    "evidence object {} size mismatch",
                    meta.object_key
                );
                let actual_obj_sha = digest_to_hex(obj_hash.finish());
                ensure!(
                    actual_obj_sha == meta.sha256 && end.sha256 == meta.sha256,
                    "evidence object {} SHA-256 mismatch",
                    meta.object_key
                );
                ev_hash.update(&[TAG_EVIDENCE_END]);
                ev_hash.update(&payload);
                ev_count = ev_count.saturating_add(1);
                ev_bytes = ev_bytes.saturating_add(meta.bytes);
            }
            TAG_MANIFEST_FOOTER => {
                ensure!(
                    active_db.is_none(),
                    "unterminated database part before manifest"
                );
                ensure!(
                    active_ev.is_none(),
                    "unterminated evidence object before manifest"
                );
                let parsed: ArchiveManifest =
                    serde_json::from_slice(&payload).context("corrupt manifest footer")?;
                let actual_content_sha = reader.current_content_sha256();
                ensure!(
                    actual_content_sha == parsed.content_sha256,
                    "archive whole-content SHA-256 mismatch (archive is corrupted or tampered)"
                );
                let core_part = finished_dbs
                    .get(&DbTarget::Core)
                    .context("archive manifest missing core database part")?;
                ensure!(
                    core_part.part_sha256 == parsed.core.part_sha256
                        && core_part.row_count == parsed.core.rows,
                    "core manifest inventory mismatch"
                );
                for store_inv in &parsed.guild_stores {
                    let part = finished_dbs.get(&store_inv.target).with_context(|| {
                        format!("missing guild store part {}", store_inv.target.label())
                    })?;
                    ensure!(
                        part.part_sha256 == store_inv.part_sha256
                            && part.row_count == store_inv.rows,
                        "guild store manifest mismatch for {}",
                        store_inv.target.label()
                    );
                }
                let actual_ev_sha = digest_to_hex(ev_hash.clone().finish());
                ensure!(
                    parsed.evidence.object_count == ev_count
                        && parsed.evidence.total_bytes == ev_bytes
                        && parsed.evidence.part_sha256 == actual_ev_sha,
                    "evidence manifest inventory mismatch"
                );
                manifest = Some(parsed);
            }
            other => bail!("unknown archive frame tag 0x{other:02x}"),
        }
    }

    let manifest = manifest.context("backup archive is truncated (missing manifest footer)")?;
    Ok(VerifiedArchive {
        archive_sha256,
        archive_bytes,
        encrypted,
        header,
        manifest,
    })
}

pub fn confirmation_phrase_for_checksum(archive_sha256: &str) -> String {
    let prefix = archive_sha256.get(..8).unwrap_or(archive_sha256);
    format!("RESTORE {}", prefix.to_ascii_uppercase())
}

/// Validate an uploaded archive against the running deployment and construct
/// a dry-run preview without mutating any live database or evidence backend.
pub async fn preview_restore_archive(
    core: &Db,
    tenant: &TenantRuntime,
    archive_path: &Path,
    password: Option<&str>,
) -> Result<BackupPreview> {
    let path_owned = archive_path.to_path_buf();
    let pass_owned = password.map(str::to_owned);
    let verified = tokio::task::spawn_blocking(move || {
        verify_archive_file(&path_owned, pass_owned.as_deref())
    })
    .await??;

    let core_raw = core.raw_database();
    let core_conn = core_raw.connect()?;
    let live_core = inspect_live_database(&core_conn, true).await?;

    let configured = tenant.configured_stores();
    let mut live_stores = HashMap::new();
    for reg in &configured {
        let live = match tenant.open_store_raw_for_backup(reg.id(), true).await {
            Ok((db, _)) => match db.connect() {
                Ok(conn) => inspect_live_database(&conn, false).await.ok(),
                Err(_) => None,
            },
            Err(_) => None,
        };
        live_stores.insert(reg.id().as_str().to_owned(), (reg.clone(), live));
    }

    let mut refusal_reasons = Vec::new();
    // Always surface required operator warnings plainly.
    let mut warnings = vec![
        "Restoring this backup replaces EVERY hosted Discord server on this deployment, not just one."
            .to_owned(),
        "Data previously removed by deletion requests or guild-erasure jobs can return if it existed when this backup was created. Post-restore deletion checks remain active."
            .to_owned(),
        "Restored guild store identity stamps match the archive and may be reused without provider attestation; verify deployment placement after restore."
            .to_owned(),
        "An automatic pre-restore backup of the current live deployment will be created and verified before any live data is replaced."
            .to_owned(),
    ];

    // Core schema compatibility check (never rewrite foreign families!).
    let core_inv = &verified.manifest.core;
    let mut core_will_migrate = false;
    if core_inv.schema_family != CORE_SCHEMA_FAMILY {
        refusal_reasons.push(format!(
            "Archive core schema family {:?} does not match {:?}. Foreign or unmarked families are refused without rewriting markers.",
            core_inv.schema_family, CORE_SCHEMA_FAMILY
        ));
    } else if core_inv.schema_version > CORE_SCHEMA_VERSION {
        refusal_reasons.push(format!(
            "Archive core schema version {} is newer than this binary (supports up to {}). Upgrade jModGuard to a release supporting core schema {} before restoring.",
            core_inv.schema_version, CORE_SCHEMA_VERSION, core_inv.schema_version
        ));
    } else if core_inv.schema_version < CORE_MIN_SUPPORTED_VERSION {
        refusal_reasons.push(format!(
            "Archive core schema version {} predates v0.2.0 (minimum supported {}). Restore with a matching older jModGuard binary first.",
            core_inv.schema_version, CORE_MIN_SUPPORTED_VERSION
        ));
    } else if core_inv.schema_version < CORE_SCHEMA_VERSION {
        core_will_migrate = true;
        warnings.push(format!(
            "Archive core schema is older ({} -> {}). After restore, the bot will migrate it forward through normal bootstrap. Rolling back across a schema change requires matching older binaries and a pre-upgrade backup.",
            core_inv.schema_version, CORE_SCHEMA_VERSION
        ));
    }

    // Guild store schema compatibility and configuration matching.
    let mut preview_stores = Vec::with_capacity(verified.header.guild_stores.len());
    for meta in &verified.header.guild_stores {
        let inv = verified
            .manifest
            .guild_stores
            .iter()
            .find(|s| matches!(&s.target, DbTarget::GuildStore { store_id } if store_id == &meta.store_id))
            .with_context(|| format!("missing manifest entry for guild store {}", meta.store_id))?;

        let mut will_migrate = false;
        if inv.schema_family != GUILD_SCHEMA_FAMILY {
            refusal_reasons.push(format!(
                "Archive guild store {} has unsupported schema family {:?} (expected {:?}). Foreign families are never rewritten.",
                meta.store_id, inv.schema_family, GUILD_SCHEMA_FAMILY
            ));
        } else if inv.schema_version > guild_data::SCHEMA_VERSION {
            refusal_reasons.push(format!(
                "Archive guild store {} has schema version {}, which is newer than this binary (supports up to {}). Upgrade jModGuard to a release supporting guild schema {} before restoring.",
                meta.store_id, inv.schema_version, guild_data::SCHEMA_VERSION, inv.schema_version
            ));
        } else if inv.schema_version < GUILD_MIN_SUPPORTED_VERSION {
            refusal_reasons.push(format!(
                "Archive guild store {} has schema version {}, which predates v0.2.0 (minimum supported {}).",
                meta.store_id, inv.schema_version, GUILD_MIN_SUPPORTED_VERSION
            ));
        } else if inv.schema_version < guild_data::SCHEMA_VERSION {
            will_migrate = true;
            warnings.push(format!(
                "Archive guild store {} schema is older ({} -> {}) and will migrate forward through normal bootstrap after restore.",
                meta.store_id, inv.schema_version, guild_data::SCHEMA_VERSION
            ));
        }

        let matched = match live_stores.get(&meta.store_id) {
            Some((reg, _)) if StorePolicyWire::from(reg.policy()) == meta.policy => true,
            Some(_) => {
                refusal_reasons.push(format!(
                    "Archive guild store {} ownership policy does not match the running deployment configuration.",
                    meta.store_id
                ));
                false
            }
            None => {
                refusal_reasons.push(format!(
                    "Archive guild store {} is not configured in this deployment. Configure its store entry and credentials before restoring.",
                    meta.store_id
                ));
                false
            }
        };

        let live_snap = live_stores
            .get(&meta.store_id)
            .and_then(|(_, s)| s.as_ref());
        preview_stores.push(PreviewStoreSummary {
            store_id: meta.store_id.clone(),
            policy: meta.policy.clone(),
            archive_family: inv.schema_family.clone(),
            archive_version: inv.schema_version,
            live_version: live_snap.map(|s| s.schema_version),
            will_migrate,
            matched_live_store: matched,
            tables: inv.tables,
            indexes: inv.indexes,
            triggers: inv.triggers,
            views: inv.views,
            archive_rows: inv.rows,
            live_rows: live_snap.map(|s| s.row_count),
            part_sha256: inv.part_sha256.clone(),
        });
    }

    let live_ev_backend = tenant.evidence_backend_kind().to_owned();
    if verified.manifest.evidence.included && verified.manifest.evidence.object_count > 0 {
        if !tenant.evidence_enabled() {
            refusal_reasons.push(
                "Archive includes private evidence objects, but this deployment has no configured evidence backend."
                    .to_owned(),
            );
        } else if let (Some(archive_storage_id), Some(live_storage_id)) = (
            verified.header.evidence_storage_id.as_deref(),
            tenant.backup_evidence_storage_id().as_deref(),
        ) && archive_storage_id != live_storage_id
        {
            refusal_reasons.push(format!(
                "Archive evidence storage identity ({archive_storage_id}) does not match this deployment's configured evidence backend ({live_storage_id}). Configure the matching evidence resource alias before restoring."
            ));
        }
    } else if !verified.manifest.evidence.included {
        warnings.push(
            "This backup archive was created without private evidence objects; existing evidence files are not included in this archive."
                .to_owned(),
        );
    }

    let compatible = refusal_reasons.is_empty();
    let refusal_reason = (!compatible).then(|| refusal_reasons.join(" "));
    let confirmation_phrase = confirmation_phrase_for_checksum(&verified.archive_sha256);

    Ok(BackupPreview {
        archive_sha256: verified.archive_sha256,
        content_sha256: verified.manifest.content_sha256,
        archive_bytes: verified.archive_bytes,
        encrypted: verified.encrypted,
        product: verified.header.product,
        release_version: verified.header.release_version,
        created_at: verified.header.created_at,
        created_at_unix: verified.header.created_at_unix,
        compatible,
        refusal_reason,
        confirmation_phrase,
        core: PreviewDbSummary {
            archive_family: core_inv.schema_family.clone(),
            archive_version: core_inv.schema_version,
            live_version: live_core.schema_version,
            will_migrate: core_will_migrate,
            tables: core_inv.tables,
            indexes: core_inv.indexes,
            triggers: core_inv.triggers,
            views: core_inv.views,
            archive_rows: core_inv.rows,
            live_rows: live_core.row_count,
            part_sha256: core_inv.part_sha256.clone(),
        },
        guild_stores: preview_stores,
        evidence: PreviewEvidenceSummary {
            included: verified.manifest.evidence.included,
            object_count: verified.manifest.evidence.object_count,
            total_bytes: verified.manifest.evidence.total_bytes,
            live_backend: live_ev_backend,
            part_sha256: verified.manifest.evidence.part_sha256,
        },
        warnings,
    })
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PendingRestoreJournal {
    pub id: String,
    pub started_at: i64,
    pub pre_restore_path: std::path::PathBuf,
    pub pre_restore_sha256: String,
    pub status: String,
}

const PENDING_RESTORE_JOURNAL_FILE: &str = "pending-restore.json";

/// On-disk shape of a finished journal: the journal wrapped in a `finished`
/// object. Binaries from before the finish step parse the journal file as a
/// bare `PendingRestoreJournal` and would replay it; this shape fails that
/// parse, so a downgraded binary refuses to start ("corrupt journal") instead
/// of replaying a completed restore over later writes.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct FinishedJournalFile {
    finished: PendingRestoreJournal,
}

/// Parse a journal file in either shape. A finished journal comes back with
/// status `finished`.
pub(crate) fn parse_journal_file(raw: &[u8]) -> Result<PendingRestoreJournal> {
    if let Ok(FinishedJournalFile { finished }) = serde_json::from_slice(raw) {
        // Only the finish step writes this shape, always with status
        // `finished`. Anything else is corrupt: reading it as finished would
        // skip a replay the deployment may need.
        ensure!(
            finished.status == JOURNAL_FINISHED,
            "corrupt pending restore recovery journal: wrapped journal has status {:?}",
            finished.status
        );
        return Ok(finished);
    }
    let journal: PendingRestoreJournal =
        serde_json::from_slice(raw).context("corrupt pending restore recovery journal")?;
    // A finished journal is always wrapped; a bare one that says `finished`
    // is corrupt, and reading it as finished would skip a needed replay.
    ensure!(
        journal.status != JOURNAL_FINISHED,
        "corrupt pending restore recovery journal: a bare journal cannot be finished"
    );
    Ok(journal)
}

/// Persistent directory for verified pre-restore recovery snapshots and the
/// durable restore journal so an interrupted restore survives process restart.
pub fn persistent_recovery_dir(db_path: &Path, log_dir: &Path) -> std::path::PathBuf {
    let base = db_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| {
            if !log_dir.as_os_str().is_empty() {
                log_dir
            } else {
                Path::new(".")
            }
        });
    let dir = base.join("jmodguard-backup-recovery");
    let _ = std::fs::create_dir_all(&dir);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    dir
}

fn write_pending_journal(dir: &Path, journal: &PendingRestoreJournal) -> Result<()> {
    write_journal_file(dir, journal)
}

/// Write a journal file (tmp file, rename, sync) in the given on-disk shape.
fn write_journal_file(dir: &Path, journal: &impl serde::Serialize) -> Result<()> {
    use std::io::Write as _;
    let tmp = dir.join("pending-restore.json.tmp");
    let final_path = dir.join(PENDING_RESTORE_JOURNAL_FILE);
    let bytes = serde_json::to_vec_pretty(journal)?;
    let mut file = create_private_file(&tmp)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    drop(file);
    #[cfg(test)]
    if RESTORE_TEST_HOOKS
        .try_with(|hooks| hooks.fail_journal_write_before_rename)
        .unwrap_or(false)
    {
        let _ = std::fs::remove_file(&tmp);
        anyhow::bail!("injected journal write failure before rename");
    }
    std::fs::rename(&tmp, &final_path)?;
    #[cfg(test)]
    if RESTORE_TEST_HOOKS
        .try_with(|hooks| {
            hooks.fail_journal_write_sync
                || hooks
                    .fail_journal_write_sync_once
                    .swap(false, std::sync::atomic::Ordering::SeqCst)
        })
        .unwrap_or(false)
    {
        anyhow::bail!("injected journal directory sync failure");
    }
    sync_dir(dir)?;
    // The recovery directory may itself be new: make its own entry durable.
    if let Some(parent) = dir.parent()
        && !parent.as_os_str().is_empty()
    {
        sync_dir(parent)?;
    }
    Ok(())
}

/// Test-only: record the core restore_fence value the first time a core row
/// batch is about to be written under the current hooks.
#[cfg(test)]
async fn probe_fence_at_core_rows(conn: &libsql::Connection) {
    let Ok(slot) = RESTORE_TEST_HOOKS.try_with(|hooks| hooks.fence_at_core_rows.clone()) else {
        return;
    };
    probe_fence_into(conn, slot).await;
}

/// Test-only: record the core restore_fence value into `slot` once.
#[cfg(test)]
async fn probe_fence_into(
    conn: &libsql::Connection,
    slot: std::sync::Arc<parking_lot::Mutex<Option<String>>>,
) {
    if slot.lock().is_some() {
        return;
    }
    let fence = match conn
        .query("SELECT value FROM meta WHERE key = 'restore_fence'", ())
        .await
    {
        Ok(mut rows) => rows
            .next()
            .await
            .ok()
            .flatten()
            .and_then(|row| row.get::<String>(0).ok()),
        Err(_) => None,
    };
    *slot.lock() = Some(fence.unwrap_or_default());
}

/// Record one journal finish step for tests that check their order.
#[cfg(test)]
fn record_journal_step(step: &'static str) {
    let _ = RESTORE_TEST_HOOKS.try_with(|hooks| hooks.journal_steps.lock().push(step));
}

/// Arm `meta.restore_fence` through the core handle, bounded like every other
/// backup statement so a stalled database cannot hang a rollback or recovery.
async fn arm_restore_fence(core: &Db, owner: &str) -> Result<()> {
    tokio::time::timeout(
        super::sql::BACKUP_OP_TIMEOUT,
        core.set_restore_fence(owner, true),
    )
    .await
    .map_err(|_| anyhow::anyhow!("arming restore_fence timed out"))?
}

/// Status of a journal whose restore, rollback or startup recovery finished.
/// Startup never replays a finished journal: it only clears restore_fence and
/// removes the journal, because writes accepted after the fence clear must
/// survive.
const JOURNAL_FINISHED: &str = "finished";

/// Rewrite the journal with status `finished` (tmp file, rename, sync).
fn mark_journal_finished(dir: &Path, journal: &PendingRestoreJournal) -> Result<()> {
    #[cfg(test)]
    if RESTORE_TEST_HOOKS
        .try_with(|hooks| hooks.fail_journal_finish)
        .unwrap_or(false)
    {
        anyhow::bail!("injected failure marking the restore journal finished");
    }
    let finished = FinishedJournalFile {
        finished: PendingRestoreJournal {
            status: JOURNAL_FINISHED.to_owned(),
            ..journal.clone()
        },
    };
    write_journal_file(dir, &finished)?;
    #[cfg(test)]
    record_journal_step("finished");
    Ok(())
}

/// Clear restore_fence through the core handle, retried once.
async fn clear_restore_fence(core: &Db, owner: &str) -> Result<()> {
    let mut last = None;
    for attempt in 1..=2 {
        match tokio::time::timeout(
            super::sql::BACKUP_OP_TIMEOUT,
            core.set_restore_fence(owner, false),
        )
        .await
        {
            Ok(Ok(())) => {
                last = None;
                break;
            }
            Ok(Err(error)) => {
                tracing::warn!(attempt, "could not clear restore_fence: {error:#}");
                last = Some(error);
            }
            Err(_) => {
                tracing::warn!(attempt, "clearing restore_fence timed out");
                last = Some(anyhow::anyhow!("clearing restore_fence timed out"));
            }
        }
    }
    #[cfg(test)]
    if RESTORE_TEST_HOOKS
        .try_with(|hooks| hooks.fail_fence_clear_after_commit)
        .unwrap_or(false)
    {
        last = Some(anyhow::anyhow!(
            "injected restore_fence clear failure after commit"
        ));
    }
    match last {
        None => {
            #[cfg(test)]
            record_journal_step("fence cleared");
            Ok(())
        }
        Some(error) => Err(error),
    }
}

/// Finish a journal once its restore, rollback or startup recovery is done:
/// arm restore_fence, mark the journal finished, clear the fence, remove the
/// journal. Bootstrap cleared the fence for guild finalization; re-arming it
/// first means no write lands while the journal still calls for a replay.
/// Once the journal is marked finished nothing replays it, and it stays until
/// the fence is cleared, so a failed clear or removal leaves the next start a
/// journal to finish instead of a fence with no journal. If the arm fails the
/// mark still runs (a finished journal strands no replay); if the mark then
/// fails too, the arm is retried once.
async fn finish_journal_fenced(
    core: &Db,
    dir: &Path,
    journal: &PendingRestoreJournal,
) -> Result<()> {
    let armed = arm_restore_fence(core, &journal.id).await;
    #[cfg(test)]
    let armed = if RESTORE_TEST_HOOKS
        .try_with(|hooks| {
            hooks
                .fail_first_journal_arm
                .swap(false, std::sync::atomic::Ordering::SeqCst)
        })
        .unwrap_or(false)
    {
        core.set_restore_fence(&journal.id, false).await?;
        Err(anyhow::anyhow!("injected restore_fence arm failure"))
    } else {
        armed
    };
    if let Err(error) = &armed {
        tracing::error!(
            "could not arm restore_fence before finishing the restore journal: {error:#}"
        );
    }
    #[cfg(test)]
    if let Ok(slot) = RESTORE_TEST_HOOKS.try_with(|hooks| hooks.fence_at_journal_clear.clone())
        && let Ok(conn) = core.raw_database().connect()
    {
        probe_fence_into(&conn, slot).await;
    }
    if let Err(error) = mark_journal_finished(dir, journal) {
        if armed.is_err()
            && let Err(arm_error) = arm_restore_fence(core, &journal.id).await
        {
            tracing::error!(
                "could not arm restore_fence after failing to finish the restore journal: {arm_error:#}"
            );
        }
        return Err(error.context(
            "the recovery journal could not be marked finished, so the next start replays the pre-restore backup",
        ));
    }
    clear_restore_fence(core, &journal.id).await.context(
        "the recovery journal is marked finished, but restore_fence could not be cleared; the next start clears it",
    )?;
    remove_finished_journal(dir);
    Ok(())
}

/// Remove a finished journal once the fence is clear. The deployment is
/// consistent and nothing replays a finished journal, so a failed removal (or
/// a removal whose sync failed) is only logged. Reporting it would make
/// callers re-arm the fence, and if the unlink did land the next start would
/// find no journal to clear that fence. The next start or restore removes or
/// replaces a finished journal left behind.
fn remove_finished_journal(dir: &Path) {
    if let Err(error) = clear_pending_journal(dir) {
        tracing::warn!(
            "the finished restore journal could not be removed; the next start or restore removes it: {error:#}"
        );
    }
}

/// Startup found a finished journal: its restore is complete, so clear the
/// fence a failed finish left armed, then remove the journal.
async fn complete_finished_journal(core: &Db, dir: &Path, owner: &str) -> Result<()> {
    clear_restore_fence(core, owner).await.context(
        "could not clear restore_fence for a finished restore journal; refusing to start",
    )?;
    remove_finished_journal(dir);
    Ok(())
}

/// Before-open recovery found no live writer generation to keep (it recreated
/// a missing core `meta`, now or in an earlier attempt that stopped early). Take the one recorded in the pre-restore backup
/// (the live value just before the restore): guild stores keep their writer
/// epochs, and a bot that claimed generation 1 on an empty `meta` would be
/// refused by any store already past it.
async fn restore_archived_writer_generation(
    conn: &libsql::Connection,
    batch: &DbRowBatch,
) -> Result<()> {
    let (Some(key_idx), Some(value_idx)) = (
        batch.columns.iter().position(|c| c == "key"),
        batch.columns.iter().position(|c| c == "value"),
    ) else {
        return Ok(());
    };
    for row in &batch.rows {
        if let (
            Some(super::format::SqlTypedValue::Text(key)),
            Some(super::format::SqlTypedValue::Text(value)),
        ) = (row.get(key_idx), row.get(value_idx))
            && key == "active_bot_generation"
        {
            tokio::time::timeout(
                super::sql::BACKUP_OP_TIMEOUT,
                conn.execute(
                    "INSERT INTO meta (key, value) VALUES ('active_bot_generation', ?1)
                     ON CONFLICT(key) DO NOTHING",
                    libsql::params![value.as_str()],
                ),
            )
            .await
            .map_err(|_| anyhow::anyhow!("restoring active_bot_generation timed out"))?
            .context("failed to restore active_bot_generation after recreating core meta")?;
        }
    }
    Ok(())
}

/// Whether core `meta` holds an `active_bot_generation` row.
async fn raw_has_writer_generation(conn: &libsql::Connection) -> Result<bool> {
    // One bound covers the query and the row fetch: a remote row read can
    // stall as well as the statement.
    tokio::time::timeout(super::sql::BACKUP_OP_TIMEOUT, async {
        let mut rows = conn
            .query("SELECT 1 FROM meta WHERE key = 'active_bot_generation'", ())
            .await?;
        Ok::<bool, libsql::Error>(rows.next().await?.is_some())
    })
    .await
    .map_err(|_| anyhow::anyhow!("reading active_bot_generation timed out"))?
    .context("failed to read active_bot_generation before startup restore recovery")
}

/// Arm `meta.restore_fence` through a raw libSQL connection.
async fn arm_raw_restore_fence(conn: &libsql::Connection) -> Result<()> {
    tokio::time::timeout(
        super::sql::BACKUP_OP_TIMEOUT,
        conn.execute(
            "INSERT INTO meta (key, value) VALUES ('restore_fence', '1')
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            (),
        ),
    )
    .await
    .map_err(|_| anyhow::anyhow!("arming restore_fence timed out"))??;
    Ok(())
}

/// Startup first fences even corrupt journals. Once parsed, bind the
/// original job to a legacy or newly recreated barrier. Never take over
/// another backup's reservation, including during the bootstrap window.
async fn claim_journal_fence(conn: &libsql::Connection, owner: &str) -> Result<()> {
    ensure!(
        !owner.starts_with("export:"),
        "invalid restore journal owner"
    );
    let changed = tokio::time::timeout(
        super::sql::BACKUP_OP_TIMEOUT,
        conn.execute(
            "INSERT INTO meta (key, value)
             SELECT 'restore_fence_owner', ?1
             WHERE (SELECT value FROM meta WHERE key='restore_fence')='1'
             ON CONFLICT(key) DO UPDATE SET value=excluded.value WHERE meta.value=excluded.value",
            libsql::params![owner],
        ),
    )
    .await
    .map_err(|_| anyhow::anyhow!("claiming restore_fence timed out"))??;
    ensure!(changed == 1, "restore journal does not own this fence");
    Ok(())
}

/// Fence owner for an export pause: the pausing bot and a digest of the
/// API's pause token, so readers of core meta and archives never see it.
pub fn export_pause_owner(instance: &str, pause_id: &str) -> String {
    format!(
        "export:{instance}:{}",
        super::crypto::sha256_hex(pause_id.as_bytes())
    )
}

/// The bot named by an [`export_pause_owner`]. API-local, restore, legacy
/// and malformed owners name none.
fn export_pause_bot(owner: &str) -> Option<&str> {
    let (instance, digest) = owner.strip_prefix("export:")?.split_once(':')?;
    let hex = |raw: &str, len| raw.len() == len && raw.bytes().all(|b| b.is_ascii_hexdigit());
    (hex(instance, 32) && hex(digest, 64)).then_some(instance)
}

/// What startup did with an export pause fence.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ExportFence {
    /// No bot export pause holds the fence.
    Untouched,
    Released,
    /// The pausing bot holds the writer lease until this time (ms).
    Held(i64),
}

/// Release an export pause whose bot no longer holds the writer lease. A
/// paused bot keeps renewing its lease and ends its own pause by a deadline,
/// so only a bot that exited leaves one. The delete rechecks owner and lease
/// in one statement.
pub(crate) async fn release_abandoned_export_fence(
    conn: &libsql::Connection,
    now_ms: i64,
) -> Result<ExportFence> {
    let (owner, lease) = tokio::time::timeout(super::sql::BACKUP_OP_TIMEOUT, async {
        let mut rows = conn
            .query(
                "SELECT (SELECT value FROM meta WHERE key = 'restore_fence_owner'),
                        (SELECT value FROM meta WHERE key = 'active_bot_lease')",
                (),
            )
            .await?;
        let Some(row) = rows.next().await? else {
            return Ok((None, None));
        };
        Ok::<_, libsql::Error>((row.get::<Option<String>>(0)?, row.get::<Option<String>>(1)?))
    })
    .await
    .map_err(|_| anyhow::anyhow!("reading the export pause owner timed out"))??;
    let Some(instance) = owner.as_deref().and_then(export_pause_bot) else {
        return Ok(ExportFence::Untouched);
    };
    if let Some((holder, expires)) = lease.as_deref().and_then(|value| value.rsplit_once(' '))
        && holder == instance
        && let Ok(expires) = expires.parse::<i64>()
        && expires > now_ms
    {
        return Ok(ExportFence::Held(expires));
    }
    let released = tokio::time::timeout(
        super::sql::BACKUP_OP_TIMEOUT,
        conn.execute(
            "DELETE FROM meta WHERE key IN ('restore_fence', 'restore_fence_owner')
               AND (SELECT value FROM meta WHERE key = 'restore_fence_owner') = ?1
               AND NOT EXISTS (SELECT 1 FROM meta WHERE key = 'active_bot_lease'
                     AND substr(value, 1, 33) = ?2
                     AND CAST(substr(value, 34) AS INTEGER) > ?3)",
            libsql::params![owner.clone(), format!("{instance} "), now_ms],
        ),
    )
    .await
    .map_err(|_| anyhow::anyhow!("releasing the export pause timed out"))??;
    Ok(if released > 0 {
        ExportFence::Released
    } else {
        ExportFence::Untouched
    })
}

/// Before the database opens, release an export pause left by a bot that
/// exited. A bot restarted at once first waits out the old lease (at most
/// one TTL); a pausing bot still renewing it is left to end its own pause.
async fn release_abandoned_export_pause(conn: &libsql::Connection) -> Result<bool> {
    let mut waited = false;
    loop {
        let now_ms = chrono::Utc::now().timestamp_millis();
        match release_abandoned_export_fence(conn, now_ms).await? {
            ExportFence::Untouched => return Ok(false),
            ExportFence::Released => {
                tracing::warn!(
                    "released the write pause of a backup export whose bot exited; that export did not finish"
                );
                return Ok(true);
            }
            ExportFence::Held(expires) if !waited => {
                waited = true;
                let wait_ms = expires
                    .saturating_sub(now_ms)
                    .clamp(0, crate::db::ACTIVE_BOT_LEASE_TTL_MS)
                    + 1_000;
                tracing::warn!(
                    wait_ms,
                    "a backup export paused writes; waiting for its bot's writer lease to expire"
                );
                tokio::time::sleep(std::time::Duration::from_millis(wait_ms.unsigned_abs())).await;
            }
            ExportFence::Held(_) => {
                tracing::warn!(
                    "the bot that paused writes for a backup export still holds the writer lease"
                );
                return Ok(false);
            }
        }
    }
}

/// Raw core handle for recovery before `Db::open`.
async fn open_core_raw(db_cfg: &crate::config::DbConfig) -> Result<libsql::Database> {
    if db_cfg.url.trim().is_empty() {
        libsql::Builder::new_local(db_cfg.path.clone())
            .build()
            .await
            .context("failed opening local core DB for startup restore recovery")
    } else {
        libsql::Builder::new_remote(db_cfg.url.clone(), db_cfg.token.clone())
            .connector(crate::remote_https::https_connector())
            .build()
            .await
            .context("failed connecting to remote core DB for startup restore recovery")
    }
}

/// Clear `meta.restore_fence` through a raw libSQL connection, retried once.
async fn clear_raw_restore_fence(conn: &libsql::Connection, owner: &str) -> Result<()> {
    let mut last = None;
    for attempt in 1..=2 {
        match tokio::time::timeout(
            super::sql::BACKUP_OP_TIMEOUT,
            crate::db::set_raw_restore_fence(conn, owner, false),
        )
        .await
        {
            Ok(Ok(_)) => {
                last = None;
                break;
            }
            Ok(Err(error)) => {
                tracing::warn!(attempt, "could not clear restore_fence: {error:#}");
                last = Some(error);
            }
            Err(_) => {
                tracing::warn!(attempt, "clearing restore_fence timed out");
                last = Some(anyhow::anyhow!("clearing restore_fence timed out"));
            }
        }
    }
    #[cfg(test)]
    if RESTORE_TEST_HOOKS
        .try_with(|hooks| hooks.fail_fence_clear_after_commit)
        .unwrap_or(false)
    {
        last = Some(anyhow::anyhow!(
            "injected restore_fence clear failure after commit"
        ));
    }
    match last {
        None => {
            #[cfg(test)]
            record_journal_step("fence cleared");
            Ok(())
        }
        Some(error) => Err(error),
    }
}

/// Remove the pending-restore journal. A journal that is already gone is fine;
/// any other failure leaves it in place, and the next start would replay the
/// pre-restore backup from it.
fn clear_pending_journal(dir: &Path) -> std::io::Result<()> {
    #[cfg(test)]
    if RESTORE_TEST_HOOKS
        .try_with(|hooks| hooks.fail_journal_clear)
        .unwrap_or(false)
    {
        return Err(std::io::Error::other("injected journal removal failure"));
    }
    #[cfg(test)]
    record_journal_step("removed");
    match std::fs::remove_file(dir.join(PENDING_RESTORE_JOURNAL_FILE)) {
        // Already gone, possibly by an earlier unlink whose sync failed: sync
        // now so that removal is durable too.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        other => other?,
    }
    #[cfg(test)]
    if RESTORE_TEST_HOOKS
        .try_with(|hooks| hooks.fail_journal_clear_sync)
        .unwrap_or(false)
    {
        return Err(std::io::Error::other(
            "injected journal removal sync failure",
        ));
    }
    // Make the unlink durable, so the journal cannot reappear after power loss.
    sync_dir(dir)
}

/// Startup found no journal: make sure that absence is durable, since an
/// earlier removal may have failed to sync, before serving.
fn confirm_no_pending_journal(recovery_dir: &Path) -> Result<()> {
    match std::fs::metadata(recovery_dir) {
        Ok(metadata) if metadata.is_dir() => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Ok(_) => anyhow::bail!(
            "restore recovery path {} is not a directory; refusing to start",
            recovery_dir.display()
        ),
        Err(error) => {
            return Err(anyhow::Error::new(error).context(format!(
                "cannot inspect restore recovery directory {}; refusing to start",
                recovery_dir.display()
            )));
        }
    }
    sync_dir(recovery_dir).with_context(|| {
        format!(
            "failed to sync restore recovery directory {}",
            recovery_dir.display()
        )
    })
}

/// Whether a pending-restore journal exists. An error checking (for example
/// a permission change) fails startup closed rather than reading as "none",
/// which would serve a partially restored database.
fn pending_journal_exists(journal_path: &Path) -> Result<bool> {
    journal_path.try_exists().with_context(|| {
        format!(
            "cannot check for restore recovery journal {}; refusing to start",
            journal_path.display()
        )
    })
}

/// The directory holding a restore's journal: the pre-restore backup's own
/// directory. A bare file name has an empty parent, which names no directory
/// to open or sync, so it means the current directory.
pub(crate) fn journal_dir_of(pre_restore_path: &Path) -> &Path {
    match pre_restore_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

/// Flush a directory entry change (create, rename, unlink) to disk.
fn sync_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        File::open(dir)?.sync_all()?;
    }
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

#[derive(Debug)]
pub enum RestoreApplyError {
    /// Refused before any live database or evidence mutation took place.
    RejectedBeforeMutation(anyhow::Error),
    /// Replay failed after mutation began, but automatic rollback from the
    /// verified pre-restore snapshot succeeded and live data is confirmed intact.
    RolledBack {
        cause: String,
        pre_restore_backup: Box<ExportArtifactSummary>,
    },
    /// Replay failed and automatic rollback could not complete: either the
    /// rollback replay failed, or the fence could not be re-armed so the
    /// rollback was not started. The deployment must remain in maintenance
    /// mode until startup recovery or the owner restores it.
    RollbackFailed {
        cause: String,
        rollback_error: String,
        pre_restore_backup: Box<ExportArtifactSummary>,
    },
    /// The restore was applied (`cause` is `None`) or failed and was rolled
    /// back (`cause` is `Some`), but its pending-restore journal could not be
    /// finished (or, for a refused restore, removed). `journal_error` says
    /// what the next start does with it: replay the pre-restore backup, or
    /// only clear the fence and remove a finished journal (or, for a refused
    /// restore whose journal could not be written back, that the fence must
    /// be cleared by hand). Until then the deployment stays in maintenance.
    JournalNotCleared {
        cause: Option<String>,
        journal_error: String,
        pre_restore_backup: Box<ExportArtifactSummary>,
    },
    /// Refused before any change because an earlier restore's journal is
    /// still pending (or its presence could not be checked). That restore
    /// still needs recovery: the deployment stays in maintenance with the
    /// fence armed, or the next start would replay its pre-restore backup
    /// over writes accepted meanwhile.
    EarlierRestorePending(anyhow::Error),
}

impl RestoreApplyError {
    pub fn pre_restore_backup(&self) -> Option<&ExportArtifactSummary> {
        match self {
            Self::RejectedBeforeMutation(_) | Self::EarlierRestorePending(_) => None,
            Self::RolledBack {
                pre_restore_backup, ..
            }
            | Self::RollbackFailed {
                pre_restore_backup, ..
            }
            | Self::JournalNotCleared {
                pre_restore_backup, ..
            } => Some(pre_restore_backup.as_ref()),
        }
    }

    pub fn requires_manual_recovery(&self) -> bool {
        matches!(
            self,
            Self::RollbackFailed { .. }
                | Self::JournalNotCleared { .. }
                | Self::EarlierRestorePending(_)
        )
    }
}

impl std::fmt::Display for RestoreApplyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RejectedBeforeMutation(err) => write!(f, "{err:#}"),
            Self::EarlierRestorePending(err) => write!(
                f,
                "{err:#}; this restore changed nothing, and the deployment remains in maintenance mode"
            ),
            Self::RolledBack { cause, .. } => write!(
                f,
                "restore failed ({cause}); automatic rollback from pre-restore backup succeeded and live data was restored"
            ),
            Self::RollbackFailed {
                cause,
                rollback_error,
                ..
            } => write!(
                f,
                "restore failed ({cause}) and automatic rollback could not complete ({rollback_error}); deployment remains in maintenance mode — download the pre-restore backup for manual recovery"
            ),
            Self::JournalNotCleared {
                cause,
                journal_error,
                ..
            } => {
                match cause {
                    None => write!(f, "restore was applied")?,
                    Some(cause) => write!(
                        f,
                        "restore failed ({cause}) and the live deployment has its pre-restore content"
                    )?,
                }
                write!(
                    f,
                    ", but its recovery journal could not be completed ({journal_error}); the deployment remains in maintenance mode"
                )
            }
        }
    }
}

impl std::error::Error for RestoreApplyError {}

#[derive(Debug, Clone)]
pub struct RestoreApplyOutcome {
    pub pre_restore_backup: ExportArtifactSummary,
    pub restored_core_version: i64,
    pub restored_guild_versions: BTreeMap<String, i64>,
    pub archive_sha256: String,
    pub evidence_restored: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestorePhase {
    Validating,
    PreRestoreBackup,
    ApplyingDatabases,
    ApplyingEvidence,
    Bootstrapping,
    RollingBack,
    Complete,
}

/// Parameters for [`apply_restore_to_deployment`].
pub struct RestoreOptions<'a> {
    pub fence_owner: &'a str,
    pub archive_path: &'a Path,
    pub pre_restore_path: &'a Path,
    pub password: Option<&'a str>,
    pub default_prefix: &'a str,
    pub retention_days: u32,
}

struct ArchiveApplyConfig<'a> {
    fence_owner: &'a str,
    archive_path: &'a Path,
    password: Option<&'a str>,
    default_prefix: &'a str,
    retention_days: u32,
}

/// Apply a verified archive to the live deployment during maintenance.
///
/// The caller must arm `restore_fence` for this job first and clear it on
/// plain refusal. The engine clears it on success and completed rollback.
/// Manual recovery errors must leave the fence armed for startup.
///
/// The job owner doubles as the journal ID so recovery can complete only
/// this job's fence, including after a bot restart.
///
/// 1. Re-validates the archive and compatibility before any live mutation.
/// 2. Snapshots live `backup_audit_log` rows and live evidence keys.
/// 3. Takes and verifies an automatic pre-restore backup to `pre_restore_path`
///    and persists `pending-restore.json` before the first destructive write.
/// 4. Applies core, every guild store, and evidence from the archive.
/// 5. Runs the normal core & guild migrate/bootstrap paths, merges preserved
///    audit history, and cleans up orphaned live-only evidence objects when
///    restoring an archive that includes evidence.
/// 6. On any failure after the pre-restore backup, re-arms the fence and
///    replays the verified pre-restore backup, returning typed status that
///    always preserves the verified pre-restore backup summary. If the fence
///    cannot be re-armed the replay is not started (`RollbackFailed`), and
///    startup recovery replays it from the journal.
pub async fn apply_restore_to_deployment<F>(
    core: &Db,
    tenant: &TenantRuntime,
    options: RestoreOptions<'_>,
    mut on_phase: F,
) -> std::result::Result<RestoreApplyOutcome, RestoreApplyError>
where
    F: FnMut(RestorePhase, &str),
{
    let RestoreOptions {
        fence_owner,
        archive_path,
        pre_restore_path,
        password,
        default_prefix,
        retention_days,
    } = options;
    if core.is_read_only() {
        return Err(RestoreApplyError::RejectedBeforeMutation(anyhow::anyhow!(
            "cannot apply restore directly on a read-only database handle"
        )));
    }

    // A pending journal belongs to an earlier restore that still needs
    // recovery. A new restore would take its pre-restore backup of the
    // partially restored state and replace that journal, losing the original
    // recovery point.
    let journal_dir = journal_dir_of(pre_restore_path);
    let pending_journal = journal_dir.join(PENDING_RESTORE_JOURNAL_FILE);
    match pending_journal_exists(&pending_journal) {
        Ok(false) => {}
        Ok(true) => {
            // A finished journal (its fence clear succeeded, only the removal
            // failed) needs no recovery: nothing replays it, and this
            // restore's own journal replaces it.
            let finished = std::fs::read(&pending_journal)
                .map_err(anyhow::Error::from)
                .and_then(|raw| parse_journal_file(&raw))
                .is_ok_and(|journal| journal.status == JOURNAL_FINISHED);
            if !finished {
                return Err(RestoreApplyError::EarlierRestorePending(anyhow::anyhow!(
                    "an earlier restore still needs recovery (journal {}); restart to run startup recovery or restore its pre-restore backup first",
                    pending_journal.display()
                )));
            }
        }
        Err(error) => return Err(RestoreApplyError::EarlierRestorePending(error)),
    }

    // 1. Validate archive + compatibility BEFORE any live mutation.
    on_phase(
        RestorePhase::Validating,
        "Validating backup archive and schema compatibility",
    );
    let preview = preview_restore_archive(core, tenant, archive_path, password)
        .await
        .map_err(RestoreApplyError::RejectedBeforeMutation)?;
    if !preview.compatible {
        return Err(RestoreApplyError::RejectedBeforeMutation(anyhow::anyhow!(
            "{}",
            preview.refusal_reason.unwrap_or_else(|| {
                "backup archive is not compatible with this deployment".to_owned()
            })
        )));
    }

    // Replay runs only behind the durable fence. It blocks receipt-gated writes
    // and the lease renewal CAS in every process until bootstrap clears it.
    // Callers arm it when they enter maintenance; refuse if that did not land.
    let fenced = tokio::time::timeout(
        super::sql::BACKUP_OP_TIMEOUT,
        core.owns_restore_fence(fence_owner),
    )
    .await
    .unwrap_or_else(|_| Err(anyhow::anyhow!("confirming restore_fence timed out")));
    match fenced {
        Ok(true) if fence_owner.starts_with("restore:") => {}
        Ok(_) => {
            return Err(RestoreApplyError::RejectedBeforeMutation(anyhow::anyhow!(
                "restore_fence is not armed; refusing to replay outside maintenance"
            )));
        }
        Err(error) => {
            return Err(RestoreApplyError::RejectedBeforeMutation(
                error.context("failed to confirm restore_fence before restore"),
            ));
        }
    }

    // Preserve FULL live backup/restore audit history (including the preview entry
    // for this restore) and fail closed if the snapshot read fails.
    let preserved_audit = crate::db::list_all_backup_audit(core)
        .await
        .context("failed to snapshot live backup_audit_log before restore")
        .map_err(RestoreApplyError::RejectedBeforeMutation)?;

    // Snapshot the set of existing evidence object keys before restore so we can
    // clean up newly written keys on rollback AND orphaned live-only keys on
    // successful older restore (when the archive includes evidence).
    let mut pre_existing_evidence_keys: HashSet<String> = HashSet::new();
    // A store whose existing keys cannot be listed refuses the restore: a
    // rollback would otherwise treat its pre-existing objects as new and delete them.
    // Without evidence in the archive, or with evidence disabled here (the
    // preview refuses an archive with evidence objects then), nothing is
    // written or cleaned up, so the snapshot is not needed.
    let evidence_stores = if preview.evidence.included && tenant.evidence_enabled() {
        tenant.configured_stores()
    } else {
        Vec::new()
    };
    for reg in evidence_stores {
        let journal = async {
            let (db, _) = tenant.open_store_raw_for_backup(reg.id(), true).await?;
            let conn = db.connect()?;
            list_available_evidence_journal(&conn).await
        }
        .await
        .with_context(|| {
            format!(
                "failed to list existing evidence in guild store {} before restore",
                reg.id().as_str()
            )
        })
        .map_err(RestoreApplyError::RejectedBeforeMutation)?;
        for item in journal {
            pre_existing_evidence_keys.insert(item.object_key);
        }
    }

    // 2. Take mandatory verified automatic pre-restore backup (unencrypted server-side
    //    snapshot kept downloadable for owner recovery).
    on_phase(
        RestorePhase::PreRestoreBackup,
        "Creating and verifying automatic pre-restore backup",
    );
    let pre_restore = export_deployment_to_file(
        core,
        tenant,
        pre_restore_path,
        ExportOptions {
            include_evidence: true,
            password: None,
        },
    )
    .await
    .context("automatic pre-restore backup failed; live deployment was left untouched")
    .map_err(RestoreApplyError::RejectedBeforeMutation)?;

    // Independently verify the pre-restore archive before touching any live data!
    let pre_path_verify = pre_restore_path.to_path_buf();
    tokio::task::spawn_blocking(move || verify_archive_file(&pre_path_verify, None))
        .await
        .map_err(|e| RestoreApplyError::RejectedBeforeMutation(e.into()))?
        .context(
            "automatic pre-restore backup verification failed; live deployment was left untouched",
        )
        .map_err(RestoreApplyError::RejectedBeforeMutation)?;

    // Persist durable recovery journal outside the replayed database before the
    // first destructive DDL commit so a crash/restart recovers cleanly.
    let journal = PendingRestoreJournal {
        id: fence_owner.to_owned(),
        started_at: chrono::Utc::now().timestamp(),
        pre_restore_path: pre_restore_path.to_path_buf(),
        pre_restore_sha256: pre_restore.archive_sha256.clone(),
        status: "applying".to_owned(),
    };
    if let Err(error) = write_pending_journal(journal_dir, &journal) {
        let error = error.context("failed to persist restore recovery journal before apply");
        // The journal may be in place even though the write failed (the rename
        // landed, its sync did not). Left there, the next start would replay the
        // pre-restore backup over writes accepted after this refusal.
        if let Err(journal_error) = clear_pending_journal(journal_dir) {
            // The unlink may have landed with only its sync failing. The
            // fence stays armed for manual recovery, and with no journal the
            // next start would have nothing to clear it with, so write the
            // journal back (whether or not it is still there, so its entry
            // is synced): that start replays this untouched pre-restore
            // backup (nothing was written since, the fence was armed) and
            // clears the fence. The job error says what is on disk.
            let put_back = write_pending_journal(journal_dir, &journal);
            #[cfg(test)]
            let put_back = if RESTORE_TEST_HOOKS
                .try_with(|hooks| hooks.fail_journal_put_back)
                .unwrap_or(false)
            {
                let _ = std::fs::remove_file(&pending_journal);
                Err(anyhow::anyhow!("injected journal put-back failure"))
            } else {
                put_back
            };
            let next_start = match put_back {
                Ok(()) => "the journal was written back, so the next start replays the pre-restore backup and clears restore_fence".to_owned(),
                Err(rewrite_error) => {
                    tracing::warn!(
                        "could not put back the recovery journal of a refused restore: {rewrite_error:#}"
                    );
                    let recheck = pending_journal_exists(&pending_journal);
                    #[cfg(test)]
                    let recheck = if RESTORE_TEST_HOOKS
                        .try_with(|hooks| hooks.fail_journal_recheck)
                        .unwrap_or(false)
                    {
                        Err(anyhow::anyhow!("injected journal check failure"))
                    } else {
                        recheck
                    };
                    match recheck {
                        // Say what the next start does with the journal that
                        // is there: this restore's, or a finished one an
                        // earlier restore could not remove.
                        Ok(true) => match std::fs::read(&pending_journal)
                            .map_err(anyhow::Error::new)
                            .and_then(|raw| parse_journal_file(&raw))
                        {
                            Ok(found) if found.id == journal.id => format!(
                                "the journal {} is on disk but could not be synced, so the next start replays the pre-restore backup and clears restore_fence unless a power loss removes it; if the journal is gone, nothing was changed, so clear restore_fence by hand",
                                pending_journal.display()
                            ),
                            Ok(found) if found.status == JOURNAL_FINISHED => {
                                // Our journal never replaced the finished one.
                                // Only this refused job can release its fence.
                                return Err(RestoreApplyError::RejectedBeforeMutation(error.context(
                                    "an earlier restore's finished journal remains on disk; nothing was changed",
                                )));
                            }
                            _ => format!(
                                "the journal {} on disk is not this restore's or cannot be read; the next start acts on it (and refuses to start if it is corrupt), so check it before clearing restore_fence by hand; nothing was changed",
                                pending_journal.display()
                            ),
                        },
                        Ok(false) => "the journal could not be written back either, so no start can clear restore_fence; nothing was changed, so clear restore_fence by hand".to_owned(),
                        Err(check_error) => format!(
                            "whether the journal {} is on disk could not be checked ({check_error:#}); if it is, the next start replays the pre-restore backup and clears restore_fence; clear restore_fence by hand only if it is not",
                            pending_journal.display()
                        ),
                    }
                }
            };
            return Err(RestoreApplyError::JournalNotCleared {
                cause: Some(format!(
                    "{error:#}; the restore was refused before any change"
                )),
                journal_error: format!("{journal_error}; {next_start}"),
                pre_restore_backup: Box::new(pre_restore),
            });
        }
        return Err(RestoreApplyError::RejectedBeforeMutation(error));
    }

    // 3. Apply archive to core, guild stores, and evidence, then migrate/bootstrap.
    let mut written_evidence_keys: Vec<String> = Vec::new();
    let apply_result = apply_archive_contents(
        core,
        tenant,
        ArchiveApplyConfig {
            fence_owner,
            archive_path,
            password,
            default_prefix,
            retention_days,
        },
        &preserved_audit,
        &mut written_evidence_keys,
        &mut on_phase,
    )
    .await;

    match apply_result {
        Ok(evidence_restored) => {
            // When restoring an archive that includes evidence, remove live-only
            // evidence objects whose journal rows no longer exist after restore
            // (the pre-restore backup still retains them for undo).
            if preview.evidence.included && tenant.evidence_enabled() {
                let mut restored_keys: HashSet<String> =
                    written_evidence_keys.into_iter().collect();
                // A store whose restored evidence cannot be listed skips the
                // cleanup: its live objects would otherwise look orphaned and
                // be deleted. Leftover objects are safe; lost ones are not.
                let mut listing_failure = None;
                for reg in tenant.configured_stores() {
                    let journal = async {
                        #[cfg(test)]
                        if RESTORE_TEST_HOOKS
                            .try_with(|hooks| hooks.fail_post_restore_evidence_listing)
                            .unwrap_or(false)
                        {
                            anyhow::bail!("injected post-restore evidence listing failure");
                        }
                        let (db, _) = tenant.open_store_raw_for_backup(reg.id(), true).await?;
                        let conn = db.connect()?;
                        list_available_evidence_journal(&conn).await
                    }
                    .await;
                    match journal {
                        Ok(journal_rows) => {
                            for item in journal_rows {
                                restored_keys.insert(item.object_key);
                            }
                        }
                        Err(error) => {
                            listing_failure = Some((reg.id().as_str().to_owned(), error));
                            break;
                        }
                    }
                }
                if let Some((store_id, error)) = listing_failure {
                    tracing::warn!(
                        store_id = %store_id,
                        "post-restore orphaned evidence cleanup skipped: could not list restored evidence: {error:#}"
                    );
                } else {
                    for stale_key in pre_existing_evidence_keys.difference(&restored_keys) {
                        if let Err(err) = tenant.delete_evidence_for_rollback(stale_key).await {
                            tracing::warn!(
                                object_key = %stale_key,
                                "post-restore orphaned evidence cleanup deferred: {err:#}"
                            );
                        }
                    }
                }
            }
            if let Err(error) = finish_journal_fenced(core, journal_dir, &journal).await {
                return Err(RestoreApplyError::JournalNotCleared {
                    cause: None,
                    journal_error: format!("{error:#}"),
                    pre_restore_backup: Box::new(pre_restore),
                });
            }
            on_phase(RestorePhase::Complete, "Restore and bootstrap completed");
            let mut guild_versions = BTreeMap::new();
            for s in &preview.guild_stores {
                guild_versions.insert(s.store_id.clone(), guild_data::SCHEMA_VERSION);
            }
            Ok(RestoreApplyOutcome {
                pre_restore_backup: pre_restore,
                restored_core_version: CORE_SCHEMA_VERSION,
                restored_guild_versions: guild_versions,
                archive_sha256: preview.archive_sha256,
                evidence_restored,
            })
        }
        Err(apply_error) => {
            let cause = format!("{apply_error:#}");
            on_phase(
                RestorePhase::RollingBack,
                "Restore failed; rolling back from verified pre-restore backup",
            );
            // Bootstrap deletes restore_fence before the audit merge and guild
            // store migration, so a late failure can arrive unfenced. Re-arm
            // before any rollback write, evidence cleanup included. If that
            // fails, roll back nothing (evidence included): the journal stays
            // as recovery_required and the live database keeps the restored
            // content. Until the next start
            // recovers from the journal, a fence-gated writer in another
            // process can still land (the recovery replay then discards it);
            // the callers try to arm the fence again and report a failure.
            #[cfg(test)]
            let rearmed = if RESTORE_TEST_HOOKS
                .try_with(|hooks| hooks.fail_rollback_rearm)
                .unwrap_or(false)
            {
                Err(anyhow::anyhow!("injected restore_fence re-arm failure"))
            } else {
                arm_restore_fence(core, fence_owner).await
            };
            #[cfg(not(test))]
            let rearmed = arm_restore_fence(core, fence_owner).await;
            if let Err(rearm_error) = rearmed {
                // Nothing is rolled back, evidence included: the live database
                // keeps the restored rows, which reference the evidence the
                // failed restore wrote, and the fence is down.
                if !written_evidence_keys.is_empty() {
                    tracing::warn!(
                        count = written_evidence_keys.len(),
                        "rollback left the evidence objects written by the failed restore in place: restore_fence could not be re-armed"
                    );
                }
                let mut failed_journal = journal;
                failed_journal.status = "recovery_required".to_owned();
                let _ = write_pending_journal(journal_dir, &failed_journal);
                return Err(RestoreApplyError::RollbackFailed {
                    cause,
                    rollback_error: format!(
                        "{:#}",
                        rearm_error.context("failed to re-arm restore_fence before rollback")
                    ),
                    pre_restore_backup: Box::new(pre_restore),
                });
            }
            #[cfg(test)]
            if let Ok(slot) =
                RESTORE_TEST_HOOKS.try_with(|hooks| hooks.fence_at_evidence_rollback.clone())
            {
                *slot.lock() = Some(core.is_restore_fenced().await.unwrap_or(false));
            }
            // Delete any newly written evidence keys that did not exist before restore.
            for key in &written_evidence_keys {
                if !pre_existing_evidence_keys.contains(key)
                    && let Err(error) = tenant.delete_evidence_for_rollback(key).await
                {
                    tracing::warn!(
                        "rollback could not remove evidence object {key} written by the failed restore: {error:#}"
                    );
                }
            }
            #[cfg(test)]
            if let Ok(slot) = RESTORE_TEST_HOOKS.try_with(|hooks| hooks.fence_at_rollback.clone()) {
                *slot.lock() = Some(core.is_restore_fenced().await.unwrap_or(false));
            }
            let mut rollback_keys = Vec::new();
            let rollback_result = apply_archive_contents(
                core,
                tenant,
                ArchiveApplyConfig {
                    fence_owner,
                    archive_path: pre_restore_path,
                    password: None,
                    default_prefix,
                    retention_days,
                },
                &preserved_audit,
                &mut rollback_keys,
                &mut |_, _| {},
            )
            .await;
            match rollback_result {
                Ok(_) => {
                    // A journal left behind would make the next start replay the
                    // pre-restore backup over writes accepted after this.
                    if let Err(error) = finish_journal_fenced(core, journal_dir, &journal).await {
                        return Err(RestoreApplyError::JournalNotCleared {
                            cause: Some(cause),
                            journal_error: format!("{error:#}"),
                            pre_restore_backup: Box::new(pre_restore),
                        });
                    }
                    Err(RestoreApplyError::RolledBack {
                        cause,
                        pre_restore_backup: Box::new(pre_restore),
                    })
                }
                Err(rollback_error) => {
                    let mut failed_journal = journal;
                    failed_journal.status = "recovery_required".to_owned();
                    let _ = write_pending_journal(journal_dir, &failed_journal);
                    // The fence was re-armed before the rollback and replay keeps the
                    // live row; arm it again in case the failed replay lost it.
                    if let Err(error) = arm_restore_fence(core, fence_owner).await {
                        tracing::error!(
                            "failed to keep restore_fence armed after a failed rollback: {error:#}"
                        );
                    }
                    Err(RestoreApplyError::RollbackFailed {
                        cause,
                        rollback_error: format!("{rollback_error:#}"),
                        pre_restore_backup: Box::new(pre_restore),
                    })
                }
            }
        }
    }
}

/// Pre-open crash recovery for bot startup: if `pending-restore.json` exists in
/// `recovery_dir`, a previous process exited mid-replay (possibly after dropping
/// `meta` or committing partial chunks). This verifies the persisted pre-restore
/// backup, replays its core and guild-store SQL directly via raw libSQL handles
/// before `Db::open_with` runs, and clears the journal only after replay succeeds.
/// If recovery fails, startup fails closed so partial data is never served.
pub async fn recover_interrupted_restore_before_open(
    db_cfg: &crate::config::DbConfig,
    stores_cfg: &crate::config::GuildStoresConfig,
    evidence_cfg: &crate::config::EvidenceConfig,
    recovery_dir: &Path,
) -> Result<bool> {
    let journal_path = recovery_dir.join(PENDING_RESTORE_JOURNAL_FILE);
    if !pending_journal_exists(&journal_path)? {
        confirm_no_pending_journal(recovery_dir)?;
        // A new local deployment has no core file yet; the open creates it.
        if db_cfg.url.trim().is_empty() && !db_cfg.path.exists() {
            return Ok(false);
        }
        let released = async {
            release_abandoned_export_pause(&open_core_raw(db_cfg).await?.connect()?).await
        }
        .await;
        // The open still refuses a fence left in place.
        if let Err(error) = released
            && !format!("{error:#}").contains("no such table")
        {
            tracing::warn!("could not check for an export pause left by an exited bot: {error:#}");
        }
        return Ok(false);
    }

    let core_remote = !db_cfg.url.trim().is_empty();
    let core_raw = open_core_raw(db_cfg).await?;
    // Fence other processes before reading the journal, verifying and
    // replaying: any write they made from here on would be replaced by the
    // replay, and an unreadable journal still means one may be needed. Replay keeps the live
    // restore_fence row, so it stays armed until recovery clears it. A restore
    // never drops `meta`; if it is missing anyway (nothing can pass the fence
    // check then either), the core replay creates it and arms the fence before
    // preparing the rest of the core database.
    let mut core_meta_missing = false;
    if let Err(error) = arm_raw_restore_fence(&core_raw.connect()?).await {
        if !error.to_string().contains("no such table: meta") {
            return Err(
                error.context("failed to arm restore_fence before startup restore recovery")
            );
        }
        tracing::warn!(
            "core meta table is missing; startup recovery recreates it and arms restore_fence before the core replay"
        );
        core_meta_missing = true;
    }
    // A missing writer generation is restored from the archive: with `meta`
    // recreated, or left behind by an earlier attempt that recreated `meta`
    // and stopped before restoring the generation.
    let restore_generation =
        core_meta_missing || !raw_has_writer_generation(&core_raw.connect()?).await?;
    let raw = std::fs::read(&journal_path)
        .with_context(|| format!("failed to read {}", journal_path.display()))?;
    let journal = parse_journal_file(&raw)?;
    if !core_meta_missing {
        let conn = core_raw.connect()?;
        // An export could pause only after the finished restore's fence was
        // cleared, so an export fence left by an exited bot is not this
        // journal's. An unfinished journal never releases one.
        let released =
            journal.status == JOURNAL_FINISHED && release_abandoned_export_pause(&conn).await?;
        if !released {
            claim_journal_fence(&conn, &journal.id).await?;
        }
    }
    if journal.status == JOURNAL_FINISHED {
        // The restore (or an earlier recovery) completed; only its fence clear
        // or journal removal failed. Replaying would discard writes accepted
        // after it, so finish it instead.
        tracing::warn!(
            restore_id = %journal.id,
            "completing a finished restore journal before DB open"
        );
        clear_raw_restore_fence(&core_raw.connect()?, &journal.id)
            .await
            .context(
                "could not clear restore_fence for a finished restore journal; refusing to start",
            )?;
        remove_finished_journal(recovery_dir);
        return Ok(false);
    }
    tracing::warn!(
        restore_id = %journal.id,
        status = %journal.status,
        "detected interrupted database restore before DB open; replaying verified pre-restore snapshot"
    );
    #[cfg(test)]
    if let Ok(slot) = RESTORE_TEST_HOOKS.try_with(|hooks| hooks.fence_at_recovery.clone()) {
        // A missing `meta` table reads as no fence.
        let fence = match core_raw
            .connect()?
            .query("SELECT value FROM meta WHERE key = 'restore_fence'", ())
            .await
        {
            Ok(mut rows) => rows
                .next()
                .await
                .ok()
                .flatten()
                .and_then(|row| row.get::<String>(0).ok()),
            Err(_) => None,
        };
        *slot.lock() = fence;
    }

    let pre_path = journal.pre_restore_path.clone();
    let expected_sha = journal.pre_restore_sha256.clone();
    let verified = tokio::task::spawn_blocking(move || verify_archive_file(&pre_path, None))
        .await?
        .context("persisted pre-restore backup failed verification during startup recovery")?;
    ensure!(
        verified.archive_sha256 == expected_sha,
        "persisted pre-restore backup checksum mismatch during startup recovery"
    );

    // Resolve configured guild stores (including those whose ID is discovered from
    // their on-disk/remote `store_identity` row) and validate every archive target
    // against its exact durable store ID before replaying.
    let mut store_specs: HashMap<String, (std::path::PathBuf, String, String)> = HashMap::new();
    for s in &stores_cfg.stores {
        let resolved_id = if !s.id.trim().is_empty() {
            Some(s.id.clone())
        } else {
            let opts = crate::db::guild_data::GuildStoreOptions {
                path: s.path.clone(),
                url: s.url.clone(),
                token: s.token.clone(),
                pool_size: db_cfg.pool_size.max(2),
                read_only: true,
            };
            tokio::task::spawn_blocking(move || {
                crate::db::guild_data::GuildDataStore::existing_registration(opts)
            })
            .await?
            .ok()
            .flatten()
            .map(|reg| reg.id().as_str().to_owned())
        };
        if let Some(id) = resolved_id {
            store_specs.insert(id, (s.path.clone(), s.url.clone(), s.token.clone()));
        }
    }
    let default_guild_path = {
        let mut p = db_cfg.path.as_os_str().to_owned();
        p.push(".guild.db");
        std::path::PathBuf::from(p)
    };
    let has_configured_shared = stores_cfg.stores.iter().any(|s| s.dedicated_guild_id == 0);
    let default_shared_existing_id = if !core_remote && !has_configured_shared {
        let opts = crate::db::guild_data::GuildStoreOptions {
            path: default_guild_path.clone(),
            url: String::new(),
            token: String::new(),
            pool_size: db_cfg.pool_size.max(2),
            read_only: true,
        };
        tokio::task::spawn_blocking(move || {
            crate::db::guild_data::GuildDataStore::existing_registration(opts)
        })
        .await?
        .ok()
        .flatten()
        .map(|reg| reg.id().as_str().to_owned())
    } else {
        None
    };
    let archive_store_policies: HashMap<String, StorePolicyWire> = verified
        .header
        .guild_stores
        .iter()
        .map(|m| (m.store_id.clone(), m.policy.clone()))
        .collect();

    // Open configured evidence backend if archive includes evidence objects.
    #[cfg(unix)]
    let local_evidence = if evidence_cfg.backend == "local"
        && !evidence_cfg.root.as_os_str().is_empty()
        && let Some(sid) = verified.header.evidence_storage_id.as_deref()
        && let Ok(case_id) = crate::db::guild_data::CaseId::try_from(sid.to_owned())
    {
        crate::evidence_transfer::LocalEvidenceStore::open(
            evidence_cfg.root.clone(),
            case_id,
            evidence_cfg.buffer_bytes,
        )
        .ok()
    } else {
        None
    };
    #[cfg(unix)]
    let bunny_evidence = if evidence_cfg.backend == "bunny"
        && let Some(sid) = verified.header.evidence_storage_id.as_deref()
        && let Ok(case_id) = crate::db::guild_data::CaseId::try_from(sid.to_owned())
    {
        crate::bunny_evidence::BunnyEvidenceStore::new(
            case_id,
            &evidence_cfg.bunny.hostname,
            &evidence_cfg.bunny.zone,
            &evidence_cfg.bunny.access_key,
            crate::bunny_evidence::BunnyTransferLimits {
                buffer_bytes: evidence_cfg.buffer_bytes,
                request_timeout: std::time::Duration::from_secs(evidence_cfg.bunny.timeout_secs),
            },
        )
        .ok()
    } else {
        None
    };
    #[cfg(not(unix))]
    let _ = evidence_cfg;

    let file = File::open(&journal.pre_restore_path)
        .context("failed opening verified pre-restore archive")?;
    let mut reader = ArchiveFrameReader::open(BufReader::with_capacity(128 * 1024, file), None)?;

    struct RawRestoreTarget {
        schema: DbSchemaPart,
        _db: Option<libsql::Database>,
        conn: libsql::Connection,
        remote: bool,
        sequences: Vec<(String, i64)>,
    }
    let mut active: Option<RawRestoreTarget> = None;
    let mut active_ev: Option<(EvidenceObjectHeader, Vec<u8>)> = None;

    while let Some((tag, payload)) = reader.next_frame()? {
        match tag {
            TAG_HEADER | TAG_MANIFEST_FOOTER => {}
            TAG_DB_SCHEMA => {
                let schema: DbSchemaPart = serde_json::from_slice(&payload)?;
                let (guild_db, conn, remote) = match &schema.target {
                    DbTarget::Core => (None, core_raw.connect()?, core_remote),
                    DbTarget::GuildStore { store_id } => {
                        if let Some((path, url, token)) = store_specs.get(store_id) {
                            let is_remote = !url.trim().is_empty();
                            let db = if is_remote {
                                libsql::Builder::new_remote(url.clone(), token.clone())
                                    .connector(crate::remote_https::https_connector())
                                    .build()
                                    .await?
                            } else {
                                libsql::Builder::new_local(path.clone()).build().await?
                            };
                            let c = db.connect()?;
                            (Some(db), c, is_remote)
                        } else if !core_remote
                            && !has_configured_shared
                            && matches!(
                                archive_store_policies.get(store_id),
                                Some(StorePolicyWire::Shared)
                            )
                            && default_shared_existing_id
                                .as_deref()
                                .is_none_or(|existing| existing == store_id.as_str())
                        {
                            let db = libsql::Builder::new_local(default_guild_path.clone())
                                .build()
                                .await?;
                            let c = db.connect()?;
                            (Some(db), c, false)
                        } else {
                            bail!(
                                "startup recovery cannot resolve guild store {store_id}; keeping recovery journal"
                            );
                        }
                    }
                };
                if schema.target == DbTarget::Core && core_meta_missing {
                    // Recreate `meta` from the archive's own definition and arm
                    // the fence before any destructive preparation. Prepare
                    // keeps an existing `meta` and its restore_fence row.
                    let meta = schema
                        .tables
                        .iter()
                        .find(|table| table.name == "meta")
                        .context("core recovery archive has no meta table")?;
                    // One transaction: `meta` never exists without its fence row,
                    // which fence-gated writes would otherwise read as clear.
                    let fence_insert = "INSERT INTO meta (key, value) VALUES ('restore_fence', '1') \
                         ON CONFLICT(key) DO UPDATE SET value = excluded.value";
                    #[cfg(test)]
                    let fence_insert = if RESTORE_TEST_HOOKS
                        .try_with(|hooks| hooks.fail_meta_fence_insert)
                        .unwrap_or(false)
                    {
                        "INSERT INTO injected_missing_table (key) VALUES ('restore_fence')"
                    } else {
                        fence_insert
                    };
                    let batch = format!(
                        "{};\n{fence_insert};",
                        meta.sql.trim().trim_end_matches(';')
                    );
                    tokio::time::timeout(
                        super::sql::BACKUP_OP_TIMEOUT,
                        conn.execute_transactional_batch(&batch),
                    )
                    .await
                    .map_err(|_| anyhow::anyhow!("recreating core meta timed out"))?
                    .context(
                        "failed to recreate core meta with restore_fence armed before startup restore recovery",
                    )?;
                    claim_journal_fence(&conn, &journal.id).await?;
                }
                #[cfg(test)]
                if schema.target == DbTarget::Core
                    && let Ok(slot) =
                        RESTORE_TEST_HOOKS.try_with(|hooks| hooks.fence_at_core_prepare.clone())
                {
                    probe_fence_into(&conn, slot).await;
                }
                prepare_database_for_restore(&conn, remote, &schema).await?;
                active = Some(RawRestoreTarget {
                    schema,
                    _db: guild_db,
                    conn,
                    remote,
                    sequences: Vec::new(),
                });
            }
            TAG_DB_ROW_BATCH => {
                let a = active
                    .as_ref()
                    .context("row batch without active startup recovery target")?;
                #[cfg(test)]
                if a.schema.target == DbTarget::Core {
                    probe_fence_at_core_rows(&a.conn).await;
                }
                let batch: DbRowBatch = serde_json::from_slice(&payload)?;
                restore_row_batch(&a.conn, a.remote, &batch).await?;
                if restore_generation && a.schema.target == DbTarget::Core && batch.table == "meta"
                {
                    restore_archived_writer_generation(&a.conn, &batch).await?;
                }
            }
            TAG_DB_SEQUENCES => {
                let a = active
                    .as_mut()
                    .context("sequence frame without active startup recovery target")?;
                let seq: DbSequences = serde_json::from_slice(&payload)?;
                a.sequences = seq.sequences;
            }
            TAG_DB_PART_END => {
                let a = active
                    .take()
                    .context("db part end without active startup recovery target")?;
                finalize_database_restore(&a.conn, a.remote, &a.schema, &a.sequences).await?;
            }
            TAG_EVIDENCE_META => {
                let meta: EvidenceObjectHeader = serde_json::from_slice(&payload)?;
                let cap = usize::try_from(meta.bytes).context("evidence object too large")?;
                active_ev = Some((meta, Vec::with_capacity(cap.min(1024 * 1024))));
            }
            TAG_EVIDENCE_CHUNK => {
                let (_, buf) = active_ev
                    .as_mut()
                    .context("evidence chunk without active startup recovery evidence")?;
                buf.extend_from_slice(&payload);
            }
            TAG_EVIDENCE_END => {
                let (meta, buf) = active_ev
                    .take()
                    .context("evidence end without active startup recovery evidence")?;
                ensure!(
                    buf.len() as u64 == meta.bytes,
                    "startup recovery evidence byte count mismatch for {}",
                    meta.object_key
                );
                #[cfg(unix)]
                {
                    if let Some(ref local) = local_evidence {
                        let local = local.clone();
                        let key = meta.object_key.clone();
                        let sha = meta.sha256.clone();
                        tokio::task::spawn_blocking(move || {
                            local.restore_object_from_backup(&key, &buf, &sha)
                        })
                        .await??;
                    } else if let Some(ref bunny) = bunny_evidence {
                        bunny
                            .restore_object_from_backup(&meta.object_key, buf, &meta.sha256)
                            .await?;
                    } else {
                        bail!(
                            "startup recovery cannot restore archived evidence {} because configured evidence backend is unavailable",
                            meta.object_key
                        );
                    }
                }
            }
            other => bail!("unexpected frame tag 0x{other:02x} during startup recovery"),
        }
    }

    // Finish the journal while the fence is still armed: mark it finished
    // (from then on nothing replays it), clear the fence, remove it. Each
    // failure refuses startup and leaves the next start a journal to act on:
    // an unfinished one is replayed again with the fence armed, a finished one
    // only has its fence cleared and is removed.
    let conn = core_raw.connect()?;
    #[cfg(test)]
    if let Ok(slot) = RESTORE_TEST_HOOKS.try_with(|hooks| hooks.fence_at_journal_clear.clone()) {
        probe_fence_into(&conn, slot).await;
    }
    mark_journal_finished(recovery_dir, &journal).context(
        "startup recovery finished, but its journal could not be marked finished; refusing to start (the next start replays it again)",
    )?;
    clear_raw_restore_fence(&conn, &journal.id).await.context(
        "startup recovery finished, but failed to clear restore_fence; refusing to start (the next start clears it)",
    )?;
    remove_finished_journal(recovery_dir);
    tracing::info!(
        restore_id = %journal.id,
        "startup recovery from verified pre-restore snapshot completed"
    );
    Ok(true)
}

/// Inspect `recovery_dir` during startup for an interrupted restore journal.
/// If present, verifies the persisted pre-restore snapshot, replays it cleanly
/// into core, guild stores, and evidence, runs normal post-restore bootstrap,
/// and clears the journal before ordinary bot traffic begins.
pub async fn recover_interrupted_restore_on_startup(
    core: &Db,
    tenant: &TenantRuntime,
    recovery_dir: &Path,
    default_prefix: &str,
    retention_days: u32,
) -> Result<bool> {
    let journal_path = recovery_dir.join(PENDING_RESTORE_JOURNAL_FILE);
    if !pending_journal_exists(&journal_path)? {
        confirm_no_pending_journal(recovery_dir)?;
        return Ok(false);
    }
    // Fence other processes before reading, verifying and replaying: any write
    // they made from here on would be replaced by the replay, and a journal
    // that cannot be read still means one may be needed.
    ensure!(
        !core.is_read_only(),
        "cannot recover a restore on a read-only database"
    );
    let conn = core.raw_database().connect()?;
    arm_raw_restore_fence(&conn)
        .await
        .context("failed to arm restore_fence before startup restore recovery")?;
    let raw = std::fs::read(&journal_path)
        .with_context(|| format!("failed to read {}", journal_path.display()))?;
    let journal = parse_journal_file(&raw)?;
    claim_journal_fence(&conn, &journal.id).await?;
    if journal.status == JOURNAL_FINISHED {
        tracing::warn!(
            restore_id = %journal.id,
            "completing a finished restore journal on startup"
        );
        complete_finished_journal(core, recovery_dir, &journal.id).await?;
        return Ok(false);
    }
    tracing::warn!(
        restore_id = %journal.id,
        status = %journal.status,
        "detected interrupted database restore on startup; recovering from verified pre-restore backup"
    );
    let pre_path = journal.pre_restore_path.clone();
    let expected_sha = journal.pre_restore_sha256.clone();
    let verified = tokio::task::spawn_blocking(move || verify_archive_file(&pre_path, None))
        .await?
        .context("persisted pre-restore backup failed verification during startup recovery")?;
    ensure!(
        verified.archive_sha256 == expected_sha,
        "persisted pre-restore backup checksum mismatch during startup recovery"
    );
    let mut written = Vec::new();
    let applied = apply_archive_contents(
        core,
        tenant,
        ArchiveApplyConfig {
            fence_owner: &journal.id,
            archive_path: &journal.pre_restore_path,
            password: None,
            default_prefix,
            retention_days,
        },
        &[],
        &mut written,
        &mut |_, _| {},
    )
    .await;
    if let Err(error) = applied {
        // Bootstrap may have cleared the fence before the failure. The journal
        // stays for the next start, so keep other writers out until then.
        if let Err(arm_error) = arm_restore_fence(core, &journal.id).await {
            tracing::error!(
                "could not re-arm restore_fence after a failed startup recovery: {arm_error:#}"
            );
        }
        return Err(error.context("startup recovery from pre-restore backup failed"));
    }
    // Fail startup closed until the journal is finished: an unfinished one is
    // replayed again next start, a finished one only has its fence cleared.
    finish_journal_fenced(core, recovery_dir, &journal)
        .await
        .context(
            "startup recovery finished, but its journal could not be completed; refusing to start",
        )?;
    let _ = crate::db::record_backup_audit(
        core,
        crate::db::BackupAuditInsert {
            created_at: chrono::Utc::now().timestamp(),
            actor_user_id: 0,
            action: crate::db::BackupAuditAction::RestoreFailed,
            core_schema_version: Some(CORE_SCHEMA_VERSION),
            guild_schema_versions: BTreeMap::new(),
            archive_checksum: Some(journal.pre_restore_sha256),
            outcome: crate::db::BackupAuditOutcome::Failed,
            detail: Some(format!(
                "interrupted restore {} automatically recovered from pre-restore backup on startup",
                journal.id
            )),
        },
    )
    .await;
    Ok(true)
}

async fn apply_archive_contents<F>(
    core: &Db,
    tenant: &TenantRuntime,
    config: ArchiveApplyConfig<'_>,
    preserved_audit: &[crate::db::BackupAuditEntry],
    written_evidence_keys: &mut Vec<String>,
    on_phase: &mut F,
) -> Result<u64>
where
    F: FnMut(RestorePhase, &str),
{
    let ArchiveApplyConfig {
        fence_owner,
        archive_path,
        password,
        default_prefix,
        retention_days,
    } = config;
    let file = File::open(archive_path)
        .with_context(|| format!("failed to open archive {}", archive_path.display()))?;
    let mut reader =
        ArchiveFrameReader::open(BufReader::with_capacity(128 * 1024, file), password)?;

    let core_raw = core.raw_database();
    let core_remote = core.is_remote();

    struct ActiveRestoreDb {
        schema: DbSchemaPart,
        // Keep `libsql::Database` alive while `conn` is open for guild stores.
        _guild_db: Option<libsql::Database>,
        conn: libsql::Connection,
        remote: bool,
        sequences: Vec<(String, i64)>,
    }

    let mut active_db: Option<ActiveRestoreDb> = None;
    let mut restored_store_ids: Vec<StoreId> = Vec::new();
    let mut active_ev: Option<(EvidenceObjectHeader, Vec<u8>)> = None;
    let mut evidence_restored = 0u64;

    on_phase(RestorePhase::ApplyingDatabases, "Restoring databases");

    while let Some((tag, payload)) = reader.next_frame()? {
        match tag {
            TAG_HEADER | TAG_MANIFEST_FOOTER => {}
            TAG_DB_SCHEMA => {
                let schema: DbSchemaPart = serde_json::from_slice(&payload)?;
                let (guild_db, conn, remote) = match &schema.target {
                    DbTarget::Core => {
                        let conn = core_raw.connect()?;
                        (None, conn, core_remote)
                    }
                    DbTarget::GuildStore { store_id } => {
                        let parsed_id = StoreId::parse(store_id)?;
                        let (db, is_remote) =
                            tenant.open_store_raw_for_backup(&parsed_id, false).await?;
                        let conn = db.connect()?;
                        restored_store_ids.push(parsed_id);
                        (Some(db), conn, is_remote)
                    }
                };
                prepare_database_for_restore(&conn, remote, &schema).await?;
                active_db = Some(ActiveRestoreDb {
                    schema,
                    _guild_db: guild_db,
                    conn,
                    remote,
                    sequences: Vec::new(),
                });
            }
            TAG_DB_ROW_BATCH => {
                let active = active_db
                    .as_ref()
                    .context("row batch without active restore database")?;
                #[cfg(test)]
                if active.schema.target == DbTarget::Core {
                    probe_fence_at_core_rows(&active.conn).await;
                }
                let batch: DbRowBatch = serde_json::from_slice(&payload)?;
                restore_row_batch(&active.conn, active.remote, &batch).await?;
            }
            TAG_DB_SEQUENCES => {
                let active = active_db
                    .as_mut()
                    .context("sequence frame without active restore database")?;
                let seq: DbSequences = serde_json::from_slice(&payload)?;
                active.sequences = seq.sequences;
            }
            TAG_DB_PART_END => {
                let active = active_db
                    .take()
                    .context("db part end without active restore database")?;
                let is_core = active.schema.target == DbTarget::Core;
                finalize_database_restore(
                    &active.conn,
                    active.remote,
                    &active.schema,
                    &active.sequences,
                )
                .await?;
                // Re-arm restore_fence immediately after core replay so a crash
                // before bootstrap finishes still keeps ordinary writers fenced.
                if is_core {
                    crate::db::set_raw_restore_fence(&active.conn, fence_owner, true).await?;
                }
            }
            TAG_EVIDENCE_META => {
                if evidence_restored == 0 {
                    on_phase(
                        RestorePhase::ApplyingEvidence,
                        "Restoring archived private evidence objects",
                    );
                }
                let meta: EvidenceObjectHeader = serde_json::from_slice(&payload)?;
                let cap = usize::try_from(meta.bytes).context("evidence object too large")?;
                active_ev = Some((meta, Vec::with_capacity(cap.min(1024 * 1024))));
            }
            TAG_EVIDENCE_CHUNK => {
                let (_, buf) = active_ev
                    .as_mut()
                    .context("evidence chunk without active evidence metadata")?;
                buf.extend_from_slice(&payload);
            }
            TAG_EVIDENCE_END => {
                let (meta, buf) = active_ev
                    .take()
                    .context("evidence end without active evidence metadata")?;
                ensure!(
                    buf.len() as u64 == meta.bytes,
                    "evidence byte count mismatch during restore for {}",
                    meta.object_key
                );
                tenant
                    .restore_evidence_from_backup(&meta.object_key, buf, &meta.sha256)
                    .await
                    .with_context(|| {
                        format!("failed to restore evidence object {}", meta.object_key)
                    })?;
                written_evidence_keys.push(meta.object_key);
                evidence_restored = evidence_restored.saturating_add(1);
            }
            other => bail!("unexpected frame tag 0x{other:02x} during restore"),
        }
    }

    // Run normal migrate & bootstrap paths on core and every restored guild store!
    on_phase(
        RestorePhase::Bootstrapping,
        "Running schema migrations and bootstrap verification",
    );
    core.bootstrap_after_restore(
        fence_owner.to_owned(),
        default_prefix.to_owned(),
        retention_days,
    )
    .await
    .context("post-restore core bootstrap failed")?;
    #[cfg(test)]
    if RESTORE_TEST_HOOKS
        .try_with(|hooks| {
            hooks
                .fail_after_bootstrap
                .swap(false, std::sync::atomic::Ordering::SeqCst)
        })
        .unwrap_or(false)
    {
        bail!("injected failure after post-restore core bootstrap");
    }

    // Merge preserved live backup/restore audit rows after bootstrap ensures
    // `backup_audit_log` exists (including after restoring an older schema).
    if !preserved_audit.is_empty() {
        crate::db::merge_preserved_backup_audit(core, preserved_audit.to_vec())
            .await
            .context("failed to preserve backup audit history after restore")?;
    }

    tenant.clear_handle_cache().await;
    for store_id in &restored_store_ids {
        tenant
            .migrate_store_after_restore(store_id)
            .await
            .with_context(|| {
                format!(
                    "post-restore guild store migration/verification failed for {}",
                    store_id.as_str()
                )
            })?;
    }

    #[cfg(test)]
    if let Ok((Some(path), slot)) = RESTORE_TEST_HOOKS.try_with(|hooks| {
        (
            hooks.journal_path.clone(),
            hooks.journal_at_finalize.clone(),
        )
    }) {
        *slot.lock() = Some(path.exists());
    }

    Ok(evidence_restored)
}

fn create_private_file(path: &Path) -> Result<File> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
        .with_context(|| format!("failed to create backup file {}", path.display()))
}
