//! libSQL data layer: local SQLite or remote libSQL persistence.
//!
//! Every async function runs its work on a libSQL connection via
//! `spawn_blocking`; parameters are moved (owned) into the closures so no
//! borrowed data ever crosses the async boundary.

use anyhow::{Context as _, Result};
use chrono::{DateTime, Utc};
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[cfg(debug_assertions)]
pub use crate::db_compat::test_drop_next_commit_response;
use crate::db_compat::{
    BEGIN_PRIMARY_SNAPSHOT, Connection, DbRuntime, OptionalExtension, Row, Value,
    database_operation_timed_out, local_database_timeout_operation, params_from_iter,
};
#[doc(hidden)]
pub use crate::db_compat::{
    StartupProbe, StartupProbeGuard, current_startup_probe, enter_startup_probe,
    install_startup_probe,
};
// SQL operations/parameters for connections supplied by Db::with_conn.
pub use crate::db_compat::{SchemaVerification, SqlExecutor, params};
use crate::types::{
    CommandDef, GLOBAL_SCOPE, GuildSettings, GuildSettingsOverride, RuleDef, resolve_settings,
};

mod bounded_write {
    use super::{Connection, Db, Result};
    use crate::db_compat::CaptureWriteDeadline;

    /// Borrows the connection checked out by [`Db::with_conn_before`] with its
    /// captured [`CaptureWriteDeadline`].
    pub(crate) struct BoundedConnection<'conn> {
        connection: &'conn Connection,
        write_deadline: CaptureWriteDeadline,
    }

    impl BoundedConnection<'_> {
        pub(crate) fn connection_and_deadline(&self) -> (&Connection, CaptureWriteDeadline) {
            (self.connection, self.write_deadline)
        }
    }

    impl Db {
        /// Pin a write deadline for this pool before the first checkout attempt.
        pub(crate) fn capture_write_deadline(&self) -> CaptureWriteDeadline {
            self.connections.runtime.capture_write_deadline()
        }

        /// Applies the pinned write deadline to pool waits, checkout, and the connection
        /// passed to `f`. Use [`Db::capture_write_deadline`] to pin the deadline before
        /// the first checkout attempt.
        pub(crate) async fn with_conn_before<T, F>(
            &self,
            write_deadline: CaptureWriteDeadline,
            f: F,
        ) -> Result<T>
        where
            F: FnOnce(BoundedConnection<'_>) -> Result<T> + Send + 'static,
            T: Send + 'static,
        {
            let deadline = write_deadline.for_runtime(&self.connections.runtime)?;
            self.with_conn_deadline(deadline, move |connection| {
                f(BoundedConnection {
                    connection,
                    write_deadline,
                })
            })
            .await
        }
    }
}
pub(crate) use bounded_write::BoundedConnection;

mod primary_outage;
use primary_outage::{Admission, PrimaryBackoff, PrimaryOutageGate, PrimaryOutageReported};

mod access_marks;
pub use access_marks::*;
mod backup_audit;
pub use backup_audit::*;
mod bot_actions;
pub use bot_actions::*;
mod member_sync_pace;
pub use member_sync_pace::*;
mod bootstrap;
pub use bootstrap::*;
pub use bootstrap::{meta_string_conn, write_meta_string_conn};
mod enrollments;
pub use enrollments::*;
mod server_admins;
pub use server_admins::*;
mod system_admins;
pub use system_admins::*;
mod guild_join_info;
pub use guild_join_info::*;
mod system_log_destinations;
pub use system_log_destinations::*;
mod configuration;
mod known_bad_images;
mod known_spam;
pub use configuration::*;
pub use known_bad_images::*;
pub use known_spam::*;
mod nickname_jobs;
pub use nickname_jobs::*;
mod gateway_ban_deliveries;
pub use gateway_ban_deliveries::*;
mod cleanup_delete_journal;
pub use cleanup_delete_journal::*;
mod moderation;
pub use moderation::*;
mod analytics;
pub use analytics::*;
pub mod guild_data;
pub mod guild_stores;
mod tenant_lifecycle;
pub use tenant_lifecycle::*;
mod user_erasure;
pub use user_erasure::*;
mod settings;
pub use settings::*;
mod control_apply;
pub use control_apply::*;
mod updates;
pub use updates::*;
mod update_control;
pub use update_control::*;
pub mod bunny_costs;
mod resources;
pub mod usage;
pub use resources::*;
mod write_budget;
use write_budget::BoundedWrites;

/// Maximum rows in one live dashboard list response.
pub const DASHBOARD_LIST_PAGE_LIMIT: u32 = 250;

// The first step initializes an empty database at the v0.2.0 release version.
const CORE_BASELINE_VERSION: i64 = 23;
// Guild file 0016 advanced user_version to 17 (version 16 had no SQL).
const GUILD_BASELINE_VERSION: i64 = 17;
const MIGRATIONS: &[(i64, &str)] = &[
    (
        CORE_BASELINE_VERSION,
        include_str!("../migrations/0023_baseline.sql"),
    ),
    (24, include_str!("../migrations/0024_known_spam.sql")),
    (
        25,
        include_str!("../migrations/0025_analytics_member_daily.sql"),
    ),
    (26, include_str!("../migrations/0026_guild_join_info.sql")),
    (27, include_str!("../migrations/0027_ban_list.sql")),
    (28, include_str!("../migrations/0028_resource_rollups.sql")),
    (
        29,
        include_str!("../migrations/0029_cleanup_delete_journal.sql"),
    ),
    (30, include_str!("../migrations/0030_audit_log_date.sql")),
    (
        31,
        include_str!("../migrations/0031_bunny_cost_snapshots.sql"),
    ),
    (32, include_str!("../migrations/0032_server_admins.sql")),
    (33, include_str!("../migrations/0033_system_admins.sql")),
    (35, include_str!("../migrations/0035_v0_2_4_core.sql")),
    (36, include_str!("../migrations/0036_backup_audit.sql")),
    (
        37,
        include_str!("../migrations/0037_ban_moderator_names.sql"),
    ),
    (38, include_str!("../migrations/0038_ban_subject_date.sql")),
];

/// Completed core schema required by service startup and release observations.
pub const CORE_SCHEMA_VERSION: i64 = MIGRATIONS[MIGRATIONS.len() - 1].0;

/// Set `PRAGMA user_version` on a local file without an application pool.
/// Startup tests use this so the writer-open tripwire stays quiet.
/// The busy timeout waits out a concurrent read-only open.
pub fn set_user_version_unfenced(path: &Path, version: i64) -> Result<()> {
    let conn = Connection::open(path)?;
    conn.execute_batch("PRAGMA busy_timeout=5000")?;
    conn.pragma_update(None, "user_version", version)
}

/// A remote request that has not completed within this deadline is cancelled.
/// Callers receive `DatabaseOperationTimedOut`; writes are not retried here
/// because the server may have committed before the response was lost.
/// Startup and the bot keep this bound. Interactive API work uses
/// [`API_REMOTE_OPERATION_TIMEOUT`].
const REMOTE_OPERATION_TIMEOUT: Duration = Duration::from_secs(75);

const WAIT_FOR_CONNECTION: &str = "waiting for connection";
const CHECKOUT_CONNECTION: &str = "checking out connection";

/// Interactive API and web database work must fail inside the browser abort.
/// Two of these plus one Discord call stay under that 30 second budget.
pub const API_REMOTE_OPERATION_TIMEOUT: Duration = Duration::from_secs(5);

/// Local API writes wait this long for the bot's reserved lock, then fail
/// retriably. They do not sit in the bot's write queue.
const API_LOCAL_BUSY_TIMEOUT_MS: u32 = 200;

const BOT_LOCAL_BUSY_TIMEOUT_MS: u32 = 5_000;

/// Transitional internal settings validation; no chat history is collected.
/// Remove with the old settings shape in the fresh tenant/config model.
pub const MAX_RETENTION_DAYS: u32 = 100_000;

/// Identifies this fresh schema lineage; versions only have meaning within it.
pub const CORE_SCHEMA_FAMILY: &str = "jmodguard-core-1";
const SCHEMA_FAMILY: &str = CORE_SCHEMA_FAMILY;
pub const CORE_MIN_SUPPORTED_VERSION: i64 = CORE_BASELINE_VERSION;
pub const GUILD_MIN_SUPPORTED_VERSION: i64 = GUILD_BASELINE_VERSION;

#[derive(Debug)]
pub struct UnsupportedSchema(pub String);
impl std::fmt::Display for UnsupportedSchema {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for UnsupportedSchema {}

/// API-open failure: the remote token can read schema but cannot write.
/// Distinct from `SchemaNotReady` so startup does not retry a permanent
/// permission failure for the whole remote window.
#[derive(Debug)]
pub struct RemoteTokenCannotWrite(String);

impl std::fmt::Display for RemoteTokenCannotWrite {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "database connection cannot write. Original error: {}",
            self.0
        )
    }
}

impl std::error::Error for RemoteTokenCannotWrite {}

/// API-open failure that is expected until the bot finishes migrations.
#[derive(Debug)]
pub struct SchemaNotReady(pub String);

impl std::fmt::Display for SchemaNotReady {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SchemaNotReady {}

pub fn is_schema_not_ready(err: &anyhow::Error) -> bool {
    err.chain()
        .any(|e| e.downcast_ref::<SchemaNotReady>().is_some())
}

/// True when a remote operation exceeded the fixed request deadline, or the
/// caller stopped waiting while that operation was still in flight.
///
/// Callers may retry reads. Mutating operations must not be retried blindly:
/// the server could have committed before its response was lost.
pub fn is_database_operation_timeout(err: &anyhow::Error) -> bool {
    crate::db_compat::is_database_operation_timeout(err)
}

/// True when Bunny Database / Turso closed an interactive transaction.
///
/// Distinct from [`is_database_operation_timeout`]: that is this process's
/// request deadline. This is the provider killing the Hrana stream, which
/// reads may retry.
pub fn is_remote_interactive_timeout(err: &anyhow::Error) -> bool {
    crate::db_compat::is_remote_interactive_timeout(err)
}

/// Interactive remote reads that lost their Hrana stream may be retried.
/// Never use this around a mutation: COMMIT could have succeeded.
const REMOTE_INTERACTIVE_READ_ATTEMPTS: u32 = 3;

pub(super) async fn retry_remote_interactive_read<T, F, Fut>(mut op: F) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    let mut last = None;
    for attempt in 1..=REMOTE_INTERACTIVE_READ_ATTEMPTS {
        match op().await {
            Ok(value) => return Ok(value),
            Err(error)
                if is_remote_interactive_timeout(&error)
                    && attempt < REMOTE_INTERACTIVE_READ_ATTEMPTS =>
            {
                tracing::debug!(
                    attempt,
                    error = %error,
                    "retrying read after remote interactive transaction timeout"
                );
                last = Some(error);
            }
            Err(error) => return Err(error),
        }
    }
    Err(last.expect("remote interactive read retry exhausted without an error"))
}

/// True when the pool has already warned about this outage or deferred work during it.
pub fn is_primary_outage(error: &anyhow::Error) -> bool {
    error.is::<PrimaryBackoff>() || error.is::<PrimaryOutageReported>()
}

#[cfg(test)]
pub(crate) fn primary_outage_for_test() -> anyhow::Error {
    PrimaryBackoff.into()
}

pub fn is_database_commit_indeterminate(err: &anyhow::Error) -> bool {
    crate::db_compat::is_database_commit_indeterminate(err)
}

/// Hidden helper for unit tests in dependent crates.
#[doc(hidden)]
pub fn test_database_commit_indeterminate_error() -> anyhow::Error {
    crate::db_compat::test_database_commit_indeterminate_error()
}

/// Hidden helper for unit tests in dependent crates.
#[doc(hidden)]
pub fn test_database_operation_timeout_error() -> anyhow::Error {
    crate::db_compat::database_operation_timed_out("marker save", std::time::Duration::from_secs(1))
}

/// Local SQLite can be temporarily locked while the bot is applying migrations.
/// That is an expected API-startup race, unlike other SQLite failures.
fn is_sqlite_startup_lock(err: &anyhow::Error) -> bool {
    err.chain().any(|error| {
        let message = error.to_string().to_ascii_lowercase();
        message.contains("database is locked") || message.contains("database is busy")
    })
}

/// True when `message` reports this HTTP status. libSQL Hrana formats
/// `status=503 Service Unavailable`; reqwest-style errors use `status code: 503`.
fn http_status_in(message: &str, code: u16) -> bool {
    let code = code.to_string();
    message.contains(&format!("status={code}")) || message.contains(&format!("status code: {code}"))
}

pub(super) fn is_rejected_remote_auth(err: &anyhow::Error) -> bool {
    if err.downcast_ref::<RemoteTokenCannotWrite>().is_some() {
        return true;
    }
    err.chain().any(|error| {
        if error.downcast_ref::<RemoteTokenCannotWrite>().is_some() {
            return true;
        }
        let message = error.to_string().to_ascii_lowercase();
        message.contains("unauthorized")
            || message.contains("not authorized")
            || message.contains("forbidden")
            || message.contains("invalid token")
            || message.contains("authentication failed")
            || message.contains("authentication error")
            || message.contains("permission denied")
            || message.contains("readonly")
            || message.contains("read-only")
            || message.contains("read only")
            || http_status_in(&message, 401)
            || http_status_in(&message, 403)
    })
}

fn is_transient_remote_open(err: &anyhow::Error) -> bool {
    // A provider TRANSACTION_TIMEOUT is an interactive transaction that lived
    // too long. It contains the word "timeout", but it is not a transport
    // failure and must not be classified as one.
    if is_remote_interactive_timeout(err) {
        return false;
    }
    if is_database_operation_timeout(err) {
        return true;
    }
    err.chain().any(|error| {
        let message = error.to_string().to_ascii_lowercase();
        const NEEDLES: &[&str] = &[
            "connection refused",
            "connection reset",
            "connection aborted",
            "broken pipe",
            "timed out",
            "timeout",
            "temporarily unavailable",
            "service unavailable",
            "try again",
            "network is unreachable",
            "no route to host",
            "failed to lookup",
            "dns error",
            "name or service not known",
            "tls handshake",
            "handshake timed",
            "server is unavailable",
            "bad gateway",
            "goaway",
            "stream closed",
        ];
        NEEDLES.iter().any(|needle| message.contains(needle))
            || http_status_in(&message, 502)
            || http_status_in(&message, 503)
    })
}

/// Why a database open may be tried again. Interactive transaction timeouts
/// are not transport failures: the timed-out stream is discarded and the next
/// attempt opens a new connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartupRetryKind {
    Schema,
    SqliteLock,
    InteractiveTransaction,
    Transport,
}

/// Startup retries incomplete schema, SQLite locks, remote transport errors,
/// and a remote interactive transaction timeout. Auth failures still fail
/// immediately. Shared by the API (`migrate=false`) and the bot (`migrate=true`).
pub fn startup_retry_kind(err: &anyhow::Error, remote: bool) -> Option<StartupRetryKind> {
    if err
        .chain()
        .any(|cause| cause.downcast_ref::<UnsupportedSchema>().is_some())
    {
        return None;
    }
    if is_schema_not_ready(err)
        || err.chain().any(|cause| {
            cause
                .downcast_ref::<crate::control::WriterLinkNotReady>()
                .is_some()
        })
    {
        return Some(StartupRetryKind::Schema);
    }
    if is_sqlite_startup_lock(err) {
        return Some(StartupRetryKind::SqliteLock);
    }
    if !remote || is_rejected_remote_auth(err) {
        return None;
    }
    if is_remote_interactive_timeout(err) {
        return Some(StartupRetryKind::InteractiveTransaction);
    }
    if err.is::<PrimaryBackoff>() || is_transient_remote_open(err) {
        return Some(StartupRetryKind::Transport);
    }
    None
}

pub fn is_startup_retryable(err: &anyhow::Error, remote: bool) -> bool {
    startup_retry_kind(err, remote).is_some()
}

/// Wall-clock budget for `open_with_budget`. Attempt duration counts toward
/// `budget`; it is not multiplied into a fake attempt total.
#[derive(Clone, Copy, Debug)]
pub struct StartupOpenBudget {
    pub budget: Duration,
    pub initial_backoff: Duration,
    pub max_backoff: Duration,
}

/// How long startup should keep retrying `open_with`.
///
/// Local SQLite gets a short budget for the migrate/lock race. A remote open
/// gets a real wall-clock budget. The old `(180, 2s)` pair looked like 180
/// tries and was actually `180 * 2s` of clock, so a multi-minute attempt exited
/// after a handful of tries.
pub fn startup_retry_budget(remote: bool) -> StartupOpenBudget {
    if remote {
        StartupOpenBudget {
            budget: Duration::from_secs(30 * 60),
            initial_backoff: Duration::from_secs(2),
            max_backoff: Duration::from_secs(30),
        }
    } else {
        StartupOpenBudget {
            budget: Duration::from_secs(30),
            initial_backoff: Duration::from_secs(1),
            max_backoff: Duration::from_secs(1),
        }
    }
}

pub fn startup_open_retry(opts: &DbOpenOptions) -> StartupOpenBudget {
    startup_retry_budget(!opts.url.trim().is_empty())
}

/// Backoff after `failed_attempts` failures. The first failure waits
/// `initial`; later failures double until `max`.
pub fn startup_backoff(failed_attempts: u32, initial: Duration, max: Duration) -> Duration {
    let shift = failed_attempts.saturating_sub(1).min(16);
    initial.saturating_mul(1_u32 << shift).min(max)
}

/// Options for opening either local SQLite or a remote libSQL database.
#[derive(Clone)]
pub struct DbOpenOptions {
    pub path: PathBuf,
    pub url: String,
    pub token: String,
    pub pool_size: u32,
    /// When true, apply migrations + seed globals. Bot uses true; API uses false.
    pub migrate: bool,
    /// Readers never take the writer lock. The API and pure bot reads set this.
    pub read_only: bool,
    /// Seeded into the global settings row on first boot (`bot.default_prefix`).
    pub default_prefix: String,
    /// Seeded into the global settings row on first boot (`bot.retention_days`).
    pub retention_days: u32,
}

impl std::fmt::Debug for DbOpenOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DbOpenOptions")
            .field("path", &self.path)
            .field("url", &"<redacted>")
            .field("token", &"<redacted>")
            .field("pool_size", &self.pool_size)
            .field("migrate", &self.migrate)
            .field("read_only", &self.read_only)
            .field("default_prefix", &self.default_prefix)
            .field("retention_days", &self.retention_days)
            .finish()
    }
}

#[cfg(test)]
type BeforeFinalLeaseHook = Box<dyn FnOnce() + Send>;
#[cfg(test)]
type BeforeFinalLeaseReread = Arc<Mutex<Option<BeforeFinalLeaseHook>>>;
#[cfg(test)]
type DuringLeasedGuildCommit = Arc<Mutex<Option<BeforeFinalLeaseHook>>>;
#[cfg(test)]
type AdvisedClaimHook = Box<dyn FnOnce() + Send>;

#[derive(Clone)]
pub struct Db {
    path: PathBuf,
    remote: bool,
    read_only: bool,
    _database: Arc<libsql::Database>,
    runtime: DbRuntime,
    /// Renewal `block_on` does not share the pool workers or the 75s startup
    /// deadline. The CAS still uses the caller authority window. Read-only
    /// handles and guild stores never renew, so they have neither this nor a
    /// lease connection.
    lease_runtime: Option<DbRuntime>,
    bootstrap_work: BootstrapWork,
    connections: Arc<ConnectionPool>,
    /// Renewal never waits for a core pool permit. Errors discard this stream.
    lease_connection: Arc<Mutex<Option<Connection>>>,
    permits: Arc<tokio::sync::Semaphore>,
    permit_timeout: Option<Duration>,
    required_config_version: Arc<std::sync::atomic::AtomicU64>,
    config_write_generation: Arc<std::sync::atomic::AtomicU64>,
    config_floor_lock: Arc<parking_lot::Mutex<()>>,
    settings_write_lock: Arc<tokio::sync::Mutex<()>>,
    /// Expected active-bot instance and generation copied onto this pool's
    /// connections at checkout. An empty owner means commits are not fenced.
    /// Claiming the writer lease arms this and leaves it armed. Control apply
    /// restores the previous owner and leaves the generation in place.
    lease_state: Arc<Mutex<ActiveLease>>,
    /// Bot launcher instance. Empty means update-control commits are not fenced
    /// by the launcher lease. This is not the application writer lease.
    launcher_fence: Arc<Mutex<Option<String>>>,
    /// Moves the core lease after the early guild-commit probe and before the
    /// final re-read. The re-read does not hold the writer lock across COMMIT.
    #[cfg(test)]
    before_final_lease_reread: BeforeFinalLeaseReread,
    #[cfg(test)]
    during_leased_guild_commit: DuringLeasedGuildCommit,
    #[cfg(test)]
    after_advised_due_read: Arc<Mutex<Option<AdvisedClaimHook>>>,
    #[cfg(test)]
    after_advised_busy: Arc<Mutex<Option<AdvisedClaimHook>>>,
    #[cfg(debug_assertions)]
    test_config_snapshot: Arc<Mutex<Option<(u64, String, ConfigParts)>>>,
}

struct CallerCancel {
    watch: Arc<crate::db_compat::AbandonWatch>,
}

impl CallerCancel {
    fn arm(watch: Arc<crate::db_compat::AbandonWatch>) -> Self {
        Self { watch }
    }
}

impl Drop for CallerCancel {
    fn drop(&mut self) {
        self.watch.signal();
    }
}

/// Run synchronous database setup with the same caller-abandon signal as pooled
/// work. Cold guild-store opens must yield so request deadlines can be polled.
/// Offloads blocking libSQL work onto a thread whose Tokio context is
/// `MultiThread`. On a `MultiThread` caller runtime (production bot/API), uses
/// the caller's own `tokio::task::spawn_blocking` directly with zero extra
/// resources. On a `CurrentThread` runtime, dispatches to a lazy multi-thread
/// offload pool so `DbRuntime::block_on` can take `block_in_place` instead of
/// spawning a fresh OS thread via `std::thread::scope` on every SQL statement.
fn spawn_db_blocking<T, F>(work: F) -> tokio::task::JoinHandle<T>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    match tokio::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::CurrentThread => {
            static CURRENT_THREAD_OFFLOAD: std::sync::LazyLock<tokio::runtime::Runtime> =
                std::sync::LazyLock::new(|| {
                    tokio::runtime::Builder::new_multi_thread()
                        .worker_threads(1)
                        .max_blocking_threads(512)
                        .thread_keep_alive(std::time::Duration::from_secs(5))
                        .thread_name("jmodguard-db-blocking")
                        .build()
                        .expect("failed to build db blocking offload runtime")
                });
            // Keep a blocking task active on the caller's CurrentThread runtime
            // so Tokio's paused-clock scheduler never auto-advances virtual time
            // while the DB call runs on the MultiThread offload worker.
            tokio::task::spawn_blocking(move || {
                let (tx, rx) = std::sync::mpsc::sync_channel(1);
                drop(CURRENT_THREAD_OFFLOAD.spawn_blocking(move || {
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work));
                    let _ = tx.send(result);
                }));
                match rx.recv().expect("db blocking offload worker exited") {
                    Ok(value) => value,
                    Err(payload) => std::panic::resume_unwind(payload),
                }
            })
        }
        _ => tokio::task::spawn_blocking(work),
    }
}

pub(crate) async fn run_cancellable_db_work<T, F>(work: F) -> Result<T>
where
    F: FnOnce() -> Result<T> + Send + 'static,
    T: Send + 'static,
{
    let probe = current_startup_probe();
    let watch = crate::db_compat::AbandonWatch::new();
    let _caller = CallerCancel::arm(Arc::clone(&watch));
    spawn_db_blocking(move || {
        let _probe = enter_startup_probe(probe);
        let _caller = crate::db_compat::enter_caller_abandon(watch);
        work()
    })
    .await
    .context("db task panicked")?
}

impl Db {
    /// This pool's known capacity state. Cross-process admission remains unknown.
    pub fn capacity_runtime_status(&self) -> CapacityRuntimeStatus {
        let growth_paused = self.runtime.growth_paused();
        CapacityRuntimeStatus {
            growth_paused,
            startup_deferred: self.bootstrap_work == BootstrapWork::DeferredAtCapacity,
            reason: if growth_paused {
                Some("write_bound_exceeded")
            } else if self.bootstrap_work == BootstrapWork::DeferredAtCapacity {
                Some("startup_deferred")
            } else {
                None
            },
        }
    }
    pub fn sqlite_path(&self) -> Option<&Path> {
        (!self.remote).then_some(self.path.as_path())
    }
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn is_remote(&self) -> bool {
        self.remote
    }
    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    pub(crate) fn raw_database(&self) -> Arc<libsql::Database> {
        Arc::clone(&self._database)
    }

    /// Arm or clear the durable core `meta.restore_fence` barrier.
    /// Uses a raw connection so clearing succeeds while ordinary fenced
    /// writes are blocked.
    pub async fn set_restore_fence(&self, active: bool) -> Result<()> {
        anyhow::ensure!(
            !self.read_only,
            "cannot modify restore fence on a read-only database"
        );
        let db = Arc::clone(&self._database);
        let value = if active { "1" } else { "0" };
        let conn = db.connect().context("connect for restore fence")?;
        if !self.remote {
            let _ = conn.execute("PRAGMA busy_timeout=5000", ()).await;
        }
        conn.execute(
            "INSERT INTO meta (key, value) VALUES ('restore_fence', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            libsql::params![value],
        )
        .await
        .context("update restore_fence")?;
        Ok(())
    }

    /// True when core `meta.restore_fence` is currently armed (`'1'`).
    pub async fn is_restore_fenced(&self) -> Result<bool> {
        self.with_conn(|conn| {
            let tx = conn.transaction_primary_snapshot()?;
            let value = meta_string_conn(&tx, "restore_fence")?;
            tx.finish_read()?;
            Ok(value.as_deref() == Some("1"))
        })
        .await
    }

    /// Run the normal core migrate/bootstrap path on a freshly restored core
    /// database (migrations, terminal defaults, global seed, settings heal,
    /// bootstrap-complete marker, and writer-lease continuity when armed).
    pub async fn bootstrap_after_restore(
        &self,
        default_prefix: String,
        retention_days: u32,
    ) -> Result<()> {
        anyhow::ensure!(
            !self.read_only,
            "cannot run post-restore bootstrap on a read-only database"
        );
        let this = self.clone();
        spawn_db_blocking(move || {
            let opts_defaults = GuildSettings {
                prefix: default_prefix.clone(),
                bot_name: GuildSettings::default().bot_name,
                retention_days,
            };
            let mut held = CloseBootstrap::connect(&this._database, &this.runtime)?;
            let bootstrap = held.configure(this.remote, false, PoolScope::Core)?;
            // Verify live writer-lease ownership BEFORE clearing restore_fence so
            // bootstrap can never overwrite a competing writer's claim.
            let armed_term = {
                let lease = this
                    .lease_state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                lease
                    .owner
                    .clone()
                    .and_then(|owner| lease.generation.map(|generation| (owner, generation)))
            };
            {
                let tx = bootstrap.transaction_primary_write()?;
                let has_meta: i64 = tx.query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='meta'",
                    (),
                    |r| Ok(r.get(0)?),
                )?;
                if has_meta != 0 {
                    if let Some((ref owner, expected_gen)) = armed_term {
                        let stored_lease = meta_string_conn(&tx, "active_bot_lease")?;
                        let stored_gen = meta_string_conn(&tx, "active_bot_generation")?
                            .and_then(|v| v.parse::<i64>().ok());
                        anyhow::ensure!(
                            stored_lease
                                .as_deref()
                                .is_some_and(|v| v.starts_with(&format!("{owner} ")))
                                && stored_gen == Some(expected_gen),
                            "active-bot writer lease ownership changed during restore; refusing post-restore bootstrap"
                        );
                    }
                    tx.execute_batch_bounded(
                        "DELETE FROM meta WHERE key = 'restore_fence'",
                        tx.capacity_page_size()?.saturating_mul(1024),
                    )?;
                }
                tx.commit()?;
            }
            if migrate_open_fence(bootstrap)? == ApiBootstrapFence::Required {
                clear_bootstrap_complete(bootstrap)?;
            }
            migrate_conn(bootstrap).context("post-restore core migration")?;
            write_terminal_defaults_meta(bootstrap, &opts_defaults)
                .context("post-restore terminal defaults")?;
            seed_globals_conn(bootstrap, &default_prefix, retention_days, &opts_defaults)
                .context("post-restore seed globals")?;
            heal_default_guild_settings_conn(bootstrap, &opts_defaults)
                .context("post-restore heal guild settings")?;
            {
                let tx = bootstrap.transaction_immediate()?;
                write_meta_string_conn(
                    &tx,
                    META_BOOTSTRAP_COMPLETE,
                    &CORE_SCHEMA_VERSION.to_string(),
                )?;
                // Re-verify armed writer-lease ownership and extend its TTL in-place
                // without ever overwriting another writer's claim or generation.
                if let Some((ref owner, expected_gen)) = armed_term {
                    let stored_lease = meta_string_conn(&tx, "active_bot_lease")?;
                    let stored_gen = meta_string_conn(&tx, "active_bot_generation")?
                        .and_then(|v| v.parse::<i64>().ok());
                    anyhow::ensure!(
                        stored_lease
                            .as_deref()
                            .is_some_and(|v| v.starts_with(&format!("{owner} ")))
                            && stored_gen == Some(expected_gen),
                        "active-bot writer lease ownership changed during post-restore bootstrap"
                    );
                    let until_ms = chrono::Utc::now()
                        .timestamp_millis()
                        .saturating_add(ACTIVE_BOT_LEASE_TTL_MS);
                    write_meta_string_conn(
                        &tx,
                        "active_bot_lease",
                        &format!("{owner} {until_ms}"),
                    )?;
                }
                let _ = bump_config_version_with_revision_conn(&tx)?;
                tx.commit()?;
            }
            // Verify API readiness barrier passes cleanly.
            let _ = read_bootstrap_defaults_primary(bootstrap)
                .context("post-restore API readiness verification")?;
            Ok(())
        })
        .await
        .context("post-restore bootstrap task failed")?
    }

    /// Treat later commits from this pool as belonging to `owner`. A commit is
    /// rejected when that instance does not hold the active-bot lease.
    pub fn arm_lease_owner(&self, owner: &str) {
        self.restore_lease_owner(Some(owner.to_owned()));
    }

    /// Record the owner and generation taken by `claim_active_bot`.
    pub(super) fn arm_writer_term(&self, owner: &str, generation: i64) {
        let mut state = self
            .lease_state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.owner = Some(owner.to_owned());
        state.generation = Some(generation);
    }

    /// Generation armed by the latest claim on this pool. `None` until a claim.
    pub fn leased_generation(&self) -> Option<i64> {
        self.lease_state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .generation
    }

    /// Guild pools snapshot this core pool's generation at checkout.
    pub(super) fn follow_writer_generation(&self, core: &Db) {
        *self
            .connections
            .generation_source
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Arc::clone(&core.lease_state));
    }

    /// Short fence for bot-launcher update-control writes. It does not use the
    /// application writer lease, so it still works while the bot process is stopped.
    pub fn arm_launcher_fence(&self, instance: &str) {
        *self
            .launcher_fence
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(instance.to_owned());
    }

    pub fn launcher_instance(&self) -> Option<String> {
        self.launcher_fence
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    #[cfg(test)]
    pub(crate) fn clear_lease_owner(&self) {
        let mut state = self
            .lease_state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.owner = None;
        state.generation = None;
    }

    pub(crate) fn leased_owner(&self) -> Option<String> {
        self.lease_state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .owner
            .clone()
    }

    pub(crate) fn restore_lease_owner(&self, owner: Option<String>) {
        self.lease_state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .owner = owner;
    }

    pub(crate) fn install_commit_lease_probe(&self, probe: crate::db_compat::CommitLeaseProbe) {
        *self
            .connections
            .commit_lease_probe
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(probe);
    }

    #[cfg(test)]
    pub(crate) fn arm_before_final_lease_reread(&self, hook: impl FnOnce() + Send + 'static) {
        *self
            .before_final_lease_reread
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Box::new(hook));
    }

    #[cfg(test)]
    pub(crate) fn take_before_final_lease_reread(&self) -> Option<BeforeFinalLeaseHook> {
        self.before_final_lease_reread
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
    }

    #[cfg(test)]
    pub(crate) fn arm_during_leased_guild_commit(&self, hook: impl FnOnce() + Send + 'static) {
        *self
            .during_leased_guild_commit
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Box::new(hook));
    }

    #[cfg(test)]
    fn take_during_leased_guild_commit(&self) -> Option<Box<dyn FnOnce() + Send>> {
        self.during_leased_guild_commit
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
    }
}

struct ActiveLease {
    owner: Option<String>,
    generation: Option<i64>,
}

#[derive(Debug, Clone, Copy, serde::Serialize)]
pub struct CapacityRuntimeStatus {
    pub growth_paused: bool,
    pub startup_deferred: bool,
    pub reason: Option<&'static str>,
}

struct ConnectionPool {
    idle: Mutex<Vec<Connection>>,
    database: Arc<libsql::Database>,
    runtime: DbRuntime,
    remote: bool,
    read_only: bool,
    busy_timeout_ms: u32,
    lease_state: Arc<Mutex<ActiveLease>>,
    /// Guild pools snapshot the core writer's generation. Core pools leave this empty.
    generation_source: Mutex<Option<Arc<Mutex<ActiveLease>>>>,
    launcher_fence: Arc<Mutex<Option<String>>>,
    commit_lease_probe: Arc<Mutex<Option<crate::db_compat::CommitLeaseProbe>>>,
    /// Guild-store pools count primary work apart from the core database.
    guild_store: bool,
    outage: PrimaryOutageGate,
}

/// Which database family a pool serves, for Bot Resources accounting.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PoolScope {
    Core,
    GuildStore,
}

enum LeasedConnection {
    Reusable(Connection),
    Retiring(Connection),
    Returned,
}

struct ConnectionLease {
    connection: LeasedConnection,
    pool: Arc<ConnectionPool>,
}

impl ConnectionLease {
    fn checkout(pool: Arc<ConnectionPool>) -> Result<Self> {
        let connection = pool
            .idle
            .lock()
            .map_err(|_| anyhow::anyhow!("database connection pool lock poisoned"))?
            .pop();
        let mut connection = match connection {
            Some(connection) => connection,
            None => {
                let mut connection =
                    Connection::from_database(Arc::clone(&pool.database), pool.runtime.clone())
                        .context("failed to replace discarded database connection")?;
                connection.set_read_only(pool.read_only);
                configure_connection(
                    &connection,
                    pool.remote,
                    pool.busy_timeout_ms,
                    pool.read_only,
                )?;
                connection
            }
        };
        connection.local_file = !pool.remote;
        if pool.remote {
            // Successful autocommit reads can leave an Hrana cursor baton on
            // this connection. Never carry that potentially expired server
            // stream into a new logical operation. Do not retry the closure:
            // it may contain writes whose outcome cannot safely be replayed.
            connection.reset_remote_stream()?;
        }
        let owner = pool
            .lease_state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .owner
            .clone();
        connection.set_expected_lease_owner(owner);
        let source = pool
            .generation_source
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let generation = source.and_then(|state| {
            state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .generation
        });
        connection.set_expected_writer_generation(generation);
        let launcher = pool
            .launcher_fence
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        connection.set_expected_launcher(launcher);
        let probe = pool
            .commit_lease_probe
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        connection.set_commit_lease_probe(probe);
        connection.set_guild_store(pool.guild_store);
        Ok(Self {
            connection: LeasedConnection::Reusable(connection),
            pool,
        })
    }

    fn discard(&mut self) {
        self.connection = match std::mem::replace(&mut self.connection, LeasedConnection::Returned)
        {
            LeasedConnection::Reusable(connection) | LeasedConnection::Retiring(connection) => {
                LeasedConnection::Retiring(connection)
            }
            LeasedConnection::Returned => LeasedConnection::Returned,
        };
    }
}

impl Deref for ConnectionLease {
    type Target = Connection;

    fn deref(&self) -> &Self::Target {
        match &self.connection {
            LeasedConnection::Reusable(connection) | LeasedConnection::Retiring(connection) => {
                connection
            }
            LeasedConnection::Returned => panic!("connection lease already returned"),
        }
    }
}

impl DerefMut for ConnectionLease {
    fn deref_mut(&mut self) -> &mut Self::Target {
        match &mut self.connection {
            LeasedConnection::Reusable(connection) | LeasedConnection::Retiring(connection) => {
                connection
            }
            LeasedConnection::Returned => panic!("connection lease already returned"),
        }
    }
}

impl Drop for ConnectionLease {
    fn drop(&mut self) {
        let connection = match std::mem::replace(&mut self.connection, LeasedConnection::Returned) {
            LeasedConnection::Reusable(connection) => connection,
            LeasedConnection::Retiring(connection) => {
                drop_connection_without_runtime(connection);
                return;
            }
            LeasedConnection::Returned => return,
        };
        match self.pool.idle.lock() {
            Ok(mut idle) => idle.push(connection),
            Err(_) => {
                tracing::error!("database connection pool lock poisoned while returning lease")
            }
        }
    }
}

fn drop_connection_without_runtime(connection: Connection) {
    crate::db_compat::drop_pooled_connection(connection);
}

struct CloseBootstrap {
    connection: Option<Connection>,
    runtime: DbRuntime,
}

impl CloseBootstrap {
    fn connect(database: &Arc<libsql::Database>, runtime: &DbRuntime) -> Result<Self> {
        Ok(Self {
            connection: Some(
                Connection::from_database(Arc::clone(database), runtime.clone())
                    .context("failed to connect to database")?,
            ),
            runtime: runtime.clone(),
        })
    }

    fn prepare_for_precheck(
        &mut self,
        remote: bool,
        read_only: bool,
        scope: PoolScope,
    ) -> Result<&mut Connection> {
        let connection = self
            .connection
            .as_mut()
            .expect("bootstrap connection is installed");
        connection.set_read_only(read_only);
        connection.set_guild_store(scope == PoolScope::GuildStore);
        if !remote {
            connection.execute_batch("PRAGMA busy_timeout=5000;")?;
        }
        Ok(connection)
    }

    fn configure(
        &mut self,
        remote: bool,
        read_only: bool,
        scope: PoolScope,
    ) -> Result<&mut Connection> {
        let connection = self
            .connection
            .as_mut()
            .expect("bootstrap connection is installed");
        connection.set_read_only(read_only);
        connection.set_guild_store(scope == PoolScope::GuildStore);
        if remote {
            connection.execute_batch("PRAGMA foreign_keys=ON;")?;
        } else {
            configure_connection(connection, false, 5_000, read_only)?;
        }
        Ok(connection)
    }
}

impl Drop for CloseBootstrap {
    fn drop(&mut self) {
        if let Some(connection) = self.connection.take() {
            self.runtime.close_connection(connection);
        }
    }
}

impl Db {
    /// Local helper used by tests and callers that always migrate.
    pub fn open(path: &Path, pool_size: u32) -> Result<Self> {
        Self::open_with(DbOpenOptions {
            path: path.to_path_buf(),
            url: String::new(),
            token: String::new(),
            pool_size,
            migrate: true,
            read_only: false,
            default_prefix: GuildSettings::default().prefix,
            retention_days: GuildSettings::default().retention_days,
        })
    }

    /// Open a fresh local fixture at the released core baseline, before
    /// any later migrations or bot bootstrap writes.
    #[cfg(feature = "test-support")]
    pub fn open_core_baseline_fixture(path: &Path) -> Result<Self> {
        anyhow::ensure!(!path.exists(), "core baseline fixture must be fresh");
        let opts = DbOpenOptions {
            path: path.to_owned(),
            url: String::new(),
            token: String::new(),
            pool_size: 2,
            migrate: false,
            read_only: false,
            default_prefix: GuildSettings::default().prefix,
            retention_days: GuildSettings::default().retention_days,
        };
        Self::open_with_bootstrap(
            &opts,
            |conn| {
                let tx = conn.transaction_primary_write()?;
                let (version, sql) = MIGRATIONS[0];
                tx.execute_batch_bounded(sql, 16 * 1024 * 1024)?;
                tx.pragma_update(None, "user_version", version)?;
                tx.commit()
            },
            |_| Ok(()),
        )
    }

    /// Current durable terminal defaults from `meta` (fresh read).
    pub fn read_terminal_defaults(&self) -> Result<GuildSettings> {
        self.with_conn_sync(|conn| terminal_defaults_conn(conn))
    }

    pub fn open_with(opts: DbOpenOptions) -> Result<Self> {
        if !opts.read_only {
            note_writable_open();
        }
        let bootstrap_work = std::cell::Cell::new(BootstrapWork::Required);
        let opts_defaults = GuildSettings {
            prefix: opts.default_prefix.clone(),
            bot_name: GuildSettings::default().bot_name,
            retention_days: opts.retention_days,
        };
        let mut db = Self::open_with_bootstrap(
            &opts,
            |bootstrap| {
                if opts.migrate {
                    // A completed, current core can reconnect for inspection and
                    // bounded cleanup above the ordinary growth stop. Its existing
                    // terminal defaults remain authoritative until a later restart
                    // can safely finish ordinary seed/heal work.
                    if bootstrap_at_capacity(bootstrap)? {
                        bootstrap_work.set(BootstrapWork::DeferredAtCapacity);
                        return Ok(());
                    }
                    // Hide readiness only when this open will actually rebuild
                    // schema/defaults. Clearing on every reconnect made a
                    // retryable pool failure look like an incomplete first boot
                    // and blocked the API for the whole remote retry window.
                    if migrate_open_fence(bootstrap)? == ApiBootstrapFence::Required {
                        clear_bootstrap_complete(bootstrap)?;
                    }
                    migrate_conn(bootstrap).context("migrate")?;
                    // Bot is authority for terminal defaults: sync from config every
                    // migrate-open so both processes resolve empty global fields from
                    // the same durable meta row (not each process's config.toml).
                    write_terminal_defaults_meta(bootstrap, &opts_defaults)
                        .context("terminal defaults")?;
                    seed_globals_conn(
                        bootstrap,
                        &opts.default_prefix,
                        opts.retention_days,
                        &opts_defaults,
                    )
                    .context("seed_globals")?;
                    // Idempotent when guild_settings changed; skipped via checksum when not.
                    heal_default_guild_settings_conn(bootstrap, &opts_defaults)
                        .context("heal_guild_settings")?;
                } else {
                    // One primary-routed snapshot is the API readiness barrier.
                    // Replica reads can otherwise see an old completed marker
                    // while a new bot bootstrap is in progress on the primary.
                    // This snapshot does not take the writer lock. A read-only
                    // token fails on the first real WebUI write instead of here.
                    let _ = read_bootstrap_defaults_primary(bootstrap)?;
                }
                bootstrap_work.set(BootstrapWork::Complete);
                Ok(())
            },
            |bootstrap| {
                if opts.migrate && bootstrap_work.get() == BootstrapWork::Complete {
                    write_meta_string_conn(
                        bootstrap,
                        META_BOOTSTRAP_COMPLETE,
                        &CORE_SCHEMA_VERSION.to_string(),
                    )?;
                }
                Ok(())
            },
        )?;
        db.bootstrap_work = bootstrap_work.get();
        Ok(db)
    }

    // Share transport/pool creation while keeping core and guild-store schemas separate.
    // No caller can obtain an unchecked pool before its initializer succeeds.
    // Guild stores call `open_pool` with their own scope.
    fn open_with_bootstrap(
        opts: &DbOpenOptions,
        initialize: impl FnOnce(&mut Connection) -> Result<()>,
        ready: impl FnOnce(&Connection) -> Result<()>,
    ) -> Result<Self> {
        Self::open_pool(opts, opts.migrate, PoolScope::Core, initialize, ready)
    }

    fn open_database(
        opts: &DbOpenOptions,
        remote: bool,
    ) -> Result<(Arc<libsql::Database>, DbRuntime)> {
        if remote && opts.token.trim().is_empty() {
            anyhow::bail!("db.token / JMODGUARD_DB_TOKEN is required when db.url is set");
        }
        if !remote && !opts.token.trim().is_empty() {
            anyhow::bail!("db.url / JMODGUARD_DB_URL is required when db.token is set");
        }
        let runtime =
            DbRuntime::with_operation_timeout(remote.then_some(REMOTE_OPERATION_TIMEOUT))?;
        let database = if remote {
            let connector = crate::remote_https::https_connector();
            runtime.block_on_database(
                "connect",
                libsql::Builder::new_remote(opts.url.clone(), opts.token.clone())
                    .connector(connector)
                    .build(),
            )?
        } else {
            let mut builder = libsql::Builder::new_local(opts.path.clone());
            if opts.read_only {
                builder = builder.flags(libsql::OpenFlags::SQLITE_OPEN_READ_ONLY);
            }
            runtime.block_on(builder.build())?
        };
        Ok((Arc::new(database), runtime))
    }

    // `bot_writer` selects how long local pooled connections wait for the
    // SQLite writer lock. Guild stores never set `migrate`, but only the bot
    // opens one writable, so its writes queue like the bot's core writes.
    // `scope` classifies every connection, including the bootstrap one,
    // before its first statement.
    fn open_pool(
        opts: &DbOpenOptions,
        bot_writer: bool,
        scope: PoolScope,
        initialize: impl FnOnce(&mut Connection) -> Result<()>,
        ready: impl FnOnce(&Connection) -> Result<()>,
    ) -> Result<Self> {
        Self::open_pool_with_precheck(opts, bot_writer, scope, |_| Ok(()), initialize, ready)
    }

    // Runs `pre_check` on the raw bootstrap connection before `configure`
    // applies persistent pragmas (such as `PRAGMA journal_mode=WAL`) so a
    // rejected local rollback-journal database is never mutated.
    fn open_pool_with_precheck(
        opts: &DbOpenOptions,
        bot_writer: bool,
        scope: PoolScope,
        pre_check: impl FnOnce(&mut Connection) -> Result<()>,
        initialize: impl FnOnce(&mut Connection) -> Result<()>,
        ready: impl FnOnce(&Connection) -> Result<()>,
    ) -> Result<Self> {
        let remote = !opts.url.trim().is_empty();
        let open_started = Instant::now();
        let (database, runtime) = Self::open_database(opts, remote)?;
        let open_ms = u64::try_from(open_started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let guild_store = scope == PoolScope::GuildStore;

        // Migrate / schema-check on a dedicated connection first, so no other
        // connections are racing the DDL at startup. The connection is closed
        // on the database runtime, including the error path.
        {
            let mut held = CloseBootstrap::connect(&database, &runtime)?;
            let step_started = Instant::now();
            {
                let pre = held.prepare_for_precheck(remote, opts.read_only, scope)?;
                pre_check(pre)?;
            }
            let bootstrap = held.configure(remote, opts.read_only, scope)?;
            initialize(bootstrap)?;
            let step_ms = u64::try_from(step_started.elapsed().as_millis()).unwrap_or(u64::MAX);
            tracing::info!(
                migrate = opts.migrate,
                open_ms,
                step_ms,
                "database startup step finished"
            );

            let pool_size = opts.pool_size.max(2) as usize;
            // The API does not migrate. Its pooled work is interactive and must
            // fail inside the browser abort. Startup above keeps the longer bound.
            let interactive_api = remote && !opts.migrate;
            let pool_runtime = if interactive_api {
                runtime.for_operation_timeout(Some(API_REMOTE_OPERATION_TIMEOUT))
            } else {
                runtime.clone()
            };
            let busy_timeout_ms = if bot_writer {
                BOT_LOCAL_BUSY_TIMEOUT_MS
            } else {
                API_LOCAL_BUSY_TIMEOUT_MS
            };
            let mut connections = Vec::with_capacity(pool_size);
            for _ in 0..pool_size {
                let mut connection =
                    Connection::from_database(Arc::clone(&database), pool_runtime.clone())
                        .context("failed to create pooled database connection")?;
                connection.set_read_only(opts.read_only);
                connection.set_guild_store(guild_store);
                configure_connection(&connection, remote, busy_timeout_ms, opts.read_only)?;
                connections.push(connection);
            }

            // Remote renewal gets its own runtime. A stalled pool read must not
            // occupy both database workers until the 75s startup deadline.
            // Local files share the pool runtime; there is no remote lifetime.
            // Only writable core pools renew; guild stores use the core fence.
            let lease_runtime = if opts.read_only || guild_store {
                None
            } else if remote {
                Some(DbRuntime::with_operation_timeout_workers(
                    Some(crate::db_compat::INTERACTIVE_READ_BUDGET),
                    1,
                )?)
            } else {
                Some(runtime.for_operation_timeout(None))
            };
            let lease_connection = match &lease_runtime {
                Some(lease_runtime) => {
                    let connection =
                        Connection::from_database(Arc::clone(&database), lease_runtime.clone())?;
                    configure_connection(&connection, remote, 2_000, false)?;
                    Some(connection)
                }
                None => None,
            };

            // Publish readiness only after the pool exists. A retry of
            // `open_with_until_ready` (remote first-boot) would otherwise
            // clear this marker after a later pool-connect failure, while an
            // API that already passed the gate is serving.
            ready(bootstrap)?;

            let lease_state = Arc::new(Mutex::new(ActiveLease {
                owner: None,
                generation: None,
            }));
            let launcher_fence = Arc::new(Mutex::new(None));
            let commit_lease_probe = Arc::new(Mutex::new(None));
            Ok(Self {
                path: opts.path.clone(),
                remote,
                read_only: opts.read_only,
                _database: Arc::clone(&database),
                runtime: runtime.clone(),
                lease_runtime,
                bootstrap_work: BootstrapWork::Complete,
                connections: Arc::new(ConnectionPool {
                    idle: Mutex::new(connections),
                    database,
                    runtime: pool_runtime,
                    remote,
                    read_only: opts.read_only,
                    busy_timeout_ms,
                    lease_state: Arc::clone(&lease_state),
                    generation_source: Mutex::new(None),
                    launcher_fence: Arc::clone(&launcher_fence),
                    commit_lease_probe,
                    guild_store,
                    outage: PrimaryOutageGate::default(),
                }),
                lease_connection: Arc::new(Mutex::new(lease_connection)),
                permits: Arc::new(tokio::sync::Semaphore::new(pool_size)),
                permit_timeout: remote.then_some(if opts.migrate {
                    REMOTE_OPERATION_TIMEOUT
                } else {
                    API_REMOTE_OPERATION_TIMEOUT
                }),
                required_config_version: Arc::new(std::sync::atomic::AtomicU64::new(0)),
                config_write_generation: Arc::new(std::sync::atomic::AtomicU64::new(0)),
                config_floor_lock: Arc::new(parking_lot::Mutex::new(())),
                settings_write_lock: Arc::new(tokio::sync::Mutex::new(())),
                lease_state,
                launcher_fence,
                #[cfg(test)]
                before_final_lease_reread: Arc::new(Mutex::new(None)),
                #[cfg(test)]
                during_leased_guild_commit: Arc::new(Mutex::new(None)),
                #[cfg(test)]
                after_advised_due_read: Arc::new(Mutex::new(None)),
                #[cfg(test)]
                after_advised_busy: Arc::new(Mutex::new(None)),
                #[cfg(debug_assertions)]
                test_config_snapshot: Arc::new(Mutex::new(None)),
            })
        }
    }

    /// Fault injection for remote replica-lag regression coverage. The next
    /// ordinary config read returns this previously captured snapshot; a
    /// primary-routed fallback must still satisfy the process's durable floor.
    #[cfg(debug_assertions)]
    pub fn test_inject_next_config_snapshot(&self, snapshot: (u64, String, ConfigParts)) {
        *self
            .test_config_snapshot
            .lock()
            .expect("test config snapshot lock poisoned") = Some(snapshot);
    }

    #[cfg(debug_assertions)]
    pub(super) fn take_test_config_snapshot(&self) -> Option<(u64, String, ConfigParts)> {
        self.test_config_snapshot
            .lock()
            .expect("test config snapshot lock poisoned")
            .take()
    }

    /// Retries `open_with` for both processes: incomplete schema, a local
    /// SQLite lock, or a remote database that is still waking.
    ///
    /// systemd `After=jmodguard-bot.service` only waits for the bot *process*
    /// to exist, not for migrate to finish. Fail-fast plus `Restart=on-failure`
    /// turns that into a crash loop. Auth failures and other non-retryable
    /// errors still fail immediately. Exhaustion wraps the last classified
    /// error; callers add process-specific context (API vs bot).
    pub async fn open_with_until_ready(
        opts: DbOpenOptions,
        attempts: u32,
        delay: Duration,
    ) -> Result<Self> {
        let attempts = attempts.max(1);
        // `open_with` owns a synchronous libSQL compatibility boundary. Run
        // each attempt on its own OS thread so callers can continue polling
        // health and shutdown futures. Do not abort an in-flight open on the
        // retry deadline: that would drop the real error (including
        // `SchemaNotReady`) and leave a migrate worker running after the
        // caller has given up. Shutdown still drops the oneshot receiver;
        // process exit then abandons the OS thread.
        let deadline = (!delay.is_zero()).then(|| Instant::now() + delay.saturating_mul(attempts));
        let mut last = None;
        for i in 0..attempts {
            if deadline.is_some_and(|deadline| {
                deadline.saturating_duration_since(Instant::now()).is_zero()
            }) {
                break;
            }
            let opened = Self::open_with_on_worker(opts.clone()).await;
            match opened {
                Ok(db) => return Ok(db),
                Err(err) if is_startup_retryable(&err, !opts.url.trim().is_empty()) => {
                    tracing::info!(
                        kind = ?startup_retry_kind(&err, !opts.url.trim().is_empty()),
                        "database not ready (attempt {}/{attempts}); retrying",
                        i + 1
                    );
                    last = Some(err);
                    if i + 1 < attempts {
                        let sleep_for = deadline
                            .map(|deadline| {
                                deadline
                                    .saturating_duration_since(Instant::now())
                                    .min(delay)
                            })
                            .unwrap_or(delay);
                        if sleep_for.is_zero() {
                            break;
                        }
                        tokio::time::sleep(sleep_for).await;
                    }
                }
                Err(err) => return Err(err),
            }
        }
        Err(last.unwrap_or_else(|| {
            anyhow::Error::new(SchemaNotReady("database schema not ready".into()))
        }))
        .context("timed out retrying database open")
    }

    /// Retries `open_with` until `budget.budget` elapses. An attempt already
    /// running is allowed to finish. The next attempt is a new runtime and
    /// connection; a timed-out stream from the previous attempt is not reused.
    pub async fn open_with_budget(opts: DbOpenOptions, budget: StartupOpenBudget) -> Result<Self> {
        let started = Instant::now();
        let deadline = started + budget.budget;
        let remote = !opts.url.trim().is_empty();
        let mut last = None;
        let mut attempt = 0_u32;
        loop {
            if attempt > 0 && Instant::now() >= deadline {
                break;
            }
            attempt += 1;
            match Self::open_with_on_worker(opts.clone()).await {
                Ok(db) => {
                    let elapsed_ms =
                        u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                    tracing::info!(
                        attempt,
                        retried = attempt > 1,
                        elapsed_ms,
                        "database open finished"
                    );
                    return Ok(db);
                }
                Err(err) => {
                    let Some(kind) = startup_retry_kind(&err, remote) else {
                        return Err(err);
                    };
                    last = Some(err);
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        break;
                    }
                    let sleep_for =
                        startup_backoff(attempt, budget.initial_backoff, budget.max_backoff)
                            .min(remaining);
                    if sleep_for.is_zero() {
                        break;
                    }
                    let elapsed = started.elapsed();
                    tracing::info!(
                        attempt,
                        kind = ?kind,
                        elapsed_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
                        budget_ms = u64::try_from(budget.budget.as_millis()).unwrap_or(u64::MAX),
                        backoff_ms = u64::try_from(sleep_for.as_millis()).unwrap_or(u64::MAX),
                        "database not ready; retrying"
                    );
                    tokio::time::sleep(sleep_for).await;
                }
            }
        }
        Err(last.unwrap_or_else(|| {
            anyhow::Error::new(SchemaNotReady("database schema not ready".into()))
        }))
        .context("timed out retrying database open")
    }

    async fn open_with_on_worker(opts: DbOpenOptions) -> Result<Self> {
        let probe = current_startup_probe();
        let tripwire = writer_open_tripwire();
        let (send, receive) = tokio::sync::oneshot::channel();
        std::thread::Builder::new()
            .name("jmodguard-db-open".into())
            .spawn(move || {
                // The receiver can be dropped on shutdown. The worker still
                // finishes the synchronous open; process exit reaps it.
                let _probe = enter_startup_probe(probe);
                if let Some(flag) = tripwire {
                    arm_writer_open_tripwire(flag);
                }
                let _ = send.send(Self::open_with(opts));
            })
            .context("failed to start database-open worker")?;
        receive
            .await
            .context("database-open worker stopped before returning a result")?
    }

    /// Runs a blocking compatibility closure on a libSQL connection off the
    /// application async runtime. Dropping this future tells the in-flight
    /// database call to stop so the blocking task can release the connection.
    pub async fn with_conn<T, F>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&mut Connection) -> Result<T> + Send + 'static,
        T: Send + 'static,
    {
        self.with_conn_deadline(None, f).await
    }

    async fn with_conn_deadline<T, F>(
        &self,
        write_deadline: Option<tokio::time::Instant>,
        f: F,
    ) -> Result<T>
    where
        F: FnOnce(&mut Connection) -> Result<T> + Send + 'static,
        T: Send + 'static,
    {
        if let Some(deadline) = write_deadline {
            self.connections
                .runtime
                .remaining_until(WAIT_FOR_CONNECTION, deadline)?;
        }
        if !self.remote {
            return self.with_conn_inner(f, None, write_deadline).await;
        }
        let gate = &self.connections.outage;
        let generation = match gate.admit()? {
            Admission::Work(generation) => generation,
            Admission::Probe(probe) => {
                let result = self
                    .with_conn_inner(
                        move |conn| {
                            let tx = conn.transaction_primary_snapshot_before(write_deadline)?;
                            tx.query_row("SELECT 1", (), |_| Ok(()))?;
                            tx.finish_read()
                        },
                        None,
                        write_deadline,
                    )
                    .await;
                match result {
                    Err(error)
                        if write_deadline.is_some()
                            && matches!(
                                local_database_timeout_operation(&error),
                                Some(
                                    WAIT_FOR_CONNECTION
                                        | CHECKOUT_CONNECTION
                                        | BEGIN_PRIMARY_SNAPSHOT
                                )
                            ) =>
                    {
                        probe.release_without_attempt();
                        return Err(error);
                    }
                    result => probe.finish(result)?,
                }
            }
        };
        let started = Instant::now();
        self.with_conn_inner(f, Some(generation), write_deadline)
            .await
            .map_err(|error| gate.record_failure(generation, started.elapsed(), error))
    }

    async fn with_ungated_conn<T, F>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&mut Connection) -> Result<T> + Send + 'static,
        T: Send + 'static,
    {
        self.with_conn_inner(f, None, None).await
    }

    async fn with_conn_inner<T, F>(
        &self,
        f: F,
        generation: Option<u64>,
        write_deadline: Option<tokio::time::Instant>,
    ) -> Result<T>
    where
        F: FnOnce(&mut Connection) -> Result<T> + Send + 'static,
        T: Send + 'static,
    {
        let acquire = Arc::clone(&self.permits).acquire_owned();
        let runtime = &self.connections.runtime;
        let permit = match (write_deadline, self.permit_timeout) {
            (Some(deadline), permit_timeout) => {
                runtime
                    .wait_locally_before(WAIT_FOR_CONNECTION, deadline, permit_timeout, acquire)
                    .await?
            }
            (None, Some(timeout)) => tokio::time::timeout(timeout, acquire)
                .await
                .map_err(|_| database_operation_timed_out(WAIT_FOR_CONNECTION, timeout))?,
            (None, None) => acquire.await,
        }
        .context("database connection limiter closed")?;
        let connections = Arc::clone(&self.connections);
        let required_config_version = Arc::clone(&self.required_config_version);
        let config_write_generation = Arc::clone(&self.config_write_generation);
        let config_floor_lock = Arc::clone(&self.config_floor_lock);
        let (checked_out, checkout) = write_deadline
            .map(|_| tokio::sync::oneshot::channel())
            .unzip();
        let work = run_cancellable_db_work(move || {
            // The permit belongs to the blocking task, not its awaiter. Tokio
            // cannot cancel blocking work, so an aborted request must not let
            // another operation exceed the configured pool bound. Dropping the
            // caller signals the in-flight database call so this task can roll
            // back and return the permit instead of keeping both until the
            // operation deadline.
            let _permit = permit;
            if let Some(deadline) = write_deadline {
                connections
                    .runtime
                    .remaining_until(CHECKOUT_CONNECTION, deadline)?;
            }
            if let Some(generation) = generation {
                connections.outage.check(generation)?;
            }
            let mut connection = ConnectionLease::checkout(connections)?;
            if let Some(checked_out) = checked_out {
                checked_out
                    .send(())
                    .map_err(|_| anyhow::anyhow!("database connection checkout abandoned"))?;
            }
            let result = f(&mut connection);
            if result.is_ok()
                || result
                    .as_ref()
                    .err()
                    .is_some_and(is_database_commit_indeterminate)
            {
                let committed_version = connection.take_config_version();
                if committed_version > 0 {
                    let _floor = config_floor_lock.lock();
                    // Odd while publishing, even when stable. Rebaseline code
                    // uses this as a seqlock so reused version numbers after a
                    // provider rollback cannot hide a concurrent local write.
                    config_write_generation.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    required_config_version
                        .fetch_max(committed_version, std::sync::atomic::Ordering::SeqCst);
                    config_write_generation.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
            }
            if connection.pool.remote && result.is_err()
                || connection.is_tainted()
                || result
                    .as_ref()
                    .err()
                    .is_some_and(is_database_operation_timeout)
            {
                connection.discard();
            }
            result
        });
        tokio::pin!(work);
        if let (Some(deadline), Some(mut checkout)) = (write_deadline, checkout) {
            // Bound dispatch to the blocking pool and stream reset. After
            // checkout, the transaction owns the deadline and any cleanup.
            tokio::select! {
                biased;
                result = runtime.wait_locally_before(CHECKOUT_CONNECTION, deadline, None, &mut checkout) => {
                    if let Err(error) = result {
                        // Prevent SQL from starting if expiry won the handoff.
                        // If the worker already sent, await its actual outcome.
                        checkout.close();
                        if checkout.try_recv().is_err() {
                            return Err(error);
                        }
                    }
                }
                result = &mut work => return result,
            }
        }
        work.await
    }

    /// Serialized, dedicated connection for the two narrow lease CAS operations.
    /// Cancellation abandons the request and discards its stream before reuse.
    async fn with_lease_conn<T, F>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&mut Connection) -> Result<T> + Send + 'static,
        T: Send + 'static,
    {
        anyhow::ensure!(!self.read_only, "read-only database cannot renew a lease");
        let runtime = self
            .lease_runtime
            .clone()
            .context("guild-store database cannot renew a lease")?;
        let slot = Arc::clone(&self.lease_connection);
        let database = Arc::clone(&self._database);
        let remote = self.remote;
        let watch = crate::db_compat::AbandonWatch::new();
        let _caller = CallerCancel::arm(Arc::clone(&watch));
        spawn_db_blocking(move || {
            let _caller = crate::db_compat::enter_caller_abandon(watch);
            let mut slot = slot
                .lock()
                .map_err(|_| anyhow::anyhow!("lease connection lock poisoned"))?;
            let result = (|| {
                if slot.is_none() {
                    let connection = Connection::from_database(database, runtime)?;
                    configure_connection(&connection, remote, 2_000, false)?;
                    *slot = Some(connection);
                }
                let connection = slot.as_mut().expect("lease connection initialized");
                if remote {
                    connection.reset_remote_stream()?;
                }
                f(connection)
            })();
            if result.is_err() {
                *slot = None;
            }
            result
        })
        .await
        .context("lease db task panicked")?
    }

    /// Runs a closure synchronously using a pooled connection.
    pub fn with_conn_sync<T, F>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&mut Connection) -> Result<T>,
    {
        let acquire = Arc::clone(&self.permits).acquire_owned();
        let permit = match self.permit_timeout {
            Some(timeout) => self
                .runtime
                .block_on(async move { tokio::time::timeout(timeout, acquire).await })
                .map_err(|_| database_operation_timed_out("waiting for connection", timeout))?,
            None => self.runtime.block_on(acquire),
        }
        .context("database connection limiter closed")?;
        let _permit = permit;
        let mut connection = ConnectionLease::checkout(Arc::clone(&self.connections))?;
        let result = f(&mut connection);
        if result.is_ok()
            || result
                .as_ref()
                .err()
                .is_some_and(is_database_commit_indeterminate)
        {
            let committed_version = connection.take_config_version();
            if committed_version > 0 {
                let _floor = self.config_floor_lock.lock();
                self.config_write_generation
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                self.required_config_version
                    .fetch_max(committed_version, std::sync::atomic::Ordering::SeqCst);
                self.config_write_generation
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        }
        if connection.pool.remote && result.is_err()
            || connection.is_tainted()
            || result
                .as_ref()
                .err()
                .is_some_and(is_database_operation_timeout)
        {
            connection.discard();
        }
        result
    }

    pub fn required_config_version(&self) -> u64 {
        self.required_config_version
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn config_write_generation(&self) -> u64 {
        self.config_write_generation
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn require_config_version(&self, version: u64) {
        let _floor = self.config_floor_lock.lock();
        self.required_config_version
            .fetch_max(version, std::sync::atomic::Ordering::SeqCst);
    }

    /// Lowers a process-local read-your-write floor only when it still equals
    /// the value whose loss was confirmed by a primary-routed transaction.
    pub fn rebaseline_required_config_version(
        &self,
        expected: u64,
        version: u64,
        write_generation: u64,
    ) -> bool {
        let _floor = self.config_floor_lock.lock();
        if write_generation & 1 != 0 || self.config_write_generation() != write_generation {
            return false;
        }
        let mut current = self.required_config_version();
        while current > version && current <= expected {
            match self.required_config_version.compare_exchange(
                current,
                version,
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
            ) {
                Ok(_) => break,
                Err(actual) => current = actual,
            }
        }
        true
    }
}

// ---------------------------------------------------------------------------

std::thread_local! {
    static WRITER_OPEN_FLAG: std::cell::Cell<Option<Arc<std::sync::atomic::AtomicBool>>> =
        const { std::cell::Cell::new(None) };
}

/// Arms a thread-local flag that records writable `Db::open_with` and
/// `UpdateControl::open` calls. Other tests leave it unset.
pub fn arm_writer_open_tripwire(flag: Arc<std::sync::atomic::AtomicBool>) {
    WRITER_OPEN_FLAG.with(|slot| slot.set(Some(flag)));
}

pub(crate) fn writer_open_tripwire() -> Option<Arc<std::sync::atomic::AtomicBool>> {
    WRITER_OPEN_FLAG
        .with(|slot| slot.take())
        .inspect(|flag| WRITER_OPEN_FLAG.with(|slot| slot.set(Some(Arc::clone(flag)))))
}

fn note_writable_open() {
    if let Some(flag) = writer_open_tripwire() {
        flag.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

#[cfg(test)]
pub(crate) fn test_mark_connection_pool_remote(db: &mut Db) {
    Arc::get_mut(&mut db.connections)
        .expect("connection pool must be uniquely owned in this test")
        .remote = true;
}

#[cfg(test)]
mod tests;
