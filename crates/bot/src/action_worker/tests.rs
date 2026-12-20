use super::*;
use crate::bot_actions::{Limits, MemberSyncOperation};
use crate::db::guild_data::{
    AccessLevel, AccessRole, CaseAction, CaseId, CaseLimits, CaseOutcome, CaseSource,
    MemberBanSnapshot, MemberVerification, MemberVerifyKind,
};
use crate::db::{SqlExecutor, params};
use crate::logging::CoreTemplate;
use parking_lot::Mutex;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

thread_local! {
    /// Expiry selections made by `expire_bans` on this test thread.
    pub(super) static EXPIRY_SELECTIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

type BanRowState = (Option<String>, bool, Option<i64>, Option<i64>);

struct Fixture {
    db: Db,
    path: std::path::PathBuf,
    request_time: i64,
}

impl Fixture {
    fn open(core: Option<&CoreTemplate>) -> Self {
        let path = std::env::temp_dir().join(format!(
            "jmodguard_actions_{:032x}.db",
            rand::random::<u128>()
        ));
        if let Some(core) = core {
            core.copy_to(&path);
        }
        Self {
            db: Db::open(&path, 2).unwrap(),
            path,
            request_time: now(),
        }
    }

    fn new() -> Self {
        Self::open(None)
    }

    fn from_core(core: &CoreTemplate) -> Self {
        Self::open(Some(core))
    }

    fn probed(core: Option<&CoreTemplate>) -> (Self, Arc<db::StartupProbe>) {
        let probe = Arc::new(db::StartupProbe::default());
        let f = {
            let _probe = db::enter_startup_probe(Some(probe.clone()));
            Self::open(core)
        };
        (f, probe)
    }

    fn app(&self) -> Arc<crate::state::BotState> {
        let app = crate::state::BotState::new(Default::default(), self.db.clone()).unwrap();
        app.activation.mark_lock_held(true);
        app
    }

    fn open_tenant(&self) -> crate::tenant::TenantRuntime {
        crate::tenant::TenantRuntime::open(
            &self.db,
            &crate::config::DbConfig {
                path: self.path.clone(),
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
        insert_write_fence(&self.db, guild).await;
    }

    fn request_key(&self, label: &str) -> String {
        format!("{}_{}", self.request_time, label)
    }

    async fn enqueue(&self, guild: i64, request: &str, action: Action) -> BotAction {
        let joined_at_ns = db::guild_enrollment(&self.db, guild)
            .await
            .unwrap()
            .map_or(1, |e| e.joined_at_ns);
        db::enroll_test_dashboard_guild(&self.db, guild, joined_at_ns)
            .await
            .unwrap();
        self.enqueue_at(guild, &self.request_key(request), action, now())
            .await
    }

    async fn enqueue_at(&self, guild: i64, key: &str, action: Action, at: i64) -> BotAction {
        db::enqueue_bot_action(&self.db, guild, 42, key, action, at, Limits::default())
            .await
            .unwrap()
    }

    async fn claim(&self) -> BotAction {
        db::claim_bot_action(&self.db, now())
            .await
            .unwrap()
            .unwrap()
    }

    async fn claim_at(&self, at: i64) -> Option<BotAction> {
        db::claim_bot_action(&self.db, at).await.unwrap()
    }

    async fn drain(&self, discord: &impl DiscordActions) {
        drain(&self.db, discord, &WorkerLimits::default())
            .await
            .unwrap();
    }

    async fn drain_tenant(
        &self,
        tenant: &crate::tenant::TenantRuntime,
        discord: &impl DiscordActions,
    ) {
        drain_with_tenant(&self.db, tenant, discord, &WorkerLimits::default())
            .await
            .unwrap();
    }

    async fn drain_state(&self, app: &crate::state::BotState, discord: &impl DiscordActions) {
        drain_with_state(app, discord, &WorkerLimits::default())
            .await
            .unwrap();
    }

    async fn execute(&self, discord: &impl DiscordActions, claim: &BotAction) {
        execute(&self.db, discord, claim, &WorkerLimits::default())
            .await
            .unwrap();
    }

    async fn expire(
        &self,
        app: Option<&crate::state::BotState>,
        discord: &impl DiscordActions,
        at: i64,
    ) {
        expire_bans(&self.db, app, discord, at, &WorkerLimits::default())
            .await
            .unwrap();
    }

    async fn enrollment(&self, guild: i64) -> db::GuildEnrollment {
        db::guild_enrollment(&self.db, guild)
            .await
            .unwrap()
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

    async fn assert_status(&self, job: &BotAction, state: &str, outcome: Option<&str>, ctx: &str) {
        let status = self.status(job).await;
        assert_eq!(
            (status.state.as_str(), status.outcome.as_deref()),
            (state, outcome),
            "{ctx}"
        );
    }

    async fn assert_persisted(
        &self,
        job: &BotAction,
        state: &str,
        outcome: Option<&str>,
        ctx: &str,
    ) {
        let (actual_state, actual_outcome) = self.persisted_status(job).await;
        assert_eq!(
            (actual_state.as_str(), actual_outcome.as_deref()),
            (state, outcome),
            "{ctx}"
        );
    }

    async fn bans(&self, guild: i64) -> Vec<db::BanRow> {
        db::list_bans(&self.db, guild, 10).await.unwrap()
    }

    async fn log_channels(&self, guild: i64) -> Vec<(String, i64)> {
        db::list_log_channels(&self.db, guild).await.unwrap()
    }

    async fn membership_active(&self, guild: i64) -> bool {
        db::guild_membership_observation(&self.db, guild)
            .await
            .unwrap()
            .unwrap()
            .1
    }

    async fn exec_batch(&self, sql: &'static str) {
        self.db
            .with_conn(move |conn| conn.execute_batch_bounded(sql, 65_536))
            .await
            .unwrap();
    }

    async fn insert_ban(&self, guild: i64, user: i64) {
        self.db
            .with_conn(move |conn| {
                conn.execute_bounded(
                    "INSERT INTO bans(guild_id,user_id,created_at) VALUES(?1,?2,'now')",
                    params![guild, user],
                    65_536,
                )?;
                Ok(())
            })
            .await
            .unwrap();
    }

    async fn count_events(&self, guild: i64, event_type: &'static str) -> i64 {
        self.db
            .with_conn(move |conn| {
                conn.query_row(
                    "SELECT count(*) FROM events WHERE guild_id=?1 AND event_type=?2",
                    params![guild, event_type],
                    |row| Ok(row.get::<i64>(0)?),
                )
            })
            .await
            .unwrap()
    }

    async fn ban_expiry(&self, id: i64) -> (Option<i64>, Option<String>) {
        self.db
            .with_conn(move |conn| {
                conn.query_row(
                    "SELECT expires_at, expiry_enrollment_id FROM bans WHERE id=?1",
                    params![id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
            })
            .await
            .unwrap()
    }

    async fn ban_rows(&self) -> Vec<BanRowState> {
        self.db
            .with_conn(|conn| {
                let mut stmt = conn.prepare(
                    "SELECT operation_id, active, moderator_id, expires_at FROM bans
                     WHERE guild_id=10 AND user_id=99 ORDER BY id",
                )?;
                let mapped = stmt.query_map(params![], |row| {
                    Ok((
                        row.get(0)?,
                        row.get::<i64>(1)? != 0,
                        row.get(2)?,
                        row.get(3)?,
                    ))
                })?;
                mapped.collect::<std::result::Result<Vec<_>, _>>()
            })
            .await
            .unwrap()
    }

    async fn next_expiry(&self, at: i64) -> Option<db::ExpiredBan> {
        db::next_expired_ban(&self.db, at, Vec::new(), Vec::new(), Vec::new())
            .await
            .unwrap()
    }

    async fn seed_timed_ban(&self, guild: i64, user: i64, expires_at: i64) -> db::GuildEnrollment {
        let enrollment = db::enroll_guild(&self.db, guild, 1).await.unwrap().unwrap();
        db::record_ban(&self.db, guild, user, None, "temporary")
            .await
            .unwrap();
        arm_expiry(&self.db, enrollment.clone(), user, expires_at)
            .await
            .unwrap();
        enrollment
    }

    async fn seed_timed_bans_on(
        &self,
        app: &crate::state::BotState,
        guild: i64,
        users: &[i64],
        expires_at: i64,
    ) -> db::GuildEnrollment {
        let enrollment = db::enroll_guild(&self.db, guild, 1).await.unwrap().unwrap();
        app.tenant.activate(enrollment.clone()).await.unwrap();
        for &user in users {
            db::record_ban(&self.db, guild, user, None, "temporary")
                .await
                .unwrap();
            arm_expiry(&self.db, enrollment.clone(), user, expires_at)
                .await
                .unwrap();
        }
        enrollment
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

async fn insert_write_fence(db: &Db, guild: i64) {
    let destination = db::guild_stores::StoreId::new();
    db::guild_stores::register_store(
        db,
        destination.clone(),
        db::guild_stores::StorePolicy::Dedicated { guild_id: guild },
    )
    .await
    .unwrap();
    db.with_conn(move |conn| {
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

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn unban(user_id: i64) -> Action {
    Action::Unban {
        user_id,
        reason: "test reason".into(),
    }
}

fn ban(user_id: i64, duration_minutes: Option<u32>) -> Action {
    Action::Ban {
        user_id,
        reason: "raid account".into(),
        delete_message_days: 1,
        duration_minutes,
    }
}

fn log_channel(channel_id: Option<i64>) -> Action {
    Action::SetLogChannel {
        event: "message_edit".into(),
        channel_id,
    }
}

fn fixture_partial_guild() -> PartialGuild {
    serde_json::from_value(serde_json::json!({
        "id":"10", "name":"fixture", "owner_id":"11", "verification_level":0,
        "default_message_notifications":0, "explicit_content_filter":0, "roles":[],
        "emojis":[], "features":[], "mfa_level":0, "system_channel_flags":0,
        "premium_tier":0, "preferred_locale":"en-US", "nsfw_level":0,
        "stickers":[], "premium_progress_bar_enabled":false
    }))
    .unwrap()
}

async fn single_case(
    tenant: &crate::tenant::TenantRuntime,
    enrollment: db::GuildEnrollment,
    ctx: &str,
) -> crate::db::guild_data::CaseData {
    let (store, scope) = tenant.live(enrollment).await.unwrap();
    let limits = crate::tenant::case_limits();
    let ids = store
        .case_ids(scope.clone(), None, 10, limits)
        .await
        .unwrap();
    assert_eq!(ids.len(), 1, "{ctx}");
    store
        .case(scope, ids[0].clone(), limits)
        .await
        .unwrap()
        .unwrap()
}

async fn case_for_app(
    tenant: &crate::tenant::TenantRuntime,
    enrollment: db::GuildEnrollment,
    op_id: &str,
) -> crate::db::guild_data::CaseSourceMatch {
    let (store, scope) = tenant.live(enrollment).await.unwrap();
    store
        .case_for_source(
            scope,
            CaseSource::Application {
                operation_id: CaseId::try_from(op_id.to_owned()).unwrap(),
            },
        )
        .await
        .unwrap()
        .unwrap()
}

enum MockHook {
    FenceOnChannel(Db),
    FenceOnUnban(Db),
    FenceOnMembershipJoin(Db),
    RetireOnAuth(Db),
    SupersedeOnDispatch(Db),
}

struct MockDiscord {
    bot_id: Option<i64>,
    authorized: bool,
    membership_matches: bool,
    forbid_membership_matches: bool,
    forbid_unban: bool,
    membership_joined_at_ns: Option<i64>,
    valid_channel: bool,
    outcome: Outcome,
    ban_outcome: Outcome,
    ban_refusal: Result<Option<&'static str>, ()>,
    leave_outcome: Outcome,
    calls: AtomicUsize,
    unbans: Mutex<Vec<(i64, i64, String)>>,
    bans: Mutex<Vec<(i64, i64, u8, String)>>,
    leaves: Mutex<Vec<i64>>,
    checks: AtomicUsize,
    channel_checks: AtomicUsize,
    pending_authorization: bool,
    pending_unban: Option<Arc<tokio::sync::Notify>>,
    check_error: Option<&'static str>,
    live_joined_at_ns: Option<i64>,
    actor_roles: Vec<i64>,
    hook: Option<MockHook>,
    ban_race: Option<(Db, BotAction, Vec<BanRace>)>,
    pending_deliveries: Mutex<Vec<LateDelivery>>,
}

impl MockDiscord {
    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
    fn checks(&self) -> usize {
        self.checks.load(Ordering::SeqCst)
    }
    fn channel_checks(&self) -> usize {
        self.channel_checks.load(Ordering::SeqCst)
    }
}

impl Default for MockDiscord {
    fn default() -> Self {
        Self {
            bot_id: None,
            authorized: true,
            membership_matches: true,
            forbid_membership_matches: false,
            forbid_unban: false,
            membership_joined_at_ns: None,
            valid_channel: true,
            outcome: Outcome::succeeded("unbanned"),
            ban_outcome: Outcome::succeeded("banned"),
            ban_refusal: Ok(None),
            leave_outcome: Outcome::succeeded("left_guild"),
            calls: AtomicUsize::new(0),
            unbans: Mutex::new(Vec::new()),
            bans: Mutex::new(Vec::new()),
            leaves: Mutex::new(Vec::new()),
            checks: AtomicUsize::new(0),
            channel_checks: AtomicUsize::new(0),
            pending_authorization: false,
            pending_unban: None,
            check_error: None,
            live_joined_at_ns: Some(1),
            actor_roles: Vec::new(),
            hook: None,
            ban_race: None,
            pending_deliveries: Mutex::new(Vec::new()),
        }
    }
}

#[serenity::async_trait]
impl DiscordActions for MockDiscord {
    fn bot_user_id(&self) -> Option<i64> {
        self.bot_id
    }
    async fn membership_matches(&self, _: &BotAction) -> Result<bool> {
        assert!(
            !self.forbid_membership_matches,
            "live timestamp path must be used"
        );
        anyhow::ensure!(
            self.check_error != Some("membership"),
            "membership unavailable"
        );
        Ok(self.membership_matches)
    }
    async fn membership_joined_at_ns(&self, job: &BotAction) -> Result<Option<i64>> {
        if let Some(MockHook::FenceOnMembershipJoin(db)) = &self.hook {
            insert_write_fence(db, job.guild_id).await;
        }
        Ok(self.membership_joined_at_ns)
    }
    async fn guild_joined_at_ns(&self, _: i64) -> Result<Option<i64>> {
        anyhow::ensure!(
            self.check_error != Some("membership"),
            "membership unavailable"
        );
        Ok(self.live_joined_at_ns)
    }
    async fn authorized(&self, job: &BotAction) -> Result<bool> {
        self.checks.fetch_add(1, Ordering::SeqCst);
        if self.pending_authorization {
            return std::future::pending().await;
        }
        if let Some(MockHook::RetireOnAuth(db)) = &self.hook {
            db::retire_guild_enrollment(db, job.guild_id, job.joined_at_ns.unwrap()).await?;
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
    async fn valid_log_channel(&self, guild: i64, _: i64) -> Result<bool> {
        self.channel_checks.fetch_add(1, Ordering::SeqCst);
        assert!(self.pending_unban.is_none(), "not a log change");
        match &self.hook {
            Some(MockHook::FenceOnChannel(db)) => insert_write_fence(db, guild).await,
            Some(MockHook::SupersedeOnDispatch(db)) => {
                db::upsert_log_channel(db, guild, "message_edit", 456).await?;
            }
            _ => {}
        }
        anyhow::ensure!(self.check_error != Some("channel"), "channel unavailable");
        Ok(self.valid_channel)
    }
    async fn unban(&self, guild: i64, user: i64, reason: &str) -> Outcome {
        assert!(!self.forbid_unban, "unexpected unban");
        self.unbans.lock().push((guild, user, reason.to_owned()));
        self.calls.fetch_add(1, Ordering::SeqCst);
        match &self.hook {
            Some(MockHook::FenceOnUnban(db)) => insert_write_fence(db, guild).await,
            Some(MockHook::SupersedeOnDispatch(db)) => {
                db::retire_guild_enrollment(db, guild, 1).await.unwrap();
                db::enroll_guild(db, guild, 2).await.unwrap();
            }
            _ => {}
        }
        if let Some(entered) = &self.pending_unban {
            entered.notify_one();
            return std::future::pending().await;
        }
        self.outcome
    }
    async fn ban_refusal(&self, _: &BotAction, _: i64) -> Result<Option<&'static str>> {
        self.ban_refusal
            .map_err(|()| anyhow::anyhow!("Discord unavailable"))
    }
    async fn ban(&self, guild: i64, user: i64, days: u8, reason: &str) -> Outcome {
        self.bans
            .lock()
            .push((guild, user, days, reason.to_owned()));
        if let Some((db, job, race)) = &self.ban_race {
            for (n, write) in race.iter().enumerate() {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                if let Some(saved) = write.run(db, job, n).await {
                    self.pending_deliveries.lock().push(saved);
                }
            }
        }
        self.ban_outcome
    }
    async fn leave_guild(&self, guild: i64) -> Outcome {
        self.leaves.lock().push(guild);
        self.leave_outcome
    }
}

#[tokio::test]
async fn move_fence_blocks_pre_dispatch_repair_and_racing_completions() {
    let core = CoreTemplate::new();

    // 1. Pre-dispatch fence reports guild_move_fenced with no dispatch.
    let f = Fixture::from_core(&core);
    let job = f.enqueue(10, "fenced_unban", unban(99)).await;
    let claim = f.claim().await;
    f.fence_guild(10).await;
    let discord = MockDiscord::default();
    f.execute(&discord, &claim).await;
    assert_eq!(discord.calls(), 0);
    f.assert_persisted(&job, "failed", Some("guild_move_fenced"), "pre-dispatch")
        .await;

    // 2. Fence racing channel validation blocks local write transaction.
    let f = Fixture::from_core(&core);
    let job = f.enqueue(10, "fenced_log", log_channel(Some(123))).await;
    let claim = f.claim().await;
    let discord = MockDiscord {
        hook: Some(MockHook::FenceOnChannel(f.db.clone())),
        ..Default::default()
    };
    f.execute(&discord, &claim).await;
    assert_eq!(discord.calls(), 0);
    f.assert_persisted(&job, "failed", Some("guild_move_fenced"), "local-race")
        .await;
    assert!(f.log_channels(10).await.is_empty());

    // 3. Fence racing unban preserves receipt but blocks local mirror writes.
    let f = Fixture::from_core(&core);
    f.insert_ban(10, 99).await;
    let job = f.enqueue(10, "fenced_unban_completion", unban(99)).await;
    let claim = f.claim().await;
    let discord = MockDiscord {
        hook: Some(MockHook::FenceOnUnban(f.db.clone())),
        ..Default::default()
    };
    f.execute(&discord, &claim).await;
    assert_eq!(discord.channel_checks(), 0);
    f.assert_persisted(&job, "succeeded", Some("unbanned"), "unban-race")
        .await;
    assert!(f.bans(10).await[0].active);
    assert_eq!(f.count_events(10, "member_unban").await, 0);

    // 4. Fence racing membership repair finishes claim without auth or dispatch.
    let f = Fixture::from_core(&core);
    let job = f.enqueue(10, "fenced_repair", log_channel(Some(123))).await;
    let app = f.app();
    app.tenant.activate(f.enrollment(10).await).await.unwrap();
    let discord = MockDiscord {
        membership_matches: false,
        membership_joined_at_ns: Some(1_000_000_001),
        hook: Some(MockHook::FenceOnMembershipJoin(f.db.clone())),
        ..Default::default()
    };
    f.drain_state(&app, &discord).await;
    assert_eq!(
        (discord.checks(), discord.channel_checks(), discord.calls()),
        (0, 0, 0)
    );
    f.assert_persisted(&job, "failed", Some("guild_move_fenced"), "repair-race")
        .await;
    assert_eq!(f.enrollment(10).await.joined_at_ns, 1);
    assert!(f.log_channels(10).await.is_empty());
}

#[tokio::test]
async fn copied_claim_can_dispatch_only_once_and_audit_is_atomic() {
    let f = Fixture::new();
    f.insert_ban(10, 99).await;
    f.insert_ban(20, 99).await;
    let initial_version = db::get_config_version(&f.db).await.unwrap();
    let job = f.enqueue(10, "unban", unban(99)).await;
    let (a, b) = tokio::join!(f.claim_at(now()), f.claim_at(now()));
    let claims: Vec<_> = [a, b].into_iter().flatten().collect();
    assert_eq!(claims.len(), 1);
    let mock = MockDiscord::default();
    let limits = WorkerLimits::default();
    let (a, b) = tokio::join!(
        execute(&f.db, &mock, &claims[0], &limits),
        execute(&f.db, &mock, &claims[0], &limits)
    );
    a.unwrap();
    b.unwrap();
    assert_eq!(mock.calls(), 1);
    assert_eq!(f.status(&job).await.state, "succeeded");
    assert!(
        !db::finish_bot_action(&f.db, &claims[0], "succeeded", "unbanned")
            .await
            .unwrap()
    );
    assert!(!f.bans(10).await[0].active);
    assert!(f.bans(20).await[0].active);
    let retain = i64::from(Limits::default().history_retention_secs) + 1;
    assert_eq!(
        db::prune_bot_action_history(&f.db, now() + retain, Limits::default())
            .await
            .unwrap(),
        1
    );
    assert!(db::bot_action(&f.db, 10, &job.id).await.unwrap().is_none());
    assert!(!f.bans(10).await[0].active);
    assert_eq!(f.count_events(10, "member_unban").await, 1);
    assert_eq!(
        initial_version,
        db::get_config_version(&f.db).await.unwrap()
    );
}

#[tokio::test]
async fn idle_queue_poll_opens_no_transaction_and_next_poll_dispatches() {
    let (f, probe) = Fixture::probed(None);
    let discord = MockDiscord::default();
    let transactions = probe.transactions();
    f.drain(&discord).await;
    assert_eq!(probe.transactions(), transactions);
    assert_eq!(discord.calls(), 0);

    let job = f.enqueue(10, "between-polls", unban(99)).await;
    f.drain(&discord).await;
    assert_eq!(discord.calls(), 1);
    assert_eq!(f.status(&job).await.state, "succeeded");
}

#[tokio::test]
async fn production_drain_records_one_stable_truthful_case_for_a_queued_unban() {
    let core = CoreTemplate::new();
    for (label, outcome, expected) in [
        (
            "succeeded",
            Outcome::succeeded("unbanned"),
            CaseOutcome::Succeeded,
        ),
        (
            "failed",
            Outcome::failed("discord_rejected"),
            CaseOutcome::Failed,
        ),
        (
            "uncertain",
            Outcome::uncertain("discord_outcome_unknown"),
            CaseOutcome::Uncertain,
        ),
    ] {
        let f = Fixture::from_core(&core);
        let job = f.enqueue(10, label, unban(99)).await;
        let enrollment = f.enrollment(10).await;
        let tenant = f.open_tenant();
        tenant.activate(enrollment.clone()).await.unwrap().unwrap();
        let discord = MockDiscord {
            outcome,
            ..Default::default()
        };
        f.drain_tenant(&tenant, &discord).await;
        let case = single_case(&tenant, enrollment, label).await;
        assert_eq!(
            case.source,
            CaseSource::Application {
                operation_id: CaseId::try_from(job.id).unwrap(),
            },
            "{label}"
        );
        assert_eq!(case.action, CaseAction::Unban, "{label}");
        assert_eq!(case.outcome, expected, "{label}");
        assert_eq!(case.actor_id, Some(42), "{label}");
        assert_eq!(case.reason.as_deref(), Some("test reason"), "{label}");
    }
}

async fn seed_completed_member_sync(
    f: &Fixture,
    completed_at: i64,
) -> (
    Arc<crate::state::BotState>,
    db::GuildEnrollment,
    libsql::Database,
) {
    let enrollment = db::enroll_guild(&f.db, 10, 1).await.unwrap().unwrap();
    let app = f.app();
    app.tenant
        .activate(enrollment.clone())
        .await
        .unwrap()
        .unwrap();
    let (store, scope) = app.tenant.live(enrollment.clone()).await.unwrap();
    let initial = store
        .initialize_member_directory(scope, 42, completed_at - 1_000)
        .await
        .unwrap();
    assert_eq!(initial.run_kind.as_deref(), Some("initial"));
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
    (app, enrollment, guild_db)
}

#[tokio::test]
async fn completed_member_sync_actions_keep_seed_and_requeue_stalled_audit() {
    let core = CoreTemplate::new();
    let completed_at = 2_000;

    // 1. Retry, resume, and pause on a completed initial sync keep the seed checkpoint.
    let f = Fixture::from_core(&core);
    let (app, enrollment, guild_db) = seed_completed_member_sync(&f, completed_at).await;
    let (store, scope) = app.tenant.live(enrollment).await.unwrap();
    let conn = guild_db.connect().unwrap();
    let checkpoint = async || -> (i64, String, Option<String>, i64, String, String) {
        let mut rows = conn
            .query(
                "SELECT seed.initial_completed_at_ms,sync.run_id,sync.cursor,sync.generation,sync.phase,sync.status
                 FROM guild_member_seed seed JOIN guild_member_sync sync
                 ON sync.guild_id=seed.guild_id AND sync.enrollment_id=seed.enrollment_id WHERE seed.guild_id=10",
                (),
            )
            .await
            .unwrap();
        let r = rows.next().await.unwrap().unwrap();
        (
            r.get(0).unwrap(),
            r.get(1).unwrap(),
            r.get(2).unwrap(),
            r.get(3).unwrap(),
            r.get(4).unwrap(),
            r.get(5).unwrap(),
        )
    };
    let before = checkpoint().await;
    assert_eq!(
        (before.4.as_str(), before.5.as_str()),
        ("complete", "complete")
    );
    let discord = MockDiscord {
        bot_id: Some(42),
        ..Default::default()
    };
    for (label, operation) in [
        ("completed_retry", MemberSyncOperation::Retry),
        ("completed_resume", MemberSyncOperation::Resume),
        ("completed_pause", MemberSyncOperation::Pause),
    ] {
        let job = f.enqueue(10, label, Action::MemberSync { operation }).await;
        f.drain_state(&app, &discord).await;
        f.assert_persisted(
            &job,
            "succeeded",
            Some("member_sync_already_completed"),
            label,
        )
        .await;
        assert_eq!(checkpoint().await, before, "{label} changed the seed");
        let status = store
            .member_sync_status(scope.clone(), 42, completed_at + 1_000)
            .await
            .unwrap();
        assert_eq!(status.initial_completed_at, Some(completed_at), "{label}");
        assert_eq!(status.run_kind.as_deref(), Some("initial"), "{label}");
    }
    assert_eq!((discord.calls(), discord.checks()), (0, 3));

    // 2. Retry on a completed sync with stalled audit recovery requeues the audit pass.
    let f = Fixture::from_core(&core);
    let (app, enrollment, guild_db) = seed_completed_member_sync(&f, completed_at).await;
    let (store, scope) = app.tenant.live(enrollment.clone()).await.unwrap();
    guild_db
        .connect()
        .unwrap()
        .execute(
            "INSERT INTO guild_member_audit_recovery(guild_id,enrollment_id,bot_id,run_id,started_at_ms,status,status_reason,generation,processed)
             VALUES(10,?1,42,'audit-run',?2,'needs_attention','pagination_stalled',0,0)
             ON CONFLICT(guild_id) DO UPDATE SET status='needs_attention',status_reason='pagination_stalled',lease_owner=NULL,lease_until_ms=NULL",
            libsql::params![enrollment.id.as_str(), completed_at],
        )
        .await
        .unwrap();
    drop(guild_db);
    let job = f
        .enqueue(
            10,
            "retry-audit-stall",
            Action::MemberSync {
                operation: MemberSyncOperation::Retry,
            },
        )
        .await;
    f.drain_state(
        &app,
        &MockDiscord {
            bot_id: Some(42),
            ..Default::default()
        },
    )
    .await;
    f.assert_persisted(
        &job,
        "succeeded",
        Some("member_sync_updated"),
        "audit-retry",
    )
    .await;
    let status = store
        .member_sync_status(scope, 42, completed_at + 1_000)
        .await
        .unwrap();
    assert_eq!(status.audit_recovery_status.as_deref(), Some("queued"));
}

#[tokio::test]
async fn pre_dispatch_denials_and_check_errors_never_dispatch() {
    let core = CoreTemplate::new();
    let run = async |label: &str,
                     action: Action,
                     mock: MockDiscord,
                     expected: &str,
                     zero_checks: bool| {
        let f = Fixture::from_core(&core);
        let job = f.enqueue(10, label, action).await;
        f.drain(&mock).await;
        assert_eq!(mock.calls(), 0, "{label}");
        if zero_checks {
            assert_eq!(mock.checks(), 0, "{label}");
        }
        f.assert_status(&job, "failed", Some(expected), label).await;
        assert!(f.log_channels(10).await.is_empty(), "{label}");
    };
    run(
        "revoked",
        unban(99),
        MockDiscord {
            authorized: false,
            ..Default::default()
        },
        "permission_revoked",
        false,
    )
    .await;
    run(
        "membership",
        unban(99),
        MockDiscord {
            membership_matches: false,
            ..Default::default()
        },
        "bot_membership_changed",
        true,
    )
    .await;
    for (phase, expected, zero_checks) in [
        ("membership", "bot_membership_check_unavailable", true),
        ("permission", "permission_check_unavailable", false),
        ("channel", "channel_check_unavailable", false),
    ] {
        run(
            phase,
            log_channel(Some(123)),
            MockDiscord {
                check_error: Some(phase),
                ..Default::default()
            },
            expected,
            zero_checks,
        )
        .await;
    }
}

#[tokio::test]
async fn settings_access_role_may_change_log_channels_only() {
    let f = Fixture::new();
    db::enroll_guild(&f.db, 10, 1).await.unwrap();
    let enrollment = f.enrollment(10).await;
    let tenant = f.open_tenant();
    tenant.activate(enrollment.clone()).await.unwrap().unwrap();
    let map = async |level| {
        let (store, scope) = tenant.live(enrollment.clone()).await.unwrap();
        let rev = store.tenant_settings(scope.clone()).await.unwrap().revision;
        store
            .set_access_roles(scope, &rev, vec![AccessRole { role_id: 30, level }])
            .await
            .unwrap();
    };
    let moderator = || MockDiscord {
        authorized: false,
        actor_roles: vec![30],
        ..Default::default()
    };

    map(AccessLevel::Dashboard).await;
    let read_only = f.enqueue(10, "dashboard", log_channel(Some(456))).await;
    f.drain_tenant(&tenant, &moderator()).await;
    assert_eq!(
        f.status(&read_only).await.outcome.as_deref(),
        Some("permission_revoked")
    );

    map(AccessLevel::Settings).await;
    let settings = f.enqueue(10, "settings", log_channel(Some(456))).await;
    let unbanning = f.enqueue(10, "unban", unban(99)).await;
    let mock = moderator();
    f.drain_tenant(&tenant, &mock).await;
    assert_eq!(f.status(&settings).await.state, "succeeded");
    assert_eq!(f.log_channels(10).await, vec![("message_edit".into(), 456)]);
    assert_eq!(
        f.status(&unbanning).await.outcome.as_deref(),
        Some("permission_revoked")
    );
    assert_eq!(mock.calls(), 0);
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
    let old = f
        .enqueue_at(
            10,
            &format!("{}_old", now() - 1000),
            unban(100),
            now() - 1000,
        )
        .await;
    let claimed = f.enqueue(10, "claim", unban(101)).await;
    let claim = f.claim().await;
    assert_eq!(claim.id, claimed.id);
    assert!(db::cancel_bot_action(&f.db, 10, &claim.id).await.unwrap());
    let mock = MockDiscord::default();
    f.execute(&mock, &claim).await;
    assert_eq!((mock.calls(), mock.checks()), (0, 0));
    f.assert_persisted(
        &claimed,
        "cancelled",
        Some("cancelled_before_execution"),
        "claimed",
    )
    .await;
    assert!(f.claim_at(now() + 1000).await.is_none());
    assert_eq!(f.status(&old).await.state, "expired");
}

#[tokio::test]
async fn uncertain_and_failed_discord_results_do_not_change_ban_mirror() {
    let core = CoreTemplate::new();
    for outcome in [
        Outcome::uncertain("discord_outcome_unknown"),
        Outcome::failed("discord_rejected"),
    ] {
        let f = Fixture::from_core(&core);
        f.insert_ban(10, 99).await;
        let job = f.enqueue(10, "unban", unban(99)).await;
        let mock = MockDiscord {
            outcome,
            ..Default::default()
        };
        f.drain(&mock).await;
        f.drain(&mock).await;
        assert_eq!(mock.calls(), 1, "{}", outcome.state);
        assert_eq!(f.status(&job).await.state, outcome.state);
        assert!(f.bans(10).await[0].active);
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
    f.insert_ban(10, 99).await;
    f.exec_batch(
        "CREATE TRIGGER reject_action_audit BEFORE INSERT ON events BEGIN SELECT RAISE(ABORT,'injected receipt failure'); END",
    )
    .await;
    let job = f.enqueue(10, "unban", unban(99)).await;
    let mock = MockDiscord::default();
    f.drain(&mock).await;
    assert_eq!(f.status(&job).await.state, "running");
    assert!(f.bans(10).await[0].active);
    assert!(f.claim_at(now() + 1000).await.is_none());
    f.drain(&mock).await;
    assert_eq!(mock.calls(), 1);
    assert_eq!(f.status(&job).await.state, "uncertain");
}

#[tokio::test]
async fn log_channel_validation_and_revision_are_bot_owned() {
    let f = Fixture::new();
    let initial = db::get_config_version(&f.db).await.unwrap();
    let invalid = f.enqueue(10, "invalid", log_channel(Some(123))).await;
    f.drain(&MockDiscord {
        valid_channel: false,
        ..Default::default()
    })
    .await;
    assert_eq!(f.status(&invalid).await.state, "failed");
    assert!(f.log_channels(10).await.is_empty());
    assert_eq!(initial, db::get_config_version(&f.db).await.unwrap());

    let valid = f.enqueue(10, "valid", log_channel(Some(456))).await;
    f.drain(&MockDiscord::default()).await;
    assert_eq!(f.status(&valid).await.state, "succeeded");
    assert_eq!(f.log_channels(10).await, vec![("message_edit".into(), 456)]);
    assert_eq!(initial + 1, db::get_config_version(&f.db).await.unwrap());

    f.enqueue(10, "clear", log_channel(None)).await;
    f.drain(&MockDiscord::default()).await;
    assert!(f.log_channels(10).await.is_empty());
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
        let err = db::enqueue_bot_action(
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
            err.to_string(),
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
            let claim = f.claim().await;
            assert!(db::begin_bot_action(&f.db, &claim, now()).await.unwrap());
            assert!(
                db::finish_bot_action(&f.db, &claim, "succeeded", "log_channel_set")
                    .await
                    .unwrap()
            );
        } else {
            f.drain(&MockDiscord::default()).await;
        }
        f.assert_persisted(
            &job,
            "failed",
            Some("system_log_requires_approval"),
            "legacy",
        )
        .await;
        assert!(
            db::approved_system_log_destination(&f.db, guild)
                .await
                .unwrap()
                .is_none()
        );
        assert!(f.log_channels(guild).await.is_empty());
    }
}

#[tokio::test]
async fn direct_config_write_supersedes_in_flight_log_action() {
    let f = Fixture::new();
    f.enqueue(10, "queued", log_channel(Some(123))).await;
    let claim = f.claim().await;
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
    assert_eq!(f.log_channels(10).await, vec![("message_edit".into(), 456)]);

    f.enqueue(10, "clear", log_channel(Some(789))).await;
    db::delete_log_channel(&f.db, 10, "message_edit")
        .await
        .unwrap();
    f.drain(&MockDiscord::default()).await;
    assert!(f.log_channels(10).await.is_empty());
}

#[tokio::test(start_paused = true)]
async fn timeout_before_or_after_unban_dispatch_never_resends() {
    let f = Fixture::new();
    let limits = WorkerLimits {
        request_timeout_secs: 1,
        ..Default::default()
    };
    let cases = [
        (
            MockDiscord {
                pending_authorization: true,
                ..Default::default()
            },
            99,
            "failed",
            "validation_timed_out",
            0,
        ),
        (
            MockDiscord {
                pending_unban: Some(Default::default()),
                ..Default::default()
            },
            100,
            "uncertain",
            "request_timed_out",
            1,
        ),
    ];
    for (mock, user, state, code, calls) in cases {
        let job = f.enqueue(10, code, unban(user)).await;
        let start = tokio::time::Instant::now();
        drain(&f.db, &mock, &limits).await.unwrap();
        assert_eq!(start.elapsed().as_secs(), 1, "{code}");
        f.assert_persisted(&job, state, Some(code), code).await;
        drain(&f.db, &mock, &limits).await.unwrap();
        assert_eq!((mock.checks(), mock.calls()), (1, calls), "{code}");
    }
}

#[tokio::test]
async fn membership_skew_rejoin_repair_and_departure_during_auth() {
    let core = CoreTemplate::new();

    // 1. Sub-second timestamp precision skew keeps current membership valid.
    let f = Fixture::from_core(&core);
    db::enroll_guild(&f.db, 10, 1_591_971_316_123_000_000)
        .await
        .unwrap();
    let job = f
        .enqueue(10, "timestamp_precision", log_channel(Some(123)))
        .await;
    let discord = MockDiscord {
        forbid_membership_matches: true,
        membership_joined_at_ns: Some(1_591_971_316_000_000_000),
        ..Default::default()
    };
    f.drain(&discord).await;
    assert_eq!(discord.calls(), 0);
    f.assert_persisted(&job, "succeeded", Some("log_channel_set"), "precision-skew")
        .await;
    assert_eq!(f.log_channels(10).await, vec![("message_edit".into(), 123)]);

    // 2. Later same-second join repairs missed rejoin before consuming claim.
    let f = Fixture::from_core(&core);
    let job = f
        .enqueue(10, "repair_membership", log_channel(Some(123)))
        .await;
    let app = f.app();
    app.tenant.activate(f.enrollment(10).await).await.unwrap();
    let discord = MockDiscord {
        membership_matches: false,
        membership_joined_at_ns: Some(2),
        ..Default::default()
    };
    f.drain_state(&app, &discord).await;
    let current = f.enrollment(10).await;
    assert_eq!(current.joined_at_ns, 2);
    assert_ne!(current.id.as_str(), job.enrollment_id.as_deref().unwrap());
    assert_eq!(
        (discord.checks(), discord.channel_checks(), discord.calls()),
        (0, 0, 0)
    );
    f.assert_persisted(&job, "cancelled", Some("enrollment_ended"), "rejoin-repair")
        .await;
    assert!(f.log_channels(10).await.is_empty());

    // 3. Departure during authorization blocks dispatch and clears actions.
    let f = Fixture::from_core(&core);
    f.enqueue(10, "departure", unban(99)).await;
    let discord = MockDiscord {
        hook: Some(MockHook::RetireOnAuth(f.db.clone())),
        ..Default::default()
    };
    f.drain(&discord).await;
    assert_eq!((discord.calls(), discord.channel_checks()), (0, 0));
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
            Outcome::failed("discord_rejected"),
            "{status}/{code}"
        );
    }
    for status in [408, 500, 502, 503] {
        assert_eq!(
            classify_unban_response(status, 0),
            Outcome::uncertain("discord_outcome_unknown"),
            "{status}"
        );
    }
}

#[tokio::test]
async fn invalid_worker_limits_leave_pending_work_untouched_and_batches_are_bounded() {
    let f = Fixture::new();
    let job = f.enqueue(10, "first", unban(98)).await;
    f.enqueue(10, "second", unban(99)).await;
    let mock = MockDiscord::default();
    for (batch_size, request_timeout_secs) in [(0, 15), (4, 0), (65, 15), (4, 121)] {
        let limits = WorkerLimits {
            batch_size,
            request_timeout_secs,
        };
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
    assert_eq!(mock.calls(), 1);
    assert_eq!(
        db::recent_bot_actions(&f.db, 10)
            .await
            .unwrap()
            .iter()
            .filter(|j| j.state == "pending")
            .count(),
        1
    );
    f.drain(&mock).await;
    assert_eq!(mock.calls(), 2);
    f.drain(&mock).await;
    assert_eq!(mock.calls(), 2);
}

#[tokio::test]
async fn modified_claim_payload_cannot_reach_discord() {
    let f = Fixture::new();
    f.enqueue(10, "claim", unban(99)).await;
    let original = f.claim().await;
    let mut forged = original.clone();
    forged.action = unban(100);
    let mock = MockDiscord::default();
    f.execute(&mock, &forged).await;
    assert_eq!((mock.checks(), mock.calls()), (0, 0));
    assert_eq!(f.status(&original).await.state, "claimed");
    f.execute(&mock, &original).await;
    assert_eq!(mock.calls(), 1);
}

#[test]
fn rest_actor_permissions_use_current_roles_and_action_specific_authority() {
    use serenity::model::guild::{Member, Role};
    use serenity::model::id::RoleId;
    let mut guild = fixture_partial_guild();
    let mut member = Member::default();
    member.user.id = UserId::new(42);
    let mut role = Role::default();
    role.id = RoleId::new(20);
    member.roles = vec![role.id];
    let sync = Action::MemberSync {
        operation: MemberSyncOperation::Retry,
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
    let future = Some(serenity::model::Timestamp::from_unix_timestamp(now() + 3600).unwrap());
    member.communication_disabled_until = future;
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
    member.communication_disabled_until = future;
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
    let core = CoreTemplate::new();
    for action in [log_channel(Some(123)), log_channel(None), unban(99)] {
        let f = Fixture::from_core(&core);
        db::enroll_guild(&f.db, 10, 1).await.unwrap();
        let past = now() - 1000;
        f.enqueue_at(10, &format!("{past}_old"), action.clone(), past)
            .await;
        let claim = f.claim_at(past).await.unwrap();
        assert!(db::begin_bot_action(&f.db, &claim, past).await.unwrap());
        let version = db::get_config_version(&f.db).await.unwrap();
        assert!(
            db::finish_dispatched_bot_action(&f.db, &claim, "succeeded", "confirmed", None)
                .await
                .unwrap()
        );
        if matches!(action, Action::Unban { .. }) {
            f.assert_persisted(&claim, "succeeded", Some("confirmed"), "remote")
                .await;
        } else {
            f.assert_persisted(&claim, "failed", Some("expired_before_execution"), "local")
                .await;
            assert!(f.log_channels(10).await.is_empty());
        }
        assert_eq!(db::get_config_version(&f.db).await.unwrap(), version);
    }
}

#[tokio::test]
async fn configuration_or_membership_change_during_channel_validation_wins() {
    struct PausedChannel(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>);
    #[serenity::async_trait]
    impl DiscordActions for PausedChannel {
        async fn membership_matches(&self, _: &BotAction) -> Result<bool> {
            Ok(true)
        }
        async fn authorized(&self, _: &BotAction) -> Result<bool> {
            Ok(true)
        }
        async fn valid_log_channel(&self, _: i64, _: i64) -> Result<bool> {
            self.0.notify_one();
            self.1.notified().await;
            Ok(true)
        }
        async fn unban(&self, _: i64, _: i64, _: &str) -> Outcome {
            panic!("not an unban")
        }
    }
    let core = CoreTemplate::new();
    for retire in [false, true] {
        let f = Fixture::from_core(&core);
        let original = f.enqueue(10, "channel", log_channel(Some(123))).await;
        let claim = f.claim().await;
        let (entered, resume) = (
            Arc::new(tokio::sync::Notify::new()),
            Arc::new(tokio::sync::Notify::new()),
        );
        let discord = PausedChannel(entered.clone(), resume.clone());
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
            f.log_channels(10).await,
            vec![("message_edit".into(), 456)],
            "retire={retire}"
        );
        assert_eq!(
            db::get_primary_versions(&f.db)
                .await
                .unwrap()
                .config_revision,
            before.config_revision,
            "retire={retire}"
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
    let f = Fixture::new();
    let original = f.enqueue(10, "abort", unban(99)).await;
    let claim = f.claim().await;
    let entered = Arc::new(tokio::sync::Notify::new());
    let discord = MockDiscord {
        pending_unban: Some(entered.clone()),
        ..Default::default()
    };
    let worker_db = f.db.clone();
    let worker = tokio::spawn(async move {
        execute(&worker_db, &discord, &claim, &WorkerLimits::default()).await
    });
    entered.notified().await;
    worker.abort();
    assert!(worker.await.unwrap_err().is_cancelled());
    assert_eq!(f.status(&original).await.state, "running");
    assert!(f.claim_at(original.expires_at + 1).await.is_none());
    let mock = MockDiscord::default();
    f.drain(&mock).await;
    assert_eq!(mock.calls(), 0);
    assert_eq!(f.status(&original).await.state, "uncertain");
}

#[tokio::test]
async fn rejected_completion_reports_outcome_without_overwriting_or_resending() {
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
    use std::io::Write;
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

    let core = CoreTemplate::new();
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
        let f = Fixture::from_core(&core);
        let remote = matches!(action, Action::Unban { .. });
        f.place_guild(10).await;
        let job = f.enqueue(10, "rejected_receipt", action).await;
        let claim = f.claim().await;
        let discord = MockDiscord {
            hook: Some(MockHook::SupersedeOnDispatch(f.db.clone())),
            ..Default::default()
        };
        execute(&f.db, &discord, &claim, &WorkerLimits::default())
            .with_subscriber(subscriber.clone())
            .await
            .unwrap();
        let output = String::from_utf8(log.0.lock().clone()).unwrap();
        let outcome = if remote {
            "unbanned"
        } else {
            "log_channel_set"
        };
        for needle in [
            "bot action completion rejected",
            job.id.as_str(),
            "reported_state=\"succeeded\"",
            outcome,
            &format!("mutation_started={remote}"),
        ] {
            assert!(output.contains(needle), "missing {needle}: {output}");
        }
        f.execute(&discord, &claim).await;
        if remote {
            f.assert_persisted(&job, "uncertain", Some("enrollment_ended"), "remote")
                .await;
            assert_eq!(discord.calls(), 1);
        } else {
            f.assert_persisted(
                &job,
                "cancelled",
                Some("superseded_by_config_write"),
                "local",
            )
            .await;
            assert_eq!(f.log_channels(10).await, vec![("message_edit".into(), 456)]);
            assert_eq!(discord.calls(), 0);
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

async fn delegate_server_admin(db: &Db, guild: i64, actor: i64, approver: i64) -> String {
    db::grant_server_admin(db, actor).await.unwrap();
    let (grant, _) = db::server_admin_enrollments(db, actor).await.unwrap();
    db::request_server_enrollment(db, actor, grant.grant_id.clone(), guild, "Delegated".into())
        .await
        .unwrap();
    let req = db::pending_server_enrollments(db).await.unwrap()[0]
        .request_id
        .clone();
    db::approve_server_enrollment(db, guild, req.clone(), approver)
        .await
        .unwrap();
    db::finish_server_enrollment(db, guild, actor, req)
        .await
        .unwrap();
    grant.grant_id
}

#[tokio::test]
async fn revoked_server_admin_cannot_dispatch_an_old_dashboard_action_after_regrant() {
    let f = Fixture::new();
    let app = f.app();
    let enrollment = db::enroll_guild(&f.db, 10, 1).await.unwrap().unwrap();
    app.tenant.activate(enrollment).await.unwrap();
    let grant_id = delegate_server_admin(&f.db, 10, 42, 2).await;

    let r1 = f
        .enqueue_at(10, &f.request_key("running-delegated"), unban(97), now())
        .await;
    let running = f.claim().await;
    assert_eq!(running.id, r1.id);
    assert!(db::begin_bot_action(&f.db, &running, now()).await.unwrap());
    let r2 = f
        .enqueue_at(10, &f.request_key("claimed-delegated"), unban(98), now())
        .await;
    let claimed = f.claim().await;
    assert_eq!(claimed.id, r2.id);
    let pending = f
        .enqueue_at(10, &f.request_key("pending-delegated"), unban(99), now())
        .await;

    db::revoke_server_admin(&f.db, 42, grant_id).await.unwrap();
    let began_after_revocation = db::begin_bot_action(&f.db, &claimed, now()).await.unwrap();
    delegate_server_admin(&f.db, 10, 42, 3).await;
    assert!(
        db::dashboard_guild_enrollment(&f.db, 10)
            .await
            .unwrap()
            .unwrap()
            .1
            .permits(42)
    );

    let discord = MockDiscord::default();
    f.drain_state(&app, &discord).await;
    assert_eq!(
        db::bot_action_dispatch(&f.db, &running).await.unwrap(),
        db::BotActionDispatch::PermissionRevoked
    );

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
        10,
        42,
        &format!("{expired_at}_replacement-delegated"),
        unban(98),
        expired_at,
        Limits::default(),
    )
    .await
    .unwrap();
    assert!(!began_after_revocation);
    for job in [&claimed, &pending] {
        f.assert_persisted(job, "failed", Some("permission_revoked"), "revoked")
            .await;
    }
    assert!(!db::begin_bot_action(&f.db, &claimed, now()).await.unwrap());
    f.assert_persisted(
        &running,
        "uncertain",
        Some("worker_outcome_unknown"),
        "running",
    )
    .await;
    assert_eq!(discord.calls(), 0);
}

#[tokio::test]
async fn known_noop_unban_does_not_consume_a_future_external_echo() {
    let core = CoreTemplate::new();
    for (outcome, expect_echo) in [
        (Outcome::succeeded("already_unbanned"), false),
        (Outcome::succeeded("unbanned"), true),
        (Outcome::failed("discord_rejected"), false),
        (Outcome::uncertain("discord_outcome_unknown"), true),
    ] {
        let f = Fixture::from_core(&core);
        let app = f.app();
        let job = f.enqueue(10, "echo", unban(99)).await;
        app.tenant.activate(f.enrollment(10).await).await.unwrap();
        let mock = MockDiscord {
            outcome,
            ..Default::default()
        };
        f.drain_state(&app, &mock).await;
        assert_eq!(f.status(&job).await.state, outcome.state);
        assert_eq!(
            app.consume_gateway_case_suppression(crate::state::GatewayCaseAction::Unban, 10, 99),
            expect_echo,
            "{}",
            outcome.code
        );
        assert!(!app.consume_gateway_case_suppression(
            crate::state::GatewayCaseAction::Unban,
            10,
            99
        ));
    }
}

#[tokio::test]
async fn queued_unban_audit_linking_and_noop_isolation() {
    let core = CoreTemplate::new();

    // 1. Queued unban links only the bot's own audit entry without subject search.
    let f = Fixture::from_core(&core);
    let app = f.app();
    let job = f.enqueue(10, "audit", unban(99)).await;
    let enrollment = f.enrollment(10).await;
    app.tenant.activate(enrollment.clone()).await.unwrap();
    f.drain_state(&app, &MockDiscord::default()).await;
    for actor in [8, 7] {
        crate::cases::await_discord_audit(&app, 7, actor, CaseAction::Unban, 10, 99, 321).await;
    }
    let by_app = case_for_app(&app.tenant, enrollment.clone(), &job.id).await;
    let (store, scope) = app.tenant.live(enrollment).await.unwrap();
    let by_audit = store
        .case_for_source(scope, CaseSource::DiscordAudit { entry_id: 321 })
        .await
        .unwrap()
        .unwrap();
    assert!(!by_audit.removed);
    assert_eq!(by_app.id, by_audit.id);

    // 2. already_unbanned does not bind a later real unban's audit or create a member row.
    let f = Fixture::from_core(&core);
    let app = f.app();
    let noop_job = f.enqueue(10, "noop", unban(99)).await;
    let enrollment = f.enrollment(10).await;
    app.tenant.activate(enrollment.clone()).await.unwrap();
    f.drain_state(
        &app,
        &MockDiscord {
            outcome: Outcome::succeeded("already_unbanned"),
            ..Default::default()
        },
    )
    .await;
    let (store, scope) = app.tenant.live(enrollment.clone()).await.unwrap();
    assert!(store.get_member(scope.clone(), 99).await.unwrap().is_none());

    let real_job = f.enqueue(10, "real", unban(99)).await;
    f.drain_state(&app, &MockDiscord::default()).await;
    crate::cases::await_discord_audit(&app, 7, 7, CaseAction::Unban, 10, 99, 555).await;

    let noop_case = case_for_app(&app.tenant, enrollment.clone(), &noop_job.id).await;
    let real_case = case_for_app(&app.tenant, enrollment, &real_job.id).await;
    let audit_case = store
        .case_for_source(scope.clone(), CaseSource::DiscordAudit { entry_id: 555 })
        .await
        .unwrap();
    assert_eq!(
        store
            .case(scope.clone(), noop_case.id.clone(), CaseLimits::default())
            .await
            .unwrap()
            .unwrap()
            .outcome,
        CaseOutcome::Attempted
    );
    assert_eq!(
        store
            .case(scope.clone(), real_case.id.clone(), CaseLimits::default())
            .await
            .unwrap()
            .unwrap()
            .outcome,
        CaseOutcome::Succeeded
    );
    let member = store.get_member(scope, 99).await.unwrap().unwrap();
    assert!(member.ever_banned && !member.is_banned);
    assert_ne!(noop_case.id, real_case.id);
    assert_eq!(
        audit_case.as_ref().map(|m| m.id.as_str()),
        Some(real_case.id.as_str())
    );
}

#[tokio::test]
async fn scheduler_combines_idle_checks_and_runs_actions_before_expiries() {
    let core = CoreTemplate::new();
    for (action_due, expiry_due) in [(false, false), (true, false), (false, true), (true, true)] {
        let (f, probe) = Fixture::probed(Some(&core));
        let app = f.app();
        let action = if action_due {
            Some(f.enqueue(10, "queued", unban(20)).await)
        } else {
            None
        };
        if expiry_due {
            f.seed_timed_ban(10, 21, f.request_time - 1).await;
        }
        let (queries, transactions) = (probe.queries(), probe.transactions());
        let discord = MockDiscord::default();
        f.drain_state(&app, &discord).await;

        let expected: Vec<_> = action_due
            .then_some((10, 20, "test reason".into()))
            .into_iter()
            .chain(expiry_due.then_some((10, 21, "Ban duration expired".into())))
            .collect();
        assert_eq!(
            *discord.unbans.lock(),
            expected,
            "action={action_due}, expiry={expiry_due}"
        );
        if let Some(action) = action {
            f.assert_persisted(&action, "succeeded", Some("unbanned"), "queued")
                .await;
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
async fn scheduler_handles_advised_claim_timeouts() {
    let core = CoreTemplate::new();
    for error in [
        db::test_database_operation_timeout_error(),
        anyhow::anyhow!("TRANSACTION_TIMEOUT"),
    ] {
        let f = Fixture::from_core(&core);
        let app = f.app();
        let action = f.enqueue(10, "queued", unban(20)).await;
        f.seed_timed_ban(10, 21, f.request_time - 1).await;
        let discord = MockDiscord::default();
        drain_actions_then_expire_bans(&app, &discord, &WorkerLimits::default(), Some(Err(error)))
            .await
            .unwrap();
        f.assert_persisted(&action, "pending", None, "timeout-fallback")
            .await;
        assert_eq!(
            *discord.unbans.lock(),
            [(10, 21, "Ban duration expired".into())]
        );
        assert!(db::active_ban_row(&f.db, 10, 21).await.unwrap().is_none());
    }

    let f = Fixture::from_core(&core);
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
    let core = CoreTemplate::new();
    for fenced_overdue in [false, true] {
        let (primary, probe) = Fixture::probed(Some(&core));
        let replica = Fixture::from_core(&core);
        let hinted = replica.enqueue(10, "queued", unban(20)).await;
        let (action, at) = if fenced_overdue {
            let action = primary.enqueue(10, "queued", unban(20)).await;
            primary.fence_guild(10).await;
            let at = action.expires_at;
            (Some(action), at)
        } else {
            (None, hinted.created_at)
        };
        assert_eq!(
            db::bot_work_due(&replica.db, at, &[]).await.unwrap(),
            db::BotWorkDue::Action
        );
        let app = primary.app();
        let discord = MockDiscord::default();
        let immediate = probe.immediate();
        drain_with_advisory_db(&app, &replica.db, &discord, &WorkerLimits::default(), at)
            .await
            .unwrap();
        assert_eq!(probe.immediate(), immediate, "fenced={fenced_overdue}");
        assert_eq!(discord.calls(), 0);
        if let Some(action) = action {
            primary
                .assert_persisted(&action, "pending", None, "fenced-overdue")
                .await;
        }
    }
}

#[tokio::test]
async fn advised_action_wake_reconciles_overdue_work_without_dispatch() {
    let core = CoreTemplate::new();
    for (was_running, state, outcome) in [
        (false, "expired", "expired_before_execution"),
        (true, "uncertain", "worker_outcome_unknown"),
    ] {
        let f = Fixture::from_core(&core);
        let action = f.enqueue(10, "overdue", unban(20)).await;
        if was_running {
            let claim = f.claim_at(action.created_at).await.unwrap();
            assert!(
                db::begin_bot_action(&f.db, &claim, action.created_at)
                    .await
                    .unwrap()
            );
        }
        let app = f.app();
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
        assert_eq!(discord.calls(), 0, "{state}");
        f.assert_persisted(&action, state, Some(outcome), state)
            .await;
    }
}

#[tokio::test]
async fn scheduler_revalidates_stale_hits_and_falls_back_on_an_advisory_error() {
    let core = CoreTemplate::new();
    let primary = Fixture::from_core(&core);
    let replica = Fixture::from_core(&core);
    let app = primary.app();
    let discord = MockDiscord::default();
    let limits = WorkerLimits::default();
    let at = primary.request_time;
    let action = primary.enqueue(10, "queued", unban(20)).await;
    for fixture in [&primary, &replica] {
        fixture.seed_timed_ban(10, 21, at - 1).await;
    }

    primary.fence_guild(10).await;
    for expected in [db::BotWorkDue::BanExpiry, db::BotWorkDue::Action] {
        if expected == db::BotWorkDue::Action {
            replica.enqueue(10, "queued", unban(20)).await;
        }
        assert_eq!(
            db::bot_work_due(&replica.db, at, &[]).await.unwrap(),
            expected
        );
        drain_with_advisory_db(&app, &replica.db, &discord, &limits, at)
            .await
            .unwrap();
        assert_eq!(discord.calls(), 0);
        primary
            .assert_persisted(&action, "pending", None, "stale-hit")
            .await;
        assert!(
            db::active_ban_row(&primary.db, 10, 21)
                .await
                .unwrap()
                .is_some()
        );
    }

    assert_eq!(
        db::bot_work_due(&primary.db, action.expires_at, &[])
            .await
            .unwrap(),
        db::BotWorkDue::Idle
    );
    drain_with_advisory_db(&app, &primary.db, &discord, &limits, action.expires_at)
        .await
        .unwrap();
    assert_eq!(discord.calls(), 0);
    primary
        .assert_persisted(&action, "pending", None, "fenced-overdue")
        .await;

    replica.exec_batch("DROP TABLE bans").await;
    assert!(db::bot_work_due(&replica.db, at, &[]).await.is_err());
    primary
        .exec_batch("DELETE FROM guild_write_fences WHERE guild_id=10")
        .await;
    drain_with_advisory_db(&app, &replica.db, &discord, &limits, at)
        .await
        .unwrap();
    assert_eq!(
        *discord.unbans.lock(),
        [
            (10, 20, "test reason".into()),
            (10, 21, "Ban duration expired".into()),
        ]
    );
}

#[tokio::test]
async fn timed_ban_dispatches_only_when_due_and_marks_unbanned() {
    let (f, probe) = Fixture::probed(None);
    f.seed_timed_ban(10, 20, 100).await;
    db::record_ban(&f.db, 10, 21, None, "permanent")
        .await
        .unwrap();
    let discord = MockDiscord::default();
    let transactions = probe.transactions();
    f.expire(None, &discord, 99).await;
    assert_eq!((discord.calls(), probe.transactions()), (0, transactions));

    f.expire(None, &discord, 100).await;
    assert_eq!(
        *discord.unbans.lock(),
        vec![(10, 20, "Ban duration expired".into())]
    );
    let bans = f.bans(10).await;
    assert!(!bans.iter().find(|b| b.user_id == 20).unwrap().active);
    assert!(bans.iter().find(|b| b.user_id == 21).unwrap().active);
    let transactions = probe.transactions();
    f.expire(None, &discord, 101).await;
    assert_eq!((discord.calls(), probe.transactions()), (1, transactions));
}

#[tokio::test]
async fn timed_ban_failed_unban_is_not_marked_successful_or_retried() {
    let f = Fixture::new();
    for (user, outcome) in [
        (20, Outcome::failed("forbidden")),
        (21, Outcome::uncertain("discord_outcome_unknown")),
    ] {
        f.seed_timed_ban(10, user, 100).await;
        let discord = MockDiscord {
            outcome,
            ..Default::default()
        };
        f.expire(None, &discord, 100).await;
        f.expire(None, &discord, 101).await;
        assert_eq!(discord.calls(), 1, "{user}");
        assert!(
            f.bans(10)
                .await
                .iter()
                .find(|b| b.user_id == user)
                .unwrap()
                .active,
            "{user}"
        );
    }
}

#[tokio::test]
async fn timed_ban_dispatch_rejects_rearmed_cancelled_replaced_and_blocked_claims() {
    let core = CoreTemplate::new();
    for change in ["rearm", "cancel", "replace", "rejoin", "fence"] {
        let f = Fixture::from_core(&core);
        let enrollment = f.seed_timed_ban(10, 20, 100).await;
        let claimed = f.next_expiry(100).await.unwrap();
        assert!(db::claim_expired_ban(&f.db, &claimed).await.unwrap());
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
        let expected_state = if matches!(change, "rejoin" | "fence") {
            db::ExpiredBanState::Blocked
        } else {
            db::ExpiredBanState::Superseded
        };
        assert_eq!(
            db::expired_ban_state(&f.db, &claimed).await.unwrap(),
            expected_state,
            "{change}"
        );
        let discord = MockDiscord::default();
        dispatch_expired_ban(
            &f.db,
            None,
            &discord,
            ConsumedExpiry(claimed),
            &WorkerLimits::default(),
        )
        .await
        .unwrap();
        assert_eq!(discord.calls(), 0, "{change}");
        assert!(discord.unbans.lock().is_empty(), "{change}");
        assert_eq!(
            f.bans(10).await.iter().filter(|b| b.active).count(),
            usize::from(change != "cancel"),
            "{change}"
        );
        f.expire(None, &discord, 199).await;
        assert_eq!(discord.calls(), 0, "{change}");
        f.expire(None, &discord, 200).await;
        assert_eq!(discord.calls(), usize::from(change == "rearm"), "{change}");
    }
}

struct PerGuildMembership {
    joined: HashMap<i64, Option<i64>>,
    hang: bool,
    checks: Mutex<Vec<i64>>,
    unbans: Mutex<Vec<(i64, i64)>>,
}

impl PerGuildMembership {
    fn new(joined: impl Into<HashMap<i64, Option<i64>>>, hang: bool) -> Self {
        Self {
            joined: joined.into(),
            hang,
            checks: Default::default(),
            unbans: Default::default(),
        }
    }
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
    for (guild, expires_at) in [(10, 100), (11, 101), (12, 102), (13, 103)] {
        f.seed_timed_ban(guild, 20, expires_at).await;
    }
    let discord = PerGuildMembership::new(
        [(11, Some(1)), (12, None), (13, Some(1_000_000_001))],
        false,
    );
    f.expire(None, &discord, 103).await;
    assert_eq!(*discord.unbans.lock(), vec![(11, 20)]);
    for guild in [10, 12, 13] {
        assert!(f.bans(guild).await[0].active);
    }
    let discord = MockDiscord::default();
    f.expire(None, &discord, 103).await;
    assert_eq!(
        *discord.unbans.lock(),
        [10, 12, 13]
            .map(|g| (g, 20, "Ban duration expired".to_owned()))
            .to_vec()
    );
}

#[tokio::test(start_paused = true)]
async fn timed_ban_expiry_skips_an_unavailable_guild_without_starving_later_guilds() {
    let f = Fixture::new();
    let limits = WorkerLimits::default();
    let app = f.app();
    let stuck_users: Vec<i64> = (20..).take(limits.batch_size as usize).collect();
    f.seed_timed_bans_on(&app, 10, &stuck_users, 100).await;
    f.seed_timed_bans_on(&app, 11, &[30], 101).await;
    let discord = PerGuildMembership::new([(11, Some(1))], false);

    for (poll, at) in [200, 215, 230].into_iter().enumerate() {
        drain_with_advisory_db(&app, &f.db, &discord, &limits, at)
            .await
            .unwrap();
        let checks = std::mem::take(&mut *discord.checks.lock());
        assert_eq!(
            checks,
            if poll == 0 { vec![10, 11] } else { vec![] },
            "poll {poll}"
        );
        assert_eq!(*discord.unbans.lock(), vec![(11, 30)], "poll {poll}");
    }
    assert_eq!(
        f.bans(10).await.iter().filter(|b| b.active).count(),
        stuck_users.len()
    );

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
        .map(|(g, u, _)| (*g, *u))
        .collect();
    lifted.sort_unstable();
    assert_eq!(
        lifted,
        stuck_users.iter().map(|u| (10, *u)).collect::<Vec<_>>()
    );
}

#[tokio::test(start_paused = true)]
async fn timed_ban_expiry_retry_delay_keeps_failing_guilds_from_starving_later_guilds() {
    let (f, probe) = Fixture::probed(None);
    let limits = WorkerLimits::default();
    let app = f.app();
    let failing: Vec<i64> = (10..).take(limits.batch_size as usize).collect();
    let healthy = 99;
    for (guild, expires_at) in failing.iter().copied().zip(100..).chain([(healthy, 150)]) {
        f.seed_timed_bans_on(&app, guild, &[20], expires_at).await;
    }
    let discord = PerGuildMembership::new([(healthy, Some(1))], false);
    let poll = async |at: i64| {
        f.expire(Some(&app), &discord, at).await;
        std::mem::take(&mut *discord.checks.lock())
    };

    assert_eq!(poll(200).await, failing);
    assert!(discord.unbans.lock().is_empty());
    assert_eq!(poll(215).await, vec![healthy]);
    assert_eq!(*discord.unbans.lock(), vec![(healthy, 20)]);
    let transactions = probe.transactions();
    assert!(poll(259).await.is_empty());
    assert_eq!(probe.transactions(), transactions);

    let (base, max) = (EXPIRY_CHECK_RETRY_BASE_SECS, EXPIRY_CHECK_RETRY_MAX_SECS);
    assert_eq!(poll(200 + base).await, failing);
    assert!(poll(200 + base + 2 * base - 1).await.is_empty());
    assert_eq!(poll(200 + 3 * base).await, failing);
    let mut at = 200 + 3 * base;
    for delay in [4 * base, 8 * base, max, max, max] {
        assert!(poll(at + delay - 1).await.is_empty());
        at += delay;
        assert_eq!(poll(at).await, failing);
    }

    let discord = MockDiscord::default();
    at += max;
    f.expire(Some(&app), &discord, at).await;
    assert_eq!(
        discord
            .unbans
            .lock()
            .iter()
            .map(|(g, _, _)| *g)
            .collect::<Vec<_>>(),
        failing
    );
    assert!(app.expiry_check_retries.waiting(at).is_empty());
}

async fn slow_failed_checks_then_a_healthy_guild(
    core: &CoreTemplate,
    limits: WorkerLimits,
) -> (Arc<crate::state::BotState>, Vec<i64>, i64, i64, Vec<i64>) {
    let f = Fixture::from_core(core);
    let app = f.app();
    let failing: Vec<i64> = (1000..).take(limits.batch_size as usize).collect();
    let healthy = 99;
    let healthy_expires_at = 100 + i64::from(limits.batch_size);
    for (guild, expires_at) in failing
        .iter()
        .copied()
        .zip(100..)
        .chain([(healthy, healthy_expires_at)])
    {
        f.seed_timed_bans_on(&app, guild, &[20], expires_at).await;
    }
    let discord = PerGuildMembership::new([(healthy, Some(1))], true);
    let started = tokio::time::Instant::now();
    let clock = || 200 + i64::try_from(started.elapsed().as_secs()).unwrap();
    let timeout = i64::from(limits.request_timeout_secs);

    expire_bans(&f.db, Some(&app), &discord, clock(), &limits)
        .await
        .unwrap();
    assert_eq!(std::mem::take(&mut *discord.checks.lock()), failing);
    assert!(discord.unbans.lock().is_empty());
    assert_eq!(clock(), 200 + i64::from(limits.batch_size) * timeout);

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
async fn timed_ban_expiry_retry_tracks_slow_batches() {
    let core = CoreTemplate::new();
    let (_, _, _, _, checks) =
        slow_failed_checks_then_a_healthy_guild(&core, WorkerLimits::default()).await;
    assert_eq!(checks, vec![99]);

    let limits = WorkerLimits {
        batch_size: 64,
        request_timeout_secs: 120,
    };
    let (app, failing, timeout, second, checks) =
        slow_failed_checks_then_a_healthy_guild(&core, limits).await;
    let base = EXPIRY_CHECK_RETRY_BASE_SECS;
    let due_again = failing
        .iter()
        .enumerate()
        .filter(|(i, _)| 200 + (*i as i64 + 1) * timeout + base <= second)
        .map(|(_, g)| *g);
    assert_eq!(
        checks,
        [99].into_iter().chain(due_again).collect::<Vec<_>>()
    );
    let retried = second + timeout;
    assert!(
        app.expiry_check_retries
            .waiting(retried + 2 * base - 1)
            .contains(&failing[0])
    );
    assert!(
        !app.expiry_check_retries
            .waiting(retried + 2 * base)
            .contains(&failing[0])
    );
}

#[tokio::test(start_paused = true)]
async fn timed_ban_expiry_retries_cannot_fill_every_poll() {
    let f = Fixture::new();
    let limits = WorkerLimits::default();
    let app = f.app();
    let failing: Vec<i64> = (1000..1080).collect();
    let (healthy, recovered, steady) = (99, *failing.last().unwrap(), 200 + 2 * 3600);
    for (guild, expires_at) in failing
        .iter()
        .copied()
        .zip(100..)
        .chain([(healthy, steady)])
    {
        f.seed_timed_bans_on(&app, guild, &[20], expires_at).await;
    }
    let started = tokio::time::Instant::now();
    let clock = || 200 + i64::try_from(started.elapsed().as_secs()).unwrap();
    let run = async |discord: &PerGuildMembership, until: i64, guild: i64| {
        while clock() < until {
            let at = clock();
            f.expire(Some(&app), discord, at).await;
            if discord.unbans.lock().contains(&(guild, 20)) {
                return Some(at);
            }
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
        None
    };
    let discord = PerGuildMembership::new([(healthy, Some(1))], true);
    assert_eq!(run(&discord, steady, healthy).await, None);
    let checks = std::mem::take(&mut *discord.checks.lock());
    for guild in &failing {
        assert!(checks.contains(guild), "guild {guild} never checked");
    }
    let poll = clock();
    assert_eq!(run(&discord, steady + 60, healthy).await, Some(poll));

    let discord = PerGuildMembership::new([(healthy, Some(1)), (recovered, Some(1))], true);
    let bound = clock()
        + EXPIRY_CHECK_RETRY_MAX_SECS
        + i64::try_from(failing.len()).unwrap() * i64::from(limits.request_timeout_secs);
    assert!(run(&discord, bound, recovered).await.is_some());
}

#[tokio::test(start_paused = true)]
async fn timed_ban_expiry_preserves_due_retry_across_stale_fence() {
    let core = CoreTemplate::new();
    let (primary, probe) = Fixture::probed(Some(&core));
    let replica = Fixture::from_core(&core);
    let app = primary.app();
    let unavailable = MockDiscord {
        check_error: Some("membership"),
        ..Default::default()
    };
    let available = MockDiscord::default();
    let base_delay = EXPIRY_CHECK_RETRY_BASE_SECS;
    for fixture in [&primary, &replica] {
        fixture.seed_timed_ban(10, 20, 100).await;
    }
    primary.expire(Some(&app), &unavailable, 100).await;
    let due = 100 + base_delay;
    assert_eq!(app.expiry_check_retries.due(due), vec![10]);

    primary.fence_guild(10).await;
    replica.fence_guild(10).await;
    primary
        .exec_batch("DELETE FROM guild_write_fences WHERE guild_id=10")
        .await;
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
    drain_with_advisory_db(&app, &replica.db, &available, &WorkerLimits::default(), due)
        .await
        .unwrap();
    assert_eq!((probe.transactions(), available.calls()), (transactions, 0));
    assert_eq!(app.expiry_check_retries.due(due), vec![10]);

    let visible = due + 1;
    primary.expire(Some(&app), &unavailable, visible).await;
    let next_due = visible + 2 * base_delay;
    assert_eq!(app.expiry_check_retries.waiting(next_due - 1), vec![10]);
    assert_eq!(app.expiry_check_retries.due(next_due), vec![10]);
    primary.expire(Some(&app), &available, next_due).await;
    assert_eq!(available.calls(), 1);
    assert!(!primary.bans(10).await[0].active);
}

#[tokio::test]
async fn timed_ban_expiry_stale_retry_pruning_and_exhaustion() {
    let core = CoreTemplate::new();

    // 1. Idle poll preserves stale retries; primary exhaustion drops them in 2 reads.
    let f = Fixture::from_core(&core);
    let app = f.app();
    let stale: Vec<i64> = (1000..1080).collect();
    for &guild in &stale {
        app.expiry_check_retries.failed(guild, guild - 1000);
    }
    let discord = MockDiscord::default();
    EXPIRY_SELECTIONS.set(0);
    f.expire(Some(&app), &discord, 2000).await;
    assert_eq!(EXPIRY_SELECTIONS.get(), 0);
    assert_eq!(app.expiry_check_retries.due(2000), stale);

    f.seed_timed_ban(10, 20, 2001).await;
    f.expire(Some(&app), &discord, 2001).await;
    assert_eq!((EXPIRY_SELECTIONS.get(), discord.calls()), (2, 1));
    assert!(app.expiry_check_retries.due(2001).is_empty());

    // 2. Passing over stale retries in one read drops them even on a full batch.
    let f = Fixture::from_core(&core);
    let limits = WorkerLimits {
        batch_size: 2,
        ..Default::default()
    };
    let app = f.app();
    for guild in 1000..1080 {
        app.expiry_check_retries.failed(guild, 0);
    }
    let (retried, failing, fresh) = (10, 11, 12);
    for (guild, expires_at) in [(retried, 100), (failing, 101), (fresh, 150)] {
        f.seed_timed_bans_on(&app, guild, &[20], expires_at).await;
    }
    app.expiry_check_retries.failed(retried, 10);
    app.expiry_check_retries.failed(failing, 20);
    let discord = PerGuildMembership::new([(retried, Some(1)), (fresh, Some(1))], false);
    let poll = async |at: i64| {
        EXPIRY_SELECTIONS.set(0);
        expire_bans(&f.db, Some(&app), &discord, at, &limits)
            .await
            .unwrap();
        (
            std::mem::take(&mut *discord.checks.lock()),
            EXPIRY_SELECTIONS.get(),
        )
    };
    assert_eq!(poll(200).await, (vec![fresh, retried], 2));
    assert_eq!(*discord.unbans.lock(), vec![(fresh, 20), (retried, 20)]);
    assert_eq!(app.expiry_check_retries.due(200), vec![failing]);
    assert_eq!(poll(201).await, (vec![failing], 2));
    assert!(app.expiry_check_retries.due(201).is_empty());
    assert_eq!(app.expiry_check_retries.waiting(201), vec![failing]);
}

#[tokio::test]
async fn timed_ban_expiry_saves_a_confirmed_unban_to_the_member_directory() {
    let core = CoreTemplate::new();
    for (code, still_banned) in [
        ("unbanned", Some(false)),
        ("already_unbanned", Some(true)),
        ("unbanned", None),
    ] {
        let f = Fixture::from_core(&core);
        let enrollment = f.seed_timed_ban(10, 20, 100).await;
        let app = f.app();
        if still_banned.is_some() {
            app.tenant.activate(enrollment.clone()).await.unwrap();
            let (store, scope) = app.tenant.live(enrollment.clone()).await.unwrap();
            assert!(store.observe_ban(scope, 20, 1).await.unwrap());
        }
        let discord = MockDiscord {
            bot_id: Some(42),
            outcome: Outcome::succeeded(code),
            ..Default::default()
        };
        f.expire(Some(&app), &discord, 100).await;
        assert_eq!(discord.calls(), 1, "{code}");
        let gaps = app.pending_member_gaps(10);
        if still_banned.is_some() {
            let (store, scope) = app.tenant.live(enrollment.clone()).await.unwrap();
            assert_eq!(
                Some(
                    store
                        .get_member(scope, 20)
                        .await
                        .unwrap()
                        .unwrap()
                        .is_banned
                ),
                still_banned,
                "{code}"
            );
            assert!(gaps.is_empty(), "{code}");
            let case = single_case(&app.tenant, enrollment, code).await;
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
            assert_eq!(
                (case.subject_id, case.actor_id, case.reason.as_deref()),
                (20, Some(42), Some("Ban duration expired"))
            );
        } else {
            assert_eq!(gaps.len(), 1);
            assert_eq!(gaps[0].users, vec![(20, MemberVerifyKind::Ban)]);
            assert_eq!(gaps[0].reason, "confirmed unban persistence unavailable");
        }
    }
}

#[tokio::test]
async fn timed_ban_expiry_directory_save_keeps_a_reban_settled_during_dispatch() {
    struct RebanDuringUnban<'a>(&'a crate::state::BotState, db::GuildEnrollment);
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
            tokio::time::pause();
            tokio::time::advance(std::time::Duration::from_millis(1)).await;
            let reban_at_ms = self.0.gateway_ban_now().timestamp_millis();
            tokio::time::advance(std::time::Duration::from_millis(1)).await;
            tokio::time::resume();
            crate::member_directory::observe_ban(self.0, guild as u64, &member, reban_at_ms)
                .await
                .expect("re-ban saved");
            let (store, scope) = self.0.tenant.live(self.1.clone()).await.unwrap();
            let check = store
                .next_member_target_check(scope.clone(), i64::MAX)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(check.reason, "ban_order_uncertain");
            let verification = MemberVerification {
                user_id: user,
                revision: check.revision,
                kind: check.kind,
                present: true,
                member: None,
                ban: Some(MemberBanSnapshot {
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
                    .is_none()
            );
            Outcome::succeeded("unbanned")
        }
    }

    let f = Fixture::new();
    let app = f.app();
    let enrollment = f.seed_timed_bans_on(&app, 10, &[20], 100).await;
    let (store, scope) = app.tenant.live(enrollment.clone()).await.unwrap();
    assert!(store.observe_ban(scope.clone(), 20, 1).await.unwrap());
    f.expire(Some(&app), &RebanDuringUnban(&app, enrollment), 100)
        .await;
    assert!(
        store
            .get_member(scope.clone(), 20)
            .await
            .unwrap()
            .unwrap()
            .is_banned
    );
    assert_eq!(
        store
            .next_member_target_check(scope, i64::MAX)
            .await
            .unwrap()
            .unwrap()
            .reason,
        "ban_order_uncertain"
    );
    assert!(app.pending_member_gaps(10).is_empty());
}

#[tokio::test]
async fn timed_ban_expiry_repairs_a_missed_rejoin_without_unbanning() {
    let f = Fixture::new();
    let app = f.app();
    let old = f.seed_timed_bans_on(&app, 10, &[20], 100).await;
    let discord = MockDiscord {
        live_joined_at_ns: Some(1_000_000_001),
        ..Default::default()
    };
    app.expiry_check_retries.failed(10, 0);
    f.drain_state(&app, &discord).await;
    assert_eq!(discord.calls(), 0);
    let current = f.enrollment(10).await;
    assert_eq!(current.joined_at_ns, 1_000_000_001);
    assert_ne!(current.id, old.id);
    assert!(app.expiry_check_retries.waiting(0).is_empty());
    assert!(f.next_expiry(i64::MAX).await.is_none());
    assert!(f.bans(10).await[0].active);
}

#[tokio::test]
async fn timed_ban_expiry_holds_the_command_ban_slot_through_dispatch() {
    struct SlotProbe<'a>(&'a crate::state::BotState, Mutex<Vec<bool>>);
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
            let free = crate::member_directory::begin_command_ban_in_progress(
                self.0,
                guild as u64,
                user as u64,
            )
            .is_ok();
            self.1.lock().push(free);
            Outcome::succeeded("unbanned")
        }
    }

    let f = Fixture::new();
    let app = f.app();
    f.seed_timed_bans_on(&app, 10, &[20], 100).await;
    let discord = SlotProbe(&app, Default::default());

    let command = crate::member_directory::begin_command_ban_in_progress(&app, 10, 20).unwrap();
    f.expire(Some(&app), &discord, 100).await;
    assert!(discord.1.lock().is_empty());
    assert!(f.next_expiry(100).await.is_some());
    drop(command);

    f.expire(Some(&app), &discord, 100).await;
    assert_eq!(*discord.1.lock(), vec![false]);
    assert!(!f.bans(10).await[0].active);
    drop(crate::member_directory::begin_command_ban_in_progress(&app, 10, 20).unwrap());
}

#[tokio::test]
async fn owner_leave_dispatch_membership_and_retirement() {
    let core = CoreTemplate::new();
    for (label, membership, outcome) in [
        ("left_guild", true, Outcome::succeeded("left_guild")),
        ("already_left", true, Outcome::succeeded("already_left")),
        (
            "discord_rejected",
            true,
            Outcome::failed("discord_rejected"),
        ),
        (
            "uncertain",
            true,
            Outcome::uncertain("discord_outcome_unknown"),
        ),
        (
            "changed_membership",
            false,
            Outcome::succeeded("left_guild"),
        ),
    ] {
        let f = Fixture::from_core(&core);
        f.place_guild(10).await;
        let job = f.enqueue(10, label, Action::LeaveGuild {}).await;
        let claim = f.claim().await;
        let discord = MockDiscord {
            authorized: false,
            membership_matches: membership,
            leave_outcome: outcome,
            forbid_unban: true,
            ..Default::default()
        };
        f.execute(&discord, &claim).await;
        assert_eq!(
            *discord.leaves.lock(),
            if membership { vec![10] } else { vec![] },
            "{label}"
        );
        assert_eq!(
            discord.checks(),
            0,
            "{label}: owner actions skip actor checks"
        );
        let (exp_state, exp_code) = if membership {
            (outcome.state, outcome.code)
        } else {
            ("failed", "bot_membership_changed")
        };
        f.assert_persisted(&job, exp_state, Some(exp_code), label)
            .await;
        let retired = membership && outcome.state == "succeeded";
        assert_eq!(f.membership_active(10).await, !retired, "{label}");
    }
}

#[tokio::test(start_paused = true)]
async fn confirmed_owner_leave_handles_retirement_and_receipt_failures() {
    const REJECT_ENROLLMENT: &str =
        "CREATE TRIGGER reject_enrollment_write BEFORE UPDATE ON guild_enrollments
         BEGIN SELECT RAISE(ABORT, 'injected enrollment write failure'); END;";
    let core = CoreTemplate::new();
    let setup = async |label| {
        let f = Fixture::from_core(&core);
        f.place_guild(10).await;
        let job = f.enqueue(10, label, Action::LeaveGuild {}).await;
        let claim = f.claim().await;
        let discord = MockDiscord {
            authorized: false,
            forbid_unban: true,
            ..Default::default()
        };
        (f, job, claim, discord)
    };

    // 1. Transient enrollment write failure is retried and retires the membership.
    let (f, job, claim, discord) = setup("leave_retry").await;
    f.exec_batch(REJECT_ENROLLMENT).await;
    let db = f.db.clone();
    let release = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        db.with_conn(|c| c.execute_batch_bounded("DROP TRIGGER reject_enrollment_write;", 65_536))
            .await
            .unwrap();
    });
    f.execute(&discord, &claim).await;
    release.await.unwrap();
    f.assert_persisted(&job, "succeeded", Some("left_guild"), "transient-retry")
        .await;
    assert!(!f.membership_active(10).await);

    // 2. Persistent enrollment write failure stays bounded and keeps Discord's receipt.
    let (f, job, claim, discord) = setup("leave_persistent").await;
    f.exec_batch(REJECT_ENROLLMENT).await;
    f.execute(&discord, &claim).await;
    assert_eq!(*discord.leaves.lock(), vec![10]);
    f.assert_persisted(&job, "succeeded", Some("left_guild"), "persistent")
        .await;
    assert!(f.membership_active(10).await);

    // 3. Receipt write failure still retires the departed membership and marks action uncertain.
    let (f, job, claim, discord) = setup("leave_receipt_fail").await;
    f.exec_batch(
        "CREATE TRIGGER reject_leave_receipt BEFORE UPDATE ON bot_actions
         WHEN NEW.state='succeeded'
         BEGIN SELECT RAISE(ABORT, 'injected receipt failure'); END;",
    )
    .await;
    assert!(
        execute(&f.db, &discord, &claim, &WorkerLimits::default())
            .await
            .is_err()
    );
    assert!(!f.membership_active(10).await);
    f.assert_persisted(&job, "uncertain", Some("enrollment_ended"), "receipt-fail")
        .await;
    assert!(f.claim_at(now() + 1000).await.is_none());
    assert_eq!(*discord.leaves.lock(), vec![10]);
}

#[tokio::test]
async fn queued_ban_records_row_case_and_audit_only_after_discord_confirms() {
    let core = CoreTemplate::new();
    for outcome in [
        Outcome::succeeded("banned"),
        Outcome::failed("bot_missing_permissions"),
        Outcome::failed("unknown_user"),
        Outcome::uncertain("discord_outcome_unknown"),
    ] {
        let label = outcome.code;
        let f = Fixture::from_core(&core);
        let job = f.enqueue(10, label, ban(99, None)).await;
        let enrollment = f.enrollment(10).await;
        let tenant = f.open_tenant();
        tenant.activate(enrollment.clone()).await.unwrap().unwrap();
        let discord = MockDiscord {
            ban_outcome: outcome,
            forbid_unban: true,
            ..Default::default()
        };
        f.drain_tenant(&tenant, &discord).await;

        assert_eq!(
            *discord.bans.lock(),
            vec![(10, 99, 1, "raid account".into())],
            "{label}"
        );
        f.assert_status(&job, outcome.state, Some(label), label)
            .await;
        let rows = f.bans(10).await;
        if outcome.state != "succeeded" {
            assert!(rows.is_empty(), "{label}");
            let (store, scope) = tenant.live(enrollment).await.unwrap();
            assert!(
                store
                    .case_ids(scope, None, 10, crate::tenant::case_limits())
                    .await
                    .unwrap()
                    .is_empty(),
                "{label}"
            );
            assert_eq!(f.count_events(10, "member_ban").await, 0, "{label}");
            continue;
        }
        assert_eq!(rows.len(), 1);
        assert!(rows[0].active && rows[0].user_id == 99 && rows[0].moderator_id == Some(42));
        assert_eq!(rows[0].reason.as_deref(), Some("raid account"));
        assert_eq!(f.count_events(10, "member_ban").await, 1);
        let case = single_case(&tenant, enrollment, label).await;
        assert_eq!(
            case.source,
            CaseSource::Application {
                operation_id: CaseId::try_from(job.id).unwrap()
            }
        );
        assert_eq!(case.action, CaseAction::Ban);
        assert_eq!(case.outcome, CaseOutcome::Succeeded);
        assert_eq!((case.subject_id, case.actor_id), (99, Some(42)));
        assert_eq!(case.reason.as_deref(), Some("raid account"));
    }
}

#[tokio::test]
async fn queued_ban_refusals_and_permission_failures_never_call_discord() {
    let core = CoreTemplate::new();
    let mut cases: Vec<_> = [
        "cannot_ban_owner",
        "cannot_ban_bot",
        "bot_missing_ban_permission",
        "target_role_not_below_bot",
        "target_role_not_below_moderator",
        "unknown_user",
    ]
    .into_iter()
    .map(|c| (true, Ok(Some(c)), c))
    .collect();
    cases.push((true, Err(()), "ban_check_unavailable"));
    cases.push((false, Ok(None), "permission_revoked"));

    for (authorized, ban_refusal, code) in cases {
        let f = Fixture::from_core(&core);
        let job = f.enqueue(10, code, ban(99, None)).await;
        let enrollment = f.enrollment(10).await;
        let tenant = f.open_tenant();
        tenant.activate(enrollment.clone()).await.unwrap().unwrap();
        let discord = MockDiscord {
            authorized,
            ban_refusal,
            forbid_unban: true,
            ..Default::default()
        };
        f.drain_tenant(&tenant, &discord).await;

        assert!(discord.bans.lock().is_empty(), "{code}");
        f.assert_status(&job, "failed", Some(code), code).await;
        assert!(f.bans(10).await.is_empty(), "{code}");
        let (store, scope) = tenant.live(enrollment).await.unwrap();
        assert!(
            store
                .case_ids(scope, None, 10, crate::tenant::case_limits())
                .await
                .unwrap()
                .is_empty(),
            "{code}"
        );
    }
}

#[tokio::test]
async fn queued_ban_fills_its_gateway_echo_and_binds_its_deadline() {
    let f = Fixture::new();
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
    let enrollment = f.enrollment(10).await;
    let before = now();
    f.drain(&MockDiscord {
        forbid_unban: true,
        ..Default::default()
    })
    .await;
    assert_eq!(f.status(&job).await.state, "succeeded");
    let rows = f.bans(10).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(
        (rows[0].moderator_id, rows[0].reason.as_deref()),
        (Some(42), Some("raid account"))
    );
    let (expires_at, bound) = f.ban_expiry(rows[0].id).await;
    assert!((before + 1800..=now() + 1800).contains(&expires_at.unwrap()));
    assert_eq!(bound.as_deref(), Some(enrollment.id.as_str()));
}

#[derive(Clone, Copy, Debug)]
enum BanRace {
    Echo,
    EchoSaved,
    EchoObserved,
    Unban,
    UnbanSaved,
    UnbanEvent,
    Reban,
    RebanSaved,
    UnbanObserved,
    RebanObserved,
}

impl BanRace {
    fn observed_late(self) -> bool {
        matches!(self, Self::UnbanObserved | Self::RebanObserved)
    }
}

enum LateDelivery {
    Saved(String),
    Observed(Box<db::GatewayBanDelivery>),
}

impl LateDelivery {
    async fn apply(self, db: &Db) {
        let id = match self {
            Self::Saved(id) => id,
            Self::Observed(d) => db::save_gateway_ban_delivery(db, *d).await.unwrap().id,
        };
        db::apply_gateway_ban_delivery(db, id).await.unwrap();
    }
}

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
    async fn run(self, db: &Db, job: &BotAction, n: usize) -> Option<LateDelivery> {
        let id = format!("{}-{n}", job.id);
        let unban = db::GatewayBanPayload::Unban { suppressed: false };
        let delivery = match self {
            Self::Echo => Some((gateway_ban(Some(job.id.clone())), 0)),
            Self::EchoSaved => Some((gateway_ban(Some(job.id.clone())), 1)),
            Self::EchoObserved => Some((gateway_ban(Some(job.id.clone())), 2)),
            Self::Unban => Some((unban, 0)),
            Self::UnbanSaved => Some((unban, 1)),
            Self::UnbanObserved => Some((unban, 2)),
            Self::RebanSaved => Some((gateway_ban(None), 1)),
            Self::RebanObserved => Some((gateway_ban(None), 2)),
            Self::UnbanEvent | Self::Reban => None,
        };
        if let Some((payload, mode)) = delivery {
            return match mode {
                0 => {
                    let id = gateway_delivery(db, id, payload).await;
                    db::apply_gateway_ban_delivery(db, id).await.unwrap();
                    None
                }
                1 => Some(LateDelivery::Saved(gateway_delivery(db, id, payload).await)),
                _ => Some(LateDelivery::Observed(Box::new(
                    observed_delivery(db, id, payload).await,
                ))),
            };
        }
        let ts = chrono::Utc::now().to_rfc3339();
        let sql = match self {
            Self::UnbanEvent => vec![
                "UPDATE bans SET active=0 WHERE guild_id=10 AND user_id=99 AND active=1".to_owned(),
                format!(
                    "INSERT INTO events(guild_id,event_type,user_id,data,created_at) VALUES(10,'member_unban',99,'{{}}','{ts}')"
                ),
            ],
            Self::Reban => vec![format!(
                "INSERT INTO bans(guild_id,user_id,moderator_id,reason,created_at,active) VALUES(10,99,7,'permanent','{ts}',1)"
            )],
            _ => unreachable!(),
        };
        db.with_conn(move |conn| {
            for s in sql {
                conn.execute_bounded(&s, params![], 65_536)?;
            }
            Ok(())
        })
        .await
        .unwrap();
        None
    }
}

#[tokio::test]
async fn queued_ban_completion_keeps_a_later_unban_or_ban() {
    use BanRace::*;
    let core = CoreTemplate::new();
    let cases: &[(&[BanRace], bool)] = &[
        (&[Unban, EchoObserved, Unban], false),
        (&[Unban, EchoObserved, Unban, Reban], true),
        (&[Unban, EchoObserved, UnbanSaved], false),
        (&[Unban, EchoObserved, UnbanSaved, RebanSaved], true),
        (&[Echo, Unban], false),
        (&[Echo, Unban, Reban], true),
        (&[Echo, UnbanSaved], false),
        (&[EchoSaved, Unban], false),
        (&[EchoSaved, UnbanSaved], false),
        (&[EchoSaved, UnbanSaved, EchoSaved], false),
        (&[Unban, EchoSaved, UnbanSaved, RebanSaved], true),
        (&[Unban, Echo, UnbanSaved], false),
        (&[Unban, Echo, UnbanSaved, RebanSaved], true),
        (&[Unban], false),
        (&[UnbanSaved], false),
        (&[UnbanEvent], false),
        (&[Reban], true),
        (&[RebanSaved], true),
        (&[UnbanObserved], false),
        (&[UnbanObserved, RebanObserved], true),
        (&[Unban, RebanSaved], true),
    ];
    for &(race, rebanned) in cases {
        for reverse_projection in [false, true] {
            if reverse_projection && !race.iter().any(|w| matches!(w, EchoObserved)) {
                continue;
            }
            let label = format!("{race:?} rev={reverse_projection}");
            let f = Fixture::from_core(&core);
            let mut writes = race.to_vec();
            if !writes
                .iter()
                .any(|w| matches!(w, Echo | EchoSaved | EchoObserved))
            {
                writes.insert(0, EchoObserved);
            }
            let job = f.enqueue(10, "race", ban(99, Some(30))).await;
            let discord = MockDiscord {
                ban_race: Some((f.db.clone(), job.clone(), writes)),
                forbid_unban: true,
                ..Default::default()
            };
            f.drain(&discord).await;
            let mut pending = std::mem::take(&mut *discord.pending_deliveries.lock());
            if reverse_projection {
                pending.reverse();
            }
            for late in pending {
                late.apply(&f.db).await;
            }

            assert_eq!(f.status(&job).await.state, "succeeded", "{label}");
            let op = job.id.clone();
            let audited: i64 = f
                .db
                .with_conn(move |conn| {
                    conn.query_row(
                        "SELECT count(*) FROM events WHERE event_type='member_ban' AND json_extract(data,'$.action_id')=?1",
                        params![op],
                        |row| Ok(row.get(0)?),
                    )
                })
                .await
                .unwrap();
            assert_eq!(audited, 1, "{label}");
            let rows = f.ban_rows().await;
            let mine: Vec<_> = rows
                .iter()
                .filter(|r| r.0.as_deref() == Some(job.id.as_str()))
                .collect();
            assert_eq!(mine.len(), 1, "{label}: {rows:?}");
            assert!(!mine[0].1 && mine[0].2 == Some(42), "{label}: {rows:?}");
            if !race
                .iter()
                .any(|w| w.observed_late() || matches!(w, EchoObserved))
            {
                assert_eq!(mine[0].3, None, "{label}: no deadline on ended ban");
            }
            assert!(
                rows.iter().all(|r| !r.1 || r.3.is_none()),
                "{label}: {rows:?}"
            );
            let active: Vec<_> = rows.iter().filter(|r| r.1).collect();
            if rebanned {
                assert_eq!(active.len(), 1, "{label}: {rows:?}");
                assert_eq!(
                    (active[0].0.as_ref(), active[0].3),
                    (None, None),
                    "{label}: {rows:?}"
                );
            } else {
                assert!(active.is_empty(), "{label}: {rows:?}");
            }
        }
    }
}

#[tokio::test]
async fn queued_ban_completion_keeps_its_own_echo_current_with_its_deadline() {
    use BanRace::*;
    let core = CoreTemplate::new();
    for echo in [Echo, EchoSaved, EchoObserved] {
        for prefix in [None, Some(Unban), Some(UnbanSaved), Some(UnbanEvent)] {
            if prefix.is_none() && matches!(echo, EchoObserved) {
                continue;
            }
            let race: Vec<_> = prefix.into_iter().chain([echo]).collect();
            let label = format!("{race:?}");
            let f = Fixture::from_core(&core);
            let job = f.enqueue(10, "own-echo", ban(99, Some(30))).await;
            let discord = MockDiscord {
                ban_race: Some((f.db.clone(), job.clone(), race)),
                forbid_unban: true,
                ..Default::default()
            };
            let before = now();
            f.drain(&discord).await;
            let pending = std::mem::take(&mut *discord.pending_deliveries.lock());
            for late in pending {
                late.apply(&f.db).await;
            }
            assert_eq!(f.status(&job).await.state, "succeeded", "{label}");
            let rows = f.bans(10).await;
            assert_eq!(rows.len(), 1, "{label}");
            assert!(
                rows[0].active && rows[0].moderator_id == Some(42),
                "{label}"
            );
            let (expires_at, bound) = f.ban_expiry(rows[0].id).await;
            assert!(
                (before + 1800..=now() + 1800).contains(&expires_at.unwrap()),
                "{label}"
            );
            assert_eq!(bound, job.enrollment_id, "{label}");
            let due = f
                .next_expiry(now() + 1801)
                .await
                .expect("timed ban reaches expiry");
            assert_eq!(
                (due.id, Some(due.enrollment.id)),
                (rows[0].id, bound),
                "{label}"
            );
        }
    }
}

#[tokio::test]
async fn queued_ban_holds_the_command_ban_slot_through_dispatch_and_completion() {
    struct CommandDuringBan<'a>(&'a crate::state::BotState, Mutex<Vec<bool>>);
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
                self.0,
                guild as u64,
                user as u64,
            ) {
                Ok(_command) => {
                    let enrollment = db::guild_enrollment(&self.0.db, guild).await.unwrap();
                    crate::commands::behaviors::continue_present_command_ban(
                        self.0,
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
            self.1.lock().push(ran);
            Outcome::succeeded("banned")
        }
    }

    let f = Fixture::new();
    let refused = f.enqueue(10, "refused", ban(99, None)).await;
    let app = f.app();
    app.tenant.activate(f.enrollment(10).await).await.unwrap();
    let discord = CommandDuringBan(&app, Default::default());

    let command = crate::member_directory::begin_command_ban_in_progress(&app, 10, 99).unwrap();
    f.drain_state(&app, &discord).await;
    drop(command);
    assert!(discord.1.lock().is_empty());
    f.assert_persisted(&refused, "failed", Some("ban_in_progress"), "slot-busy")
        .await;
    assert!(f.bans(10).await.is_empty());

    let job = f.enqueue(10, "timed", ban(99, Some(30))).await;
    let before = now();
    f.drain_state(&app, &discord).await;
    assert_eq!(*discord.1.lock(), vec![false]);
    assert_eq!(f.status(&job).await.state, "succeeded");
    let rows = f.bans(10).await;
    assert_eq!(rows.len(), 1);
    assert!(rows[0].active && rows[0].moderator_id == Some(42));
    let due = f
        .next_expiry(now() + 1801)
        .await
        .expect("timed ban keeps deadline");
    assert_eq!(due.id, rows[0].id);
    assert!(before + 1800 <= due.expires_at);
    drop(crate::member_directory::begin_command_ban_in_progress(&app, 10, 99).unwrap());
}

#[tokio::test]
async fn queued_ban_late_echo_recovers_after_receipt_pruning_and_never_replays() {
    let f = Fixture::new();
    let job = f.enqueue(10, "late-echo-replay", ban(99, Some(30))).await;
    let discord = MockDiscord {
        ban_race: Some((
            f.db.clone(),
            job.clone(),
            vec![BanRace::Unban, BanRace::EchoObserved],
        )),
        forbid_unban: true,
        ..Default::default()
    };
    let before = now();
    f.drain(&discord).await;
    assert_eq!(f.status(&job).await.state, "succeeded");
    assert!(!f.bans(10).await[0].active);
    let LateDelivery::Observed(echo) = std::mem::take(&mut *discord.pending_deliveries.lock())
        .into_iter()
        .next()
        .unwrap()
    else {
        panic!("expected unsaved echo")
    };
    let observed_at = echo.observed_at.clone();
    assert_eq!(
        db::prune_bot_action_history(&f.db, now() + 8 * 86400, Limits::default())
            .await
            .unwrap(),
        1
    );
    let saved = db::save_gateway_ban_delivery(&f.db, *echo).await.unwrap();
    let rows = f.bans(10).await;
    assert_eq!(rows.len(), 1);
    assert!(rows[0].active && rows[0].created_at == observed_at);
    let due = f.next_expiry(now() + 1801).await.unwrap();
    assert_eq!(due.id, rows[0].id);
    assert!((before + 1800..=now() + 1800).contains(&f.ban_expiry(due.id).await.0.unwrap()));
    assert_eq!(f.count_events(10, "member_ban").await, 1);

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
    let unban_id = gateway_delivery(
        &f.db,
        "after-recovery".into(),
        db::GatewayBanPayload::Unban { suppressed: false },
    )
    .await;
    db::apply_gateway_ban_delivery(&f.db, unban_id)
        .await
        .unwrap();
    let replay =
        gateway_delivery(&f.db, "owned-redelivery".into(), gateway_ban(Some(job.id))).await;
    db::apply_gateway_ban_delivery(&f.db, replay).await.unwrap();
    let rows = f.bans(10).await;
    assert_eq!(rows.len(), 1);
    assert!(!rows[0].active && rows[0].created_at == observed_at);
    assert!(f.next_expiry(now() + 1801).await.is_none());
}

#[tokio::test]
async fn queued_ban_late_echo_preserves_a_consumed_deadline_and_its_dispatch() {
    let core = CoreTemplate::new();
    let limits = WorkerLimits::default();
    for echo_before_dispatch in [false, true] {
        let f = Fixture::from_core(&core);
        let job = f.enqueue(10, "consumed-late-echo", ban(99, Some(30))).await;
        let ban_discord = MockDiscord {
            ban_race: Some((f.db.clone(), job.clone(), vec![BanRace::EchoObserved])),
            forbid_unban: true,
            ..Default::default()
        };
        f.drain(&ban_discord).await;
        let claimed = f.next_expiry(now() + 1801).await.unwrap();
        assert!(db::claim_expired_ban(&f.db, &claimed).await.unwrap());
        let late = std::mem::take(&mut *ban_discord.pending_deliveries.lock())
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
                db::ExpiredBanState::Current
            );
            dispatch_expired_ban(&f.db, None, &discord, ConsumedExpiry(claimed), &limits)
                .await
                .unwrap();
        } else {
            dispatch_expired_ban(&f.db, None, &discord, ConsumedExpiry(claimed), &limits)
                .await
                .unwrap();
            late.apply(&f.db).await;
        }
        f.expire(None, &discord, now() + 1801).await;
        assert_eq!(discord.calls(), 1, "echo_before={echo_before_dispatch}");
        assert!(f.next_expiry(now() + 1801).await.is_none());
    }
}

#[tokio::test]
async fn queued_ban_completion_replaces_a_ban_recorded_before_its_request() {
    let f = Fixture::new();
    f.exec_batch(
        "INSERT INTO bans(guild_id,user_id,moderator_id,reason,created_at,active)
         VALUES(10,99,7,'older','2020-01-01T00:00:00+00:00',1)",
    )
    .await;
    let job = f.enqueue(10, "older", ban(99, Some(30))).await;
    f.drain(&MockDiscord {
        forbid_unban: true,
        ..Default::default()
    })
    .await;
    assert_eq!(f.status(&job).await.state, "succeeded");
    let rows = f.bans(10).await;
    assert_eq!(rows.len(), 2);
    assert!(rows[0].active && rows[0].moderator_id == Some(42) && !rows[1].active);
    assert!(f.ban_expiry(rows[0].id).await.0.is_some());
}

#[test]
fn ban_refusal_follows_the_ban_command_and_discord_role_hierarchy() {
    use serenity::model::guild::{Member, Role};
    use serenity::model::id::RoleId;
    let mut guild = fixture_partial_guild();
    for (id, position, permissions) in [
        (30, 30, Permissions::BAN_MEMBERS),
        (20, 20, Permissions::BAN_MEMBERS),
        (15, 15, Permissions::empty()),
        (10, 10, Permissions::empty()),
        (29, 30, Permissions::empty()),
        (31, 30, Permissions::empty()),
        (19, 20, Permissions::empty()),
        (21, 20, Permissions::empty()),
    ] {
        let mut role = Role::default();
        role.id = RoleId::new(id);
        role.position = position;
        role.permissions = permissions;
        guild.roles.insert(role.id, role);
    }
    let member = |id: u64, roles: &[u64]| {
        let mut m = Member::default();
        m.user.id = UserId::new(id);
        m.roles = roles.iter().map(|r| RoleId::new(*r)).collect();
        m
    };
    let check = |bot_r: &[u64], actor: (u64, &[u64]), target: Option<(u64, &[u64])>, user: i64| {
        let b = member(1, bot_r);
        let a = member(actor.0, actor.1);
        let t = target.map(|(id, r)| member(id, r));
        ban_refusal(&guild, &b, &a, t.as_ref(), user)
    };
    assert_eq!(check(&[30], (42, &[20]), Some((99, &[10])), 99), None);
    assert_eq!(check(&[30], (42, &[20]), None, 99), None);
    assert_eq!(
        check(&[30], (42, &[20]), Some((11, &[])), 11),
        Some("cannot_ban_owner")
    );
    assert_eq!(
        check(&[30], (42, &[20]), Some((1, &[30])), 1),
        Some("cannot_ban_bot")
    );
    assert_eq!(
        check(&[15], (42, &[20]), Some((99, &[10])), 99),
        Some("bot_missing_ban_permission")
    );
    assert_eq!(
        check(&[30], (42, &[20]), Some((99, &[20])), 99),
        Some("target_role_not_below_moderator")
    );
    assert_eq!(
        check(&[30], (42, &[15]), Some((99, &[20])), 99),
        Some("target_role_not_below_moderator")
    );
    assert_eq!(check(&[30], (11, &[]), Some((99, &[20])), 99), None);
    assert_eq!(
        check(&[30], (11, &[]), Some((99, &[30])), 99),
        Some("target_role_not_below_bot")
    );
    assert_eq!(check(&[30], (42, &[20]), Some((99, &[21])), 99), None);
    assert_eq!(
        check(&[30], (42, &[20]), Some((99, &[19])), 99),
        Some("target_role_not_below_moderator")
    );
    assert_eq!(check(&[30], (11, &[]), Some((99, &[31])), 99), None);
    assert_eq!(
        check(&[30], (11, &[]), Some((99, &[29])), 99),
        Some("target_role_not_below_bot")
    );

    for (status, code, expected) in [
        (403, 50013, Outcome::failed("bot_missing_permissions")),
        (404, 10013, Outcome::failed("unknown_user")),
        (400, 0, Outcome::failed("discord_rejected")),
        (500, 0, Outcome::uncertain("discord_outcome_unknown")),
    ] {
        assert_eq!(
            classify_ban_response(status, code),
            expected,
            "{status}/{code}"
        );
    }
}

#[tokio::test]
async fn queued_ban_checks_discord_lookup_and_timeout_responses() {
    use hyper::service::{make_service_fn, service_fn};
    use hyper::{Body, Method, Request, Response, Server};
    use serde_json::{json, to_value};
    use serenity::model::guild::{Guild, Member, Role};
    use serenity::model::id::RoleId;
    use std::convert::Infallible;

    struct ServerState {
        replies: [serde_json::Value; 5],
        requests: Mutex<Vec<(Method, String)>>,
        may_ban: AtomicBool,
        has_rejoined: AtomicBool,
        demote_during_check: AtomicBool,
    }

    let f = Fixture::new();
    let joined_at = serenity::model::Timestamp::parse("2026-01-01T00:00:00Z").unwrap();
    db::enroll_guild(&f.db, 10, joined_at.timestamp_nanos_opt().unwrap())
        .await
        .unwrap();
    let member = |id: u64, roles: &[u64], joined| {
        let mut m = Member::default();
        m.user.id = UserId::new(id);
        m.roles = roles.iter().map(|r| RoleId::new(*r)).collect();
        m.joined_at = joined;
        to_value(m).unwrap()
    };
    let mut guild = Guild::default();
    guild.id = GuildId::new(10);
    guild.owner_id = UserId::new(11);
    for (pos, perms) in [
        (20, Permissions::BAN_MEMBERS),
        (25, Permissions::empty()),
        (27, Permissions::BAN_MEMBERS),
        (30, Permissions::BAN_MEMBERS),
    ] {
        let mut role = Role::default();
        role.id = RoleId::new(u64::from(pos));
        role.permissions = perms;
        role.position = pos;
        guild.roles.insert(role.id, role);
    }

    let state = Arc::new(ServerState {
        replies: [
            to_value(guild).unwrap(),
            member(7, &[30], Some(joined_at)),
            member(42, &[20], None),
            member(98, &[], None),
            member(99, &[25], None),
        ],
        requests: Mutex::new(Vec::new()),
        may_ban: AtomicBool::new(true),
        has_rejoined: AtomicBool::new(false),
        demote_during_check: AtomicBool::new(false),
    });
    let srv_state = Arc::clone(&state);
    let server = Server::bind(&([127, 0, 0, 1], 0).into());
    let http = serenity::http::HttpBuilder::new("fixture")
        .proxy(format!("http://{}", server.local_addr()))
        .ratelimiter_disabled(true)
        .build();
    let server = tokio::spawn(server.serve(make_service_fn(move |_| {
        let st = Arc::clone(&srv_state);
        async move {
            Ok::<_, Infallible>(service_fn(move |req: Request<Body>| {
                let path = req.uri().path();
                st.requests
                    .lock()
                    .push((req.method().clone(), path.to_owned()));
                let (status, body) = match (req.method(), path) {
                    (&Method::GET, "/api/v10/guilds/10") => (200, st.replies[0].clone()),
                    (&Method::GET, "/api/v10/guilds/10/members/7") => (200, st.replies[1].clone()),
                    (&Method::GET, "/api/v10/guilds/10/members/42") => {
                        let mut actor = st.replies[2].clone();
                        if !st.may_ban.load(Ordering::SeqCst) {
                            actor["roles"] = json!([]);
                        } else if st.demote_during_check.load(Ordering::SeqCst) {
                            let bot_reads = st
                                .requests
                                .lock()
                                .iter()
                                .filter(|(m, p)| {
                                    *m == Method::GET && p == "/api/v10/guilds/10/members/7"
                                })
                                .count();
                            if bot_reads < 2 {
                                actor["roles"] = json!(["27"]);
                            }
                        }
                        (200, actor)
                    }
                    (&Method::GET, "/api/v10/guilds/10/members/98") => (200, st.replies[3].clone()),
                    (&Method::GET, "/api/v10/guilds/10/members/99")
                        if st.has_rejoined.load(Ordering::SeqCst) =>
                    {
                        (200, st.replies[4].clone())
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
                        (400, json!({"code": 0, "message": "Bad request"}))
                    }
                    (&Method::PUT, _) => (408, json!({"code": 0, "message": "Request Timeout"})),
                    _ => panic!("unexpected Discord request: {} {path}", req.method()),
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

    let cases = [
        (
            "present",
            98,
            false,
            true,
            "uncertain",
            "discord_outcome_unknown",
        ),
        ("absent", 99, false, true, "failed", "discord_rejected"),
        (
            "rejoined",
            99,
            true,
            true,
            "failed",
            "target_role_not_below_moderator",
        ),
        (
            "demoted",
            99,
            true,
            true,
            "failed",
            "target_role_not_below_moderator",
        ),
        ("unknown-user", 100, false, true, "failed", "unknown_user"),
        (
            "rate-limited",
            101,
            false,
            true,
            "failed",
            "ban_check_unavailable",
        ),
        (
            "unavailable",
            102,
            false,
            true,
            "failed",
            "ban_check_unavailable",
        ),
        ("revoked", 103, false, false, "failed", "permission_revoked"),
    ];
    for (label, target, rejoined, authorized, exp_state, exp_code) in cases {
        state.has_rejoined.store(rejoined, Ordering::SeqCst);
        state.may_ban.store(authorized, Ordering::SeqCst);
        state
            .demote_during_check
            .store(label == "demoted", Ordering::SeqCst);
        let action = Action::Ban {
            user_id: target,
            reason: "fixture".into(),
            delete_message_days: 0,
            duration_minutes: None,
        };
        let job = f.enqueue_at(10, &f.request_key(label), action, now()).await;
        f.drain(&discord).await;
        f.assert_persisted(&job, exp_state, Some(exp_code), label)
            .await;
        let recorded = std::mem::take(&mut *state.requests.lock());
        for path in ["/api/v10/guilds/10", "/api/v10/guilds/10/members/42"] {
            assert_eq!(
                recorded
                    .iter()
                    .filter(|(m, h)| *m == Method::GET && h == path)
                    .count(),
                1,
                "{label} must read {path} once"
            );
        }
        let mutations: Vec<_> = recorded
            .iter()
            .filter(|(m, _)| *m == Method::PUT)
            .map(|(_, p)| p.as_str())
            .collect();
        if matches!(exp_code, "discord_outcome_unknown" | "discord_rejected") {
            assert_eq!(mutations, [format!("/api/v10/guilds/10/bans/{target}")]);
        } else {
            assert!(mutations.is_empty(), "{label} should not dispatch");
        }
    }
    let admission = now() - 1000;
    let expired = f
        .enqueue_at(
            10,
            &format!("{admission}_expired-ban"),
            ban(104, None),
            admission,
        )
        .await;
    f.drain(&discord).await;
    assert_eq!(f.status(&expired).await.state, "expired");
    assert!(state.requests.lock().is_empty());
    assert!(f.bans(10).await.is_empty());
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn action_execute_span_records_ids_and_kind_without_leaking_reason() {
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
            if let Some((_, fields)) = self.0.lock().get_mut((span.into_u64() - 1) as usize) {
                fields.extend(rec.0);
            }
        }
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn event(&self, _: &tracing::Event<'_>) {}
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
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
    let claim = f.claim().await;
    let collector = SpanCollector::default();
    execute(
        &f.db,
        &MockDiscord::default(),
        &claim,
        &WorkerLimits::default(),
    )
    .with_subscriber(tracing::Dispatch::new(collector.clone()))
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
