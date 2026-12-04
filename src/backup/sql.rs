//! App-level logical SQLite / libSQL exporter and restorer.
//!
//! Uses one streaming logical path for both local SQLite and remote libSQL
//! (including Bunny Database): reads `sqlite_master` (tables, explicit indexes,
//! triggers, views), skips internal `sqlite_*` tables while carrying
//! `sqlite_sequence`, skips generated columns via `PRAGMA table_info`, pages
//! rows by `_rowid_` or composite primary key with typed values (including
//! BLOBs and exact IEEE-754 floats), and applies restores in bounded chunk
//! transactions with adaptive chunk sizing and backoff.

use super::crypto::{
    TAG_DB_PART_END, TAG_DB_ROW_BATCH, TAG_DB_SCHEMA, TAG_DB_SEQUENCES, digest_to_hex,
};
use super::format::{
    ColumnInfo, DbPartSummary, DbRowBatch, DbSchemaPart, DbSequences, DbTarget, SchemaObject,
    SqlTypedValue, TableSchema, quote_ident, validate_ddl_statement,
};
use anyhow::{Context, Result, ensure};
use ring::digest::{Context as DigestContext, SHA256};
use std::collections::BTreeMap;
use std::io::Write;
use std::time::Duration;

/// Long-running per-operation timeout for backup/restore SQL steps.
/// Deliberately separate from the 5-second interactive `API_REMOTE_OPERATION_TIMEOUT`.
pub const BACKUP_OP_TIMEOUT: Duration = Duration::from_secs(60);

const EXPORT_INITIAL_PAGE_ROWS: usize = 250;
const RESTORE_INITIAL_CHUNK_ROWS: usize = 200;
/// Stay comfortably below SQLite / Bunny's 32,766 bound parameter limit.
const MAX_PARAMS_PER_STATEMENT: usize = 24_000;
const MAX_ADAPTIVE_ATTEMPTS: u32 = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdaptiveRetryClass {
    RateLimited,
    Oversize,
    Transient,
}

/// Classify a libSQL/SQLite error for adaptive chunk resizing and backoff.
pub fn classify_adaptive_error(error: &anyhow::Error) -> Option<AdaptiveRetryClass> {
    let msg = format!("{error:#}").to_ascii_lowercase();
    if msg.contains("status=429")
        || msg.contains("status code: 429")
        || msg.contains("too many requests")
        || msg.contains("rate limit")
    {
        return Some(AdaptiveRetryClass::RateLimited);
    }
    if msg.contains("status=413")
        || msg.contains("payload too large")
        || msg.contains("too many sql variables")
        || msg.contains("statement too long")
        || msg.contains("body too large")
        || msg.contains("request entity too large")
        || msg.contains("max_body")
    {
        return Some(AdaptiveRetryClass::Oversize);
    }
    if msg.contains("transaction_timeout")
        || msg.contains("transaction timed out")
        || msg.contains("sqlite_busy")
        || msg.contains("database is locked")
        || msg.contains("database is busy")
        || msg.contains("status=502")
        || msg.contains("status=503")
        || msg.contains("status=504")
        || msg.contains("timed out")
        || msg.contains("connection reset")
        || msg.contains("stream closed")
    {
        return Some(AdaptiveRetryClass::Transient);
    }
    None
}

pub fn adaptive_backoff(attempt: u32, class: AdaptiveRetryClass) -> Duration {
    let base_ms: u64 = match class {
        AdaptiveRetryClass::RateLimited => 500,
        AdaptiveRetryClass::Oversize => 50,
        AdaptiveRetryClass::Transient => 150,
    };
    let shift = attempt.saturating_sub(1).min(5);
    Duration::from_millis(base_ms.saturating_mul(1u64 << shift).min(5_000))
}

async fn timed_sql<T, F>(op_name: &'static str, future: F) -> Result<T>
where
    F: std::future::Future<Output = std::result::Result<T, libsql::Error>>,
{
    tokio::time::timeout(BACKUP_OP_TIMEOUT, future)
        .await
        .map_err(|_| anyhow::anyhow!("backup SQL operation '{op_name}' timed out"))?
        .with_context(|| format!("backup SQL operation '{op_name}' failed"))
}

pub struct LiveDbSnapshot {
    pub schema_family: String,
    pub schema_version: i64,
    pub table_count: usize,
    pub row_count: u64,
}

/// Fast read-only inspection of a live database for dry-run preview comparison.
pub async fn inspect_live_database(
    conn: &libsql::Connection,
    is_core: bool,
) -> Result<LiveDbSnapshot> {
    let mut rows = timed_sql("pragma user_version", conn.query("PRAGMA user_version", ())).await?;
    let schema_version = match rows.next().await? {
        Some(row) => row.get::<i64>(0)?,
        None => 0,
    };
    let schema_family = read_schema_family(conn, is_core).await?;
    let mut tbl_rows = timed_sql(
        "list live tables",
        conn.query(
            "SELECT name FROM sqlite_master WHERE type='table' AND name NOT GLOB 'sqlite_*' ORDER BY name",
            (),
        ),
    )
    .await?;
    let mut tables = Vec::new();
    while let Some(row) = tbl_rows.next().await? {
        tables.push(row.get::<String>(0)?);
    }
    let mut total_rows = 0u64;
    for table in &tables {
        let quoted = quote_ident(table)?;
        let sql = format!("SELECT COUNT(*) FROM {quoted}");
        let mut cnt_rows = timed_sql("count table rows", conn.query(&sql, ())).await?;
        if let Some(row) = cnt_rows.next().await? {
            let count = u64::try_from(row.get::<i64>(0)?.max(0)).unwrap_or(0);
            total_rows = total_rows.saturating_add(count);
        }
    }
    Ok(LiveDbSnapshot {
        schema_family,
        schema_version,
        table_count: tables.len(),
        row_count: total_rows,
    })
}

pub async fn read_schema_family(conn: &libsql::Connection, is_core: bool) -> Result<String> {
    if is_core {
        let mut has_meta = timed_sql(
            "check meta table",
            conn.query(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='meta'",
                (),
            ),
        )
        .await?;
        let exists = has_meta
            .next()
            .await?
            .map(|r| r.get::<i64>(0).unwrap_or(0))
            .unwrap_or(0);
        if exists == 0 {
            return Ok(String::new());
        }
        let mut rows = timed_sql(
            "read core schema_family",
            conn.query("SELECT value FROM meta WHERE key='schema_family'", ()),
        )
        .await?;
        Ok(match rows.next().await? {
            Some(row) => row.get::<String>(0).unwrap_or_default(),
            None => String::new(),
        })
    } else {
        let mut has_id = timed_sql(
            "check store_identity table",
            conn.query(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='store_identity'",
                (),
            ),
        )
        .await?;
        let exists = has_id
            .next()
            .await?
            .map(|r| r.get::<i64>(0).unwrap_or(0))
            .unwrap_or(0);
        if exists == 0 {
            return Ok(String::new());
        }
        let mut rows = timed_sql(
            "read guild schema_family",
            conn.query(
                "SELECT schema_family FROM store_identity WHERE singleton=1",
                (),
            ),
        )
        .await?;
        Ok(match rows.next().await? {
            Some(row) => row.get::<String>(0).unwrap_or_default(),
            None => String::new(),
        })
    }
}

async fn table_has_rowid(
    conn: &libsql::Connection,
    table_name: &str,
    columns: &[ColumnInfo],
) -> Result<bool> {
    // Avoid collision if a user column is literally named _rowid_.
    if columns
        .iter()
        .any(|c| c.name.eq_ignore_ascii_case("_rowid_"))
    {
        return Ok(false);
    }
    let quoted = quote_ident(table_name)?;
    let probe = format!("SELECT _rowid_ FROM {quoted} LIMIT 0");
    match tokio::time::timeout(BACKUP_OP_TIMEOUT, conn.query(&probe, ())).await {
        Ok(Ok(_)) => Ok(true),
        Ok(Err(_)) => Ok(false),
        Err(_) => anyhow::bail!("timed out probing rowid for table {table_name}"),
    }
}

pub struct ExportedDbPart {
    pub schema: DbSchemaPart,
    pub summary: DbPartSummary,
}

/// Export a single logical database (core or guild store) into the streaming
/// archive writer, tracking per-part SHA-256 and exact schema + typed rows.
pub async fn export_database_part<W: Write>(
    conn: &libsql::Connection,
    target: DbTarget,
    is_core: bool,
    writer: &mut super::crypto::ArchiveFrameWriter<W>,
) -> Result<ExportedDbPart> {
    let mut part_hash = DigestContext::new(&SHA256);

    let mut ver_rows =
        timed_sql("pragma user_version", conn.query("PRAGMA user_version", ())).await?;
    let schema_version = match ver_rows.next().await? {
        Some(row) => row.get::<i64>(0)?,
        None => 0,
    };
    let schema_family = read_schema_family(conn, is_core).await?;

    let mut obj_rows = timed_sql(
        "read sqlite_master",
        conn.query(
            "SELECT type, name, tbl_name, sql
             FROM sqlite_master
             WHERE name NOT GLOB 'sqlite_*' AND sql IS NOT NULL
             ORDER BY CASE type
                 WHEN 'table' THEN 1
                 WHEN 'index' THEN 2
                 WHEN 'trigger' THEN 3
                 WHEN 'view' THEN 4
                 ELSE 5
             END, name",
            (),
        ),
    )
    .await?;

    let mut raw_tables = Vec::new();
    let mut indexes = Vec::new();
    let mut triggers = Vec::new();
    let mut views = Vec::new();

    while let Some(row) = obj_rows.next().await? {
        let obj_type: String = row.get(0)?;
        let name: String = row.get(1)?;
        let tbl_name: String = row.get(2)?;
        let sql: String = row.get(3)?;
        match obj_type.as_str() {
            "table" => raw_tables.push((name, sql)),
            "index" => indexes.push(SchemaObject {
                object_type: obj_type,
                name,
                tbl_name,
                sql,
            }),
            "trigger" => triggers.push(SchemaObject {
                object_type: obj_type,
                name,
                tbl_name,
                sql,
            }),
            "view" => views.push(SchemaObject {
                object_type: obj_type,
                name,
                tbl_name,
                sql,
            }),
            _ => {}
        }
    }

    let mut tables = Vec::with_capacity(raw_tables.len());
    for (name, sql) in raw_tables {
        let quoted = quote_ident(&name)?;
        // PRAGMA table_info returns only real stored columns (excluding virtual/stored generated columns).
        let pragma_sql = format!("PRAGMA table_info({quoted})");
        let mut col_rows = timed_sql("pragma table_info", conn.query(&pragma_sql, ())).await?;
        let mut columns = Vec::new();
        let mut pk_pairs: Vec<(i64, String)> = Vec::new();
        while let Some(row) = col_rows.next().await? {
            let col_name: String = row.get(1)?;
            let col_type: String = row.get::<String>(2).unwrap_or_default();
            let pk: i64 = row.get(5)?;
            if pk > 0 {
                pk_pairs.push((pk, col_name.clone()));
            }
            columns.push(ColumnInfo {
                name: col_name,
                col_type,
                pk,
            });
        }
        pk_pairs.sort_by_key(|(pk, _)| *pk);
        let pk_columns: Vec<String> = pk_pairs.into_iter().map(|(_, n)| n).collect();
        let has_rowid = table_has_rowid(conn, &name, &columns).await?;
        ensure!(
            has_rowid || !pk_columns.is_empty(),
            "table {name} has neither rowid nor primary key"
        );
        tables.push(TableSchema {
            name,
            sql,
            columns,
            has_rowid,
            pk_columns,
        });
    }

    let schema = DbSchemaPart {
        target: target.clone(),
        schema_family,
        schema_version,
        tables,
        indexes,
        triggers,
        views,
    };
    let schema_bytes = writer.write_json_frame(TAG_DB_SCHEMA, &schema, true)?;
    part_hash.update(&[TAG_DB_SCHEMA]);
    part_hash.update(&schema_bytes);

    let mut total_rows = 0u64;
    let mut table_counts = BTreeMap::new();

    for table in &schema.tables {
        let count = export_table_rows(conn, &target, table, writer, &mut part_hash).await?;
        total_rows = total_rows.saturating_add(count);
        table_counts.insert(table.name.clone(), count);
    }

    // Export sqlite_sequence entries for AUTOINCREMENT tables if present.
    let mut seq_check = timed_sql(
        "check sqlite_sequence",
        conn.query(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='sqlite_sequence'",
            (),
        ),
    )
    .await?;
    let has_seq = seq_check
        .next()
        .await?
        .map(|r| r.get::<i64>(0).unwrap_or(0))
        .unwrap_or(0)
        > 0;
    let mut sequences = Vec::new();
    if has_seq {
        let mut seq_rows = timed_sql(
            "read sqlite_sequence",
            conn.query("SELECT name, seq FROM sqlite_sequence ORDER BY name", ()),
        )
        .await?;
        while let Some(row) = seq_rows.next().await? {
            let name: String = row.get(0)?;
            let seq: i64 = row.get(1)?;
            sequences.push((name, seq));
        }
    }
    let seq_frame = DbSequences {
        target: target.clone(),
        sequences,
    };
    let seq_bytes = writer.write_json_frame(TAG_DB_SEQUENCES, &seq_frame, true)?;
    part_hash.update(&[TAG_DB_SEQUENCES]);
    part_hash.update(&seq_bytes);

    let summary = DbPartSummary {
        target,
        row_count: total_rows,
        table_counts,
        part_sha256: digest_to_hex(part_hash.finish()),
    };
    let _ = writer.write_json_frame(TAG_DB_PART_END, &summary, true)?;
    Ok(ExportedDbPart { schema, summary })
}

async fn export_table_rows<W: Write>(
    conn: &libsql::Connection,
    target: &DbTarget,
    table: &TableSchema,
    writer: &mut super::crypto::ArchiveFrameWriter<W>,
    part_hash: &mut DigestContext,
) -> Result<u64> {
    let quoted_table = quote_ident(&table.name)?;
    let col_names: Vec<String> = table.columns.iter().map(|c| c.name.clone()).collect();
    let quoted_cols: Vec<String> = col_names
        .iter()
        .map(|c| quote_ident(c))
        .collect::<Result<Vec<_>>>()?;
    let col_list = quoted_cols.join(", ");

    let mut page_size = EXPORT_INITIAL_PAGE_ROWS;
    let mut emitted = 0u64;

    if table.has_rowid {
        let mut last_rowid: Option<i64> = None;
        loop {
            let page = fetch_rowid_page_adaptive(
                conn,
                &quoted_table,
                &col_list,
                col_names.len(),
                last_rowid,
                &mut page_size,
            )
            .await?;
            if page.is_empty() {
                break;
            }
            last_rowid = page.last().map(|(rid, _)| *rid);
            let batch_rows: Vec<Vec<SqlTypedValue>> =
                page.into_iter().map(|(_, vals)| vals).collect();
            emitted = emitted.saturating_add(batch_rows.len() as u64);
            let batch = DbRowBatch {
                target: target.clone(),
                table: table.name.clone(),
                columns: col_names.clone(),
                rows: batch_rows,
            };
            let bytes = writer.write_json_frame(TAG_DB_ROW_BATCH, &batch, true)?;
            part_hash.update(&[TAG_DB_ROW_BATCH]);
            part_hash.update(&bytes);
        }
    } else {
        let pk_indices: Vec<usize> = table
            .pk_columns
            .iter()
            .map(|pk| {
                col_names
                    .iter()
                    .position(|c| c == pk)
                    .with_context(|| format!("missing PK column {pk} in {}", table.name))
            })
            .collect::<Result<Vec<_>>>()?;
        let quoted_pks: Vec<String> = table
            .pk_columns
            .iter()
            .map(|c| quote_ident(c))
            .collect::<Result<Vec<_>>>()?;
        let mut last_pk: Option<Vec<SqlTypedValue>> = None;
        loop {
            let page = fetch_pk_page_adaptive(
                conn,
                &quoted_table,
                &col_list,
                col_names.len(),
                &quoted_pks,
                last_pk.as_deref(),
                &mut page_size,
            )
            .await?;
            if page.is_empty() {
                break;
            }
            if let Some(last_row) = page.last() {
                last_pk = Some(
                    pk_indices
                        .iter()
                        .map(|&idx| last_row[idx].clone())
                        .collect(),
                );
            }
            emitted = emitted.saturating_add(page.len() as u64);
            let batch = DbRowBatch {
                target: target.clone(),
                table: table.name.clone(),
                columns: col_names.clone(),
                rows: page,
            };
            let bytes = writer.write_json_frame(TAG_DB_ROW_BATCH, &batch, true)?;
            part_hash.update(&[TAG_DB_ROW_BATCH]);
            part_hash.update(&bytes);
        }
    }

    Ok(emitted)
}

async fn fetch_rowid_page_adaptive(
    conn: &libsql::Connection,
    quoted_table: &str,
    col_list: &str,
    col_count: usize,
    after_rowid: Option<i64>,
    page_size: &mut usize,
) -> Result<Vec<(i64, Vec<SqlTypedValue>)>> {
    for attempt in 1..=MAX_ADAPTIVE_ATTEMPTS {
        let limit = i64::try_from((*page_size).max(1)).unwrap_or(1);
        let result = async {
            let mut rows = if let Some(after) = after_rowid {
                let sql = format!(
                    "SELECT _rowid_, {col_list} FROM {quoted_table} WHERE _rowid_ > ?1 ORDER BY _rowid_ ASC LIMIT ?2"
                );
                timed_sql("export rowid page", conn.query(&sql, libsql::params![after, limit])).await?
            } else {
                let sql = format!(
                    "SELECT _rowid_, {col_list} FROM {quoted_table} ORDER BY _rowid_ ASC LIMIT ?1"
                );
                timed_sql("export rowid page", conn.query(&sql, libsql::params![limit])).await?
            };
            let mut out = Vec::new();
            while let Some(row) = rows.next().await? {
                let rid: i64 = row.get(0)?;
                let mut vals = Vec::with_capacity(col_count);
                for idx in 0..col_count {
                    vals.push(SqlTypedValue::from_libsql(row.get_value((idx + 1) as i32)?));
                }
                out.push((rid, vals));
            }
            Ok::<_, anyhow::Error>(out)
        }
        .await;
        match result {
            Ok(page) => return Ok(page),
            Err(error) => {
                let Some(class) = classify_adaptive_error(&error) else {
                    return Err(error);
                };
                if attempt == MAX_ADAPTIVE_ATTEMPTS {
                    return Err(error);
                }
                if matches!(
                    class,
                    AdaptiveRetryClass::Oversize | AdaptiveRetryClass::Transient
                ) && *page_size > 1
                {
                    *page_size = (*page_size / 2).max(1);
                }
                tokio::time::sleep(adaptive_backoff(attempt, class)).await;
            }
        }
    }
    unreachable!()
}

async fn fetch_pk_page_adaptive(
    conn: &libsql::Connection,
    quoted_table: &str,
    col_list: &str,
    col_count: usize,
    quoted_pks: &[String],
    after_pk: Option<&[SqlTypedValue]>,
    page_size: &mut usize,
) -> Result<Vec<Vec<SqlTypedValue>>> {
    let order_by = quoted_pks
        .iter()
        .map(|k| format!("{k} ASC"))
        .collect::<Vec<_>>()
        .join(", ");
    for attempt in 1..=MAX_ADAPTIVE_ATTEMPTS {
        let limit = i64::try_from((*page_size).max(1)).unwrap_or(1);
        let result = async {
            let mut rows = if let Some(after) = after_pk {
                let lhs = if quoted_pks.len() == 1 {
                    quoted_pks[0].clone()
                } else {
                    format!("({})", quoted_pks.join(", "))
                };
                let placeholders: Vec<String> = (1..=quoted_pks.len())
                    .map(|i| format!("?{i}"))
                    .collect();
                let rhs = if placeholders.len() == 1 {
                    placeholders[0].clone()
                } else {
                    format!("({})", placeholders.join(", "))
                };
                let limit_param = quoted_pks.len() + 1;
                let sql = format!(
                    "SELECT {col_list} FROM {quoted_table} WHERE {lhs} > {rhs} ORDER BY {order_by} LIMIT ?{limit_param}"
                );
                let mut bind_vals: Vec<libsql::Value> = after
                    .iter()
                    .map(SqlTypedValue::to_libsql)
                    .collect::<Result<Vec<_>>>()?;
                bind_vals.push(libsql::Value::Integer(limit));
                timed_sql(
                    "export pk page",
                    conn.query(&sql, libsql::params_from_iter(bind_vals)),
                )
                .await?
            } else {
                let sql = format!(
                    "SELECT {col_list} FROM {quoted_table} ORDER BY {order_by} LIMIT ?1"
                );
                timed_sql("export pk page", conn.query(&sql, libsql::params![limit])).await?
            };
            let mut out = Vec::new();
            while let Some(row) = rows.next().await? {
                let mut vals = Vec::with_capacity(col_count);
                for idx in 0..col_count {
                    vals.push(SqlTypedValue::from_libsql(row.get_value(idx as i32)?));
                }
                out.push(vals);
            }
            Ok::<_, anyhow::Error>(out)
        }
        .await;
        match result {
            Ok(page) => return Ok(page),
            Err(error) => {
                let Some(class) = classify_adaptive_error(&error) else {
                    return Err(error);
                };
                if attempt == MAX_ADAPTIVE_ATTEMPTS {
                    return Err(error);
                }
                if matches!(
                    class,
                    AdaptiveRetryClass::Oversize | AdaptiveRetryClass::Transient
                ) && *page_size > 1
                {
                    *page_size = (*page_size / 2).max(1);
                }
                tokio::time::sleep(adaptive_backoff(attempt, class)).await;
            }
        }
    }
    unreachable!()
}

/// Journal entry for one available evidence object in a guild store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvidenceJournalRow {
    pub guild_id: i64,
    pub enrollment_id: String,
    pub case_id: String,
    pub evidence_id: String,
    pub storage_id: String,
    pub reserved_bytes: u64,
    pub sha256: String,
    pub object_key: String,
}

/// Walk the `guild_case_evidence` ownership journal for all currently available
/// objects (`state = 1 AND cancelled = 0 AND sha256 IS NOT NULL`).
pub async fn list_available_evidence_journal(
    conn: &libsql::Connection,
) -> Result<Vec<EvidenceJournalRow>> {
    let mut check = timed_sql(
        "check guild_case_evidence",
        conn.query(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='guild_case_evidence'",
            (),
        ),
    )
    .await?;
    let exists = check
        .next()
        .await?
        .map(|r| r.get::<i64>(0).unwrap_or(0))
        .unwrap_or(0)
        > 0;
    if !exists {
        return Ok(Vec::new());
    }
    let mut rows = timed_sql(
        "walk guild_case_evidence journal",
        conn.query(
            "SELECT guild_id, enrollment_id, case_id, evidence_id, storage_id, reserved_bytes, sha256
             FROM guild_case_evidence
             WHERE state = 1 AND cancelled = 0 AND sha256 IS NOT NULL
             ORDER BY guild_id, enrollment_id, case_id, evidence_id",
            (),
        ),
    )
    .await?;
    let mut out = Vec::new();
    while let Some(row) = rows.next().await? {
        let guild_id: i64 = row.get(0)?;
        let enrollment_id: String = row.get(1)?;
        let case_id: String = row.get(2)?;
        let evidence_id: String = row.get(3)?;
        let storage_id: String = row.get(4)?;
        let reserved_bytes = u64::try_from(row.get::<i64>(5)?)?;
        let sha256: String = row.get(6)?;
        let object_key = format!("evidence/{guild_id}/{enrollment_id}/{case_id}/{evidence_id}");
        out.push(EvidenceJournalRow {
            guild_id,
            enrollment_id,
            case_id,
            evidence_id,
            storage_id,
            reserved_bytes,
            sha256,
            object_key,
        });
    }
    Ok(out)
}

/// Live core metadata keys representing the running deployment's writer term
/// and active restore fence. Preserved in-place in `meta` throughout replay so
/// lease renewal and competing-writer exclusion remain continuous.
const PRESERVED_CORE_META_KEYS: &[&str] =
    &["active_bot_lease", "active_bot_generation", "restore_fence"];

/// Drop all user-defined objects in `conn` (triggers -> views -> explicit indexes -> tables)
/// and recreate all tables from `schema`. For core restores when `meta` already
/// exists, `meta` stays in place (clearing only non-lease/non-fence rows) so
/// the live writer lease and `restore_fence` are never dropped during replay.
pub async fn prepare_database_for_restore(
    conn: &libsql::Connection,
    remote: bool,
    schema: &DbSchemaPart,
) -> Result<()> {
    // Re-validate every DDL statement via AST parser before any mutation.
    for table in &schema.tables {
        validate_ddl_statement("table", &table.name, &table.sql)?;
    }
    for index in &schema.indexes {
        validate_ddl_statement("index", &index.name, &index.sql)?;
    }
    for trigger in &schema.triggers {
        validate_ddl_statement("trigger", &trigger.name, &trigger.sql)?;
    }
    for view in &schema.views {
        validate_ddl_statement("view", &view.name, &view.sql)?;
    }

    if !remote {
        let _ = timed_sql(
            "disable foreign_keys",
            conn.execute("PRAGMA foreign_keys = OFF", ()),
        )
        .await;
    }

    let preserve_core_meta =
        schema.target == DbTarget::Core && schema.tables.iter().any(|t| t.name == "meta");

    // Collect existing user objects in drop-safe order: triggers, views, indexes, tables.
    let mut obj_rows = timed_sql(
        "list existing objects for drop",
        conn.query(
            "SELECT type, name
             FROM sqlite_master
             WHERE name NOT GLOB 'sqlite_*' AND sql IS NOT NULL
             ORDER BY CASE type
                 WHEN 'trigger' THEN 1
                 WHEN 'view' THEN 2
                 WHEN 'index' THEN 3
                 WHEN 'table' THEN 4
                 ELSE 5
             END, name",
            (),
        ),
    )
    .await?;
    let mut existing = Vec::new();
    let mut meta_already_exists = false;
    while let Some(row) = obj_rows.next().await? {
        let obj_type = row.get::<String>(0)?;
        let name = row.get::<String>(1)?;
        if preserve_core_meta && obj_type == "table" && name == "meta" {
            meta_already_exists = true;
            continue;
        }
        existing.push((obj_type, name));
    }

    // Drop in small bounded transactions so remote Hrana streams do not time out.
    for chunk in existing.chunks(25) {
        execute_ddl_chunk_adaptive(conn, remote, chunk, |obj_type, name| {
            let quoted = quote_ident(name)?;
            Ok(match obj_type {
                "trigger" => format!("DROP TRIGGER IF EXISTS {quoted}"),
                "view" => format!("DROP VIEW IF EXISTS {quoted}"),
                "index" => format!("DROP INDEX IF EXISTS {quoted}"),
                "table" => format!("DROP TABLE IF EXISTS {quoted}"),
                other => anyhow::bail!("unexpected sqlite_master type {other}"),
            })
        })
        .await?;
    }

    if meta_already_exists {
        timed_sql(
            "clear non-lease meta rows",
            conn.execute(
                "DELETE FROM meta WHERE key NOT IN ('active_bot_lease', 'active_bot_generation', 'restore_fence')",
                (),
            ),
        )
        .await?;
    }

    // Create all tables (keeping existing core `meta` in place).
    let table_ddls: Vec<(&str, &str)> = schema
        .tables
        .iter()
        .filter(|t| !(meta_already_exists && t.name == "meta"))
        .map(|t| (t.name.as_str(), t.sql.as_str()))
        .collect();
    for chunk in table_ddls.chunks(20) {
        execute_raw_ddl_chunk_adaptive(conn, remote, chunk).await?;
    }
    Ok(())
}

/// Insert one batch of rows using bounded transactions with adaptive chunk sizing
/// and backoff on HTTP 429 / oversize / transient errors.
pub async fn restore_row_batch(
    conn: &libsql::Connection,
    remote: bool,
    batch: &DbRowBatch,
) -> Result<()> {
    if batch.rows.is_empty() {
        return Ok(());
    }
    let col_count = batch.columns.len();
    ensure!(
        col_count > 0,
        "row batch for {} has no columns",
        batch.table
    );

    // For core `meta`, never overwrite the live writer lease or active restore_fence.
    // For guild stores, never replay stale historical `guild_writer_epoch` rows:
    // post-restore verification stamps the destination deployment's confirmed writer generation.
    if matches!(batch.target, DbTarget::GuildStore { .. }) && batch.table == "guild_writer_epoch" {
        return Ok(());
    }
    let filtered_rows: std::borrow::Cow<'_, [Vec<SqlTypedValue>]> =
        if batch.target == DbTarget::Core && batch.table == "meta" {
            if let Some(key_idx) = batch.columns.iter().position(|c| c == "key") {
                std::borrow::Cow::Owned(
                    batch
                        .rows
                        .iter()
                        .filter(|row| match row.get(key_idx) {
                            Some(SqlTypedValue::Text(k)) => {
                                !PRESERVED_CORE_META_KEYS.contains(&k.as_str())
                            }
                            _ => true,
                        })
                        .cloned()
                        .collect(),
                )
            } else {
                std::borrow::Cow::Borrowed(&batch.rows)
            }
        } else {
            std::borrow::Cow::Borrowed(&batch.rows)
        };
    if filtered_rows.is_empty() {
        return Ok(());
    }

    let quoted_table = quote_ident(&batch.table)?;
    let quoted_cols: Vec<String> = batch
        .columns
        .iter()
        .map(|c| quote_ident(c))
        .collect::<Result<Vec<_>>>()?;
    let col_list = quoted_cols.join(", ");
    let max_rows_by_params = (MAX_PARAMS_PER_STATEMENT / col_count).max(1);
    let mut chunk_size = RESTORE_INITIAL_CHUNK_ROWS.min(max_rows_by_params).max(1);

    let mut offset = 0usize;
    while offset < filtered_rows.len() {
        let mut attempt = 1u32;
        loop {
            let end = (offset + chunk_size).min(filtered_rows.len());
            let slice = &filtered_rows[offset..end];
            match insert_rows_tx(conn, remote, &quoted_table, &col_list, col_count, slice).await {
                Ok(()) => {
                    offset = end;
                    break;
                }
                Err(error) => {
                    let Some(class) = classify_adaptive_error(&error) else {
                        return Err(error);
                    };
                    if attempt >= MAX_ADAPTIVE_ATTEMPTS {
                        return Err(error);
                    }
                    if matches!(
                        class,
                        AdaptiveRetryClass::Oversize | AdaptiveRetryClass::Transient
                    ) && chunk_size > 1
                    {
                        chunk_size = (chunk_size / 2).max(1);
                    }
                    tokio::time::sleep(adaptive_backoff(attempt, class)).await;
                    attempt += 1;
                }
            }
        }
    }
    Ok(())
}

async fn insert_rows_tx(
    conn: &libsql::Connection,
    remote: bool,
    quoted_table: &str,
    col_list: &str,
    col_count: usize,
    rows: &[Vec<SqlTypedValue>],
) -> Result<()> {
    let tx = timed_sql(
        "begin restore row chunk",
        conn.transaction_with_behavior(libsql::TransactionBehavior::Immediate),
    )
    .await?;
    if remote {
        // Remote Hrana streams open a fresh stream per transaction; disable FK checks inside this chunk.
        let _ = tx.execute("PRAGMA foreign_keys = OFF", ()).await;
    }
    let placeholders: Vec<String> = (1..=col_count).map(|i| format!("?{i}")).collect();
    let sql = format!(
        "INSERT INTO {quoted_table} ({col_list}) VALUES ({})",
        placeholders.join(", ")
    );
    for row in rows {
        ensure!(
            row.len() == col_count,
            "row column count mismatch during restore into {quoted_table}"
        );
        let values: Vec<libsql::Value> = row
            .iter()
            .map(SqlTypedValue::to_libsql)
            .collect::<Result<Vec<_>>>()?;
        timed_sql(
            "insert restored row",
            tx.execute(&sql, libsql::params_from_iter(values)),
        )
        .await?;
    }
    timed_sql("commit restore row chunk", tx.commit()).await?;
    Ok(())
}

/// Restore `sqlite_sequence` entries, create all explicit indexes, triggers,
/// and views, set `PRAGMA user_version`, and verify all schema object counts.
pub async fn finalize_database_restore(
    conn: &libsql::Connection,
    remote: bool,
    schema: &DbSchemaPart,
    sequences: &[(String, i64)],
) -> Result<()> {
    // 1. Restore sqlite_sequence entries (only when sqlite_sequence table exists).
    if !sequences.is_empty() {
        let mut seq_check = timed_sql(
            "check sqlite_sequence on restore",
            conn.query(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='sqlite_sequence'",
                (),
            ),
        )
        .await?;
        let has_seq = seq_check
            .next()
            .await?
            .map(|r| r.get::<i64>(0).unwrap_or(0))
            .unwrap_or(0)
            > 0;
        if has_seq {
            let tx = timed_sql(
                "begin sequence restore",
                conn.transaction_with_behavior(libsql::TransactionBehavior::Immediate),
            )
            .await?;
            for (name, seq) in sequences {
                timed_sql(
                    "delete sqlite_sequence row",
                    tx.execute(
                        "DELETE FROM sqlite_sequence WHERE name = ?1",
                        libsql::params![name.as_str()],
                    ),
                )
                .await?;
                timed_sql(
                    "insert sqlite_sequence row",
                    tx.execute(
                        "INSERT INTO sqlite_sequence (name, seq) VALUES (?1, ?2)",
                        libsql::params![name.as_str(), *seq],
                    ),
                )
                .await?;
            }
            timed_sql("commit sequence restore", tx.commit()).await?;
        }
    }

    // 2. Create explicit indexes, then triggers, then views.
    let index_ddls: Vec<(&str, &str)> = schema
        .indexes
        .iter()
        .map(|o| (o.name.as_str(), o.sql.as_str()))
        .collect();
    for chunk in index_ddls.chunks(15) {
        execute_raw_ddl_chunk_adaptive(conn, remote, chunk).await?;
    }

    let trigger_ddls: Vec<(&str, &str)> = schema
        .triggers
        .iter()
        .map(|o| (o.name.as_str(), o.sql.as_str()))
        .collect();
    for chunk in trigger_ddls.chunks(15) {
        execute_raw_ddl_chunk_adaptive(conn, remote, chunk).await?;
    }

    let view_ddls: Vec<(&str, &str)> = schema
        .views
        .iter()
        .map(|o| (o.name.as_str(), o.sql.as_str()))
        .collect();
    for chunk in view_ddls.chunks(15) {
        execute_raw_ddl_chunk_adaptive(conn, remote, chunk).await?;
    }

    // 3. Set PRAGMA user_version.
    let uv_sql = format!("PRAGMA user_version = {}", schema.schema_version);
    timed_sql("set restored user_version", conn.execute(&uv_sql, ())).await?;

    if !remote {
        let _ = timed_sql(
            "enable foreign_keys",
            conn.execute("PRAGMA foreign_keys = ON", ()),
        )
        .await;
    }

    // 4. Verify restored schema object counts match archive.
    let mut verify_rows = timed_sql(
        "verify restored schema objects",
        conn.query(
            "SELECT type, COUNT(*)
             FROM sqlite_master
             WHERE name NOT GLOB 'sqlite_*' AND sql IS NOT NULL
             GROUP BY type",
            (),
        ),
    )
    .await?;
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    while let Some(row) = verify_rows.next().await? {
        counts.insert(
            row.get::<String>(0)?,
            usize::try_from(row.get::<i64>(1)?.max(0)).unwrap_or(0),
        );
    }
    ensure!(
        counts.get("table").copied().unwrap_or(0) == schema.tables.len(),
        "restored table count mismatch for {}",
        schema.target.label()
    );
    ensure!(
        counts.get("index").copied().unwrap_or(0) == schema.indexes.len(),
        "restored index count mismatch for {}",
        schema.target.label()
    );
    ensure!(
        counts.get("trigger").copied().unwrap_or(0) == schema.triggers.len(),
        "restored trigger count mismatch for {}",
        schema.target.label()
    );
    ensure!(
        counts.get("view").copied().unwrap_or(0) == schema.views.len(),
        "restored view count mismatch for {}",
        schema.target.label()
    );

    Ok(())
}

async fn execute_ddl_chunk_adaptive<F>(
    conn: &libsql::Connection,
    remote: bool,
    items: &[(String, String)],
    build_sql: F,
) -> Result<()>
where
    F: Fn(&str, &str) -> Result<String>,
{
    let mut statements = Vec::with_capacity(items.len());
    for (obj_type, name) in items {
        statements.push((name.as_str(), build_sql(obj_type, name)?));
    }
    let pairs: Vec<(&str, &str)> = statements.iter().map(|(n, s)| (*n, s.as_str())).collect();
    execute_raw_ddl_chunk_adaptive(conn, remote, &pairs).await
}

async fn execute_raw_ddl_chunk_adaptive(
    conn: &libsql::Connection,
    remote: bool,
    statements: &[(&str, &str)],
) -> Result<()> {
    if statements.is_empty() {
        return Ok(());
    }
    let mut chunk_size = statements.len();
    let mut offset = 0usize;
    while offset < statements.len() {
        let mut attempt = 1u32;
        loop {
            let end = (offset + chunk_size).min(statements.len());
            let slice = &statements[offset..end];
            let res = async {
                let tx = timed_sql(
                    "begin ddl chunk",
                    conn.transaction_with_behavior(libsql::TransactionBehavior::Immediate),
                )
                .await?;
                if remote {
                    let _ = tx.execute("PRAGMA foreign_keys = OFF", ()).await;
                }
                for (name, sql) in slice {
                    timed_sql("execute ddl", tx.execute(sql, ()))
                        .await
                        .with_context(|| format!("DDL failed for {name}"))?;
                }
                timed_sql("commit ddl chunk", tx.commit()).await?;
                Ok::<_, anyhow::Error>(())
            }
            .await;
            match res {
                Ok(()) => {
                    offset = end;
                    break;
                }
                Err(error) => {
                    let Some(class) = classify_adaptive_error(&error) else {
                        return Err(error);
                    };
                    if attempt >= MAX_ADAPTIVE_ATTEMPTS {
                        return Err(error);
                    }
                    if matches!(
                        class,
                        AdaptiveRetryClass::Oversize | AdaptiveRetryClass::Transient
                    ) && chunk_size > 1
                    {
                        chunk_size = (chunk_size / 2).max(1);
                    }
                    tokio::time::sleep(adaptive_backoff(attempt, class)).await;
                    attempt += 1;
                }
            }
        }
    }
    Ok(())
}
