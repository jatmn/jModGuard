//! Small synchronous facade over libSQL's async connection API.
//!
//! The data layer predates remote database support and intentionally performs
//! each logical operation inside a blocking closure. Keeping that boundary
//! lets local SQLite and remote libSQL share the exact same SQL paths while
//! the libSQL runtime handles either transport underneath.

use anyhow::{Context as _, Result};
use fallible_iterator::FallibleIterator;
use libsql::params::IntoParams;
use libsql_sqlite3_parser::ast::{Cmd, PragmaBody, Stmt};
use libsql_sqlite3_parser::lexer::sql::Parser;
use parking_lot::Mutex;
use std::cell::RefCell;
use std::fmt::Display;
use std::future::Future;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;
use tokio::time::Instant;

pub use libsql::{Row, Value, params, params_from_iter};

pub(crate) const BEGIN_PRIMARY_SNAPSHOT: &str = "begin primary snapshot";

static RECEIPT_PRUNE_COUNTER: AtomicU64 = AtomicU64::new(0);
// 64 possible 64-KiB pages cover row, both receipt B-trees and split paths.
// This is independently admitted before creating/refreshing our own receipt.
const RECEIPT_GROWTH_ALLOWANCE: u64 = 4 * 1024 * 1024;
// Plain inserts: remote libSQL sends a statement that returns rows as a
// describe request and a cursor request, but an execute as one request.
const INSERT_MUTATION_RECEIPT_SQL: &str = "
    INSERT INTO mutation_receipts (receipt_id, created_at)
    SELECT ?1, unixepoch()
    WHERE COALESCE((SELECT value FROM meta WHERE key='restore_fence'), '0') != '1'";
const INSERT_UNFENCED_MUTATION_RECEIPT_SQL: &str = "
    INSERT INTO mutation_receipts (receipt_id, created_at)
    VALUES (?1, unixepoch())";

/// A failed commit guard evaluates `json_set('{}', <this path>, 1)`. A plain
/// SELECT has no RAISE() outside a trigger, and remote libSQL forbids
/// temporary triggers, so the invalid JSON path is the abort. SQLite names
/// the path in the error, which marks a guard failure.
const COMMIT_CHECK_MARKER: &str = "jmodguard_commit_check";
/// The batched lease guard compares the expiry with a clock reading this far
/// ahead. A response that arrives later rechecks the lease in Rust.
const COMMIT_CHECK_LEASE_SLACK_MS: i64 = 2_000;

/// Which pre-commit statements a commit-check batch carries. With a commit
/// lease probe, the receipt refresh and lease check run before the probe.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CommitChecks {
    All,
    EpochAndCapacity,
}

/// A single-quoted SQL text literal.
pub(crate) fn sql_text_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

#[derive(Debug, thiserror::Error)]
#[error("query returned no rows")]
struct QueryReturnedNoRows;

#[derive(Debug, thiserror::Error)]
#[error("remote database {operation} timed out after {timeout:?}")]
pub struct DatabaseOperationTimedOut {
    operation: &'static str,
    timeout: Duration,
    remote_failure: Option<RemoteOperationFailed>,
}

#[derive(Clone, Copy)]
enum DatabaseWait {
    Timeout(Duration),
    Deadline(Instant),
}

#[derive(Debug, thiserror::Error)]
#[error("remote database {operation} ended because the caller stopped waiting")]
pub struct DatabaseCallerAbandoned {
    operation: &'static str,
}

#[derive(Debug, thiserror::Error)]
#[error("remote database commit outcome is indeterminate: {0}")]
pub struct DatabaseCommitIndeterminate(#[source] anyhow::Error);

#[derive(Clone, Copy, Debug, thiserror::Error)]
#[error("remote database {operation} failed")]
struct RemoteOperationFailed {
    operation: &'static str,
    replica_routable: bool,
}

/// libSQL 0.10's adapter converts Hyper errors to strings and prefixes HTTP
/// response failures with the status before putting either in Error::Hrana.
fn is_remote_availability_error(error: &libsql::Error) -> bool {
    let message = match error {
        libsql::Error::Hrana(cause) => cause.to_string().to_ascii_lowercase(),
        libsql::Error::RemoteSqliteFailure(_, _, message) => message.to_ascii_lowercase(),
        _ => return false,
    };
    if let Some(response) = message.strip_prefix("api error: `status=") {
        let status = response.split_ascii_whitespace().next();
        if matches!(status, Some("502" | "503" | "504")) {
            return true;
        }
        if matches!(status, Some("401" | "403")) {
            return false;
        }
    }
    if let Some(transport) = message.strip_prefix("http error:") {
        return [
            "error trying to connect",
            "network is unreachable",
            "connection refused",
            "connection reset",
            "connection closed",
            "connection error",
            "broken pipe",
            "error reading a body from connection",
        ]
        .iter()
        .any(|failure| transport.contains(failure));
    }
    message.contains("transaction_timeout")
        || message.contains("transaction timed out")
        || message.contains("transaction timed-out")
}

fn unavailable_operation(error: &anyhow::Error) -> Option<RemoteOperationFailed> {
    if let Some(timeout) = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<DatabaseOperationTimedOut>())
    {
        return timeout.remote_failure;
    }
    error
        .chain()
        .any(|cause| {
            cause
                .downcast_ref::<libsql::Error>()
                .is_some_and(is_remote_availability_error)
        })
        .then(|| {
            error
                .downcast_ref::<RemoteOperationFailed>()
                .copied()
                .unwrap_or(RemoteOperationFailed {
                    operation: "remote SQL",
                    replica_routable: false,
                })
        })
}

pub(crate) fn remote_unavailable_operation(error: &anyhow::Error) -> Option<&'static str> {
    let failure = unavailable_operation(error)?;
    (!failure.replica_routable).then_some(failure.operation)
}

pub(crate) fn replica_read_unavailable(error: &anyhow::Error) -> bool {
    unavailable_operation(error).is_some_and(|failure| failure.replica_routable)
}

pub(crate) fn is_database_operation_timeout(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause.downcast_ref::<DatabaseOperationTimedOut>().is_some()
            || cause.downcast_ref::<DatabaseCallerAbandoned>().is_some()
    })
}

pub(crate) fn local_database_timeout_operation(error: &anyhow::Error) -> Option<&'static str> {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<DatabaseOperationTimedOut>())
        .filter(|timeout| timeout.remote_failure.is_none())
        .map(|timeout| timeout.operation)
}

pub(crate) fn database_caller_abandoned(operation: &'static str) -> anyhow::Error {
    DatabaseCallerAbandoned { operation }.into()
}

pub(crate) fn is_database_commit_indeterminate(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<DatabaseCommitIndeterminate>()
            .is_some()
    })
}

/// A proven SQLite lock conflict permits retrying a deferred promotion after rollback.
pub(crate) fn is_database_busy(error: &anyhow::Error) -> bool {
    if is_database_commit_indeterminate(error) {
        return false;
    }
    error.chain().any(|cause| {
        match cause.downcast_ref::<libsql::Error>() {
            Some(
                libsql::Error::SqliteFailure(code, _)
                | libsql::Error::RemoteSqliteFailure(code, _, _),
            ) => code & 0xff == 5,
            // Hrana exposes the remote SQLite code in its structured error's
            // display. Timeouts and connection loss do not identify contention.
            Some(libsql::Error::Hrana(_)) => cause.to_string().contains("SQLITE_BUSY"),
            _ => false,
        }
    })
}

/// After our own deadline, one attempt to drop a remote writer lock.
///
/// Short enough that a hung ROLLBACK cannot hold the API call, and shorter
/// than the provider's transaction steal so the next writer is not stuck
/// behind an abandoned `BEGIN IMMEDIATE`.
pub(crate) const REMOTE_LOCK_RELEASE_TIMEOUT: Duration = Duration::from_millis(300);

/// Remote reads and snapshots must end before the provider closes an
/// interactive transaction (about five seconds). One hung statement otherwise
/// waits out the pool deadline and can hold the writer across the lease TTL.
pub(crate) const INTERACTIVE_READ_BUDGET: Duration = Duration::from_secs(4);

/// True when Bunny Database / Turso closed an interactive Hrana transaction.
///
/// This is distinct from the client-side [`DatabaseOperationTimedOut`] deadline.
/// The provider kills idle or long interactive transactions (often around five
/// seconds) and the next statement fails at cursor step 0 with
/// `TRANSACTION_TIMEOUT`. ROLLBACK after that then reports that no transaction
/// is active. Our own deadline's text also contains "transaction timed out"
/// when the operation name ends in "transaction"; that is not a dead stream.
pub(crate) fn is_remote_interactive_timeout(error: &anyhow::Error) -> bool {
    if is_database_operation_timeout(error) {
        return false;
    }
    error.chain().any(|cause| {
        let message = cause.to_string();
        let lower = message.to_ascii_lowercase();
        message.contains("TRANSACTION_TIMEOUT")
            || lower.contains("transaction timed out")
            || lower.contains("cannot rollback - no transaction is active")
    })
}

/// These failures leave a baton unusable even if the server transaction has
/// not reached its timeout. Retire it without replaying the failed operation.
fn is_remote_stream_lost(error: &anyhow::Error) -> bool {
    is_remote_interactive_timeout(error)
        || error.chain().any(|cause| {
            let message = cause.to_string().to_ascii_lowercase();
            message.contains("invalid baton") || message.contains("no runtime")
        })
}

/// A read already produced its snapshot. ROLLBACK is only how we avoid COMMIT
/// semantics; if the provider already dropped the transaction, the read is
/// still determinate.
fn remote_read_rollback_is_complete(error: &anyhow::Error) -> bool {
    is_remote_stream_lost(error)
}

/// Hidden helper for unit tests in dependent crates.
#[doc(hidden)]
pub fn test_database_commit_indeterminate_error() -> anyhow::Error {
    DatabaseCommitIndeterminate(anyhow::anyhow!("lost commit")).into()
}

/// A deadline detected locally before the next database operation starts.
pub(crate) fn database_operation_timed_out(
    operation: &'static str,
    timeout: Duration,
) -> anyhow::Error {
    DatabaseOperationTimedOut {
        operation,
        timeout,
        remote_failure: None,
    }
    .into()
}

pub trait OptionalExtension<T> {
    fn optional(self) -> Result<Option<T>>;
}

impl<T> OptionalExtension<T> for Result<T> {
    fn optional(self) -> Result<Option<T>> {
        match self {
            Ok(value) => Ok(Some(value)),
            Err(error) if error.downcast_ref::<QueryReturnedNoRows>().is_some() => Ok(None),
            Err(error) => Err(error),
        }
    }
}

struct RuntimeThread {
    shutdown: Mutex<Option<mpsc::Sender<()>>>,
    join: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl Drop for RuntimeThread {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown.lock().take() {
            let _ = shutdown.send(());
        }
        if let Some(join) = self.join.lock().take() {
            let _ = join.join();
        }
    }
}

/// Guild-store identity last confirmed on one pooled connection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SchemaVerification {
    pub schema_version: i64,
    pub user_version: i64,
    pub store_id: String,
    pub dedicated_guild_id: Option<i64>,
}

/// Counts write transactions and database calls for the startup that installed it.
///
/// Only connections created while this probe is current increment it, so
/// parallel tests do not share a counter.
#[derive(Debug, Default)]
pub struct StartupProbe {
    immediate: AtomicU64,
    transactions: AtomicU64,
    queries: AtomicU64,
    catalog: AtomicU64,
    #[cfg(test)]
    connection_opens: AtomicU64,
    #[cfg(test)]
    runtime_starts: AtomicU64,
    /// Primary statements by Bot Resources path label, as counted for the
    /// process-wide `db_primary_paths` family.
    primary_paths: Mutex<std::collections::BTreeMap<String, u64>>,
}

impl StartupProbe {
    pub fn transactions(&self) -> u64 {
        self.transactions.load(Ordering::Relaxed)
    }

    pub fn immediate(&self) -> u64 {
        self.immediate.load(Ordering::Relaxed)
    }

    pub fn queries(&self) -> u64 {
        self.queries.load(Ordering::Relaxed)
    }

    pub fn catalog(&self) -> u64 {
        self.catalog.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub fn connection_opens(&self) -> u64 {
        self.connection_opens.load(Ordering::Relaxed)
    }

    /// Database runtimes started; each owns one owner thread and two workers.
    #[cfg(test)]
    pub fn runtime_starts(&self) -> u64 {
        self.runtime_starts.load(Ordering::Relaxed)
    }

    /// Primary statements this probe's databases counted under `label`.
    pub fn primary_statements(&self, label: &str) -> u64 {
        self.primary_paths.lock().get(label).copied().unwrap_or(0)
    }

    /// Every path label with primary statements counted by this probe.
    pub fn primary_labels(&self) -> Vec<String> {
        self.primary_paths.lock().keys().cloned().collect()
    }

    fn record_primary(&self, label: &str, statements: u64) {
        let mut paths = self.primary_paths.lock();
        let count = paths.entry(label.to_owned()).or_default();
        *count = count.saturating_add(statements);
    }

    pub(crate) fn record_immediate(&self) {
        self.immediate.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn record_query(&self) {
        self.queries.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn record_catalog(&self) {
        self.catalog.fetch_add(1, Ordering::Relaxed);
    }
}

thread_local! {
    static STARTUP_PROBE: RefCell<Option<Arc<StartupProbe>>> = const { RefCell::new(None) };
}

#[doc(hidden)]
pub fn install_startup_probe(probe: Option<Arc<StartupProbe>>) -> Option<Arc<StartupProbe>> {
    STARTUP_PROBE.with(|slot| slot.replace(probe))
}

#[doc(hidden)]
pub fn current_startup_probe() -> Option<Arc<StartupProbe>> {
    STARTUP_PROBE.with(|slot| slot.borrow().clone())
}

/// Restores the previous probe when dropped. Forward this into a worker
/// thread before that thread opens a database runtime.
pub struct StartupProbeGuard {
    previous: Option<Arc<StartupProbe>>,
}

impl Drop for StartupProbeGuard {
    fn drop(&mut self) {
        install_startup_probe(self.previous.take());
    }
}

#[doc(hidden)]
pub fn enter_startup_probe(probe: Option<Arc<StartupProbe>>) -> StartupProbeGuard {
    StartupProbeGuard {
        previous: install_startup_probe(probe),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum GrowthAdmission {
    Open,
    Paused,
}

#[derive(Default)]
struct GrowthGuard(AtomicBool);

impl GrowthGuard {
    fn state(&self) -> GrowthAdmission {
        if self.0.load(Ordering::Acquire) {
            GrowthAdmission::Paused
        } else {
            GrowthAdmission::Open
        }
    }

    fn pause(&self) {
        self.0.store(true, Ordering::Release);
    }
}

static NEXT_RUNTIME_ID: AtomicU64 = AtomicU64::new(1);

fn next_runtime_id() -> u64 {
    NEXT_RUNTIME_ID.fetch_add(1, Ordering::Relaxed)
}

/// Write-operation deadline captured from a specific [`DbRuntime`] before checkout.
///
/// Remote runtimes always carry a concrete deadline (`Some(Instant)`); local
/// SQLite runtimes carry an unbounded local deadline (`None`). Private fields
/// prevent callers from forging an uncaptured `None` or arbitrary `Instant`
/// when calling [`crate::db::Db::with_conn_before`].
#[derive(Debug, Clone, Copy)]
pub(crate) struct CaptureWriteDeadline {
    runtime_id: u64,
    deadline: Option<Instant>,
}

impl CaptureWriteDeadline {
    pub(crate) fn for_runtime(self, runtime: &DbRuntime) -> Result<Option<Instant>> {
        anyhow::ensure!(
            self.runtime_id == runtime.runtime_id,
            "capture write deadline belongs to a different database"
        );
        anyhow::ensure!(
            self.deadline.is_some() || !runtime.is_remote(),
            "remote capture requires a checkout write deadline"
        );
        Ok(self.deadline)
    }
}

#[derive(Clone)]
pub struct DbRuntime {
    runtime_id: u64,
    handle: tokio::runtime::Handle,
    _thread: Arc<RuntimeThread>,
    operation_timeout: Option<Duration>,
    replica_routable: bool,
    // Shared by all connections for one physical Db pool. A discovered bound
    // violation pauses growth until that runtime is restarted and repaired.
    growth_guard: Arc<GrowthGuard>,
    startup_probe: Option<Arc<StartupProbe>>,
    /// Test-only stand-in for `tokio::time::timeout`. The database runtime is
    /// multi-thread, and `tokio::time::pause` refuses that flavor.
    #[cfg(test)]
    manual_clock: Arc<Mutex<Option<Arc<ManualClock>>>>,
    /// How many timed-out opens have entered the short release. Tests wait for
    /// this before unblocking a hung BEGIN, so the response cannot win the
    /// original deadline race.
    #[cfg(test)]
    open_releases: Arc<AtomicU64>,
}

impl DbRuntime {
    pub(crate) fn growth_paused(&self) -> bool {
        self.growth_guard.state() == GrowthAdmission::Paused
    }
    pub fn new() -> Result<Self> {
        Self::with_operation_timeout(None)
    }

    pub fn for_operation_timeout(&self, operation_timeout: Option<Duration>) -> Self {
        Self {
            runtime_id: next_runtime_id(),
            operation_timeout,
            ..self.clone()
        }
    }

    fn for_replica_read(&self) -> Self {
        Self {
            replica_routable: true,
            ..self.clone()
        }
    }

    pub fn with_operation_timeout(operation_timeout: Option<Duration>) -> Result<Self> {
        Self::with_operation_timeout_workers(operation_timeout, 2)
    }

    pub(crate) fn with_operation_timeout_workers(
        operation_timeout: Option<Duration>,
        worker_threads: usize,
    ) -> Result<Self> {
        let worker_threads = worker_threads.max(1);
        let max_blocking = worker_threads.saturating_mul(4).max(2);
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let (shutdown_tx, shutdown_rx) = mpsc::channel();
        let join = std::thread::Builder::new()
            .name("jmodguard-db-owner".into())
            .stack_size(512 * 1024)
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(worker_threads)
                    .max_blocking_threads(max_blocking)
                    .thread_stack_size(1024 * 1024)
                    .enable_all()
                    .thread_name("jmodguard-db")
                    .build();
                match runtime {
                    Ok(runtime) => {
                        if ready_tx.send(Ok(runtime.handle().clone())).is_ok() {
                            let _ = shutdown_rx.recv();
                        }
                        // The runtime is deliberately dropped on this plain OS
                        // thread, never from an async request or test context.
                        drop(runtime);
                    }
                    Err(error) => {
                        let _ = ready_tx.send(Err(error.to_string()));
                    }
                }
            })
            .context("failed to spawn libSQL runtime owner")?;
        let handle = ready_rx
            .recv()
            .context("libSQL runtime owner stopped during startup")?
            .map_err(anyhow::Error::msg)?;
        let startup_probe = current_startup_probe();
        #[cfg(test)]
        if let Some(probe) = &startup_probe {
            probe.runtime_starts.fetch_add(1, Ordering::Relaxed);
        }
        Ok(Self {
            runtime_id: next_runtime_id(),
            handle,
            _thread: Arc::new(RuntimeThread {
                shutdown: Mutex::new(Some(shutdown_tx)),
                join: Mutex::new(Some(join)),
            }),
            operation_timeout,
            replica_routable: false,
            growth_guard: Arc::new(GrowthGuard::default()),
            startup_probe,
            #[cfg(test)]
            manual_clock: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            open_releases: Arc::new(AtomicU64::new(0)),
        })
    }

    pub fn block_on<F>(&self, future: F) -> F::Output
    where
        F: Future + Send,
        F::Output: Send,
    {
        // Startup and tests may call the synchronous facade from an application
        // Tokio runtime. Multi-thread runtimes can hand the worker slot back
        // while this call blocks. Current-thread runtimes cannot, so use one
        // scoped OS thread in that less common case.
        match tokio::runtime::Handle::try_current() {
            Ok(current)
                if current.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread =>
            {
                tokio::task::block_in_place(|| self.handle.block_on(future))
            }
            Ok(_) => std::thread::scope(|scope| {
                scope
                    .spawn(|| self.handle.block_on(future))
                    .join()
                    .expect("libSQL worker thread panicked")
            }),
            Err(_) => self.handle.block_on(future),
        }
    }

    pub fn block_on_database<F, T, E>(&self, operation: &'static str, future: F) -> Result<T>
    where
        F: Future<Output = std::result::Result<T, E>> + Send,
        T: Send,
        E: Into<anyhow::Error> + Send,
    {
        self.block_on_database_within(operation, self.operation_timeout, future, true)
    }

    /// Rollback and lock release must finish even after the caller has left.
    /// They keep their own deadline and ignore the caller-abandon flag.
    fn block_on_database_cleanup<F, T, E>(&self, operation: &'static str, future: F) -> Result<T>
    where
        F: Future<Output = std::result::Result<T, E>> + Send,
        T: Send,
        E: Into<anyhow::Error> + Send,
    {
        self.block_on_database_within(operation, self.operation_timeout, future, false)
    }

    fn block_on_database_within<F, T, E>(
        &self,
        operation: &'static str,
        timeout: Option<Duration>,
        future: F,
        honor_caller: bool,
    ) -> Result<T>
    where
        F: Future<Output = std::result::Result<T, E>> + Send,
        T: Send,
        E: Into<anyhow::Error> + Send,
    {
        self.block_on_database_with_wait(
            operation,
            timeout.map(DatabaseWait::Timeout),
            future,
            honor_caller,
        )
    }

    fn block_on_transaction_statement<F, T, E>(
        &self,
        operation: &'static str,
        read_deadline: Option<Instant>,
        write_deadline: Option<Instant>,
        future: F,
    ) -> Result<T>
    where
        F: Future<Output = std::result::Result<T, E>> + Send,
        T: Send,
        E: Into<anyhow::Error> + Send,
    {
        let wait = match write_deadline {
            Some(write) => Some(DatabaseWait::Deadline(
                read_deadline.map_or(write, |read| read.min(write)),
            )),
            None => read_deadline
                .map(|read| self.remaining_read_budget(read))
                .or(self.operation_timeout)
                .map(DatabaseWait::Timeout),
        };
        self.block_on_database_with_wait(operation, wait, future, true)
    }

    fn block_on_database_with_wait<F, T, E>(
        &self,
        operation: &'static str,
        wait: Option<DatabaseWait>,
        future: F,
        honor_caller: bool,
    ) -> Result<T>
    where
        F: Future<Output = std::result::Result<T, E>> + Send,
        T: Send,
        E: Into<anyhow::Error> + Send,
    {
        if let Some(probe) = &self.startup_probe {
            probe.record_query();
        }
        jmodguard_runtime::resources::count("db_ops", 1);
        let watch = if honor_caller {
            active_caller_abandon()
        } else {
            None
        };
        self.block_on(async move {
            let (timeout, deadline) = self.operation_timer(operation, wait)?;
            let abandoned = async {
                match watch {
                    Some(watch) => watch.wait().await,
                    None => std::future::pending::<()>().await,
                }
            };
            let remote = wait.is_some();
            tokio::select! {
                biased;
                result = future => {
                    let result = result.map_err(Into::into);
                    if remote {
                        result.context(RemoteOperationFailed { operation, replica_routable: self.replica_routable })
                    } else {
                        result
                    }
                }
                _ = abandoned => Err(database_caller_abandoned(operation)),
                _ = deadline, if remote => Err(self.in_flight_timeout(operation, timeout)),
            }
        })
    }

    fn operation_timer(
        &self,
        operation: &'static str,
        wait: Option<DatabaseWait>,
    ) -> Result<(Duration, impl Future<Output = ()> + use<>)> {
        #[cfg(test)]
        let clock = self.manual_clock.lock().clone();
        #[cfg(test)]
        if let Some(clock) = &clock {
            clock.enter_operation(operation);
        }
        let (timeout, deadline) = match wait {
            Some(DatabaseWait::Timeout(timeout)) if timeout.is_zero() => {
                return Err(database_operation_timed_out(operation, timeout));
            }
            Some(DatabaseWait::Timeout(timeout)) => (timeout, Some(self.snapshot_now() + timeout)),
            Some(DatabaseWait::Deadline(deadline)) => {
                (self.remaining_until(operation, deadline)?, Some(deadline))
            }
            None => (Duration::ZERO, None),
        };
        Ok((timeout, async move {
            if let Some(deadline) = deadline {
                #[cfg(test)]
                if let Some(clock) = clock {
                    clock.wait_until(deadline).await;
                    return;
                }
                tokio::time::sleep_until(deadline).await;
            } else {
                std::future::pending::<()>().await;
            }
        }))
    }

    /// Drive a remote `BEGIN` on this runtime.
    ///
    /// libsql stores the Hrana baton only after the open response is read, and
    /// it sends stream close only when a tokio runtime is current. Cancelling
    /// the open at the caller deadline, or dropping it off this runtime, skips
    /// that close. The server can keep `BEGIN IMMEDIATE` and the writer lock
    /// until its own timeout. On a deadline or caller-abandon, keep the open
    /// here for the short release budget, roll it back if it completes, and
    /// drop whatever remains while this runtime is still current.
    fn complete_or_release_open<F>(
        &self,
        operation: &'static str,
        future: F,
    ) -> Result<libsql::Transaction>
    where
        F: Future<Output = std::result::Result<libsql::Transaction, libsql::Error>> + Send,
    {
        self.complete_or_release_open_within(
            operation,
            self.operation_timeout.map(DatabaseWait::Timeout),
            future,
        )
    }

    fn complete_or_release_open_within<F>(
        &self,
        operation: &'static str,
        wait: Option<DatabaseWait>,
        future: F,
    ) -> Result<libsql::Transaction>
    where
        F: Future<Output = std::result::Result<libsql::Transaction, libsql::Error>> + Send,
    {
        if wait.is_none() {
            return self.block_on(future).map_err(Into::into);
        }
        let watch = active_caller_abandon();
        #[cfg(test)]
        let clock = self.manual_clock.lock().clone();
        #[cfg(test)]
        let open_releases = Arc::clone(&self.open_releases);
        enum Stop {
            Abandoned,
            Deadline,
        }
        self.block_on(async move {
            tokio::pin!(future);
            let abandoned = async {
                match &watch {
                    Some(watch) => watch.wait().await,
                    None => std::future::pending::<()>().await,
                }
            };
            let (timeout, deadline) = self.operation_timer(operation, wait)?;
            let stop = tokio::select! {
                biased;
                result = future.as_mut() => {
                    return result
                        .map_err(anyhow::Error::from)
                        .context(RemoteOperationFailed { operation, replica_routable: self.replica_routable });
                }
                _ = abandoned, if watch.is_some() => Stop::Abandoned,
                _ = deadline => Stop::Deadline,
            };
            #[cfg(test)]
            let manual_deadline = clock
                .as_ref()
                .map(|clock| clock.wait(REMOTE_LOCK_RELEASE_TIMEOUT));
            #[cfg(test)]
            open_releases.fetch_add(1, Ordering::Release);
            #[cfg(test)]
            let opened = {
                let wait = async {
                    if let Some(deadline) = manual_deadline {
                        deadline.await;
                    } else {
                        tokio::time::sleep(REMOTE_LOCK_RELEASE_TIMEOUT).await;
                    }
                };
                tokio::select! {
                    biased;
                    result = future.as_mut() => Some(result),
                    _ = wait => None,
                }
            };
            #[cfg(not(test))]
            let opened = tokio::select! {
                biased;
                result = future.as_mut() => Some(result),
                _ = tokio::time::sleep(REMOTE_LOCK_RELEASE_TIMEOUT) => None,
            };
            if let Some(Ok(tx)) = opened {
                #[cfg(test)]
                let rolled_back = {
                    let manual_deadline = clock
                        .as_ref()
                        .map(|clock| clock.wait(REMOTE_LOCK_RELEASE_TIMEOUT));
                    let wait = async {
                        if let Some(deadline) = manual_deadline {
                            deadline.await;
                        } else {
                            tokio::time::sleep(REMOTE_LOCK_RELEASE_TIMEOUT).await;
                        }
                    };
                    tokio::select! {
                        biased;
                        result = tx.execute_batch("ROLLBACK") => result.is_ok(),
                        _ = wait => false,
                    }
                };
                #[cfg(not(test))]
                let rolled_back = tokio::select! {
                    biased;
                    result = tx.execute_batch("ROLLBACK") => result.is_ok(),
                    _ = tokio::time::sleep(REMOTE_LOCK_RELEASE_TIMEOUT) => false,
                };
                if rolled_back {
                    // The ending statement already closed the stream. Drop off
                    // this runtime so libsql does not spawn a second rollback.
                    self.drop_transaction(tx);
                } else {
                    // Still inside this runtime, so libsql can send close.
                    drop(tx);
                }
            }
            match stop {
                Stop::Abandoned => Err(database_caller_abandoned(operation)),
                Stop::Deadline => Err(self.in_flight_timeout(operation, timeout)),
            }
        })
    }

    pub(crate) fn is_remote(&self) -> bool {
        self.operation_timeout.is_some()
    }

    pub(crate) fn operation_limit(&self) -> Option<Duration> {
        self.operation_timeout
    }

    pub(crate) fn capture_write_deadline(&self) -> CaptureWriteDeadline {
        CaptureWriteDeadline {
            runtime_id: self.runtime_id,
            deadline: self
                .operation_limit()
                .map(|limit| self.snapshot_now() + limit),
        }
    }

    /// Time a local wait against an existing deadline without blaming the primary.
    pub(crate) async fn wait_locally_before<F: Future>(
        &self,
        operation: &'static str,
        deadline: Instant,
        max_wait: Option<Duration>,
        future: F,
    ) -> Result<F::Output> {
        let deadline = max_wait.map_or(deadline, |limit| deadline.min(self.snapshot_now() + limit));
        let (timeout, expired) =
            self.operation_timer(operation, Some(DatabaseWait::Deadline(deadline)))?;
        tokio::select! {
            biased;
            _ = expired => Err(database_operation_timed_out(operation, timeout)),
            result = future => Ok(result),
        }
    }

    fn remaining_read_budget(&self, deadline: Instant) -> Duration {
        let remaining = deadline.saturating_duration_since(self.snapshot_now());
        self.operation_limit()
            .map_or(remaining, |limit| remaining.min(limit))
    }

    pub(crate) fn remaining_until(
        &self,
        operation: &'static str,
        deadline: Instant,
    ) -> Result<Duration> {
        let remaining = deadline.saturating_duration_since(self.snapshot_now());
        if remaining.is_zero() {
            return Err(database_operation_timed_out(operation, remaining));
        }
        Ok(remaining)
    }

    fn in_flight_timeout(&self, operation: &'static str, timeout: Duration) -> anyhow::Error {
        DatabaseOperationTimedOut {
            operation,
            timeout,
            remote_failure: self.is_remote().then_some(RemoteOperationFailed {
                operation,
                replica_routable: self.replica_routable,
            }),
        }
        .into()
    }

    // Lease authority deadlines come from std::time, including when the caller
    // and blocking database worker run on different Tokio runtimes.
    pub(crate) fn lease_clock(&self) -> impl Fn() -> std::time::Instant + Clone + use<> {
        #[cfg(test)]
        let clock = self.manual_clock.lock().clone();
        move || {
            #[cfg(test)]
            if let Some(clock) = &clock {
                return clock.now().into_std();
            }
            std::time::Instant::now()
        }
    }

    pub(crate) fn lease_time_ms(&self) -> i64 {
        #[cfg(test)]
        if let Some(clock) = self.manual_clock.lock().as_ref()
            && let Some(epoch) = clock.unix_epoch_ms
        {
            return epoch + i64::try_from(clock.elapsed().as_millis()).unwrap();
        }
        crate::control::now_ms()
    }

    fn snapshot_now(&self) -> tokio::time::Instant {
        #[cfg(test)]
        if let Some(clock) = self.manual_clock.lock().as_ref() {
            return clock.now();
        }
        tokio::time::Instant::now()
    }

    #[cfg(test)]
    pub(crate) fn same_owner(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self._thread, &other._thread)
    }

    fn drop_transaction(&self, inner: libsql::Transaction) {
        // Suppress libSQL's duplicate, unbounded rollback callback off-runtime,
        // but keep its stream alive until it can be dropped on its owner.
        let stream = self
            .is_remote()
            .then(|| RuntimeOwned::new((*inner).clone(), self));
        drop_transaction_without_runtime(inner);
        drop(stream);
    }

    /// Close a startup connection on this runtime and wait until that drop
    /// returns. libsql sends a stream close only when a tokio runtime is
    /// current; dropping the connection on the plain open thread never sends it.
    pub(crate) fn close_connection(&self, connection: Connection) {
        if self.is_remote() {
            self.block_on(async move {
                drop(connection);
            });
            return;
        }
        if tokio::runtime::Handle::try_current().is_ok() {
            std::thread::scope(|scope| {
                scope
                    .spawn(move || drop(connection))
                    .join()
                    .expect("database connection close panicked")
            });
        } else {
            drop(connection);
        }
    }

    #[cfg(test)]
    pub(crate) fn open_release_count(&self) -> u64 {
        self.open_releases.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(crate) fn install_manual_clock(&self, clock: Option<Arc<ManualClock>>) {
        *self.manual_clock.lock() = clock;
    }
}

/// Virtual deadlines for tests. `tokio::time::pause` only works on a
/// current-thread runtime; database work runs on a multi-thread runtime.
#[cfg(test)]
#[derive(Debug)]
pub(crate) struct ManualClock {
    origin: tokio::time::Instant,
    unix_epoch_ms: Option<i64>,
    now_ms: AtomicU64,
    notify: tokio::sync::Notify,
    advance_at_operation: Mutex<Option<(&'static str, Duration)>>,
}

#[cfg(test)]
impl ManualClock {
    pub(crate) fn new() -> Arc<Self> {
        Self::with_epoch(None)
    }

    pub(crate) fn with_epoch(unix_epoch_ms: Option<i64>) -> Arc<Self> {
        Arc::new(Self {
            origin: tokio::time::Instant::now(),
            unix_epoch_ms,
            now_ms: AtomicU64::new(0),
            notify: tokio::sync::Notify::new(),
            advance_at_operation: Mutex::new(None),
        })
    }

    pub(crate) fn elapsed(&self) -> Duration {
        Duration::from_millis(self.now_ms.load(Ordering::SeqCst))
    }

    pub(crate) fn now(&self) -> Instant {
        self.origin + self.elapsed()
    }

    pub(crate) fn advance(&self, by: Duration) {
        let millis = u64::try_from(by.as_millis()).unwrap_or(u64::MAX);
        self.now_ms.fetch_add(millis, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    pub(crate) fn advance_at_operation(&self, operation: &'static str, by: Duration) {
        *self.advance_at_operation.lock() = Some((operation, by));
    }

    fn enter_operation(&self, operation: &'static str) {
        let mut scheduled = self.advance_at_operation.lock();
        if let Some((name, by)) = *scheduled
            && name == operation
        {
            *scheduled = None;
            self.advance(by);
        }
    }

    // Capture the deadline before polling the operation: its HTTP request can
    // wake the test and advance this clock before the timer is first polled.
    fn wait(&self, timeout: Duration) -> impl Future<Output = ()> + '_ {
        self.wait_until(self.now() + timeout)
    }

    fn wait_until(&self, deadline: Instant) -> impl Future<Output = ()> + '_ {
        let deadline = deadline.saturating_duration_since(self.origin);
        async move {
            loop {
                let notified = self.notify.notified();
                if self.elapsed() >= deadline {
                    return;
                }
                notified.await;
            }
        }
    }
}

/// Set while `Db::with_conn` is still being awaited. Dropping that future
/// signals the watch so the in-flight database call returns and can release
/// its connection and any writer lock. Cleanup rollbacks do not honor it.
pub(crate) struct AbandonWatch {
    state: AtomicU8,
    notify: tokio::sync::Notify,
}

#[derive(Clone, Copy)]
#[repr(u8)]
enum CallerState {
    Waiting,
    Abandoned,
}

thread_local! {
    static CALLER_ABANDON: RefCell<Option<Arc<AbandonWatch>>> = const { RefCell::new(None) };
}

impl AbandonWatch {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            state: AtomicU8::new(CallerState::Waiting as u8),
            notify: tokio::sync::Notify::new(),
        })
    }

    pub(crate) fn signal(&self) {
        self.state
            .store(CallerState::Abandoned as u8, Ordering::Release);
        self.notify.notify_waiters();
    }

    async fn wait(&self) {
        loop {
            let notified = self.notify.notified();
            if self.state.load(Ordering::Acquire) == CallerState::Abandoned as u8 {
                return;
            }
            notified.await;
        }
    }
}

pub(crate) struct CallerAbandonScope {
    previous: Option<Arc<AbandonWatch>>,
}

pub(crate) fn enter_caller_abandon(watch: Arc<AbandonWatch>) -> CallerAbandonScope {
    let previous = CALLER_ABANDON.with(|slot| slot.borrow_mut().replace(watch));
    CallerAbandonScope { previous }
}

impl Drop for CallerAbandonScope {
    fn drop(&mut self) {
        CALLER_ABANDON.with(|slot| *slot.borrow_mut() = self.previous.take());
    }
}

fn active_caller_abandon() -> Option<Arc<AbandonWatch>> {
    CALLER_ABANDON.with(|slot| slot.borrow().clone())
}

// A delayed renewal or backward clock must not undo a later expiry. Keep a
// matching no-op successful, but fence it to the term captured by the caller.
pub(crate) const ACTIVE_BOT_LEASE_CAS: &str = "UPDATE meta SET value=?2 || max(CAST(substr(value,34) AS INTEGER), CAST(substr(?1,34) AS INTEGER)) WHERE key='active_bot_lease' AND substr(value,1,33)=?2 AND CAST(substr(value,34) AS INTEGER) > ?3 AND (SELECT value FROM meta WHERE key='active_bot_generation')=?4 AND COALESCE((SELECT value FROM meta WHERE key='restore_fence'),'0')!='1'";
pub(crate) const LAUNCHER_FENCE_CAS: &str = "UPDATE meta SET value=?1 WHERE key='launcher_lease' AND (substr(value,1,33)=?2 OR CAST(substr(value,34) AS INTEGER) <= ?3) AND COALESCE((SELECT value FROM meta WHERE key='restore_fence'),'0')!='1'";

/// libSQL stream destructors use the ambient Tokio handle to send Close.
/// Keep that cleanup on the same runtime as the calls, including idle pool,
/// lease and prepared-statement disposal from temporary caller runtimes.
struct RuntimeOwned<T> {
    value: Option<T>,
    handle: tokio::runtime::Handle,
}

impl<T> RuntimeOwned<T> {
    fn new(value: T, runtime: &DbRuntime) -> Self {
        Self {
            value: Some(value),
            handle: runtime.handle.clone(),
        }
    }
}

impl<T> std::ops::Deref for RuntimeOwned<T> {
    type Target = T;

    fn deref(&self) -> &T {
        self.value.as_ref().expect("runtime-owned value")
    }
}

impl<T> Drop for RuntimeOwned<T> {
    fn drop(&mut self) {
        let _owner = self.handle.enter();
        drop(self.value.take());
    }
}

#[derive(Clone, Copy)]
#[repr(u8)]
enum ConnectionHealth {
    Healthy,
    Tainted,
}

struct SharedConnectionHealth(AtomicU8);

impl SharedConnectionHealth {
    fn new() -> Self {
        Self(AtomicU8::new(ConnectionHealth::Healthy as u8))
    }

    fn taint(&self) {
        self.0
            .store(ConnectionHealth::Tainted as u8, Ordering::Release);
    }

    fn is_tainted(&self) -> bool {
        self.0.load(Ordering::Acquire) == ConnectionHealth::Tainted as u8
    }
}

pub struct Connection {
    inner: RuntimeOwned<libsql::Connection>,
    database: Arc<libsql::Database>,
    runtime: DbRuntime,
    health: Arc<SharedConnectionHealth>,
    config_version: Arc<std::sync::atomic::AtomicU64>,
    capacity_limits: CapacityLimits,
    read_only: bool,
    pub(crate) local_file: bool,
    /// Copied from the pool at checkout. `None` leaves commits unchanged.
    expected_lease_owner: Option<String>,
    /// Guild-store writer generation snapshotted at checkout. `None` skips the epoch check.
    expected_writer_generation: Option<i64>,
    /// Bot-launcher fence. Independent of the application writer lease.
    expected_launcher: Option<String>,
    /// Guild pools probe the core lease at commit. `None` leaves commits unchanged.
    commit_lease_probe: Option<CommitLeaseProbe>,
    schema_verification: Arc<Mutex<Option<SchemaVerification>>>,
    /// Copied from the pool at checkout. Guild-store primary work is counted
    /// apart from the core database's.
    guild_store: bool,
}

/// Bot Resources families for primary-routed work. Labels are code locations
/// and latency buckets only, never SQL text or identifiers.
const PRIMARY_STATEMENTS: &str = "db_primary_statements";
const GUILD_PRIMARY_STATEMENTS: &str = "db_guild_primary_statements";
const PRIMARY_PATHS: &str = "db_primary_paths";
const PRIMARY_BEGIN_MS: &str = "db_primary_begin_ms";
const PRIMARY_BEGIN_TIMEOUTS: &str = "db_primary_begin_timeouts";
const PRIMARY_BEGIN_BUCKETS: [(u128, &str); 5] = [
    (10, "<=10ms"),
    (50, "<=50ms"),
    (250, "<=250ms"),
    (1000, "<=1s"),
    (5000, "<=5s"),
];

/// Counts statements a primary-routed transaction sends, under the code
/// location that opened it. `BEGIN` and the closing `COMMIT`/`ROLLBACK` are
/// counted when it opens; every statement it drives counts once.
#[derive(Clone)]
struct PrimaryTally {
    label: Arc<str>,
    total: &'static str,
    probe: Option<Arc<StartupProbe>>,
}

impl PrimaryTally {
    fn new(location: &std::panic::Location<'_>, guild_store: bool, runtime: &DbRuntime) -> Self {
        Self {
            label: primary_path_label(location, guild_store).into(),
            total: if guild_store {
                GUILD_PRIMARY_STATEMENTS
            } else {
                PRIMARY_STATEMENTS
            },
            probe: runtime.startup_probe.clone(),
        }
    }

    fn count(&self, statements: u64) {
        jmodguard_runtime::resources::count(self.total, statements);
        jmodguard_runtime::resources::count_labelled(PRIMARY_PATHS, &self.label, statements);
        if let Some(probe) = &self.probe {
            probe.record_primary(&self.label, statements);
        }
    }
}

/// `src/db/moderation.rs` line 12 becomes `db/moderation:12`; a workspace
/// member's `crates/bot/src/x.rs` becomes `bot/x`. Guild stores add `guild `.
fn primary_path_label(location: &std::panic::Location<'_>, guild_store: bool) -> String {
    let file = location.file();
    let file = file.strip_suffix(".rs").unwrap_or(file);
    let path = match file.rsplit_once("crates/") {
        Some((_, member)) => member.replacen("/src/", "/", 1),
        None => file
            .rsplit_once("src/")
            .map_or(file, |(_, path)| path)
            .to_owned(),
    };
    let scope = if guild_store { "guild " } else { "" };
    format!("{scope}{path}:{}", location.line())
}

fn primary_begin_bucket(elapsed: Duration) -> &'static str {
    let ms = elapsed.as_millis();
    PRIMARY_BEGIN_BUCKETS
        .iter()
        .find(|(bound, _)| ms <= *bound)
        .map_or(">5s", |(_, label)| label)
}

/// The active-bot lease row is not this instance, or it has expired.
#[derive(Debug)]
pub struct ActiveBotLeaseRejected;

/// Re-read of `meta.active_bot_lease`. Missing, foreign, and expired rows fail.
pub(crate) fn reject_active_bot_lease(
    value: Option<&str>,
    expected: &str,
    now_ms: impl FnOnce() -> i64,
) -> Result<()> {
    let Some(value) = value else {
        return Err(ActiveBotLeaseRejected.into());
    };
    let mut parts = value.split_whitespace();
    let owner = parts.next().unwrap_or("");
    let expires = parts
        .next()
        .and_then(|text| text.parse::<i64>().ok())
        .unwrap_or(0);
    let now_ms = now_ms();
    if owner != expected || expires <= now_ms {
        return Err(ActiveBotLeaseRejected.into());
    }
    Ok(())
}

/// Guild commits pass the remainder of `COMMIT`. The probe checks the core
/// lease under a short writer lock, then runs this continuation after that
/// lock is released.
pub(crate) type CommitLeaseProbe =
    std::sync::Arc<dyn Fn(&mut dyn FnMut() -> Result<()>) -> Result<()> + Send + Sync>;

impl std::fmt::Display for ActiveBotLeaseRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("active bot lease is not held")
    }
}

impl std::error::Error for ActiveBotLeaseRejected {}

#[derive(Clone, Copy)]
struct CapacityLimits {
    growth: u64,
    reclaim: u64,
}

#[cfg(test)]
thread_local! {
    static TEST_DEFAULT_CAPACITY_LIMITS: std::cell::Cell<Option<CapacityLimits>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
pub(crate) fn with_test_default_capacity_limits<T>(
    growth: u64,
    reclaim: u64,
    f: impl FnOnce() -> T,
) -> T {
    assert!(growth > 0 && growth < reclaim);
    struct Reset(Option<CapacityLimits>);
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_DEFAULT_CAPACITY_LIMITS.with(|slot| slot.set(self.0));
        }
    }
    let previous = TEST_DEFAULT_CAPACITY_LIMITS
        .with(|slot| slot.replace(Some(CapacityLimits { growth, reclaim })));
    let _reset = Reset(previous);
    f()
}

impl Default for CapacityLimits {
    fn default() -> Self {
        #[cfg(test)]
        if let Some(limits) = TEST_DEFAULT_CAPACITY_LIMITS.with(|slot| slot.get()) {
            return limits;
        }
        Self {
            growth: crate::capacity::GROWTH_STOP_BYTES,
            reclaim: crate::capacity::RECLAIM_STOP_BYTES,
        }
    }
}

pub trait SqlExecutor {
    fn execute(&self, sql: &str, params: impl IntoParams + Send) -> Result<usize>;

    /// Execute exactly one caller-audited mutation with a conservative bound
    /// on physical page growth, measured in the same primary transaction.
    fn execute_bounded(
        &self,
        sql: &str,
        params: impl IntoParams + Send,
        max_growth_bytes: u64,
    ) -> Result<usize>;
    fn execute_reclaim_bounded(
        &self,
        sql: &str,
        params: impl IntoParams + Send,
        max_growth_bytes: u64,
    ) -> Result<usize>;

    fn query_row_bounded<T, P, F>(
        &self,
        sql: &str,
        params: P,
        max_growth_bytes: u64,
        map: F,
    ) -> Result<T>
    where
        T: Send,
        P: IntoParams + Send,
        F: FnOnce(&Row) -> Result<T> + Send;

    fn reserve_growth(&self, max_growth_bytes: u64) -> Result<()>;

    /// Admit the growth bound of a caller-audited mutation that the caller
    /// does not send because it selects no rows. In a transaction, checks and
    /// admission match [`Self::execute_bounded`] and nothing reaches the
    /// database. A bare connection refuses, as [`Self::reserve_growth`] does:
    /// a reservation outside a transaction would not outlive the call. An
    /// executor that cannot reserve keeps this refusing default.
    fn reserve_unsent(&self, _sql: &str, _max_growth_bytes: u64) -> Result<()> {
        anyhow::bail!("reservation requires an immediate transaction")
    }
    fn is_write_transaction(&self) -> bool;
    fn capacity_page_size(&self) -> Result<u64>;

    fn query_row<T, P, F>(&self, sql: &str, params: P, map: F) -> Result<T>
    where
        T: Send,
        P: IntoParams + Send,
        F: FnOnce(&Row) -> Result<T> + Send;

    fn prepare(&self, sql: &str) -> Result<Statement>;

    fn record_config_version(&self, version: u64);

    /// Shared identity memo for this executor's connection.
    ///
    /// The memo type is available through the public database facade:
    ///
    /// ```
    /// use jmodguard::db::{SchemaVerification, SqlExecutor};
    /// use parking_lot::Mutex;
    /// use std::sync::Arc;
    ///
    /// fn verification_slot(executor: &impl SqlExecutor) -> Arc<Mutex<Option<SchemaVerification>>> {
    ///     executor.schema_verification_slot()
    /// }
    /// ```
    fn schema_verification_slot(&self) -> Arc<Mutex<Option<SchemaVerification>>>;
}

/// Read-only query interface for database connections and snapshot transactions.
///
/// Implemented for [`Connection`], [`Transaction`], and read-only transaction
/// views such as guild-store snapshot transactions so shared read helpers and
/// read closures cannot execute or commit mutations at compile time.
pub(crate) trait SqlRead {
    fn is_write_transaction(&self) -> bool;

    fn query_row<T, P, F>(&self, sql: &str, params: P, map: F) -> Result<T>
    where
        T: Send,
        P: IntoParams + Send,
        F: FnOnce(&Row) -> Result<T> + Send;

    fn prepare(&self, sql: &str) -> Result<Statement>;

    fn schema_verification_slot(&self) -> Arc<Mutex<Option<SchemaVerification>>>;
}

impl SqlRead for Connection {
    fn is_write_transaction(&self) -> bool {
        SqlExecutor::is_write_transaction(self)
    }

    fn query_row<T, P, F>(&self, sql: &str, params: P, map: F) -> Result<T>
    where
        T: Send,
        P: IntoParams + Send,
        F: FnOnce(&Row) -> Result<T> + Send,
    {
        SqlExecutor::query_row(self, sql, params, map)
    }

    fn prepare(&self, sql: &str) -> Result<Statement> {
        SqlExecutor::prepare(self, sql)
    }

    fn schema_verification_slot(&self) -> Arc<Mutex<Option<SchemaVerification>>> {
        SqlExecutor::schema_verification_slot(self)
    }
}

impl SqlRead for Transaction {
    fn is_write_transaction(&self) -> bool {
        SqlExecutor::is_write_transaction(self)
    }

    fn query_row<T, P, F>(&self, sql: &str, params: P, map: F) -> Result<T>
    where
        T: Send,
        P: IntoParams + Send,
        F: FnOnce(&Row) -> Result<T> + Send,
    {
        SqlExecutor::query_row(self, sql, params, map)
    }

    fn prepare(&self, sql: &str) -> Result<Statement> {
        SqlExecutor::prepare(self, sql)
    }

    fn schema_verification_slot(&self) -> Arc<Mutex<Option<SchemaVerification>>> {
        SqlExecutor::schema_verification_slot(self)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SqlKind {
    Read,
    Mutation,
    Schema,
    Other,
}

/// The SQLite grammar, rather than a prefix check, rejects comments, writable
/// CTEs, RETURNING and multiple statements at the unbounded read entrypoints.
fn sql_kind(sql: &str) -> Result<SqlKind> {
    let mut parser = Parser::new(sql.as_bytes());
    let Some(command) = parser
        .next()
        .map_err(|_| anyhow::anyhow!("invalid SQL statement"))?
    else {
        anyhow::bail!("empty SQL statement");
    };
    anyhow::ensure!(
        parser
            .next()
            .map_err(|_| anyhow::anyhow!("invalid SQL statement"))?
            .is_none(),
        "multiple SQL statements require an explicit batch budget"
    );
    Ok(match command {
        // SQLite may execute PRAGMA side effects while preparing EXPLAIN, so
        // explain only the ordinary statements whose preparation is inert.
        Cmd::Explain(
            Stmt::Select(_) | Stmt::Insert { .. } | Stmt::Update { .. } | Stmt::Delete { .. },
        )
        | Cmd::ExplainQueryPlan(
            Stmt::Select(_) | Stmt::Insert { .. } | Stmt::Update { .. } | Stmt::Delete { .. },
        ) => SqlKind::Read,
        Cmd::Stmt(Stmt::Select(_)) => SqlKind::Read,
        Cmd::Stmt(Stmt::Pragma(name, body))
            if name.db_name.is_none()
                && matches!(
                    (&name.name.0.to_ascii_lowercase()[..], &body),
                    (
                        "page_count"
                            | "page_size"
                            | "freelist_count"
                            | "user_version"
                            | "query_only"
                            | "foreign_keys"
                            | "cache_size",
                        None,
                    ) | (
                        "table_info" | "index_info" | "index_list",
                        Some(PragmaBody::Call(_))
                    )
                ) =>
        {
            SqlKind::Read
        }
        Cmd::Stmt(Stmt::Insert { .. } | Stmt::Update { .. } | Stmt::Delete { .. }) => {
            SqlKind::Mutation
        }
        Cmd::Stmt(
            Stmt::CreateTable { .. }
            | Stmt::CreateIndex { .. }
            | Stmt::CreateTrigger { .. }
            | Stmt::CreateView { .. }
            | Stmt::AlterTable(..)
            | Stmt::DropTable { .. }
            | Stmt::DropIndex { .. }
            | Stmt::DropTrigger { .. }
            | Stmt::DropView { .. },
        ) => SqlKind::Schema,
        _ => SqlKind::Other,
    })
}

const SQL_CACHE_MAX_BYTES: usize = 4096;
const SQL_KIND_CACHE_CAPACITY: usize = 512;
const RECLAIM_SQL_CACHE_CAPACITY: usize = 128;

struct SqlKindCache {
    entries: std::collections::HashMap<Box<str>, SqlKind>,
    order: std::collections::VecDeque<Box<str>>,
}

impl SqlKindCache {
    fn new() -> Self {
        Self {
            entries: std::collections::HashMap::with_capacity(SQL_KIND_CACHE_CAPACITY),
            order: std::collections::VecDeque::with_capacity(SQL_KIND_CACHE_CAPACITY),
        }
    }

    fn get(&self, sql: &str) -> Option<SqlKind> {
        self.entries.get(sql).copied()
    }

    fn insert(&mut self, sql: &str, kind: SqlKind) {
        if self.entries.contains_key(sql) {
            return;
        }
        while self.entries.len() >= SQL_KIND_CACHE_CAPACITY {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.entries.remove(oldest.as_ref());
        }
        let key: Box<str> = sql.into();
        self.order.push_back(key.clone());
        self.entries.insert(key, kind);
    }
}

struct ReclaimSqlCache {
    entries: std::collections::HashSet<Box<str>>,
    order: std::collections::VecDeque<Box<str>>,
}

impl ReclaimSqlCache {
    fn new() -> Self {
        Self {
            entries: std::collections::HashSet::with_capacity(RECLAIM_SQL_CACHE_CAPACITY),
            order: std::collections::VecDeque::with_capacity(RECLAIM_SQL_CACHE_CAPACITY),
        }
    }

    fn contains(&self, sql: &str) -> bool {
        self.entries.contains(sql)
    }

    fn insert(&mut self, sql: &str) {
        if self.entries.contains(sql) {
            return;
        }
        while self.entries.len() >= RECLAIM_SQL_CACHE_CAPACITY {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.entries.remove(oldest.as_ref());
        }
        let key: Box<str> = sql.into();
        self.order.push_back(key.clone());
        self.entries.insert(key);
    }
}

static SQL_KIND_CACHE: std::sync::LazyLock<parking_lot::RwLock<SqlKindCache>> =
    std::sync::LazyLock::new(|| parking_lot::RwLock::new(SqlKindCache::new()));

static RECLAIM_SQL_CACHE: std::sync::LazyLock<parking_lot::RwLock<ReclaimSqlCache>> =
    std::sync::LazyLock::new(|| parking_lot::RwLock::new(ReclaimSqlCache::new()));

/// Cached wrapper around [`sql_kind`]. Cache keys compare the complete SQL byte
/// string and only store successful parser verdicts; oversized SQL (`> 4096`
/// bytes) bypasses caching and is still validated directly via [`sql_kind`],
/// while invalid or multi-statement inputs fail closed without entering the cache.
fn cached_sql_kind(sql: &str) -> Result<SqlKind> {
    if sql.len() > SQL_CACHE_MAX_BYTES {
        return sql_kind(sql);
    }
    if let Some(kind) = SQL_KIND_CACHE.read().get(sql) {
        return Ok(kind);
    }
    let kind = sql_kind(sql)?;
    SQL_KIND_CACHE.write().insert(sql, kind);
    Ok(kind)
}

fn require_read_sql(sql: &str) -> Result<()> {
    anyhow::ensure!(
        cached_sql_kind(sql)? == SqlKind::Read,
        "unbounded SQL mutation refused"
    );
    Ok(())
}

fn require_mutation_sql(sql: &str) -> Result<()> {
    anyhow::ensure!(
        cached_sql_kind(sql)? == SqlKind::Mutation,
        "bounded SQL must be one data mutation"
    );
    Ok(())
}

fn require_reclaim_sql(sql: &str) -> Result<()> {
    if sql.len() <= SQL_CACHE_MAX_BYTES && RECLAIM_SQL_CACHE.read().contains(sql) {
        return Ok(());
    }
    parse_reclaim_sql(sql)?;
    if sql.len() <= SQL_CACHE_MAX_BYTES {
        RECLAIM_SQL_CACHE.write().insert(sql);
    }
    Ok(())
}

fn parse_reclaim_sql(sql: &str) -> Result<()> {
    let mut parser = Parser::new(sql.as_bytes());
    let command = parser
        .next()
        .map_err(|_| anyhow::anyhow!("invalid SQL statement"))?;
    anyhow::ensure!(
        parser
            .next()
            .map_err(|_| anyhow::anyhow!("invalid SQL statement"))?
            .is_none(),
        "multiple SQL statements refused"
    );
    let Some(Cmd::Stmt(Stmt::Delete { tbl_name, .. })) = command else {
        anyhow::bail!("reclaim path accepts DELETE only");
    };
    anyhow::ensure!(
        tbl_name.db_name.is_none()
            && matches!(
                tbl_name.name.0.as_str(),
                "guild_message_snapshots"
                    | "guild_cases"
                    | "guild_log_channels"
                    | "guild_settings"
                    | "guild_erasure_jobs"
                    | "guild_store_placements"
                    | "guild_bindings"
                    | "rules"
                    | "commands"
                    | "templates"
                    | "badwords"
                    | "log_channels"
                    | "system_log_destinations"
                    | "bot_actions"
                    | "nickname_reconcile"
                    | "warns"
                    | "meta"
                    | "events"
                    | "bans"
                    | "guild_enrollments"
                    | "guild_store_catalog"
                    | "log_filters"
                    | "known_bad_images"
                    | "known_spam"
                    | "analytics_member_daily"
                    | "gateway_ban_deliveries"
                    | "cleanup_delete_journal"
                    | "guild_case_evidence"
                    | "guild_case_history"
                    | "guild_case_sources"
                    | "guild_bunny_evidence"
                    | "guild_tenant_settings"
                    | "guild_server_names"
                    | "guild_memberships"
                    | "guild_member_feature"
                    | "guild_member_seed"
                    | "guild_member_sync"
                    | "guild_member_directory"
                    | "guild_member_pending_bans"
                    | "guild_member_pending_rejoin_notes"
                    | "guild_member_stays"
                    | "guild_member_state_observations"
                    | "guild_member_target_checks"
                    | "guild_member_audit_recovery"
                    | "guild_member_case_index"
                    | "guild_member_unresolved_audits"
                    | "guild_deletion_requests"
                    | "guild_erasure_grants"
                    | "webui_managed_assets"
                    | "component_updates"
                    | "mutation_receipts"
                    | "resource_rollups"
            ),
        "reclaim table is not approved"
    );
    Ok(())
}

fn batch_kind(sql: &str) -> Result<bool> {
    let mut parser = Parser::new(sql.as_bytes());
    let mut saw_write = false;
    let mut saw_statement = false;
    while let Some(command) = parser
        .next()
        .map_err(|_| anyhow::anyhow!("invalid SQL batch"))?
    {
        saw_statement = true;
        match command {
            Cmd::Stmt(Stmt::Select(_)) => {}
            Cmd::Stmt(Stmt::Pragma(name, Some(PragmaBody::Equals(_))))
                if name.db_name.is_none() && name.name.0.eq_ignore_ascii_case("user_version") =>
            {
                saw_write = true
            }
            Cmd::Stmt(
                Stmt::Insert { .. }
                | Stmt::Update { .. }
                | Stmt::Delete { .. }
                | Stmt::CreateTable { .. }
                | Stmt::CreateIndex { .. }
                | Stmt::CreateTrigger { .. }
                | Stmt::CreateView { .. }
                | Stmt::AlterTable(..)
                | Stmt::DropTable { .. }
                | Stmt::DropIndex { .. }
                | Stmt::DropTrigger { .. }
                | Stmt::DropView { .. },
            ) => saw_write = true,
            _ => anyhow::bail!("unsupported SQL batch statement"),
        }
    }
    anyhow::ensure!(saw_statement, "empty SQL batch");
    Ok(saw_write)
}

fn require_connection_setup_batch(sql: &str) -> Result<()> {
    let mut parser = Parser::new(sql.as_bytes());
    let mut seen = false;
    while let Some(command) = parser
        .next()
        .map_err(|_| anyhow::anyhow!("invalid connection setup SQL"))?
    {
        seen = true;
        let allowed = match command {
            Cmd::Stmt(Stmt::Pragma(name, Some(PragmaBody::Equals(_))))
                if name.db_name.is_none() =>
            {
                matches!(
                    name.name.0.to_ascii_lowercase().as_str(),
                    "busy_timeout"
                        | "journal_mode"
                        | "synchronous"
                        | "foreign_keys"
                        | "recursive_triggers"
                        | "query_only"
                        | "cache_size"
                )
            }
            Cmd::Stmt(Stmt::Begin(..) | Stmt::Commit(..) | Stmt::Rollback { .. }) => true,
            _ => false,
        };
        anyhow::ensure!(allowed, "unbounded SQL batch mutation refused");
    }
    anyhow::ensure!(seen, "empty SQL batch");
    Ok(())
}

impl Connection {
    /// Run a one-shot fixture callback inside SQLite as it authorizes a transaction.
    #[cfg(feature = "test-support")]
    pub fn on_next_transaction_for_test(&self, hook: impl FnOnce() + Send + 'static) -> Result<()> {
        let hook = parking_lot::Mutex::new(Some(hook));
        self.inner.authorizer(Some(Arc::new(move |ctx| {
            if matches!(ctx.action, libsql::AuthAction::Transaction { .. })
                && let Some(hook) = hook.lock().take()
            {
                hook();
            }
            libsql::Authorization::Allow
        })))?;
        Ok(())
    }

    pub(crate) fn capacity_growth_limit(&self) -> u64 {
        self.capacity_limits.growth
    }
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let runtime = DbRuntime::new()?;
        let path = path.as_ref().to_path_buf();
        let database = runtime.block_on(libsql::Builder::new_local(path).build())?;
        let database = Arc::new(database);
        let inner = database.connect()?;
        Ok(Self {
            inner: RuntimeOwned::new(inner, &runtime),
            database,
            runtime,
            health: Arc::new(SharedConnectionHealth::new()),
            config_version: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            capacity_limits: CapacityLimits::default(),
            read_only: false,
            local_file: true,
            expected_lease_owner: None,
            expected_writer_generation: None,
            expected_launcher: None,
            commit_lease_probe: None,
            schema_verification: Arc::new(Mutex::new(None)),
            guild_store: false,
        })
    }

    pub fn from_database(database: Arc<libsql::Database>, runtime: DbRuntime) -> Result<Self> {
        let inner = runtime.block_on(async { database.connect() })?;
        #[cfg(test)]
        if let Some(probe) = &runtime.startup_probe {
            probe.connection_opens.fetch_add(1, Ordering::Relaxed);
        }
        Ok(Self {
            inner: RuntimeOwned::new(inner, &runtime),
            database,
            runtime,
            health: Arc::new(SharedConnectionHealth::new()),
            config_version: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            capacity_limits: CapacityLimits::default(),
            read_only: false,
            // The public constructor accepts an opaque libSQL database.
            local_file: false,
            expected_lease_owner: None,
            expected_writer_generation: None,
            expected_launcher: None,
            commit_lease_probe: None,
            schema_verification: Arc::new(Mutex::new(None)),
            guild_store: false,
        })
    }

    /// Enter only from a pooled blocking worker, for the duration of a local
    /// store read. The synchronous SQL facade can then use that same worker.
    pub(crate) fn enter_local_read_worker(&self) -> Option<tokio::runtime::EnterGuard<'_>> {
        (self.local_file
            && tokio::runtime::Handle::current().runtime_flavor()
                == tokio::runtime::RuntimeFlavor::CurrentThread)
            .then(|| self.runtime.handle.enter())
    }

    pub(crate) fn set_expected_lease_owner(&mut self, owner: Option<String>) {
        self.expected_lease_owner = owner;
    }

    pub(crate) fn set_expected_writer_generation(&mut self, generation: Option<i64>) {
        self.expected_writer_generation = generation;
    }

    pub(crate) fn expected_writer_generation(&self) -> Option<i64> {
        self.expected_writer_generation
    }

    pub(crate) fn set_expected_launcher(&mut self, instance: Option<String>) {
        self.expected_launcher = instance;
    }

    pub(crate) fn set_commit_lease_probe(&mut self, probe: Option<CommitLeaseProbe>) {
        self.commit_lease_probe = probe;
    }

    pub(crate) fn set_guild_store(&mut self, guild_store: bool) {
        self.guild_store = guild_store;
    }

    pub(crate) fn set_read_only(&mut self, read_only: bool) {
        self.read_only = read_only;
    }

    #[cfg(test)]
    pub(crate) fn runtime_same_owner(&self, other: &DbRuntime) -> bool {
        self.runtime.same_owner(other)
    }

    fn refuse_writer_lock(&self) -> Result<()> {
        anyhow::ensure!(
            !self.read_only,
            "read-only connection cannot start a write transaction"
        );
        Ok(())
    }

    /// Start a pooled remote operation without the previous operation's
    /// autocommit cursor baton. The server may expire it while the lease is
    /// idle. libSQL reset clears local stream state without sending SQL or
    /// replaying a failed request; explicit transactions use separate streams.
    ///
    /// Checkout calls this on every remote operation. The guild-store identity
    /// memo stays. A later check still reads schema_version, user_version, and
    /// the store_identity row, and a new connection starts without a memo.
    pub(crate) fn reset_remote_stream(&self) -> Result<()> {
        self.runtime
            .block_on_database("reset pooled stream", async {
                self.inner.reset().await;
                Ok::<_, anyhow::Error>(())
            })
    }

    pub fn execute_batch(&self, sql: &str) -> Result<()> {
        require_connection_setup_batch(sql)?;
        self.runtime
            .block_on_database("execute_batch", self.inner.execute_batch(sql))?;
        Ok(())
    }

    /// Checked schema/bootstrap batch. Startup verifies identity and retries
    /// ambiguous remote results separately because the receipt table may not
    /// exist until this batch has completed.
    #[track_caller]
    pub fn execute_batch_bounded(&self, sql: &str, max_growth_bytes: u64) -> Result<()> {
        anyhow::ensure!(
            self.inner.is_autocommit(),
            "bounded batch needs its own transaction"
        );
        let tx = self.transaction_primary_write()?;
        tx.execute_batch_bounded(sql, max_growth_bytes)?;
        tx.commit()
    }

    #[track_caller]
    pub fn transaction(&self) -> Result<Transaction> {
        self.transaction_immediate()
    }

    /// Remote reads and snapshots. Local files and write transactions pass
    /// `None` and keep the connection deadline.
    fn interactive_read_budget(&self) -> Option<Duration> {
        self.runtime
            .operation_limit()
            .map(|limit| INTERACTIVE_READ_BUDGET.min(limit))
    }

    /// Starts a write transaction at the primary immediately. Remote libSQL
    /// can reject a deferred transaction when it must upgrade from a replica
    /// read to a primary write while another writer is active.
    ///
    /// Every behavior except `READONLY` is routed to the primary; those count
    /// their statements under the caller's code location, and core opens also
    /// record a coarse `BEGIN` latency bucket or a timeout.
    #[track_caller]
    fn open_remote_transaction(
        &self,
        operation: &'static str,
        behavior: libsql::TransactionBehavior,
        read_budget: Option<Duration>,
        write_deadline: Option<Instant>,
    ) -> Result<(
        libsql::Transaction,
        Option<tokio::time::Instant>,
        Option<PrimaryTally>,
    )> {
        let caller = std::panic::Location::caller();
        let immediate = matches!(behavior, libsql::TransactionBehavior::Immediate);
        let primary = !matches!(behavior, libsql::TransactionBehavior::ReadOnly);
        let runtime = if primary {
            self.runtime.clone()
        } else {
            self.runtime.for_replica_read()
        };
        let started = tokio::time::Instant::now();
        let read_deadline = read_budget.map(|budget| {
            let deadline = runtime.snapshot_now() + budget;
            write_deadline.map_or(deadline, |write| write.min(deadline))
        });
        let open = self.inner.transaction_with_behavior(behavior);
        let wait = match write_deadline {
            Some(write) => Some(DatabaseWait::Deadline(read_deadline.unwrap_or(write))),
            None => read_budget.map(DatabaseWait::Timeout),
        };
        let wait = wait.or(runtime.operation_timeout.map(DatabaseWait::Timeout));
        let opened = runtime.complete_or_release_open_within(operation, wait, open);
        if primary && !self.guild_store {
            match &opened {
                Ok(_) => jmodguard_runtime::resources::count_labelled(
                    PRIMARY_BEGIN_MS,
                    primary_begin_bucket(started.elapsed()),
                    1,
                ),
                Err(error)
                    if error
                        .downcast_ref::<DatabaseOperationTimedOut>()
                        .is_some_and(|timeout| timeout.remote_failure.is_some())
                        || error.is::<DatabaseCallerAbandoned>() =>
                {
                    jmodguard_runtime::resources::count(PRIMARY_BEGIN_TIMEOUTS, 1);
                }
                Err(_) => {}
            }
        }
        let inner = opened?;
        let tally = primary.then(|| PrimaryTally::new(caller, self.guild_store, &self.runtime));
        if let Some(tally) = &tally {
            tally.count(2);
        }
        if let Some(probe) = &self.runtime.startup_probe {
            probe.transactions.fetch_add(1, Ordering::Relaxed);
            if immediate {
                probe.record_immediate();
            }
        }
        jmodguard_runtime::resources::count(if immediate { "db_writes" } else { "db_reads" }, 1);
        Ok((inner, read_deadline, tally))
    }

    #[track_caller]
    pub fn transaction_immediate(&self) -> Result<Transaction> {
        self.transaction_immediate_before(None)
    }

    /// Starts and prepares an immediate write under an already captured deadline.
    #[track_caller]
    pub(crate) fn transaction_immediate_before(
        &self,
        write_deadline: Option<Instant>,
    ) -> Result<Transaction> {
        self.refuse_writer_lock()?;
        let (inner, _, tally) = self.open_remote_transaction(
            "begin immediate transaction",
            libsql::TransactionBehavior::Immediate,
            None,
            write_deadline,
        )?;
        let mut transaction = self.wrap_transaction(inner, WriteState::Unprepared, None, tally);
        transaction.write_deadline = write_deadline;
        transaction.ensure_mutation_receipt()?;
        Ok(transaction)
    }

    /// Fresh primary snapshot that does not reserve the writer lock.
    ///
    /// `BEGIN DEFERRED` is not classified read-only, so remote libSQL routes it
    /// to the primary and the snapshot sees committed primary writes. SQLite
    /// takes a shared lock for the reads and does not take the reserved lock
    /// until a statement writes. The bot can therefore start a write while this
    /// snapshot is open, and a held writer does not make the snapshot wait.
    /// `BEGIN READONLY` is not used here: remote libSQL may serve it from a
    /// replica. The snapshot cannot be upgraded into a write.
    #[track_caller]
    pub fn transaction_primary_snapshot(&self) -> Result<Transaction> {
        self.transaction_primary_snapshot_before(None)
    }

    /// Starts a primary snapshot with its read budget capped by a write deadline.
    #[track_caller]
    pub(crate) fn transaction_primary_snapshot_before(
        &self,
        write_deadline: Option<Instant>,
    ) -> Result<Transaction> {
        let (inner, deadline, tally) = self.open_remote_transaction(
            BEGIN_PRIMARY_SNAPSHOT,
            libsql::TransactionBehavior::Deferred,
            self.interactive_read_budget(),
            write_deadline,
        )?;
        let mut transaction = self.wrap_transaction(inner, WriteState::Snapshot, deadline, tally);
        transaction.write_deadline = write_deadline;
        Ok(transaction)
    }

    #[track_caller]
    fn transaction_capture_with_deadline(
        &self,
        write_deadline: Option<Instant>,
        immediate: bool,
    ) -> Result<Transaction> {
        self.refuse_writer_lock()?;
        let (operation, behavior, read_budget) = if immediate {
            (
                "begin primary write transaction",
                libsql::TransactionBehavior::Immediate,
                None,
            )
        } else {
            (
                "begin capture transaction",
                libsql::TransactionBehavior::Deferred,
                self.interactive_read_budget(),
            )
        };
        let (inner, read_deadline, tally) =
            self.open_remote_transaction(operation, behavior, read_budget, write_deadline)?;
        let mut tx = self.wrap_transaction(inner, WriteState::Unprepared, read_deadline, tally);
        tx.write_deadline = write_deadline;
        Ok(tx)
    }

    /// Replica-scalable read. `BEGIN READONLY` does not take the writer lock.
    /// Remote libSQL may serve it from a replica, so callers that need a fresh
    /// primary snapshot use [`Self::transaction_primary_snapshot`].
    pub fn transaction_consistent_read(&self) -> Result<Transaction> {
        let (inner, deadline, tally) = self.open_remote_transaction(
            "begin consistent read",
            libsql::TransactionBehavior::ReadOnly,
            self.interactive_read_budget(),
            None,
        )?;
        Ok(self.wrap_transaction(inner, WriteState::Snapshot, deadline, tally))
    }

    /// Maintenance-only DELETE transaction. It preserves a 16 MB hard-limit
    /// reserve and may commit above 900 MB only when allocation did not grow.
    #[track_caller]
    pub fn transaction_reclaim(&self) -> Result<Transaction> {
        let mut transaction = self.transaction_primary_write()?;
        transaction.prepare_reclaim()?;
        Ok(transaction)
    }

    /// Starts an IMMEDIATE write transaction routed to the primary without
    /// creating a mutation receipt. Refused on read-only connections, because
    /// it reserves the writer lock; primary reads that a read-only token can
    /// open use [`Self::transaction_primary_snapshot`]. Before non-migration
    /// writes, enable a mutation receipt on the returned transaction so lost
    /// COMMIT responses remain recoverable.
    #[track_caller]
    pub fn transaction_primary_write(&self) -> Result<Transaction> {
        self.refuse_writer_lock()?;
        let (inner, _, tally) = self.open_remote_transaction(
            "begin primary write transaction",
            libsql::TransactionBehavior::Immediate,
            None,
            None,
        )?;
        Ok(self.wrap_transaction(inner, WriteState::Unprepared, None, tally))
    }

    fn wrap_transaction(
        &self,
        inner: libsql::Transaction,
        write_state: WriteState,
        read_deadline: Option<tokio::time::Instant>,
        primary: Option<PrimaryTally>,
    ) -> Transaction {
        Transaction {
            runtime: if primary.is_some() {
                self.runtime.clone()
            } else {
                self.runtime.for_replica_read()
            },
            primary,
            inner: TransactionHandle::Active(inner),
            local_file: self.local_file,
            database: Arc::clone(&self.database),
            connection_health: Arc::clone(&self.health),
            connection_config_version: Arc::clone(&self.config_version),
            pending_config_version: std::sync::atomic::AtomicU64::new(0),
            write_state,
            read_deadline,
            write_deadline: None,
            mutation_receipt: None,
            capacity_tracking: CapacityTracking::default(),
            stream: Arc::new(TransactionStream::new()),
            capacity_reservation: Mutex::new(None),
            capacity_limits: self.capacity_limits,
            expected_lease_owner: self.expected_lease_owner.clone(),
            expected_writer_generation: self.expected_writer_generation,
            expected_launcher: self.expected_launcher.clone(),
            commit_lease_probe: self.commit_lease_probe.clone(),
            schema_verification: Arc::clone(&self.schema_verification),
        }
    }

    #[cfg(test)]
    pub(crate) fn set_test_capacity_limits(&mut self, growth: u64, reclaim: u64) {
        assert!(growth > 0 && growth < reclaim && reclaim <= crate::capacity::DATABASE_LIMIT_BYTES);
        self.capacity_limits = CapacityLimits { growth, reclaim };
    }

    pub fn pragma_update<T: Display>(
        &self,
        _schema: Option<&str>,
        pragma: &str,
        value: T,
    ) -> Result<()> {
        anyhow::ensure!(
            pragma == "user_version",
            "unbounded connection PRAGMA update refused"
        );
        self.execute_batch_bounded(&format!("PRAGMA {pragma} = {value}"), 65_536)
    }

    /// Only fixed-format, existing lease rows may bypass mutation admission.
    #[track_caller]
    pub(crate) fn execute_lease_cas(
        &self,
        sql: &str,
        params: impl IntoParams + Send,
        timeout: Duration,
    ) -> Result<usize> {
        anyhow::ensure!(!timeout.is_zero(), "lease CAS authority window expired");
        anyhow::ensure!(
            matches!(sql, ACTIVE_BOT_LEASE_CAS | LAUNCHER_FENCE_CAS),
            "lease CAS mutation refused"
        );
        self.refuse_writer_lock()?;
        anyhow::ensure!(self.inner.is_autocommit(), "lease CAS requires autocommit");
        // Defensive callers cannot ask for longer than either unchanged TTL.
        // Local SQLite must wait on its writer for this same budget, rather
        // than fail at the connection's default two-second busy timeout.
        // libSQL's remote busy_timeout setter is a no-op (no extra request).
        let timeout = timeout.min(Duration::from_millis(
            crate::db::ACTIVE_BOT_LEASE_TTL_MS.max(crate::db::LAUNCHER_FENCE_TTL_MS) as u64,
        ));
        self.inner.busy_timeout(timeout)?;
        PrimaryTally::new(
            std::panic::Location::caller(),
            self.guild_store,
            &self.runtime,
        )
        .count(1);
        // In-place replacement of an existing fixed-length meta lease cannot
        // allocate pages, so it needs no capacity reservation or receipt. The
        // CAS is idempotent: a lost response is resolved by retry/re-read. Its
        // WHERE clause is the fence; no Transaction::commit re-check is needed.
        Ok(self.runtime.block_on_database_within(
            "lease CAS",
            Some(timeout),
            self.inner.execute(sql, params),
            true,
        )? as usize)
    }

    /// Autocommit read for an idle worker's advisory check. Remote libSQL can
    /// serve it from a replica. It keeps the interactive read budget of the
    /// primary snapshot it replaces, not the pool's longer operation deadline,
    /// so a stalled read cannot hold a sequential worker for long.
    pub fn query_row_advisory<T, P, F>(&self, sql: &str, params: P, map: F) -> Result<T>
    where
        T: Send,
        P: IntoParams + Send,
        F: FnOnce(&Row) -> Result<T> + Send,
    {
        require_read_sql(sql)?;
        self.runtime.for_replica_read().block_on_database_within(
            "advisory query",
            self.interactive_read_budget(),
            async {
                let mut rows = self.inner.query(sql, params).await?;
                let row = rows.next().await?.ok_or(QueryReturnedNoRows)?;
                map(&row)
            },
            true,
        )
    }

    pub fn is_autocommit(&self) -> bool {
        self.inner.is_autocommit()
    }

    pub fn is_tainted(&self) -> bool {
        self.health.is_tainted()
    }

    /// Stable for one pooled connection, including after it is checked out again.
    #[cfg(test)]
    pub(crate) fn pool_identity(&self) -> usize {
        Arc::as_ptr(&self.health) as usize
    }

    pub fn take_config_version(&self) -> u64 {
        self.config_version.swap(0, Ordering::AcqRel)
    }

    pub(crate) fn query_row<T, P, F>(&self, sql: &str, params: P, map: F) -> Result<T>
    where
        T: Send,
        P: IntoParams + Send,
        F: FnOnce(&Row) -> Result<T> + Send,
    {
        SqlExecutor::query_row(self, sql, params, map)
    }

    pub(crate) fn prepare(&self, sql: &str) -> Result<Statement> {
        SqlExecutor::prepare(self, sql)
    }
}

impl crate::db::BoundedConnection<'_> {
    /// Opens capture on the connection supplied by [`crate::db::Db::with_conn_before`].
    ///
    /// Deferred capture reads before acquiring the writer lock. A concurrent
    /// writer can invalidate promotion. On a proven busy error, the capture
    /// owner restarts the entire operation using the original write deadline.
    #[track_caller]
    pub(crate) fn transaction_capture(&self, immediate: bool) -> Result<Transaction> {
        let (connection, write_deadline) = self.connection_and_deadline();
        let deadline = write_deadline.for_runtime(&connection.runtime)?;
        connection.transaction_capture_with_deadline(deadline, immediate)
    }

    /// Starts a primary snapshot with its read budget capped by the captured write deadline.
    #[track_caller]
    pub(crate) fn transaction_primary_snapshot(&self) -> Result<Transaction> {
        let (connection, write_deadline) = self.connection_and_deadline();
        let deadline = write_deadline.for_runtime(&connection.runtime)?;
        connection.transaction_primary_snapshot_before(deadline)
    }

    /// Starts and prepares an immediate write under the captured write deadline.
    #[track_caller]
    pub(crate) fn transaction_immediate(&self) -> Result<Transaction> {
        let (connection, write_deadline) = self.connection_and_deadline();
        let deadline = write_deadline.for_runtime(&connection.runtime)?;
        connection.transaction_immediate_before(deadline)
    }
}

impl SqlExecutor for Connection {
    fn execute(&self, sql: &str, params: impl IntoParams + Send) -> Result<usize> {
        require_read_sql(sql)?;
        Ok(self
            .runtime
            .for_replica_read()
            .block_on_database("execute", self.inner.execute(sql, params))? as usize)
    }

    #[track_caller]
    fn execute_bounded(
        &self,
        sql: &str,
        params: impl IntoParams + Send,
        max_growth_bytes: u64,
    ) -> Result<usize> {
        require_mutation_sql(sql)?;
        anyhow::ensure!(
            self.inner.is_autocommit(),
            "bounded connection write needs its own transaction"
        );
        let transaction = self.transaction_immediate()?;
        let changed = transaction.execute_bounded(sql, params, max_growth_bytes)?;
        transaction.commit()?;
        Ok(changed)
    }

    #[track_caller]
    fn execute_reclaim_bounded(
        &self,
        sql: &str,
        params: impl IntoParams + Send,
        max_growth_bytes: u64,
    ) -> Result<usize> {
        require_reclaim_sql(sql)?;
        anyhow::ensure!(
            self.inner.is_autocommit(),
            "bounded connection write needs its own transaction"
        );
        let transaction = self.transaction_reclaim()?;
        let changed = transaction.execute_reclaim_bounded(sql, params, max_growth_bytes)?;
        transaction.commit()?;
        Ok(changed)
    }

    #[track_caller]
    fn query_row_bounded<T, P, F>(
        &self,
        sql: &str,
        params: P,
        max_growth_bytes: u64,
        map: F,
    ) -> Result<T>
    where
        T: Send,
        P: IntoParams + Send,
        F: FnOnce(&Row) -> Result<T> + Send,
    {
        require_mutation_sql(sql)?;
        anyhow::ensure!(
            self.inner.is_autocommit(),
            "bounded connection write needs its own transaction"
        );
        let transaction = self.transaction_immediate()?;
        let value = transaction.query_row_bounded(sql, params, max_growth_bytes, map)?;
        transaction.commit()?;
        Ok(value)
    }

    fn reserve_growth(&self, _max_growth_bytes: u64) -> Result<()> {
        anyhow::bail!("reservation requires an immediate transaction")
    }

    fn is_write_transaction(&self) -> bool {
        false
    }

    fn capacity_page_size(&self) -> Result<u64> {
        let page_size: i64 = self.query_row("PRAGMA page_size", (), |row| Ok(row.get(0)?))?;
        anyhow::ensure!(
            (512..=65536).contains(&page_size),
            "unknown database page size"
        );
        Ok(page_size as u64)
    }

    fn query_row<T, P, F>(&self, sql: &str, params: P, map: F) -> Result<T>
    where
        T: Send,
        P: IntoParams + Send,
        F: FnOnce(&Row) -> Result<T> + Send,
    {
        require_read_sql(sql)?;
        if let Some(probe) = &self.runtime.startup_probe
            && sql.contains("sqlite_master")
        {
            probe.record_catalog();
        }
        self.runtime
            .for_replica_read()
            .block_on_database("query", async {
                let mut rows = self.inner.query(sql, params).await?;
                let row = rows.next().await?.ok_or(QueryReturnedNoRows)?;
                map(&row)
            })
    }

    fn prepare(&self, sql: &str) -> Result<Statement> {
        require_read_sql(sql)?;
        let runtime = self.runtime.for_replica_read();
        let inner = runtime.block_on_database("prepare", self.inner.prepare(sql))?;
        Ok(Statement {
            inner: RuntimeOwned::new(inner, &runtime),
            runtime,
            read_deadline: None,
            write_deadline: None,
            stream: Arc::new(TransactionStream::new()),
        })
    }

    fn record_config_version(&self, version: u64) {
        self.config_version.fetch_max(version, Ordering::SeqCst);
    }

    fn schema_verification_slot(&self) -> Arc<Mutex<Option<SchemaVerification>>> {
        Arc::clone(&self.schema_verification)
    }
}

pub struct Statement {
    inner: RuntimeOwned<libsql::Statement>,
    runtime: DbRuntime,
    read_deadline: Option<Instant>,
    write_deadline: Option<Instant>,
    stream: Arc<TransactionStream>,
}

pub struct MappedRows<T>(std::vec::IntoIter<Result<T>>);

impl<T> Iterator for MappedRows<T> {
    type Item = Result<T>;

    fn next(&mut self) -> Option<Self::Item> {
        self.0.next()
    }
}

impl Statement {
    pub fn query_map<T, P, F>(&mut self, params: P, mut map: F) -> Result<MappedRows<T>>
    where
        T: Send,
        P: IntoParams + Send,
        F: FnMut(&Row) -> Result<T> + Send,
    {
        let runtime = self.runtime.clone();
        let stream = Arc::clone(&self.stream);
        let query = async {
            let mut cursor = self.inner.query(params).await?;
            let mut rows = Vec::new();
            while let Some(row) = cursor.next().await? {
                rows.push(map(&row));
            }
            Ok::<_, anyhow::Error>(rows)
        };
        let mapped = runtime.block_on_transaction_statement(
            "query",
            self.read_deadline,
            self.write_deadline,
            query,
        );
        if let Err(error) = &mapped {
            stream.note_error(error);
        }
        Ok(MappedRows(mapped?.into_iter()))
    }
}

/// Permission and preparation are distinct from receipt presence: local writes
/// check the restore fence without a receipt, and remote batched writes stage
/// their receipt SQL before executing it in the same transaction.
#[derive(Clone, Copy, PartialEq, Eq)]
enum WriteState {
    Snapshot,
    Unprepared,
    Prepared,
}

impl WriteState {
    fn allows_write(self) -> bool {
        self != Self::Snapshot
    }

    fn prepare(&mut self) -> Result<()> {
        anyhow::ensure!(
            self.allows_write(),
            "read snapshot cannot take the write lock"
        );
        *self = Self::Prepared;
        Ok(())
    }
}

/// Both observations are monotonic and may coexist. A client interruption does
/// not prove the provider closed its stream; provider closure always forbids
/// another rollback. Prepared statements share these observations with their tx.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum StreamState {
    Open = 0,
    ClientInterrupted = 1,
    ProviderClosed = 2,
    InterruptedAndClosed = 3,
}

struct TransactionStream(AtomicU8);

impl TransactionStream {
    fn new() -> Self {
        Self(AtomicU8::new(StreamState::Open as u8))
    }

    fn state(&self) -> StreamState {
        match self.0.load(Ordering::Acquire) {
            0 => StreamState::Open,
            1 => StreamState::ClientInterrupted,
            2 => StreamState::ProviderClosed,
            3 => StreamState::InterruptedAndClosed,
            _ => unreachable!("invalid transaction stream state"),
        }
    }

    fn note_error(&self, error: &anyhow::Error) {
        let observation = if is_database_operation_timeout(error) {
            StreamState::ClientInterrupted
        } else if is_remote_stream_lost(error) {
            StreamState::ProviderClosed
        } else {
            return;
        };
        self.0.fetch_or(observation as u8, Ordering::Release);
    }

    fn provider_closed(&self) -> bool {
        matches!(
            self.state(),
            StreamState::ProviderClosed | StreamState::InterruptedAndClosed
        )
    }
}

enum TransactionHandle {
    Active(libsql::Transaction),
    Completed,
}

impl TransactionHandle {
    fn active(&self) -> &libsql::Transaction {
        match self {
            Self::Active(inner) => inner,
            Self::Completed => panic!("transaction already completed"),
        }
    }

    fn take(&mut self) -> libsql::Transaction {
        match std::mem::replace(self, Self::Completed) {
            Self::Active(inner) => inner,
            Self::Completed => panic!("transaction already completed"),
        }
    }
}

/// A primary receipt observation resolves a lost COMMIT response. Query errors
/// stay errors and are exposed to callers as an indeterminate commit.
enum PrimaryReceipt {
    Present,
    Absent,
}

pub struct Transaction {
    local_file: bool,
    inner: TransactionHandle,
    database: Arc<libsql::Database>,
    runtime: DbRuntime,
    connection_health: Arc<SharedConnectionHealth>,
    connection_config_version: Arc<std::sync::atomic::AtomicU64>,
    pending_config_version: std::sync::atomic::AtomicU64,
    write_state: WriteState,
    /// Interactive read phase. Promotion clears this deadline.
    read_deadline: Option<Instant>,
    /// Ordinary write deadline fixed before a guild snapshot capture starts.
    write_deadline: Option<Instant>,
    mutation_receipt: Option<String>,
    capacity_tracking: CapacityTracking,
    stream: Arc<TransactionStream>,
    capacity_reservation: Mutex<Option<CapacityReservation>>,
    capacity_limits: CapacityLimits,
    expected_lease_owner: Option<String>,
    expected_writer_generation: Option<i64>,
    expected_launcher: Option<String>,
    commit_lease_probe: Option<CommitLeaseProbe>,
    schema_verification: Arc<Mutex<Option<SchemaVerification>>>,
    /// Set on primary-routed transactions; see [`PrimaryTally`].
    primary: Option<PrimaryTally>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CapacityCheck {
    NotRequired,
    Required,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CapacityHealth {
    Valid,
    Poisoned,
}

// Independent monotonic observations; poisoning must not erase a pending check.
#[derive(Default)]
struct CapacityTracking {
    dirty: AtomicBool,
    poisoned: AtomicBool,
}

impl CapacityTracking {
    fn check(&self) -> CapacityCheck {
        if self.dirty.load(Ordering::Acquire) {
            CapacityCheck::Required
        } else {
            CapacityCheck::NotRequired
        }
    }

    fn require_check(&self) {
        self.dirty.store(true, Ordering::Release);
    }

    fn health(&self) -> CapacityHealth {
        if self.poisoned.load(Ordering::Acquire) {
            CapacityHealth::Poisoned
        } else {
            CapacityHealth::Valid
        }
    }

    fn poison(&self) {
        self.poisoned.store(true, Ordering::Release);
    }
}

#[derive(Clone, Copy)]
enum ReservationLimit {
    Unselected,
    Selected(std::num::NonZeroU64),
}

impl ReservationLimit {
    fn from_bytes(bytes: u64) -> Self {
        match std::num::NonZeroU64::new(bytes) {
            Some(limit) => Self::Selected(limit),
            None => Self::Unselected,
        }
    }

    fn selected(self) -> Option<u64> {
        match self {
            Self::Unselected => None,
            Self::Selected(limit) => Some(limit.get()),
        }
    }

    fn bytes(self) -> u64 {
        self.selected().unwrap_or(0)
    }

    fn accepts(self, bytes: u64) -> bool {
        self.selected().is_none_or(|current| current == bytes)
    }
}

#[derive(Clone, Copy)]
struct CapacityReservation {
    start_bytes: u64,
    initial_bytes: u64,
    reserved_bytes: u64,
    page_size: u64,
    limit: ReservationLimit,
}

impl Transaction {
    /// Startup-only privilege probe. The fixed no-op write is rolled back by
    /// `finish_read`, so it creates no receipt or capacity reservation.
    pub(crate) fn probe_write_permission(&self) -> Result<()> {
        anyhow::ensure!(
            self.write_state.allows_write(),
            "read snapshot cannot take the write lock"
        );
        let restore_fence: Option<String> = self
            .query_row(
                "SELECT value FROM meta WHERE key='restore_fence'",
                (),
                |row| Ok(row.get(0)?),
            )
            .optional()?;
        anyhow::ensure!(
            restore_fence.as_deref() != Some("1"),
            "restore is in progress"
        );
        self.execute_unchecked(
            "UPDATE meta SET value=value WHERE key='bootstrap_complete'",
            (),
        )?;
        Ok(())
    }
    /// Promote a verified primary snapshot to a maintenance transaction only
    /// after the caller has checked its identity and ownership scope.
    pub(crate) fn prepare_reclaim(&mut self) -> Result<()> {
        self.ensure_mutation_receipt_limit(self.capacity_limits.reclaim)?;
        self.reserve_growth_limit(0, self.capacity_limits.reclaim)
    }

    /// Admit a caller's conservative growth bound while holding the primary
    /// write lock. Measurement failures fail closed; no engine quota is changed.
    pub fn reserve_growth(&self, additional_bytes: u64) -> Result<()> {
        self.reserve_growth_limit(additional_bytes, self.capacity_limits.growth)
    }

    fn reserve_growth_limit(&self, additional_bytes: u64, limit_bytes: u64) -> Result<()> {
        anyhow::ensure!(
            self.capacity_tracking.health() == CapacityHealth::Valid,
            "database growth exceeded the reserved bound; transaction is poisoned"
        );
        anyhow::ensure!(
            limit_bytes != self.capacity_limits.growth
                || self.runtime.growth_guard.state() == GrowthAdmission::Open,
            "database growth paused after an underestimated write bound"
        );
        let mut reservation = self.capacity_reservation.lock();
        let current = match *reservation {
            Some(current) => current,
            None => {
                let sample = crate::capacity::sample(self)?;
                CapacityReservation {
                    start_bytes: sample.allocated_bytes,
                    initial_bytes: sample.allocated_bytes,
                    reserved_bytes: 0,
                    page_size: sample.page_size,
                    limit: ReservationLimit::from_bytes(limit_bytes),
                }
            }
        };
        let mut next = current;
        anyhow::ensure!(
            current.limit.accepts(limit_bytes),
            "mixed database capacity policies in one transaction"
        );
        next.limit = ReservationLimit::from_bytes(limit_bytes);
        let cumulative = current
            .reserved_bytes
            .checked_add(additional_bytes)
            .ok_or_else(|| anyhow::anyhow!("database capacity reservation overflow"))?;
        if crate::capacity::admit_to(current.initial_bytes, cumulative, limit_bytes).is_err() {
            // A long transaction may have reserved far more than it actually
            // allocated. Rebase only after verifying the previous bound.
            let actual = crate::capacity::sample(self)?;
            anyhow::ensure!(
                actual.page_size == current.page_size,
                "database page size changed during transaction"
            );
            if actual.allocated_bytes > current.initial_bytes.saturating_add(current.reserved_bytes)
            {
                self.capacity_tracking.poison();
                self.runtime.growth_guard.pause();
                anyhow::bail!(
                    "database growth exceeded the reserved bound; transaction is poisoned"
                );
            }
            next.initial_bytes = actual.allocated_bytes;
            next.reserved_bytes = 0;
        }
        next.reserved_bytes = next
            .reserved_bytes
            .checked_add(additional_bytes)
            .ok_or_else(|| anyhow::anyhow!("database capacity reservation overflow"))?;
        crate::capacity::admit_to(next.initial_bytes, next.reserved_bytes, limit_bytes)?;
        *reservation = Some(next);
        self.capacity_tracking.require_check();
        Ok(())
    }

    fn capacity_page_size_cached(&self) -> Result<u64> {
        let mut reservation = self.capacity_reservation.lock();
        if let Some(current) = *reservation {
            return Ok(current.page_size);
        }
        let sample = crate::capacity::sample(self)?;
        *reservation = Some(CapacityReservation {
            start_bytes: sample.allocated_bytes,
            initial_bytes: sample.allocated_bytes,
            reserved_bytes: 0,
            page_size: sample.page_size,
            limit: ReservationLimit::Unselected,
        });
        Ok(sample.page_size)
    }

    fn note_remote_stream_loss(&self, error: &anyhow::Error) {
        self.stream.note_error(error);
    }

    /// One short ROLLBACK after our deadline. libSQL sends stream close with
    /// a transaction-ending statement, so a live baton is not left behind.
    /// A provider-closed stream must not call this: that request waits out
    /// the client deadline and cannot change the outcome.
    fn release_remote_write_lock(&self) -> Result<()> {
        self.runtime
            .block_on_database_within(
                "release write lock",
                Some(REMOTE_LOCK_RELEASE_TIMEOUT),
                self.inner().execute_batch("ROLLBACK"),
                false,
            )
            .map(|_| ())
    }

    fn remote_write_needs_prompt_release(&self) -> bool {
        self.runtime.is_remote()
            && self.stream.state() == StreamState::ClientInterrupted
            && (self.write_state.allows_write() || self.read_deadline.is_some())
    }

    /// Rollback for a remote read or snapshot, including one whose statements
    /// all succeeded. An already-expired budget still gets one short release
    /// instead of the pool deadline. Writes keep the normal cleanup path.
    fn budgeted_read_rollback(&self, operation: &'static str) -> Option<Result<()>> {
        let deadline = self.active_read_deadline()?;
        let wait = self.runtime.remaining_read_budget(deadline);
        let timeout = if wait.is_zero() {
            REMOTE_LOCK_RELEASE_TIMEOUT
        } else {
            wait
        };
        Some(
            self.runtime
                .block_on_database_within(
                    operation,
                    Some(timeout),
                    self.inner().execute_batch("ROLLBACK"),
                    false,
                )
                .map(|_| ()),
        )
    }

    fn active_read_deadline(&self) -> Option<Instant> {
        self.read_deadline
            .filter(|_| self.write_state != WriteState::Prepared)
    }

    fn drive<T, E>(
        &self,
        operation: &'static str,
        future: impl Future<Output = std::result::Result<T, E>> + Send,
    ) -> Result<T>
    where
        T: Send,
        E: Into<anyhow::Error> + Send,
    {
        self.drive_statements(operation, 1, future)
    }

    /// [`Self::drive`] for one request that carries `statements` statements.
    fn drive_statements<T, E>(
        &self,
        operation: &'static str,
        statements: u64,
        future: impl Future<Output = std::result::Result<T, E>> + Send,
    ) -> Result<T>
    where
        T: Send,
        E: Into<anyhow::Error> + Send,
    {
        if let Some(primary) = &self.primary {
            primary.count(statements);
        }
        self.runtime.block_on_transaction_statement(
            operation,
            self.active_read_deadline(),
            self.write_deadline,
            future,
        )
    }

    fn map_stream<T>(&self, result: Result<T>) -> Result<T> {
        if let Err(error) = &result {
            self.note_remote_stream_loss(error);
        }
        result
    }

    fn execute_unchecked(&self, sql: &str, params: impl IntoParams + Send) -> Result<usize> {
        self.map_stream(
            self.drive(
                "transaction internal execute",
                self.inner().execute(sql, params),
            )
            .map(|rows| rows as usize),
        )
    }

    fn query_row_unchecked<T, P, F>(&self, sql: &str, params: P, map: F) -> Result<T>
    where
        T: Send,
        P: IntoParams + Send,
        F: FnOnce(&Row) -> Result<T> + Send,
    {
        if let Some(probe) = &self.runtime.startup_probe
            && sql.contains("sqlite_master")
        {
            probe.record_catalog();
        }
        self.map_stream(self.drive("transaction internal query", async {
            let mut rows = self.inner().query(sql, params).await?;
            let row = rows.next().await?.ok_or(QueryReturnedNoRows)?;
            map(&row)
        }))
    }

    /// Inserts `receipt`. A restore fence inserts no row, which is reported as
    /// [`QueryReturnedNoRows`].
    fn insert_remote_mutation_receipt(&mut self, receipt: &str) -> Result<()> {
        let inserted = match self.execute_unchecked(INSERT_MUTATION_RECEIPT_SQL, params![receipt]) {
            Ok(rows) => rows,
            Err(error) if self.stream.provider_closed() => return Err(error),
            Err(error)
                if error
                    .chain()
                    .any(|cause| cause.to_string().contains("no such table: meta")) =>
            {
                self.execute_unchecked(INSERT_UNFENCED_MUTATION_RECEIPT_SQL, params![receipt])?
            }
            Err(error) => return Err(error),
        };
        match inserted {
            0 => Err(QueryReturnedNoRows.into()),
            1 => Ok(()),
            rows => anyhow::bail!("mutation receipt insert changed {rows} rows"),
        }
    }

    /// Enable remote commit recovery only once a primary snapshot needs a write.
    /// Call before executing mutations; read-only exits need no receipt or pruning.
    pub(crate) fn ensure_mutation_receipt(&mut self) -> Result<()> {
        self.ensure_mutation_receipt_limit(self.capacity_limits.growth)
    }

    /// Promote in place before receipt setup, using the normal growth limit.
    pub(crate) fn prepare_capture_write(&mut self) -> Result<()> {
        self.end_capture_read()?;
        self.ensure_mutation_receipt()
    }

    /// A take uses the reclaim limit for both receipt setup and deletion.
    pub(crate) fn prepare_capture_reclaim(&mut self) -> Result<()> {
        self.end_capture_read()?;
        self.prepare_reclaim()
    }

    fn end_capture_read(&mut self) -> Result<()> {
        anyhow::ensure!(
            self.write_state.allows_write(),
            "read snapshot cannot take the write lock"
        );
        if let Some(write) = self.write_deadline {
            self.runtime
                .remaining_until("promote capture transaction", write)?;
        }
        self.read_deadline = None;
        Ok(())
    }

    fn ensure_mutation_receipt_limit(&mut self, limit_bytes: u64) -> Result<()> {
        anyhow::ensure!(
            self.write_state.allows_write(),
            "read snapshot cannot take the write lock"
        );
        if self.mutation_receipt.is_some() {
            return Ok(());
        }
        if !self.runtime.is_remote() {
            match self.query_row(
                "SELECT value FROM meta WHERE key = 'restore_fence'",
                (),
                |r| Ok(r.get::<String>(0)?),
            ) {
                Ok(value) if value == "1" => anyhow::bail!("restore is in progress"),
                Ok(_) => {}
                Err(error)
                    if error.downcast_ref::<QueryReturnedNoRows>().is_some()
                        || error.to_string().contains("no such table: meta") => {}
                Err(error) => return Err(error),
            }
            self.write_state.prepare()?;
            return Ok(());
        }
        // Receipt insertion itself can allocate pages. It is independently
        // reserved before the first mutation, even for an otherwise empty tx.
        self.reserve_growth_limit(RECEIPT_GROWTH_ALLOWANCE, limit_bytes)?;
        let receipt = format!(
            "{:032x}{:032x}",
            rand::random::<u128>(),
            rand::random::<u128>()
        );
        // One statement both checks the restore fence and creates the commit
        // receipt. Remote libSQL otherwise pays a network round trip for each.
        match self.insert_remote_mutation_receipt(&receipt) {
            Ok(()) => {}
            Err(error) if error.downcast_ref::<QueryReturnedNoRows>().is_some() => {
                anyhow::bail!("restore is in progress")
            }
            Err(error) => return Err(error),
        }
        self.mutation_receipt = Some(receipt);
        self.write_state.prepare()?;
        // Keep the existing bounded cleanup rate for receipt-bearing writes.
        if RECEIPT_PRUNE_COUNTER.fetch_add(1, Ordering::Relaxed) & 255 == 0 {
            self.execute_unchecked(
                "DELETE FROM mutation_receipts WHERE receipt_id IN (
                     SELECT receipt_id FROM mutation_receipts
                     WHERE created_at < unixepoch() - 600
                     ORDER BY created_at LIMIT 1000
                 )",
                (),
            )?;
        }
        Ok(())
    }

    pub fn execute_batch(&self, sql: &str) -> Result<()> {
        require_connection_setup_batch(sql)?;
        self.map_stream(self.drive("transaction execute_batch", self.inner().execute_batch(sql)))?;
        Ok(())
    }

    pub fn execute_batch_bounded(&self, sql: &str, max_growth_bytes: u64) -> Result<()> {
        anyhow::ensure!(batch_kind(sql)?, "bounded batch must contain a mutation");
        self.reserve_growth(max_growth_bytes)?;
        self.map_stream(self.drive("transaction bounded batch", self.inner().execute_batch(sql)))?;
        Ok(())
    }

    /// The only metadata update allowed in a cleanup transaction. Its fixed
    /// columns record cleanup freshness and invalidate a cached physical sample.
    pub fn execute_reclaim_metadata_bounded(
        &self,
        sql: &str,
        params: impl IntoParams + Send,
        max_growth_bytes: u64,
    ) -> Result<usize> {
        anyhow::ensure!(
            matches!(
                sql.trim(),
                "UPDATE guild_snapshot_health SET last_cleanup_at_ms=?1,updated_at_ms=?1,physical_sample_at_ms=NULL,expired_count=expired_count+?2 WHERE singleton=1"
                    | "UPDATE guild_snapshot_health SET last_cleanup_at_ms=?1,updated_at_ms=?1,physical_sample_at_ms=NULL,evicted_count=evicted_count+?2 WHERE singleton=1"
                    | "UPDATE guild_snapshot_health SET expired_count=expired_count+?1 WHERE singleton=1"
                    | "UPDATE guild_snapshot_health SET physical_sample_at_ms=NULL WHERE singleton=1"
                    | "UPDATE guild_snapshot_health SET last_cleanup_at_ms=?1,updated_at_ms=?1 WHERE singleton=1"
                    | "UPDATE meta SET value=?1 WHERE key='action_request_floor'"
                    | "UPDATE meta SET value=CAST(CAST(value AS INTEGER)+1 AS TEXT) WHERE key='config_version'"
                    | "UPDATE meta SET value=?1 WHERE key='config_revision'"
                    | "UPDATE meta SET value=CAST(CAST(value AS INTEGER)+1 AS TEXT) WHERE key='slash_registry_version'"
                    | "UPDATE meta SET value=?1 WHERE key='slash_registry_revision'"
                    | "UPDATE guild_memberships SET active=0 WHERE guild_id=?1"
                    | "UPDATE guild_memberships SET config_revision=?1 WHERE guild_id=?2"
            ),
            "reclaim metadata mutation refused"
        );
        anyhow::ensure!(
            self.write_state == WriteState::Prepared,
            "write transaction has no mutation receipt or restore fence check"
        );
        let limit = self
            .capacity_reservation
            .lock()
            .as_ref()
            .and_then(|r| r.limit.selected())
            .unwrap_or(self.capacity_limits.growth);
        self.reserve_growth_limit(max_growth_bytes, limit)?;
        self.execute_unchecked(sql, params)
    }

    pub fn pragma_update<T: Display>(
        &self,
        _schema: Option<&str>,
        pragma: &str,
        value: T,
    ) -> Result<()> {
        self.execute_batch_bounded(&format!("PRAGMA {pragma} = {value}"), 65_536)
    }

    pub fn last_insert_rowid(&self) -> i64 {
        self.inner().last_insert_rowid()
    }

    fn renew_launcher_fence(&self, instance: &str) -> Result<()> {
        const KEY: &str = "launcher_lease";

        let now = crate::control::now_ms();
        let current: Option<String> = self
            .query_row("SELECT value FROM meta WHERE key=?1", params![KEY], |row| {
                Ok(row.get(0)?)
            })
            .optional()?;
        if let Some(value) = current.as_deref() {
            let mut parts = value.split_whitespace();
            let owner = parts.next().unwrap_or("");
            let expires = parts
                .next()
                .and_then(|text| text.parse::<i64>().ok())
                .unwrap_or(0);
            if owner != instance && expires > now {
                anyhow::bail!("launcher fence held");
            }
        }
        let next = format!(
            "{instance} {}",
            now.saturating_add(crate::db::LAUNCHER_FENCE_TTL_MS)
        );
        self.execute_bounded(
            "INSERT INTO meta (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![KEY, next],
            4096,
        )?;
        Ok(())
    }

    fn reject_unless_active_lease(&self, expected: &str) -> Result<()> {
        let value: Option<String> = self
            .query_row(
                "SELECT value FROM meta WHERE key='active_bot_lease'",
                (),
                |row| Ok(row.get(0)?),
            )
            .optional()?;
        reject_active_bot_lease(value.as_deref(), expected, || self.runtime.lease_time_ms())
    }

    /// The guild transaction already holds its write lock. A mismatch rolls back.
    fn reject_unless_writer_epoch(&self, generation: i64) -> Result<()> {
        let stored: Option<i64> = self
            .query_row(
                "SELECT generation FROM guild_writer_epoch WHERE singleton=1",
                (),
                |row| Ok(row.get(0)?),
            )
            .optional()?;
        if stored != Some(generation) {
            return Err(ActiveBotLeaseRejected.into());
        }
        Ok(())
    }

    pub fn commit(mut self) -> Result<()> {
        anyhow::ensure!(
            self.capacity_tracking.health() == CapacityHealth::Valid,
            "database growth exceeded the reserved bound; transaction is poisoned"
        );
        if self.pipelines_commit_checks() {
            return self.commit_pipelined();
        }
        if let Some(receipt) = self.mutation_receipt.as_deref() {
            let limit = self
                .capacity_reservation
                .lock()
                .as_ref()
                .and_then(|r| r.limit.selected())
                .unwrap_or(self.capacity_limits.growth);
            self.reserve_growth_limit(RECEIPT_GROWTH_ALLOWANCE, limit)?;
            self.execute_unchecked(
                "UPDATE mutation_receipts SET created_at=unixepoch() WHERE receipt_id=?1",
                params![receipt],
            )?;
            self.capacity_tracking.require_check();
        }
        if let Some(expected) = self.expected_lease_owner.as_deref() {
            self.reject_unless_active_lease(expected)?;
        }
        if self.write_state.allows_write()
            && let Some(instance) = self.expected_launcher.clone()
        {
            self.renew_launcher_fence(&instance)?;
        }
        if let Some(probe) = self.commit_lease_probe.clone() {
            return probe(&mut || self.commit_after_lease_probe());
        }
        self.commit_after_lease_probe()
    }

    /// A remote write with a receipt sends its pre-commit statements as one
    /// request. The launcher fence is a read-modify-write and keeps the
    /// statement-by-statement path.
    fn pipelines_commit_checks(&self) -> bool {
        self.runtime.is_remote()
            && self.mutation_receipt.is_some()
            && self.expected_launcher.is_none()
    }

    /// `commit` for [`Self::pipelines_commit_checks`]. The receipt refresh and
    /// every pre-commit read share one request, except that a commit lease
    /// probe keeps the refresh and lease check before the probe. `COMMIT`
    /// stays its own request, so a lost response is still resolved only from
    /// the receipt.
    fn commit_pipelined(mut self) -> Result<()> {
        let limit = self
            .capacity_reservation
            .lock()
            .as_ref()
            .and_then(|r| r.limit.selected())
            .unwrap_or(self.capacity_limits.growth);
        self.reserve_growth_limit(RECEIPT_GROWTH_ALLOWANCE, limit)?;
        self.capacity_tracking.require_check();
        if let Some(probe) = self.commit_lease_probe.clone() {
            // As on the unbatched path, the receipt refresh and lease check run
            // before the probe; only the epoch and capacity checks share a batch.
            self.refresh_receipt_and_check_lease()?;
            return probe(&mut || {
                self.run_pipelined_commit_checks(CommitChecks::EpochAndCapacity)?;
                self.send_commit()
            });
        }
        self.run_pipelined_commit_checks(CommitChecks::All)?;
        self.send_commit()
    }

    /// Runs the batch from [`Self::commit_check_batch`]. Each guard only passes
    /// when the matching Rust check would pass. Any other outcome reruns the
    /// statements one by one, so callers see exactly the errors the unbatched
    /// path returns. Every statement is idempotent, so a batch that partly ran
    /// before failing can be repeated.
    fn run_pipelined_commit_checks(&self, checks: CommitChecks) -> Result<()> {
        let lease_now = self
            .runtime
            .lease_time_ms()
            .saturating_add(COMMIT_CHECK_LEASE_SLACK_MS);
        let Some((batch, statements)) = self.commit_check_batch(checks, lease_now) else {
            return self.unpipelined_commit_checks(checks);
        };
        let result = self.map_stream(self.drive_statements(
            "transaction commit checks",
            statements,
            self.inner().execute_batch(&batch),
        ));
        match result {
            Ok(_) => {
                // The guard compared the lease with `lease_now`. A slower
                // response rechecks it the way the unbatched path would.
                if checks == CommitChecks::All
                    && let Some(expected) = self.expected_lease_owner.as_deref()
                    && self.runtime.lease_time_ms() > lease_now
                {
                    self.reject_unless_active_lease(expected)?;
                }
                Ok(())
            }
            Err(error) if self.commit_check_reruns(&error) => {
                self.unpipelined_commit_checks(checks)
            }
            Err(error) => Err(error),
        }
    }

    /// Only a failed guard reruns. It is a plain SELECT that leaves the
    /// transaction open, and the one-by-one checks then report the exact
    /// outcome. Any other failure, from a rejected request to a receipt
    /// refresh that ended the transaction, returns the batch error. libSQL
    /// reports `is_autocommit() == false` for every remote transaction, so
    /// that cannot tell whether the transaction survived.
    fn commit_check_reruns(&self, error: &anyhow::Error) -> bool {
        let guard_failed = format!("bad JSON path: '{COMMIT_CHECK_MARKER}'");
        error
            .chain()
            .any(|cause| cause.to_string().contains(&guard_failed))
    }

    /// The pre-commit statements of the unbatched path, in the same order.
    fn unpipelined_commit_checks(&self, checks: CommitChecks) -> Result<()> {
        if checks == CommitChecks::All {
            self.refresh_receipt_and_check_lease()?;
        }
        self.check_epoch_and_capacity()
    }

    /// The receipt refresh and lease check, one statement at a time.
    fn refresh_receipt_and_check_lease(&self) -> Result<()> {
        if let Some(receipt) = self.mutation_receipt.as_deref() {
            self.execute_unchecked(
                "UPDATE mutation_receipts SET created_at=unixepoch() WHERE receipt_id=?1",
                params![receipt],
            )?;
        }
        if let Some(expected) = self.expected_lease_owner.as_deref() {
            self.reject_unless_active_lease(expected)?;
        }
        Ok(())
    }

    /// The statements `checks` selects, with their count: for
    /// [`CommitChecks::All`] the receipt refresh and the lease guard, then for
    /// both the writer epoch and capacity guards. `None` when a check cannot be
    /// written as a guard that is at least as strict as its Rust version; the
    /// caller then runs the statements one by one.
    fn commit_check_batch(&self, checks: CommitChecks, lease_now: i64) -> Option<(String, u64)> {
        let receipt = self.mutation_receipt.as_deref()?;
        let mut batch = String::new();
        let mut statements = 0;
        if checks == CommitChecks::All {
            batch.push_str(&format!(
                "UPDATE mutation_receipts SET created_at=unixepoch() WHERE receipt_id={};",
                sql_text_literal(receipt)
            ));
            statements += 1;
        }
        if checks == CommitChecks::All
            && let Some(expected) = self.expected_lease_owner.as_deref()
        {
            // `reject_active_bot_lease` splits on whitespace. An owner without
            // whitespace matches only `owner <expiry>`; any other spelling
            // fails the guard and reaches the Rust parser.
            if expected.is_empty() || expected.chars().any(|c| c.is_whitespace() || c == '\0') {
                return None;
            }
            let prefix = format!("{expected} ");
            let expiry_start = prefix.chars().count() + 1;
            batch.push_str(&format!(
                "SELECT CASE WHEN EXISTS(SELECT 1 FROM meta WHERE key='active_bot_lease' AND substr(value,1,{len})={prefix} AND CAST(CAST(substr(value,{expiry_start}) AS INTEGER) AS TEXT)=substr(value,{expiry_start}) AND CAST(substr(value,{expiry_start}) AS INTEGER)>{lease_now}) THEN 1 ELSE json_set('{{}}','{COMMIT_CHECK_MARKER}',1) END;",
                len = expiry_start - 1,
                prefix = sql_text_literal(&prefix),
            ));
            statements += 1;
        }
        if let Some(generation) = self.expected_writer_generation {
            batch.push_str(&format!(
                "SELECT CASE WHEN EXISTS(SELECT 1 FROM guild_writer_epoch WHERE singleton=1 AND typeof(generation)='integer' AND generation={generation}) THEN 1 ELSE json_set('{{}}','{COMMIT_CHECK_MARKER}',1) END;"
            ));
            statements += 1;
        }
        if self.capacity_tracking.check() == CapacityCheck::Required {
            let expected = (*self.capacity_reservation.lock())?;
            if expected.page_size == 0 {
                return None;
            }
            let limit = expected.limit.bytes();
            let mut bound = expected
                .initial_bytes
                .saturating_add(expected.reserved_bytes)
                .min(limit);
            if limit == self.capacity_limits.reclaim {
                bound = bound.min(expected.start_bytes.max(self.capacity_limits.growth));
            }
            let max_pages = i64::try_from(bound / expected.page_size).unwrap_or(i64::MAX);
            batch.push_str(&format!(
                "SELECT CASE WHEN (SELECT page_size FROM pragma_page_size())={page_size} AND (SELECT page_count FROM pragma_page_count()) BETWEEN 0 AND {max_pages} THEN 1 ELSE json_set('{{}}','{COMMIT_CHECK_MARKER}',1) END;",
                page_size = expected.page_size,
            ));
            statements += 1;
        }
        Some((batch, statements))
    }

    /// Capacity check and `COMMIT`. A guild lease probe has already released
    /// its core snapshot. The guild writer lock keeps the checked epoch unchanged
    /// through COMMIT; a later core lease change does not revoke this transaction.
    fn commit_after_lease_probe(&mut self) -> Result<()> {
        self.check_epoch_and_capacity()?;
        self.send_commit()
    }

    /// Writer epoch and capacity checks, the last reads before `COMMIT`.
    fn check_epoch_and_capacity(&self) -> Result<()> {
        if let Some(generation) = self.expected_writer_generation {
            self.reject_unless_writer_epoch(generation)?;
        }
        if self.capacity_tracking.check() == CapacityCheck::Required {
            let actual = crate::capacity::sample(self)?;
            let expected = self
                .capacity_reservation
                .lock()
                .ok_or_else(|| anyhow::anyhow!("capacity reservation missing"))?;
            anyhow::ensure!(
                actual.page_size == expected.page_size,
                "database page size changed during transaction"
            );
            if actual.allocated_bytes
                > expected
                    .initial_bytes
                    .saturating_add(expected.reserved_bytes)
            {
                self.runtime.growth_guard.pause();
                anyhow::bail!(
                    "database growth exceeded the reserved bound; database growth is paused"
                );
            }
            crate::capacity::admit_to(actual.allocated_bytes, 0, expected.limit.bytes())?;
            if expected.limit.bytes() == self.capacity_limits.reclaim {
                anyhow::ensure!(
                    actual.allocated_bytes <= expected.start_bytes.max(self.capacity_limits.growth),
                    "maintenance transaction increased allocation above growth stop"
                );
            }
        }
        Ok(())
    }

    /// Sends `COMMIT` and resolves a lost response from the mutation receipt.
    fn send_commit(&mut self) -> Result<()> {
        let mut commit_started = false;
        let inner = self.inner();
        let result = self.runtime.block_on_transaction_statement(
            "commit transaction",
            None,
            self.write_deadline,
            async {
                commit_started = true;
                inner.execute_batch("COMMIT").await
            },
        );
        #[cfg(debug_assertions)]
        let result = if result.is_ok() && TEST_DROP_COMMIT_RESPONSE.swap(false, Ordering::SeqCst) {
            Err(self.runtime.in_flight_timeout(
                "commit transaction",
                self.runtime
                    .operation_timeout
                    .unwrap_or(Duration::from_secs(1)),
            ))
        } else {
            result
        };
        match result {
            Ok(_) => {
                self.connection_config_version.fetch_max(
                    self.pending_config_version.load(Ordering::Acquire),
                    Ordering::SeqCst,
                );
                self.runtime.drop_transaction(self.inner.take());
                Ok(())
            }
            Err(commit_error) if self.runtime.is_remote() => {
                self.note_remote_stream_loss(&commit_error);
                if !commit_started {
                    // The deadline expired before the first poll of COMMIT.
                    // Drop releases the live transaction on the short rollback budget.
                    return Err(commit_error);
                }
                // Cleanup only: a successful ROLLBACK response cannot prove a
                // preceding COMMIT was not accepted when its response was
                // lost. Once COMMIT might have been sent, reconcile against
                // the primary. A provider timeout already closed the stream.
                // A client deadline can leave the baton live, so roll back
                // promptly to release the writer lock.
                if self.stream.provider_closed() {
                    self.connection_health.taint();
                } else if self.remote_write_needs_prompt_release() {
                    let _rollback = self.release_remote_write_lock();
                    self.connection_health.taint();
                } else {
                    let _rollback = self.runtime.block_on_database_cleanup(
                        "rollback after failed commit",
                        self.inner().execute_batch("ROLLBACK"),
                    );
                }
                let inner = self.inner.take();
                self.runtime.drop_transaction(inner);
                let Some(receipt) = self.mutation_receipt.as_deref() else {
                    return Err(DatabaseCommitIndeterminate(commit_error).into());
                };
                match self.reconcile_mutation_receipt(receipt) {
                    Ok(PrimaryReceipt::Present) => {
                        self.connection_config_version.fetch_max(
                            self.pending_config_version.load(Ordering::Acquire),
                            Ordering::SeqCst,
                        );
                        Ok(())
                    }
                    Ok(PrimaryReceipt::Absent) => Err(commit_error),
                    Err(reconcile_error) => {
                        self.connection_config_version.fetch_max(
                            self.pending_config_version.load(Ordering::Acquire),
                            Ordering::SeqCst,
                        );
                        Err(DatabaseCommitIndeterminate(commit_error.context(format!(
                            "authoritative receipt reconciliation failed: {reconcile_error:#}"
                        )))
                        .into())
                    }
                }
            }
            Err(error) => Err(error),
        }
    }

    /// Ends a primary-routed read snapshot without using COMMIT semantics.
    /// A lost response cannot make a read's outcome indeterminate.
    pub fn finish_read(mut self) -> Result<()> {
        if self.stream.provider_closed() {
            // The provider already closed this stream. ROLLBACK would wait out
            // the client deadline and cannot change the rows already collected.
            self.connection_health.taint();
            let inner = self.inner.take();
            self.runtime.drop_transaction(inner);
            return Ok(());
        }
        let result = if let Some(result) = self.budgeted_read_rollback("finish read transaction") {
            result
        } else if self.remote_write_needs_prompt_release() {
            self.release_remote_write_lock()
        } else {
            self.runtime
                .block_on_database_cleanup(
                    "finish read transaction",
                    self.inner().execute_batch("ROLLBACK"),
                )
                .map(|_| ())
        };
        if let Err(error) = &result {
            self.note_remote_stream_loss(error);
        }
        let inner = self.inner.take();
        if self.local_file && result.is_ok() {
            // Local libSQL has no asynchronous close callback. ROLLBACK above
            // finished the transaction, so its handle can drop on this worker.
            drop(inner);
        } else {
            self.runtime.drop_transaction(inner);
        }
        match result {
            Ok(_) => Ok(()),
            // The rows were already collected. The provider closing the stream
            // (TRANSACTION_TIMEOUT), rejecting ROLLBACK because it already
            // dropped the transaction, or our own rollback deadline does not
            // make that snapshot indeterminate. A cancelled ROLLBACK can leave
            // the server transaction open, so the stream is not reused.
            Err(error)
                if remote_read_rollback_is_complete(&error)
                    || is_database_operation_timeout(&error) =>
            {
                if self.runtime.is_remote() {
                    self.connection_health.taint();
                }
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    pub(crate) fn query_row<T, P, F>(&self, sql: &str, params: P, map: F) -> Result<T>
    where
        T: Send,
        P: IntoParams + Send,
        F: FnOnce(&Row) -> Result<T> + Send,
    {
        SqlExecutor::query_row(self, sql, params, map)
    }

    pub(crate) fn prepare(&self, sql: &str) -> Result<Statement> {
        SqlExecutor::prepare(self, sql)
    }

    pub(crate) fn is_write_transaction(&self) -> bool {
        SqlExecutor::is_write_transaction(self)
    }

    pub(crate) fn schema_verification_slot(&self) -> Arc<Mutex<Option<SchemaVerification>>> {
        SqlExecutor::schema_verification_slot(self)
    }

    /// Reuse the parser verdict for parameterized, application-generated
    /// templates. Bindings and database results never enter the SQL verdict cache.
    pub(crate) fn prepare_read_template(&self, sql: &str) -> Result<Statement> {
        self.prepare(sql)
    }

    fn prepare_validated_read(&self, sql: &str) -> Result<Statement> {
        let inner =
            self.map_stream(self.drive("transaction prepare", self.inner().prepare(sql)))?;
        Ok(Statement {
            inner: RuntimeOwned::new(inner, &self.runtime),
            runtime: self.runtime.clone(),
            read_deadline: self.active_read_deadline(),
            write_deadline: self.write_deadline,
            stream: Arc::clone(&self.stream),
        })
    }

    fn inner(&self) -> &libsql::Transaction {
        self.inner.active()
    }

    fn reconcile_mutation_receipt(&self, receipt: &str) -> Result<PrimaryReceipt> {
        let connection = RuntimeOwned::new(
            self.runtime.block_on(async { self.database.connect() })?,
            &self.runtime,
        );
        let mut transaction = Some(self.runtime.complete_or_release_open(
            "begin commit reconciliation",
            connection.transaction_with_behavior(libsql::TransactionBehavior::Immediate),
        )?);
        let query = self
            .runtime
            .block_on_database("query commit receipt", async {
                let mut rows = transaction
                    .as_ref()
                    .expect("transaction active")
                    .query(
                        "SELECT 1 FROM mutation_receipts WHERE receipt_id = ?1",
                        libsql::params![receipt],
                    )
                    .await?;
                Ok::<_, libsql::Error>(rows.next().await?.is_some())
            });
        // The primary snapshot itself establishes the original outcome. Do
        // not make receipt consumption another mutation whose COMMIT could in
        // turn be ambiguous; normal writes prune old receipts after 10 minutes.
        let cleanup = self.runtime.block_on_database(
            "finish commit reconciliation",
            transaction
                .as_ref()
                .expect("transaction active")
                .execute_batch("ROLLBACK"),
        );
        self.runtime
            .drop_transaction(transaction.take().expect("transaction active"));
        drop(connection);
        match (query, cleanup) {
            // Once the primary receipt query answered, the original outcome
            // is established. Cleanup failure cannot change that snapshot.
            (Ok(true), _) => Ok(PrimaryReceipt::Present),
            (Ok(false), _) => Ok(PrimaryReceipt::Absent),
            (Err(error), _) => Err(error),
        }
    }

    /// Admit this transaction's mutation receipt without a separate remote round trip.
    ///
    /// Local connections keep the existing restore-fence read. Remote connections
    /// reserve receipt growth and return SQL the caller must run in this same
    /// transaction before any other mutation. The first string is the receipt
    /// insert. The second is receipt upkeep, which must run after the caller
    /// has checked `changes()` so a zero-row insert still means the restore
    /// fence refused the write. `meta_table_present` selects the fenced insert;
    /// a missing `meta` table uses the unfenced insert. A rollback undoes both.
    pub(crate) fn stage_mutation_receipt(
        &mut self,
        meta_table_present: bool,
    ) -> Result<Option<(String, String)>> {
        if !self.runtime.is_remote() {
            self.ensure_mutation_receipt()?;
            return Ok(None);
        }
        if self.mutation_receipt.is_some() {
            return Ok(None);
        }
        anyhow::ensure!(
            self.write_state.allows_write(),
            "read snapshot cannot take the write lock"
        );
        self.reserve_growth_limit(RECEIPT_GROWTH_ALLOWANCE, self.capacity_limits.growth)?;
        let receipt = format!(
            "{:032x}{:032x}",
            rand::random::<u128>(),
            rand::random::<u128>()
        );
        let quoted = sql_text_literal(&receipt);
        let admit = if meta_table_present {
            format!(
                "INSERT INTO mutation_receipts (receipt_id, created_at) SELECT {quoted}, unixepoch() WHERE COALESCE((SELECT value FROM meta WHERE key='restore_fence'), '0') != '1';"
            )
        } else {
            format!(
                "INSERT INTO mutation_receipts (receipt_id, created_at) VALUES ({quoted}, unixepoch());"
            )
        };
        let prune = if RECEIPT_PRUNE_COUNTER.fetch_add(1, Ordering::Relaxed) & 255 == 0 {
            "DELETE FROM mutation_receipts WHERE receipt_id IN (
                     SELECT receipt_id FROM mutation_receipts
                     WHERE created_at < unixepoch() - 600
                     ORDER BY created_at LIMIT 1000
                 );"
        } else {
            ""
        };
        self.mutation_receipt = Some(receipt);
        self.write_state.prepare()?;
        Ok(Some((admit, prune.to_string())))
    }

    /// Drop commit-time reads this transaction has already fenced.
    ///
    /// `lease` removes the core lease probe. `epoch` removes the guild epoch
    /// query. The coverage-gap mark drops the epoch query and installs one
    /// lease read in its place.
    pub(crate) fn suppress_commit_writer_recheck(&mut self, lease: bool, epoch: bool) {
        if lease {
            self.commit_lease_probe = None;
        }
        if epoch {
            self.expected_writer_generation = None;
        }
    }

    pub(crate) fn set_commit_lease_probe(&mut self, probe: Option<CommitLeaseProbe>) {
        self.commit_lease_probe = probe;
    }
}

#[cfg(debug_assertions)]
static TEST_DROP_COMMIT_RESPONSE: AtomicBool = AtomicBool::new(false);

/// Debug-build fault injection used by the remote integration test. The next
/// successful COMMIT is treated as though its response was lost.
#[cfg(debug_assertions)]
pub fn test_drop_next_commit_response() {
    TEST_DROP_COMMIT_RESPONSE.store(true, Ordering::SeqCst);
}

impl Drop for Transaction {
    fn drop(&mut self) {
        if matches!(self.inner, TransactionHandle::Completed) {
            return;
        }
        if self.stream.provider_closed() {
            // The provider already ended the transaction. Another ROLLBACK on
            // this stream fails and can block on the client deadline. Discard
            // the wrapper; the connection is unusable and the next open builds
            // a new one.
            let inner = self.inner.take();
            if self.runtime.is_remote() {
                self.runtime.drop_transaction(inner);
            } else {
                std::mem::forget(inner);
            }
            self.connection_health.taint();
            return;
        }
        if let Some(released) = self.budgeted_read_rollback("rollback transaction") {
            let inner = self.inner.take();
            self.runtime.drop_transaction(inner);
            if released.is_err() {
                self.connection_health.taint();
            }
            return;
        }
        if self.remote_write_needs_prompt_release() {
            // Our deadline cancelled the in-flight call. The baton can still
            // name the server transaction. Release it on a fresh short
            // deadline, then drop the wrapper where no runtime is current so
            // libSQL does not spawn a second unbounded rollback.
            let released = self.release_remote_write_lock();
            let inner = self.inner.take();
            self.runtime.drop_transaction(inner);
            if released.is_err() {
                self.connection_health.taint();
            }
            return;
        }
        // Use a borrowed SQL rollback instead of libsql::Transaction::rollback,
        // whose consuming future drops the transaction inside Tokio. libsql's
        // Drop callback would then spawn a second, unbounded best-effort
        // rollback. Once this bounded request ends, discard the libsql wrapper
        // where no Tokio runtime is current so that callback cannot enqueue
        // work outside the pool/timeout boundary.
        let result = self.runtime.block_on_database_cleanup(
            "rollback transaction",
            self.inner().execute_batch("ROLLBACK"),
        );
        let inner = self.inner.take();
        match result {
            Ok(_) => self.runtime.drop_transaction(inner),
            Err(error) => {
                // The local libSQL transaction destructor retries rollback with
                // `unwrap()`, while the remote destructor may spawn unbounded
                // best-effort cleanup when dropped inside Tokio. Drop remote
                // wrappers on a plain thread; for the exceptional local
                // rollback-I/O failure, retaining the wrapper is safer than a
                // process-aborting destructor panic. The owning connection is
                // marked unusable either way.
                if self.runtime.is_remote() {
                    self.runtime.drop_transaction(inner);
                } else {
                    std::mem::forget(inner);
                }
                self.connection_health.taint();
                if self.runtime.is_remote() && is_remote_stream_lost(&error) {
                    tracing::debug!(%error, "discarded timed-out remote transaction stream");
                } else {
                    tracing::warn!(%error, "failed to roll back uncommitted database transaction");
                }
            }
        }
    }
}

pub(crate) fn drop_pooled_connection(connection: Connection) {
    if connection.runtime.is_remote() {
        let runtime = connection.runtime.clone();
        runtime.close_connection(connection);
        return;
    }
    if tokio::runtime::Handle::try_current().is_ok() {
        std::thread::scope(|scope| {
            scope
                .spawn(move || drop(connection))
                .join()
                .expect("database connection drop thread panicked")
        });
    } else {
        drop(connection);
    }
}

fn drop_transaction_without_runtime(inner: libsql::Transaction) {
    if tokio::runtime::Handle::try_current().is_ok() {
        std::thread::scope(|scope| {
            scope
                .spawn(move || drop(inner))
                .join()
                .expect("database transaction drop thread panicked")
        });
    } else {
        drop(inner);
    }
}

impl SqlExecutor for Transaction {
    fn execute(&self, sql: &str, params: impl IntoParams + Send) -> Result<usize> {
        require_read_sql(sql)?;
        self.execute_unchecked(sql, params)
    }

    fn execute_bounded(
        &self,
        sql: &str,
        params: impl IntoParams + Send,
        max_growth_bytes: u64,
    ) -> Result<usize> {
        require_mutation_sql(sql)?;
        anyhow::ensure!(
            self.write_state == WriteState::Prepared,
            "write transaction has no mutation receipt or restore fence check"
        );
        self.reserve_growth(max_growth_bytes)?;
        self.execute_unchecked(sql, params)
    }

    fn execute_reclaim_bounded(
        &self,
        sql: &str,
        params: impl IntoParams + Send,
        max_growth_bytes: u64,
    ) -> Result<usize> {
        require_reclaim_sql(sql)?;
        anyhow::ensure!(
            self.write_state == WriteState::Prepared,
            "write transaction has no mutation receipt or restore fence check"
        );
        let limit = self
            .capacity_reservation
            .lock()
            .as_ref()
            .and_then(|r| r.limit.selected())
            .unwrap_or(self.capacity_limits.growth);
        self.reserve_growth_limit(max_growth_bytes, limit)?;
        self.execute_unchecked(sql, params)
    }

    fn query_row_bounded<T, P, F>(
        &self,
        sql: &str,
        params: P,
        max_growth_bytes: u64,
        map: F,
    ) -> Result<T>
    where
        T: Send,
        P: IntoParams + Send,
        F: FnOnce(&Row) -> Result<T> + Send,
    {
        require_mutation_sql(sql)?;
        anyhow::ensure!(
            self.write_state == WriteState::Prepared,
            "write transaction has no mutation receipt or restore fence check"
        );
        self.reserve_growth(max_growth_bytes)?;
        self.query_row_unchecked(sql, params, map)
    }

    fn reserve_growth(&self, max_growth_bytes: u64) -> Result<()> {
        Transaction::reserve_growth(self, max_growth_bytes)
    }

    fn reserve_unsent(&self, sql: &str, max_growth_bytes: u64) -> Result<()> {
        require_mutation_sql(sql)?;
        anyhow::ensure!(
            self.write_state == WriteState::Prepared,
            "write transaction has no mutation receipt or restore fence check"
        );
        Transaction::reserve_growth(self, max_growth_bytes)
    }

    fn is_write_transaction(&self) -> bool {
        self.write_state.allows_write()
    }

    fn capacity_page_size(&self) -> Result<u64> {
        self.capacity_page_size_cached()
    }

    fn query_row<T, P, F>(&self, sql: &str, params: P, map: F) -> Result<T>
    where
        T: Send,
        P: IntoParams + Send,
        F: FnOnce(&Row) -> Result<T> + Send,
    {
        require_read_sql(sql)?;
        self.query_row_unchecked(sql, params, map)
    }

    fn prepare(&self, sql: &str) -> Result<Statement> {
        require_read_sql(sql)?;
        self.prepare_validated_read(sql)
    }

    fn record_config_version(&self, version: u64) {
        self.pending_config_version
            .fetch_max(version, Ordering::SeqCst);
    }

    fn schema_verification_slot(&self) -> Arc<Mutex<Option<SchemaVerification>>> {
        Arc::clone(&self.schema_verification)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn lease_cas_rejects_nonallowlisted_readonly_and_transactional_calls() {
        let mut connection = Connection::open(":memory:").unwrap();
        assert!(
            connection
                .execute_lease_cas("UPDATE meta SET value='bad'", (), Duration::from_secs(10))
                .unwrap_err()
                .to_string()
                .contains("lease CAS mutation refused")
        );
        assert!(
            connection.execute(ACTIVE_BOT_LEASE_CAS, ()).is_err(),
            "general execute must remain read-only"
        );
        connection.set_read_only(true);
        assert!(
            connection
                .execute_lease_cas(ACTIVE_BOT_LEASE_CAS, (), Duration::from_secs(10))
                .unwrap_err()
                .to_string()
                .contains("read-only")
        );
        connection.set_read_only(false);
        connection.execute_batch("BEGIN IMMEDIATE").unwrap();
        assert!(
            connection
                .execute_lease_cas(ACTIVE_BOT_LEASE_CAS, (), Duration::from_secs(10))
                .unwrap_err()
                .to_string()
                .contains("autocommit")
        );
        connection.execute_batch("ROLLBACK").unwrap();
    }

    use super::*;

    #[test]
    fn cached_read_templates_use_current_snapshot_and_parameters() -> Result<()> {
        let conn = Connection::open(":memory:")?;
        conn.execute_batch_bounded(
            "CREATE TABLE counter(value INTEGER); INSERT INTO counter VALUES(1)",
            2_000_000,
        )?;
        for stored in [1i64, 2, 3] {
            conn.execute_bounded("UPDATE counter SET value=?1", params![stored], 2_000_000)?;
            let tx = conn.transaction_primary_snapshot()?;
            for padding in [0, 1, 4096, 0] {
                let sql = format!("SELECT value + ?1 FROM counter{}", " ".repeat(padding));
                for bound in [-2i64, 0, 2] {
                    let values = tx
                        .prepare_read_template(&sql)?
                        .query_map(params![bound], |row| Ok(row.get::<i64>(0)?))?
                        .collect::<Result<Vec<_>>>()?;
                    assert_eq!(values, [stored + bound]);
                }
            }
            assert!(
                tx.prepare_read_template("UPDATE counter SET value=0")
                    .is_err()
            );
            tx.finish_read()?;
        }
        Ok(())
    }

    #[test]
    fn sql_verdict_caches_preserve_fail_closed_classification_across_eviction() {
        // Fill past SQL_KIND_CACHE_CAPACITY and RECLAIM_SQL_CACHE_CAPACITY to
        // exercise FIFO eviction, then verify reads, mutations, reclaims,
        // oversized queries, and invalid/multi-statement SQL keep exact verdicts.
        for i in 0..=SQL_KIND_CACHE_CAPACITY + 8 {
            let read_sql = format!("SELECT {i}");
            assert!(require_read_sql(&read_sql).is_ok());
            assert_eq!(SQL_KIND_CACHE.read().get(&read_sql), Some(SqlKind::Read));
            assert!(require_read_sql(&read_sql).is_ok());
            assert!(require_mutation_sql(&read_sql).is_err());

            let mut_sql = format!("UPDATE counter SET value = {i}");
            assert!(require_mutation_sql(&mut_sql).is_ok());
            assert_eq!(SQL_KIND_CACHE.read().get(&mut_sql), Some(SqlKind::Mutation));
            assert!(require_mutation_sql(&mut_sql).is_ok());
            assert!(require_read_sql(&mut_sql).is_err());
        }
        // FIFO eviction must have evicted the earliest keys while keeping the cap full.
        assert_eq!(SQL_KIND_CACHE.read().entries.len(), SQL_KIND_CACHE_CAPACITY);
        assert!(SQL_KIND_CACHE.read().get("SELECT 0").is_none());
        assert!(require_read_sql("SELECT 0").is_ok());
        assert_eq!(SQL_KIND_CACHE.read().get("SELECT 0"), Some(SqlKind::Read));

        for i in 0..=RECLAIM_SQL_CACHE_CAPACITY + 8 {
            let reclaim_sql = format!("DELETE FROM events WHERE id = {i}");
            assert!(require_reclaim_sql(&reclaim_sql).is_ok());
            assert!(RECLAIM_SQL_CACHE.read().contains(&reclaim_sql));
            assert!(require_reclaim_sql(&reclaim_sql).is_ok());
        }
        assert_eq!(
            RECLAIM_SQL_CACHE.read().entries.len(),
            RECLAIM_SQL_CACHE_CAPACITY
        );
        assert!(
            !RECLAIM_SQL_CACHE
                .read()
                .contains("DELETE FROM events WHERE id = 0")
        );
        assert!(require_reclaim_sql("DELETE FROM events WHERE id = 0").is_ok());
        assert!(
            RECLAIM_SQL_CACHE
                .read()
                .contains("DELETE FROM events WHERE id = 0")
        );

        assert!(require_reclaim_sql("DELETE FROM unapproved_table WHERE id = 1").is_err());
        assert!(require_read_sql("SELECT 1; DELETE FROM events").is_err());
        assert!(require_mutation_sql("UPDATE counter SET value=1; DROP TABLE counter").is_err());
        let oversized_read = format!("SELECT 1{}", " ".repeat(SQL_CACHE_MAX_BYTES + 16));
        assert!(require_read_sql(&oversized_read).is_ok());
        assert!(SQL_KIND_CACHE.read().get(&oversized_read).is_none());
        assert!(require_mutation_sql(&oversized_read).is_err());
    }

    #[test]
    fn read_only_connection_opens_primary_snapshot_and_refuses_primary_write() {
        let mut connection = Connection::open(":memory:").unwrap();
        connection.set_read_only(true);
        // Regression for #469/#478: the primary read path behind WebUI/API
        // lookups must open on a read-only connection instead of failing with
        // "read-only connection cannot start a write transaction".
        let tx = connection
            .transaction_primary_snapshot()
            .expect("primary snapshot must open on a read-only connection");
        assert!(!SqlExecutor::is_write_transaction(&tx));
        let value: i64 = tx.query_row("SELECT 1", (), |r| Ok(r.get(0)?)).unwrap();
        assert_eq!(value, 1);
        tx.finish_read().unwrap();
        // The clearly named write helper keeps the writer-lock refusal, so a
        // read-only token fails closed on writes with an explicit error.
        let error = match connection.transaction_primary_write() {
            Ok(_) => panic!("write helper must refuse a read-only connection"),
            Err(error) => error.to_string(),
        };
        assert!(
            error.contains("read-only connection cannot start a write transaction"),
            "{error}"
        );
    }

    #[test]
    fn primary_statements_are_counted_under_the_opening_code_location() {
        use jmodguard_runtime::resources::{peek_counter, peek_labelled};
        // The probe isolates this connection's counts from other tests that
        // share the process-wide families.
        let probe = Arc::new(StartupProbe::default());
        let mut connection = {
            let _probe = enter_startup_probe(Some(probe.clone()));
            Connection::open(":memory:").unwrap()
        };
        let begins = || {
            PRIMARY_BEGIN_BUCKETS
                .iter()
                .map(|(_, label)| *label)
                .chain([">5s"])
                .map(|label| peek_labelled(PRIMARY_BEGIN_MS, label))
                .sum::<u64>()
        };
        let begins_before = begins();
        let core_before = peek_counter(PRIMARY_STATEMENTS);

        let (tx, line) = (connection.transaction_primary_snapshot().unwrap(), line!());
        let label = format!("db_compat:{line}");
        assert_eq!(probe.primary_statements(&label), 2, "BEGIN and its end");
        let _: i64 = tx.query_row("SELECT 1", (), |r| Ok(r.get(0)?)).unwrap();
        let _: i64 = tx.query_row("SELECT 2", (), |r| Ok(r.get(0)?)).unwrap();
        tx.finish_read().unwrap();
        assert_eq!(probe.primary_statements(&label), 4);
        assert!(peek_counter(PRIMARY_STATEMENTS) >= core_before + 4);
        assert!(begins() > begins_before, "a primary BEGIN latency bucket");

        // A replica-routed read is not primary work.
        let (tx, line) = (connection.transaction_consistent_read().unwrap(), line!());
        tx.finish_read().unwrap();
        assert_eq!(probe.primary_statements(&format!("db_compat:{line}")), 0);

        // Guild-store pools are labelled and totalled separately.
        connection.set_guild_store(true);
        let guild_before = peek_counter(GUILD_PRIMARY_STATEMENTS);
        let (tx, line) = (connection.transaction_primary_write().unwrap(), line!());
        tx.finish_read().unwrap();
        assert_eq!(
            probe.primary_statements(&format!("guild db_compat:{line}")),
            2
        );
        assert_eq!(probe.primary_statements(&format!("db_compat:{line}")), 0);
        assert!(peek_counter(GUILD_PRIMARY_STATEMENTS) >= guild_before + 2);
        assert_eq!(probe.primary_labels().len(), 2);
    }

    #[test]
    fn advisory_read_keeps_the_interactive_budget_not_the_pool_deadline() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let clock = ManualClock::new();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let server = {
            let clock = Arc::clone(&clock);
            std::thread::spawn(move || {
                // The read has started once its request connects. Only the
                // interactive budget then elapses; a read bound to the pool
                // deadline is still waiting when this fixture gives up and
                // closes the socket.
                let (_socket, _) = listener.accept().unwrap();
                clock.advance(INTERACTIVE_READ_BUDGET);
                let _ = release_rx.recv_timeout(Duration::from_secs(30));
            })
        };
        // The bot pool's long operation deadline.
        let runtime = DbRuntime::with_operation_timeout(Some(Duration::from_secs(75))).unwrap();
        runtime.install_manual_clock(Some(clock));
        let connector = crate::remote_https::https_connector();
        let database = runtime
            .block_on(
                libsql::Builder::new_remote(format!("http://{address}"), "test-token".into())
                    .connector(connector)
                    .build(),
            )
            .unwrap();
        let connection = Connection::from_database(Arc::new(database), runtime).unwrap();
        let error = connection
            .query_row_advisory("SELECT 1", (), |row| Ok(row.get::<i64>(0)?))
            .expect_err("a stalled advisory read must time out");
        let _ = release_tx.send(());
        server.join().unwrap();
        assert!(is_database_operation_timeout(&error), "{error:#}");
        assert!(
            error
                .to_string()
                .contains(&format!("{INTERACTIVE_READ_BUDGET:?}")),
            "{error:#}"
        );
    }

    #[test]
    fn primary_begin_latency_uses_coarse_buckets() {
        assert_eq!(primary_begin_bucket(Duration::from_millis(3)), "<=10ms");
        assert_eq!(primary_begin_bucket(Duration::from_millis(50)), "<=50ms");
        assert_eq!(primary_begin_bucket(Duration::from_millis(900)), "<=1s");
        assert_eq!(primary_begin_bucket(Duration::from_secs(6)), ">5s");
    }

    #[test]
    fn manual_deadline_starts_before_the_operation_is_polled() {
        let timeout = Duration::from_millis(300);
        let runtime = DbRuntime::with_operation_timeout(Some(timeout)).unwrap();
        let clock = ManualClock::new();
        runtime.install_manual_clock(Some(Arc::clone(&clock)));
        let mut first_poll = true;
        let operation = std::future::poll_fn(|cx| {
            if first_poll {
                first_poll = false;
                // Reproduce the test thread advancing time after HTTP work
                // starts but before the select polls its deadline branch.
                clock.advance(timeout);
                cx.waker().wake_by_ref();
                std::task::Poll::Pending
            } else {
                std::task::Poll::Ready(Ok::<_, anyhow::Error>(()))
            }
        });
        let error = runtime
            .block_on_database("delayed operation", operation)
            .expect_err("the deadline must expire on the first poll");
        assert!(is_database_operation_timeout(&error), "{error:#}");
    }

    #[test]
    fn read_classifier_refuses_explained_side_effects() {
        for sql in [
            "EXPLAIN PRAGMA writable_schema=ON",
            "EXPLAIN QUERY PLAN PRAGMA max_page_count=1",
            "EXPLAIN CREATE TABLE surprise(id INTEGER)",
            "PRAGMA writable_schema=ON",
            "WITH row AS (SELECT 1) DELETE FROM meta WHERE key='x'",
        ] {
            assert!(require_read_sql(sql).is_err(), "accepted {sql}");
        }
        for sql in [
            "EXPLAIN SELECT * FROM meta",
            "EXPLAIN QUERY PLAN DELETE FROM meta WHERE key='x'",
            "PRAGMA page_count",
        ] {
            assert!(require_read_sql(sql).is_ok(), "rejected {sql}");
        }
    }

    #[test]
    fn bounded_batch_rejects_unreviewed_pragmas() {
        for sql in [
            "PRAGMA max_page_count=1",
            "PRAGMA writable_schema=ON",
            "PRAGMA page_size=65536",
            "PRAGMA foreign_keys=OFF",
            "PRAGMA user_version=1; PRAGMA max_page_count=1",
        ] {
            assert!(batch_kind(sql).is_err(), "accepted {sql}");
        }
        assert!(batch_kind("PRAGMA user_version=1").unwrap());
    }

    #[test]
    fn understated_indexed_insert_rolls_back_at_precommit() {
        let path = std::env::temp_dir().join(format!(
            "jmodguard_capacity_under_{:032x}.db",
            rand::random::<u128>()
        ));
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch_bounded("CREATE TABLE items(id INTEGER PRIMARY KEY, body BLOB NOT NULL); CREATE INDEX items_body ON items(body)", 2_000_000).unwrap();
        let oversized = vec![7_u8; 80_000];
        let error = conn
            .execute_bounded("INSERT INTO items(body) VALUES(?1)", params![oversized], 0)
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("growth exceeded the reserved bound"),
            "{error:#}"
        );
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM items", (), |r| Ok(r.get(0)?))
            .unwrap();
        assert_eq!(count, 0);
        let denied = conn
            .execute_bounded(
                "INSERT INTO items(body) VALUES(?1)",
                params![vec![1_u8; 4]],
                4096,
            )
            .unwrap_err();
        assert!(
            denied.to_string().contains("database growth paused"),
            "{denied:#}"
        );
        let replacement =
            Connection::from_database(Arc::clone(&conn.database), conn.runtime.clone()).unwrap();
        let denied = replacement
            .execute_bounded(
                "INSERT INTO items(body) VALUES(?1)",
                params![vec![1_u8; 4]],
                4096,
            )
            .unwrap_err();
        assert!(
            denied.to_string().contains("database growth paused"),
            "{denied:#}"
        );
        assert_eq!(
            replacement
                .query_row("SELECT COUNT(*) FROM items", (), |r| Ok(r.get::<i64>(0)?))
                .unwrap(),
            0
        );
    }

    #[test]
    fn detected_rebase_understatement_poisoned_before_future_admission() {
        let path = std::env::temp_dir().join(format!(
            "jmodguard_capacity_rebase_{:032x}.db",
            rand::random::<u128>()
        ));
        let mut conn = Connection::open(&path).unwrap();
        conn.execute_batch_bounded("CREATE TABLE items(id INTEGER PRIMARY KEY, body BLOB NOT NULL); CREATE INDEX items_body ON items(body)", 2_000_000).unwrap();
        let initial = crate::capacity::sample(&conn).unwrap().allocated_bytes;
        conn.set_test_capacity_limits(initial + 4096, initial + 8192);
        let tx = conn.transaction_immediate().unwrap();
        tx.execute_bounded(
            "INSERT INTO items(body) VALUES(?1)",
            params![vec![8_u8; 80_000]],
            0,
        )
        .unwrap();
        let error = tx.reserve_growth(8192).unwrap_err();
        assert!(
            error.to_string().contains("transaction is poisoned"),
            "{error:#}"
        );
        assert!(
            tx.reserve_growth(1)
                .unwrap_err()
                .to_string()
                .contains("transaction is poisoned")
        );
        assert!(
            tx.commit()
                .unwrap_err()
                .to_string()
                .contains("transaction is poisoned")
        );
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM items", (), |r| Ok(r.get(0)?))
            .unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn over_growth_stop_rejects_writes_but_allows_bounded_reclaim() {
        let path = std::env::temp_dir().join(format!(
            "jmodguard_capacity_reclaim_{:032x}.db",
            rand::random::<u128>()
        ));
        let mut conn = Connection::open(&path).unwrap();
        conn.execute_batch_bounded("CREATE TABLE meta(key TEXT PRIMARY KEY, value BLOB); INSERT INTO meta VALUES('reclaim',zeroblob(80000))", 2_000_000).unwrap();
        let current = crate::capacity::sample(&conn).unwrap().allocated_bytes;
        conn.set_test_capacity_limits(current - 4096, current + 65_536);
        let denied = conn
            .execute_bounded("INSERT INTO meta VALUES('refused','small')", (), 4096)
            .unwrap_err();
        assert!(
            denied.to_string().contains("capacity budget exhausted"),
            "{denied:#}"
        );
        let still_present: i64 = conn
            .query_row("SELECT COUNT(*) FROM meta WHERE key='reclaim'", (), |r| {
                Ok(r.get(0)?)
            })
            .unwrap();
        assert_eq!(still_present, 1);
        conn.execute_reclaim_bounded("DELETE FROM meta WHERE key='reclaim'", (), 4096)
            .unwrap();
        let remaining: i64 = conn
            .query_row("SELECT COUNT(*) FROM meta", (), |r| Ok(r.get(0)?))
            .unwrap();
        assert_eq!(remaining, 0);
    }

    #[test]
    fn independent_writers_cannot_both_reserve_the_last_growth_budget() {
        let path = std::env::temp_dir().join(format!(
            "jmodguard_capacity_race_{:032x}.db",
            rand::random::<u128>()
        ));
        let setup = Connection::open(&path).unwrap();
        setup
            .execute_batch_bounded(
                "CREATE TABLE items(id INTEGER PRIMARY KEY, body BLOB NOT NULL)",
                2_000_000,
            )
            .unwrap();
        let initial = crate::capacity::sample(&setup).unwrap().allocated_bytes;
        drop(setup);
        let growth = initial + 131_072;
        let barrier = std::sync::Barrier::new(2);
        let outcomes = std::thread::scope(|scope| {
            let tasks: Vec<_> = (0..2)
                .map(|_| {
                    let path = path.clone();
                    let barrier = &barrier;
                    scope.spawn(move || {
                        let mut conn = Connection::open(&path).unwrap();
                        conn.set_test_capacity_limits(growth, growth + 131_072);
                        conn.execute_batch("PRAGMA busy_timeout=5000").unwrap();
                        barrier.wait();
                        conn.execute_bounded(
                            "INSERT INTO items(body) VALUES(?1)",
                            params![vec![9_u8; 65_536]],
                            131_072,
                        )
                    })
                })
                .collect();
            tasks
                .into_iter()
                .map(|task| task.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert_eq!(
            outcomes.iter().filter(|outcome| outcome.is_ok()).count(),
            1,
            "{outcomes:?}"
        );
        assert!(
            outcomes.iter().any(|outcome| outcome
                .as_ref()
                .is_err_and(|error| error.to_string().contains("capacity budget exhausted"))),
            "{outcomes:?}"
        );
        let conn = Connection::open(&path).unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM items", (), |r| Ok(r.get(0)?))
            .unwrap();
        assert_eq!(count, 1);
        assert!(crate::capacity::sample(&conn).unwrap().allocated_bytes <= growth);
    }

    /// The batched commit guards fail only because SQLite raises on this
    /// path and names it. A SQLite that returned NULL instead would let every
    /// guard pass, so pin both halves on the bundled version.
    #[test]
    fn commit_guard_abort_raises_and_names_its_marker() {
        let connection = Connection::open(":memory:").unwrap();
        let guard = |condition: u8| {
            format!(
                "SELECT CASE WHEN {condition} THEN 1 ELSE json_set('{{}}','{COMMIT_CHECK_MARKER}',1) END"
            )
        };
        let passed: i64 = connection
            .query_row(&guard(1), (), |row| Ok(row.get(0)?))
            .unwrap();
        assert_eq!(passed, 1);
        let error = connection
            .query_row(&guard(0), (), |row| Ok(row.get::<i64>(0)?))
            .unwrap_err();
        assert!(
            format!("{error:#}").contains(&format!("bad JSON path: '{COMMIT_CHECK_MARKER}'")),
            "{error:#}"
        );
    }

    #[test]
    fn receipt_insert_statement_checks_restore_fence_atomically() {
        let path = std::env::temp_dir().join(format!(
            "jmodguard_receipt_statement_{:032x}.db",
            rand::random::<u128>()
        ));
        // Exercise the remote deadline/error-context path against real SQLite
        // SQL semantics, including guild stores that have no core meta table.
        let runtime = DbRuntime::with_operation_timeout(Some(Duration::from_secs(3))).unwrap();
        let database = runtime
            .block_on(libsql::Builder::new_local(path.clone()).build())
            .unwrap();
        let connection = Connection::from_database(Arc::new(database), runtime.clone()).unwrap();
        connection
            .execute_batch_bounded(
                "CREATE TABLE meta(key TEXT PRIMARY KEY,value TEXT NOT NULL);
                 CREATE TABLE mutation_receipts(
                   receipt_id TEXT PRIMARY KEY,
                   created_at INTEGER NOT NULL
                 );
                 INSERT INTO meta(key,value) VALUES('restore_fence','0');",
                64_000_000,
            )
            .unwrap();

        let mut tx = connection.transaction_primary_write().unwrap();
        tx.insert_remote_mutation_receipt("receipt").unwrap();
        tx.commit().unwrap();

        connection
            .execute_batch_bounded(
                "UPDATE meta SET value='1' WHERE key='restore_fence'",
                4_000_000,
            )
            .unwrap();
        let mut tx = connection.transaction_primary_write().unwrap();
        let error = tx.insert_remote_mutation_receipt("blocked").unwrap_err();
        assert!(error.downcast_ref::<QueryReturnedNoRows>().is_some());
        tx.finish_read().unwrap();

        connection
            .execute_batch_bounded("DROP TABLE meta", 4_000_000)
            .unwrap();
        let mut tx = connection.transaction_primary_write().unwrap();
        tx.insert_remote_mutation_receipt("guild-receipt").unwrap();
        tx.commit().unwrap();

        drop(connection);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    #[test]
    fn connection_execute_batch_allows_transaction_control_only() {
        let path = std::env::temp_dir().join(format!(
            "db_compat_tx_batch_{:032x}",
            rand::random::<u128>()
        ));
        let connection = Connection::open(&path).unwrap();
        connection.execute_batch("BEGIN EXCLUSIVE").unwrap();
        connection.execute_batch("COMMIT").unwrap();
        assert!(
            connection
                .execute_batch("CREATE TABLE refused(a INTEGER)")
                .is_err()
        );
        drop(connection);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    #[test]
    fn remote_database_call_has_a_deadline() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (release_tx, release_rx) = mpsc::channel();
        let server = std::thread::spawn(move || {
            let (_socket, _) = listener.accept().unwrap();
            let _ = release_rx.recv();
        });

        let runtime = DbRuntime::with_operation_timeout(Some(Duration::from_millis(100))).unwrap();
        let connector = crate::remote_https::https_connector();
        let database = runtime
            .block_on(
                libsql::Builder::new_remote(format!("http://{address}"), "test-token".into())
                    .connector(connector)
                    .build(),
            )
            .unwrap();
        let connection = database.connect().unwrap();
        let error = runtime
            .block_on_database("execute", connection.execute("SELECT 1", ()))
            .expect_err("blackholed remote request must time out");
        assert!(
            is_database_operation_timeout(&error),
            "unexpected: {error:#}"
        );
        assert!(error.to_string().contains("100ms"), "unexpected: {error:#}");

        release_tx.send(()).unwrap();
        server.join().unwrap();
    }

    #[test]
    fn capture_reads_allow_writers_and_stale_promotion_cannot_overwrite_them() {
        let path = std::env::temp_dir().join(format!(
            "capture_upgrade_{:032x}.db",
            rand::random::<u128>()
        ));
        let reader = Connection::open(&path).unwrap();
        reader.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
        reader
            .execute_batch_bounded(
                "CREATE TABLE counter(value INTEGER); INSERT INTO counter VALUES(1)",
                1_000_000,
            )
            .unwrap();
        let writer = Connection::open(&path).unwrap();
        let deadline = reader
            .runtime
            .capture_write_deadline()
            .for_runtime(&reader.runtime)
            .unwrap();
        let mut capture = reader
            .transaction_capture_with_deadline(deadline, false)
            .unwrap();
        let before: i64 = capture
            .query_row("SELECT value FROM counter", (), |r| Ok(r.get(0)?))
            .unwrap();
        assert_eq!(before, 1);
        // Another writer completes while the capture read transaction is open.
        writer
            .execute_bounded("UPDATE counter SET value=2", (), 1_000_000)
            .unwrap();
        capture.ensure_mutation_receipt().unwrap();
        let error = capture
            .execute_bounded(
                "UPDATE counter SET value=?1",
                params![before + 10],
                1_000_000,
            )
            .unwrap_err();
        assert!(error.chain().any(|e| matches!(e.downcast_ref::<libsql::Error>(), Some(libsql::Error::SqliteFailure(code, _)) if code & 0xff == 5)), "{error:#}");
        drop(capture);
        let retry = reader.transaction_immediate().unwrap();
        let fresh: i64 = retry
            .query_row("SELECT value FROM counter", (), |r| Ok(r.get(0)?))
            .unwrap();
        assert_eq!(fresh, 2);
        retry
            .execute_bounded(
                "UPDATE counter SET value=?1",
                params![fresh + 10],
                1_000_000,
            )
            .unwrap();
        retry.commit().unwrap();
        assert_eq!(
            reader
                .query_row("SELECT value FROM counter", (), |r| Ok(r.get::<i64>(0)?))
                .unwrap(),
            12
        );
        drop(reader);
        drop(writer);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    #[test]
    fn primary_snapshot_does_not_wait_on_a_held_write_lock() {
        let path = std::env::temp_dir().join(format!(
            "jmodguard_snapshot_lock_{:032x}.db",
            rand::random::<u128>()
        ));
        let writer = Connection::open(&path).unwrap();
        writer
            .execute_batch("PRAGMA busy_timeout=5000; PRAGMA journal_mode=WAL;")
            .unwrap();
        let held = writer.transaction_immediate().unwrap();
        let reader = Connection::open(&path).unwrap();
        reader.execute_batch("PRAGMA busy_timeout=5000;").unwrap();
        // This thread holds the write lock until the end of the test, so a
        // snapshot that waited for it could only fail with a busy error.
        let snapshot = reader.transaction_primary_snapshot().unwrap();
        let value: i64 = snapshot
            .query_row("SELECT 1", (), |row| Ok(row.get(0)?))
            .unwrap();
        assert!(!SqlExecutor::is_write_transaction(&snapshot));
        snapshot.finish_read().unwrap();
        assert_eq!(value, 1);
        let consistent = reader.transaction_consistent_read().unwrap();
        let consistent_value: i64 = consistent
            .query_row("SELECT 1", (), |row| Ok(row.get(0)?))
            .unwrap();
        assert_eq!(consistent_value, 1);
        assert!(!SqlExecutor::is_write_transaction(&consistent));
        consistent.finish_read().unwrap();
        let mut refused = reader.transaction_primary_snapshot().unwrap();
        assert!(
            refused
                .ensure_mutation_receipt()
                .unwrap_err()
                .to_string()
                .contains("write lock")
        );
        refused.finish_read().unwrap();
        held.commit().unwrap();
        drop(reader);
        drop(writer);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    #[test]
    fn hrana_transaction_timeout_is_a_retryable_interactive_timeout() {
        let timeout = anyhow::anyhow!(
            "Hrana: `cursor error`: `error at step 0: (error code: TRANSACTION_TIMEOUT) `Transaction timed out``"
        );
        assert!(is_remote_interactive_timeout(&timeout));
        assert!(!is_database_operation_timeout(&timeout));
        let rollback = anyhow::anyhow!(
            "Hrana: `api error: `SQLite error: cannot rollback - no transaction is active``"
        );
        assert!(is_remote_interactive_timeout(&rollback));
        assert!(remote_read_rollback_is_complete(&rollback));
        assert!(!is_remote_interactive_timeout(&anyhow::anyhow!(
            "database is locked"
        )));
        let client_deadline =
            database_operation_timed_out("commit transaction", Duration::from_secs(5));
        assert!(
            client_deadline
                .to_string()
                .to_ascii_lowercase()
                .contains("transaction timed out"),
            "the client deadline text overlaps the provider phrase: {client_deadline}"
        );
        assert!(is_database_operation_timeout(&client_deadline));
        assert!(
            !is_remote_interactive_timeout(&client_deadline),
            "our deadline must not be treated as a dead stream"
        );
        let abandoned = database_caller_abandoned("commit transaction");
        assert!(is_database_operation_timeout(&abandoned));
        assert!(
            !is_remote_interactive_timeout(&abandoned),
            "a caller leaving must not be treated as a dead stream"
        );
    }

    #[test]
    fn smt_db_remote_commit_stream_state_and_cleanup_partition() {
        // Conformance with tests/models/db-remote-commit.smt2:
        // 1. StreamState bitmask monotonicity across all 4 states x 3 error classes.
        let all_states = [
            (StreamState::Open, false, false),
            (StreamState::ClientInterrupted, true, false),
            (StreamState::ProviderClosed, false, true),
            (StreamState::InterruptedAndClosed, true, true),
        ];
        let timeout_err =
            database_operation_timed_out("commit transaction", Duration::from_secs(5));
        let stream_lost_err = anyhow::anyhow!(
            "Hrana: `cursor error`: `error at step 0: (error code: TRANSACTION_TIMEOUT) `Transaction timed out``"
        );
        let ordinary_err = anyhow::anyhow!("database is locked");
        let errors = [
            (&timeout_err, true, false),
            (&stream_lost_err, false, true),
            (&ordinary_err, false, false),
        ];

        for &(initial, ci_before, pc_before) in &all_states {
            for &(err, err_timeout, err_stream_lost) in &errors {
                let stream = TransactionStream(AtomicU8::new(initial as u8));
                stream.note_error(err);
                let after = stream.state();
                let ci_after = matches!(
                    after,
                    StreamState::ClientInterrupted | StreamState::InterruptedAndClosed
                );
                let pc_after = matches!(
                    after,
                    StreamState::ProviderClosed | StreamState::InterruptedAndClosed
                );
                assert_eq!(ci_after, ci_before || err_timeout);
                assert_eq!(pc_after, pc_before || (!err_timeout && err_stream_lost));
                assert!(
                    !ci_before || ci_after,
                    "ClientInterrupted bit must be monotonic"
                );
                assert!(
                    !pc_before || pc_after,
                    "ProviderClosed bit must be monotonic"
                );
                assert_eq!(stream.provider_closed(), pc_after);
            }
        }

        // 2. Cleanup predicate + real Transaction::drop dispatch across
        //    (is_remote, StreamState, WriteState, has_read_deadline).
        let clock = ManualClock::new();
        let now = clock.now();
        for is_remote in [false, true] {
            for &(state, ci_after, pc_after) in &all_states {
                for write_state in [
                    WriteState::Snapshot,
                    WriteState::Unprepared,
                    WriteState::Prepared,
                ] {
                    for has_read_deadline in [false, true] {
                        let conn = Connection::open(":memory:").unwrap();
                        conn.execute_batch_bounded("CREATE TABLE t(x INTEGER)", 2_000_000)
                            .unwrap();
                        let mut tx = conn.transaction_immediate().unwrap();
                        tx.execute_unchecked("INSERT INTO t(x) VALUES(1)", ())
                            .unwrap();
                        tx.runtime.operation_timeout = is_remote.then_some(Duration::from_secs(5));
                        tx.stream = Arc::new(TransactionStream(AtomicU8::new(state as u8)));
                        tx.write_state = write_state;
                        tx.read_deadline =
                            has_read_deadline.then_some(now + Duration::from_secs(5));

                        let allows_write = write_state.allows_write();
                        let expected_prompt = is_remote
                            && ci_after
                            && !pc_after
                            && (allows_write || has_read_deadline);
                        assert_eq!(tx.remote_write_needs_prompt_release(), expected_prompt);
                        assert_eq!(tx.stream.provider_closed(), pc_after);

                        // Drop WITHOUT resetting remote/stream state so Transaction::drop
                        // executes the real dispatch branch.
                        drop(tx);
                        if pc_after {
                            // ProviderClosed always taints the connection without issuing ROLLBACK.
                            assert!(
                                conn.is_tainted(),
                                "ProviderClosed drop must taint connection"
                            );
                        } else {
                            // Non-closed drop runs bounded/prompt/plain ROLLBACK and leaves the
                            // uncommitted write rolled back with an untainted connection.
                            assert!(
                                !conn.is_tainted(),
                                "clean rollback drop must not taint connection"
                            );
                            let rows: i64 = conn
                                .query_row("SELECT COUNT(*) FROM t", (), |r| Ok(r.get(0)?))
                                .unwrap();
                            assert_eq!(
                                rows, 0,
                                "dropped transaction must roll back uncommitted row"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn smt_db_capacity_reservation_reclaim_monotonicity_both_regimes() {
        // Conformance with tests/models/db-capacity-reservation.smt2:
        // Proofs #1 (normal rebase), #4 (reclaim when start > growth_stop),
        // and #5 (reclaim when start <= growth_stop).
        struct TempDb(std::path::PathBuf);
        impl Drop for TempDb {
            fn drop(&mut self) {
                for suffix in ["", "-wal", "-shm"] {
                    let _ = std::fs::remove_file(format!("{}{suffix}", self.0.display()));
                }
            }
        }
        let temp = TempDb(std::env::temp_dir().join(format!(
            "jmodguard_smt_capacity_{:032x}.db",
            rand::random::<u128>()
        )));
        let mut conn = Connection::open(&temp.0).unwrap();
        conn.execute_batch_bounded(
            "CREATE TABLE meta(key TEXT PRIMARY KEY, value BLOB);
             INSERT INTO meta(key, value) VALUES('seed', zeroblob(40000));",
            2_000_000,
        )
        .unwrap();
        let base_bytes = crate::capacity::sample(&conn).unwrap().allocated_bytes;

        // Proof #1: normal rebase branch admits when actual + add <= growth_stop
        // even though initial + reserved + add > growth_stop, and commits <= growth_stop.
        let growth_stop = base_bytes + 32_768;
        let reclaim_stop = growth_stop + 131_072;
        conn.set_test_capacity_limits(growth_stop, reclaim_stop);
        {
            let tx = conn.transaction_immediate().unwrap();
            // Reserve 28 KiB (initial + 28 KiB <= growth_stop), write nothing, then
            // request another 16 KiB so cumulative (44 KiB) exceeds growth_stop while
            // rebased (actual + 16 KiB <= growth_stop) succeeds.
            tx.reserve_growth(28_672).unwrap();
            tx.reserve_growth(16_384).unwrap();
            tx.execute_unchecked(
                "INSERT INTO meta(key, value) VALUES('small', ?1)",
                params![vec![1_u8; 256]],
            )
            .unwrap();
            tx.commit().unwrap();
            assert!(crate::capacity::sample(&conn).unwrap().allocated_bytes <= growth_stop);
        }

        // Proof #5: start_bytes <= growth_stop — reclaim transaction that increases
        // allocation above growth_stop (even while <= reclaim_stop) is rejected.
        let start_below = crate::capacity::sample(&conn).unwrap().allocated_bytes;
        let growth_below = start_below + 8_192;
        let reclaim_below = start_below + 262_144;
        conn.set_test_capacity_limits(growth_below, reclaim_below);
        {
            let mut tx = conn.transaction_primary_write().unwrap();
            tx.prepare_reclaim().unwrap();
            tx.reserve_growth_limit(131_072, reclaim_below).unwrap();
            tx.execute_unchecked(
                "INSERT INTO meta(key, value) VALUES('grow_below', ?1)",
                params![vec![2_u8; 80_000]],
            )
            .unwrap();
            let err = tx.commit().unwrap_err();
            assert!(
                err.to_string()
                    .contains("maintenance transaction increased allocation above growth stop"),
                "expected reclaim monotonicity rejection when start <= growth_stop, got: {err:#}"
            );
        }

        // Proof #4: start_bytes > growth_stop — reclaim transaction that increases
        // allocation above start_bytes (while still <= reclaim_stop) is rejected,
        // whereas keeping final <= start_bytes commits cleanly.
        let start_above = crate::capacity::sample(&conn).unwrap().allocated_bytes;
        let growth_above = start_above - 4_096;
        let reclaim_above = start_above + 262_144;
        conn.set_test_capacity_limits(growth_above, reclaim_above);
        {
            let mut tx = conn.transaction_primary_write().unwrap();
            tx.prepare_reclaim().unwrap();
            tx.reserve_growth_limit(131_072, reclaim_above).unwrap();
            tx.execute_unchecked(
                "INSERT INTO meta(key, value) VALUES('grow_above', ?1)",
                params![vec![3_u8; 80_000]],
            )
            .unwrap();
            let err = tx.commit().unwrap_err();
            assert!(
                err.to_string()
                    .contains("maintenance transaction increased allocation above growth stop"),
                "expected reclaim monotonicity rejection when start > growth_stop, got: {err:#}"
            );
        }
        {
            let mut tx = conn.transaction_primary_write().unwrap();
            tx.prepare_reclaim().unwrap();
            tx.execute_reclaim_bounded("DELETE FROM meta WHERE key='seed'", (), 4096)
                .unwrap();
            tx.commit().unwrap();
            assert!(crate::capacity::sample(&conn).unwrap().allocated_bytes <= start_above);
        }
    }

    #[test]
    fn smt_read_templates_and_deadlines_cache_and_budget_conservation() {
        // Conformance with tests/models/read-templates-and-deadlines.smt2:
        // 1. Standalone SqlKindCache preserves cap <= 512, evicts oldest entries
        //    in strict FIFO order, and matches live sql_kind(sql) for every
        //    retained slot; production cached_sql_kind rejects invalid SQL
        //    without caching it.
        let mut cache = SqlKindCache::new();
        let overflow = 64_usize;
        let total = SQL_KIND_CACHE_CAPACITY + overflow;
        let mut inserted = Vec::with_capacity(total);
        for i in 0..total {
            let sql = match i % 4 {
                0 => format!("SELECT {i}"),
                1 => format!("INSERT INTO t(x) VALUES({i})"),
                2 => format!("CREATE TABLE t_{i}(x INTEGER)"),
                _ => format!("PRAGMA table_info(t_{i})"),
            };
            let parsed = sql_kind(&sql).expect("valid SQL must parse");
            cache.insert(&sql, parsed);
            inserted.push((sql.clone(), parsed));
            assert!(cache.entries.len() <= SQL_KIND_CACHE_CAPACITY);
            assert_eq!(cache.entries.len(), cache.order.len());
            assert_eq!(cache.get(&sql), Some(parsed));
        }
        assert_eq!(cache.entries.len(), SQL_KIND_CACHE_CAPACITY);
        for (evicted_sql, _) in &inserted[..overflow] {
            assert_eq!(
                cache.get(evicted_sql),
                None,
                "FIFO eviction must remove oldest entry {evicted_sql}"
            );
        }
        for (retained_sql, expected_kind) in &inserted[overflow..] {
            assert_eq!(cache.get(retained_sql), Some(*expected_kind));
            assert_eq!(
                sql_kind(retained_sql).expect("cached SQL must stay valid"),
                *expected_kind
            );
        }

        // Production cache path must reject invalid/multi-statement SQL without inserting it.
        for bad_sql in [
            "SELECT 1; DELETE FROM smt_bad_cache_probe",
            "SELECT FROM WHERE smt_syntax_error",
            "   ",
        ] {
            assert!(cached_sql_kind(bad_sql).is_err());
            assert_eq!(SQL_KIND_CACHE.read().get(bad_sql), None);
        }

        // 2. Splitting a fixed write deadline across read -> promotion -> write
        //    never creates additional time: once the original deadline expires,
        //    end_capture_read() rejects promotion instead of resetting the budget.
        let clock = ManualClock::new();
        let runtime = DbRuntime::with_operation_timeout(Some(Duration::from_secs(10))).unwrap();
        *runtime.manual_clock.lock() = Some(Arc::clone(&clock));
        let budget = Duration::from_secs(10);
        let deadline = clock.now() + budget;

        let conn = Connection::open(":memory:").unwrap();
        let mut tx = conn.transaction_immediate().unwrap();
        tx.runtime = runtime.clone();
        tx.write_deadline = Some(deadline);
        tx.read_deadline = Some(deadline);

        // Before budget is spent (spent = 6s < 10s), remaining == 4s and promotion succeeds.
        clock.advance(Duration::from_secs(6));
        let remaining = runtime
            .remaining_until("promote capture transaction", deadline)
            .unwrap();
        assert_eq!(remaining, Duration::from_secs(4));
        tx.end_capture_read().unwrap();
        assert!(tx.read_deadline.is_none());
        assert_eq!(tx.write_deadline, Some(deadline));

        // After another 4s (total spent + elapsed == 10s == budget), the kept
        // original deadline is exhausted and end_capture_read() rejects promotion.
        clock.advance(Duration::from_secs(4));
        assert!(
            runtime
                .remaining_until("post-promotion write", tx.write_deadline.unwrap())
                .is_err()
        );
        let err = tx.end_capture_read().unwrap_err();
        assert!(
            is_database_operation_timeout(&err),
            "expired promotion must fail with timeout: {err:#}"
        );
        tx.runtime.operation_timeout = None;
        drop(tx);
    }
}
