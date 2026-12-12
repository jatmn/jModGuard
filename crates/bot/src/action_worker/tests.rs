use super::*;
use crate::bot_actions::Limits;
use crate::db::SqlExecutor;
use crate::db::params;
use std::sync::atomic::{AtomicUsize, Ordering};

thread_local! {
    /// Expiry selections made by `expire_bans` on this test thread.
    pub(super) static EXPIRY_SELECTIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

struct Fixture {
    db: Db,
    path: std::path::PathBuf,
    request_time: i64,
}
impl Fixture {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "jmodguard_actions_{:032x}.db",
            rand::random::<u128>()
        ));
        Self {
            db: Db::open(&path, 2).unwrap(),
            path,
            request_time: now(),
        }
    }
    /// Place the guild in a store, as every live guild is: retirement then keeps
    /// the retired action receipt until the erasure worker runs.
    async fn place_guild(&self, guild: i64) {
        let store = db::guild_stores::StoreId::new();
        db::guild_stores::register_store(
            &self.db,
            store.clone(),
            db::guild_stores::StorePolicy::Shared,
        )
        .await
        .unwrap();
        db::guild_stores::assign_initial_placement(&self.db, guild, store)
            .await
            .unwrap();
    }
    async fn fence_guild(&self, guild: i64) {
        let destination = db::guild_stores::StoreId::new();
        db::guild_stores::register_store(
            &self.db,
            destination.clone(),
            db::guild_stores::StorePolicy::Dedicated { guild_id: guild },
        )
        .await
        .unwrap();
        self.db
            .with_conn(move |conn| {
                conn.execute_bounded(
                    "INSERT INTO guild_write_fences(
                        guild_id,generation,phase,destination_store_id,destination_revision,created_at
                     ) VALUES(?1,?2,'freeze',?3,?2,unixepoch())",
                    params![guild, format!("{:032x}", 9u128), destination.as_str()],
                    64 * 1024 * 1024,
                )?;
                Ok(())
            })
            .await
            .unwrap();
    }
    fn request_key(&self, label: &str) -> String {
        format!("{}_{}", self.request_time, label)
    }
    async fn enqueue(&self, guild: i64, request: &str, action: Action) -> BotAction {
        let joined_at_ns = db::guild_enrollment(&self.db, guild)
            .await
            .unwrap()
            .map_or(1, |enrollment| enrollment.joined_at_ns);
        db::enroll_test_dashboard_guild(&self.db, guild, joined_at_ns)
            .await
            .unwrap();
        db::enqueue_bot_action(
            &self.db,
            guild,
            42,
            &self.request_key(request),
            action,
            now(),
            Limits::default(),
        )
        .await
        .unwrap()
    }
    async fn status(&self, job: &BotAction) -> BotAction {
        db::bot_action(&self.db, job.guild_id, &job.id)
            .await
            .unwrap()
            .unwrap()
    }
    async fn persisted_status(&self, job: &BotAction) -> (String, Option<String>) {
        let id = job.id.clone();
        self.db
            .with_conn(move |conn| {
                conn.query_row(
                    "SELECT state,outcome FROM bot_actions WHERE id=?1",
                    params![id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
            })
            .await
            .unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", self.path.display()));
        }
        crate::tenant::remove_sidecars(&self.path);
    }
}
fn now() -> i64 {
    chrono::Utc::now().timestamp()
}
fn unban(user_id: i64) -> Action {
    Action::Unban {
        user_id,
        reason: "test reason".into(),
    }
}
fn log_channel(channel_id: Option<i64>) -> Action {
    Action::SetLogChannel {
        event: "message_edit".into(),
        channel_id,
    }
}
struct MockDiscord {
    bot_id: Option<i64>,
    authorized: bool,
    membership_matches: bool,
    valid_channel: bool,
    outcome: Outcome,
    calls: AtomicUsize,
    unbans: parking_lot::Mutex<Vec<(i64, i64, String)>>,
    checks: AtomicUsize,
    slow_authorization: bool,
    slow_unban: bool,
    check_error: Option<&'static str>,
    live_joined_at_ns: Option<i64>,
    actor_roles: Vec<i64>,
}
impl Default for MockDiscord {
    fn default() -> Self {
        Self {
            bot_id: None,
            authorized: true,
            membership_matches: true,
            valid_channel: true,
            outcome: Outcome::succeeded("unbanned"),
            calls: AtomicUsize::new(0),
            unbans: parking_lot::Mutex::new(Vec::new()),
            checks: AtomicUsize::new(0),
            slow_authorization: false,
            slow_unban: false,
            check_error: None,
            live_joined_at_ns: Some(1),
            actor_roles: Vec::new(),
        }
    }
}
#[serenity::async_trait]
impl DiscordActions for MockDiscord {
    fn bot_user_id(&self) -> Option<i64> {
        self.bot_id
    }
    async fn membership_matches(&self, _: &BotAction) -> Result<bool> {
        anyhow::ensure!(
            self.check_error != Some("membership"),
            "membership unavailable"
        );
        Ok(self.membership_matches)
    }
    async fn guild_joined_at_ns(&self, _: i64) -> Result<Option<i64>> {
        anyhow::ensure!(
            self.check_error != Some("membership"),
            "membership unavailable"
        );
        Ok(self.live_joined_at_ns)
    }
    async fn authorized(&self, _: &BotAction) -> Result<bool> {
        self.checks.fetch_add(1, Ordering::SeqCst);
        if self.slow_authorization {
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        }
        anyhow::ensure!(
            self.check_error != Some("permission"),
            "permission unavailable"
        );
        Ok(self.authorized)
    }
    async fn actor_roles(&self, _: &BotAction) -> Result<Vec<i64>> {
        Ok(self.actor_roles.clone())
    }
    async fn valid_log_channel(&self, _: i64, _: i64) -> Result<bool> {
        anyhow::ensure!(self.check_error != Some("channel"), "channel unavailable");
        Ok(self.valid_channel)
    }
    async fn unban(&self, guild: i64, user: i64, reason: &str) -> Outcome {
        self.unbans.lock().push((guild, user, reason.to_owned()));
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.slow_unban {
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        }
        self.outcome
    }
}

struct FenceDuringChannelValidation<'a> {
    db: &'a Db,
    destination: db::guild_stores::StoreId,
}
#[serenity::async_trait]
impl DiscordActions for FenceDuringChannelValidation<'_> {
    async fn membership_matches(&self, _: &BotAction) -> Result<bool> {
        Ok(true)
    }
    async fn authorized(&self, _: &BotAction) -> Result<bool> {
        Ok(true)
    }
    async fn valid_log_channel(&self, guild: i64, _: i64) -> Result<bool> {
        {
            use jmodguard::db::SqlExecutor as _;
            let destination = self.destination.clone();
            self.db.with_conn(move |conn| {
                conn.execute_bounded(
                    "INSERT INTO guild_write_fences(
                    guild_id,generation,phase,destination_store_id,destination_revision,created_at
                 ) VALUES(?1,?2,'freeze',?3,?2,unixepoch())",
                    libsql::params![guild, format!("{:032x}", 9u128), destination.as_str()],
                    64 * 1024 * 1024,
                )?;
                Ok(())
            })
        }
        .await?;
        Ok(true)
    }
    async fn unban(&self, _: i64, _: i64, _: &str) -> Outcome {
        panic!("local log-channel action must not call unban")
    }
}

struct FenceDuringUnban<'a> {
    db: &'a Db,
    destination: db::guild_stores::StoreId,
}
#[serenity::async_trait]
impl DiscordActions for FenceDuringUnban<'_> {
    async fn membership_matches(&self, _: &BotAction) -> Result<bool> {
        Ok(true)
    }
    async fn authorized(&self, _: &BotAction) -> Result<bool> {
        Ok(true)
    }
    async fn valid_log_channel(&self, _: i64, _: i64) -> Result<bool> {
        panic!("unban action must not validate a log channel")
    }
    async fn unban(&self, guild: i64, _: i64, _: &str) -> Outcome {
        {
            use jmodguard::db::SqlExecutor as _;
            let destination = self.destination.clone();
            self.db.with_conn(move |conn| {
                conn.execute_bounded(
                    "INSERT INTO guild_write_fences(
                    guild_id,generation,phase,destination_store_id,destination_revision,created_at
                 ) VALUES(?1,?2,'freeze',?3,?2,unixepoch())",
                    libsql::params![guild, format!("{:032x}", 9u128), destination.as_str()],
                    64 * 1024 * 1024,
                )?;
                Ok(())
            })
        }
        .await
        .unwrap();
        Outcome::succeeded("unbanned")
    }
}

#[tokio::test]
async fn move_fence_reports_its_own_pre_dispatch_outcome() {
    let f = Fixture::new();
    let job = f.enqueue(10, "fenced_unban", unban(99)).await;
    let claim = db::claim_bot_action(&f.db, now()).await.unwrap().unwrap();
    let destination = db::guild_stores::StoreId::new();
    db::guild_stores::register_store(
        &f.db,
        destination.clone(),
        db::guild_stores::StorePolicy::Dedicated { guild_id: 10 },
    )
    .await
    .unwrap();
    {
        use jmodguard::db::SqlExecutor as _;
        f.db.with_conn(move |conn| {
            conn.execute_bounded(
                "INSERT INTO guild_write_fences(
                    guild_id,generation,phase,destination_store_id,destination_revision,created_at
                 ) VALUES(?1,?2,'freeze',?3,?2,unixepoch())",
                libsql::params![10, format!("{:032x}", 9u128), destination.as_str()],
                64 * 1024 * 1024,
            )?;
            Ok(())
        })
    }
    .await
    .unwrap();

    let discord = MockDiscord::default();
    execute(&f.db, &discord, &claim, &WorkerLimits::default())
        .await
        .unwrap();
    assert_eq!(discord.calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        f.persisted_status(&job).await,
        ("failed".into(), Some("guild_move_fenced".into()))
    );
}

#[tokio::test]
async fn move_fence_racing_local_completion_blocks_the_write_transaction() {
    let f = Fixture::new();
    let job = f.enqueue(10, "fenced_log", log_channel(Some(123))).await;
    let claim = db::claim_bot_action(&f.db, now()).await.unwrap().unwrap();
    let destination = db::guild_stores::StoreId::new();
    db::guild_stores::register_store(
        &f.db,
        destination.clone(),
        db::guild_stores::StorePolicy::Dedicated { guild_id: 10 },
    )
    .await
    .unwrap();
    let discord = FenceDuringChannelValidation {
        db: &f.db,
        destination,
    };

    execute(&f.db, &discord, &claim, &WorkerLimits::default())
        .await
        .unwrap();
    assert_eq!(
        f.persisted_status(&job).await,
        ("failed".into(), Some("guild_move_fenced".into()))
    );
    assert!(db::list_log_channels(&f.db, 10).await.unwrap().is_empty());
}

#[tokio::test]
async fn move_fence_racing_unban_completion_blocks_local_mirror_writes() {
    let f = Fixture::new();
    f.db.with_conn(|conn| {
        conn.execute_bounded(
            "INSERT INTO bans(guild_id,user_id,created_at) VALUES(10,99,'now')",
            (),
            65_536,
        )?;
        Ok(())
    })
    .await
    .unwrap();
    let job = f.enqueue(10, "fenced_unban_completion", unban(99)).await;
    let claim = db::claim_bot_action(&f.db, now()).await.unwrap().unwrap();
    let destination = db::guild_stores::StoreId::new();
    db::guild_stores::register_store(
        &f.db,
        destination.clone(),
        db::guild_stores::StorePolicy::Dedicated { guild_id: 10 },
    )
    .await
    .unwrap();
    let discord = FenceDuringUnban {
        db: &f.db,
        destination,
    };

    execute(&f.db, &discord, &claim, &WorkerLimits::default())
        .await
        .unwrap();
    assert_eq!(
        f.persisted_status(&job).await,
        ("succeeded".into(), Some("unbanned".into()))
    );
    let (active, events): (i64, i64) =
        f.db.with_conn(|conn| {
            Ok((
                conn.query_row(
                    "SELECT active FROM bans WHERE guild_id=10 AND user_id=99",
                    (),
                    |row| Ok(row.get(0)?),
                )?,
                conn.query_row(
                    "SELECT COUNT(*) FROM events WHERE guild_id=10 AND event_type='member_unban'",
                    (),
                    |row| Ok(row.get(0)?),
                )?,
            ))
        })
        .await
        .unwrap();
    assert_eq!(active, 1);
    assert_eq!(events, 0);
}

#[tokio::test]
async fn copied_claim_can_dispatch_only_once_and_audit_is_atomic() {
    let f = Fixture::new();
    f.db.with_conn(|conn| {
        conn.execute_bounded(
            "INSERT INTO bans(guild_id,user_id,created_at) VALUES(10,99,'now'),(20,99,'now')",
            params![],
            65_536,
        )?;
        Ok(())
    })
    .await
    .unwrap();
    let initial_version = db::get_config_version(&f.db).await.unwrap();
    let job = f.enqueue(10, "unban", unban(99)).await;
    let (a, b) = tokio::join!(
        db::claim_bot_action(&f.db, now()),
        db::claim_bot_action(&f.db, now())
    );
    let claims: Vec<_> = [a.unwrap(), b.unwrap()].into_iter().flatten().collect();
    assert_eq!(claims.len(), 1);
    let mock = MockDiscord::default();
    let limits = WorkerLimits::default();
    let (a, b) = tokio::join!(
        execute(&f.db, &mock, &claims[0], &limits),
        execute(&f.db, &mock, &claims[0], &limits)
    );
    a.unwrap();
    b.unwrap();
    assert_eq!(mock.calls.load(Ordering::SeqCst), 1);
    assert_eq!(f.status(&job).await.state, "succeeded");
    assert!(
        !db::finish_bot_action(&f.db, &claims[0], "succeeded", "unbanned")
            .await
            .unwrap()
    );
    assert!(!db::list_bans(&f.db, 10, 10).await.unwrap()[0].active);
    assert!(db::list_bans(&f.db, 20, 10).await.unwrap()[0].active);
    assert_eq!(
        db::prune_bot_action_history(
            &f.db,
            now() + i64::from(Limits::default().history_retention_secs) + 1,
            Limits::default()
        )
        .await
        .unwrap(),
        1
    );
    assert!(db::bot_action(&f.db, 10, &job.id).await.unwrap().is_none());
    assert!(!db::list_bans(&f.db, 10, 10).await.unwrap()[0].active);
    let audits =
        f.db.with_conn(|conn| {
            conn.query_row(
                "SELECT count(*) FROM events WHERE guild_id=10 AND event_type='member_unban'",
                params![],
                |row| Ok(row.get::<i64>(0)?),
            )
        })
        .await
        .unwrap();
    assert_eq!(audits, 1);
    assert_eq!(
        initial_version,
        db::get_config_version(&f.db).await.unwrap()
    );
}

#[tokio::test]
async fn idle_queue_poll_opens_no_transaction_and_next_poll_dispatches() {
    let probe = std::sync::Arc::new(db::StartupProbe::default());
    let f = {
        let _probe = db::enter_startup_probe(Some(probe.clone()));
        Fixture::new()
    };
    let discord = MockDiscord::default();
    let limits = WorkerLimits::default();
    let transactions = probe.transactions();
    drain(&f.db, &discord, &limits).await.unwrap();
    assert_eq!(probe.transactions(), transactions);
    assert_eq!(discord.calls.load(Ordering::SeqCst), 0);

    let job = f.enqueue(10, "between-polls", unban(99)).await;
    drain(&f.db, &discord, &limits).await.unwrap();
    assert_eq!(discord.calls.load(Ordering::SeqCst), 1);
    assert_eq!(f.status(&job).await.state, "succeeded");
}

#[tokio::test]
async fn production_drain_records_one_stable_truthful_case_for_a_queued_unban() {
    for (label, outcome, expected) in [
        (
            "succeeded",
            Outcome::succeeded("unbanned"),
            crate::db::guild_data::CaseOutcome::Succeeded,
        ),
        (
            "failed",
            Outcome::failed("discord_rejected"),
            crate::db::guild_data::CaseOutcome::Failed,
        ),
        (
            "uncertain",
            Outcome::uncertain("discord_outcome_unknown"),
            crate::db::guild_data::CaseOutcome::Uncertain,
        ),
    ] {
        let f = Fixture::new();
        let job = f.enqueue(10, label, unban(99)).await;
        let enrollment = db::guild_enrollment(&f.db, 10).await.unwrap().unwrap();
        let tenant = crate::tenant::TenantRuntime::open(
            &f.db,
            &crate::config::DbConfig {
                path: f.path.clone(),
                pool_size: 2,
                ..Default::default()
            },
            &crate::config::GuildStoresConfig::default(),
            &crate::config::EvidenceConfig {
                backend: "none".into(),
                ..Default::default()
            },
        )
        .unwrap();
        tenant.activate(enrollment.clone()).await.unwrap().unwrap();
        let discord = MockDiscord {
            outcome,
            ..Default::default()
        };

        drain_with_tenant(&f.db, &tenant, &discord, &WorkerLimits::default())
            .await
            .unwrap();

        let (store, scope) = tenant.live(enrollment).await.unwrap();
        let ids = store
            .case_ids(scope.clone(), None, 10, crate::tenant::case_limits())
            .await
            .unwrap();
        assert_eq!(ids.len(), 1, "{label}");
        let case = store
            .case(scope, ids[0].clone(), crate::tenant::case_limits())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            case.source,
            crate::db::guild_data::CaseSource::Application {
                operation_id: crate::db::guild_data::CaseId::try_from(job.id).unwrap(),
            },
            "{label}"
        );
        assert_eq!(case.action, crate::db::guild_data::CaseAction::Unban);
        assert_eq!(case.outcome, expected, "{label}");
        assert_eq!(case.actor_id, Some(42));
        assert_eq!(case.reason.as_deref(), Some("test reason"));
    }
}

#[tokio::test]
async fn queued_retry_and_resume_after_initial_completion_keep_the_seed_checkpoint() {
    async fn checkpoint(
        conn: &libsql::Connection,
    ) -> (i64, String, Option<String>, i64, String, String) {
        let mut rows = conn
            .query(
                "SELECT seed.initial_completed_at_ms,sync.run_id,sync.cursor,sync.generation,sync.phase,sync.status
                 FROM guild_member_seed seed JOIN guild_member_sync sync
                 ON sync.guild_id=seed.guild_id AND sync.enrollment_id=seed.enrollment_id
                 WHERE seed.guild_id=10",
                (),
            )
            .await
            .unwrap();
        let row = rows.next().await.unwrap().unwrap();
        (
            row.get(0).unwrap(),
            row.get(1).unwrap(),
            row.get(2).unwrap(),
            row.get(3).unwrap(),
            row.get(4).unwrap(),
            row.get(5).unwrap(),
        )
    }

    let f = Fixture::new();
    let enrollment = db::enroll_guild(&f.db, 10, 1).await.unwrap().unwrap();
    let app = crate::state::BotState::new(Default::default(), f.db.clone()).unwrap();
    app.activation.mark_lock_held(true);
    app.tenant
        .activate(enrollment.clone())
        .await
        .unwrap()
        .unwrap();
    let (store, scope) = app.tenant.live(enrollment).await.unwrap();
    let completed_at = 2_000;
    let initial = store
        .initialize_member_directory(scope.clone(), 42, completed_at - 1_000)
        .await
        .unwrap();
    assert_eq!(initial.run_kind.as_deref(), Some("initial"));

    // Model a completed first import in its real tenant store. The test then
    // uses queued bot actions and the production drain, including its receipt.
    let guild_path = std::path::PathBuf::from(format!("{}.guild.db", f.path.display()));
    let guild_db = libsql::Builder::new_local(&guild_path)
        .build()
        .await
        .unwrap();
    let conn = guild_db.connect().unwrap();
    conn.execute(
        "UPDATE guild_member_seed SET initial_completed_at_ms=?1,case_backfill_done=1 WHERE guild_id=10",
        libsql::params![completed_at],
    )
    .await
    .unwrap();
    conn.execute(
        "UPDATE guild_member_sync SET phase='complete',status='complete',completed_at_ms=?1,last_success_at_ms=?1 WHERE guild_id=10",
        libsql::params![completed_at],
    )
    .await
    .unwrap();
    let before = checkpoint(&conn).await;
    assert_eq!(before.4, "complete");
    assert_eq!(before.5, "complete");

    let discord = MockDiscord {
        bot_id: Some(42),
        ..Default::default()
    };
    for (label, operation) in [
        (
            "completed_retry",
            crate::bot_actions::MemberSyncOperation::Retry,
        ),
        (
            "completed_resume",
            crate::bot_actions::MemberSyncOperation::Resume,
        ),
        (
            "completed_pause",
            crate::bot_actions::MemberSyncOperation::Pause,
        ),
    ] {
        let job = f.enqueue(10, label, Action::MemberSync { operation }).await;
        drain_with_state(&app, &discord, &WorkerLimits::default())
            .await
            .unwrap();
        assert_eq!(
            f.persisted_status(&job).await,
            (
                "succeeded".into(),
                Some("member_sync_already_completed".into())
            )
        );
        assert_eq!(checkpoint(&conn).await, before, "{label} changed the seed");
        let status = store
            .member_sync_status(scope.clone(), 42, completed_at + 1_000)
            .await
            .unwrap();
        assert_eq!(status.initial_completed_at, Some(completed_at));
        assert_eq!(status.run_kind.as_deref(), Some("initial"));
    }
    assert_eq!(discord.calls.load(Ordering::SeqCst), 0);
    assert_eq!(discord.checks.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn completed_retry_requeues_stalled_audit_recovery() {
    let f = Fixture::new();
    let enrollment = db::enroll_guild(&f.db, 10, 1).await.unwrap().unwrap();
    let app = crate::state::BotState::new(Default::default(), f.db.clone()).unwrap();
    app.activation.mark_lock_held(true);
    app.tenant
        .activate(enrollment.clone())
        .await
        .unwrap()
        .unwrap();
    let enrollment_id = enrollment.id.clone();
    let (store, scope) = app.tenant.live(enrollment).await.unwrap();
    let completed_at = 2_000;
    store
        .initialize_member_directory(scope.clone(), 42, completed_at - 1_000)
        .await
        .unwrap();
    let guild_path = std::path::PathBuf::from(format!("{}.guild.db", f.path.display()));
    let guild_db = libsql::Builder::new_local(&guild_path)
        .build()
        .await
        .unwrap();
    let conn = guild_db.connect().unwrap();
    conn.execute(
        "UPDATE guild_member_seed SET initial_completed_at_ms=?1,case_backfill_done=1 WHERE guild_id=10",
        libsql::params![completed_at],
    )
    .await
    .unwrap();
    conn.execute(
        "UPDATE guild_member_sync SET phase='complete',status='complete',completed_at_ms=?1,last_success_at_ms=?1 WHERE guild_id=10",
        libsql::params![completed_at],
    )
    .await
    .unwrap();
    conn.execute(
        "INSERT INTO guild_member_audit_recovery(guild_id,enrollment_id,bot_id,run_id,started_at_ms,status,status_reason,generation,processed)
         VALUES(10,?1,42,'audit-run',?2,'needs_attention','pagination_stalled',0,0)
         ON CONFLICT(guild_id) DO UPDATE SET status='needs_attention',status_reason='pagination_stalled',lease_owner=NULL,lease_until_ms=NULL",
        libsql::params![enrollment_id.as_str(), completed_at],
    )
    .await
    .unwrap();
    drop(conn);
    drop(guild_db);
    let job = f
        .enqueue(
            10,
            "retry-audit-stall",
            Action::MemberSync {
                operation: crate::bot_actions::MemberSyncOperation::Retry,
            },
        )
        .await;
    drain_with_state(
        &app,
        &MockDiscord {
            bot_id: Some(42),
            ..Default::default()
        },
        &WorkerLimits::default(),
    )
    .await
    .unwrap();
    assert_eq!(
        f.persisted_status(&job).await,
        ("succeeded".into(), Some("member_sync_updated".into()))
    );
    let status = store
        .member_sync_status(scope.clone(), 42, completed_at + 1_000)
        .await
        .unwrap();
    assert_eq!(status.audit_recovery_status.as_deref(), Some("queued"));
}

#[tokio::test]
async fn revoked_permissions_never_dispatch() {
    let f = Fixture::new();
    let job = f.enqueue(10, "unban", unban(99)).await;
    let mock = MockDiscord {
        authorized: false,
        ..Default::default()
    };
    drain(&f.db, &mock, &WorkerLimits::default()).await.unwrap();
    assert_eq!(mock.calls.load(Ordering::SeqCst), 0);
    let result = f.status(&job).await;
    assert_eq!(result.state, "failed");
    assert_eq!(result.outcome.as_deref(), Some("permission_revoked"));
}

#[tokio::test]
async fn settings_access_role_may_change_log_channels_only() {
    use crate::db::guild_data::{AccessLevel, AccessRole};
    let f = Fixture::new();
    db::enroll_guild(&f.db, 10, 1).await.unwrap();
    let enrollment = db::guild_enrollment(&f.db, 10).await.unwrap().unwrap();
    let tenant = crate::tenant::TenantRuntime::open(
        &f.db,
        &crate::config::DbConfig {
            path: f.path.clone(),
            pool_size: 2,
            ..Default::default()
        },
        &crate::config::GuildStoresConfig::default(),
        &crate::config::EvidenceConfig {
            backend: "none".into(),
            ..Default::default()
        },
    )
    .unwrap();
    tenant.activate(enrollment.clone()).await.unwrap().unwrap();
    let map = |level| {
        let tenant = &tenant;
        let enrollment = enrollment.clone();
        async move {
            let (store, scope) = tenant.live(enrollment).await.unwrap();
            let revision = store.tenant_settings(scope.clone()).await.unwrap().revision;
            store
                .set_access_roles(scope, &revision, vec![AccessRole { role_id: 30, level }])
                .await
                .unwrap();
        }
    };
    let moderator = || MockDiscord {
        authorized: false,
        actor_roles: vec![30],
        ..Default::default()
    };

    map(AccessLevel::Dashboard).await;
    let read_only = f.enqueue(10, "dashboard", log_channel(Some(456))).await;
    drain_with_tenant(&f.db, &tenant, &moderator(), &WorkerLimits::default())
        .await
        .unwrap();
    assert_eq!(
        f.status(&read_only).await.outcome.as_deref(),
        Some("permission_revoked")
    );

    map(AccessLevel::Settings).await;
    let settings = f.enqueue(10, "settings", log_channel(Some(456))).await;
    let unbanning = f.enqueue(10, "unban", unban(99)).await;
    let mock = moderator();
    drain_with_tenant(&f.db, &tenant, &mock, &WorkerLimits::default())
        .await
        .unwrap();
    assert_eq!(f.status(&settings).await.state, "succeeded");
    assert_eq!(
        db::list_log_channels(&f.db, 10).await.unwrap(),
        vec![("message_edit".into(), 456)]
    );
    assert_eq!(
        f.status(&unbanning).await.outcome.as_deref(),
        Some("permission_revoked")
    );
    assert_eq!(mock.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn cancelled_and_expired_work_never_dispatches() {
    let f = Fixture::new();
    let cancelled = f.enqueue(10, "cancel", unban(99)).await;
    assert!(
        db::cancel_bot_action(&f.db, 10, &cancelled.id)
            .await
            .unwrap()
    );
    let old = db::enqueue_bot_action(
        &f.db,
        10,
        42,
        &format!("{}_old", now() - 1000),
        unban(100),
        now() - 1000,
        Limits::default(),
    )
    .await
    .unwrap();
    let claimed = f.enqueue(10, "claim", unban(101)).await;
    let claim = db::claim_bot_action(&f.db, now()).await.unwrap().unwrap();
    assert_eq!(claim.id, claimed.id);
    assert!(db::cancel_bot_action(&f.db, 10, &claim.id).await.unwrap());
    let mock = MockDiscord::default();
    execute(&f.db, &mock, &claim, &WorkerLimits::default())
        .await
        .unwrap();
    assert_eq!(mock.calls.load(Ordering::SeqCst), 0);
    assert_eq!(mock.checks.load(Ordering::SeqCst), 0);
    assert_eq!(f.status(&claimed).await.state, "cancelled");
    assert_eq!(
        f.status(&claimed).await.outcome.as_deref(),
        Some("cancelled_before_execution")
    );
    assert!(
        db::claim_bot_action(&f.db, now() + 1000)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(f.status(&old).await.state, "expired");
}

#[tokio::test]
async fn uncertain_and_failed_discord_results_do_not_change_ban_mirror() {
    for outcome in [
        Outcome::uncertain("discord_outcome_unknown"),
        Outcome::failed("discord_rejected"),
    ] {
        let f = Fixture::new();
        f.db.with_conn(|conn| {
            conn.execute_bounded(
                "INSERT INTO bans(guild_id,user_id,created_at) VALUES(10,99,'now')",
                params![],
                65_536,
            )?;
            Ok(())
        })
        .await
        .unwrap();
        let job = f.enqueue(10, "unban", unban(99)).await;
        let mock = MockDiscord {
            outcome,
            ..Default::default()
        };
        drain(&f.db, &mock, &WorkerLimits::default()).await.unwrap();
        drain(&f.db, &mock, &WorkerLimits::default()).await.unwrap();
        assert_eq!(mock.calls.load(Ordering::SeqCst), 1);
        assert_eq!(f.status(&job).await.state, outcome.state);
        assert!(db::list_bans(&f.db, 10, 10).await.unwrap()[0].active);
        if outcome.state == "uncertain" {
            assert!(
                db::enqueue_bot_action(
                    &f.db,
                    10,
                    42,
                    &f.request_key("retry"),
                    unban(99),
                    now(),
                    Limits::default()
                )
                .await
                .is_err()
            );
        }
    }
}

#[tokio::test]
async fn failed_receipt_rolls_back_local_effects_without_resending_discord() {
    let f = Fixture::new();
    f.db.with_conn(|conn| {
        conn.execute_bounded("INSERT INTO bans(guild_id,user_id,created_at) VALUES(10,99,'now')", params![], 65_536)?;
        conn.execute_batch_bounded("CREATE TRIGGER reject_action_audit BEFORE INSERT ON events BEGIN SELECT RAISE(ABORT,'injected receipt failure'); END", 65_536)?;
        Ok(())
    }).await.unwrap();
    let job = f.enqueue(10, "unban", unban(99)).await;
    let mock = MockDiscord::default();
    drain(&f.db, &mock, &WorkerLimits::default()).await.unwrap();
    assert_eq!(f.status(&job).await.state, "running");
    assert!(db::list_bans(&f.db, 10, 10).await.unwrap()[0].active);
    assert!(
        db::claim_bot_action(&f.db, now() + 1000)
            .await
            .unwrap()
            .is_none()
    );
    drain(&f.db, &mock, &WorkerLimits::default()).await.unwrap();
    assert_eq!(mock.calls.load(Ordering::SeqCst), 1);
    assert_eq!(f.status(&job).await.state, "uncertain");
}

#[tokio::test]
async fn log_channel_validation_and_revision_are_bot_owned() {
    let f = Fixture::new();
    let initial = db::get_config_version(&f.db).await.unwrap();
    let invalid = f.enqueue(10, "invalid", log_channel(Some(123))).await;
    drain(
        &f.db,
        &MockDiscord {
            valid_channel: false,
            ..Default::default()
        },
        &WorkerLimits::default(),
    )
    .await
    .unwrap();
    assert_eq!(f.status(&invalid).await.state, "failed");
    assert!(db::list_log_channels(&f.db, 10).await.unwrap().is_empty());
    assert_eq!(initial, db::get_config_version(&f.db).await.unwrap());
    let valid = f.enqueue(10, "valid", log_channel(Some(456))).await;
    drain(&f.db, &MockDiscord::default(), &WorkerLimits::default())
        .await
        .unwrap();
    assert_eq!(f.status(&valid).await.state, "succeeded");
    assert_eq!(
        db::list_log_channels(&f.db, 10).await.unwrap(),
        vec![("message_edit".into(), 456)]
    );
    assert_eq!(initial + 1, db::get_config_version(&f.db).await.unwrap());
    f.enqueue(10, "clear", log_channel(None)).await;
    drain(&f.db, &MockDiscord::default(), &WorkerLimits::default())
        .await
        .unwrap();
    assert!(db::list_log_channels(&f.db, 10).await.unwrap().is_empty());
    assert_eq!(initial + 2, db::get_config_version(&f.db).await.unwrap());
}

#[tokio::test]
async fn system_log_actions_saved_by_older_versions_cannot_restore_delivery() {
    let legacy = Action::SetLogChannel {
        event: "system".into(),
        channel_id: Some(456),
    };
    let f = Fixture::new();
    for (guild, receipt_already_running) in [(10, false), (20, true)] {
        let job = f.enqueue(guild, "legacy", log_channel(Some(456))).await;
        let error = db::enqueue_bot_action(
            &f.db,
            guild,
            42,
            &f.request_key("new"),
            legacy.clone(),
            now(),
            Limits::default(),
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "system log channels require approval in System log channels"
        );
        let id = job.id.clone();
        let payload = serde_json::to_string(&legacy).unwrap();
        f.db.with_conn(move |conn| {
            conn.execute_bounded(
                "UPDATE bot_actions SET payload=?1,resource='log:system' WHERE id=?2",
                params![payload, id],
                65_536,
            )?;
            Ok(())
        })
        .await
        .unwrap();
        if receipt_already_running {
            let claim = db::claim_bot_action(&f.db, now()).await.unwrap().unwrap();
            assert!(db::begin_bot_action(&f.db, &claim, now()).await.unwrap());
            assert!(
                db::finish_bot_action(&f.db, &claim, "succeeded", "log_channel_set")
                    .await
                    .unwrap()
            );
        } else {
            drain(&f.db, &MockDiscord::default(), &WorkerLimits::default())
                .await
                .unwrap();
        }
        assert_eq!(
            f.persisted_status(&job).await,
            ("failed".into(), Some("system_log_requires_approval".into()))
        );
        assert!(
            db::approved_system_log_destination(&f.db, guild)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            db::list_log_channels(&f.db, guild)
                .await
                .unwrap()
                .is_empty()
        );
    }
}

#[tokio::test]
async fn direct_config_write_supersedes_in_flight_log_action() {
    let f = Fixture::new();
    f.enqueue(10, "queued", log_channel(Some(123))).await;
    let claim = db::claim_bot_action(&f.db, now()).await.unwrap().unwrap();
    assert!(db::begin_bot_action(&f.db, &claim, now()).await.unwrap());
    db::upsert_log_channel(&f.db, 10, "message_edit", 456)
        .await
        .unwrap();
    assert!(
        !db::finish_bot_action(&f.db, &claim, "succeeded", "log_channel_set")
            .await
            .unwrap()
    );
    assert_eq!(f.status(&claim).await.state, "cancelled");
    assert_eq!(
        db::list_log_channels(&f.db, 10).await.unwrap(),
        vec![("message_edit".into(), 456)]
    );
    f.enqueue(10, "clear", log_channel(Some(789))).await;
    db::delete_log_channel(&f.db, 10, "message_edit")
        .await
        .unwrap();
    drain(&f.db, &MockDiscord::default(), &WorkerLimits::default())
        .await
        .unwrap();
    assert!(db::list_log_channels(&f.db, 10).await.unwrap().is_empty());
}

#[tokio::test]
async fn timeout_before_discord_mutation_is_failed_without_dispatch() {
    let f = Fixture::new();
    let job = f.enqueue(10, "unban", unban(99)).await;
    let mock = MockDiscord {
        slow_authorization: true,
        ..Default::default()
    };
    let limits = WorkerLimits {
        request_timeout_secs: 1,
        ..WorkerLimits::default()
    };
    drain(&f.db, &mock, &limits).await.unwrap();
    assert_eq!(mock.calls.load(Ordering::SeqCst), 0);
    assert_eq!(f.status(&job).await.state, "failed");
    assert_eq!(
        f.status(&job).await.outcome.as_deref(),
        Some("validation_timed_out")
    );
}

#[tokio::test]
async fn timeout_after_discord_dispatch_is_uncertain_and_never_resent() {
    let f = Fixture::new();
    let job = f.enqueue(10, "unban", unban(99)).await;
    let mock = MockDiscord {
        slow_unban: true,
        ..Default::default()
    };
    let limits = WorkerLimits {
        request_timeout_secs: 1,
        ..WorkerLimits::default()
    };
    drain(&f.db, &mock, &limits).await.unwrap();
    assert_eq!(f.status(&job).await.state, "uncertain");
    assert_eq!(
        f.status(&job).await.outcome.as_deref(),
        Some("request_timed_out")
    );
    drain(&f.db, &mock, &limits).await.unwrap();
    assert_eq!(mock.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn changed_discord_membership_never_dispatches_old_queued_work() {
    let f = Fixture::new();
    let job = f.enqueue(10, "membership", unban(99)).await;
    let mock = MockDiscord {
        membership_matches: false,
        ..MockDiscord::default()
    };
    drain(&f.db, &mock, &WorkerLimits::default()).await.unwrap();
    assert_eq!(mock.calls.load(Ordering::SeqCst), 0);
    assert_eq!(mock.checks.load(Ordering::SeqCst), 0);
    assert_eq!(
        f.status(&job).await.outcome.as_deref(),
        Some("bot_membership_changed")
    );
}

#[tokio::test]
async fn discord_timestamp_precision_skew_keeps_current_membership_valid() {
    struct CoarseDiscord {
        joined_at_ns: i64,
    }
    #[serenity::async_trait]
    impl DiscordActions for CoarseDiscord {
        async fn membership_matches(&self, _: &BotAction) -> Result<bool> {
            panic!("the live timestamp path must be used")
        }
        async fn membership_joined_at_ns(&self, _: &BotAction) -> Result<Option<i64>> {
            Ok(Some(self.joined_at_ns))
        }
        async fn authorized(&self, _: &BotAction) -> Result<bool> {
            Ok(true)
        }
        async fn valid_log_channel(&self, _: i64, _: i64) -> Result<bool> {
            Ok(true)
        }
        async fn unban(&self, _: i64, _: i64, _: &str) -> Outcome {
            panic!("this test dispatches only a local log-channel action")
        }
    }

    const PRECISE_JOIN: i64 = 1_591_971_316_123_000_000;
    const SECOND_ONLY_JOIN: i64 = 1_591_971_316_000_000_000;
    let f = Fixture::new();
    db::enroll_guild(&f.db, 10, PRECISE_JOIN).await.unwrap();
    let job = f
        .enqueue(10, "timestamp_precision", log_channel(Some(123)))
        .await;

    drain(
        &f.db,
        &CoarseDiscord {
            joined_at_ns: SECOND_ONLY_JOIN,
        },
        &WorkerLimits::default(),
    )
    .await
    .unwrap();

    assert_eq!(
        f.persisted_status(&job).await,
        ("succeeded".into(), Some("log_channel_set".into()))
    );
    assert_eq!(
        db::list_log_channels(&f.db, 10).await.unwrap(),
        vec![("message_edit".into(), 123)]
    );
}

#[tokio::test]
async fn later_same_second_membership_repairs_missed_rejoin_before_consuming_claim() {
    struct RejoinedDiscord;
    #[serenity::async_trait]
    impl DiscordActions for RejoinedDiscord {
        async fn membership_matches(&self, _: &BotAction) -> Result<bool> {
            Ok(false)
        }
        async fn membership_joined_at_ns(&self, _: &BotAction) -> Result<Option<i64>> {
            Ok(Some(2))
        }
        async fn authorized(&self, _: &BotAction) -> Result<bool> {
            panic!("a stale action must not reach actor authorization")
        }
        async fn valid_log_channel(&self, _: i64, _: i64) -> Result<bool> {
            panic!("a stale action must not validate its target channel")
        }
        async fn unban(&self, _: i64, _: i64, _: &str) -> Outcome {
            panic!("a stale action must not dispatch")
        }
    }

    let f = Fixture::new();
    let job = f
        .enqueue(10, "repair_membership", log_channel(Some(123)))
        .await;
    let app = crate::state::BotState::new(Default::default(), f.db.clone()).unwrap();
    app.activation.mark_lock_held(true);
    let old = db::guild_enrollment(&f.db, 10).await.unwrap().unwrap();
    app.tenant.activate(old).await.unwrap();

    drain_with_state(&app, &RejoinedDiscord, &WorkerLimits::default())
        .await
        .unwrap();

    let current = db::guild_enrollment(&f.db, 10).await.unwrap().unwrap();
    assert_eq!(current.joined_at_ns, 2);
    assert_ne!(current.id.as_str(), job.enrollment_id.as_deref().unwrap());
    assert_eq!(
        f.persisted_status(&job).await,
        ("cancelled".into(), Some("enrollment_ended".into()))
    );
    assert!(db::list_log_channels(&f.db, 10).await.unwrap().is_empty());
}

#[tokio::test]
async fn move_fence_racing_membership_repair_finishes_the_claim_without_dispatch() {
    struct FencedRepair<'a> {
        db: &'a Db,
        destination: db::guild_stores::StoreId,
    }
    #[serenity::async_trait]
    impl DiscordActions for FencedRepair<'_> {
        async fn membership_matches(&self, _: &BotAction) -> Result<bool> {
            Ok(false)
        }
        async fn membership_joined_at_ns(&self, job: &BotAction) -> Result<Option<i64>> {
            let guild_id = job.guild_id;
            {
                use jmodguard::db::SqlExecutor as _;
                let destination = self.destination.clone();
                self.db.with_conn(move |conn| {
                    conn.execute_bounded(
                        "INSERT INTO guild_write_fences(
                    guild_id,generation,phase,destination_store_id,destination_revision,created_at
                 ) VALUES(?1,?2,'freeze',?3,?2,unixepoch())",
                        libsql::params![guild_id, format!("{:032x}", 9u128), destination.as_str()],
                        64 * 1024 * 1024,
                    )?;
                    Ok(())
                })
            }
            .await?;
            Ok(Some(1_000_000_001))
        }
        async fn authorized(&self, _: &BotAction) -> Result<bool> {
            panic!("a fenced repair must not reach actor authorization")
        }
        async fn valid_log_channel(&self, _: i64, _: i64) -> Result<bool> {
            panic!("a fenced repair must not validate its target channel")
        }
        async fn unban(&self, _: i64, _: i64, _: &str) -> Outcome {
            panic!("a fenced repair must not dispatch")
        }
    }

    let f = Fixture::new();
    let job = f
        .enqueue(10, "fenced_membership_repair", log_channel(Some(123)))
        .await;
    let app = crate::state::BotState::new(Default::default(), f.db.clone()).unwrap();
    app.activation.mark_lock_held(true);
    let old = db::guild_enrollment(&f.db, 10).await.unwrap().unwrap();
    app.tenant.activate(old).await.unwrap();
    let destination = db::guild_stores::StoreId::new();
    db::guild_stores::register_store(
        &f.db,
        destination.clone(),
        db::guild_stores::StorePolicy::Dedicated { guild_id: 10 },
    )
    .await
    .unwrap();

    drain_with_state(
        &app,
        &FencedRepair {
            db: &f.db,
            destination,
        },
        &WorkerLimits::default(),
    )
    .await
    .unwrap();

    assert_eq!(
        f.persisted_status(&job).await,
        ("failed".into(), Some("guild_move_fenced".into()))
    );
    assert_eq!(
        db::guild_enrollment(&f.db, 10)
            .await
            .unwrap()
            .unwrap()
            .joined_at_ns,
        1
    );
    assert!(db::list_log_channels(&f.db, 10).await.unwrap().is_empty());
}

#[tokio::test]
async fn departure_during_authorization_blocks_dispatch() {
    struct DepartDuringCheck<'a>(&'a Db);
    #[serenity::async_trait]
    impl DiscordActions for DepartDuringCheck<'_> {
        async fn membership_matches(&self, _: &BotAction) -> Result<bool> {
            Ok(true)
        }
        async fn authorized(&self, job: &BotAction) -> Result<bool> {
            db::retire_guild_enrollment(self.0, job.guild_id, job.joined_at_ns.unwrap()).await?;
            Ok(true)
        }
        async fn valid_log_channel(&self, _: i64, _: i64) -> Result<bool> {
            panic!("unexpected channel validation")
        }
        async fn unban(&self, _: i64, _: i64, _: &str) -> Outcome {
            panic!("must not dispatch after retirement")
        }
    }
    let f = Fixture::new();
    f.enqueue(10, "departure", unban(99)).await;
    drain(&f.db, &DepartDuringCheck(&f.db), &WorkerLimits::default())
        .await
        .unwrap();
    assert!(db::recent_bot_actions(&f.db, 10).await.unwrap().is_empty());
}

#[test]
fn unban_results_distinguish_unknown_ban_from_other_rejections() {
    assert_eq!(
        classify_unban_response(404, 10026),
        Outcome::succeeded("already_unbanned")
    );
    for (status, code) in [(403, 50013), (404, 10004), (404, 10003), (429, 0), (400, 0)] {
        assert_eq!(
            classify_unban_response(status, code),
            Outcome::failed("discord_rejected")
        );
    }
    for status in [408, 500, 502, 503] {
        assert_eq!(
            classify_unban_response(status, 0),
            Outcome::uncertain("discord_outcome_unknown")
        );
    }
}

#[tokio::test]
async fn verification_errors_do_not_dispatch_or_change_log_settings() {
    for (phase, expected) in [
        ("membership", "bot_membership_check_unavailable"),
        ("permission", "permission_check_unavailable"),
        ("channel", "channel_check_unavailable"),
    ] {
        let f = Fixture::new();
        let job = f.enqueue(10, phase, log_channel(Some(123))).await;
        let mock = MockDiscord {
            check_error: Some(phase),
            ..Default::default()
        };
        drain(&f.db, &mock, &WorkerLimits::default()).await.unwrap();
        let result = f.status(&job).await;
        assert_eq!(result.state, "failed");
        assert_eq!(result.outcome.as_deref(), Some(expected));
        assert_eq!(mock.calls.load(Ordering::SeqCst), 0);
        assert!(db::list_log_channels(&f.db, 10).await.unwrap().is_empty());
    }
}

#[tokio::test]
async fn invalid_worker_limits_leave_pending_work_untouched_and_batches_are_bounded() {
    let f = Fixture::new();
    let job = f.enqueue(10, "first", unban(98)).await;
    f.enqueue(10, "second", unban(99)).await;
    let mock = MockDiscord::default();
    for limits in [
        WorkerLimits {
            batch_size: 0,
            ..Default::default()
        },
        WorkerLimits {
            request_timeout_secs: 0,
            ..Default::default()
        },
        WorkerLimits {
            batch_size: 65,
            ..Default::default()
        },
        WorkerLimits {
            request_timeout_secs: 121,
            ..Default::default()
        },
    ] {
        assert!(drain(&f.db, &mock, &limits).await.is_err());
        assert_eq!(f.status(&job).await.state, "pending");
    }
    drain(
        &f.db,
        &mock,
        &WorkerLimits {
            batch_size: 1,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(mock.calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        db::recent_bot_actions(&f.db, 10)
            .await
            .unwrap()
            .iter()
            .filter(|j| j.state == "pending")
            .count(),
        1
    );
    drain(&f.db, &mock, &WorkerLimits::default()).await.unwrap();
    assert_eq!(mock.calls.load(Ordering::SeqCst), 2);
    drain(&f.db, &mock, &WorkerLimits::default()).await.unwrap();
    assert_eq!(mock.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn modified_claim_payload_cannot_reach_discord() {
    let f = Fixture::new();
    f.enqueue(10, "claim", unban(99)).await;
    let original = db::claim_bot_action(&f.db, now()).await.unwrap().unwrap();
    let mut forged = original.clone();
    forged.action = unban(100);
    let mock = MockDiscord::default();
    execute(&f.db, &mock, &forged, &WorkerLimits::default())
        .await
        .unwrap();
    assert_eq!(mock.checks.load(Ordering::SeqCst), 0);
    assert_eq!(mock.calls.load(Ordering::SeqCst), 0);
    assert_eq!(f.status(&original).await.state, "claimed");
    execute(&f.db, &mock, &original, &WorkerLimits::default())
        .await
        .unwrap();
    assert_eq!(mock.calls.load(Ordering::SeqCst), 1);
}

#[test]
fn rest_actor_permissions_use_current_roles_and_action_specific_authority() {
    use serenity::model::guild::{Member, PartialGuild, Role};
    use serenity::model::id::RoleId;
    let mut guild: PartialGuild = serde_json::from_value(serde_json::json!({
        "id":"10", "name":"fixture", "owner_id":"11", "verification_level":0,
        "default_message_notifications":0, "explicit_content_filter":0, "roles":[],
        "emojis":[], "features":[], "mfa_level":0, "system_channel_flags":0,
        "premium_tier":0, "preferred_locale":"en-US", "nsfw_level":0,
        "stickers":[], "premium_progress_bar_enabled":false
    }))
    .unwrap();
    let mut member = Member::default();
    member.user.id = UserId::new(42);
    let mut role = Role::default();
    role.id = RoleId::new(20);
    member.roles = vec![role.id];
    let sync = Action::MemberSync {
        operation: jmodguard::bot_actions::MemberSyncOperation::Retry,
    };
    for (permissions, can_unban, can_configure) in [
        (Permissions::empty(), false, false),
        (Permissions::MANAGE_GUILD, false, true),
        (Permissions::BAN_MEMBERS, true, false),
        (Permissions::ADMINISTRATOR, true, true),
    ] {
        role.permissions = permissions;
        guild.roles.insert(role.id, role.clone());
        assert_eq!(actor_authorized(&guild, &member, &unban(99)), can_unban);
        assert_eq!(actor_authorized(&guild, &member, &ban(99, None)), can_unban);
        assert_eq!(actor_authorized(&guild, &member, &sync), can_configure);
        assert_eq!(
            actor_authorized(&guild, &member, &log_channel(None)),
            can_configure
        );
    }
    member.roles.clear(); // A removed role cannot keep cached administrator authority.
    assert!(!actor_authorized(&guild, &member, &unban(99)));

    member.roles = vec![role.id];
    role.permissions = Permissions::BAN_MEMBERS | Permissions::MANAGE_GUILD;
    guild.roles.insert(role.id, role.clone());
    member.communication_disabled_until =
        Some(serenity::model::Timestamp::from_unix_timestamp(now() + 3600).unwrap());
    for action in [unban(99), log_channel(Some(123)), log_channel(None)] {
        assert!(!actor_authorized(&guild, &member, &action));
    }
    for timeout in [
        None,
        Some(serenity::model::Timestamp::from_unix_timestamp(now() - 1).unwrap()),
    ] {
        member.communication_disabled_until = timeout;
        assert!(actor_authorized(&guild, &member, &unban(99)));
        assert!(actor_authorized(&guild, &member, &log_channel(None)));
    }
    member.communication_disabled_until =
        Some(serenity::model::Timestamp::from_unix_timestamp(now() + 3600).unwrap());
    role.permissions = Permissions::ADMINISTRATOR;
    guild.roles.insert(role.id, role);
    assert!(actor_authorized(&guild, &member, &unban(99)));
    assert!(actor_authorized(&guild, &member, &log_channel(None)));
    member.roles.clear();
    guild.owner_id = member.user.id;
    assert!(actor_authorized(&guild, &member, &unban(99)));
    assert!(actor_authorized(&guild, &member, &log_channel(None)));
}

#[tokio::test]
async fn local_completion_deadline_does_not_discard_a_known_remote_outcome() {
    for action in [log_channel(Some(123)), log_channel(None), unban(99)] {
        let f = Fixture::new();
        f.enroll_old_action(action.clone()).await;
        let claim = db::claim_bot_action(&f.db, now() - 1000)
            .await
            .unwrap()
            .unwrap();
        assert!(
            db::begin_bot_action(&f.db, &claim, now() - 1000)
                .await
                .unwrap()
        );
        let version = db::get_config_version(&f.db).await.unwrap();
        assert!(
            db::finish_dispatched_bot_action(&f.db, &claim, "succeeded", "confirmed", None)
                .await
                .unwrap()
        );
        let status = f.status(&claim).await;
        if matches!(action, Action::Unban { .. }) {
            assert_eq!(status.state, "succeeded");
            assert_eq!(status.outcome.as_deref(), Some("confirmed"));
        } else {
            assert_eq!(status.state, "failed");
            assert_eq!(status.outcome.as_deref(), Some("expired_before_execution"));
            assert!(db::list_log_channels(&f.db, 10).await.unwrap().is_empty());
        }
        assert_eq!(db::get_config_version(&f.db).await.unwrap(), version);
    }
}

impl Fixture {
    async fn enroll_old_action(&self, action: Action) {
        db::enroll_guild(&self.db, 10, 1).await.unwrap();
        db::enqueue_bot_action(
            &self.db,
            10,
            42,
            &format!("{}_old", now() - 1000),
            action,
            now() - 1000,
            Limits::default(),
        )
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn configuration_or_membership_change_during_channel_validation_wins() {
    use std::sync::Arc;
    struct PausedChannel {
        entered: Arc<tokio::sync::Notify>,
        resume: Arc<tokio::sync::Notify>,
    }
    #[serenity::async_trait]
    impl DiscordActions for PausedChannel {
        async fn membership_matches(&self, _: &BotAction) -> Result<bool> {
            Ok(true)
        }
        async fn authorized(&self, _: &BotAction) -> Result<bool> {
            Ok(true)
        }
        async fn valid_log_channel(&self, _: i64, _: i64) -> Result<bool> {
            self.entered.notify_one();
            self.resume.notified().await;
            Ok(true)
        }
        async fn unban(&self, _: i64, _: i64, _: &str) -> Outcome {
            panic!("not an unban")
        }
    }
    for retire in [false, true] {
        let f = Fixture::new();
        let original = f.enqueue(10, "channel", log_channel(Some(123))).await;
        let claim = db::claim_bot_action(&f.db, now()).await.unwrap().unwrap();
        let entered = Arc::new(tokio::sync::Notify::new());
        let resume = Arc::new(tokio::sync::Notify::new());
        let discord = PausedChannel {
            entered: entered.clone(),
            resume: resume.clone(),
        };
        let worker_db = f.db.clone();
        let worker = tokio::spawn(async move {
            execute(&worker_db, &discord, &claim, &WorkerLimits::default()).await
        });
        entered.notified().await;
        if retire {
            db::retire_guild_enrollment(&f.db, 10, 1).await.unwrap();
            db::enroll_guild(&f.db, 10, 2).await.unwrap();
        }
        db::upsert_log_channel(&f.db, 10, "message_edit", 456)
            .await
            .unwrap();
        let before = db::get_primary_versions(&f.db).await.unwrap();
        resume.notify_one();
        worker.await.unwrap().unwrap();
        assert_eq!(
            db::list_log_channels(&f.db, 10).await.unwrap(),
            vec![("message_edit".into(), 456)]
        );
        assert_eq!(
            db::get_primary_versions(&f.db)
                .await
                .unwrap()
                .config_revision,
            before.config_revision
        );
        if retire {
            assert!(
                db::bot_action(&f.db, 10, &original.id)
                    .await
                    .unwrap()
                    .is_none()
            );
        } else {
            assert_eq!(f.status(&original).await.state, "cancelled");
        }
    }
}

#[tokio::test]
async fn aborted_worker_does_not_reclaim_a_dispatched_mutation() {
    use std::sync::Arc;
    struct PendingUnban(Arc<tokio::sync::Notify>);
    #[serenity::async_trait]
    impl DiscordActions for PendingUnban {
        async fn membership_matches(&self, _: &BotAction) -> Result<bool> {
            Ok(true)
        }
        async fn authorized(&self, _: &BotAction) -> Result<bool> {
            Ok(true)
        }
        async fn valid_log_channel(&self, _: i64, _: i64) -> Result<bool> {
            panic!("not a log change")
        }
        async fn unban(&self, _: i64, _: i64, _: &str) -> Outcome {
            self.0.notify_one();
            std::future::pending().await
        }
    }
    let f = Fixture::new();
    let original = f.enqueue(10, "abort", unban(99)).await;
    let claim = db::claim_bot_action(&f.db, now()).await.unwrap().unwrap();
    let entered = Arc::new(tokio::sync::Notify::new());
    let discord = PendingUnban(entered.clone());
    let worker_db = f.db.clone();
    let worker = tokio::spawn(async move {
        execute(&worker_db, &discord, &claim, &WorkerLimits::default()).await
    });
    entered.notified().await;
    worker.abort();
    assert!(worker.await.unwrap_err().is_cancelled());
    assert_eq!(f.status(&original).await.state, "running");
    assert!(
        db::claim_bot_action(&f.db, original.expires_at + 1)
            .await
            .unwrap()
            .is_none()
    );
    let mock = MockDiscord::default();
    drain(&f.db, &mock, &WorkerLimits::default()).await.unwrap();
    assert_eq!(mock.calls.load(Ordering::SeqCst), 0);
    assert_eq!(f.status(&original).await.state, "uncertain");
}

#[tokio::test]
async fn rejected_completion_reports_outcome_without_overwriting_or_resending() {
    // Other tests exercise the same tracing callsite without a subscriber.
    // Capture diagnostics in an isolated process rather than installing a global
    // subscriber that would alter logging for the entire parallel test suite.
    const CHILD: &str = "JMODGUARD_RECEIPT_LOG_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "action_worker::tests::rejected_completion_reports_outcome_without_overwriting_or_resending",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    use parking_lot::Mutex;
    use std::io::Write;
    use std::sync::Arc;
    use tracing::instrument::WithSubscriber;

    #[derive(Clone)]
    struct CapturedLog(Arc<Mutex<Vec<u8>>>);
    impl Write for CapturedLog {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().write(bytes)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    struct SupersedeDuringDispatch<'a> {
        db: &'a Db,
        calls: AtomicUsize,
    }
    #[serenity::async_trait]
    impl DiscordActions for SupersedeDuringDispatch<'_> {
        async fn membership_matches(&self, _: &BotAction) -> Result<bool> {
            Ok(true)
        }
        async fn authorized(&self, _: &BotAction) -> Result<bool> {
            Ok(true)
        }
        async fn valid_log_channel(&self, guild: i64, _: i64) -> Result<bool> {
            db::upsert_log_channel(self.db, guild, "message_edit", 456).await?;
            Ok(true)
        }
        async fn unban(&self, guild: i64, _: i64, _: &str) -> Outcome {
            self.calls.fetch_add(1, Ordering::SeqCst);
            db::retire_guild_enrollment(self.db, guild, 1)
                .await
                .unwrap();
            db::enroll_guild(self.db, guild, 2).await.unwrap();
            Outcome::succeeded("unbanned")
        }
    }

    let log = CapturedLog(Arc::new(Mutex::new(Vec::new())));
    let writer = log.clone();
    let subscriber = tracing::Dispatch::new(
        tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish(),
    );
    for action in [unban(99), log_channel(Some(123))] {
        log.0.lock().clear();
        let f = Fixture::new();
        let remote = matches!(action, Action::Unban { .. });
        // Keep the retired receipt until the placed-guild erasure worker runs.
        let store = db::guild_stores::StoreId::new();
        db::guild_stores::register_store(
            &f.db,
            store.clone(),
            db::guild_stores::StorePolicy::Shared,
        )
        .await
        .unwrap();
        db::guild_stores::assign_initial_placement(&f.db, 10, store)
            .await
            .unwrap();
        let job = f.enqueue(10, "rejected_receipt", action).await;
        let claim = db::claim_bot_action(&f.db, now()).await.unwrap().unwrap();
        let discord = SupersedeDuringDispatch {
            db: &f.db,
            calls: AtomicUsize::new(0),
        };
        execute(&f.db, &discord, &claim, &WorkerLimits::default())
            .with_subscriber(subscriber.clone())
            .await
            .unwrap();
        let output = String::from_utf8(log.0.lock().clone()).unwrap();
        assert!(
            output.contains("bot action completion rejected"),
            "{output}"
        );
        assert!(output.contains(&job.id), "{output}");
        assert!(output.contains("reported_state=\"succeeded\""), "{output}");
        let outcome = if remote {
            "unbanned"
        } else {
            "log_channel_set"
        };
        assert!(output.contains(outcome), "{output}");
        assert!(
            output.contains(&format!("mutation_started={remote}")),
            "{output}"
        );
        execute(&f.db, &discord, &claim, &WorkerLimits::default())
            .await
            .unwrap();
        let id = job.id.clone();
        let (state, outcome): (String, String) =
            f.db.with_conn(move |conn| {
                conn.query_row(
                    "SELECT state,outcome FROM bot_actions WHERE id=?1",
                    params![id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
            })
            .await
            .unwrap();
        if remote {
            assert_eq!(
                (state.as_str(), outcome.as_str()),
                ("uncertain", "enrollment_ended")
            );
            assert_eq!(discord.calls.load(Ordering::SeqCst), 1);
        } else {
            assert_eq!(
                (state.as_str(), outcome.as_str()),
                ("cancelled", "superseded_by_config_write")
            );
            assert_eq!(
                db::list_log_channels(&f.db, 10).await.unwrap(),
                vec![("message_edit".into(), 456)]
            );
            assert_eq!(discord.calls.load(Ordering::SeqCst), 0);
        }
        assert!(
            db::query_events(&f.db, 10, None, None, 10)
                .await
                .unwrap()
                .is_empty()
        );
        let reopened = Db::open(&f.path, 2).unwrap();
        assert!(
            db::claim_bot_action(&reopened, now() + 1000)
                .await
                .unwrap()
                .is_none()
        );
    }
}

#[tokio::test]
async fn revoked_server_admin_cannot_dispatch_an_old_dashboard_action_after_regrant() {
    let f = Fixture::new();
    let app = crate::state::BotState::new(Default::default(), f.db.clone()).unwrap();
    app.activation.mark_lock_held(true);
    let guild = 10;
    let actor = 42;
    let enrollment = db::enroll_guild(&f.db, guild, 1).await.unwrap().unwrap();
    app.tenant.activate(enrollment).await.unwrap();
    db::grant_server_admin(&f.db, actor).await.unwrap();
    let (grant, _) = db::server_admin_enrollments(&f.db, actor).await.unwrap();
    db::request_server_enrollment(
        &f.db,
        actor,
        grant.grant_id.clone(),
        guild,
        "Delegated".into(),
    )
    .await
    .unwrap();
    let requests = db::pending_server_enrollments(&f.db).await.unwrap();
    let request_id = requests[0].request_id.clone();
    db::approve_server_enrollment(&f.db, guild, request_id.clone(), 2)
        .await
        .unwrap();
    db::finish_server_enrollment(&f.db, guild, actor, request_id)
        .await
        .unwrap();
    let enqueue = async |key, subject| {
        db::enqueue_bot_action(
            &f.db,
            guild,
            actor,
            &f.request_key(key),
            unban(subject),
            now(),
            Limits::default(),
        )
        .await
        .unwrap()
    };
    let request = enqueue("running-delegated", 97).await;
    let running = db::claim_bot_action(&f.db, now()).await.unwrap().unwrap();
    assert_eq!(running.id, request.id);
    assert!(db::begin_bot_action(&f.db, &running, now()).await.unwrap());
    let request = enqueue("claimed-delegated", 98).await;
    let claimed = db::claim_bot_action(&f.db, now()).await.unwrap().unwrap();
    assert_eq!(claimed.id, request.id);
    let pending = enqueue("pending-delegated", 99).await;

    db::revoke_server_admin(&f.db, actor, grant.grant_id)
        .await
        .unwrap();
    let began_after_revocation = db::begin_bot_action(&f.db, &claimed, now()).await.unwrap();
    db::grant_server_admin(&f.db, actor).await.unwrap();
    let (replacement, _) = db::server_admin_enrollments(&f.db, actor).await.unwrap();
    db::request_server_enrollment(
        &f.db,
        actor,
        replacement.grant_id,
        guild,
        "Delegated".into(),
    )
    .await
    .unwrap();
    let requests = db::pending_server_enrollments(&f.db).await.unwrap();
    let request_id = requests[0].request_id.clone();
    db::approve_server_enrollment(&f.db, guild, request_id.clone(), 3)
        .await
        .unwrap();
    db::finish_server_enrollment(&f.db, guild, actor, request_id)
        .await
        .unwrap();
    assert!(
        db::dashboard_guild_enrollment(&f.db, guild)
            .await
            .unwrap()
            .unwrap()
            .1
            .permits(actor as u64)
    );

    let discord = MockDiscord::default();
    drain_with_state(&app, &discord, &WorkerLimits::default())
        .await
        .unwrap();
    assert_eq!(
        db::bot_action_dispatch(&f.db, &running).await.unwrap(),
        db::BotActionDispatch::PermissionRevoked
    );

    // Simulate a restart before the worker performs the final dispatch check.
    let reopened = Db::open(&f.path, 2).unwrap();
    let expired_at = claimed.expires_at;
    assert!(
        db::claim_bot_action(&reopened, expired_at)
            .await
            .unwrap()
            .is_none()
    );
    db::enqueue_bot_action(
        &reopened,
        guild,
        actor,
        &format!("{expired_at}_replacement-delegated"),
        unban(98),
        expired_at,
        Limits::default(),
    )
    .await
    .unwrap();
    assert!(!began_after_revocation);
    for job in [&claimed, &pending] {
        assert_eq!(
            f.persisted_status(job).await,
            ("failed".into(), Some("permission_revoked".into()))
        );
    }
    assert!(!db::begin_bot_action(&f.db, &claimed, now()).await.unwrap());
    assert_eq!(
        f.persisted_status(&running).await,
        ("uncertain".into(), Some("worker_outcome_unknown".into()))
    );
    assert_eq!(discord.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn known_noop_unban_does_not_consume_a_future_external_echo() {
    for (outcome, expect_echo) in [
        (Outcome::succeeded("already_unbanned"), false),
        (Outcome::succeeded("unbanned"), true),
        (Outcome::failed("discord_rejected"), false),
        (Outcome::uncertain("discord_outcome_unknown"), true),
    ] {
        let f = Fixture::new();
        let app = crate::state::BotState::new(Default::default(), f.db.clone()).unwrap();
        app.activation.mark_lock_held(true);
        let job = f.enqueue(10, "echo", unban(99)).await;
        let e = db::guild_enrollment(&f.db, 10).await.unwrap().unwrap();
        app.tenant.activate(e).await.unwrap();
        let mock = MockDiscord {
            outcome,
            ..Default::default()
        };
        drain_with_state(&app, &mock, &WorkerLimits::default())
            .await
            .unwrap();
        assert_eq!(f.status(&job).await.state, outcome.state);
        assert_eq!(
            app.consume_gateway_case_suppression(crate::state::GatewayCaseAction::Unban, 10, 99),
            expect_echo
        );
        assert!(!app.consume_gateway_case_suppression(
            crate::state::GatewayCaseAction::Unban,
            10,
            99
        ));
    }
}

#[tokio::test]
async fn queued_unban_links_a_bot_audit_without_subject_search() {
    let f = Fixture::new();
    let app = crate::state::BotState::new(Default::default(), f.db.clone()).unwrap();
    app.activation.mark_lock_held(true);
    let job = f.enqueue(10, "audit", unban(99)).await;
    let enrollment = db::guild_enrollment(&f.db, 10).await.unwrap().unwrap();
    app.tenant.activate(enrollment.clone()).await.unwrap();
    drain_with_state(
        &app,
        &MockDiscord {
            outcome: Outcome::succeeded("unbanned"),
            ..Default::default()
        },
        &WorkerLimits::default(),
    )
    .await
    .unwrap();
    crate::cases::await_discord_audit(
        &app,
        7,
        8,
        crate::db::guild_data::CaseAction::Unban,
        10,
        99,
        321,
    )
    .await;
    crate::cases::await_discord_audit(
        &app,
        7,
        7,
        crate::db::guild_data::CaseAction::Unban,
        10,
        99,
        321,
    )
    .await;
    let (store, scope) = app.tenant.live(enrollment).await.unwrap();
    let by_application = store
        .case_for_source(
            scope.clone(),
            crate::db::guild_data::CaseSource::Application {
                operation_id: crate::db::guild_data::CaseId::try_from(job.id).unwrap(),
            },
        )
        .await
        .unwrap()
        .unwrap();
    let by_audit = store
        .case_for_source(
            scope,
            crate::db::guild_data::CaseSource::DiscordAudit { entry_id: 321 },
        )
        .await
        .unwrap()
        .unwrap();
    assert!(!by_audit.removed);
    assert_eq!(by_application.id, by_audit.id);
}

#[tokio::test]
async fn already_unbanned_does_not_bind_a_later_real_unban_audit() {
    let f = Fixture::new();
    let app = crate::state::BotState::new(Default::default(), f.db.clone()).unwrap();
    app.activation.mark_lock_held(true);
    let noop_job = f.enqueue(10, "noop", unban(99)).await;
    let enrollment = db::guild_enrollment(&f.db, 10).await.unwrap().unwrap();
    app.tenant.activate(enrollment.clone()).await.unwrap();
    drain_with_state(
        &app,
        &MockDiscord {
            outcome: Outcome::succeeded("already_unbanned"),
            ..Default::default()
        },
        &WorkerLimits::default(),
    )
    .await
    .unwrap();
    let (store, scope) = app.tenant.live(enrollment.clone()).await.unwrap();
    assert!(store.get_member(scope, 99).await.unwrap().is_none());
    let real_job = f.enqueue(10, "real", unban(99)).await;
    drain_with_state(
        &app,
        &MockDiscord {
            outcome: Outcome::succeeded("unbanned"),
            ..Default::default()
        },
        &WorkerLimits::default(),
    )
    .await
    .unwrap();
    crate::cases::await_discord_audit(
        &app,
        7,
        7,
        crate::db::guild_data::CaseAction::Unban,
        10,
        99,
        555,
    )
    .await;
    let (store, scope) = app.tenant.live(enrollment).await.unwrap();
    let noop_case = store
        .case_for_source(
            scope.clone(),
            crate::db::guild_data::CaseSource::Application {
                operation_id: crate::db::guild_data::CaseId::try_from(noop_job.id).unwrap(),
            },
        )
        .await
        .unwrap()
        .unwrap();
    let real_case = store
        .case_for_source(
            scope.clone(),
            crate::db::guild_data::CaseSource::Application {
                operation_id: crate::db::guild_data::CaseId::try_from(real_job.id).unwrap(),
            },
        )
        .await
        .unwrap()
        .unwrap();
    let audit_case = store
        .case_for_source(
            scope.clone(),
            crate::db::guild_data::CaseSource::DiscordAudit { entry_id: 555 },
        )
        .await
        .unwrap();
    let noop_data = store
        .case(
            scope.clone(),
            noop_case.id.clone(),
            crate::db::guild_data::CaseLimits::default(),
        )
        .await
        .unwrap()
        .unwrap();
    let real_data = store
        .case(
            scope.clone(),
            real_case.id.clone(),
            crate::db::guild_data::CaseLimits::default(),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        noop_data.outcome,
        crate::db::guild_data::CaseOutcome::Attempted
    );
    assert_eq!(
        real_data.outcome,
        crate::db::guild_data::CaseOutcome::Succeeded
    );
    let member = store.get_member(scope, 99).await.unwrap().unwrap();
    assert!(member.ever_banned);
    assert!(!member.is_banned);
    assert_ne!(noop_case.id, real_case.id);
    assert_eq!(
        audit_case.as_ref().map(|m| m.id.as_str()),
        Some(real_case.id.as_str())
    );
}

/// Arms a deadline on the user's current ban row, as a timed-ban command does.
async fn arm_expiry(
    db: &Db,
    enrollment: db::GuildEnrollment,
    user: i64,
    expires_at: i64,
) -> Result<()> {
    let ban = db::active_ban_row(db, enrollment.guild_id, user)
        .await?
        .expect("active ban");
    db::set_ban_expiry(db, enrollment, ban, user, expires_at).await
}

#[tokio::test]
async fn scheduler_combines_idle_checks_and_runs_actions_before_expiries() {
    const GUILD: i64 = 10;
    const ACTION_USER: i64 = 20;
    const EXPIRY_USER: i64 = 21;

    for (action_due, expiry_due) in [(false, false), (true, false), (false, true), (true, true)] {
        let probe = std::sync::Arc::new(db::StartupProbe::default());
        let f = {
            let _probe = db::enter_startup_probe(Some(probe.clone()));
            Fixture::new()
        };
        let app = crate::state::BotState::new(Default::default(), f.db.clone()).unwrap();
        app.activation.mark_lock_held(true);
        let action = if action_due {
            Some(f.enqueue(GUILD, "queued", unban(ACTION_USER)).await)
        } else {
            None
        };
        if expiry_due {
            let enrollment = db::enroll_guild(&f.db, GUILD, 1).await.unwrap().unwrap();
            db::record_ban(&f.db, GUILD, EXPIRY_USER, None, "temporary")
                .await
                .unwrap();
            arm_expiry(&f.db, enrollment, EXPIRY_USER, f.request_time - 1)
                .await
                .unwrap();
        }
        let queries = probe.queries();
        let transactions = probe.transactions();
        let discord = MockDiscord::default();
        drain_with_state(&app, &discord, &WorkerLimits::default())
            .await
            .unwrap();

        let expected: Vec<_> = action_due
            .then_some((GUILD, ACTION_USER, "test reason".into()))
            .into_iter()
            .chain(expiry_due.then_some((GUILD, EXPIRY_USER, "Ban duration expired".into())))
            .collect();
        assert_eq!(*discord.unbans.lock(), expected);
        if let Some(action) = action {
            assert_eq!(
                f.persisted_status(&action).await,
                ("succeeded".into(), Some("unbanned".into()))
            );
        }
        if !action_due && !expiry_due {
            assert_eq!(
                probe.queries() - queries,
                1,
                "idle tick advisory statements"
            );
            assert_eq!(probe.transactions(), transactions);
        }
    }
}

#[tokio::test]
async fn scheduler_checks_ban_expiry_after_an_advised_claim_timeout() {
    const GUILD: i64 = 10;
    const EXPIRY_USER: i64 = 21;

    for error in [
        db::test_database_operation_timeout_error(),
        anyhow::anyhow!("TRANSACTION_TIMEOUT"),
    ] {
        let f = Fixture::new();
        let app = crate::state::BotState::new(Default::default(), f.db.clone()).unwrap();
        app.activation.mark_lock_held(true);
        let action = f.enqueue(GUILD, "queued", unban(20)).await;
        let enrollment = db::enroll_guild(&f.db, GUILD, 1).await.unwrap().unwrap();
        db::record_ban(&f.db, GUILD, EXPIRY_USER, None, "temporary")
            .await
            .unwrap();
        arm_expiry(&f.db, enrollment, EXPIRY_USER, f.request_time - 1)
            .await
            .unwrap();
        let discord = MockDiscord::default();

        drain_actions_then_expire_bans(&app, &discord, &WorkerLimits::default(), Some(Err(error)))
            .await
            .unwrap();

        assert_eq!(f.persisted_status(&action).await, ("pending".into(), None));
        assert_eq!(
            *discord.unbans.lock(),
            [(GUILD, EXPIRY_USER, "Ban duration expired".into())]
        );
        assert!(
            db::active_ban_row(&f.db, GUILD, EXPIRY_USER)
                .await
                .unwrap()
                .is_none()
        );
    }
}

#[tokio::test]
async fn scheduler_preserves_an_indeterminate_advised_claim_timeout() {
    let f = Fixture::new();
    let app = crate::state::BotState::new(Default::default(), f.db.clone()).unwrap();
    let error = db::test_database_commit_indeterminate_error().context("TRANSACTION_TIMEOUT");
    let result = drain_actions_then_expire_bans(
        &app,
        &MockDiscord::default(),
        &WorkerLimits::default(),
        Some(Err(error)),
    )
    .await
    .expect_err("indeterminate commits must be reported");
    assert!(db::is_database_commit_indeterminate(&result));
}

#[tokio::test]
async fn stale_action_advisory_opens_no_primary_write_transaction() {
    const GUILD: i64 = 10;

    for fenced_overdue in [false, true] {
        let probe = std::sync::Arc::new(db::StartupProbe::default());
        let primary = {
            let _probe = db::enter_startup_probe(Some(probe.clone()));
            Fixture::new()
        };
        let replica = Fixture::new();
        let hinted = replica.enqueue(GUILD, "queued", unban(20)).await;
        let (action, now) = if fenced_overdue {
            let action = primary.enqueue(GUILD, "queued", unban(20)).await;
            primary.fence_guild(GUILD).await;
            let now = action.expires_at;
            (Some(action), now)
        } else {
            (None, hinted.created_at)
        };
        assert_eq!(
            db::bot_work_due(&replica.db, now, &[]).await.unwrap(),
            db::BotWorkDue::Action
        );

        let app = crate::state::BotState::new(Default::default(), primary.db.clone()).unwrap();
        app.activation.mark_lock_held(true);
        let discord = MockDiscord::default();
        let immediate = probe.immediate();
        drain_with_advisory_db(&app, &replica.db, &discord, &WorkerLimits::default(), now)
            .await
            .unwrap();

        assert_eq!(
            probe.immediate(),
            immediate,
            "a stale hint must skip the write transaction that creates mutation receipts on remote databases"
        );
        assert_eq!(discord.calls.load(Ordering::SeqCst), 0);
        if let Some(action) = action {
            assert_eq!(
                primary.persisted_status(&action).await,
                ("pending".into(), None),
                "fenced overdue work alone must not record an expiry outcome"
            );
        }
    }
}

#[tokio::test]
async fn advised_action_wake_reconciles_overdue_work_without_dispatch() {
    for (was_running, state, outcome) in [
        (false, "expired", "expired_before_execution"),
        (true, "uncertain", "worker_outcome_unknown"),
    ] {
        let f = Fixture::new();
        let action = f.enqueue(10, "overdue", unban(20)).await;
        if was_running {
            let claim = db::claim_bot_action(&f.db, action.created_at)
                .await
                .unwrap()
                .unwrap();
            assert!(
                db::begin_bot_action(&f.db, &claim, action.created_at)
                    .await
                    .unwrap()
            );
        }
        let app = crate::state::BotState::new(Default::default(), f.db.clone()).unwrap();
        app.activation.mark_lock_held(true);
        let discord = MockDiscord::default();

        drain_with_advisory_db(
            &app,
            &f.db,
            &discord,
            &WorkerLimits::default(),
            action.expires_at,
        )
        .await
        .unwrap();

        assert_eq!(discord.calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            f.persisted_status(&action).await,
            (state.into(), Some(outcome.into()))
        );
    }
}

#[tokio::test]
async fn scheduler_revalidates_stale_hits_and_falls_back_on_an_advisory_error() {
    const GUILD: i64 = 10;
    const ACTION_USER: i64 = 20;
    const EXPIRY_USER: i64 = 21;

    let primary = Fixture::new();
    let replica = Fixture::new();
    let app = crate::state::BotState::new(Default::default(), primary.db.clone()).unwrap();
    app.activation.mark_lock_held(true);
    let discord = MockDiscord::default();
    let limits = WorkerLimits::default();
    let now = primary.request_time;
    let action = primary.enqueue(GUILD, "queued", unban(ACTION_USER)).await;
    for fixture in [&primary, &replica] {
        let enrollment = db::enroll_guild(&fixture.db, GUILD, 1)
            .await
            .unwrap()
            .unwrap();
        db::record_ban(&fixture.db, GUILD, EXPIRY_USER, None, "temporary")
            .await
            .unwrap();
        arm_expiry(&fixture.db, enrollment, EXPIRY_USER, now - 1)
            .await
            .unwrap();
    }

    primary.fence_guild(GUILD).await;
    // A stale expiry hit, then a stale preferred action hit. The primary
    // fence still blocks both Discord dispatches.
    for expected in [db::BotWorkDue::BanExpiry, db::BotWorkDue::Action] {
        if expected == db::BotWorkDue::Action {
            replica.enqueue(GUILD, "queued", unban(ACTION_USER)).await;
        }
        assert_eq!(
            db::bot_work_due(&replica.db, now, &[]).await.unwrap(),
            expected
        );
        drain_with_advisory_db(&app, &replica.db, &discord, &limits, now)
            .await
            .unwrap();
        assert_eq!(discord.calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            primary.persisted_status(&action).await,
            ("pending".into(), None)
        );
        assert!(
            db::active_ban_row(&primary.db, GUILD, EXPIRY_USER)
                .await
                .unwrap()
                .is_some()
        );
    }

    // Fenced overdue actions alone leave the scheduler idle.
    assert_eq!(
        db::bot_work_due(&primary.db, action.expires_at, &[])
            .await
            .unwrap(),
        db::BotWorkDue::Idle
    );
    drain_with_advisory_db(&app, &primary.db, &discord, &limits, action.expires_at)
        .await
        .unwrap();
    assert_eq!(discord.calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        primary.persisted_status(&action).await,
        ("pending".into(), None)
    );
    replica
        .db
        .with_conn(|conn| conn.execute_batch_bounded("DROP TABLE bans", 4096))
        .await
        .unwrap();
    assert!(db::bot_work_due(&replica.db, now, &[]).await.is_err());

    primary
        .db
        .with_conn(|conn| {
            conn.execute_bounded(
                "DELETE FROM guild_write_fences WHERE guild_id=?1",
                params![GUILD],
                4096,
            )?;
            Ok(())
        })
        .await
        .unwrap();
    drain_with_advisory_db(&app, &replica.db, &discord, &limits, now)
        .await
        .unwrap();
    assert_eq!(
        *discord.unbans.lock(),
        [
            (GUILD, ACTION_USER, "test reason".into()),
            (GUILD, EXPIRY_USER, "Ban duration expired".into()),
        ]
    );
}

#[tokio::test]
async fn timed_ban_dispatches_only_when_due_and_marks_unbanned() {
    let probe = std::sync::Arc::new(db::StartupProbe::default());
    let f = {
        let _probe = db::enter_startup_probe(Some(probe.clone()));
        Fixture::new()
    };
    let enrollment = db::enroll_guild(&f.db, 10, 1).await.unwrap().unwrap();
    db::record_ban(&f.db, 10, 20, None, "temporary")
        .await
        .unwrap();
    db::record_ban(&f.db, 10, 21, None, "permanent")
        .await
        .unwrap();
    arm_expiry(&f.db, enrollment, 20, 100).await.unwrap();
    let discord = MockDiscord::default();
    let limits = WorkerLimits::default();
    let transactions = probe.transactions();
    expire_bans(&f.db, None, &discord, 99, &limits)
        .await
        .unwrap();
    assert_eq!(discord.calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        probe.transactions(),
        transactions,
        "a poll with nothing due opens no primary transaction"
    );
    // The first poll at the deadline lifts it.
    expire_bans(&f.db, None, &discord, 100, &limits)
        .await
        .unwrap();
    assert_eq!(discord.calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        *discord.unbans.lock(),
        vec![(10, 20, "Ban duration expired".into())]
    );
    let bans = db::list_bans(&f.db, 10, 10).await.unwrap();
    assert!(!bans.iter().find(|b| b.user_id == 20).unwrap().active);
    assert!(bans.iter().find(|b| b.user_id == 21).unwrap().active);
    let transactions = probe.transactions();
    expire_bans(&f.db, None, &discord, 101, &limits)
        .await
        .unwrap();
    assert_eq!(discord.calls.load(Ordering::SeqCst), 1);
    assert_eq!(probe.transactions(), transactions);
}

#[tokio::test]
async fn timed_ban_failed_unban_is_not_marked_successful_or_retried() {
    let f = Fixture::new();
    let enrollment = db::enroll_guild(&f.db, 10, 1).await.unwrap().unwrap();
    let limits = WorkerLimits::default();
    for (user, outcome) in [
        (20, Outcome::failed("forbidden")),
        (21, Outcome::uncertain("discord_outcome_unknown")),
    ] {
        db::record_ban(&f.db, 10, user, None, "temporary")
            .await
            .unwrap();
        arm_expiry(&f.db, enrollment.clone(), user, 100)
            .await
            .unwrap();
        let discord = MockDiscord {
            outcome,
            ..Default::default()
        };
        expire_bans(&f.db, None, &discord, 100, &limits)
            .await
            .unwrap();
        expire_bans(&f.db, None, &discord, 101, &limits)
            .await
            .unwrap();
        assert_eq!(discord.calls.load(Ordering::SeqCst), 1);
        assert!(
            db::list_bans(&f.db, 10, 10)
                .await
                .unwrap()
                .iter()
                .find(|b| b.user_id == user)
                .unwrap()
                .active
        );
    }
}

#[tokio::test]
async fn timed_ban_dispatch_rejects_rearmed_cancelled_replaced_and_blocked_claims() {
    for change in ["rearm", "cancel", "replace", "rejoin", "fence"] {
        let f = Fixture::new();
        let enrollment = db::enroll_guild(&f.db, 10, 1).await.unwrap().unwrap();
        db::record_ban(&f.db, 10, 20, None, "temporary")
            .await
            .unwrap();
        arm_expiry(&f.db, enrollment.clone(), 20, 100)
            .await
            .unwrap();
        let claimed = db::next_expired_ban(&f.db, 100, Vec::new(), Vec::new(), Vec::new())
            .await
            .unwrap()
            .unwrap();
        assert!(db::claim_expired_ban(&f.db, &claimed).await.unwrap());

        // A timed-ban command, gateway observation, membership change or move
        // fence lands after the worker's claim, before the Discord dispatch.
        match change {
            "rearm" => arm_expiry(&f.db, enrollment, 20, 200).await.unwrap(),
            "cancel" => db::mark_unbanned(&f.db, 10, 20).await.unwrap(),
            "replace" => {
                db::mark_unbanned(&f.db, 10, 20).await.unwrap();
                db::record_ban(&f.db, 10, 20, None, "replacement permanent")
                    .await
                    .unwrap();
            }
            "rejoin" => {
                db::enroll_guild(&f.db, 10, 1_000_000_001)
                    .await
                    .unwrap()
                    .unwrap();
            }
            "fence" => f.fence_guild(10).await,
            _ => unreachable!(),
        }
        let blocked = matches!(change, "rejoin" | "fence");
        assert_eq!(
            db::expired_ban_state(&f.db, &claimed).await.unwrap(),
            if blocked {
                db::ExpiredBanState::Blocked
            } else {
                db::ExpiredBanState::Superseded
            },
            "{change}"
        );
        let discord = MockDiscord::default();
        let limits = WorkerLimits::default();
        dispatch_expired_ban(&f.db, None, &discord, ConsumedExpiry(claimed), &limits)
            .await
            .unwrap();
        assert_eq!(discord.calls.load(Ordering::SeqCst), 0, "{change}");
        assert!(discord.unbans.lock().is_empty(), "{change}");

        // Skipping stale work must leave the replacement state intact, and a
        // blocked claim leaves the ban for moderator follow-up.
        let bans = db::list_bans(&f.db, 10, 10).await.unwrap();
        assert_eq!(
            bans.iter().filter(|ban| ban.active).count(),
            usize::from(change != "cancel"),
            "{change}"
        );
        expire_bans(&f.db, None, &discord, 199, &limits)
            .await
            .unwrap();
        assert_eq!(discord.calls.load(Ordering::SeqCst), 0, "{change}");
        expire_bans(&f.db, None, &discord, 200, &limits)
            .await
            .unwrap();
        assert_eq!(
            discord.calls.load(Ordering::SeqCst),
            usize::from(change == "rearm"),
            "{change}"
        );
    }
}

/// Reports a distinct live membership result per guild. With `hang`, a check
/// of a guild not in `joined` never answers, so it reaches the request timeout.
struct PerGuildMembership {
    joined: std::collections::HashMap<i64, Option<i64>>,
    hang: bool,
    checks: parking_lot::Mutex<Vec<i64>>,
    unbans: parking_lot::Mutex<Vec<(i64, i64)>>,
}
#[serenity::async_trait]
impl DiscordActions for PerGuildMembership {
    async fn membership_matches(&self, _: &BotAction) -> Result<bool> {
        panic!("expiry has no queued job")
    }
    async fn guild_joined_at_ns(&self, guild: i64) -> Result<Option<i64>> {
        self.checks.lock().push(guild);
        match self.joined.get(&guild) {
            Some(joined) => Ok(*joined),
            None if self.hang => std::future::pending().await,
            None => anyhow::bail!("membership unavailable"),
        }
    }
    async fn authorized(&self, _: &BotAction) -> Result<bool> {
        panic!("expiry has no actor")
    }
    async fn valid_log_channel(&self, _: i64, _: i64) -> Result<bool> {
        panic!("expiry has no log channel")
    }
    async fn unban(&self, guild: i64, user: i64, _: &str) -> Outcome {
        self.unbans.lock().push((guild, user));
        Outcome::succeeded("unbanned")
    }
}

#[tokio::test]
async fn timed_ban_expiry_defers_until_live_membership_is_confirmed() {
    let f = Fixture::new();
    // Guild 10's read fails, 11 matches, 12 has no identity and 13 shows a
    // newer join. The earliest deadline must not block the matching guild.
    for (guild, expires_at) in [(10, 100), (11, 101), (12, 102), (13, 103)] {
        let enrollment = db::enroll_guild(&f.db, guild, 1).await.unwrap().unwrap();
        db::record_ban(&f.db, guild, 20, None, "temporary")
            .await
            .unwrap();
        arm_expiry(&f.db, enrollment, 20, expires_at).await.unwrap();
    }
    let discord = PerGuildMembership {
        joined: [(11, Some(1)), (12, None), (13, Some(1_000_000_001))].into(),
        hang: false,
        checks: Default::default(),
        unbans: Default::default(),
    };
    let limits = WorkerLimits::default();
    expire_bans(&f.db, None, &discord, 103, &limits)
        .await
        .unwrap();
    assert_eq!(*discord.unbans.lock(), vec![(11, 20)]);
    for guild in [10, 12, 13] {
        assert!(db::list_bans(&f.db, guild, 10).await.unwrap()[0].active);
    }

    // Deferred deadlines were not consumed: a confirmed membership lifts them.
    let discord = MockDiscord::default();
    expire_bans(&f.db, None, &discord, 103, &limits)
        .await
        .unwrap();
    assert_eq!(
        *discord.unbans.lock(),
        [10, 12, 13]
            .map(|guild| (guild, 20, "Ban duration expired".to_owned()))
            .to_vec()
    );
}

// Paused: retry times count from each check's end on the runtime clock.
#[tokio::test(start_paused = true)]
async fn timed_ban_expiry_skips_an_unavailable_guild_without_starving_later_guilds() {
    let f = Fixture::new();
    let limits = WorkerLimits::default();
    let app = crate::state::BotState::new(Default::default(), f.db.clone()).unwrap();
    app.activation.mark_lock_held(true);
    // A full batch of earlier deadlines in guild 10, then guild 11's.
    let stuck_users: Vec<i64> = (20..).take(limits.batch_size as usize).collect();
    for (guild, users, expires_at) in [(10, stuck_users.clone(), 100), (11, vec![30], 101)] {
        let enrollment = db::enroll_guild(&f.db, guild, 1).await.unwrap().unwrap();
        app.tenant.activate(enrollment.clone()).await.unwrap();
        for user in users {
            db::record_ban(&f.db, guild, user, None, "temporary")
                .await
                .unwrap();
            arm_expiry(&f.db, enrollment.clone(), user, expires_at)
                .await
                .unwrap();
        }
    }
    let discord = PerGuildMembership {
        joined: [(11, Some(1))].into(),
        hang: false,
        checks: Default::default(),
        unbans: Default::default(),
    };

    for (poll, now) in [200, 215, 230].into_iter().enumerate() {
        drain_with_advisory_db(&app, &f.db, &discord, &limits, now)
            .await
            .unwrap();
        // One failed check skips guild 10 for the rest of the poll and until
        // its retry time.
        let checks = std::mem::take(&mut *discord.checks.lock());
        let expected = if poll == 0 { vec![10, 11] } else { vec![] };
        assert_eq!(checks, expected, "poll {poll}");
        assert_eq!(*discord.unbans.lock(), vec![(11, 30)], "poll {poll}");
    }
    let bans = db::list_bans(&f.db, 10, 10).await.unwrap();
    assert_eq!(
        bans.iter().filter(|ban| ban.active).count(),
        stuck_users.len()
    );

    // The deferred deadlines remain due once the guild's check recovers.
    let discord = MockDiscord::default();
    drain_with_advisory_db(
        &app,
        &f.db,
        &discord,
        &limits,
        200 + EXPIRY_CHECK_RETRY_BASE_SECS,
    )
    .await
    .unwrap();
    let mut lifted: Vec<_> = discord
        .unbans
        .lock()
        .iter()
        .map(|(guild, user, _)| (*guild, *user))
        .collect();
    lifted.sort_unstable();
    assert_eq!(
        lifted,
        stuck_users
            .iter()
            .map(|user| (10, *user))
            .collect::<Vec<_>>()
    );
}

// Paused: retry times count from each check's end on the runtime clock.
#[tokio::test(start_paused = true)]
async fn timed_ban_expiry_retry_delay_keeps_failing_guilds_from_starving_later_guilds() {
    let probe = std::sync::Arc::new(db::StartupProbe::default());
    let f = {
        let _probe = db::enter_startup_probe(Some(probe.clone()));
        Fixture::new()
    };
    let limits = WorkerLimits::default();
    let app = crate::state::BotState::new(Default::default(), f.db.clone()).unwrap();
    app.activation.mark_lock_held(true);
    // A full batch of guilds with earlier deadlines whose checks all fail,
    // then a healthy guild with a later deadline.
    let failing: Vec<i64> = (10..).take(limits.batch_size as usize).collect();
    let healthy = 99;
    for (guild, expires_at) in failing.iter().copied().zip(100..).chain([(healthy, 150)]) {
        let enrollment = db::enroll_guild(&f.db, guild, 1).await.unwrap().unwrap();
        app.tenant.activate(enrollment.clone()).await.unwrap();
        db::record_ban(&f.db, guild, 20, None, "temporary")
            .await
            .unwrap();
        arm_expiry(&f.db, enrollment, 20, expires_at).await.unwrap();
    }
    let discord = PerGuildMembership {
        joined: [(healthy, Some(1))].into(),
        hang: false,
        checks: Default::default(),
        unbans: Default::default(),
    };
    let poll = async |now: i64| {
        expire_bans(&f.db, Some(&app), &discord, now, &limits)
            .await
            .unwrap();
        std::mem::take(&mut *discord.checks.lock())
    };

    // The failing guilds spend the first poll's whole batch.
    assert_eq!(poll(200).await, failing);
    assert!(discord.unbans.lock().is_empty());
    // The next poll skips them until their saved retry time.
    assert_eq!(poll(215).await, vec![healthy]);
    assert_eq!(*discord.unbans.lock(), vec![(healthy, 20)]);
    let transactions = probe.transactions();
    assert!(poll(259).await.is_empty());
    assert_eq!(
        probe.transactions(),
        transactions,
        "a poll with only waiting retries opens no transaction"
    );
    // Each guild is checked again at its retry time; another failure doubles
    // the delay up to the bound.
    let base = EXPIRY_CHECK_RETRY_BASE_SECS;
    assert_eq!(poll(200 + base).await, failing);
    assert!(poll(200 + base + 2 * base - 1).await.is_empty());
    assert_eq!(poll(200 + 3 * base).await, failing);
    let mut now = 200 + 3 * base;
    let max = EXPIRY_CHECK_RETRY_MAX_SECS;
    for delay in [4 * base, 8 * base, max, max, max] {
        assert!(poll(now + delay - 1).await.is_empty());
        now += delay;
        assert_eq!(poll(now).await, failing);
    }

    // A recovered check lifts the deferred deadlines and clears the delay.
    let discord = MockDiscord::default();
    now += max;
    expire_bans(&f.db, Some(&app), &discord, now, &limits)
        .await
        .unwrap();
    assert_eq!(
        discord
            .unbans
            .lock()
            .iter()
            .map(|(guild, _, _)| *guild)
            .collect::<Vec<_>>(),
        failing
    );
    assert!(app.expiry_check_retries.waiting(now).is_empty());
}

/// A full batch of earlier guilds whose checks each hang until the request
/// timeout, then a healthy guild. Runs one poll that spends the batch on the
/// slow failures, then starts the next poll as soon as it ends (the earliest a
/// worker tick can follow a long pass). Returns the state, failing guilds, timeout, and the
/// second poll's start time and checks.
async fn slow_failed_checks_then_a_healthy_guild(
    limits: WorkerLimits,
) -> (
    std::sync::Arc<crate::state::BotState>,
    Vec<i64>,
    i64,
    i64,
    Vec<i64>,
) {
    let f = Fixture::new();
    let app = crate::state::BotState::new(Default::default(), f.db.clone()).unwrap();
    app.activation.mark_lock_held(true);
    let failing: Vec<i64> = (1000..).take(limits.batch_size as usize).collect();
    let healthy = 99;
    let healthy_expires_at = 100 + i64::from(limits.batch_size);
    for (guild, expires_at) in failing
        .iter()
        .copied()
        .zip(100..)
        .chain([(healthy, healthy_expires_at)])
    {
        let enrollment = db::enroll_guild(&f.db, guild, 1).await.unwrap().unwrap();
        app.tenant.activate(enrollment.clone()).await.unwrap();
        db::record_ban(&f.db, guild, 20, None, "temporary")
            .await
            .unwrap();
        arm_expiry(&f.db, enrollment, 20, expires_at).await.unwrap();
    }
    let discord = PerGuildMembership {
        joined: [(healthy, Some(1))].into(),
        hang: true,
        checks: Default::default(),
        unbans: Default::default(),
    };
    // Wall clock for the polls: 200 when the first poll starts, advancing
    // with the paused runtime clock that the request timeouts use.
    let started = tokio::time::Instant::now();
    let clock = || 200 + i64::try_from(started.elapsed().as_secs()).unwrap();
    let timeout = i64::from(limits.request_timeout_secs);

    expire_bans(&f.db, Some(&app), &discord, clock(), &limits)
        .await
        .unwrap();
    assert_eq!(std::mem::take(&mut *discord.checks.lock()), failing);
    assert!(discord.unbans.lock().is_empty());
    assert_eq!(clock(), 200 + i64::from(limits.batch_size) * timeout);

    // The next poll reaches the healthy guild even though the slow failures
    // took longer than the first retry delay; due retries wait behind it.
    let second = clock();
    expire_bans(&f.db, Some(&app), &discord, second, &limits)
        .await
        .unwrap();
    let checks = std::mem::take(&mut *discord.checks.lock());
    assert_eq!(checks.first(), Some(&healthy));
    assert_eq!(*discord.unbans.lock(), vec![(healthy, 20)]);
    (app, failing, timeout, second, checks)
}

#[tokio::test(start_paused = true)]
async fn timed_ban_expiry_retry_counts_from_each_slow_check_with_default_limits() {
    // Four 15-second timeouts end the first poll at its first retry time.
    let (_, _, _, _, checks) =
        slow_failed_checks_then_a_healthy_guild(WorkerLimits::default()).await;
    assert_eq!(checks, vec![99]);
}

#[tokio::test(start_paused = true)]
async fn timed_ban_expiry_retry_survives_a_maximum_slow_batch() {
    // 64 two-minute timeouts outlast the longest delay and its old pruning.
    let limits = WorkerLimits {
        batch_size: 64,
        request_timeout_secs: 120,
    };
    let (app, failing, timeout, second, checks) =
        slow_failed_checks_then_a_healthy_guild(limits).await;
    // Only the guilds whose retry time passed during the first poll repeat,
    // after the healthy guild and in retry-time order.
    let base = EXPIRY_CHECK_RETRY_BASE_SECS;
    let due_again = failing
        .iter()
        .enumerate()
        .filter(|(index, _)| 200 + (*index as i64 + 1) * timeout + base <= second)
        .map(|(_, guild)| *guild);
    assert_eq!(
        checks,
        [99].into_iter().chain(due_again).collect::<Vec<_>>()
    );
    // The first guild failed again 2 minutes into the second poll; its
    // backoff was kept, so the delay doubled.
    let retried = second + timeout;
    let waiting = app.expiry_check_retries.waiting(retried + 2 * base - 1);
    assert!(waiting.contains(&failing[0]));
    assert!(
        !app.expiry_check_retries
            .waiting(retried + 2 * base)
            .contains(&failing[0])
    );
}

// Paused: back-to-back polls, each check timing out on the runtime clock.
#[tokio::test(start_paused = true)]
async fn timed_ban_expiry_retries_cannot_fill_every_poll() {
    // Default limits allow up to four checks per poll (batch size 4), but the
    // checks run one after another and each timed-out check takes the full
    // 15-second timeout, so a poll with four timeouts takes about 60 seconds.
    // That is at most 60 timed-out checks per 15-minute longest retry delay,
    // so 80 guilds that keep failing always leave some failing guild due again.
    let f = Fixture::new();
    let limits = WorkerLimits::default();
    let app = crate::state::BotState::new(Default::default(), f.db.clone()).unwrap();
    app.activation.mark_lock_held(true);
    let failing: Vec<i64> = (1000..1080).collect();
    let healthy = 99;
    // The failing guild with the latest deadline recovers later.
    let recovered = *failing.last().unwrap();
    // Two hours in, the failures are at the longest delay and fill every poll.
    let steady = 200 + 2 * 3600;
    for (guild, expires_at) in failing
        .iter()
        .copied()
        .zip(100..)
        .chain([(healthy, steady)])
    {
        let enrollment = db::enroll_guild(&f.db, guild, 1).await.unwrap().unwrap();
        app.tenant.activate(enrollment.clone()).await.unwrap();
        db::record_ban(&f.db, guild, 20, None, "temporary")
            .await
            .unwrap();
        arm_expiry(&f.db, enrollment, 20, expires_at).await.unwrap();
    }
    let started = tokio::time::Instant::now();
    let clock = || 200 + i64::try_from(started.elapsed().as_secs()).unwrap();
    // Polls one after another with the one-second worker tick; returns the
    // start time of the poll that lifted `guild`, if any did before `until`.
    let run = async |discord: &PerGuildMembership, until: i64, guild: i64| {
        while clock() < until {
            let now = clock();
            expire_bans(&f.db, Some(&app), discord, now, &limits)
                .await
                .unwrap();
            if discord.unbans.lock().contains(&(guild, 20)) {
                return Some(now);
            }
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
        None
    };
    let discord = PerGuildMembership {
        joined: [(healthy, Some(1))].into(),
        hang: true,
        checks: Default::default(),
        unbans: Default::default(),
    };
    assert_eq!(run(&discord, steady, healthy).await, None);
    let checks = std::mem::take(&mut *discord.checks.lock());
    // Every failing guild kept being retried.
    for guild in &failing {
        assert!(checks.contains(guild), "guild {guild} never checked");
    }

    // A guild that never failed is reached by the first poll once its
    // expiry is due, ahead of the retries.
    let poll = clock();
    assert_eq!(run(&discord, steady + 60, healthy).await, Some(poll));

    // A failing guild whose check recovers is reached in retry order within
    // its longest delay plus one check of every other failing guild.
    let discord = PerGuildMembership {
        joined: [(healthy, Some(1)), (recovered, Some(1))].into(),
        hang: true,
        checks: Default::default(),
        unbans: Default::default(),
    };
    let from = clock();
    let bound = from
        + EXPIRY_CHECK_RETRY_MAX_SECS
        + i64::try_from(failing.len()).unwrap() * i64::from(limits.request_timeout_secs);
    assert!(run(&discord, bound, recovered).await.is_some());
}

#[tokio::test(start_paused = true)]
async fn timed_ban_expiry_preserves_due_retry_across_stale_fence() {
    let probe = std::sync::Arc::new(db::StartupProbe::default());
    let primary = {
        let _probe = db::enter_startup_probe(Some(probe.clone()));
        Fixture::new()
    };
    let replica = Fixture::new();
    let app = crate::state::BotState::new(Default::default(), primary.db.clone()).unwrap();
    app.activation.mark_lock_held(true);
    let limits = WorkerLimits::default();
    let unavailable = MockDiscord {
        check_error: Some("membership"),
        ..MockDiscord::default()
    };
    let available = MockDiscord::default();
    let (guild, user, deadline) = (10, 20, 100);
    let base_delay = EXPIRY_CHECK_RETRY_BASE_SECS;
    for fixture in [&primary, &replica] {
        let enrollment = db::enroll_guild(&fixture.db, guild, 1)
            .await
            .unwrap()
            .unwrap();
        db::record_ban(&fixture.db, guild, user, None, "temporary")
            .await
            .unwrap();
        arm_expiry(&fixture.db, enrollment, user, deadline)
            .await
            .unwrap();
    }
    expire_bans(&primary.db, Some(&app), &unavailable, deadline, &limits)
        .await
        .unwrap();
    let due = deadline + base_delay;
    assert_eq!(app.expiry_check_retries.due(due), vec![guild]);

    primary.fence_guild(guild).await;
    replica.fence_guild(guild).await;
    primary
        .db
        .with_conn(move |conn| {
            assert_eq!(
                conn.execute_bounded(
                    "DELETE FROM guild_write_fences WHERE guild_id=?1",
                    params![guild],
                    64 * 1024 * 1024,
                )?,
                1
            );
            Ok(())
        })
        .await
        .unwrap();
    assert!(
        db::expired_ban_may_be_due(&primary.db, due, &[])
            .await
            .unwrap()
    );
    assert!(
        !db::expired_ban_may_be_due(&replica.db, due, &[])
            .await
            .unwrap()
    );
    let transactions = probe.transactions();
    drain_with_advisory_db(&app, &replica.db, &available, &limits, due)
        .await
        .unwrap();
    assert_eq!(probe.transactions(), transactions);
    assert_eq!(available.calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        app.expiry_check_retries.due(due),
        vec![guild],
        "a stale advisory fence must preserve the due retry"
    );

    // The next poll sees the fence removal. Another failure doubles the
    // delay, and a successful check at that retry time processes the ban.
    let visible = due + 1;
    expire_bans(&primary.db, Some(&app), &unavailable, visible, &limits)
        .await
        .unwrap();
    let next_due = visible + 2 * base_delay;
    assert_eq!(app.expiry_check_retries.waiting(next_due - 1), vec![guild]);
    assert_eq!(app.expiry_check_retries.due(next_due), vec![guild]);
    expire_bans(&primary.db, Some(&app), &available, next_due, &limits)
        .await
        .unwrap();
    assert_eq!(available.calls.load(Ordering::SeqCst), 1);
    assert!(!db::list_bans(&primary.db, guild, 10).await.unwrap()[0].active);
}

#[tokio::test]
async fn timed_ban_expiry_preserves_idle_retries_until_primary_exhaustion() {
    // Guilds whose checks failed, then whose bans were lifted or whose
    // memberships retired: their retry times remain, with no due expiry left.
    let f = Fixture::new();
    let limits = WorkerLimits::default();
    let app = crate::state::BotState::new(Default::default(), f.db.clone()).unwrap();
    app.activation.mark_lock_held(true);
    let stale: Vec<i64> = (1000..1080).collect();
    for &guild in &stale {
        app.expiry_check_retries.failed(guild, guild - 1000);
    }
    let now = 2000;
    let discord = MockDiscord::default();
    EXPIRY_SELECTIONS.set(0);
    expire_bans(&f.db, Some(&app), &discord, now, &limits)
        .await
        .unwrap();
    assert_eq!(EXPIRY_SELECTIONS.get(), 0);
    assert_eq!(app.expiry_check_retries.due(now), stale);

    let enrollment = db::enroll_guild(&f.db, 10, 1).await.unwrap().unwrap();
    db::record_ban(&f.db, 10, 20, None, "temporary")
        .await
        .unwrap();
    arm_expiry(&f.db, enrollment, 20, now + 1).await.unwrap();
    expire_bans(&f.db, Some(&app), &discord, now + 1, &limits)
        .await
        .unwrap();
    assert_eq!(
        EXPIRY_SELECTIONS.get(),
        2,
        "one selection and one exhaustion"
    );
    assert_eq!(discord.calls.load(Ordering::SeqCst), 1);
    assert!(app.expiry_check_retries.due(now + 1).is_empty());
}

#[tokio::test]
async fn timed_ban_expiry_passes_stale_retries_in_one_read_and_drops_them() {
    let f = Fixture::new();
    let limits = WorkerLimits {
        batch_size: 2,
        ..WorkerLimits::default()
    };
    let app = crate::state::BotState::new(Default::default(), f.db.clone()).unwrap();
    app.activation.mark_lock_held(true);
    // Stale retry entries with the earliest retry times, then two retry guilds
    // with due bans, then a guild that never failed with the latest deadline.
    let stale: Vec<i64> = (1000..1080).collect();
    for &guild in &stale {
        app.expiry_check_retries.failed(guild, 0);
    }
    let (retried, failing, fresh) = (10, 11, 12);
    for (guild, expires_at) in [(retried, 100), (failing, 101), (fresh, 150)] {
        let enrollment = db::enroll_guild(&f.db, guild, 1).await.unwrap().unwrap();
        app.tenant.activate(enrollment.clone()).await.unwrap();
        db::record_ban(&f.db, guild, 20, None, "temporary")
            .await
            .unwrap();
        arm_expiry(&f.db, enrollment, 20, expires_at).await.unwrap();
    }
    app.expiry_check_retries.failed(retried, 10);
    app.expiry_check_retries.failed(failing, 20);
    let discord = PerGuildMembership {
        joined: [(retried, Some(1)), (fresh, Some(1))].into(),
        hang: false,
        checks: Default::default(),
        unbans: Default::default(),
    };
    let poll = async |now: i64| {
        EXPIRY_SELECTIONS.set(0);
        expire_bans(&f.db, Some(&app), &discord, now, &limits)
            .await
            .unwrap();
        (
            std::mem::take(&mut *discord.checks.lock()),
            EXPIRY_SELECTIONS.get(),
        )
    };

    // The guild that never failed comes first, then the earliest retry with a
    // due ban: one read passes over every stale entry, and the full batch
    // still drops them.
    assert_eq!(poll(200).await, (vec![fresh, retried], 2));
    assert_eq!(*discord.unbans.lock(), vec![(fresh, 20), (retried, 20)]);
    assert_eq!(app.expiry_check_retries.due(200), vec![failing]);
    // The later retry follows on the next poll and keeps its backoff.
    assert_eq!(poll(201).await, (vec![failing], 2));
    assert!(app.expiry_check_retries.due(201).is_empty());
    assert_eq!(app.expiry_check_retries.waiting(201), vec![failing]);
}

#[tokio::test]
async fn timed_ban_expiry_saves_a_confirmed_unban_to_the_member_directory() {
    // The expected directory ban state, or None for an unplaced tenant store.
    for (code, still_banned) in [
        ("unbanned", Some(false)),
        // Discord's idempotent 10026 does not prove the user was banned.
        ("already_unbanned", Some(true)),
        // An unplaced tenant store records a coverage gap instead.
        ("unbanned", None),
    ] {
        let f = Fixture::new();
        let enrollment = db::enroll_guild(&f.db, 10, 1).await.unwrap().unwrap();
        let app = crate::state::BotState::new(Default::default(), f.db.clone()).unwrap();
        app.activation.mark_lock_held(true);
        let live = if still_banned.is_some() {
            app.tenant.activate(enrollment.clone()).await.unwrap();
            let (store, scope) = app.tenant.live(enrollment.clone()).await.unwrap();
            assert!(store.observe_ban(scope.clone(), 20, 1).await.unwrap());
            Some((store, scope))
        } else {
            None
        };
        db::record_ban(&f.db, 10, 20, None, "temporary")
            .await
            .unwrap();
        arm_expiry(&f.db, enrollment.clone(), 20, 100)
            .await
            .unwrap();
        let discord = MockDiscord {
            bot_id: Some(42),
            outcome: Outcome::succeeded(code),
            ..Default::default()
        };
        expire_bans(&f.db, Some(&app), &discord, 100, &WorkerLimits::default())
            .await
            .unwrap();
        assert_eq!(discord.calls.load(Ordering::SeqCst), 1, "{code}");
        let gaps = app.pending_member_gaps(10);
        if let Some((store, scope)) = live {
            let member = store.get_member(scope.clone(), 20).await.unwrap().unwrap();
            assert_eq!(Some(member.is_banned), still_banned, "{code}");
            assert!(gaps.is_empty(), "{code}");
            let limits = crate::tenant::case_limits();
            let ids = store
                .case_ids(scope.clone(), None, 10, limits)
                .await
                .unwrap();
            assert_eq!(ids.len(), 1, "{code}");
            let case = store
                .case(scope, ids[0].clone(), limits)
                .await
                .unwrap()
                .unwrap();
            use crate::db::guild_data::{CaseAction, CaseOutcome};
            assert_eq!(case.action, CaseAction::Unban);
            assert_eq!(
                case.outcome,
                if code == "unbanned" {
                    CaseOutcome::Succeeded
                } else {
                    CaseOutcome::Attempted
                },
                "{code}"
            );
            assert_eq!(case.subject_id, 20);
            assert_eq!(case.actor_id, Some(42));
            assert_eq!(case.reason.as_deref(), Some("Ban duration expired"));
        } else {
            assert_eq!(gaps.len(), 1);
            assert_eq!(
                gaps[0].users,
                vec![(20, crate::db::guild_data::MemberVerifyKind::Ban)]
            );
            assert_eq!(gaps[0].reason, "confirmed unban persistence unavailable");
        }
    }
}

#[tokio::test]
async fn timed_ban_expiry_directory_save_keeps_a_reban_settled_during_dispatch() {
    // An external moderator re-bans the user right after Discord applies the
    // automatic unban. The Gateway ban arrives while the expiry holds its slot,
    // so it queues a contested check, and the Members worker settles that check
    // to banned before Discord's unban response reaches the expiry worker.
    struct RebanDuringUnban<'a> {
        app: &'a crate::state::BotState,
        enrollment: db::GuildEnrollment,
    }
    #[serenity::async_trait]
    impl DiscordActions for RebanDuringUnban<'_> {
        async fn membership_matches(&self, _: &BotAction) -> Result<bool> {
            panic!("expiry has no queued job")
        }
        async fn guild_joined_at_ns(&self, _: i64) -> Result<Option<i64>> {
            Ok(Some(1))
        }
        async fn authorized(&self, _: &BotAction) -> Result<bool> {
            panic!("expiry has no actor")
        }
        async fn valid_log_channel(&self, _: i64, _: i64) -> Result<bool> {
            panic!("expiry has no log channel")
        }
        async fn unban(&self, guild: i64, user: i64, _: &str) -> Outcome {
            let mut member = serenity::model::user::User::default();
            member.id = UserId::new(user as u64);
            member.name = "member".into();
            // Put the Gateway observation strictly between request and response.
            // Resume real time before the database work inside the request timeout.
            tokio::time::pause();
            tokio::time::advance(std::time::Duration::from_millis(1)).await;
            let reban_at_ms = self.app.gateway_ban_now().timestamp_millis();
            tokio::time::advance(std::time::Duration::from_millis(1)).await;
            tokio::time::resume();
            crate::member_directory::observe_ban(self.app, guild as u64, &member, reban_at_ms)
                .await
                .expect("re-ban saved");
            let (store, scope) = self.app.tenant.live(self.enrollment.clone()).await.unwrap();
            let check = store
                .next_member_target_check(scope.clone(), i64::MAX)
                .await
                .unwrap()
                .expect("contested re-ban queues a check");
            assert_eq!(check.reason, "ban_order_uncertain");
            let verification = crate::db::guild_data::MemberVerification {
                user_id: user,
                revision: check.revision,
                kind: check.kind,
                present: true,
                member: None,
                ban: Some(crate::db::guild_data::MemberBanSnapshot {
                    user_id: user,
                    username: Some("member".into()),
                    global_name: None,
                    reason: None,
                }),
            };
            store
                .settle_member_target_check(scope.clone(), check, verification, reban_at_ms)
                .await
                .unwrap();
            assert!(
                store
                    .next_member_target_check(scope, i64::MAX)
                    .await
                    .unwrap()
                    .is_none(),
                "the settled check is removed"
            );
            Outcome::succeeded("unbanned")
        }
    }

    let f = Fixture::new();
    let enrollment = db::enroll_guild(&f.db, 10, 1).await.unwrap().unwrap();
    let app = crate::state::BotState::new(Default::default(), f.db.clone()).unwrap();
    app.activation.mark_lock_held(true);
    app.tenant.activate(enrollment.clone()).await.unwrap();
    let (store, scope) = app.tenant.live(enrollment.clone()).await.unwrap();
    assert!(store.observe_ban(scope.clone(), 20, 1).await.unwrap());
    db::record_ban(&f.db, 10, 20, None, "temporary")
        .await
        .unwrap();
    arm_expiry(&f.db, enrollment.clone(), 20, 100)
        .await
        .unwrap();
    let discord = RebanDuringUnban {
        app: &app,
        enrollment,
    };

    expire_bans(&f.db, Some(&app), &discord, 100, &WorkerLimits::default())
        .await
        .unwrap();

    // The settled re-ban is not overwritten by the older unban, and the
    // conflicting observation leaves a fresh Discord check behind it.
    let member = store.get_member(scope.clone(), 20).await.unwrap().unwrap();
    assert!(
        member.is_banned,
        "settled re-ban overwritten by the automatic unban"
    );
    let check = store
        .next_member_target_check(scope, i64::MAX)
        .await
        .unwrap()
        .expect("reconciliation retained after the automatic unban save");
    assert_eq!(check.reason, "ban_order_uncertain");
    assert!(app.pending_member_gaps(10).is_empty());
}

#[tokio::test]
async fn timed_ban_expiry_repairs_a_missed_rejoin_without_unbanning() {
    let f = Fixture::new();
    let old = db::enroll_guild(&f.db, 10, 1).await.unwrap().unwrap();
    db::record_ban(&f.db, 10, 20, None, "temporary")
        .await
        .unwrap();
    arm_expiry(&f.db, old.clone(), 20, 100).await.unwrap();
    let app = crate::state::BotState::new(Default::default(), f.db.clone()).unwrap();
    app.activation.mark_lock_held(true);
    app.tenant.activate(old.clone()).await.unwrap();
    let discord = MockDiscord {
        live_joined_at_ns: Some(1_000_000_001),
        ..Default::default()
    };
    // An earlier unavailable check, whose retry time has passed.
    app.expiry_check_retries.failed(10, 0);

    drain_with_state(&app, &discord, &WorkerLimits::default())
        .await
        .unwrap();

    assert_eq!(discord.calls.load(Ordering::SeqCst), 0);
    let current = db::guild_enrollment(&f.db, 10).await.unwrap().unwrap();
    assert_eq!(current.joined_at_ns, 1_000_000_001);
    assert_ne!(current.id, old.id);
    // Discord answered: the repair is not an unavailable check, so the guild
    // keeps no retry time that would delay its other expiries.
    assert!(app.expiry_check_retries.waiting(0).is_empty());
    // The old membership's deadline is never dispatched under the new join.
    assert!(
        db::next_expired_ban(&f.db, i64::MAX, Vec::new(), Vec::new(), Vec::new())
            .await
            .unwrap()
            .is_none()
    );
    assert!(db::list_bans(&f.db, 10, 10).await.unwrap()[0].active);
}

#[tokio::test]
async fn timed_ban_expiry_holds_the_command_ban_slot_through_dispatch() {
    struct SlotProbe<'a> {
        app: &'a crate::state::BotState,
        slot_free_during_unban: parking_lot::Mutex<Vec<bool>>,
    }
    #[serenity::async_trait]
    impl DiscordActions for SlotProbe<'_> {
        async fn membership_matches(&self, _: &BotAction) -> Result<bool> {
            panic!("expiry has no queued job")
        }
        async fn guild_joined_at_ns(&self, _: i64) -> Result<Option<i64>> {
            Ok(Some(1))
        }
        async fn authorized(&self, _: &BotAction) -> Result<bool> {
            panic!("expiry has no actor")
        }
        async fn valid_log_channel(&self, _: i64, _: i64) -> Result<bool> {
            panic!("expiry has no log channel")
        }
        async fn unban(&self, guild: i64, user: i64, _: &str) -> Outcome {
            // A ban command racing the dispatch must be refused, not undone.
            let free = crate::member_directory::begin_command_ban_in_progress(
                self.app,
                guild as u64,
                user as u64,
            )
            .is_ok();
            self.slot_free_during_unban.lock().push(free);
            Outcome::succeeded("unbanned")
        }
    }

    let f = Fixture::new();
    let enrollment = db::enroll_guild(&f.db, 10, 1).await.unwrap().unwrap();
    db::record_ban(&f.db, 10, 20, None, "temporary")
        .await
        .unwrap();
    arm_expiry(&f.db, enrollment.clone(), 20, 100)
        .await
        .unwrap();
    let app = crate::state::BotState::new(Default::default(), f.db.clone()).unwrap();
    app.activation.mark_lock_held(true);
    app.tenant.activate(enrollment).await.unwrap();
    let discord = SlotProbe {
        app: &app,
        slot_free_during_unban: Default::default(),
    };
    let limits = WorkerLimits::default();

    // A ban command already in progress defers the expiry without consuming it.
    let command = crate::member_directory::begin_command_ban_in_progress(&app, 10, 20).unwrap();
    expire_bans(&f.db, Some(&app), &discord, 100, &limits)
        .await
        .unwrap();
    assert!(discord.slot_free_during_unban.lock().is_empty());
    assert!(
        db::next_expired_ban(&f.db, 100, Vec::new(), Vec::new(), Vec::new())
            .await
            .unwrap()
            .is_some()
    );
    drop(command);

    expire_bans(&f.db, Some(&app), &discord, 100, &limits)
        .await
        .unwrap();
    assert_eq!(*discord.slot_free_during_unban.lock(), vec![false]);
    assert!(!db::list_bans(&f.db, 10, 10).await.unwrap()[0].active);
    // The slot is released after dispatch.
    drop(crate::member_directory::begin_command_ban_in_progress(&app, 10, 20).unwrap());
}

struct OwnerLeaveDiscord {
    membership: bool,
    leaves: parking_lot::Mutex<Vec<i64>>,
    outcome: Outcome,
    checks: AtomicUsize,
}
#[serenity::async_trait]
impl DiscordActions for OwnerLeaveDiscord {
    async fn membership_matches(&self, _: &BotAction) -> Result<bool> {
        Ok(self.membership)
    }
    async fn guild_joined_at_ns(&self, _: i64) -> Result<Option<i64>> {
        Ok(Some(1))
    }
    async fn authorized(&self, _: &BotAction) -> Result<bool> {
        // The platform owner holds no membership in an arbitrary customer
        // guild; a lookup here would fail. Owner actions must skip it.
        self.checks.fetch_add(1, Ordering::SeqCst);
        Ok(false)
    }
    async fn valid_log_channel(&self, _: i64, _: i64) -> Result<bool> {
        Ok(true)
    }
    async fn unban(&self, _: i64, _: i64, _: &str) -> Outcome {
        panic!("not an unban")
    }
    async fn leave_guild(&self, guild: i64) -> Outcome {
        self.leaves.lock().push(guild);
        self.outcome
    }
}

#[tokio::test]
async fn owner_leave_dispatches_without_an_actor_membership_check() {
    for (outcome, expected) in [
        (
            Outcome::succeeded("left_guild"),
            ("succeeded", "left_guild"),
        ),
        (
            Outcome::succeeded("already_left"),
            ("succeeded", "already_left"),
        ),
        (
            Outcome::failed("discord_rejected"),
            ("failed", "discord_rejected"),
        ),
    ] {
        let f = Fixture::new();
        f.place_guild(10).await;
        let job = f.enqueue(10, "leave", Action::LeaveGuild {}).await;
        let claim = db::claim_bot_action(&f.db, now()).await.unwrap().unwrap();
        let discord = OwnerLeaveDiscord {
            membership: true,
            leaves: parking_lot::Mutex::new(Vec::new()),
            outcome,
            checks: AtomicUsize::new(0),
        };
        execute(&f.db, &discord, &claim, &WorkerLimits::default())
            .await
            .unwrap();
        assert_eq!(*discord.leaves.lock(), vec![10]);
        assert_eq!(
            discord.checks.load(Ordering::SeqCst),
            0,
            "owner actions skip the actor permission check"
        );
        let (state, code) = f.persisted_status(&job).await;
        assert_eq!(state, expected.0);
        assert_eq!(code.as_deref(), Some(expected.1));
    }
}

#[tokio::test]
async fn confirmed_owner_leave_retires_that_membership_after_recording_the_receipt() {
    for (outcome, retired) in [
        (Outcome::succeeded("left_guild"), true),
        (Outcome::succeeded("already_left"), true),
        (Outcome::failed("discord_rejected"), false),
        (Outcome::uncertain("discord_outcome_unknown"), false),
    ] {
        let f = Fixture::new();
        f.place_guild(10).await;
        let job = f.enqueue(10, "leave", Action::LeaveGuild {}).await;
        let claim = db::claim_bot_action(&f.db, now()).await.unwrap().unwrap();
        let discord = OwnerLeaveDiscord {
            membership: true,
            leaves: parking_lot::Mutex::new(Vec::new()),
            outcome,
            checks: AtomicUsize::new(0),
        };
        execute(&f.db, &discord, &claim, &WorkerLimits::default())
            .await
            .unwrap();
        // The receipt keeps Discord's outcome: retirement follows it, so the
        // transition that invalidates running work cannot rewrite it.
        let (state, code) = f.persisted_status(&job).await;
        assert_eq!(
            (state.as_str(), code.as_deref()),
            (outcome.state, Some(outcome.code))
        );
        let (_, active) = db::guild_membership_observation(&f.db, 10)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            active, !retired,
            "only a confirmed departure retires the exact membership without the gateway event"
        );
    }
}

/// Fails every enrollment update until the trigger is dropped.
async fn reject_enrollment_writes(db: &Db) {
    db.with_conn(|conn| {
        conn.execute_batch_bounded(
            "CREATE TRIGGER reject_enrollment_write BEFORE UPDATE ON guild_enrollments
             BEGIN SELECT RAISE(ABORT, 'injected enrollment write failure'); END;",
            65_536,
        )
    })
    .await
    .unwrap();
}

async fn run_confirmed_owner_leave(f: &Fixture) -> (BotAction, bool) {
    f.place_guild(10).await;
    let job = f.enqueue(10, "leave", Action::LeaveGuild {}).await;
    let claim = db::claim_bot_action(&f.db, now()).await.unwrap().unwrap();
    reject_enrollment_writes(&f.db).await;
    let release = {
        let db = f.db.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            db.with_conn(|conn| {
                conn.execute_batch_bounded("DROP TRIGGER reject_enrollment_write;", 65_536)
            })
            .await
            .unwrap();
        })
    };
    let discord = OwnerLeaveDiscord {
        membership: true,
        leaves: parking_lot::Mutex::new(Vec::new()),
        outcome: Outcome::succeeded("left_guild"),
        checks: AtomicUsize::new(0),
    };
    execute(&f.db, &discord, &claim, &WorkerLimits::default())
        .await
        .unwrap();
    release.await.unwrap();
    let (_, active) = db::guild_membership_observation(&f.db, 10)
        .await
        .unwrap()
        .unwrap();
    (job, active)
}

#[tokio::test]
async fn confirmed_owner_leave_retries_a_failed_retirement_after_the_receipt() {
    let f = Fixture::new();
    // The first retirement attempt hits an enrollment write failure; the
    // receipt is already final, so only the bounded retry can retire the row.
    let (job, active) = run_confirmed_owner_leave(&f).await;
    let (state, code) = f.persisted_status(&job).await;
    assert_eq!(
        (state.as_str(), code.as_deref()),
        ("succeeded", Some("left_guild"))
    );
    assert!(
        !active,
        "a transient write failure must not leave a departed server active"
    );
}

#[tokio::test]
async fn confirmed_owner_leave_keeps_its_receipt_when_retirement_keeps_failing() {
    let f = Fixture::new();
    f.place_guild(10).await;
    let job = f.enqueue(10, "leave", Action::LeaveGuild {}).await;
    let claim = db::claim_bot_action(&f.db, now()).await.unwrap().unwrap();
    reject_enrollment_writes(&f.db).await;
    let discord = OwnerLeaveDiscord {
        membership: true,
        leaves: parking_lot::Mutex::new(Vec::new()),
        outcome: Outcome::succeeded("left_guild"),
        checks: AtomicUsize::new(0),
    };
    // Persistent failure is bounded: the worker still returns, the receipt
    // keeps Discord's outcome, and the gateway event remains the fallback.
    execute(&f.db, &discord, &claim, &WorkerLimits::default())
        .await
        .unwrap();
    assert_eq!(*discord.leaves.lock(), vec![10]);
    let (state, code) = f.persisted_status(&job).await;
    assert_eq!(
        (state.as_str(), code.as_deref()),
        ("succeeded", Some("left_guild"))
    );
    let (_, active) = db::guild_membership_observation(&f.db, 10)
        .await
        .unwrap()
        .unwrap();
    assert!(active);
}

#[tokio::test]
async fn confirmed_owner_leave_retires_its_membership_when_the_receipt_fails() {
    let f = Fixture::new();
    f.place_guild(10).await;
    let job = f.enqueue(10, "leave", Action::LeaveGuild {}).await;
    let claim = db::claim_bot_action(&f.db, now()).await.unwrap().unwrap();
    f.db.with_conn(|conn| {
        conn.execute_batch_bounded(
            "CREATE TRIGGER reject_leave_receipt BEFORE UPDATE ON bot_actions
             WHEN NEW.state='succeeded'
             BEGIN SELECT RAISE(ABORT, 'injected receipt failure'); END;",
            65_536,
        )
    })
    .await
    .unwrap();
    let discord = OwnerLeaveDiscord {
        membership: true,
        leaves: parking_lot::Mutex::new(Vec::new()),
        outcome: Outcome::succeeded("left_guild"),
        checks: AtomicUsize::new(0),
    };
    // The receipt error is still reported, but Discord already confirmed the
    // departure: that membership retires, and its unsaved running receipt
    // becomes uncertain like any work outliving its membership.
    assert!(
        execute(&f.db, &discord, &claim, &WorkerLimits::default())
            .await
            .is_err()
    );
    let (_, active) = db::guild_membership_observation(&f.db, 10)
        .await
        .unwrap()
        .unwrap();
    assert!(
        !active,
        "a lost receipt must not leave a departed server active"
    );
    let (state, code) = f.persisted_status(&job).await;
    assert_eq!(
        (state.as_str(), code.as_deref()),
        ("uncertain", Some("enrollment_ended"))
    );
    assert!(
        db::claim_bot_action(&f.db, now() + 1000)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(*discord.leaves.lock(), vec![10]);
}

#[tokio::test]
async fn owner_leave_requires_the_captured_membership() {
    let f = Fixture::new();
    let job = f.enqueue(10, "leave", Action::LeaveGuild {}).await;
    let claim = db::claim_bot_action(&f.db, now()).await.unwrap().unwrap();
    let discord = OwnerLeaveDiscord {
        membership: false,
        leaves: parking_lot::Mutex::new(Vec::new()),
        outcome: Outcome::succeeded("left_guild"),
        checks: AtomicUsize::new(0),
    };
    execute(&f.db, &discord, &claim, &WorkerLimits::default())
        .await
        .unwrap();
    assert!(
        discord.leaves.lock().is_empty(),
        "a changed membership must never dispatch a departure"
    );
    let (state, code) = f.persisted_status(&job).await;
    assert_eq!(state, "failed");
    assert_eq!(code.as_deref(), Some("bot_membership_changed"));
}

fn ban(user_id: i64, duration_minutes: Option<u32>) -> Action {
    Action::Ban {
        user_id,
        reason: "raid account".into(),
        delete_message_days: 1,
        duration_minutes,
    }
}

/// Discord for queued bans: the refusal check and the ban call are recorded.
/// `race` writes run after Discord applied the ban and before the worker
/// completes it, each a few milliseconds after the last.
struct BanDiscord {
    authorized: bool,
    refusal: Result<Option<&'static str>, ()>,
    outcome: Outcome,
    bans: parking_lot::Mutex<Vec<(i64, i64, u8, String)>>,
    race: Option<(Db, BotAction, Vec<BanRace>)>,
    /// Gateway deliveries `race` left to save or apply after completion.
    pending: parking_lot::Mutex<Vec<LateDelivery>>,
}
impl Default for BanDiscord {
    fn default() -> Self {
        Self {
            authorized: true,
            refusal: Ok(None),
            outcome: Outcome::succeeded("banned"),
            bans: parking_lot::Mutex::new(Vec::new()),
            race: None,
            pending: parking_lot::Mutex::new(Vec::new()),
        }
    }
}
#[serenity::async_trait]
impl DiscordActions for BanDiscord {
    async fn membership_matches(&self, _: &BotAction) -> Result<bool> {
        Ok(true)
    }
    async fn guild_joined_at_ns(&self, _: i64) -> Result<Option<i64>> {
        Ok(Some(1))
    }
    async fn authorized(&self, _: &BotAction) -> Result<bool> {
        Ok(self.authorized)
    }
    async fn valid_log_channel(&self, _: i64, _: i64) -> Result<bool> {
        Ok(true)
    }
    async fn unban(&self, _: i64, _: i64, _: &str) -> Outcome {
        panic!("not an unban")
    }
    async fn ban_refusal(&self, _: &BotAction, _: i64) -> Result<Option<&'static str>> {
        self.refusal
            .map_err(|()| anyhow::anyhow!("Discord unavailable"))
    }
    async fn ban(&self, guild: i64, user: i64, days: u8, reason: &str) -> Outcome {
        self.bans
            .lock()
            .push((guild, user, days, reason.to_owned()));
        if let Some((db, job, race)) = &self.race {
            for (n, write) in race.iter().enumerate() {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                if let Some(saved) = write.run(db, job, n).await {
                    self.pending.lock().push(saved);
                }
            }
        }
        self.outcome
    }
}

fn open_tenant(f: &Fixture) -> crate::tenant::TenantRuntime {
    crate::tenant::TenantRuntime::open(
        &f.db,
        &crate::config::DbConfig {
            path: f.path.clone(),
            pool_size: 2,
            ..Default::default()
        },
        &crate::config::GuildStoresConfig::default(),
        &crate::config::EvidenceConfig {
            backend: "none".into(),
            ..Default::default()
        },
    )
    .unwrap()
}

async fn member_ban_events(f: &Fixture) -> i64 {
    f.db.with_conn(|conn| {
        conn.query_row(
            "SELECT count(*) FROM events WHERE guild_id=10 AND event_type='member_ban'",
            params![],
            |row| Ok(row.get::<i64>(0)?),
        )
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn queued_ban_records_row_case_and_audit_only_after_discord_confirms() {
    for (label, outcome) in [
        ("succeeded", Outcome::succeeded("banned")),
        ("failed", Outcome::failed("bot_missing_permissions")),
        ("unknown", Outcome::failed("unknown_user")),
        ("uncertain", Outcome::uncertain("discord_outcome_unknown")),
    ] {
        let f = Fixture::new();
        let job = f.enqueue(10, label, ban(99, None)).await;
        let enrollment = db::guild_enrollment(&f.db, 10).await.unwrap().unwrap();
        let tenant = open_tenant(&f);
        tenant.activate(enrollment.clone()).await.unwrap().unwrap();
        let discord = BanDiscord {
            outcome,
            ..Default::default()
        };

        drain_with_tenant(&f.db, &tenant, &discord, &WorkerLimits::default())
            .await
            .unwrap();

        assert_eq!(
            *discord.bans.lock(),
            vec![(10, 99, 1, "raid account".to_owned())],
            "{label}: Discord create-ban with the audit reason and deletion window"
        );
        let status = f.status(&job).await;
        assert_eq!(
            (status.state.as_str(), status.outcome.as_deref()),
            (outcome.state, Some(outcome.code)),
            "{label}: Bot actions shows the result"
        );
        let rows = db::list_bans(&f.db, 10, 10).await.unwrap();
        let (store, scope) = tenant.live(enrollment).await.unwrap();
        let cases = store
            .case_ids(scope.clone(), None, 10, crate::tenant::case_limits())
            .await
            .unwrap();
        if outcome.state != "succeeded" {
            assert!(
                rows.is_empty(),
                "{label}: no ban record Discord didn't apply"
            );
            assert!(cases.is_empty(), "{label}: no case for an unconfirmed ban");
            assert_eq!(member_ban_events(&f).await, 0, "{label}");
            continue;
        }
        assert_eq!(rows.len(), 1);
        assert!(rows[0].active);
        assert_eq!(rows[0].user_id, 99);
        assert_eq!(rows[0].moderator_id, Some(42));
        assert_eq!(rows[0].reason.as_deref(), Some("raid account"));
        assert_eq!(member_ban_events(&f).await, 1);
        assert_eq!(cases.len(), 1);
        let case = store
            .case(scope, cases[0].clone(), crate::tenant::case_limits())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            case.source,
            crate::db::guild_data::CaseSource::Application {
                operation_id: crate::db::guild_data::CaseId::try_from(job.id.clone()).unwrap(),
            }
        );
        assert_eq!(case.action, crate::db::guild_data::CaseAction::Ban);
        assert_eq!(case.outcome, crate::db::guild_data::CaseOutcome::Succeeded);
        assert_eq!(case.subject_id, 99);
        assert_eq!(case.actor_id, Some(42));
        assert_eq!(case.reason.as_deref(), Some("raid account"));
    }
}

#[tokio::test]
async fn queued_ban_refusals_and_permission_failures_never_call_discord() {
    for (label, discord, code) in [
        (
            "owner",
            BanDiscord {
                refusal: Ok(Some("cannot_ban_owner")),
                ..Default::default()
            },
            "cannot_ban_owner",
        ),
        (
            "bot",
            BanDiscord {
                refusal: Ok(Some("cannot_ban_bot")),
                ..Default::default()
            },
            "cannot_ban_bot",
        ),
        (
            "bot-permission",
            BanDiscord {
                refusal: Ok(Some("bot_missing_ban_permission")),
                ..Default::default()
            },
            "bot_missing_ban_permission",
        ),
        (
            "above-bot",
            BanDiscord {
                refusal: Ok(Some("target_role_not_below_bot")),
                ..Default::default()
            },
            "target_role_not_below_bot",
        ),
        (
            "above-moderator",
            BanDiscord {
                refusal: Ok(Some("target_role_not_below_moderator")),
                ..Default::default()
            },
            "target_role_not_below_moderator",
        ),
        (
            "unknown-user",
            BanDiscord {
                refusal: Ok(Some("unknown_user")),
                ..Default::default()
            },
            "unknown_user",
        ),
        (
            "check-unavailable",
            BanDiscord {
                refusal: Err(()),
                ..Default::default()
            },
            "ban_check_unavailable",
        ),
        (
            "moderator-lost-ban-members",
            BanDiscord {
                authorized: false,
                ..Default::default()
            },
            "permission_revoked",
        ),
    ] {
        let f = Fixture::new();
        let job = f.enqueue(10, label, ban(99, None)).await;
        let enrollment = db::guild_enrollment(&f.db, 10).await.unwrap().unwrap();
        let tenant = open_tenant(&f);
        tenant.activate(enrollment.clone()).await.unwrap().unwrap();

        drain_with_tenant(&f.db, &tenant, &discord, &WorkerLimits::default())
            .await
            .unwrap();

        assert!(discord.bans.lock().is_empty(), "{label}");
        let status = f.status(&job).await;
        assert_eq!(status.state, "failed", "{label}");
        assert_eq!(status.outcome.as_deref(), Some(code), "{label}");
        assert!(
            db::list_bans(&f.db, 10, 10).await.unwrap().is_empty(),
            "{label}"
        );
        let (store, scope) = tenant.live(enrollment).await.unwrap();
        assert!(
            store
                .case_ids(scope, None, 10, crate::tenant::case_limits())
                .await
                .unwrap()
                .is_empty(),
            "{label}"
        );
    }
}

#[tokio::test]
async fn queued_ban_fills_its_gateway_echo_and_binds_its_deadline() {
    let f = Fixture::new();
    // The bot's own gateway echo of this request arrived first.
    let job = f.enqueue(10, "timed", ban(99, Some(30))).await;
    let echo = job.id.clone();
    f.db.with_conn(move |conn| {
        conn.execute_bounded(
            "INSERT INTO bans(guild_id,user_id,reason,created_at,active,operation_id)
             VALUES(10,99,'Reason unavailable','then',1,?1)",
            params![echo],
            65_536,
        )?;
        Ok(())
    })
    .await
    .unwrap();
    let enrollment = db::guild_enrollment(&f.db, 10).await.unwrap().unwrap();
    let before = now();
    drain(&f.db, &BanDiscord::default(), &WorkerLimits::default())
        .await
        .unwrap();
    assert_eq!(f.status(&job).await.state, "succeeded");
    let rows = db::list_bans(&f.db, 10, 10).await.unwrap();
    assert_eq!(rows.len(), 1, "the echo row is this ban, not a second one");
    assert_eq!(rows[0].moderator_id, Some(42));
    assert_eq!(rows[0].reason.as_deref(), Some("raid account"));
    let id = rows[0].id;
    let (expires_at, bound): (i64, String) =
        f.db.with_conn(move |conn| {
            conn.query_row(
                "SELECT expires_at, expiry_enrollment_id FROM bans WHERE id=?1",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
        })
        .await
        .unwrap();
    assert!((before + 1800..=now() + 1800).contains(&expires_at));
    assert_eq!(bound, enrollment.id);
}

/// Local writes that can land between Discord applying a queued ban and its
/// completion.
#[derive(Clone, Copy, Debug)]
enum BanRace {
    /// The bot's own gateway echo of this request, saved and applied.
    Echo,
    /// The owned echo saved before completion, projected afterward.
    EchoSaved,
    /// The owned echo observed before completion, saved and projected afterward.
    EchoObserved,
    /// A gateway unban, saved and applied.
    Unban,
    /// A gateway unban saved but applied only after completion.
    UnbanSaved,
    /// A `member_unban` event without a gateway delivery, as a queued unban
    /// records: active rows end.
    UnbanEvent,
    /// A newer ban row recorded outside the gateway, as a command records.
    Reban,
    /// A newer gateway ban by someone else, saved but applied only after
    /// completion.
    RebanSaved,
    /// A gateway unban observed now but saved and applied only after
    /// completion, as when its membership capture or save is still retrying.
    UnbanObserved,
    /// A newer gateway ban by someone else observed now but saved and applied
    /// only after completion.
    RebanObserved,
}

impl BanRace {
    fn observed_late(self) -> bool {
        matches!(self, Self::UnbanObserved | Self::RebanObserved)
    }
}

/// A gateway delivery the race left for after completion.
enum LateDelivery {
    /// Saved; apply it.
    Saved(String),
    /// Observed only; save then apply it.
    Observed(Box<db::GatewayBanDelivery>),
}

impl LateDelivery {
    async fn apply(self, db: &Db) {
        let id = match self {
            Self::Saved(id) => id,
            Self::Observed(delivery) => {
                db::save_gateway_ban_delivery(db, *delivery)
                    .await
                    .unwrap()
                    .id
            }
        };
        db::apply_gateway_ban_delivery(db, id).await.unwrap();
    }
}

/// A gateway delivery for user 99 of guild 10, observed now.
async fn observed_delivery(
    db: &Db,
    id: String,
    payload: db::GatewayBanPayload,
) -> db::GatewayBanDelivery {
    db::GatewayBanDelivery {
        id,
        enrollment: db::guild_enrollment(db, 10).await.unwrap().unwrap(),
        user_id: 99,
        observed_at: chrono::Utc::now().to_rfc3339(),
        payload,
        case: None,
    }
}

/// [`observed_delivery`], saved.
async fn gateway_delivery(db: &Db, id: String, payload: db::GatewayBanPayload) -> String {
    db::save_gateway_ban_delivery(db, observed_delivery(db, id, payload).await)
        .await
        .unwrap()
        .id
}

fn gateway_ban(operation_id: Option<String>) -> db::GatewayBanPayload {
    db::GatewayBanPayload::Ban {
        user_name: "target".into(),
        user_display_name: None,
        owned_by_bot: operation_id.is_some(),
        operation_id,
        member_was_banned: true,
        pending_audits: Vec::new(),
        overlapping_deliveries: Vec::new(),
        audit_after_ms: 0,
    }
}

impl BanRace {
    /// Make this write; a saved delivery left to apply later is returned.
    async fn run(self, db: &Db, job: &BotAction, n: usize) -> Option<LateDelivery> {
        let id = format!("{}-{n}", job.id);
        let unban = db::GatewayBanPayload::Unban { suppressed: false };
        let sql = match self {
            Self::Echo => {
                let id = gateway_delivery(db, id, gateway_ban(Some(job.id.clone()))).await;
                db::apply_gateway_ban_delivery(db, id).await.unwrap();
                return None;
            }
            Self::EchoSaved => {
                let id = gateway_delivery(db, id, gateway_ban(Some(job.id.clone()))).await;
                return Some(LateDelivery::Saved(id));
            }
            Self::EchoObserved => {
                let delivery = observed_delivery(db, id, gateway_ban(Some(job.id.clone()))).await;
                return Some(LateDelivery::Observed(Box::new(delivery)));
            }
            Self::Unban => {
                let id = gateway_delivery(db, id, unban).await;
                db::apply_gateway_ban_delivery(db, id).await.unwrap();
                return None;
            }
            Self::UnbanSaved => {
                return Some(LateDelivery::Saved(gateway_delivery(db, id, unban).await));
            }
            Self::RebanSaved => {
                let id = gateway_delivery(db, id, gateway_ban(None)).await;
                return Some(LateDelivery::Saved(id));
            }
            Self::UnbanObserved => {
                let delivery = observed_delivery(db, id, unban).await;
                return Some(LateDelivery::Observed(Box::new(delivery)));
            }
            Self::RebanObserved => {
                let delivery = observed_delivery(db, id, gateway_ban(None)).await;
                return Some(LateDelivery::Observed(Box::new(delivery)));
            }
            Self::UnbanEvent => vec![
                "UPDATE bans SET active=0 WHERE guild_id=10 AND user_id=99 AND active=1".to_owned(),
                format!(
                    "INSERT INTO events(guild_id,event_type,user_id,data,created_at)
                     VALUES(10,'member_unban',99,'{{}}','{}')",
                    chrono::Utc::now().to_rfc3339()
                ),
            ],
            Self::Reban => vec![format!(
                "INSERT INTO bans(guild_id,user_id,moderator_id,reason,created_at,active)
                 VALUES(10,99,7,'permanent','{}',1)",
                chrono::Utc::now().to_rfc3339()
            )],
        };
        db.with_conn(move |conn| {
            for sql in sql {
                conn.execute_bounded(&sql, params![], 65_536)?;
            }
            Ok(())
        })
        .await
        .unwrap();
        None
    }
}

/// (operation_id, active, moderator_id, expires_at) of one ban row.
type BanRowState = (Option<String>, bool, Option<i64>, Option<i64>);

#[tokio::test]
async fn queued_ban_completion_keeps_a_later_unban_or_ban() {
    use BanRace::*;
    // (label, writes before completion, whether a newer ban stays active).
    // Saved deliveries are applied after completion, then the echo arrives if
    // it has not yet.
    for (label, race, rebanned) in [
        (
            "unban-late-echo-later-unban",
            &[Unban, EchoObserved, Unban][..],
            false,
        ),
        (
            "unban-late-echo-later-reban",
            &[Unban, EchoObserved, Unban, Reban][..],
            true,
        ),
        (
            "unban-late-echo-pending-unban",
            &[Unban, EchoObserved, UnbanSaved][..],
            false,
        ),
        (
            "unban-late-echo-pending-reban",
            &[Unban, EchoObserved, UnbanSaved, RebanSaved][..],
            true,
        ),
        ("echo-unban", &[Echo, Unban][..], false),
        ("echo-unban-reban", &[Echo, Unban, Reban][..], true),
        ("echo-pending-unban", &[Echo, UnbanSaved][..], false),
        ("pending-echo-unban", &[EchoSaved, Unban][..], false),
        (
            "pending-echo-pending-unban",
            &[EchoSaved, UnbanSaved][..],
            false,
        ),
        (
            "pending-echo-unban-redelivery",
            &[EchoSaved, UnbanSaved, EchoSaved][..],
            false,
        ),
        (
            "unban-pending-echo-unban-reban",
            &[Unban, EchoSaved, UnbanSaved, RebanSaved][..],
            true,
        ),
        (
            "unban-echo-pending-unban",
            &[Unban, Echo, UnbanSaved][..],
            false,
        ),
        (
            "unban-echo-pending-unban-reban",
            &[Unban, Echo, UnbanSaved, RebanSaved][..],
            true,
        ),
        ("unban-before-echo", &[Unban][..], false),
        ("pending-unban-before-echo", &[UnbanSaved][..], false),
        ("unban-event-before-echo", &[UnbanEvent][..], false),
        ("reban-row-before-echo", &[Reban][..], true),
        ("pending-reban-before-echo", &[RebanSaved][..], true),
        ("unban-saved-after-completion", &[UnbanObserved][..], false),
        (
            "unban-reban-saved-after-completion",
            &[UnbanObserved, RebanObserved][..],
            true,
        ),
        (
            "unban-pending-reban-before-echo",
            &[Unban, RebanSaved][..],
            true,
        ),
    ] {
        for reverse_projection in [false, true] {
            // Reverse the newly admitted late-save interleavings; earlier
            // projected-echo cases retain their established projection order.
            if reverse_projection && !race.iter().any(|write| matches!(write, EchoObserved)) {
                continue;
            }
            let f = Fixture::new();
            // Capture the echo before the later boundaries even when its save is
            // delayed. Creating its observation after an unban models a new ban,
            // not a late delivery of the older one.
            let mut writes = race.to_vec();
            if !writes
                .iter()
                .any(|write| matches!(write, Echo | EchoSaved | EchoObserved))
            {
                writes.insert(0, EchoObserved);
            }
            let job = f.enqueue(10, label, ban(99, Some(30))).await;
            let discord = BanDiscord {
                race: Some((f.db.clone(), job.clone(), writes)),
                ..Default::default()
            };
            drain(&f.db, &discord, &WorkerLimits::default())
                .await
                .unwrap();
            let mut pending = std::mem::take(&mut *discord.pending.lock());
            if reverse_projection {
                pending.reverse();
            }
            for late in pending {
                late.apply(&f.db).await;
            }

            let status = f.status(&job).await;
            assert_eq!(status.state, "succeeded", "{label}: Discord's result stays");
            let op = job.id.clone();
            let audited: i64 =
                f.db.with_conn(move |conn| {
                    conn.query_row(
                        "SELECT count(*) FROM events WHERE event_type='member_ban'
                     AND json_extract(data,'$.action_id')=?1",
                        params![op],
                        |row| Ok(row.get(0)?),
                    )
                })
                .await
                .unwrap();
            assert_eq!(audited, 1, "{label}: the ban is audited once");
            let rows: Vec<BanRowState> =
                f.db.with_conn(|conn| {
                    let mut stmt = conn.prepare(
                        "SELECT operation_id, active, moderator_id, expires_at FROM bans
                     WHERE guild_id=10 AND user_id=99 ORDER BY id",
                    )?;
                    let rows = stmt.query_map(params![], |row| {
                        Ok((
                            row.get(0)?,
                            row.get::<i64>(1)? != 0,
                            row.get(2)?,
                            row.get(3)?,
                        ))
                    })?;
                    let mut out = Vec::new();
                    for row in rows {
                        out.push(row?);
                    }
                    Ok(out)
                })
                .await
                .unwrap();
            let mine: Vec<_> = rows
                .iter()
                .filter(|row| row.0.as_deref() == Some(job.id.as_str()))
                .collect();
            assert_eq!(mine.len(), 1, "{label}: one row for this ban: {rows:?}");
            assert!(
                !mine[0].1,
                "{label}: a later unban or ban ended it: {rows:?}"
            );
            assert_eq!(mine[0].2, Some(42), "{label}: the requester is recorded");
            if !race
                .iter()
                .any(|write| write.observed_late() || matches!(write, EchoObserved))
            {
                assert_eq!(mine[0].3, None, "{label}: no deadline on an ended ban");
            }
            assert!(
                rows.iter().all(|row| !row.1 || row.3.is_none()),
                "{label}: no deadline stays effective: {rows:?}"
            );
            let active: Vec<_> = rows.iter().filter(|row| row.1).collect();
            if rebanned {
                assert_eq!(
                    active.len(),
                    1,
                    "{label}: the newer ban is active: {rows:?}"
                );
                assert_eq!(active[0].0, None, "{label}: {rows:?}");
                assert_eq!(
                    active[0].3, None,
                    "{label}: the newer permanent ban takes no deadline"
                );
            } else {
                assert!(active.is_empty(), "{label}: nothing resurrected: {rows:?}");
            }
        }
    }
}

#[tokio::test]
async fn queued_ban_completion_keeps_its_own_echo_current_with_its_deadline() {
    use BanRace::*;
    for (label, race) in [
        ("unban-then-late-own-echo", vec![Unban, EchoObserved]),
        (
            "pending-unban-then-late-own-echo",
            vec![UnbanSaved, EchoObserved],
        ),
        (
            "unban-event-then-late-own-echo",
            vec![UnbanEvent, EchoObserved],
        ),
        ("own-echo", vec![Echo]),
        ("unban-then-own-echo", vec![Unban, Echo]),
        ("pending-unban-then-own-echo", vec![UnbanSaved, Echo]),
        ("unban-event-then-own-echo", vec![UnbanEvent, Echo]),
        ("pending-own-echo", vec![EchoSaved]),
        ("unban-then-pending-own-echo", vec![Unban, EchoSaved]),
        (
            "pending-unban-then-pending-own-echo",
            vec![UnbanSaved, EchoSaved],
        ),
        (
            "unban-event-then-pending-own-echo",
            vec![UnbanEvent, EchoSaved],
        ),
    ] {
        let f = Fixture::new();
        let job = f.enqueue(10, label, ban(99, Some(30))).await;
        let discord = BanDiscord {
            race: Some((f.db.clone(), job.clone(), race)),
            ..Default::default()
        };
        let before = now();
        drain(&f.db, &discord, &WorkerLimits::default())
            .await
            .unwrap();
        // An earlier saved unban still cannot end this newer echo when applied.
        let pending = std::mem::take(&mut *discord.pending.lock());
        for late in pending {
            late.apply(&f.db).await;
        }
        assert_eq!(f.status(&job).await.state, "succeeded", "{label}");
        let rows = db::list_bans(&f.db, 10, 10).await.unwrap();
        assert_eq!(rows.len(), 1, "{label}: its own echo is not a later ban");
        assert!(rows[0].active, "{label}");
        assert_eq!(rows[0].moderator_id, Some(42), "{label}");
        let id = rows[0].id;
        let (expires_at, bound): (Option<i64>, Option<String>) =
            f.db.with_conn(move |conn| {
                conn.query_row(
                    "SELECT expires_at, expiry_enrollment_id FROM bans WHERE id=?1",
                    params![id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
            })
            .await
            .unwrap();
        assert!(
            expires_at.is_some(),
            "{label}: the current ban takes its deadline"
        );
        assert!((before + 1800..=now() + 1800).contains(&expires_at.unwrap()));
        assert_eq!(
            bound, job.enrollment_id,
            "{label}: deadline is membership-bound"
        );
        let due = db::next_expired_ban(&f.db, now() + 1801, Vec::new(), Vec::new(), Vec::new())
            .await
            .unwrap()
            .expect("the timed ban must reach automatic unban selection");
        assert_eq!(due.id, id, "{label}: expiry selects this exact ban");
        assert_eq!(Some(due.enrollment.id), bound, "{label}");
    }
}

#[tokio::test]
async fn queued_ban_holds_the_command_ban_slot_through_dispatch_and_completion() {
    /// A ban command that runs once Discord shows the queued ban records it as
    /// present, as the command does, whenever it can take the user's ban slot.
    struct CommandDuringBan<'a> {
        app: &'a crate::state::BotState,
        command_ran: parking_lot::Mutex<Vec<bool>>,
    }
    #[serenity::async_trait]
    impl DiscordActions for CommandDuringBan<'_> {
        async fn membership_matches(&self, _: &BotAction) -> Result<bool> {
            Ok(true)
        }
        async fn guild_joined_at_ns(&self, _: i64) -> Result<Option<i64>> {
            Ok(Some(1))
        }
        async fn authorized(&self, _: &BotAction) -> Result<bool> {
            Ok(true)
        }
        async fn valid_log_channel(&self, _: i64, _: i64) -> Result<bool> {
            Ok(true)
        }
        async fn unban(&self, _: i64, _: i64, _: &str) -> Outcome {
            panic!("not an unban")
        }
        async fn ban_refusal(&self, _: &BotAction, _: i64) -> Result<Option<&'static str>> {
            Ok(None)
        }
        async fn ban(&self, guild: i64, user: i64, _: u8, _: &str) -> Outcome {
            let ran = match crate::member_directory::begin_command_ban_in_progress(
                self.app,
                guild as u64,
                user as u64,
            ) {
                Ok(_command) => {
                    let enrollment = db::guild_enrollment(&self.app.db, guild).await.unwrap();
                    crate::commands::behaviors::continue_present_command_ban(
                        self.app,
                        enrollment,
                        crate::commands::behaviors::PresentCommandBan {
                            target: user,
                            known_name: Some("raider"),
                            global_name: None,
                            actor: 7,
                            actor_name: "moderator",
                            reason: "command ban",
                            discord_reason: None,
                            captured: None,
                        },
                    )
                    .await
                    .unwrap();
                    true
                }
                Err(_) => false,
            };
            self.command_ran.lock().push(ran);
            Outcome::succeeded("banned")
        }
    }

    let f = Fixture::new();
    let refused = f.enqueue(10, "refused", ban(99, None)).await;
    let enrollment = db::guild_enrollment(&f.db, 10).await.unwrap().unwrap();
    let app = crate::state::BotState::new(Default::default(), f.db.clone()).unwrap();
    app.activation.mark_lock_held(true);
    app.tenant.activate(enrollment).await.unwrap();
    let discord = CommandDuringBan {
        app: &app,
        command_ran: Default::default(),
    };

    // A ban command already in progress refuses the queued ban before Discord.
    let command = crate::member_directory::begin_command_ban_in_progress(&app, 10, 99).unwrap();
    drain_with_state(&app, &discord, &WorkerLimits::default())
        .await
        .unwrap();
    drop(command);
    assert!(discord.command_ran.lock().is_empty());
    let status = f.status(&refused).await;
    assert_eq!(
        (status.state.as_str(), status.outcome.as_deref()),
        ("failed", Some("ban_in_progress"))
    );
    assert!(db::list_bans(&f.db, 10, 10).await.unwrap().is_empty());

    // A ban command started while Discord applies the queued ban is refused,
    // so it cannot record that ban first and take its deadline.
    let job = f.enqueue(10, "timed", ban(99, Some(30))).await;
    let before = now();
    drain_with_state(&app, &discord, &WorkerLimits::default())
        .await
        .unwrap();
    assert_eq!(*discord.command_ran.lock(), vec![false]);
    assert_eq!(f.status(&job).await.state, "succeeded");
    let rows = db::list_bans(&f.db, 10, 10).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert!(rows[0].active);
    assert_eq!(rows[0].moderator_id, Some(42));
    let due = db::next_expired_ban(&f.db, now() + 1801, Vec::new(), Vec::new(), Vec::new())
        .await
        .unwrap()
        .expect("the queued timed ban keeps its deadline");
    assert_eq!(due.id, rows[0].id);
    assert!(before + 1800 <= due.expires_at);
    // The slot is released after completion.
    drop(crate::member_directory::begin_command_ban_in_progress(&app, 10, 99).unwrap());
}

#[tokio::test]
async fn queued_ban_late_echo_recovers_after_receipt_pruning_and_never_replays() {
    let f = Fixture::new();
    let job = f.enqueue(10, "late-echo-replay", ban(99, Some(30))).await;
    let discord = BanDiscord {
        race: Some((
            f.db.clone(),
            job.clone(),
            vec![BanRace::Unban, BanRace::EchoObserved],
        )),
        ..Default::default()
    };
    let before = now();
    drain(&f.db, &discord, &WorkerLimits::default())
        .await
        .unwrap();
    assert_eq!(f.status(&job).await.state, "succeeded");
    assert!(!db::list_bans(&f.db, 10, 10).await.unwrap()[0].active);
    let pending = std::mem::take(&mut *discord.pending.lock());
    let LateDelivery::Observed(echo) = pending.into_iter().next().unwrap() else {
        panic!("expected unsaved echo")
    };
    let observed_at = echo.observed_at.clone();
    // Operational receipts are prunable; the moderation record must retain
    // everything needed to reconcile the first exact echo.
    assert_eq!(
        db::prune_bot_action_history(&f.db, now() + 8 * 86400, Limits::default())
            .await
            .unwrap(),
        1
    );
    let saved = db::save_gateway_ban_delivery(&f.db, *echo).await.unwrap();
    let rows = db::list_bans(&f.db, 10, 10).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert!(
        rows[0].active,
        "the durable echo repairs the mirror before projection"
    );
    assert_eq!(rows[0].created_at, observed_at);
    let due = db::next_expired_ban(&f.db, now() + 1801, Vec::new(), Vec::new(), Vec::new())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(due.id, rows[0].id);
    let expiry: i64 =
        f.db.with_conn(move |conn| {
            conn.query_row(
                "SELECT expires_at FROM bans WHERE id=?1",
                params![due.id],
                |row| Ok(row.get(0)?),
            )
        })
        .await
        .unwrap();
    assert!((before + 1800..=now() + 1800).contains(&expiry));
    assert_eq!(
        member_ban_events(&f).await,
        1,
        "recovery does not duplicate audit events"
    );
    db::save_gateway_ban_delivery(&f.db, saved.clone())
        .await
        .unwrap();
    assert!(matches!(
        db::apply_gateway_ban_delivery(&f.db, saved.id.clone())
            .await
            .unwrap(),
        Some(db::GatewayBanWrite::Existing { .. })
    ));
    db::apply_gateway_ban_delivery(&f.db, saved.id)
        .await
        .unwrap();
    let unban = gateway_delivery(
        &f.db,
        "after-recovery".into(),
        db::GatewayBanPayload::Unban { suppressed: false },
    )
    .await;
    db::apply_gateway_ban_delivery(&f.db, unban).await.unwrap();
    let replay =
        gateway_delivery(&f.db, "owned-redelivery".into(), gateway_ban(Some(job.id))).await;
    db::apply_gateway_ban_delivery(&f.db, replay).await.unwrap();
    let rows = db::list_bans(&f.db, 10, 10).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert!(
        !rows[0].active,
        "a redelivery must never resurrect the ended ban"
    );
    assert_eq!(
        rows[0].created_at, observed_at,
        "the first echo fixes ordering permanently"
    );
    assert!(
        db::next_expired_ban(&f.db, now() + 1801, Vec::new(), Vec::new(), Vec::new())
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn queued_ban_late_echo_preserves_a_consumed_deadline_and_its_dispatch() {
    for echo_before_dispatch in [false, true] {
        let f = Fixture::new();
        let job = f.enqueue(10, "consumed-late-echo", ban(99, Some(30))).await;
        let ban_discord = BanDiscord {
            race: Some((f.db.clone(), job.clone(), vec![BanRace::EchoObserved])),
            ..Default::default()
        };
        drain(&f.db, &ban_discord, &WorkerLimits::default())
            .await
            .unwrap();
        let claimed = db::next_expired_ban(&f.db, now() + 1801, Vec::new(), Vec::new(), Vec::new())
            .await
            .unwrap()
            .unwrap();
        assert!(db::claim_expired_ban(&f.db, &claimed).await.unwrap());
        let late = std::mem::take(&mut *ban_discord.pending.lock())
            .pop()
            .unwrap();
        let discord = MockDiscord {
            outcome: Outcome::uncertain("request_timed_out"),
            ..Default::default()
        };
        if echo_before_dispatch {
            late.apply(&f.db).await;
            assert_eq!(
                db::expired_ban_state(&f.db, &claimed).await.unwrap(),
                db::ExpiredBanState::Current,
                "reconciliation must preserve the already-consumed claim's membership"
            );
            dispatch_expired_ban(
                &f.db,
                None,
                &discord,
                ConsumedExpiry(claimed),
                &WorkerLimits::default(),
            )
            .await
            .unwrap();
        } else {
            dispatch_expired_ban(
                &f.db,
                None,
                &discord,
                ConsumedExpiry(claimed),
                &WorkerLimits::default(),
            )
            .await
            .unwrap();
            late.apply(&f.db).await;
        }
        expire_bans(
            &f.db,
            None,
            &discord,
            now() + 1801,
            &WorkerLimits::default(),
        )
        .await
        .unwrap();
        assert_eq!(
            discord.calls.load(Ordering::SeqCst),
            1,
            "a consumed deadline never dispatches twice"
        );
        assert!(
            db::next_expired_ban(&f.db, now() + 1801, Vec::new(), Vec::new(), Vec::new())
                .await
                .unwrap()
                .is_none()
        );
    }
}

#[tokio::test]
async fn queued_ban_completion_replaces_a_ban_recorded_before_its_request() {
    let f = Fixture::new();
    f.db.with_conn(|conn| {
        conn.execute_bounded(
            "INSERT INTO bans(guild_id,user_id,moderator_id,reason,created_at,active)
             VALUES(10,99,7,'older','2020-01-01T00:00:00+00:00',1)",
            params![],
            65_536,
        )?;
        Ok(())
    })
    .await
    .unwrap();
    let job = f.enqueue(10, "older", ban(99, Some(30))).await;
    drain(&f.db, &BanDiscord::default(), &WorkerLimits::default())
        .await
        .unwrap();
    assert_eq!(f.status(&job).await.state, "succeeded");
    let rows = db::list_bans(&f.db, 10, 10).await.unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows[0].active, "this ban is the current one");
    assert_eq!(rows[0].moderator_id, Some(42));
    assert!(!rows[1].active, "the older ban is kept as history");
    let id = rows[0].id;
    let expires_at: Option<i64> =
        f.db.with_conn(move |conn| {
            conn.query_row(
                "SELECT expires_at FROM bans WHERE id=?1",
                params![id],
                |row| Ok(row.get(0)?),
            )
        })
        .await
        .unwrap();
    assert!(expires_at.is_some(), "the current ban takes its deadline");
}

#[test]
fn ban_refusal_follows_the_ban_command_and_discord_role_hierarchy() {
    use serenity::model::guild::{Member, PartialGuild, Role};
    use serenity::model::id::RoleId;
    let mut guild: PartialGuild = serde_json::from_value(serde_json::json!({
        "id":"10", "name":"fixture", "owner_id":"11", "verification_level":0,
        "default_message_notifications":0, "explicit_content_filter":0, "roles":[],
        "emojis":[], "features":[], "mfa_level":0, "system_channel_flags":0,
        "premium_tier":0, "preferred_locale":"en-US", "nsfw_level":0,
        "stickers":[], "premium_progress_bar_enabled":false
    }))
    .unwrap();
    let role = |id: u64, position: u16, permissions: Permissions| {
        let mut role = Role::default();
        role.id = RoleId::new(id);
        role.position = position;
        role.permissions = permissions;
        role
    };
    for role in [
        role(30, 30, Permissions::BAN_MEMBERS),
        role(20, 20, Permissions::BAN_MEMBERS),
        role(15, 15, Permissions::empty()),
        role(10, 10, Permissions::empty()),
        // Distinct roles sharing a position: Discord ranks the lower ID higher.
        role(29, 30, Permissions::empty()),
        role(31, 30, Permissions::empty()),
        role(19, 20, Permissions::empty()),
        role(21, 20, Permissions::empty()),
    ] {
        guild.roles.insert(role.id, role);
    }
    let member = |id: u64, roles: &[u64]| {
        let mut member = Member::default();
        member.user.id = UserId::new(id);
        member.roles = roles.iter().map(|id| RoleId::new(*id)).collect();
        member
    };
    let bot = member(1, &[30]);
    let moderator = member(42, &[20]);
    let target = member(99, &[10]);
    assert_eq!(
        ban_refusal(&guild, &bot, &moderator, Some(&target), 99),
        None
    );
    assert_eq!(
        ban_refusal(&guild, &bot, &moderator, None, 99),
        None,
        "someone outside the server is banned by ID"
    );
    assert_eq!(
        ban_refusal(&guild, &bot, &moderator, Some(&member(11, &[])), 11),
        Some("cannot_ban_owner")
    );
    assert_eq!(
        ban_refusal(&guild, &bot, &moderator, Some(&bot), 1),
        Some("cannot_ban_bot")
    );
    assert_eq!(
        ban_refusal(&guild, &member(1, &[15]), &moderator, Some(&target), 99),
        Some("bot_missing_ban_permission")
    );
    let above_moderator = member(99, &[20]);
    assert_eq!(
        ban_refusal(&guild, &bot, &moderator, Some(&above_moderator), 99),
        Some("target_role_not_below_moderator"),
        "an equal role is not below the moderator"
    );
    assert_eq!(
        ban_refusal(&guild, &bot, &member(42, &[15]), Some(&above_moderator), 99),
        Some("target_role_not_below_moderator")
    );
    assert_eq!(
        ban_refusal(&guild, &bot, &member(11, &[]), Some(&above_moderator), 99),
        None,
        "the owner moderates above every role"
    );
    let above_bot = member(99, &[30]);
    assert_eq!(
        ban_refusal(&guild, &bot, &member(11, &[]), Some(&above_bot), 99),
        Some("target_role_not_below_bot")
    );
    // Equal positions follow Discord's ID tie-break for both comparisons.
    assert_eq!(
        ban_refusal(&guild, &bot, &moderator, Some(&member(99, &[21])), 99),
        None,
        "a higher-ID role at the moderator's position is below the moderator"
    );
    assert_eq!(
        ban_refusal(&guild, &bot, &moderator, Some(&member(99, &[19])), 99),
        Some("target_role_not_below_moderator"),
        "a lower-ID role at the moderator's position is above the moderator"
    );
    assert_eq!(
        ban_refusal(&guild, &bot, &member(11, &[]), Some(&member(99, &[31])), 99),
        None,
        "a higher-ID role at the bot's position is below the bot"
    );
    assert_eq!(
        ban_refusal(&guild, &bot, &member(11, &[]), Some(&member(99, &[29])), 99),
        Some("target_role_not_below_bot"),
        "a lower-ID role at the bot's position is above the bot"
    );
    assert_eq!(
        classify_ban_response(403, 50013),
        Outcome::failed("bot_missing_permissions")
    );
    assert_eq!(
        classify_ban_response(404, 10013),
        Outcome::failed("unknown_user")
    );
    assert_eq!(
        classify_ban_response(400, 0),
        Outcome::failed("discord_rejected")
    );
    assert_eq!(
        classify_ban_response(500, 0),
        Outcome::uncertain("discord_outcome_unknown")
    );
}

#[tokio::test]
async fn queued_ban_checks_discord_lookup_and_timeout_responses() {
    use hyper::service::{make_service_fn, service_fn};
    use hyper::{Body, Method, Request, Response, Server};
    use parking_lot::Mutex;
    use serde_json::{json, to_value};
    use serenity::model::guild::{Guild, Member, Role};
    use serenity::model::id::RoleId;
    use std::convert::Infallible;
    use std::sync::{Arc, atomic::AtomicBool};

    let f = Fixture::new();
    let joined_at = serenity::model::Timestamp::parse("2026-01-01T00:00:00Z").unwrap();
    db::enroll_guild(&f.db, 10, joined_at.timestamp_nanos_opt().unwrap())
        .await
        .unwrap();

    let mut bot = Member::default();
    bot.user.id = UserId::new(7);
    bot.roles = vec![RoleId::new(30)];
    bot.joined_at = Some(joined_at);
    let mut actor = Member::default();
    actor.user.id = UserId::new(42);
    actor.roles = vec![RoleId::new(20)];
    let mut ordinary_target = Member::default();
    ordinary_target.user.id = UserId::new(98);
    let mut rejoined_target = Member::default();
    rejoined_target.user.id = UserId::new(99);
    rejoined_target.roles = vec![RoleId::new(25)];
    let mut guild = Guild::default();
    guild.id = GuildId::new(10);
    guild.owner_id = UserId::new(11);
    for (position, permissions) in [
        (20, Permissions::BAN_MEMBERS),
        (25, Permissions::empty()),
        (27, Permissions::BAN_MEMBERS),
        (30, Permissions::BAN_MEMBERS),
    ] {
        let mut role = Role::default();
        role.id = RoleId::new(u64::from(position));
        role.permissions = permissions;
        role.position = position;
        guild.roles.insert(role.id, role);
    }

    let replies = Arc::new([
        to_value(guild).unwrap(),
        to_value(bot).unwrap(),
        to_value(actor).unwrap(),
        to_value(ordinary_target).unwrap(),
        to_value(rejoined_target).unwrap(),
    ]);
    let requests = Arc::new(Mutex::new(Vec::new()));
    let captured_requests = Arc::clone(&requests);
    let may_ban = Arc::new(AtomicBool::new(true));
    let actor_permission = Arc::clone(&may_ban);
    let has_rejoined = Arc::new(AtomicBool::new(false));
    let target_rejoined = Arc::clone(&has_rejoined);
    let demote_during_check = Arc::new(AtomicBool::new(false));
    let actor_demotion = Arc::clone(&demote_during_check);
    let server = Server::bind(&([127, 0, 0, 1], 0).into());
    let http = serenity::http::HttpBuilder::new("fixture")
        .proxy(format!("http://{}", server.local_addr()))
        .ratelimiter_disabled(true)
        .build();
    let server = tokio::spawn(server.serve(make_service_fn(move |_| {
        let replies = Arc::clone(&replies);
        let captured_requests = Arc::clone(&captured_requests);
        let actor_permission = Arc::clone(&actor_permission);
        let target_rejoined = Arc::clone(&target_rejoined);
        let actor_demotion = Arc::clone(&actor_demotion);
        async move {
            Ok::<_, Infallible>(service_fn(move |request: Request<Body>| {
                let path = request.uri().path();
                captured_requests
                    .lock()
                    .push((request.method().clone(), path.to_owned()));
                let (status, body) = match (request.method(), path) {
                    (&Method::GET, "/api/v10/guilds/10") => (200, replies[0].clone()),
                    (&Method::GET, "/api/v10/guilds/10/members/7") => (200, replies[1].clone()),
                    (&Method::GET, "/api/v10/guilds/10/members/42") => {
                        let mut actor = replies[2].clone();
                        if !actor_permission.load(Ordering::SeqCst) {
                            actor["roles"] = json!([]);
                        } else if actor_demotion.load(Ordering::SeqCst) {
                            // The first bot member read checks enrollment.
                            // The second models a demotion during hierarchy lookup.
                            let bot_reads = captured_requests
                                .lock()
                                .iter()
                                .filter(|(method, path)| {
                                    *method == Method::GET && path == "/api/v10/guilds/10/members/7"
                                })
                                .count();
                            if bot_reads < 2 {
                                actor["roles"] = json!(["27"]);
                            }
                        }
                        (200, actor)
                    }
                    (&Method::GET, "/api/v10/guilds/10/members/98") => (200, replies[3].clone()),
                    (&Method::GET, "/api/v10/guilds/10/members/99")
                        if target_rejoined.load(Ordering::SeqCst) =>
                    {
                        (200, replies[4].clone())
                    }
                    (&Method::GET, "/api/v10/guilds/10/members/99") => {
                        (404, json!({"code": 10007, "message": "Unknown Member"}))
                    }
                    (&Method::GET, "/api/v10/guilds/10/members/100") => {
                        (404, json!({"code": 10013, "message": "Unknown User"}))
                    }
                    (&Method::GET, "/api/v10/guilds/10/members/101") => {
                        (429, json!({"code": 0, "message": "Rate limited"}))
                    }
                    (&Method::GET, "/api/v10/guilds/10/members/102") => {
                        (503, json!({"code": 0, "message": "Service unavailable"}))
                    }
                    (&Method::PUT, "/api/v10/guilds/10/bans/99") => {
                        // Leave a definitive receipt so a later attempt can
                        // verify this target's roles after it joins.
                        (400, json!({"code": 0, "message": "Bad request"}))
                    }
                    (&Method::PUT, _) => (408, json!({"code": 0, "message": "Request Timeout"})),
                    _ => panic!("unexpected Discord request: {} {path}", request.method()),
                };
                std::future::ready(Ok::<_, Infallible>(
                    Response::builder()
                        .status(status)
                        .header("content-type", "application/json")
                        .body(Body::from(body.to_string()))
                        .unwrap(),
                ))
            }))
        }
    })));
    let activation = crate::activation::Activation::new();
    activation.mark_lock_held(true);
    let discord = LiveDiscord {
        http: &http,
        bot_user_id: UserId::new(7),
        activation: &activation,
    };

    for (label, target, rejoined, authorized, expected) in [
        (
            "present",
            98,
            false,
            true,
            Outcome::uncertain("discord_outcome_unknown"),
        ),
        (
            "absent",
            99,
            false,
            true,
            Outcome::failed("discord_rejected"),
        ),
        (
            "rejoined",
            99,
            true,
            true,
            Outcome::failed("target_role_not_below_moderator"),
        ),
        (
            "demoted",
            99,
            true,
            true,
            Outcome::failed("target_role_not_below_moderator"),
        ),
        (
            "unknown-user",
            100,
            false,
            true,
            Outcome::failed("unknown_user"),
        ),
        (
            "rate-limited",
            101,
            false,
            true,
            Outcome::failed("ban_check_unavailable"),
        ),
        (
            "unavailable",
            102,
            false,
            true,
            Outcome::failed("ban_check_unavailable"),
        ),
        (
            "revoked",
            103,
            false,
            false,
            Outcome::failed("permission_revoked"),
        ),
    ] {
        has_rejoined.store(rejoined, Ordering::SeqCst);
        may_ban.store(authorized, Ordering::SeqCst);
        demote_during_check.store(label == "demoted", Ordering::SeqCst);
        let job = db::enqueue_bot_action(
            &f.db,
            10,
            42,
            &f.request_key(label),
            Action::Ban {
                user_id: target,
                reason: "fixture".into(),
                delete_message_days: 0,
                duration_minutes: None,
            },
            now(),
            Limits::default(),
        )
        .await
        .unwrap();
        drain(&f.db, &discord, &WorkerLimits::default())
            .await
            .unwrap();
        let (state, outcome) = f.persisted_status(&job).await;
        assert_eq!(
            (state.as_str(), outcome.as_deref()),
            (expected.state, Some(expected.code)),
            "{label}"
        );
        let recorded = std::mem::take(&mut *requests.lock());
        for path in ["/api/v10/guilds/10", "/api/v10/guilds/10/members/42"] {
            assert_eq!(
                recorded
                    .iter()
                    .filter(|(method, h)| *method == Method::GET && h == path)
                    .count(),
                1,
                "{label} must read {path} once"
            );
        }
        let mutations: Vec<_> = recorded
            .iter()
            .filter(|(method, _)| *method == Method::PUT)
            .map(|(_, path)| path.as_str())
            .collect();
        if matches!(
            expected.code,
            "discord_outcome_unknown" | "discord_rejected"
        ) {
            assert_eq!(mutations, [format!("/api/v10/guilds/10/bans/{target}")]);
        } else {
            assert!(mutations.is_empty(), "{label} should not dispatch");
        }
    }
    let admission = now() - 1000;
    let expired = db::enqueue_bot_action(
        &f.db,
        10,
        42,
        &format!("{admission}_expired-ban"),
        ban(104, None),
        admission,
        Limits::default(),
    )
    .await
    .unwrap();
    drain(&f.db, &discord, &WorkerLimits::default())
        .await
        .unwrap();
    assert_eq!(f.status(&expired).await.state, "expired");
    assert!(requests.lock().is_empty());
    assert!(db::list_bans(&f.db, 10, 10).await.unwrap().is_empty());
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn action_execute_span_records_ids_and_kind_without_leaking_reason() {
    use parking_lot::Mutex;
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use tracing::instrument::WithSubscriber as _;

    #[derive(Default)]
    struct FieldRecorder(BTreeMap<String, String>);
    impl tracing::field::Visit for FieldRecorder {
        fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
            self.0.insert(field.name().to_owned(), value.to_owned());
        }
        fn record_i64(&mut self, field: &tracing::field::Field, value: i64) {
            self.0.insert(field.name().to_owned(), value.to_string());
        }
        fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
            self.0.insert(field.name().to_owned(), value.to_string());
        }
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            self.0.insert(field.name().to_owned(), format!("{value:?}"));
        }
    }

    type CapturedSpans = Arc<Mutex<Vec<(String, BTreeMap<String, String>)>>>;

    #[derive(Clone, Default)]
    struct SpanCollector(CapturedSpans);
    impl tracing::Subscriber for SpanCollector {
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, attrs: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            let mut rec = FieldRecorder::default();
            attrs.record(&mut rec);
            let mut spans = self.0.lock();
            spans.push((attrs.metadata().name().to_owned(), rec.0));
            tracing::span::Id::from_u64(spans.len() as u64)
        }
        fn record(&self, span: &tracing::span::Id, values: &tracing::span::Record<'_>) {
            let mut rec = FieldRecorder::default();
            values.record(&mut rec);
            let mut spans = self.0.lock();
            if let Some((_, fields)) = spans.get_mut((span.into_u64() - 1) as usize) {
                fields.extend(rec.0);
            }
        }
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn event(&self, _: &tracing::Event<'_>) {}
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
    }

    struct OkBanDiscord;
    #[serenity::async_trait]
    impl DiscordActions for OkBanDiscord {
        async fn membership_matches(&self, _: &BotAction) -> Result<bool> {
            Ok(true)
        }
        async fn authorized(&self, _: &BotAction) -> Result<bool> {
            Ok(true)
        }
        async fn valid_log_channel(&self, _: i64, _: i64) -> Result<bool> {
            Ok(true)
        }
        async fn unban(&self, _: i64, _: i64, _: &str) -> Outcome {
            Outcome::succeeded("unbanned")
        }
        async fn ban(&self, _: i64, _: i64, _: u8, _: &str) -> Outcome {
            Outcome::succeeded("banned")
        }
    }

    let f = Fixture::new();
    let reason_canary = "private-moderation-reason-canary-xyz";
    let job = f
        .enqueue(
            10,
            "span-test-ban",
            Action::Ban {
                user_id: 999,
                reason: reason_canary.to_owned(),
                delete_message_days: 0,
                duration_minutes: None,
            },
        )
        .await;
    let claim = db::claim_bot_action(&f.db, now()).await.unwrap().unwrap();
    let collector = SpanCollector::default();
    let dispatch = tracing::Dispatch::new(collector.clone());

    execute(&f.db, &OkBanDiscord, &claim, &WorkerLimits::default())
        .with_subscriber(dispatch)
        .await
        .unwrap();

    let spans = collector.0.lock();
    let (_, fields) = spans
        .iter()
        .find(|(name, _)| name == "bot.action.execute")
        .expect("expected bot.action.execute span");
    assert_eq!(
        fields.get("action_id").map(String::as_str),
        Some(job.id.as_str())
    );
    assert_eq!(fields.get("guild_id").map(String::as_str), Some("10"));
    assert_eq!(fields.get("kind").map(String::as_str), Some("ban"));
    assert!(
        fields.values().all(|v| !v.contains(reason_canary)),
        "bot.action.execute span leaked moderation reason: {fields:?}"
    );
}
