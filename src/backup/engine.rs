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
                    meta.object_key.starts_with("evidence/")
                        && !meta.object_key.contains("..")
                        && !meta.object_key.contains('\\'),
                    "invalid archived evidence object key"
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
    if verified.manifest.evidence.included
        && verified.manifest.evidence.object_count > 0
        && !tenant.evidence_enabled()
    {
        refusal_reasons.push(
            "Archive includes private evidence objects, but this deployment has no configured evidence backend."
                .to_owned(),
        );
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

/// Apply a verified archive to the live deployment during maintenance:
/// 1. Re-validates the archive and compatibility before any live mutation.
/// 2. Takes and verifies an automatic pre-restore backup to `pre_restore_path`.
/// 3. Applies core, every guild store, and evidence from the archive.
/// 4. Runs the normal core & guild migrate/bootstrap paths.
/// 5. On ANY failure after the pre-restore backup, automatically replays the
///    verified pre-restore backup and re-bootstraps so live DB & evidence are untouched.
#[allow(clippy::too_many_arguments)]
pub async fn apply_restore_to_deployment<F>(
    core: &Db,
    tenant: &TenantRuntime,
    archive_path: &Path,
    pre_restore_path: &Path,
    password: Option<&str>,
    default_prefix: &str,
    retention_days: u32,
    mut on_phase: F,
) -> Result<RestoreApplyOutcome>
where
    F: FnMut(RestorePhase, &str),
{
    ensure!(
        !core.is_read_only(),
        "cannot apply restore directly on a read-only database handle"
    );

    // 1. Validate archive + compatibility BEFORE any live mutation.
    on_phase(
        RestorePhase::Validating,
        "Validating backup archive and schema compatibility",
    );
    let preview = preview_restore_archive(core, tenant, archive_path, password).await?;
    if !preview.compatible {
        bail!(
            "{}",
            preview.refusal_reason.unwrap_or_else(|| {
                "backup archive is not compatible with this deployment".to_owned()
            })
        );
    }

    // Snapshot the set of existing evidence object keys before restore so rollback
    // can also remove any newly-restored objects that were not present live.
    let mut pre_existing_evidence_keys: HashSet<String> = HashSet::new();
    for reg in tenant.configured_stores() {
        if let Ok((db, _)) = tenant.open_store_raw_for_backup(reg.id(), true).await
            && let Ok(conn) = db.connect()
            && let Ok(journal) = list_available_evidence_journal(&conn).await
        {
            for item in journal {
                pre_existing_evidence_keys.insert(item.object_key);
            }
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
    .context("automatic pre-restore backup failed; live deployment was left untouched")?;

    // Independently verify the pre-restore archive before touching any live data!
    let pre_path_verify = pre_restore_path.to_path_buf();
    tokio::task::spawn_blocking(move || verify_archive_file(&pre_path_verify, None))
        .await?
        .context(
            "automatic pre-restore backup verification failed; live deployment was left untouched",
        )?;

    // 3. Apply archive to core, guild stores, and evidence, then migrate/bootstrap.
    let mut written_evidence_keys: Vec<String> = Vec::new();
    let apply_result = apply_archive_contents(
        core,
        tenant,
        archive_path,
        password,
        default_prefix,
        retention_days,
        &mut written_evidence_keys,
        &mut on_phase,
    )
    .await;

    match apply_result {
        Ok(evidence_restored) => {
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
            on_phase(
                RestorePhase::RollingBack,
                "Restore failed; rolling back from verified pre-restore backup",
            );
            // Delete any newly written evidence keys that did not exist before restore.
            for key in &written_evidence_keys {
                if !pre_existing_evidence_keys.contains(key) {
                    let _ = tenant.delete_evidence_for_rollback(key).await;
                }
            }
            let mut rollback_keys = Vec::new();
            let rollback_result = apply_archive_contents(
                core,
                tenant,
                pre_restore_path,
                None,
                default_prefix,
                retention_days,
                &mut rollback_keys,
                &mut |_, _| {},
            )
            .await;
            match rollback_result {
                Ok(_) => bail!(
                    "restore failed ({apply_error:#}); automatic rollback from pre-restore backup succeeded and live data was restored"
                ),
                Err(rollback_error) => bail!(
                    "restore failed ({apply_error:#}) and automatic rollback also failed ({rollback_error:#}); download the pre-restore backup for manual recovery"
                ),
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn apply_archive_contents<F>(
    core: &Db,
    tenant: &TenantRuntime,
    archive_path: &Path,
    password: Option<&str>,
    default_prefix: &str,
    retention_days: u32,
    written_evidence_keys: &mut Vec<String>,
    on_phase: &mut F,
) -> Result<u64>
where
    F: FnMut(RestorePhase, &str),
{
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
                finalize_database_restore(
                    &active.conn,
                    active.remote,
                    &active.schema,
                    &active.sequences,
                )
                .await?;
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
    core.bootstrap_after_restore(default_prefix.to_owned(), retention_days)
        .await
        .context("post-restore core bootstrap failed")?;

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
