//! Owner-visible durable audit trail for database backup and restore actions.
//!
//! Records only actor, time, action, schema versions, checksum, outcome, and
//! bounded sanitized detail — never archive contents, passwords, tokens, or
//! user/message payloads.

use super::*;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const MAX_BACKUP_AUDIT_DETAIL_LEN: usize = 512;
pub const DEFAULT_BACKUP_AUDIT_LIMIT: u32 = 50;
pub const MAX_BACKUP_AUDIT_LIMIT: u32 = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackupAuditAction {
    ExportCreated,
    ExportDownloaded,
    RestorePreviewed,
    RestoreStarted,
    RestoreSucceeded,
    RestoreFailed,
    RestoreCancelled,
}

impl BackupAuditAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ExportCreated => "export_created",
            Self::ExportDownloaded => "export_downloaded",
            Self::RestorePreviewed => "restore_previewed",
            Self::RestoreStarted => "restore_started",
            Self::RestoreSucceeded => "restore_succeeded",
            Self::RestoreFailed => "restore_failed",
            Self::RestoreCancelled => "restore_cancelled",
        }
    }

    pub fn parse(raw: &str) -> Result<Self> {
        match raw {
            "export_created" => Ok(Self::ExportCreated),
            "export_downloaded" => Ok(Self::ExportDownloaded),
            "restore_previewed" => Ok(Self::RestorePreviewed),
            "restore_started" => Ok(Self::RestoreStarted),
            "restore_succeeded" => Ok(Self::RestoreSucceeded),
            "restore_failed" => Ok(Self::RestoreFailed),
            "restore_cancelled" => Ok(Self::RestoreCancelled),
            other => anyhow::bail!("unknown backup audit action: {other}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackupAuditOutcome {
    Success,
    Failed,
    Cancelled,
}

impl BackupAuditOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn parse(raw: &str) -> Result<Self> {
        match raw {
            "success" => Ok(Self::Success),
            "failed" => Ok(Self::Failed),
            "cancelled" => Ok(Self::Cancelled),
            other => anyhow::bail!("unknown backup audit outcome: {other}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupAuditInsert {
    pub created_at: i64,
    #[serde(
        serialize_with = "crate::ids::ser_i64_str",
        deserialize_with = "crate::ids::de_i64"
    )]
    pub actor_user_id: i64,
    pub action: BackupAuditAction,
    pub core_schema_version: Option<i64>,
    pub guild_schema_versions: BTreeMap<String, i64>,
    pub archive_checksum: Option<String>,
    pub outcome: BackupAuditOutcome,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupAuditEntry {
    pub id: i64,
    pub created_at: i64,
    #[serde(
        serialize_with = "crate::ids::ser_i64_str",
        deserialize_with = "crate::ids::de_i64"
    )]
    pub actor_user_id: i64,
    pub action: BackupAuditAction,
    pub core_schema_version: Option<i64>,
    pub guild_schema_versions: BTreeMap<String, i64>,
    pub archive_checksum: Option<String>,
    pub outcome: BackupAuditOutcome,
    pub detail: Option<String>,
}

fn sanitize_detail(detail: Option<&str>) -> Option<String> {
    let raw = detail?.trim();
    if raw.is_empty() {
        return None;
    }
    // Strip control characters and clamp to MAX_BACKUP_AUDIT_DETAIL_LEN bytes on a char boundary.
    let mut cleaned = String::with_capacity(raw.len().min(MAX_BACKUP_AUDIT_DETAIL_LEN));
    for ch in raw.chars() {
        let ch = if ch.is_control() { ' ' } else { ch };
        if cleaned.len() + ch.len_utf8() > MAX_BACKUP_AUDIT_DETAIL_LEN {
            break;
        }
        cleaned.push(ch);
    }
    let trimmed = cleaned.trim().to_owned();
    (!trimmed.is_empty()).then_some(trimmed)
}

fn sanitize_checksum(checksum: Option<&str>) -> Result<Option<String>> {
    let Some(raw) = checksum.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    anyhow::ensure!(
        raw.len() == 64 && raw.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid backup audit checksum"
    );
    Ok(Some(raw.to_ascii_lowercase()))
}

pub(crate) fn insert_backup_audit_conn(
    tx: &impl SqlExecutor,
    entry: &BackupAuditInsert,
) -> Result<i64> {
    anyhow::ensure!(entry.actor_user_id >= 0, "invalid actor_user_id");
    let checksum = sanitize_checksum(entry.archive_checksum.as_deref())?;
    let detail = sanitize_detail(entry.detail.as_deref());
    let guild_versions = if entry.guild_schema_versions.is_empty() {
        None
    } else {
        Some(serde_json::to_string(&entry.guild_schema_versions)?)
    };
    let id: i64 = tx.query_row_write(
        "INSERT INTO backup_audit_log
            (created_at, actor_user_id, action, core_schema_version,
             guild_schema_versions, archive_checksum, outcome, detail)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         RETURNING id",
        params![
            entry.created_at,
            entry.actor_user_id,
            entry.action.as_str(),
            entry.core_schema_version,
            guild_versions,
            checksum,
            entry.outcome.as_str(),
            detail,
        ],
        |row| Ok(row.get(0)?),
    )?;
    Ok(id)
}

pub async fn record_backup_audit(db: &Db, entry: BackupAuditInsert) -> Result<i64> {
    db.with_conn(move |conn| {
        let tx = conn.transaction_immediate()?;
        let id = insert_backup_audit_conn(&tx, &entry)?;
        tx.commit()?;
        Ok(id)
    })
    .await
}

pub async fn list_backup_audit(db: &Db, limit: u32) -> Result<Vec<BackupAuditEntry>> {
    let limit = i64::from(limit.clamp(1, MAX_BACKUP_AUDIT_LIMIT));
    query_backup_audit(db, Some(limit)).await
}

/// Read the complete live `backup_audit_log` without display pagination caps so
/// a restore preserves the entire owner audit history across replay.
pub async fn list_all_backup_audit(db: &Db) -> Result<Vec<BackupAuditEntry>> {
    query_backup_audit(db, None).await
}

async fn query_backup_audit(db: &Db, limit: Option<i64>) -> Result<Vec<BackupAuditEntry>> {
    db.with_conn(move |conn| {
        let tx = conn.transaction_primary_snapshot()?;
        let sql = if limit.is_some() {
            "SELECT id, created_at, actor_user_id, action, core_schema_version,
                    guild_schema_versions, archive_checksum, outcome, detail
             FROM backup_audit_log
             ORDER BY created_at DESC, id DESC
             LIMIT ?1"
        } else {
            "SELECT id, created_at, actor_user_id, action, core_schema_version,
                    guild_schema_versions, archive_checksum, outcome, detail
             FROM backup_audit_log
             ORDER BY created_at DESC, id DESC"
        };
        let mut stmt = tx.prepare(sql)?;
        let map_row = |row: &Row| -> Result<BackupAuditEntry> {
            let action_raw: String = row.get(3)?;
            let guild_raw: Option<String> = row.get(5)?;
            let outcome_raw: String = row.get(7)?;
            let guild_schema_versions: BTreeMap<String, i64> = match guild_raw {
                Some(raw) => serde_json::from_str(&raw).unwrap_or_default(),
                None => BTreeMap::new(),
            };
            Ok(BackupAuditEntry {
                id: row.get(0)?,
                created_at: row.get(1)?,
                actor_user_id: row.get(2)?,
                action: BackupAuditAction::parse(&action_raw)
                    .unwrap_or(BackupAuditAction::RestoreFailed),
                core_schema_version: row.get(4)?,
                guild_schema_versions,
                archive_checksum: row.get(6)?,
                outcome: BackupAuditOutcome::parse(&outcome_raw)
                    .unwrap_or(BackupAuditOutcome::Failed),
                detail: row.get(8)?,
            })
        };
        let rows = match limit {
            Some(lim) => stmt
                .query_map(params![lim], map_row)?
                .collect::<std::result::Result<Vec<_>, _>>()?,
            None => stmt
                .query_map((), map_row)?
                .collect::<std::result::Result<Vec<_>, _>>()?,
        };
        drop(stmt);
        tx.finish_read()?;
        Ok(rows)
    })
    .await
}

/// Merge previously recorded live `backup_audit_log` rows into a freshly
/// restored core database so the owner-visible audit trail (including the
/// current restore's preview entry) never rewinds across a restore.
pub async fn merge_preserved_backup_audit(db: &Db, preserved: Vec<BackupAuditEntry>) -> Result<()> {
    if preserved.is_empty() {
        return Ok(());
    }
    db.with_conn(move |conn| {
        let tx = conn.transaction_immediate()?;
        let mut existing = std::collections::HashSet::new();
        {
            let mut stmt = tx.prepare(
                "SELECT created_at, actor_user_id, action, archive_checksum, outcome, detail
                 FROM backup_audit_log",
            )?;
            let rows = stmt
                .query_map((), |row| {
                    Ok((
                        row.get::<i64>(0)?,
                        row.get::<i64>(1)?,
                        row.get::<String>(2)?,
                        row.get::<Option<String>>(3)?,
                        row.get::<String>(4)?,
                        row.get::<Option<String>>(5)?,
                    ))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            for key in rows {
                existing.insert(key);
            }
        }
        // Re-insert oldest-first so auto-increment IDs reflect chronological order.
        for entry in preserved.into_iter().rev() {
            let key = (
                entry.created_at,
                entry.actor_user_id,
                entry.action.as_str().to_owned(),
                entry.archive_checksum.clone(),
                entry.outcome.as_str().to_owned(),
                entry.detail.clone(),
            );
            if existing.insert(key) {
                let _ = insert_backup_audit_conn(
                    &tx,
                    &BackupAuditInsert {
                        created_at: entry.created_at,
                        actor_user_id: entry.actor_user_id,
                        action: entry.action,
                        core_schema_version: entry.core_schema_version,
                        guild_schema_versions: entry.guild_schema_versions,
                        archive_checksum: entry.archive_checksum,
                        outcome: entry.outcome,
                        detail: entry.detail,
                    },
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    })
    .await
}
