//! Separate guild-store identity, tenant data and coordinated live erasure.
use super::guild_stores::{GuildPlacement, StoreId, StorePolicy, StoreRegistration};
use super::write_budget::BoundedWrites;
use super::*;
use crate::db_compat::SqlRead;

pub const GUILD_SCHEMA_FAMILY: &str = "jmodguard-guild-1";
const FAMILY: &str = GUILD_SCHEMA_FAMILY;
pub const SCHEMA_VERSION: i64 = match i64::from_str_radix(
    include_str!("../../migrations/guild/current_version.txt").trim_ascii(),
    10,
) {
    Ok(version) if version > 0 => version,
    _ => panic!("guild schema version must be a positive integer"),
};
const VERSION: i64 = SCHEMA_VERSION;
const BASELINE_SCHEMA: &str = include_str!("../../migrations/guild/0016_baseline.sql");
const MEMBER_GAP_AUTO_CLEAR_SCHEMA: &str =
    include_str!("../../migrations/guild/0017_member_gap_auto_clear.sql");
const ACCESS_ROLES_SCHEMA: &str = include_str!("../../migrations/guild/0018_access_roles.sql");
const SERVER_NAMES_SCHEMA: &str = include_str!("../../migrations/guild/0019_server_names.sql");
const CASE_LIST_SCHEMA: &str = include_str!("../../migrations/guild/0020_case_list_orders.sql");
const MEMBER_LIST_SCHEMA: &str = include_str!("../../migrations/guild/0021_member_list_orders.sql");
const MEMBER_NAME_SCHEMA: &str =
    include_str!("../../migrations/guild/0022_member_name_sort_key.sql");
const ONBOARDING_TRAP_SCHEMA: &str =
    include_str!("../../migrations/guild/0023_onboarding_trap.sql");
const DELETION_REQUESTS_SCHEMA: &str =
    include_str!("../../migrations/guild/0024_deletion_requests.sql");
const SUBJECT_CASE_DATES_SCHEMA: &str =
    include_str!("../../migrations/guild/0025_subject_case_dates.sql");
// Start the snapshot at the consumer's call site so primary-statement metrics
// keep the operation's file and line when the membership check is shared.
macro_rules! read_active_scope {
    ($store:expr, $scope:expr, $read:expr) => {{
        let scope = $scope;
        $store.check_target(&scope.placement)?;
        let expected = $store.expected.clone();
        $store.with_read_conn(move |conn| {
            let _runtime = conn.enter_local_read_worker();
            let tx = conn.transaction_primary_snapshot()?;
            GuildDataStore::read_active_scope(tx, &expected, &scope, $read)
        })
    }};
}

// Start the write transaction at the consumer's call site so primary-statement
// metrics keep the operation's file and line when the fence and scope checks are shared.
macro_rules! write_fenced_scope {
    ($store:expr, $scope:expr, $write:expr) => {{
        let store = $store;
        let scope = $scope;
        async move {
            let write = store.authorize_guild_write(scope).await?;
            let expected = store.expected.clone();
            write
                .with_write_conn(move |conn, scope| {
                    let tx = conn.transaction_primary_write()?;
                    GuildDataStore::write_verified_scope(tx, &expected, scope, $write)
                })
                .await
        }
    }};
}

macro_rules! write_confirmed_scope {
    ($store:expr, $scope:expr, $write:expr) => {{
        let store = $store;
        let scope = $scope;
        async move {
            let write = store.authorize_guild_write(scope).await?;
            let expected = store.expected.clone();
            let core = store.core.clone();
            write
                .with_write_conn(move |conn, scope| {
                    let tx = conn.transaction_primary_write()?;
                    GuildDataStore::write_confirmed_scope(tx, &core, &expected, scope, $write)
                })
                .await
        }
    }};
}

mod bunny_transfer;
#[cfg(any(test, feature = "test-support"))]
mod historical_schema;
#[cfg(unix)]
pub(crate) use bunny_transfer::*;
mod case_evidence;
pub use case_evidence::*;
mod case_sources;
pub use case_sources::*;
mod case_history;
pub use case_history::*;
mod cases;
pub use cases::*;
mod case_listing;
pub use case_listing::*;
mod deletion_requests;
pub use deletion_requests::*;
mod erasure;
pub(crate) use erasure::ErasureProgress;
mod snapshots;
pub use snapshots::*;
mod member_directory;
pub use member_directory::*;
mod tenant_logs;
pub use tenant_logs::{GuildDataScope, LogChannelSnapshot, TenantDataError};
mod server_names;
pub use server_names::{
    OnboardingTrapSetup, SERVER_CHANNEL_KINDS, ServerChannelName, ServerNames, ServerRoleName,
};
mod tenant_settings;
pub use tenant_settings::{AccessLevel, AccessRole, TenantSettings, access_level_for_roles};

/// Trusted installation connection settings. Never accept these from a guild request.
/// Deliberately has no Debug/Serialize implementation: token and URL may be sensitive.
#[derive(Clone)]
pub struct GuildStoreOptions {
    pub path: PathBuf,
    pub url: String,
    pub token: String,
    pub pool_size: u32,
    /// Readers never take the writer lock. The API sets this when its core pool is read-only.
    pub read_only: bool,
}

mod store_access {
    use super::*;

    /// Keeps the raw pool private so core schema operations and guild-data
    /// submodules cannot open write transactions without first obtaining an
    /// [`UnfencedGuildWrite`] token.
    #[derive(Clone)]
    pub struct GuildDataStore {
        db: Db,
        pub(super) expected: StoreRegistration,
        /// When set, tenant mutations consult core `guild_write_fences` before writing.
        pub(super) core: Option<Db>,
    }

    /// Read-only view of a primary snapshot transaction.
    ///
    /// Implements [`SqlRead`] but intentionally omits [`SqlExecutor`], all
    /// mutation methods, and `commit`, so read closures cannot accidentally
    /// execute or commit writes at compile time.
    pub(super) struct GuildReadTx {
        tx: crate::db_compat::Transaction,
    }

    impl GuildReadTx {
        pub(super) fn query_row<T, P, F>(&self, sql: &str, params: P, map: F) -> Result<T>
        where
            T: Send,
            P: libsql::params::IntoParams + Send,
            F: FnOnce(&crate::db_compat::Row) -> Result<T> + Send,
        {
            self.tx.query_row(sql, params, map)
        }

        pub(super) fn prepare(&self, sql: &str) -> Result<crate::db_compat::Statement> {
            self.tx.prepare(sql)
        }

        pub(super) fn prepare_read_template(
            &self,
            sql: &str,
        ) -> Result<crate::db_compat::Statement> {
            self.tx.prepare_read_template(sql)
        }

        pub(super) fn finish_read(self) -> Result<()> {
            self.tx.finish_read()
        }
    }

    impl SqlRead for GuildReadTx {
        fn is_write_transaction(&self) -> bool {
            false
        }

        fn query_row<T, P, F>(&self, sql: &str, params: P, map: F) -> Result<T>
        where
            T: Send,
            P: libsql::params::IntoParams + Send,
            F: FnOnce(&crate::db_compat::Row) -> Result<T> + Send,
        {
            self.tx.query_row(sql, params, map)
        }

        fn prepare(&self, sql: &str) -> Result<crate::db_compat::Statement> {
            self.tx.prepare(sql)
        }

        fn schema_verification_slot(
            &self,
        ) -> std::sync::Arc<std::sync::Mutex<Option<crate::db_compat::SchemaVerification>>>
        {
            self.tx.schema_verification_slot()
        }
    }

    /// Read-only view of a guild-store connection.
    ///
    /// Deliberately omits write-transaction openers and returns [`GuildReadTx`]
    /// so read paths cannot accidentally escalate to a guild mutation without
    /// checking `guild_write_fences`.
    pub(super) struct GuildReadConn<'conn> {
        conn: &'conn Connection,
    }

    impl GuildReadConn<'_> {
        #[track_caller]
        pub(super) fn transaction_primary_snapshot(&self) -> Result<GuildReadTx> {
            Ok(GuildReadTx {
                tx: self.conn.transaction_primary_snapshot()?,
            })
        }

        pub(super) fn enter_local_read_worker(&self) -> Option<tokio::runtime::EnterGuard<'_>> {
            self.conn.enter_local_read_worker()
        }
    }

    /// Restricted transaction for store-wide snapshot health and TTL/eviction
    /// maintenance (`guild_snapshot_health` and `guild_message_snapshots` only).
    ///
    /// Prevents maintenance helpers from writing to any tenant table.
    pub(super) struct SnapshotMaintenanceTx {
        tx: crate::db_compat::Transaction,
    }

    impl SnapshotMaintenanceTx {
        pub(super) fn capacity_page_size(&self) -> Result<u64> {
            self.tx.capacity_page_size()
        }

        pub(super) fn ensure_mutation_receipt(&mut self) -> Result<()> {
            self.tx.ensure_mutation_receipt()
        }

        pub(super) fn prepare_reclaim(&mut self) -> Result<()> {
            self.tx.prepare_reclaim()
        }

        pub(super) fn execute_health_update_bounded(
            &self,
            sql: &str,
            params: impl libsql::params::IntoParams + Send,
            max_growth_bytes: u64,
        ) -> Result<usize> {
            anyhow::ensure!(
                sql.starts_with("UPDATE guild_snapshot_health "),
                "snapshot maintenance write refused outside guild_snapshot_health"
            );
            self.tx.execute_bounded(sql, params, max_growth_bytes)
        }

        pub(super) fn execute_reclaim_snapshots_bounded(
            &self,
            sql: &str,
            params: impl libsql::params::IntoParams + Send,
            max_growth_bytes: u64,
        ) -> Result<usize> {
            anyhow::ensure!(
                sql.starts_with("DELETE FROM guild_message_snapshots "),
                "snapshot maintenance reclaim refused outside guild_message_snapshots"
            );
            self.tx
                .execute_reclaim_bounded(sql, params, max_growth_bytes)
        }

        pub(super) fn execute_reclaim_health_bounded(
            &self,
            sql: &str,
            params: impl libsql::params::IntoParams + Send,
            max_growth_bytes: u64,
        ) -> Result<usize> {
            anyhow::ensure!(
                sql.starts_with("UPDATE guild_snapshot_health "),
                "snapshot maintenance metadata update refused outside guild_snapshot_health"
            );
            self.tx
                .execute_reclaim_metadata_bounded(sql, params, max_growth_bytes)
        }

        pub(super) fn finish_read(self) -> Result<()> {
            self.tx.finish_read()
        }

        pub(super) fn commit(self) -> Result<()> {
            self.tx.commit()
        }
    }

    impl SqlRead for SnapshotMaintenanceTx {
        fn is_write_transaction(&self) -> bool {
            self.tx.is_write_transaction()
        }

        fn query_row<T, P, F>(&self, sql: &str, params: P, map: F) -> Result<T>
        where
            T: Send,
            P: libsql::params::IntoParams + Send,
            F: FnOnce(&crate::db_compat::Row) -> Result<T> + Send,
        {
            self.tx.query_row(sql, params, map)
        }

        fn prepare(&self, sql: &str) -> Result<crate::db_compat::Statement> {
            self.tx.prepare(sql)
        }

        fn schema_verification_slot(
            &self,
        ) -> std::sync::Arc<std::sync::Mutex<Option<crate::db_compat::SchemaVerification>>>
        {
            self.tx.schema_verification_slot()
        }
    }

    /// Connection handle restricted to store-wide snapshot health and TTL sweeps.
    pub(super) struct SnapshotMaintenanceConn<'conn> {
        conn: &'conn Connection,
    }

    impl SnapshotMaintenanceConn<'_> {
        #[track_caller]
        pub(super) fn transaction_primary_snapshot(&self) -> Result<GuildReadTx> {
            Ok(GuildReadTx {
                tx: self.conn.transaction_primary_snapshot()?,
            })
        }

        #[track_caller]
        pub(super) fn transaction_primary_write(&self) -> Result<SnapshotMaintenanceTx> {
            Ok(SnapshotMaintenanceTx {
                tx: self.conn.transaction_primary_write()?,
            })
        }
    }

    /// A guild-scoped target whose `guild_id` is checked against core
    /// `guild_write_fences` before being moved into an [`UnfencedGuildWrite`].
    pub(super) trait GuildWriteTarget: Send + 'static {
        fn target_guild_id(&self) -> i64;
    }

    impl GuildWriteTarget for GuildDataScope {
        fn target_guild_id(&self) -> i64 {
            self.guild_id()
        }
    }

    impl GuildWriteTarget for GuildPlacement {
        fn target_guild_id(&self) -> i64 {
            self.guild_id()
        }
    }

    /// Capability proving that `target.target_guild_id()` passed the fast core
    /// `guild_write_fences` check before opening a guild-store write transaction.
    ///
    /// Owns `target` and hands that exact verified target into the write
    /// closure, preventing a caller from authorizing one guild and writing
    /// another. Every guild write transaction additionally checks
    /// `guild_local_write_fence` under the guild store's writer lock, closing
    /// the race window against `publish_guild_write_fence` (which writes
    /// `guild_local_write_fence` before the core fence row). Constructible only
    /// via [`GuildDataStore::authorize_guild_write`].
    pub(super) struct UnfencedGuildWrite<'store, T: GuildWriteTarget> {
        store: &'store GuildDataStore,
        target: T,
    }

    impl<T: GuildWriteTarget> UnfencedGuildWrite<'_, T> {
        pub(super) async fn with_write_conn<R, F>(self, f: F) -> Result<R>
        where
            F: FnOnce(&mut Connection, T) -> Result<R> + Send + 'static,
            R: Send + 'static,
        {
            let target = self.target;
            self.store.db.with_conn(move |conn| f(conn, target)).await
        }

        pub(super) async fn with_capture<R, F>(self, operation: F) -> Result<R>
        where
            T: Sync,
            R: Send + 'static,
            F: Fn(crate::db_compat::Transaction, &T) -> Result<R> + Send + Sync + 'static,
        {
            let deadline = self.store.db.capture_write_deadline();
            let target = std::sync::Arc::new(self.target);
            let operation = std::sync::Arc::new(operation);
            let first = operation.clone();
            let first_target = target.clone();
            match self
                .store
                .db
                .with_conn_before(deadline, move |conn| {
                    first(conn.transaction_capture(false)?, &first_target)
                })
                .await
            {
                Err(error) if crate::db_compat::is_database_busy(&error) => {
                    // The failed transaction was rolled back before checkout
                    // returned. Re-read everything under the existing writer path
                    // once, instead of repeatedly trying to promote stale reads.
                    self.store
                        .db
                        .with_conn_before(deadline, move |conn| {
                            operation(conn.transaction_capture(true)?, &target)
                        })
                        .await
                }
                result => result,
            }
        }
    }

    impl GuildDataStore {
        pub(super) fn from_parts(db: Db, expected: StoreRegistration) -> Self {
            Self {
                db,
                expected,
                core: None,
            }
        }

        #[cfg(test)]
        pub(super) fn from_parts_for_test(
            db: Db,
            expected: StoreRegistration,
            core: Option<Db>,
        ) -> Self {
            Self { db, expected, core }
        }

        #[cfg(test)]
        pub(super) fn test_db(&self) -> &Db {
            &self.db
        }

        #[cfg(test)]
        pub(super) fn test_db_mut(&mut self) -> &mut Db {
            &mut self.db
        }

        pub(super) fn db_path(&self) -> &std::path::Path {
            self.db.path()
        }

        pub fn capacity_runtime_status(&self) -> crate::db::CapacityRuntimeStatus {
            self.db.capacity_runtime_status()
        }

        /// Whole-store usage, measured on the store primary with identity verification.
        pub async fn measure_usage(
            &self,
            details: bool,
        ) -> Result<crate::db::usage::DatabaseUsage> {
            crate::db::usage::measure_database_usage(&self.db, details, Some(self.expected.clone()))
                .await
        }

        /// Bot/API tenant runtimes attach the core database so persisted write fences fail closed on
        /// guild-store mutations, not only at `TenantRuntime::live` handle acquisition.
        ///
        /// When the core pool has an armed writer, every guild mutation commit re-reads the core
        /// `active_bot_lease` row in fresh primary snapshots, releasing core before
        /// the guild commit. The guild transaction also requires `guild_writer_epoch` to equal the
        /// generation captured at connection checkout. The epoch is the per-store handover
        /// boundary: a transaction may finish after its final core probe, before a replacement
        /// can acquire the guild writer lock and advance the epoch. Core lease loss is not
        /// instantaneous revocation across databases. An empty owner slot skips the core probe;
        /// any captured generation still has to match the guild epoch.
        pub fn with_core_write_fence(self, core: Db) -> Self {
            self.db.follow_writer_generation(&core);
            let probe_core = core.clone();
            self.db
                .install_commit_lease_probe(std::sync::Arc::new(move |commit| {
                    Self::confirm_core_writer_lease(&probe_core, commit)
                }));
            Self {
                core: Some(core),
                ..self
            }
        }

        /// Raise this store's epoch to `generation` when the stored value is absent or lower.
        /// A higher stored value is left unchanged and reported as a lost lease.
        /// The writer lock orders this raise after any in-flight guild write. Once the
        /// raise commits, old-generation writes fail their transactional epoch check.
        pub async fn raise_writer_epoch(&self, generation: i64) -> Result<()> {
            anyhow::ensure!(generation > 0, "active bot generation is corrupt");
            self.db
                .with_conn(move |conn| {
                    let mut tx = conn.transaction_primary_write()?;
                    let stored: Option<i64> = tx
                        .query_row(
                            "SELECT generation FROM guild_writer_epoch WHERE singleton=1",
                            (),
                            |row| Ok(row.get(0)?),
                        )
                        .optional()?;
                    if stored == Some(generation) {
                        tx.finish_read()?;
                        return Ok(());
                    }
                    if stored.is_some_and(|value| value > generation) {
                        tx.finish_read()?;
                        return Err(crate::db_compat::ActiveBotLeaseRejected.into());
                    }
                    tx.ensure_mutation_receipt()?;
                    tx.execute_rows(
                        "INSERT INTO guild_writer_epoch(singleton, generation) VALUES(1, ?1)
                         ON CONFLICT(singleton) DO UPDATE SET generation = excluded.generation
                         WHERE guild_writer_epoch.generation < excluded.generation",
                        params![generation],
                        1,
                    )?;
                    let raised: Option<i64> = tx
                        .query_row(
                            "SELECT generation FROM guild_writer_epoch WHERE singleton=1",
                            (),
                            |row| Ok(row.get(0)?),
                        )
                        .optional()?;
                    if raised != Some(generation) {
                        tx.finish_read()?;
                        return Err(crate::db_compat::ActiveBotLeaseRejected.into());
                    }
                    tx.commit()?;
                    Ok(())
                })
                .await
        }

        pub async fn confirm_active_enrollment(&self, scope: GuildDataScope) -> Result<()> {
            let core = self.core.clone();
            self.db
                .with_conn(move |conn| {
                    let tx = conn.transaction_primary_write()?;
                    if let Err(error) = Self::confirm_captured_enrollment(&core, &scope) {
                        tx.finish_read()?;
                        return Err(error);
                    }
                    tx.finish_read()?;
                    Ok(())
                })
                .await
        }

        /// Record the guild-local fence before any core fence row.
        ///
        /// Acquiring the guild writer lock here serializes fence publication
        /// against every guild write transaction, which checks
        /// `guild_local_write_fence` under that same writer lock.
        pub async fn record_local_write_fence(&self, guild: i64, fenced_at_ms: i64) -> Result<()> {
            anyhow::ensure!(guild > 0 && fenced_at_ms > 0, MemberSyncError::Invalid);
            self.db
                .with_conn(move |conn| {
                    let mut tx = conn.transaction_primary_write()?;
                    tx.ensure_mutation_receipt()?;
                    tx.execute_rows(
                        "INSERT INTO guild_local_write_fence(guild_id, fenced_at_ms) VALUES(?1, ?2)
                         ON CONFLICT(guild_id) DO NOTHING",
                        params![guild, fenced_at_ms],
                        1,
                    )?;
                    tx.commit()
                })
                .await
        }

        pub(super) async fn with_read_conn<T, F>(&self, f: F) -> Result<T>
        where
            F: FnOnce(&GuildReadConn<'_>) -> Result<T> + Send + 'static,
            T: Send + 'static,
        {
            self.db
                .with_conn(move |conn| f(&GuildReadConn { conn }))
                .await
        }

        /// Verify `target.target_guild_id()` is not write-fenced in core and
        /// move `target` into the write capability required to open guild-scoped
        /// write transactions.
        pub(super) async fn authorize_guild_write<T: GuildWriteTarget>(
            &self,
            target: T,
        ) -> Result<UnfencedGuildWrite<'_, T>> {
            self.refuse_fenced_guild_write(target.target_guild_id())
                .await?;
            Ok(UnfencedGuildWrite {
                store: self,
                target,
            })
        }

        /// Store-wide snapshot health and TTL/eviction maintenance connection.
        ///
        /// Exposes only [`SnapshotMaintenanceConn`], whose write transaction
        /// refuses SQL outside `guild_snapshot_health` and `guild_message_snapshots`.
        pub(super) async fn with_snapshot_maintenance_conn<T, F>(&self, f: F) -> Result<T>
        where
            F: FnOnce(&SnapshotMaintenanceConn<'_>) -> Result<T> + Send + 'static,
            T: Send + 'static,
        {
            self.db
                .with_conn(move |conn| f(&SnapshotMaintenanceConn { conn }))
                .await
        }

        #[cfg(any(test, feature = "test-support"))]
        pub(super) async fn with_test_write_conn<T, F>(&self, f: F) -> Result<T>
        where
            F: FnOnce(&mut Connection) -> Result<T> + Send + 'static,
            T: Send + 'static,
        {
            self.db.with_conn(f).await
        }
    }
}
pub use store_access::GuildDataStore;
use store_access::GuildReadTx;

#[derive(Debug, thiserror::Error)]
pub enum StoreCheckError {
    #[error("unsupported guild-store schema: {0}")]
    Schema(String),
    #[error("guild-store identity or ownership does not match")]
    Identity,
    #[error("guild placement does not match this store")]
    Placement,
    #[error("guild has no binding in this store")]
    Unbound,
}

impl StoreCheckError {
    /// A schema refusal is deterministic: it repeats on every start until an operator
    /// runs a release that matches the store (one a newer release migrated is never downgraded). A failed read surfaces as itself.
    pub fn is_schema_refusal(error: &anyhow::Error) -> bool {
        matches!(error.downcast_ref::<Self>(), Some(Self::Schema(_)))
    }
}

/// Non-secret identity for operator-facing refusals: never the URL or token.
fn store_label(id: &str, dedicated: Option<i64>) -> String {
    match dedicated {
        None => format!("{id} (shared)"),
        Some(guild_id) => format!("{id} (dedicated to guild {guild_id})"),
    }
}

/// Runs before the stamped identity row is read, so it names the configured store and
/// advises conditionally. The advice mirrors `GuildSchemaLayout::observed`: only versions
/// from the v0.2.0 baseline through `wanted` are supported.
fn version_mismatch(id: &str, dedicated: Option<i64>, found: i64, wanted: i64) -> StoreCheckError {
    let action = if found > wanted {
        "if a newer jModGuard release migrated the store, run that release or a later one (a store is never downgraded)"
    } else if found >= GUILD_BASELINE_VERSION {
        "if the store is older, start the bot so it migrates the store; otherwise restore the original store"
    } else if found >= 1 {
        "this store predates v0.2.0; upgrade to v0.2.0 first or restore the original store"
    } else {
        "a store with no recognized schema version is never adopted; restore the original store"
    };
    StoreCheckError::Schema(format!(
        "the database configured as store {} is at schema version {found}, but this build expects {wanted}; {action}",
        store_label(id, dedicated)
    ))
}

fn owner(registration: &StoreRegistration) -> Option<i64> {
    match registration.policy() {
        StorePolicy::Shared => None,
        StorePolicy::Dedicated { guild_id } => Some(guild_id),
    }
}

fn read_existing_registration(conn: &impl SqlExecutor) -> Result<Option<StoreRegistration>> {
    let version: i64 = conn.query_row("PRAGMA user_version", (), |r| Ok(r.get(0)?))?;
    let objects: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE name NOT GLOB 'sqlite_*'",
        (),
        |r| Ok(r.get(0)?),
    )?;
    if version == 0 && objects == 0 {
        return Ok(None);
    }
    // Only an absent marker table means "not a guild store". A failed read of an
    // existing marker (a remote timeout, for example) must surface as itself. SQLite resolves
    // table names case-insensitively, so the presence probe does too.
    let marked: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE name='store_identity' COLLATE NOCASE",
        (),
        |r| Ok(r.get(0)?),
    )?;
    anyhow::ensure!(
        marked > 0,
        StoreCheckError::Schema(format!(
            "no store identity marker (user_version {version}, {objects} objects); this is not a jModGuard guild store"
        ))
    );
    let identity = conn
        .query_row(
            "SELECT schema_family,store_id,dedicated_guild_id FROM store_identity WHERE singleton=1",
            (),
            |r| Ok((r.get::<String>(0)?, r.get::<String>(1)?, r.get::<Option<i64>>(2)?)),
        )
        .optional()?;
    let Some((family, id, dedicated)) = identity else {
        return Err(StoreCheckError::Schema(format!(
            "the store identity marker has no identity row (user_version {version}, {objects} objects)"
        ))
        .into());
    };
    // The stored id is not parsed until the family matches, so it is untrusted text here.
    anyhow::ensure!(
        family == FAMILY,
        StoreCheckError::Schema(format!(
            "store {id:?} has schema family {family:?}, expected {FAMILY:?}"
        ))
    );
    let policy = match dedicated {
        None => StorePolicy::Shared,
        Some(guild_id) if guild_id > 0 => StorePolicy::Dedicated { guild_id },
        Some(_) => return Err(StoreCheckError::Identity.into()),
    };
    Ok(Some(StoreRegistration::from_parts(
        StoreId::parse(&id)?,
        policy,
    )))
}

fn verify_identity(conn: &impl SqlRead, expected: &StoreRegistration) -> Result<()> {
    verify_identity_version(conn, expected, VERSION)
}

fn verify_identity_values(
    identity: Option<(String, String, Option<i64>)>,
    expected_store_id: &str,
    expected_dedicated: Option<i64>,
) -> Result<()> {
    let Some((family, id, dedicated)) = identity else {
        return Err(StoreCheckError::Schema(format!(
            "store {} has no identity row",
            store_label(expected_store_id, expected_dedicated)
        ))
        .into());
    };
    anyhow::ensure!(
        family == FAMILY,
        StoreCheckError::Schema(format!(
            "store {} has schema family {family:?}, expected {FAMILY:?}",
            store_label(expected_store_id, expected_dedicated)
        ))
    );
    anyhow::ensure!(
        id == expected_store_id && dedicated == expected_dedicated,
        StoreCheckError::Identity
    );
    Ok(())
}

fn verify_identity_row(
    conn: &impl SqlRead,
    expected_store_id: &str,
    expected_dedicated: Option<i64>,
) -> Result<()> {
    let identity = conn
        .query_row(
            "SELECT schema_family,store_id,dedicated_guild_id FROM store_identity WHERE singleton=1",
            (),
            |r| Ok((r.get::<String>(0)?, r.get::<String>(1)?, r.get::<Option<i64>>(2)?)),
        )
        .optional()?;
    verify_identity_values(identity, expected_store_id, expected_dedicated)
}

fn clear_identity_memo_for_versions(
    slot: &std::sync::Arc<std::sync::Mutex<Option<crate::db_compat::SchemaVerification>>>,
    probe_schema_version: i64,
    probe_user_version: i64,
) {
    let mut guard = slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if matches!(
        guard.as_ref(),
        Some(memo) if memo.schema_version == probe_schema_version
            && memo.user_version == probe_user_version
    ) {
        *guard = None;
    }
}

fn is_missing_schema_object_error(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        let message = cause.to_string().to_ascii_lowercase();
        message.contains("no such table") || message.contains("no such column")
    })
}

fn verify_identity_version(
    conn: &impl SqlRead,
    expected: &StoreRegistration,
    wanted: i64,
) -> Result<()> {
    const PROBE_SQL: &str = "SELECT (SELECT schema_version FROM pragma_schema_version), (SELECT user_version FROM pragma_user_version)";
    const FAST_VERIFY_SQL: &str = "SELECT
        (SELECT schema_version FROM pragma_schema_version),
        (SELECT user_version FROM pragma_user_version),
        (SELECT schema_family FROM store_identity WHERE singleton=1),
        (SELECT store_id FROM store_identity WHERE singleton=1),
        (SELECT dedicated_guild_id FROM store_identity WHERE singleton=1)";
    const CATALOG_SQL: &str = "SELECT (SELECT user_version FROM pragma_user_version), (SELECT schema_version FROM pragma_schema_version), json_group_array(json_array(type,name)) FROM sqlite_master";

    let slot = conn.schema_verification_slot();
    let cached = slot
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    let expected_store_id = expected.id().as_str();
    let expected_dedicated = owner(expected);

    let (probe_schema_version, probe_user_version) = if let Some(memo) = cached
        && memo.user_version == wanted
        && memo.store_id == expected_store_id
        && memo.dedicated_guild_id == expected_dedicated
    {
        match conn.query_row(FAST_VERIFY_SQL, (), |r| {
            let schema_version: i64 = r.get(0)?;
            let user_version: i64 = r.get(1)?;
            let family: Option<String> = r.get(2)?;
            let store_id: Option<String> = r.get(3)?;
            let dedicated: Option<i64> = r.get(4)?;
            Ok((schema_version, user_version, family, store_id, dedicated))
        }) {
            Ok((schema_version, user_version, family, store_id, dedicated))
                if schema_version == memo.schema_version && user_version == memo.user_version =>
            {
                let identity = family.zip(store_id).map(|(f, id)| (f, id, dedicated));
                let hit = verify_identity_values(identity, expected_store_id, expected_dedicated);
                if hit.is_err() {
                    clear_identity_memo_for_versions(&slot, schema_version, user_version);
                }
                return hit;
            }
            Ok((schema_version, user_version, ..)) => (schema_version, user_version),
            Err(error) if is_missing_schema_object_error(&error) => {
                *slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
                conn.query_row(PROBE_SQL, (), |r| Ok((r.get(0)?, r.get(1)?)))?
            }
            Err(error) => return Err(error),
        }
    } else {
        conn.query_row(PROBE_SQL, (), |r| Ok((r.get(0)?, r.get(1)?)))?
    };

    let full = (|| -> Result<()> {
        let (version, schema_version, objects): (i64, i64, String) =
            conn.query_row(CATALOG_SQL, (), |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        anyhow::ensure!(
            version == wanted,
            version_mismatch(expected_store_id, expected_dedicated, version, wanted)
        );
        let objects: std::collections::HashSet<(String, String)> = serde_json::from_str(&objects)?;
        let has = |kind: &str, name: &str| objects.contains(&(kind.to_owned(), name.to_owned()));
        let required: &[(i64, &str, &str)] = &[
            (
                1,
                "table",
                "store_identity guild_bindings mutation_receipts",
            ),
            (
                1,
                "trigger",
                "store_identity_no_replace store_identity_no_update store_identity_no_delete guild_binding_owner guild_binding_no_replace guild_binding_no_update",
            ),
            (2, "table", "guild_memberships guild_log_channels"),
            (
                2,
                "trigger",
                "guild_membership_binding guild_membership_no_replace guild_membership_update guild_log_channel_insert guild_log_channel_update",
            ),
            (3, "table", "guild_cases"),
            (
                3,
                "trigger",
                "guild_case_insert guild_case_update guild_case_delete",
            ),
            (3, "index", "guild_cases_visible"),
            (4, "table", "guild_case_history"),
            (
                4,
                "trigger",
                "guild_case_history_insert guild_case_history_update guild_case_history_delete guild_case_remove_history guild_case_purge_history",
            ),
            (5, "table", "guild_case_sources"),
            (
                5,
                "trigger",
                "guild_case_source_insert guild_case_source_update guild_case_source_delete guild_case_original_source guild_case_purge_sources",
            ),
            (6, "table", "guild_case_evidence"),
            (
                6,
                "index",
                "guild_evidence_parent guild_evidence_work guild_evidence_cancel",
            ),
            (
                6,
                "trigger",
                "guild_evidence_insert guild_evidence_update guild_evidence_delete guild_case_cancel_evidence guild_case_purge_evidence",
            ),
            (7, "table", "guild_bunny_evidence"),
            (7, "index", "guild_bunny_resource"),
            (
                7,
                "trigger",
                "guild_bunny_insert guild_bunny_update guild_bunny_delete guild_bunny_settlement guild_bunny_purge guild_bunny_forget",
            ),
            (8, "table", "guild_tenant_settings"),
            (
                8,
                "trigger",
                "guild_binding_delete guild_tenant_settings_insert guild_tenant_settings_no_replace guild_tenant_settings_update",
            ),
            (9, "table", "guild_message_snapshots guild_snapshot_health"),
            (9, "index", "guild_snapshot_expiry"),
            (
                9,
                "trigger",
                "guild_snapshot_insert guild_snapshot_update guild_snapshot_account_insert guild_snapshot_account_update guild_snapshot_account_delete guild_membership_delete",
            ),
            (
                10,
                "table",
                "guild_member_feature guild_member_seed guild_member_sync guild_member_directory guild_member_stays guild_member_case_index guild_member_pending_bans guild_member_state_observations guild_member_target_checks guild_member_audit_recovery",
            ),
            (13, "table", "guild_member_unresolved_audits"),
            (13, "index", "guild_member_unresolved_audits_user"),
            (
                13,
                "trigger",
                "guild_member_unresolved_audit_insert guild_member_unresolved_audit_update guild_member_unresolved_audit_delete",
            ),
            (15, "table", "guild_local_write_fence guild_writer_epoch"),
            (15, "trigger", "guild_case_settle_retain"),
            (20, "table", "guild_server_names"),
            (
                20,
                "trigger",
                "guild_server_names_insert guild_server_names_update",
            ),
            (
                24,
                "trigger",
                "guild_case_member_visibility_immutable guild_member_case_index_hide_private guild_server_names_clear_onboarding_observation",
            ),
            (25, "table", "guild_deletion_requests guild_erasure_grants"),
            (
                25,
                "index",
                "guild_deletion_requests_state guild_deletion_requests_expiry",
            ),
            (
                25,
                "trigger",
                "guild_deletion_request_insert guild_deletion_request_update guild_erasure_grant_insert",
            ),
            (26, "index", "guild_cases_subject_date"),
        ];
        let missing = |kind: &str, name: &str| {
            StoreCheckError::Schema(format!(
                "store {} at schema version {wanted} is missing {kind} {name}",
                store_label(expected_store_id, expected_dedicated)
            ))
        };
        for (version, kind, names) in required {
            if wanted >= *version
                && let Some(name) = names.split_whitespace().find(|name| !has(kind, name))
            {
                return Err(missing(kind, name).into());
            }
        }
        let binding_delete = if wanted >= 8 {
            "guild_binding_delete"
        } else {
            "guild_binding_no_delete"
        };
        anyhow::ensure!(
            has("trigger", binding_delete),
            missing("trigger", binding_delete)
        );
        if wanted >= 2 {
            let membership_delete = if wanted >= 8 {
                "guild_membership_delete"
            } else {
                "guild_membership_no_delete"
            };
            anyhow::ensure!(
                has("trigger", membership_delete),
                missing("trigger", membership_delete)
            );
        }
        verify_identity_row(conn, expected_store_id, expected_dedicated)?;
        *slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) =
            Some(crate::db_compat::SchemaVerification {
                schema_version,
                user_version: wanted,
                store_id: expected_store_id.to_owned(),
                dedicated_guild_id: expected_dedicated,
            });
        Ok(())
    })();
    if full.is_err() {
        clear_identity_memo_for_versions(&slot, probe_schema_version, probe_user_version);
    }
    full
}

// Layout alone does not prove family or ownership; every path still verifies identity.
#[derive(Clone, Copy, PartialEq, Eq)]
enum GuildSchemaLayout {
    Empty,
    Older(i64),
    Current,
    Unsupported,
}

impl GuildSchemaLayout {
    fn observed(version: i64, objects: i64) -> Self {
        if version == 0 && objects == 0 {
            Self::Empty
        } else if (GUILD_BASELINE_VERSION..VERSION).contains(&version) {
            Self::Older(version)
        } else if version == VERSION {
            Self::Current
        } else {
            Self::Unsupported
        }
    }

    fn needs_write(self, create: bool) -> bool {
        create && matches!(self, Self::Empty | Self::Older(_))
    }
}

fn initialize_store(
    conn: &mut Connection,
    expected: &StoreRegistration,
    create: bool,
) -> Result<()> {
    {
        let tx = conn.transaction_primary_snapshot()?;
        let version: i64 = tx.query_row("PRAGMA user_version", (), |r| Ok(r.get(0)?))?;
        let objects: i64 = tx.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE name NOT GLOB 'sqlite_*'",
            (),
            |r| Ok(r.get(0)?),
        )?;
        let layout = GuildSchemaLayout::observed(version, objects);
        if !layout.needs_write(create) {
            if !create && let GuildSchemaLayout::Older(version) = layout {
                verify_identity_version(&tx, expected, version)?;
                tx.finish_read()?;
                return Err(SchemaNotReady(format!(
                    "guild store schema {version} is older than {VERSION}; waiting for the bot to migrate it"
                ))
                .into());
            }
            verify_identity(&tx, expected)?;
            tx.finish_read()?;
            return Ok(());
        }
        tx.finish_read()?;
    }
    let mut tx = conn.transaction_primary_write()?;
    let version: i64 = tx.query_row("PRAGMA user_version", (), |r| Ok(r.get(0)?))?;
    let objects: i64 = tx.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE name NOT GLOB 'sqlite_*'",
        (),
        |r| Ok(r.get(0)?),
    )?;
    let layout = GuildSchemaLayout::observed(version, objects);
    if create && let GuildSchemaLayout::Older(version) = layout {
        // Verify the old family and expected identity before extending it. No core migration.
        verify_identity_version(&tx, expected, version)?;
        tx.ensure_mutation_receipt()?;
        if version < 18 {
            tx.execute_batch_bounded(MEMBER_GAP_AUTO_CLEAR_SCHEMA, 32_000_000)?;
        }
        if version < 19 {
            tx.execute_batch_bounded(ACCESS_ROLES_SCHEMA, 32_000_000)?;
        }
        if version < 20 {
            tx.execute_batch_bounded(SERVER_NAMES_SCHEMA, 32_000_000)?;
        }
        if version < 21 {
            let live_cases: i64 = tx.query_row(
                "SELECT COUNT(*) FROM guild_cases WHERE deleted=0",
                (),
                |r| Ok(r.get(0)?),
            )?;
            // Each of the five partial indexes stores two 32-byte IDs, a guild ID,
            // an integer or short enum sort key, and a rowid. Allow 256 bytes per
            // entry for record and B-tree page overhead, plus 1 MiB for the DDL.
            let index_bound = (live_cases as u64)
                .saturating_mul(5 * 256)
                .saturating_add(1024 * 1024);
            tx.execute_batch_bounded(CASE_LIST_SCHEMA, index_bound)?;
        }
        if version < 23 {
            let (all, current, banned, previous): (u64, u64, u64, u64) = tx.query_row(
                "SELECT COUNT(*), COUNT(*) FILTER (WHERE is_current=1),
                        COUNT(*) FILTER (WHERE is_banned=1),
                        COUNT(*) FILTER (WHERE ever_banned=1 AND is_banned=0)
                 FROM guild_member_directory",
                (),
                |row| {
                    Ok((
                        row.get::<i64>(0)? as u64,
                        row.get::<i64>(1)? as u64,
                        row.get::<i64>(2)? as u64,
                        row.get::<i64>(3)? as u64,
                    ))
                },
            )?;
            let name_index_entries = all
                .saturating_add(current)
                .saturating_add(banned)
                .saturating_add(previous);
            if version < 22 {
                // Reserve 1 KiB per name and numeric index set, plus 1 MiB for DDL.
                let index_bound = name_index_entries
                    .saturating_mul(1024)
                    .saturating_add(1024 * 1024);
                tx.execute_batch_bounded(MEMBER_LIST_SCHEMA, index_bound)?;
            }
            // Only name indexes are rebuilt. Allow 512 bytes per entry
            // (including names up to 256 bytes and B-tree overhead).
            let name_index_bound = name_index_entries
                .saturating_mul(512)
                .saturating_add(1024 * 1024);
            tx.execute_batch_bounded(MEMBER_NAME_SCHEMA, name_index_bound)?;
        }
        if version < 24 {
            // A draft bot could have installed the full extension under schema 23.
            // Adopt that layout only here, when the versioned upgrade runs.
            let already_installed: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='trigger'
                 AND name='guild_server_names_clear_onboarding_observation')",
                (),
                |row| Ok(row.get(0)?),
            )?;
            if !already_installed {
                tx.execute_batch_bounded(ONBOARDING_TRAP_SCHEMA, 1024 * 1024)?;
            }
        }
        if version < 25 {
            tx.execute_batch_bounded(DELETION_REQUESTS_SCHEMA, 1024 * 1024)?;
        }
        if version < 26 {
            // One scoped index entry per live case. Use the same per-entry
            // allowance as the version 21 indexes, including B-tree overhead.
            let live_cases: i64 = tx.query_row(
                "SELECT COUNT(*) FROM guild_cases WHERE deleted=0",
                (),
                |row| Ok(row.get(0)?),
            )?;
            let index_bound = (live_cases as u64)
                .saturating_mul(256)
                .saturating_add(1024 * 1024);
            tx.execute_batch_bounded(SUBJECT_CASE_DATES_SCHEMA, index_bound)?;
        }
        tx.pragma_update(None, "user_version", VERSION)?;
        verify_identity(&tx, expected)?;
        return tx.commit();
    }
    if !create || layout != GuildSchemaLayout::Empty {
        verify_identity(&tx, expected)?;
        tx.finish_read()?;
        return Ok(());
    }
    tx.execute_batch_bounded(BASELINE_SCHEMA, 32_000_000)?;
    tx.execute_batch_bounded(MEMBER_GAP_AUTO_CLEAR_SCHEMA, 32_000_000)?;
    tx.execute_batch_bounded(ACCESS_ROLES_SCHEMA, 32_000_000)?;
    tx.execute_batch_bounded(SERVER_NAMES_SCHEMA, 32_000_000)?;
    tx.execute_batch_bounded(CASE_LIST_SCHEMA, 32_000_000)?;
    tx.execute_batch_bounded(MEMBER_LIST_SCHEMA, 32_000_000)?;
    tx.execute_batch_bounded(MEMBER_NAME_SCHEMA, 1024 * 1024)?;
    tx.execute_batch_bounded(ONBOARDING_TRAP_SCHEMA, 1024 * 1024)?;
    tx.execute_batch_bounded(DELETION_REQUESTS_SCHEMA, 1024 * 1024)?;
    tx.execute_batch_bounded(SUBJECT_CASE_DATES_SCHEMA, 1024 * 1024)?;
    tx.ensure_mutation_receipt()?;
    tx.execute_rows(
        "INSERT INTO store_identity(singleton,schema_family,store_id,dedicated_guild_id) VALUES(1,?1,?2,?3)",
        params![FAMILY, expected.id().as_str(), owner(expected)],
        1,
    )?;
    tx.pragma_update(None, "user_version", VERSION)?;
    // The receipt table did not exist at transaction start. Verify the complete
    // identity/schema marker on primary if initialization's COMMIT response is lost.
    match tx.commit() {
        Ok(()) => Ok(()),
        Err(error) if is_database_commit_indeterminate(&error) => {
            let check = conn.transaction_primary_write()?;
            verify_identity(&check, expected)?;
            check.finish_read()?;
            Ok(())
        }
        Err(error) => Err(error),
    }
}

impl GuildDataStore {
    /// Run a read against the same primary snapshot that verified the active membership.
    fn read_active_scope<T>(
        tx: GuildReadTx,
        expected: &StoreRegistration,
        scope: &GuildDataScope,
        read: impl FnOnce(&GuildReadTx, &GuildDataScope) -> Result<T>,
    ) -> Result<T> {
        tenant_logs::verify_scope(&tx, expected, scope, true)?;
        let result = read(&tx, scope)?;
        tx.finish_read()?;
        Ok(result)
    }

    /// At startup, initialize an empty store or migrate an older store with
    /// the expected identity. Current stores are verified without a write.
    /// Synchronous like Db::open_with; callers must use a startup/blocking worker.
    pub fn initialize(options: GuildStoreOptions, expected: StoreRegistration) -> Result<Self> {
        Self::connect(options, expected, true)
    }
    /// Verify an existing store without creating its schema or bindings.
    pub fn open(options: GuildStoreOptions, expected: StoreRegistration) -> Result<Self> {
        Self::connect(options, expected, false)
    }

    /// Single-open path for `TenantRuntime`: checks stamped identity on the
    /// same bootstrap connection used for schema initialization/verification
    /// before persistent pragmas (such as `PRAGMA journal_mode=WAL`) run,
    /// avoiding a separate throwaway `DbRuntime` + `libsql::Database` open
    /// without mutating a rejected rollback-journal database.
    pub(crate) fn open_checked(
        options: GuildStoreOptions,
        configured: StoreRegistration,
        create: bool,
        check_empty_allowed: impl FnOnce() -> Result<()>,
    ) -> Result<Self> {
        let opts = DbOpenOptions {
            path: options.path,
            url: options.url,
            token: options.token,
            pool_size: options.pool_size,
            migrate: false,
            read_only: options.read_only,
            default_prefix: String::new(),
            retention_days: 0,
        };
        let resolved_expected = std::cell::RefCell::new(configured.clone());
        let db = Db::open_pool_with_precheck(
            &opts,
            !opts.read_only,
            PoolScope::GuildStore,
            |conn| {
                let stamped = read_existing_registration(conn)?;
                if stamped.is_none() {
                    check_empty_allowed()?;
                }
                let expected = if opts.read_only {
                    let Some(stamped) = stamped else {
                        return Err(SchemaNotReady(
                            "guild store is not ready. Start the bot so it can create the store, then start the API."
                                .into(),
                        )
                        .into());
                    };
                    anyhow::ensure!(
                        stamped.policy() == configured.policy(),
                        "configured guild store ownership conflicts with the store identity"
                    );
                    stamped
                } else {
                    if let Some(stamped) = &stamped {
                        anyhow::ensure!(stamped == &configured, StoreCheckError::Identity);
                    } else if !create {
                        return Err(StoreCheckError::Schema(format!(
                            "store {} is empty",
                            store_label(configured.id().as_str(), owner(&configured))
                        ))
                        .into());
                    }
                    configured.clone()
                };
                *resolved_expected.borrow_mut() = expected;
                Ok(())
            },
            |conn| {
                let expected = resolved_expected.borrow().clone();
                initialize_store(conn, &expected, create)
            },
            |_| Ok(()),
        )?;
        Ok(Self::from_parts(db, resolved_expected.into_inner()))
    }

    /// Build a store with the real guild migrations through `version` and stop there.
    /// The writable initializer is what advances it later.
    #[cfg(any(test, feature = "test-support"))]
    pub fn create_historical_store(
        options: GuildStoreOptions,
        expected: StoreRegistration,
        version: i64,
    ) -> Result<()> {
        anyhow::ensure!(
            (1..VERSION).contains(&version),
            "historical guild schema is outside 1..{VERSION}"
        );
        let opts = DbOpenOptions {
            path: options.path,
            url: options.url,
            token: options.token,
            pool_size: options.pool_size,
            migrate: false,
            read_only: false,
            default_prefix: String::new(),
            retention_days: 0,
        };
        Db::open_pool(
            &opts,
            opts.migrate,
            PoolScope::GuildStore,
            |conn| {
                let mut tx = conn.transaction_immediate()?;
                historical_schema::apply(&tx, 0, version)?;
                tx.ensure_mutation_receipt()?;
                tx.execute_rows(
                    "INSERT INTO store_identity(singleton,schema_family,store_id,dedicated_guild_id) VALUES(1,?1,?2,?3)",
                    params![FAMILY, expected.id().as_str(), owner(&expected)],
                    1,
                )?;
                tx.pragma_update(None, "user_version", version)?;
                tx.commit()?;
                Ok(())
            },
            |_| Ok(()),
        )?;
        Ok(())
    }

    /// Read a stamped installation identity without creating or upgrading schema.
    /// Missing local files and empty databases return `None`.
    pub fn existing_registration(options: GuildStoreOptions) -> Result<Option<StoreRegistration>> {
        let remote = !options.url.trim().is_empty();
        if !remote && !options.path.exists() {
            return Ok(None);
        }
        let opts = DbOpenOptions {
            path: options.path,
            url: options.url,
            token: options.token,
            pool_size: options.pool_size,
            migrate: false,
            // The probe never creates a database, even if the file disappears
            // between the existence check and opening it.
            read_only: true,
            default_prefix: String::new(),
            retention_days: 0,
        };
        let (database, runtime) = Db::open_database(&opts, remote)?;
        let mut held = super::CloseBootstrap::connect(&database, &runtime)?;
        let connection = held.configure(remote, opts.read_only, PoolScope::GuildStore)?;
        read_existing_registration(connection)
    }
    fn connect(
        options: GuildStoreOptions,
        expected: StoreRegistration,
        create: bool,
    ) -> Result<Self> {
        let opts = DbOpenOptions {
            path: options.path,
            url: options.url,
            token: options.token,
            pool_size: options.pool_size,
            // Not consumed by this schema's bootstrap. No core defaults are seeded.
            migrate: false,
            read_only: options.read_only,
            default_prefix: String::new(),
            retention_days: 0,
        };
        let db = Db::open_pool(
            &opts,
            !opts.read_only,
            PoolScope::GuildStore,
            |conn| initialize_store(conn, &expected, create),
            |_| Ok(()),
        )?;
        Ok(Self::from_parts(db, expected))
    }

    /// Re-read the core lease without a writer lock, then release core before guild `COMMIT`.
    /// An empty owner slot does not query. The guild epoch check inside the guild
    /// transaction is what rejects a stale holder. Renewal of the same owner does not
    /// take a new generation and does not wait on the guild commit.
    fn confirm_core_writer_lease(core: &Db, commit: &mut dyn FnMut() -> Result<()>) -> Result<()> {
        let Some(expected) = core.leased_owner() else {
            return commit();
        };
        Self::read_core_lease(core, &expected)?;
        Self::commit_with_core_writer_lease(core, &expected, commit)
    }

    /// Final snapshot shared with coverage-gap marks, which capture their owner
    /// before BEGIN and can afford only this one commit-time lease read.
    fn commit_with_core_writer_lease(
        core: &Db,
        expected: &str,
        commit: &mut dyn FnMut() -> Result<()>,
    ) -> Result<()> {
        #[cfg(test)]
        if let Some(hook) = core.take_before_final_lease_reread() {
            hook();
        }
        Self::read_core_lease(core, expected)?;
        // The guild transaction retains its writer lock and checks its epoch
        // before COMMIT. An empty core snapshot adds no fencing; release core
        // so slow guild commits cannot occupy its pool or a provider stream.
        #[cfg(test)]
        if let Some(hook) = core.take_during_leased_guild_commit() {
            hook();
        }
        commit()
    }

    fn read_core_lease(core: &Db, expected: &str) -> Result<()> {
        core.with_conn_sync(|conn| {
            let tx = conn.transaction_primary_snapshot()?;
            let value = Self::lease_row(&tx)?;
            tx.finish_read()?;
            crate::db_compat::reject_active_bot_lease(value.as_deref(), expected, || {
                core.runtime.lease_time_ms()
            })
        })
    }

    fn lease_row(tx: &crate::db_compat::Transaction) -> Result<Option<String>> {
        tx.query_row(
            "SELECT value FROM meta WHERE key='active_bot_lease'",
            (),
            |row| Ok(row.get(0)?),
        )
        .optional()
    }

    pub(super) fn confirm_captured_enrollment(
        core: &Option<Db>,
        scope: &GuildDataScope,
    ) -> Result<()> {
        let Some(core) = core else {
            return Ok(());
        };
        core.with_conn_sync(|conn| {
            super::enrollments::verify_enrollment_conn(conn, scope.enrollment())
        })
    }

    /// Record the guild-local fence first, then the core fence row.
    pub async fn publish_guild_write_fence(
        &self,
        guild: i64,
        fenced_at_ms: i64,
        generation: &str,
        destination_store_id: &str,
        destination_revision: &str,
    ) -> Result<()> {
        self.record_local_write_fence(guild, fenced_at_ms).await?;
        let Some(core) = self.core.clone() else {
            anyhow::bail!("guild write fence requires the core database");
        };
        let generation = generation.to_owned();
        let destination_store_id = destination_store_id.to_owned();
        let destination_revision = destination_revision.to_owned();
        core.with_conn(move |conn| {
            let mut tx = conn.transaction_primary_write()?;
            tx.ensure_mutation_receipt()?;
            tx.execute_bounded(
                "INSERT INTO guild_write_fences(
                    guild_id, generation, phase, destination_store_id, destination_revision, created_at
                 ) VALUES(?1, ?2, 'freeze', ?3, ?4, ?5)",
                params![
                    guild,
                    generation,
                    destination_store_id,
                    destination_revision,
                    fenced_at_ms
                ],
                8192,
            )?;
            tx.commit()?;
            Ok(())
        })
        .await
    }

    pub(super) async fn refuse_fenced_guild_write(&self, guild: i64) -> Result<()> {
        if let Some(core) = &self.core
            && super::guild_stores::guild_is_write_fenced(core, guild).await?
        {
            return Err(super::guild_stores::GuildWriteFenced.into());
        }
        Ok(())
    }

    pub(super) fn write_verified_scope<T>(
        tx: crate::db_compat::Transaction,
        expected: &StoreRegistration,
        scope: GuildDataScope,
        write: impl FnOnce(crate::db_compat::Transaction, GuildDataScope) -> Result<T>,
    ) -> Result<T> {
        tenant_logs::verify_scope(&tx, expected, &scope, true)?;
        write(tx, scope)
    }

    pub(super) fn write_confirmed_scope<T>(
        tx: crate::db_compat::Transaction,
        core: &Option<Db>,
        expected: &StoreRegistration,
        scope: GuildDataScope,
        write: impl FnOnce(crate::db_compat::Transaction, GuildDataScope) -> Result<T>,
    ) -> Result<T> {
        if let Err(error) = Self::confirm_captured_enrollment(core, &scope) {
            tx.finish_read()?;
            return Err(error);
        }
        tenant_logs::verify_scope(&tx, expected, &scope, true)?;
        write(tx, scope)
    }

    fn check_target(&self, placement: &GuildPlacement) -> Result<()> {
        anyhow::ensure!(
            placement.guild_id() > 0
                && placement.store_id() == self.expected.id()
                && owner(&self.expected).is_none_or(|guild| guild == placement.guild_id()),
            StoreCheckError::Placement
        );
        Ok(())
    }

    /// Install only the initial catalog revision. An existing different revision
    /// cannot be overwritten; this is not a move or stale-writer fencing protocol.
    pub async fn bind_initial_placement(&self, placement: GuildPlacement) -> Result<()> {
        self.check_target(&placement)?;
        let write = self.authorize_guild_write(placement).await?;
        let expected = self.expected.clone();
        write
            .with_write_conn(move |conn, placement| {
                let mut tx = conn.transaction_primary_write()?;
                verify_identity(&tx, &expected)?;
                let (current, locally_fenced) =
                    binding_revision_and_local_fence(&tx, placement.guild_id())?;
                if locally_fenced {
                    tx.finish_read()?;
                    return Err(super::guild_stores::GuildWriteFenced.into());
                }
                if let Some(current) = current {
                    anyhow::ensure!(current == placement.revision(), StoreCheckError::Placement);
                    tx.finish_read()?;
                    return Ok(());
                }
                tx.ensure_mutation_receipt()?;
                tx.execute_rows(
                    "INSERT INTO guild_bindings(guild_id,revision) VALUES(?1,?2)",
                    params![placement.guild_id(), placement.revision()],
                    1,
                )?;
                tx.commit()
            })
            .await
    }

    /// Check identity and binding in one primary snapshot. Success only describes
    /// that snapshot: callers cannot use it as authorization for a later data write.
    pub async fn verify_placement(&self, placement: GuildPlacement) -> Result<()> {
        self.check_target(&placement)?;
        let expected = self.expected.clone();
        self.with_read_conn(move |conn| {
            let tx = conn.transaction_primary_snapshot()?;
            verify_bound_placement(&tx, &expected, &placement)?;
            tx.finish_read()
        })
        .await
    }
}

fn verify_bound_placement(
    conn: &impl SqlRead,
    expected: &StoreRegistration,
    placement: &GuildPlacement,
) -> Result<()> {
    verify_identity(conn, expected)?;
    let (current, locally_fenced) = binding_revision_and_local_fence(conn, placement.guild_id())?;
    if conn.is_write_transaction() && locally_fenced {
        return Err(super::guild_stores::GuildWriteFenced.into());
    }
    let current = current.ok_or(StoreCheckError::Unbound)?;
    anyhow::ensure!(current == placement.revision(), StoreCheckError::Placement);
    Ok(())
}

fn binding_revision_and_local_fence(
    conn: &impl SqlRead,
    guild: i64,
) -> Result<(Option<String>, bool)> {
    conn.query_row(
        "SELECT (SELECT revision FROM guild_bindings WHERE guild_id=?1),
                EXISTS(SELECT 1 FROM guild_local_write_fence WHERE guild_id=?1)",
        params![guild],
        |r| Ok((r.get(0)?, r.get::<i64>(1)? == 1)),
    )
}

#[cfg(test)]
mod tests;
