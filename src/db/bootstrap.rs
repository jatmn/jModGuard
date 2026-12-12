use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BootstrapWork {
    Required,
    Complete,
    DeferredAtCapacity,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ApiBootstrapFence {
    Required,
    PreserveReady,
}

enum CoreBaseline {
    Fresh,
    Behind(i64),
    Current,
}

impl CoreBaseline {
    fn version(&self) -> i64 {
        match self {
            Self::Fresh => 0,
            Self::Behind(version) => *version,
            Self::Current => CORE_SCHEMA_VERSION,
        }
    }
}

enum SettingsHeal {
    Current,
    Required,
}

pub(super) fn configure_connection(
    connection: &Connection,
    remote: bool,
    busy_timeout_ms: u32,
    read_only: bool,
) -> Result<()> {
    if remote {
        // Hrana opens a new stream for each transaction, so a connection-level
        // foreign_keys pragma would not carry into transactional writes. The
        // current schema has no FOREIGN KEY clauses; add per-transaction stream
        // setup if a future migration introduces them. Remote busy timeout is
        // not honored; the client operation deadline is the bound. A read-only
        // client refuses writer-lock transactions before any BEGIN is sent.
        let _ = read_only;
        Ok(())
    } else if read_only {
        connection.execute_batch(&format!(
            "PRAGMA busy_timeout={busy_timeout_ms};
             PRAGMA foreign_keys=ON;
             PRAGMA query_only=ON;
             PRAGMA cache_size=-512;"
        ))
    } else {
        connection.execute_batch(&format!(
            "PRAGMA busy_timeout={busy_timeout_ms};
             PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             PRAGMA foreign_keys=ON;
             PRAGMA cache_size=-1024;"
        ))
    }
}

/// Accept an empty database or this lineage, never an unrelated/previous install.
/// Caller supplies a primary transaction so all checks share an authoritative snapshot.
fn read_core_baseline(conn: &impl SqlExecutor) -> Result<CoreBaseline> {
    let version: i64 = conn.query_row("PRAGMA user_version", (), |r| Ok(r.get(0)?))?;
    let objects: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE name NOT GLOB 'sqlite_*'",
        (),
        |r| Ok(r.get(0)?),
    )?;
    if version == 0 && objects == 0 {
        return Ok(CoreBaseline::Fresh);
    }
    let has_meta: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='meta'",
        (),
        |r| Ok(r.get(0)?),
    )?;
    let family = if has_meta == 1 {
        meta_string_conn(conn, "schema_family")?
    } else {
        None
    };
    if family.as_deref() != Some(SCHEMA_FAMILY) {
        return Err(UnsupportedSchema(
            "unsupported database schema family; this release requires a fresh empty database or a database initialized by this baseline. Existing data was not adopted".into(),
        ).into());
    }
    if version < 1 {
        return Err(UnsupportedSchema(
            "invalid schema version for an initialized jModGuard database".into(),
        )
        .into());
    }
    if version < CORE_BASELINE_VERSION {
        return Err(UnsupportedSchema(format!(
            "database schema version {version} predates v0.2.0; upgrade to v0.2.0 first"
        ))
        .into());
    }
    if version > CORE_SCHEMA_VERSION {
        return Err(UnsupportedSchema(
            "database schema is newer than this binary; use a compatible release".into(),
        )
        .into());
    }
    Ok(if version < CORE_SCHEMA_VERSION {
        CoreBaseline::Behind(version)
    } else {
        CoreBaseline::Current
    })
}

const EMPTY_TABLES_MIGRATION_GROWTH: u64 = 1024 * 1024;
const FRESH_CORE_MIGRATION_GROWTH: u64 = 16 * 1024 * 1024;

static FRESH_CORE_SCHEMA_SQL: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    let mut combined = String::new();
    for &(_, sql) in MIGRATIONS {
        combined.push_str(sql);
        if !combined.ends_with('\n') {
            combined.push('\n');
        }
    }
    combined
});

fn commit_migration_tx(
    conn: &mut Connection,
    tx: crate::db_compat::Transaction,
    target: i64,
) -> Result<()> {
    // Migrations predate `mutation_receipts`, so their primary-routed
    // transactions cannot use the normal receipt protocol. A lost
    // COMMIT response is nevertheless recoverable: `user_version`
    // advances in the same transaction as the migration SQL. Check a
    // fresh authoritative snapshot before treating that outcome as a
    // failed bootstrap and taking the bot down.
    match tx.commit() {
        Ok(()) => Ok(()),
        Err(error) if is_database_commit_indeterminate(&error) => {
            let verify = conn.transaction_primary_write().and_then(|check| {
                let applied =
                    check.query_row("PRAGMA user_version", (), |r| Ok(r.get::<i64>(0)?))? >= target;
                check.finish_read()?;
                Ok(applied)
            });
            match verify {
                Ok(true) => {
                    tracing::warn!(
                        migration = target,
                        "migration commit response was lost; authoritative schema version confirms it applied"
                    );
                    Ok(())
                }
                Ok(false) => Err(error),
                Err(verify_error) => Err(error.context(format!(
                    "migration {target} commit was indeterminate and authoritative verification failed: {verify_error:#}"
                ))),
            }
        }
        Err(error) => Err(error),
    }
}

fn ban_list_migration_growth(tx: &impl SqlExecutor) -> Result<u64> {
    // Match 0027's latest valid edit per guild and ban. Every ban adds six
    // index entries, and a backfilled ban also rewrites the full table record.
    let (bans, edited_bans, payload_bytes): (i64, i64, i64) = tx.query_row(
        "WITH latest AS (
             SELECT guild_id, CAST(json_extract(data, '$.ban_id') AS INTEGER) AS ban_id,
                    MAX(id) AS id
             FROM events
             WHERE event_type = 'ban_reason_edit' AND json_valid(data)
               AND json_type(data, '$.reason') = 'text'
             GROUP BY guild_id, ban_id
         )
         SELECT COUNT(*), COUNT(e.id), COALESCE(SUM(
             length(CAST(COALESCE(NULLIF(b.user_display_name, ''), b.user_name, '') AS BLOB))
           + length(CAST(COALESCE(NULLIF(b.moderator_name, ''), CAST(b.moderator_id AS TEXT), '') AS BLOB))
           + length(CAST(COALESCE(json_extract(e.data, '$.reason'), b.reason, '') AS BLOB))
           + CASE WHEN e.id IS NOT NULL THEN
                 length(CAST(COALESCE(b.user_name, '') AS BLOB))
               + length(CAST(COALESCE(b.user_display_name, '') AS BLOB))
               + length(CAST(COALESCE(b.moderator_name, '') AS BLOB))
               + length(CAST(COALESCE(b.reason, '') AS BLOB))
               + length(CAST(b.created_at AS BLOB))
               + length(CAST(COALESCE(b.operation_id, '') AS BLOB))
               + length(CAST(COALESCE(b.expiry_enrollment_id, '') AS BLOB))
               + length(CAST(json_extract(e.data, '$.reason') AS BLOB))
               + length(CAST(e.created_at AS BLOB))
             ELSE 0 END
         ), 0)
         FROM bans b
         LEFT JOIN latest l ON l.guild_id = b.guild_id AND l.ban_id = b.id
         LEFT JOIN events e ON e.id = l.id",
        (),
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    // Allow for numeric keys and record headers in each index, overflow pages
    // and slack for variable-length payloads, and page splits in the rewritten
    // table. Keep 1 MiB apiece for the six index builds and the table DDL.
    const INDEX_COUNT: u64 = 6;
    let index_entries = u64::try_from(bans)?.saturating_mul(INDEX_COUNT * 256);
    let backfill_pages = u64::try_from(edited_bans)?
        .saturating_mul(8)
        .saturating_mul(tx.capacity_page_size()?);
    Ok(index_entries
        .saturating_add(backfill_pages)
        .saturating_add(u64::try_from(payload_bytes)?.saturating_mul(8))
        .saturating_add((INDEX_COUNT + 1) * 1024 * 1024))
}

pub(super) fn migrate_conn(conn: &mut Connection) -> Result<()> {
    // A current database must not open one immediate transaction per migration.
    // Each of those is a primary write lock and several Hrana round trips, and
    // the following seed used to keep another write lock open across the same
    // kind of per-statement loop. Bunny closes that stream with
    // TRANSACTION_TIMEOUT.
    // The same holds for migrations the authoritative baseline already applied:
    // skip them instead of taking the primary write lock for each.
    let applied = {
        let tx = conn.transaction_primary_write()?;
        let baseline = read_core_baseline(&tx)?;
        match baseline {
            CoreBaseline::Current => {
                tx.finish_read()?;
                return Ok(());
            }
            CoreBaseline::Fresh => {
                // Fresh empty database: apply every schema migration atomically
                // in this single primary write transaction instead of opening
                // one write transaction + commit round-trip per version.
                tx.execute_batch_bounded(&FRESH_CORE_SCHEMA_SQL, FRESH_CORE_MIGRATION_GROWTH)
                    .context("fresh core schema bootstrap")?;
                tx.pragma_update(None, "user_version", CORE_SCHEMA_VERSION)?;
                commit_migration_tx(conn, tx, CORE_SCHEMA_VERSION)?;
                tracing::info!(
                    version = CORE_SCHEMA_VERSION,
                    "applied fresh core schema in single transaction"
                );
                return Ok(());
            }
            CoreBaseline::Behind(version) => {
                tx.finish_read()?;
                version
            }
        }
    };
    // Migration selection must be authoritative. A lagging remote replica can
    // otherwise report vN-1 after vN committed and make us replay a
    // non-idempotent CREATE/ALTER migration against the primary.
    for &(target, sql) in MIGRATIONS.iter().filter(|(version, _)| *version > applied) {
        let tx = conn.transaction_primary_write()?;
        // Recheck while holding the primary write lock. Separate bot
        // processes can otherwise both decide to replay a non-idempotent
        // migration from the same stale pre-lock user_version.
        let version = read_core_baseline(&tx)?.version();
        if version < target {
            let growth = if target == 27 {
                ban_list_migration_growth(&tx).context("measure migration 27 growth")?
            } else if target == 30 {
                // The virtual date column rewrites no rows. Reserve index
                // pages for the fixed-width keys, rowids and B-tree overhead.
                let events: i64 =
                    tx.query_row("SELECT COUNT(*) FROM events", (), |r| Ok(r.get(0)?))?;
                u64::try_from(events)?
                    .saturating_mul(128)
                    .saturating_add(EMPTY_TABLES_MIGRATION_GROWTH)
            } else if target == 32 {
                // The only copied data is the active membership key and ID.
                // Reserve schema pages, row headers, and B-tree/overflow slack.
                let (memberships, id_bytes): (i64, i64) = tx.query_row(
                    "SELECT COUNT(*), COALESCE(SUM(length(CAST(id AS BLOB))), 0)
                     FROM guild_enrollments WHERE active=1",
                    (),
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?;
                u64::try_from(memberships)?
                    .saturating_mul(512)
                    .saturating_add(u64::try_from(id_bytes)?.saturating_mul(8))
                    .saturating_add(EMPTY_TABLES_MIGRATION_GROWTH)
            } else if target == 35 {
                let (destinations, jobs): (i64, i64) = tx.query_row(
                    "SELECT (SELECT COUNT(*) FROM log_channels
                             WHERE event_type='system' AND guild_id>0 AND channel_id>0),
                            (SELECT COUNT(*) FROM bot_actions WHERE resource='log:system'
                             AND state IN ('pending','claimed','running','uncertain'))",
                    (),
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?;
                // Closing active receipts moves their index entries and can
                // write existing action pages. The payload itself is unchanged.
                let receipt_pages = u64::try_from(jobs)?
                    .saturating_mul(8)
                    .saturating_mul(tx.capacity_page_size()?);
                // Builds on schema 34 already have the enrollment tables.
                // Otherwise reserve the original DDL budgets for both steps.
                let schema_growth = if version < 34 {
                    2 * EMPTY_TABLES_MIGRATION_GROWTH
                } else {
                    EMPTY_TABLES_MIGRATION_GROWTH
                };
                u64::try_from(destinations)?
                    .saturating_mul(512)
                    .saturating_add(receipt_pages)
                    .saturating_add(schema_growth)
            } else if target == 37 {
                // Rebuild one index. Bound its fixed-width entries and variable
                // name bytes without charging unrelated tables for the rebuild.
                let (bans, name_bytes): (i64, i64) = tx.query_row(
                    "SELECT COUNT(*), COALESCE(SUM(length(CAST(moderator_name AS BLOB))), 0)
                     FROM bans",
                    (),
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?;
                u64::try_from(bans)?
                    .saturating_mul(256)
                    .saturating_add(u64::try_from(name_bytes)?.saturating_mul(8))
                    .saturating_add(EMPTY_TABLES_MIGRATION_GROWTH)
            } else if target == 38 {
                // One fixed-width entry per ban, including the generated date and row ID.
                let bans: i64 = tx.query_row("SELECT COUNT(*) FROM bans", (), |r| Ok(r.get(0)?))?;
                u64::try_from(bans)?
                    .saturating_mul(256)
                    .saturating_add(EMPTY_TABLES_MIGRATION_GROWTH)
            } else if matches!(target, 28 | 29 | 31 | 33 | 36 | 39) {
                // Triggers, empty tables and indexes need schema and root pages only.
                EMPTY_TABLES_MIGRATION_GROWTH
            } else {
                // Historical migrations can copy existing rows and build indexes.
                // Reserve their complete conservative rebuild allowance under the
                // same primary lock; a large upgrade must fail before mutation.
                crate::capacity::allocated_bytes(&tx)?
                    .checked_mul(8)
                    .and_then(|n| n.checked_add(16 * 1024 * 1024))
                    .ok_or_else(|| anyhow::anyhow!("migration capacity bound overflow"))?
            };
            tx.execute_batch_bounded(sql, growth)
                .with_context(|| format!("migration {target}"))?;
            tx.pragma_update(None, "user_version", target)?;
            commit_migration_tx(conn, tx, target)?;
            tracing::info!("applied migration {target}");
        } else {
            tx.finish_read()?;
        }
    }
    Ok(())
}

pub(super) fn ensure_schema_current(conn: &impl SqlExecutor) -> Result<()> {
    let version = read_core_baseline(conn)?.version();
    let required = CORE_SCHEMA_VERSION;
    if version < required {
        return Err(SchemaNotReady(format!(
            "database schema is behind (user_version={version}, required={required}). \
             Start jmodguard-bot once first so migrations run, then start jmodguard-api."
        ))
        .into());
    }
    // Require durable config_version marker so cross-process invalidation works.
    let has_meta: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='meta'",
        (),
        |r| Ok(r.get(0)?),
    )?;
    if has_meta == 0 {
        return Err(SchemaNotReady(
            "database is missing meta table (config_version). \
             Start jmodguard-bot once so migrations run, then start jmodguard-api."
                .into(),
        )
        .into());
    }
    Ok(())
}

/// Permit a current, completed installation to start for inspection and
/// maintenance while ordinary bootstrap writes are over the growth stop.
/// An incomplete schema or missing persisted defaults still takes the normal
/// migration path, which must refuse unsafe growth.
pub(super) fn bootstrap_at_capacity(conn: &Connection) -> Result<bool> {
    let tx = conn.transaction_primary_write()?;
    let allocated = crate::capacity::allocated_bytes(&tx)?;
    if allocated < conn.capacity_growth_limit() {
        tx.finish_read()?;
        return Ok(false);
    }
    let complete = match ensure_schema_current(&tx).and_then(|_| ensure_bootstrap_complete(&tx)) {
        Ok(()) => read_terminal_defaults_meta(&tx)?.is_some(),
        Err(error) if is_schema_not_ready(&error) => false,
        Err(error) => return Err(error),
    };
    if complete {
        tx.probe_write_permission()
            .map_err(annotate_readonly_token)?;
    }
    tx.finish_read()?;
    Ok(complete)
}

pub(super) fn read_bootstrap_defaults_primary(conn: &Connection) -> Result<GuildSettings> {
    let tx = conn.transaction_primary_snapshot()?;
    ensure_schema_current(&tx)?;
    ensure_bootstrap_complete(&tx)?;
    let defaults = read_terminal_defaults_meta(&tx)?.ok_or_else(|| {
        SchemaNotReady(
            "database is missing meta.settings_terminal_defaults. Start jmodguard-bot once first, then start jmodguard-api."
                .into(),
        )
    })?;
    tx.finish_read()?;
    Ok(defaults)
}

/// Bumps durable `config_version` on an open connection (config writers only).
pub(crate) fn bump_config_version_conn(conn: &impl SqlExecutor) -> Result<()> {
    bump_config_version_with_revision_conn(conn).map(|_| ())
}

pub(super) fn bump_config_version_with_revision_conn(conn: &impl SqlExecutor) -> Result<String> {
    let version: u64 = conn.query_row_write(
        "INSERT INTO meta (key, value) VALUES ('config_version', '1')
         ON CONFLICT(key) DO UPDATE SET value = CAST(CAST(value AS INTEGER) + 1 AS TEXT)
         RETURNING CAST(value AS INTEGER)",
        (),
        |row| Ok(row.get::<i64>(0)? as u64),
    )?;
    let revision = format!("{:032x}", rand::random::<u128>());
    write_meta_string_conn(conn, "config_revision", &revision)?;
    conn.record_config_version(version);
    Ok(revision)
}

/// Bumps durable `slash_registry_version` when the Discord slash command
/// registry may have changed (commands table writes / command copies).
pub(crate) fn bump_slash_registry_version_conn(conn: &impl SqlExecutor) -> Result<()> {
    bump_meta_version_conn(conn, "slash_registry_version")?;
    write_meta_string_conn(
        conn,
        "slash_registry_revision",
        &format!("{:032x}", rand::random::<u128>()),
    )
}

/// Only for verified removal/closure transactions under reclaim admission.
/// Existing completed schemas have these fixed rows; missing markers refuse
/// the cleanup rather than silently dropping invalidation floors.
pub(super) fn bump_config_version_reclaim_conn(tx: &crate::db_compat::Transaction) -> Result<()> {
    bump_config_version_reclaim_with_revision_conn(tx).map(|_| ())
}

pub(super) fn bump_config_version_reclaim_with_revision_conn(
    tx: &crate::db_compat::Transaction,
) -> Result<String> {
    anyhow::ensure!(tx.execute_reclaim_metadata_bounded(
        "UPDATE meta SET value=CAST(CAST(value AS INTEGER)+1 AS TEXT) WHERE key='config_version'",
        (), reclaim_meta_bound(tx)?,
    )? == 1, "config_version marker is missing");
    let revision = format!("{:032x}", rand::random::<u128>());
    anyhow::ensure!(
        tx.execute_reclaim_metadata_bounded(
            "UPDATE meta SET value=?1 WHERE key='config_revision'",
            params![revision.as_str()],
            reclaim_meta_bound(tx)?,
        )? == 1,
        "config_revision marker is missing"
    );
    tx.record_config_version(get_config_version_conn(tx)?);
    Ok(revision)
}

pub(super) fn bump_slash_version_reclaim_conn(tx: &crate::db_compat::Transaction) -> Result<()> {
    anyhow::ensure!(tx.execute_reclaim_metadata_bounded(
        "UPDATE meta SET value=CAST(CAST(value AS INTEGER)+1 AS TEXT) WHERE key='slash_registry_version'",
        (), reclaim_meta_bound(tx)?,
    )? == 1, "slash_registry_version marker is missing");
    anyhow::ensure!(
        tx.execute_reclaim_metadata_bounded(
            "UPDATE meta SET value=?1 WHERE key='slash_registry_revision'",
            params![format!("{:032x}", rand::random::<u128>())],
            reclaim_meta_bound(tx)?,
        )? == 1,
        "slash_registry_revision marker is missing"
    );
    Ok(())
}

pub(super) fn reclaim_meta_bound(tx: &impl SqlExecutor) -> Result<u64> {
    Ok(tx.capacity_page_size()?.saturating_mul(1024))
}

pub(super) fn bump_meta_version_conn(conn: &impl SqlExecutor, key: &str) -> Result<()> {
    conn.execute_rows(
        "INSERT INTO meta (key, value) VALUES (?1, '1')
         ON CONFLICT(key) DO UPDATE SET value = CAST(CAST(value AS INTEGER) + 1 AS TEXT)",
        params![key],
        1,
    )?;
    Ok(())
}

pub async fn bump_config_version(db: &Db) -> Result<()> {
    db.with_conn(|conn| {
        let tx = conn.transaction_immediate()?;
        bump_config_version_conn(&tx)?;
        tx.commit()
    })
    .await
}

pub(super) fn get_meta_version_conn(conn: &impl SqlExecutor, key: &str) -> Result<u64> {
    let value: Option<String> = conn
        .query_row("SELECT value FROM meta WHERE key = ?1", params![key], |r| {
            Ok(r.get(0)?)
        })
        .optional()?;
    Ok(meta_version_value(value))
}

fn meta_version_value(raw: Option<String>) -> u64 {
    raw.as_deref().unwrap_or("0").parse::<u64>().unwrap_or(0)
}

pub(super) fn get_config_version_conn(conn: &impl SqlExecutor) -> Result<u64> {
    get_meta_version_conn(conn, "config_version")
}

pub(super) fn get_slash_registry_version_conn(conn: &impl SqlExecutor) -> Result<u64> {
    get_meta_version_conn(conn, "slash_registry_version")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionState {
    pub config: u64,
    pub slash: u64,
    pub config_revision: String,
    pub slash_revision: String,
}

/// Every version poll runs this, so all four markers share one statement.
pub(super) fn get_version_state_conn(conn: &impl SqlExecutor) -> Result<VersionState> {
    conn.query_row(
        "SELECT
           (SELECT value FROM meta WHERE key = 'config_version'),
           (SELECT value FROM meta WHERE key = 'slash_registry_version'),
           (SELECT value FROM meta WHERE key = 'config_revision'),
           (SELECT value FROM meta WHERE key = 'slash_registry_revision')",
        (),
        |row| {
            let config = meta_version_value(row.get(0)?);
            let slash = meta_version_value(row.get(1)?);
            let config_revision = row
                .get::<Option<String>>(2)?
                .unwrap_or_else(|| format!("legacy:{config}"));
            let slash_revision = row
                .get::<Option<String>>(3)?
                .unwrap_or_else(|| format!("legacy:{slash}"));
            Ok(VersionState {
                config,
                slash,
                config_revision,
                slash_revision,
            })
        },
    )
}

pub async fn get_config_version(db: &Db) -> Result<u64> {
    db.with_conn(|conn| get_config_version_conn(conn)).await
}

/// Sync read for process startup (prime poll baseline before traffic).
pub fn get_config_version_sync(db: &Db) -> Result<u64> {
    db.with_conn_sync(|conn| get_config_version_conn(conn))
}

pub async fn get_slash_registry_version(db: &Db) -> Result<u64> {
    db.with_conn(|conn| get_slash_registry_version_conn(conn))
        .await
}

/// A version peek for callers that defer promptly on connection failure.
pub async fn get_version_state(db: &Db) -> Result<VersionState> {
    db.with_conn(|conn| {
        let tx = conn.transaction_consistent_read()?;
        let state = get_version_state_conn(&tx)?;
        tx.finish_read()?;
        Ok(state)
    })
    .await
}

/// Scheduled polls confirm ambiguous read failures on the primary so a lone
/// poll can detect an outage even when the endpoint has no read replica.
pub async fn poll_version_state(db: &Db) -> Result<VersionState> {
    match get_version_state(db).await {
        Err(error) if crate::db_compat::replica_read_unavailable(&error) => {
            get_primary_versions(db).await
        }
        result => result,
    }
}

/// Reads both invalidation counters from a deferred primary snapshot. The
/// statement is not read-only, so remote libSQL still routes it to the primary,
/// and it does not take the writer lock.
pub async fn get_primary_versions(db: &Db) -> Result<VersionState> {
    db.with_conn(|conn| {
        let tx = conn.transaction_primary_snapshot()?;
        let state = get_version_state_conn(&tx)?;
        tx.finish_read()?;
        Ok(state)
    })
    .await
}

/// Sync read for process startup (prime slash-registry poll baseline).
pub fn get_slash_registry_version_sync(db: &Db) -> Result<u64> {
    db.with_conn_sync(|conn| get_slash_registry_version_conn(conn))
}

/// Primary-routed startup baseline. A replica can expose schema metadata before
/// the atomically seeded command registry has converged.
pub fn get_primary_versions_sync(db: &Db) -> Result<VersionState> {
    if let Some(path) = db.sqlite_path()
        && take_starting_state_failure(path)
    {
        anyhow::bail!("database is locked");
    }
    db.with_conn_sync(|conn| {
        let tx = conn.transaction_primary_snapshot()?;
        let state = get_version_state_conn(&tx)?;
        tx.finish_read()?;
        Ok(state)
    })
}

/// Durable terminal settings fallback (`bot.default_prefix` / `bot.retention_days`).
///
/// Stored in `meta` so bot and API share one source of truth when the global
/// settings override is empty. Process-local config alone caused split-brain
/// whenever the two processes loaded different config values.
static STARTING_STATE_FAILURES: parking_lot::Mutex<Vec<(std::path::PathBuf, u32)>> =
    parking_lot::Mutex::new(Vec::new());

/// Fail the next `times` starting-state reads for this database path only.
/// The error is the local startup lock text, so the production retry treats it
/// as retryable. Other databases in the same process are unaffected.
#[doc(hidden)]
pub fn test_fail_starting_state_read(path: &std::path::Path, times: u32) {
    STARTING_STATE_FAILURES
        .lock()
        .push((path.to_path_buf(), times));
}

fn take_starting_state_failure(path: &std::path::Path) -> bool {
    let mut pending = STARTING_STATE_FAILURES.lock();
    let Some(index) = pending.iter().position(|(candidate, _)| candidate == path) else {
        return false;
    };
    if pending[index].1 <= 1 {
        pending.remove(index);
    } else {
        pending[index].1 -= 1;
    }
    true
}

const ACTIVE_BOT_LEASE: &str = "active_bot_lease";
const ACTIVE_BOT_GENERATION: &str = "active_bot_generation";
/// `{generation} {ms}` written by an owner when a shutdown signal begins while
/// its Gateway is connected; `ms` is the last time that coverage was confirmed.
const ACTIVE_BOT_PLANNED_STOP: &str = "active_bot_planned_stop";
/// `{last_alive_ms} planned|unplanned` or `unknown`, written by each fresh claim
/// for the owner it replaced.
const ACTIVE_BOT_PREVIOUS_STOP: &str = "active_bot_previous_stop";
// Renew every 5s; reserve 5s for clock skew. Remote primary stalls must have
// several renewal opportunities before the bot loses confirmed authority.
pub const ACTIVE_BOT_LEASE_TTL_MS: i64 = 60_000;

/// How the previous active bot stopped before this process claimed the lease.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PreviousBotStop {
    /// Planned: last confirmed Gateway coverage. Unplanned: last lease renewal,
    /// which does not prove the Gateway was connected.
    pub last_alive_ms: i64,
    /// The previous owner stopped on a shutdown signal with its Gateway connected.
    pub planned: bool,
}

/// Describe the owner a fresh claim replaces. A planned stop needs both a
/// confirmed release (no lease row left) and a planned-stop marker from that
/// same lease generation. An expired row means the owner never confirmed its
/// release, even after writing a marker, so it is unplanned and dated by its
/// last renewal (one TTL before expiry).
fn previous_bot_stop_value(lease: Option<&str>, marker: Option<&str>, generation: i64) -> String {
    if let Some(value) = lease {
        return value
            .rsplit_once(' ')
            .and_then(|(_, expires)| expires.parse::<i64>().ok())
            .map_or_else(
                || "unknown".to_owned(),
                |expires| {
                    format!(
                        "{} unplanned",
                        expires.saturating_sub(ACTIVE_BOT_LEASE_TTL_MS)
                    )
                },
            );
    }
    marker
        .and_then(|value| value.split_once(' '))
        .filter(|(marked, _)| marked.parse::<i64>().ok() == Some(generation))
        .and_then(|(_, at)| at.parse::<i64>().ok())
        .map_or_else(|| "unknown".to_owned(), |at| format!("{at} planned"))
}

/// The previous owner's stop as recorded by this process's fresh claim.
pub async fn previous_active_bot_stop(db: &Db) -> Result<Option<PreviousBotStop>> {
    let value = db
        .with_conn(|conn| meta_string_conn(conn, ACTIVE_BOT_PREVIOUS_STOP))
        .await?;
    Ok(value.as_deref().and_then(|value| {
        let (at, kind) = value.split_once(' ')?;
        let planned = match kind {
            "planned" => true,
            "unplanned" => false,
            _ => return None,
        };
        Some(PreviousBotStop {
            last_alive_ms: at.parse().ok().filter(|at| *at > 0)?,
            planned,
        })
    }))
}

/// Mark that the current owner stopped on a shutdown signal with Gateway coverage
/// until `covered_until_ms`. It is separate from the lease release so a failed
/// marker write never blocks the release.
pub async fn record_planned_active_bot_stop(
    db: &Db,
    instance: &str,
    covered_until_ms: i64,
) -> Result<()> {
    anyhow::ensure!(valid_bot_instance(instance), "invalid active-bot instance");
    let instance = instance.to_owned();
    db.with_conn(move |conn| {
        let mut tx = conn.transaction_primary_write()?;
        let current = meta_string_conn(&tx, ACTIVE_BOT_LEASE)?;
        if !current
            .as_deref()
            .is_some_and(|value| value.starts_with(&format!("{instance} ")))
        {
            tx.finish_read()?;
            return Ok(());
        }
        let generation =
            generation_value(meta_string_conn(&tx, ACTIVE_BOT_GENERATION)?.as_deref())?;
        tx.ensure_mutation_receipt()?;
        write_meta_string_conn(
            &tx,
            ACTIVE_BOT_PLANNED_STOP,
            &format!("{generation} {covered_until_ms}"),
        )?;
        tx.commit()
    })
    .await
}

fn valid_bot_instance(instance: &str) -> bool {
    instance.len() == 32 && instance.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn lease_blocks(current: Option<&str>, instance: &str, now_ms: i64) -> bool {
    let Some(value) = current else {
        return false;
    };
    let Some((owner, expires)) = value.rsplit_once(' ') else {
        return false;
    };
    let Ok(expires) = expires.parse::<i64>() else {
        return false;
    };
    owner != instance && expires > now_ms
}

/// The current owner still holds an unexpired row. Expired and foreign rows are fresh claims.
fn lease_is_renewal(current: Option<&str>, instance: &str, now_ms: i64) -> bool {
    let Some(value) = current else {
        return false;
    };
    let Some((owner, expires)) = value.rsplit_once(' ') else {
        return false;
    };
    let Ok(expires) = expires.parse::<i64>() else {
        return false;
    };
    owner == instance && expires > now_ms
}

fn generation_value(raw: Option<&str>) -> Result<i64> {
    let Some(raw) = raw else {
        return Ok(0);
    };
    let value = raw
        .parse::<i64>()
        .context("active bot generation is corrupt")?;
    anyhow::ensure!(value >= 0, "active bot generation is corrupt");
    Ok(value)
}

/// Take or renew the active-bot lease under the writer lock.
///
/// A fresh lease (row absent, expired, or owned by someone else) increments
/// `active_bot_generation` in the same transaction. A renewal by the current
/// owner keeps that generation. `refuse` is checked after the lock is held.
/// When it is set, this does not write, so a shutdown that already started
/// cannot reclaim the lease.
/// Claims (including the unarmed renewal fallback) intentionally use ordinary
/// growth admission: lease/generation metadata and remote recovery receipts can
/// allocate storage. A paused runtime or insufficient headroom returns an error
/// without changing authority. Only an already-armed owner's dedicated renewal
/// CAS avoids that admission; see docs/DATABASE-CAPACITY.md for recovery.
pub async fn claim_active_bot(
    db: &Db,
    instance: &str,
    now_ms: i64,
    refuse: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> Result<bool> {
    anyhow::ensure!(valid_bot_instance(instance), "invalid active-bot instance");
    let instance = instance.to_owned();
    let armed = instance.clone();
    let generation = db
        .with_ungated_conn(move |conn| {
            // This transaction writes the lease row. It must commit even when a
            // previous owner is still armed on the pool.
            conn.set_expected_lease_owner(None);
            let mut tx = conn.transaction_primary_write()?;
            if refuse.load(std::sync::atomic::Ordering::Acquire) {
                tx.finish_read()?;
                return Ok(None);
            }
            let current = meta_string_conn(&tx, ACTIVE_BOT_LEASE)?;
            if lease_blocks(current.as_deref(), &instance, now_ms) {
                tx.finish_read()?;
                return Ok(None);
            }
            let renewal = lease_is_renewal(current.as_deref(), &instance, now_ms);
            let stored =
                generation_value(meta_string_conn(&tx, ACTIVE_BOT_GENERATION)?.as_deref())?;
            let generation = if renewal {
                if stored > 0 { stored } else { 1 }
            } else {
                stored
                    .checked_add(1)
                    .context("active bot generation overflow")?
            };
            let mut expires = now_ms.saturating_add(ACTIVE_BOT_LEASE_TTL_MS);
            if renewal {
                // The unarmed renewal fallback must also preserve a later expiry.
                let (_, previous) = current
                    .as_deref()
                    .and_then(|value| value.rsplit_once(' '))
                    .context("active bot lease renewal missing expiry")?;
                expires = expires.max(previous.parse::<i64>()?);
            }
            let previous_stop = if renewal {
                None
            } else {
                let marker = meta_string_conn(&tx, ACTIVE_BOT_PLANNED_STOP)?;
                Some(previous_bot_stop_value(
                    current.as_deref(),
                    marker.as_deref(),
                    stored,
                ))
            };
            tx.ensure_mutation_receipt()?;
            write_meta_string_conn(&tx, ACTIVE_BOT_LEASE, &format!("{instance} {expires}"))?;
            if !renewal || stored == 0 {
                write_meta_string_conn(&tx, ACTIVE_BOT_GENERATION, &generation.to_string())?;
            }
            if let Some(previous_stop) = previous_stop {
                write_meta_string_conn(&tx, ACTIVE_BOT_PREVIOUS_STOP, &previous_stop)?;
            }
            tx.commit()?;
            Ok(Some(generation))
        })
        .await?;
    let Some(generation) = generation else {
        return Ok(false);
    };
    db.arm_writer_term(&armed, generation);
    Ok(true)
}

/// Renew only an already-armed owner; startup and generation-zero claims keep
/// the interactive claim path. A zero-row CAS means authority has been lost.
pub async fn renew_active_bot(
    db: &Db,
    instance: &str,
    now_ms: i64,
    deadline: std::time::Instant,
    refuse: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> Result<bool> {
    let now = db
        .lease_runtime
        .as_ref()
        .unwrap_or(&db.runtime)
        .lease_clock();
    anyhow::ensure!(
        now() < deadline,
        "active-bot lease authority window expired"
    );
    anyhow::ensure!(valid_bot_instance(instance), "invalid active-bot instance");
    let generation = {
        let lease = db.lease_state.lock();
        lease
            .generation
            .filter(|generation| *generation > 0 && lease.owner.as_deref() == Some(instance))
    };
    let Some(generation) = generation else {
        return claim_active_bot(db, instance, now_ms, refuse).await;
    };
    let instance = instance.to_owned();
    let cas_now = now.clone();
    let renewed = db
        .with_lease_conn(move |conn| {
            if refuse.load(std::sync::atomic::Ordering::Acquire) {
                return Ok(false);
            }
            let expires = now_ms.saturating_add(ACTIVE_BOT_LEASE_TTL_MS);
            Ok(conn.execute_lease_cas(
                crate::db_compat::ACTIVE_BOT_LEASE_CAS,
                params![
                    format!("{instance} {expires}"),
                    format!("{instance} "),
                    now_ms,
                    generation.to_string()
                ],
                deadline.saturating_duration_since(cas_now()),
            )? == 1)
        })
        .await
        .map_err(|error| {
            // The activation loop treats this client deadline as fatal. The CAS
            // is idempotent, so a lost attempt must stay retriable until the
            // authority window itself is gone.
            if is_database_operation_timeout(&error) {
                anyhow::anyhow!("active-bot lease renewal timed out")
            } else {
                error
            }
        })?;
    // The runtime may poll a ready response before its deadline timer.
    anyhow::ensure!(
        now() < deadline,
        "active-bot lease renewal completed too late"
    );
    Ok(renewed)
}

/// Renew an already-armed active-bot lease while this exact bot instance holds
/// backup/restore maintenance (`restore_fence = '1'`). Still requires exact
/// owner + generation match so a displaced writer never renews.
pub async fn renew_active_bot_during_backup_maintenance(
    db: &Db,
    instance: &str,
    now_ms: i64,
) -> Result<bool> {
    anyhow::ensure!(valid_bot_instance(instance), "invalid active-bot instance");
    let generation = {
        let lease = db.lease_state.lock();
        lease
            .generation
            .filter(|generation| *generation > 0 && lease.owner.as_deref() == Some(instance))
    };
    let Some(generation) = generation else {
        return Ok(false);
    };
    let raw = db.raw_database();
    let conn = raw.connect().context("connect for backup lease renewal")?;
    let expires = now_ms.saturating_add(ACTIVE_BOT_LEASE_TTL_MS);
    let updated = conn
        .execute(
            "UPDATE meta
             SET value = ?2 || max(CAST(substr(value, 34) AS INTEGER), CAST(substr(?1, 34) AS INTEGER))
             WHERE key = 'active_bot_lease'
               AND substr(value, 1, 33) = ?2
               AND CAST(substr(value, 34) AS INTEGER) > ?3
               AND (SELECT value FROM meta WHERE key = 'active_bot_generation') = ?4",
            libsql::params![
                format!("{instance} {expires}"),
                format!("{instance} "),
                now_ms,
                generation.to_string(),
            ],
        )
        .await
        .context("backup maintenance lease renewal failed")?;
    Ok(updated == 1)
}

/// Drop the lease only when this instance still owns the row.
///
/// The generation is left in place. The next fresh claim increments it.
pub async fn release_active_bot(db: &Db, instance: &str) -> Result<()> {
    anyhow::ensure!(valid_bot_instance(instance), "invalid active-bot instance");
    let instance = instance.to_owned();
    db.with_ungated_conn(move |conn| {
        // The delete removes the row this commit would re-read. Ownership is
        // checked below; the pool stays armed so later commits fail.
        conn.set_expected_lease_owner(None);
        let mut tx = conn.transaction_primary_write()?;
        let current = meta_string_conn(&tx, ACTIVE_BOT_LEASE)?;
        let owned = current
            .as_deref()
            .is_some_and(|value| value.starts_with(&format!("{instance} ")));
        if !owned {
            tx.finish_read()?;
            return Ok(());
        }
        tx.ensure_mutation_receipt()?;
        let owner_prefix = format!("{instance} ");
        tx.execute_rows(
            "DELETE FROM meta WHERE key = ?1 AND substr(value, 1, length(?2)) = ?2",
            params![ACTIVE_BOT_LEASE, owner_prefix],
            1,
        )?;
        tx.commit()?;
        Ok(())
    })
    .await
}

pub(super) const META_TERMINAL_DEFAULTS: &str = "settings_terminal_defaults";
/// Written only after a bot has completed the entire bootstrap sequence.
/// The API must not treat schema version alone as a readiness signal.
pub(super) const META_BOOTSTRAP_COMPLETE: &str = "bootstrap_complete";
/// Bump when heal logic changes so every DB re-runs migration once.
pub(super) const SETTINGS_HEAL_GENERATION: &str = "3";
pub(super) const META_SETTINGS_HEAL_GENERATION: &str = "settings_heal_generation";
pub(super) const META_SETTINGS_HEAL_CHECKSUM: &str = "settings_heal_checksum";

pub fn meta_string_conn(conn: &impl SqlExecutor, key: &str) -> Result<Option<String>> {
    conn.query_row("SELECT value FROM meta WHERE key = ?1", params![key], |r| {
        Ok(r.get(0)?)
    })
    .optional()
    .context("meta lookup failed")
}

pub fn write_meta_string_conn(conn: &impl SqlExecutor, key: &str, value: &str) -> Result<()> {
    conn.execute_rows(
        "INSERT INTO meta (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
        1,
    )?;
    Ok(())
}

pub(super) fn write_terminal_defaults_meta(
    conn: &Connection,
    configured: &GuildSettings,
) -> Result<GuildSettings> {
    let tx = conn.transaction_immediate()?;
    let prev = meta_string_conn(&tx, META_TERMINAL_DEFAULTS)?;
    let mut defaults = configured.clone();
    // A changed process configuration can reach a frozen guild through both
    // inheritance layers. Seed and heal against the values we actually publish.
    if let Some(raw) = &prev
        && let Ok(old) = terminal_defaults_from_json(raw)
        && old != defaults
    {
        let (prefix, retention): (bool, bool) = tx.query_row(
            "SELECT count(*) FILTER (WHERE path='$.prefix'),
                    count(*) FILTER (WHERE path='$.retention_days')
             FROM fenced_inherited_settings WHERE global_value IS NULL",
            (),
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        if prefix {
            defaults.prefix = old.prefix;
        }
        if retention {
            defaults.retention_days = old.retention_days;
        }
    }
    let json = serde_json::json!({
        "prefix": defaults.prefix,
        "retention_days": defaults.retention_days,
    });
    let json = json.to_string();
    write_meta_string_conn(&tx, META_TERMINAL_DEFAULTS, &json)?;
    // Bump only when an existing meta value changes (not first seed).
    if let Some(p) = prev
        && p != json
    {
        bump_config_version_conn(&tx)?;
    }
    tx.commit()?;
    Ok(defaults)
}

pub(super) fn read_terminal_defaults_meta(
    conn: &impl SqlExecutor,
) -> Result<Option<GuildSettings>> {
    let value = meta_string_conn(conn, META_TERMINAL_DEFAULTS)?;
    let Some(raw) = value else {
        return Ok(None);
    };
    Ok(Some(terminal_defaults_from_json(&raw)?))
}

pub(crate) fn terminal_defaults_from_json(raw: &str) -> Result<GuildSettings> {
    let v: serde_json::Value = serde_json::from_str(raw)
        .with_context(|| format!("corrupt meta.{META_TERMINAL_DEFAULTS}"))?;
    Ok(GuildSettings {
        prefix: v
            .get("prefix")
            .and_then(|p| p.as_str())
            .unwrap_or(GuildSettings::default().prefix.as_str())
            .to_string(),
        bot_name: GuildSettings::default().bot_name,
        retention_days: v
            .get("retention_days")
            .and_then(|r| r.as_u64())
            .map(|r| r as u32)
            .unwrap_or(GuildSettings::default().retention_days),
    })
}

/// Whether a migrate-open must hide `bootstrap_complete` from the API.
///
/// An already-bootstrapped reconnect must not clear the marker: a later
/// retryable pool failure would otherwise block API start for the whole
/// remote retry window. Transport errors propagate so the retry loop can
/// run without deleting a valid marker.
///
/// The decision is primary-routed. A lagging replica can omit a marker the
/// primary already published; clearing from that stale view would fence a
/// ready database. Writes (`clear_bootstrap_complete`) already go to the
/// primary — the read that authorizes them must too.
pub(super) fn migrate_open_fence(conn: &Connection) -> Result<ApiBootstrapFence> {
    let tx = conn.transaction_primary_write()?;
    let needed = match ensure_schema_current(&tx) {
        Ok(()) => match ensure_bootstrap_complete(&tx) {
            Ok(()) => Ok(ApiBootstrapFence::PreserveReady),
            Err(error) if is_schema_not_ready(&error) => Ok(ApiBootstrapFence::Required),
            Err(error) => Err(error),
        },
        Err(error) if is_schema_not_ready(&error) => Ok(ApiBootstrapFence::Required),
        Err(error) => Err(error),
    };
    match tx.finish_read() {
        Ok(()) => needed,
        Err(finish_error) => needed.and(Err(finish_error)),
    }
}

/// Prove a token can mutate. Startup no longer calls this; the first WebUI
/// write fails closed. The query-only regression still uses it.
#[cfg(test)]
pub(super) fn ensure_api_writes_allowed(conn: &Connection) -> Result<()> {
    let tx = conn
        .transaction_primary_write()
        .map_err(annotate_readonly_token)?;
    tx.probe_write_permission()
        .map_err(annotate_readonly_token)?;
    tx.finish_read().map_err(annotate_readonly_token)?;
    Ok(())
}

fn annotate_readonly_token(error: anyhow::Error) -> anyhow::Error {
    if super::is_rejected_remote_auth(&error) {
        return anyhow::Error::new(RemoteTokenCannotWrite(format!("{error:#}")));
    }
    error
}

pub(super) fn ensure_bootstrap_complete(conn: &impl SqlExecutor) -> Result<()> {
    let expected = CORE_SCHEMA_VERSION.to_string();
    if meta_string_conn(conn, META_BOOTSTRAP_COMPLETE)?.as_deref() != Some(expected.as_str()) {
        return Err(SchemaNotReady(
            "database bootstrap is incomplete. Start jmodguard-bot once first, then start jmodguard-api."
                .into(),
        )
        .into());
    }
    Ok(())
}

pub(super) fn clear_bootstrap_complete(conn: &Connection) -> Result<()> {
    let tx = conn.transaction_primary_write()?;
    let has_meta: i64 = tx.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='meta'",
        (),
        |r| Ok(r.get(0)?),
    )?;
    if has_meta != 0 {
        // This runs before the receipt schema is available on old databases.
        // Use the same bounded, independently reconciled maintenance path as
        // migrations; ordinary reclaim requires a prepared receipt/fence.
        debug_assert_eq!(META_BOOTSTRAP_COMPLETE, "bootstrap_complete");
        tx.execute_batch_bounded(
            "DELETE FROM meta WHERE key = 'bootstrap_complete'",
            tx.capacity_page_size()?.saturating_mul(1024),
        )?;
    }
    match tx.commit() {
        Ok(()) => {}
        Err(error) if is_database_commit_indeterminate(&error) => {
            // This marker deletion is also pre-receipt during an initial
            // bootstrap. Re-read it through a new primary snapshot: absent
            // establishes that a lost response did not leave an API-visible
            // stale-ready marker behind.
            let verify = conn.transaction_primary_write().and_then(|check| {
                let cleared = if has_meta == 0 {
                    true
                } else {
                    meta_string_conn(&check, META_BOOTSTRAP_COMPLETE)?.is_none()
                };
                check.finish_read()?;
                Ok(cleared)
            });
            match verify {
                Ok(true) => tracing::warn!(
                    "bootstrap-marker commit response was lost; authoritative read confirms it cleared"
                ),
                Ok(false) => return Err(error),
                Err(verify_error) => {
                    return Err(error.context(format!(
                        "bootstrap-marker commit was indeterminate and authoritative verification failed: {verify_error:#}"
                    )));
                }
            }
        }
        Err(error) => return Err(error),
    }
    Ok(())
}

/// Terminal defaults for settings resolution — always read from durable meta.
pub(super) fn terminal_defaults_conn(conn: &impl SqlExecutor) -> Result<GuildSettings> {
    read_terminal_defaults_meta(conn)?.ok_or_else(|| {
        anyhow::anyhow!("meta.settings_terminal_defaults is missing; start jmodguard-bot first")
    })
}

/// Deterministic FNV-1a 64-bit mix (stable across processes/restarts).
///
/// `DefaultHasher` is randomly seeded per process, so a checksum written by the
/// bot never matched after an API/bot restart — the heal fast-path was dead.
pub(super) fn fnv1a64_mix(hash: u64, bytes: &[u8]) -> u64 {
    const FNV_PRIME: u64 = 0x100000001b3;
    let mut hash = hash;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

pub(super) fn guild_settings_checksum_conn(conn: &impl SqlExecutor) -> Result<u64> {
    let mut stmt =
        conn.prepare("SELECT guild_id, settings FROM guild_settings ORDER BY guild_id")?;
    let rows = stmt.query_map((), |r| Ok((r.get::<i64>(0)?, r.get::<String>(1)?)))?;
    // FNV-1a offset basis — fixed seed so bot and API agree on the same DB.
    let mut hash = 0xcbf29ce484222325u64;
    for row in rows {
        let (guild_id, settings) = row?;
        hash = fnv1a64_mix(hash, &guild_id.to_le_bytes());
        hash = fnv1a64_mix(hash, settings.as_bytes());
        // Row separator so adjacent (id, json) pairs cannot collide by concatenation.
        hash = fnv1a64_mix(hash, &[0xff]);
    }
    Ok(hash)
}

/// Keep heal fast-path accurate after any committed `guild_settings` mutation.
pub(super) fn refresh_settings_heal_checksum_conn(conn: &impl SqlExecutor) -> Result<()> {
    let checksum = guild_settings_checksum_conn(conn)?;
    write_meta_string_conn(
        conn,
        META_SETTINGS_HEAL_GENERATION,
        SETTINGS_HEAL_GENERATION,
    )?;
    write_meta_string_conn(conn, META_SETTINGS_HEAL_CHECKSUM, &checksum.to_string())?;
    Ok(())
}

/// Runtime settings writers already produce normalized rows. Invalidate the
/// startup-heal fast-path cheaply instead of rescanning every guild's settings
/// while holding the primary writer transaction; the next bot bootstrap will
/// verify/heal once and publish a fresh checksum.
pub(super) fn invalidate_settings_heal_checksum_conn(conn: &impl SqlExecutor) -> Result<()> {
    conn.execute_reclaim(
        "DELETE FROM meta WHERE key IN (?1, ?2)",
        params![META_SETTINGS_HEAL_GENERATION, META_SETTINGS_HEAL_CHECKSUM],
    )?;
    Ok(())
}

const SEED_META_MARKERS: [&str; 7] = [
    "invite_description_v1",
    "readable_log_defaults_v1",
    "attachment_delete_template_v1",
    "retained_message_templates_v1",
    "retained_bulk_status_template_v1",
    "embed_log_defaults_v1",
    VELOCITY_DRY_RUN_MARKER,
];

const VELOCITY_DRY_RUN_MARKER: &str = "velocity_dry_run_upgrade_v1";
/// Set when the velocity upgrade ran on an existing install. Configuration
/// reads then resolve a missing global velocity rule to dry-run.
pub(super) const META_VELOCITY_DEFAULT_DRY_RUN: &str = "velocity_default_dry_run";

/// Unix millis of the last gateway IDENTIFY this process was about to send.
/// A restart reads it so a crash loop cannot identify again inside the same
/// session-start window.
pub const META_GATEWAY_IDENTIFY_MS: &str = "gateway_last_identify_ms";

fn sql_text(value: &str) -> String {
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('\'');
    for ch in value.chars() {
        if ch == '\'' {
            quoted.push('\'');
        }
        quoted.push(ch);
    }
    quoted.push('\'');
    quoted
}

fn seed_batch_growth(sql: &str) -> u64 {
    (sql.len() as u64).saturating_mul(4).saturating_add(65_536)
}

fn total_changes(conn: &impl SqlExecutor) -> Result<i64> {
    conn.query_row("SELECT total_changes()", (), |row| Ok(row.get(0)?))
}

/// Legacy Stats rows the every-boot upgrade still rewrites after the one-time
/// presentation marker is set. The payloads must match the UPDATE literals.
fn legacy_stats_payloads(shipped: &crate::types::CommandDef) -> Result<(String, String)> {
    let mut without_alias = shipped.clone();
    without_alias.category = "Utility".into();
    without_alias.permission = "everyone".into();
    without_alias.description =
        "This server's retained moderation counts (records, warns, bans).".into();
    without_alias.aliases.clear();
    let mut with_alias = without_alias.clone();
    with_alias.aliases = vec!["status".into()];
    Ok((
        serde_json::to_string(&without_alias)?,
        serde_json::to_string(&with_alias)?,
    ))
}

fn legacy_setname_payload(shipped: &crate::types::CommandDef) -> Result<String> {
    let mut legacy = shipped.clone();
    legacy.description =
        "Set the bot's nickname in this server (omit / clear / - to reset).".into();
    legacy.response = "Bot nickname set to {name}".into();
    Ok(serde_json::to_string(&legacy)?)
}

pub(crate) fn legacy_kick_ban_usage_payload(
    shipped: &crate::types::CommandDef,
    usage: &str,
) -> Result<String> {
    let mut legacy = shipped.clone();
    legacy.usage = usage.into();
    Ok(serde_json::to_string(&legacy)?)
}

const KICK_BAN_DM_USAGE_MARKER: &str = "kick_ban_dm_usage_v1";

fn kick_ban_dm_usage_needs_upgrade(conn: &impl SqlExecutor) -> Result<bool> {
    for cmd in crate::defaults::default_commands() {
        let (name, legacy_usage) = match cmd.name.as_str() {
            "kick" => ("kick", "!kick <user> [reason]"),
            "ban" => ("ban", "!ban <user> [reason]"),
            _ => continue,
        };
        let legacy = legacy_kick_ban_usage_payload(&cmd, legacy_usage)?;
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM commands WHERE name = ?1 AND data = ?2",
            params![name, legacy],
            |row| Ok(row.get(0)?),
        )?;
        if count > 0 {
            return Ok(true);
        }
    }
    Ok(false)
}

fn kick_ban_dm_usage_upgrade_sql() -> Result<String> {
    let mut sql = String::new();
    for cmd in crate::defaults::default_commands() {
        if cmd.name == "kick" {
            sql.push_str(&format!(
                "UPDATE commands SET data = {} WHERE name = 'kick' AND data = {};\n",
                sql_text(&serde_json::to_string(&cmd)?),
                sql_text(&legacy_kick_ban_usage_payload(
                    &cmd,
                    "!kick <user> [reason]"
                )?)
            ));
        }
        if cmd.name == "ban" {
            sql.push_str(&format!(
                "UPDATE commands SET data = {} WHERE name = 'ban' AND data = {};\n",
                sql_text(&serde_json::to_string(&cmd)?),
                sql_text(&legacy_kick_ban_usage_payload(
                    &cmd,
                    "!ban <user> [reason]"
                )?)
            ));
        }
    }
    Ok(sql)
}

/// Rewrites legacy kick/ban usage strings on every guild row, including when
/// global seeding is already satisfied. Idempotent: runs whenever migrate-open
/// sees a satisfied seed so guild-scoped rows are not skipped after the marker
/// is first written.
pub(super) fn upgrade_legacy_kick_ban_usage_conn(conn: &mut Connection) -> Result<()> {
    let marker_missing = meta_string_conn(conn, KICK_BAN_DM_USAGE_MARKER)?.is_none();
    if !kick_ban_dm_usage_needs_upgrade(conn)? {
        if marker_missing {
            write_meta_string_conn(conn, KICK_BAN_DM_USAGE_MARKER, "1")?;
        }
        return Ok(());
    }
    let body = kick_ban_dm_usage_upgrade_sql()?;
    let tx = conn.transaction_immediate()?;
    let before = total_changes(&tx)?;
    tx.execute_batch_bounded(&body, seed_batch_growth(&body))?;
    let changed = total_changes(&tx)? > before;
    if changed {
        bump_config_version_conn(&tx)?;
        bump_slash_registry_version_conn(&tx)?;
    }
    if changed || meta_string_conn(&tx, KICK_BAN_DM_USAGE_MARKER)?.is_none() {
        write_meta_string_conn(&tx, KICK_BAN_DM_USAGE_MARKER, "1")?;
    }
    tx.commit()?;
    Ok(())
}

/// True when a migrate-open has nothing left to write. The check is one short
/// primary read. The previous seed held BEGIN IMMEDIATE across every default
/// row, and each statement was its own Hrana round trip.
pub(crate) fn globals_seed_satisfied(conn: &Connection) -> Result<bool> {
    let tx = conn.transaction_primary_write()?;
    let satisfied = globals_seed_satisfied_tx(&tx)?;
    tx.finish_read()?;
    Ok(satisfied)
}

fn globals_seed_satisfied_tx(conn: &impl SqlExecutor) -> Result<bool> {
    for key in SEED_META_MARKERS {
        if meta_string_conn(conn, key)?.as_deref() != Some("1") {
            return Ok(false);
        }
    }
    // An old binary can restore the obsolete wording after the marker was set.
    // Re-enter the existing seed transaction to repair it and bump config once.
    let obsolete_invite: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM rules WHERE rule_id = 'invite' AND
         CASE WHEN json_valid(data) THEN json_extract(data, '$.description') END = ?1)",
        params![crate::defaults::OLD_INVITE_DESCRIPTION],
        |row| Ok(row.get(0)?),
    )?;
    if obsolete_invite {
        return Ok(false);
    }
    // Counts are not enough. The pre-batch seed ran INSERT OR IGNORE for every
    // shipped key on each boot, so a deleted default came back and a customized
    // row did not. An extra custom row must not hide a missing shipped key.
    if !shipped_global_keys_present(conn)? {
        return Ok(false);
    }
    let stats = crate::defaults::default_commands()
        .into_iter()
        .find(|cmd| cmd.name == "stats")
        .context("shipped stats command")?;
    let (stats_without_alias, stats_with_alias) = legacy_stats_payloads(&stats)?;
    let legacy_stats: i64 = conn.query_row(
        "SELECT COUNT(*) FROM commands WHERE name = 'stats' AND data IN (?1, ?2)",
        params![stats_without_alias, stats_with_alias],
        |row| Ok(row.get(0)?),
    )?;
    if legacy_stats > 0 {
        return Ok(false);
    }
    let setname = crate::defaults::default_commands()
        .into_iter()
        .find(|cmd| cmd.name == "setname")
        .context("shipped setname command")?;
    let legacy_setname: i64 = conn.query_row(
        "SELECT COUNT(*) FROM commands WHERE guild_id = ?1 AND name = 'setname' AND data = ?2",
        params![GLOBAL_SCOPE, legacy_setname_payload(&setname)?],
        |row| Ok(row.get(0)?),
    )?;
    Ok(legacy_setname == 0)
}

/// True when every shipped global key is present. Payloads are not compared:
/// INSERT OR IGNORE restores a missing key and leaves an edited one in place.
fn shipped_global_keys_present(conn: &impl SqlExecutor) -> Result<bool> {
    let settings: i64 = conn.query_row(
        "SELECT COUNT(*) FROM guild_settings WHERE guild_id = ?1",
        params![GLOBAL_SCOPE],
        |row| Ok(row.get(0)?),
    )?;
    if settings < 1 {
        return Ok(false);
    }
    let rules = count_global_keys(conn, "rules", "rule_id", &crate::types::RULE_IDS)?;
    if rules != crate::types::RULE_IDS.len() as i64 {
        return Ok(false);
    }
    let commands = crate::defaults::default_global_seed_commands();
    let command_names: Vec<String> = commands.iter().map(|cmd| cmd.name.to_lowercase()).collect();
    let command_refs: Vec<&str> = command_names.iter().map(String::as_str).collect();
    if count_global_keys(conn, "commands", "name", &command_refs)? != command_refs.len() as i64 {
        return Ok(false);
    }
    let templates = crate::defaults::default_templates();
    let events: Vec<&str> = templates.iter().map(|(event, _)| *event).collect();
    Ok(count_global_keys(conn, "templates", "event_type", &events)? == events.len() as i64)
}

fn count_global_keys(
    conn: &impl SqlExecutor,
    table: &str,
    column: &str,
    keys: &[&str],
) -> Result<i64> {
    anyhow::ensure!(
        matches!(
            (table, column),
            ("rules", "rule_id") | ("commands", "name") | ("templates", "event_type")
        ),
        "seed presence check uses a fixed table"
    );
    anyhow::ensure!(!keys.is_empty(), "shipped key list is empty");
    let list = keys
        .iter()
        .map(|key| sql_text(key))
        .collect::<Vec<_>>()
        .join(", ");
    conn.query_row(
        &format!(
            "SELECT COUNT(*) FROM {table} WHERE guild_id = {GLOBAL_SCOPE} AND {column} IN ({list})"
        ),
        (),
        |row| Ok(row.get(0)?),
    )
}

pub(super) fn seed_globals_conn(
    conn: &mut Connection,
    default_prefix: &str,
    retention_days: u32,
    terminal: &GuildSettings,
) -> Result<()> {
    if globals_seed_satisfied(conn)? {
        upgrade_legacy_kick_ban_usage_conn(conn)?;
        return Ok(());
    }
    let tx = conn.transaction_immediate()?;
    // One query decides the status-alias collision. The writes below are a
    // single Hrana batch per group, not one round trip per default row.
    let mut stmt = tx.prepare("SELECT data FROM commands")?;
    let rows = stmt.query_map((), |row| Ok(row.get::<String>(0)?))?;
    let mut status_taken = false;
    for row in rows {
        if let Ok(command) = serde_json::from_str::<crate::types::CommandDef>(&row?)
            && command.name != "stats"
            && command.matches("status")
        {
            status_taken = true;
        }
    }
    drop(stmt);
    let (body_sql, command_sql, markers) =
        seed_globals_sql(default_prefix, retention_days, terminal, &tx, status_taken)?;
    let before = total_changes(&tx)?;
    tx.execute_batch_bounded(&body_sql, seed_batch_growth(&body_sql))?;
    let after_body = total_changes(&tx)?;
    tx.execute_batch_bounded(&command_sql, seed_batch_growth(&command_sql))?;
    let after_commands = total_changes(&tx)?;
    // Marker rows are not configuration changes. Write them after the delta so
    // a one-time flag cannot bump config_version by itself or twice.
    let body_changed = after_body > before;
    let commands_changed = after_commands > after_body;
    if body_changed || commands_changed {
        bump_config_version_conn(&tx)?;
    }
    if commands_changed {
        bump_slash_registry_version_conn(&tx)?;
    }
    for key in markers {
        write_meta_string_conn(&tx, key, "1")?;
    }
    tx.commit()?;
    upgrade_legacy_kick_ban_usage_conn(conn)?;
    Ok(())
}

/// Every adoptable database was seeded by a binary that wrote the earlier
/// seed markers; the schema baseline does not, so a new install has none.
fn existing_install_conn(conn: &impl SqlExecutor) -> Result<bool> {
    for key in SEED_META_MARKERS {
        if key != VELOCITY_DRY_RUN_MARKER && meta_string_conn(conn, key)?.is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Velocity now counts ordinary messages, so on an existing install every
/// stored velocity rule that still matches the shipped default starts in
/// dry-run once. Edited rules keep their settings (name and description are
/// only labels), and a guild with a persisted write fence is left unchanged.
/// A missing global row is handled by the install default instead.
fn velocity_dry_run_upgrade_sql(conn: &impl SqlExecutor) -> Result<String> {
    let index = crate::types::RULE_IDS
        .iter()
        .position(|id| *id == "velocity")
        .context("shipped velocity rule")?;
    let shipped = crate::defaults::default_rules()
        .into_iter()
        .nth(index)
        .context("shipped velocity rule")?;
    let shipped_value = serde_json::to_value(&shipped)?;
    let mut sql = String::new();
    let mut stmt = conn.prepare("SELECT guild_id, data FROM rules WHERE rule_id = 'velocity'")?;
    let rows = stmt.query_map((), |row| Ok((row.get::<i64>(0)?, row.get::<String>(1)?)))?;
    for row in rows {
        let (guild_id, data) = row?;
        let Ok(mut stored) = serde_json::from_str::<crate::types::RuleDef>(&data) else {
            continue;
        };
        stored.name.clone_from(&shipped.name);
        stored.description.clone_from(&shipped.description);
        // Compare behavior, not JSON: omitted and legacy values resolve as the
        // bot reads them. Unknown extra keys still count as customized.
        let known_keys = stored.params.as_object().is_none_or(|params| {
            params
                .keys()
                .all(|key| key == "window_secs" || key == "max_messages")
        });
        if known_keys {
            stored.params = serde_json::json!({
                "window_secs": crate::types::velocity_window_secs(&stored.params),
                "max_messages": crate::types::velocity_max_messages(&stored.params),
            });
        }
        if serde_json::to_value(&stored)? == shipped_value {
            sql.push_str(&velocity_dry_run_update_sql(guild_id, &data));
        }
    }
    Ok(sql)
}

fn velocity_dry_run_update_sql(guild_id: i64, data: &str) -> String {
    format!(
        "UPDATE rules SET data = json_set(data, '$.dry_run', json('true')) \
         WHERE guild_id = {guild_id} AND rule_id = 'velocity' AND data = {} \
         AND NOT EXISTS (SELECT 1 FROM guild_write_fences WHERE guild_id = {guild_id});\n",
        sql_text(data)
    )
}

fn seed_globals_sql(
    default_prefix: &str,
    retention_days: u32,
    terminal: &GuildSettings,
    conn: &impl SqlExecutor,
    status_taken: bool,
) -> Result<(String, String, Vec<&'static str>)> {
    let mut body = String::new();
    let mut commands = String::new();
    let mut markers = Vec::new();
    let seeded = GuildSettingsOverride {
        prefix: Some(default_prefix.to_string()),
        bot_name: None,
        retention_days: Some(retention_days),
    };
    let global_settings = normalize_settings_override_against_parent(&seeded, terminal);
    let json = if global_settings.is_empty() {
        "{}".to_string()
    } else {
        serde_json::to_string(&global_settings)?
    };
    body.push_str(&format!(
        "INSERT INTO guild_settings (guild_id, settings) SELECT {GLOBAL_SCOPE}, {} \
         WHERE NOT EXISTS (SELECT 1 FROM guild_settings WHERE guild_id={GLOBAL_SCOPE});\n",
        sql_text(&json)
    ));
    // Decide the install's velocity default before seeding a missing global
    // row: once an existing install upgraded, a reseeded row starts dry-run.
    let velocity_upgrade =
        meta_string_conn(conn, VELOCITY_DRY_RUN_MARKER)?.is_none() && existing_install_conn(conn)?;
    let velocity_dry_default =
        velocity_upgrade || meta_string_conn(conn, META_VELOCITY_DEFAULT_DRY_RUN)?.is_some();
    for (i, rule) in crate::defaults::install_default_rules(velocity_dry_default)
        .iter()
        .enumerate()
    {
        body.push_str(&format!(
            "INSERT OR IGNORE INTO rules (guild_id, rule_id, data) VALUES ({GLOBAL_SCOPE}, {}, {});\n",
            sql_text(crate::types::RULE_IDS[i]),
            sql_text(&serde_json::to_string(rule)?)
        ));
    }
    // Re-apply on every seed, including after an old writer restores OLD with
    // the marker already set. The exact-match UPDATE is idempotent and shares
    // the existing writer transaction and change-based version accounting.
    body.push_str(&format!(
        "UPDATE rules SET data = json_set(data, '$.description', {}) \
         WHERE rule_id = 'invite' AND \
         CASE WHEN json_valid(data) THEN json_extract(data, '$.description') END = {};\n",
        sql_text(crate::defaults::INVITE_DESCRIPTION),
        sql_text(crate::defaults::OLD_INVITE_DESCRIPTION)
    ));
    if meta_string_conn(conn, "invite_description_v1")?.is_none() {
        markers.push("invite_description_v1");
    }
    if velocity_upgrade {
        body.push_str(&velocity_dry_run_upgrade_sql(conn)?);
        markers.push(META_VELOCITY_DEFAULT_DRY_RUN);
    }
    if meta_string_conn(conn, VELOCITY_DRY_RUN_MARKER)?.is_none() {
        markers.push(VELOCITY_DRY_RUN_MARKER);
    }
    let upgrade_presentation = meta_string_conn(conn, "readable_log_defaults_v1")?.is_none();
    if upgrade_presentation {
        let current_templates = crate::defaults::default_templates();
        for (event, old) in crate::defaults::legacy_log_templates() {
            let new = current_templates
                .iter()
                .find(|(name, _)| *name == event)
                .context("shipped template")?
                .1;
            body.push_str(&format!(
                "UPDATE templates SET template = {} WHERE event_type = {} AND template = {};\n",
                sql_text(new),
                sql_text(event),
                sql_text(old)
            ));
        }
        let stats = crate::defaults::default_commands()
            .into_iter()
            .find(|cmd| cmd.name == "stats")
            .context("shipped stats command")?;
        let (legacy, _) = legacy_stats_payloads(&stats)?;
        if !status_taken {
            commands.push_str(&format!(
                "UPDATE commands SET data = {} WHERE name = 'stats' AND data = {};\n",
                sql_text(&serde_json::to_string(&stats)?),
                sql_text(&legacy)
            ));
        }
        markers.push("readable_log_defaults_v1");
    }
    if meta_string_conn(conn, "attachment_delete_template_v1")?.is_none() {
        let new = crate::defaults::default_templates()
            .into_iter()
            .find(|(event, _)| *event == "message_delete")
            .context("shipped message_delete template")?
            .1;
        body.push_str(&format!(
            "UPDATE templates SET template = {} WHERE event_type = 'message_delete' AND template = {};\n",
            sql_text(new),
            sql_text(crate::defaults::PRE_ATTACHMENT_DELETE_TEMPLATE)
        ));
        markers.push("attachment_delete_template_v1");
    }
    if meta_string_conn(conn, "retained_message_templates_v1")?.is_none() {
        for (event, old) in crate::defaults::PRE_RETAINED_MESSAGE_TEMPLATES {
            let new = crate::defaults::default_templates()
                .into_iter()
                .find(|(name, _)| *name == event)
                .context("shipped message template")?
                .1;
            body.push_str(&format!(
                "UPDATE templates SET template = {} WHERE event_type = {} AND template = {};\n",
                sql_text(new),
                sql_text(event),
                sql_text(old)
            ));
        }
        markers.push("retained_message_templates_v1");
    }
    if meta_string_conn(conn, "retained_bulk_status_template_v1")?.is_none() {
        let new = crate::defaults::default_templates()
            .into_iter()
            .find(|(event, _)| *event == "message_bulk_delete")
            .context("shipped bulk delete template")?
            .1;
        body.push_str(&format!(
            "UPDATE templates SET template = {} WHERE event_type = 'message_bulk_delete' AND template = {};\n",
            sql_text(new),
            sql_text(crate::defaults::PRE_BULK_STATUS_TEMPLATE)
        ));
        markers.push("retained_bulk_status_template_v1");
    }
    if meta_string_conn(conn, "embed_log_defaults_v1")?.is_none() {
        for (event, old) in crate::defaults::pre_embed_log_templates() {
            let new =
                crate::defaults::rendered_log_template(event).context("shipped embed template")?;
            body.push_str(&format!(
                "UPDATE templates SET template = {} WHERE event_type = {} AND template = {};\n",
                sql_text(new),
                sql_text(event),
                sql_text(old)
            ));
        }
        markers.push("embed_log_defaults_v1");
    }
    for mut cmd in crate::defaults::default_global_seed_commands() {
        if cmd.name == "stats" && status_taken {
            cmd.aliases.clear();
        }
        if cmd.name == "stats" {
            let (without_alias, with_alias) = legacy_stats_payloads(&cmd)?;
            for (old, had_alias) in [(without_alias, false), (with_alias, true)] {
                let mut upgraded = cmd.clone();
                upgraded.aliases = if had_alias {
                    vec!["status".into()]
                } else {
                    cmd.aliases.clone()
                };
                commands.push_str(&format!(
                    "UPDATE commands SET data = {} WHERE name = 'stats' AND data = {};\n",
                    sql_text(&serde_json::to_string(&upgraded)?),
                    sql_text(&old)
                ));
            }
        }
        if cmd.name == "setname" {
            commands.push_str(&format!(
                "UPDATE commands SET data = {} WHERE guild_id = {GLOBAL_SCOPE} AND name = 'setname' AND data = {};\n",
                sql_text(&serde_json::to_string(&cmd)?),
                sql_text(&legacy_setname_payload(&cmd)?)
            ));
        }
        if cmd.name == "kick" {
            commands.push_str(&format!(
                "UPDATE commands SET data = {} WHERE name = 'kick' AND data = {};\n",
                sql_text(&serde_json::to_string(&cmd)?),
                sql_text(&legacy_kick_ban_usage_payload(
                    &cmd,
                    "!kick <user> [reason]"
                )?)
            ));
        }
        if cmd.name == "ban" {
            commands.push_str(&format!(
                "UPDATE commands SET data = {} WHERE name = 'ban' AND data = {};\n",
                sql_text(&serde_json::to_string(&cmd)?),
                sql_text(&legacy_kick_ban_usage_payload(
                    &cmd,
                    "!ban <user> [reason]"
                )?)
            ));
        }
        commands.push_str(&format!(
            "INSERT OR IGNORE INTO commands (guild_id, name, data) VALUES ({GLOBAL_SCOPE}, {}, {});\n",
            sql_text(&cmd.name.to_lowercase()),
            sql_text(&serde_json::to_string(&cmd)?)
        ));
    }
    for (event, template) in crate::defaults::default_templates() {
        body.push_str(&format!(
            "INSERT OR IGNORE INTO templates (guild_id, event_type, template) VALUES ({GLOBAL_SCOPE}, {}, {});\n",
            sql_text(event),
            sql_text(template)
        ));
    }
    Ok((body, commands, markers))
}

pub async fn gateway_last_identify_ms(db: &Db) -> Result<Option<i64>> {
    db.with_conn(|conn| {
        let tx = conn.transaction_primary_write()?;
        let value = meta_string_conn(&tx, META_GATEWAY_IDENTIFY_MS)?
            .and_then(|raw| raw.parse::<i64>().ok());
        tx.finish_read()?;
        Ok(value)
    })
    .await
}

pub async fn record_gateway_identify_ms(db: &Db, millis: i64) -> Result<()> {
    db.with_conn(move |conn| {
        let tx = conn.transaction_immediate()?;
        write_meta_string_conn(&tx, META_GATEWAY_IDENTIFY_MS, &millis.to_string())?;
        tx.commit()?;
        Ok(())
    })
    .await
}

/// Strip override fields that equal the parent layer (global → hardcoded defaults).
///
/// This is the durable storage contract for settings: a guild row must only
/// retain intentional differences. Identical fields re-enable inheritance.
pub(super) fn normalize_settings_override_against_parent(
    ov: &GuildSettingsOverride,
    parent: &GuildSettings,
) -> GuildSettingsOverride {
    GuildSettingsOverride {
        prefix: ov.prefix.as_ref().filter(|p| *p != &parent.prefix).cloned(),
        // A nonempty global nickname is legacy data awaiting repair. Never
        // discard an explicit guild nickname just because it matches that row.
        bot_name: ov
            .bot_name
            .as_ref()
            .filter(|n| !n.is_empty() || !parent.bot_name.is_empty())
            .cloned(),
        retention_days: ov.retention_days.filter(|&r| r != parent.retention_days),
    }
}

/// `bot_name` is a Discord guild nickname, never a global default. Keep this
/// invariant in the data layer as well as the HTTP layer: settings can also be
/// copied or written by command/runtime paths that do not pass through the API.
pub(super) fn normalize_settings_override_for_scope(
    guild_id: i64,
    mut override_: GuildSettingsOverride,
) -> GuildSettingsOverride {
    if guild_id == GLOBAL_SCOPE {
        override_.bot_name = None;
    }
    override_
}

/// Normalize a legacy settings row against its parent layer.
///
/// Legacy rows contain no provenance: a complete hardcoded-default blob can
/// be either an old automatic `ensure_guild` seed or an intentional operator
/// override. Preserve that ambiguity rather than deleting a user setting.
pub(super) fn heal_settings_override(
    ov: &GuildSettingsOverride,
    parent: &GuildSettings,
) -> GuildSettingsOverride {
    normalize_settings_override_against_parent(ov, parent)
}

/// Parse a stored settings JSON into an override, or `None` when corrupt.
///
/// Corrupt rows are not valid overrides: callers clear them so inheritance
/// resumes instead of leaving `get_settings` permanently broken.
pub(super) fn parse_settings_override_json(
    guild_id: i64,
    json: &str,
) -> Option<GuildSettingsOverride> {
    match serde_json::from_str::<GuildSettingsOverride>(json) {
        Ok(ov) => Some(ov),
        Err(e) => {
            tracing::warn!(
                "guild_settings row guild_id={guild_id} has corrupt JSON ({e}); \
                 clearing so inheritance can resume"
            );
            None
        }
    }
}

/// One-time (idempotent) settings migration run on bot migrate-open / API open:
/// convert legacy full blobs into parent-relative partial overrides.
///
/// Root causes addressed:
/// - `ensure_guild` seeded full blobs, but those are indistinguishable from
///   intentional legacy operator settings. Ambiguous differences are retained.
/// - Old writers stored *effective* settings as guild rows. Fields equal to
///   the parent layer are stripped so only intentional differences remain.
/// - Global rows were left unmigrated, so redundant full blobs pinned
///   hardcoded defaults at the global layer forever.
/// - Unparseable JSON was skipped, leaving `get_settings` broken for that
///   guild; corrupt rows are cleared instead.
///
/// Order: migrate **global first** (parent = config terminal defaults), then
/// guild rows against the healed global. When any row changes, bumps
/// `config_version` so an already-running API process invalidates its cache.
pub(super) fn heal_default_guild_settings_conn(
    conn: &mut Connection,
    defaults: &GuildSettings,
) -> Result<()> {
    let checksum = guild_settings_checksum_conn(conn)?;
    let stored_gen = meta_string_conn(conn, META_SETTINGS_HEAL_GENERATION)?;
    let stored_checksum =
        meta_string_conn(conn, META_SETTINGS_HEAL_CHECKSUM)?.and_then(|s| s.parse::<u64>().ok());
    let heal = if stored_gen.as_deref() == Some(SETTINGS_HEAL_GENERATION)
        && stored_checksum == Some(checksum)
    {
        SettingsHeal::Current
    } else {
        SettingsHeal::Required
    };
    if matches!(heal, SettingsHeal::Current) {
        return Ok(());
    }

    let tx = conn.transaction_immediate()?;
    let mut changed = 0usize;

    // 1) Global layer first — parent is config terminal defaults.
    let global_raw: Option<(String, bool)> = tx
        .query_row(
            "SELECT settings, EXISTS(SELECT 1 FROM guild_write_fences)
             FROM guild_settings WHERE guild_id = ?1",
            params![GLOBAL_SCOPE],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    if let Some((json, any_fenced)) = global_raw {
        let stored = parse_settings_override_json(GLOBAL_SCOPE, &json);
        let normalized = stored
            .as_ref()
            .map(|ov| {
                normalize_settings_override_for_scope(
                    GLOBAL_SCOPE,
                    heal_settings_override(ov, defaults),
                )
            })
            .unwrap_or_default();
        if stored.as_ref() != Some(&normalized) {
            // Even a guild without a settings row inherits the global layer.
            // Defer dependent repairs too: normalizing against the old parent
            // could discard an explicit guild nickname that matches it.
            if any_fenced {
                invalidate_settings_heal_checksum_conn(&tx)?;
                return tx.commit();
            }
            write_settings_override_conn(&tx, GLOBAL_SCOPE, &normalized)?;
            changed += 1;
        }
    }

    // 2) Guild rows — parent from (possibly healed) global + terminal defaults.
    let parent = {
        let global = read_settings_override_conn(&tx, GLOBAL_SCOPE)?;
        resolve_settings(&None, &global, defaults)
    };
    let mut stmt = tx.prepare(
        "SELECT s.guild_id, s.settings, f.guild_id IS NOT NULL
         FROM guild_settings s LEFT JOIN guild_write_fences f ON f.guild_id=s.guild_id
         WHERE s.guild_id != ?1",
    )?;
    let rows: Vec<(i64, String, bool)> = stmt
        .query_map(params![GLOBAL_SCOPE], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?
        .collect::<std::result::Result<_, _>>()?;
    drop(stmt);

    let mut deferred = false;
    for (guild_id, json, fenced) in rows {
        if fenced {
            deferred = true;
            continue;
        }
        match parse_settings_override_json(guild_id, &json) {
            Some(ov) => {
                let normalized = heal_settings_override(&ov, &parent);
                if normalized == ov {
                    continue;
                }
                write_settings_override_conn(&tx, guild_id, &normalized)?;
                changed += 1;
            }
            None => {
                // Corrupt guild override → delete (inherit global).
                write_settings_override_conn(&tx, guild_id, &GuildSettingsOverride::default())?;
                changed += 1;
            }
        }
    }

    if changed > 0 {
        bump_config_version_conn(&tx)?;
        tracing::info!(
            "normalized {changed} guild_settings row(s) to partial overrides \
             (inherited fields stripped; ambiguous legacy overrides retained; \
             bumped config_version)"
        );
    }
    // The checksum only covers settings, so clearing a fence cannot invalidate it.
    // Leave the repair pending for the first bootstrap after the move.
    if deferred {
        invalidate_settings_heal_checksum_conn(&tx)?;
    }
    tx.commit()?;
    if !deferred {
        refresh_settings_heal_checksum_conn(conn)?;
    }
    Ok(())
}
