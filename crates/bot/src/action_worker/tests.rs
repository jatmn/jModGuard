use super::*;
use crate::bot_actions::Limits;
use crate::db::guild_data::{MemberBanSnapshot, MemberVerification};
use crate::db::{SqlExecutor, params};
use crate::logging::CoreTemplate;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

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

    async fn drain(&self, discord: &impl DiscordActions) {
        drain(&self.db, discord, &WorkerLimits::default())
            .await
            .unwrap();
    }

    async fn drain_state(&self, app: &crate::state::BotState, discord: &impl DiscordActions) {
        drain_with_state(app, discord, &WorkerLimits::default())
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

struct MockDiscord {
    denied_check: Option<&'static str>,
    forbid_unban: bool,
    outcome: Outcome,
    calls: AtomicUsize,
    unbans: Mutex<Vec<(i64, i64, String)>>,
    live_joined_at_ns: Option<i64>,
    ban_race: Option<(Db, BotAction, Vec<BanRace>)>,
    pending_deliveries: Mutex<Vec<LateDelivery>>,
}

impl MockDiscord {
    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl Default for MockDiscord {
    fn default() -> Self {
        Self {
            denied_check: None,
            forbid_unban: false,
            outcome: Outcome::succeeded("unbanned"),
            calls: AtomicUsize::new(0),
            unbans: Mutex::new(Vec::new()),
            live_joined_at_ns: Some(1),
            ban_race: None,
            pending_deliveries: Mutex::new(Vec::new()),
        }
    }
}

#[serenity::async_trait]
impl DiscordActions for MockDiscord {
    async fn membership_matches(&self, _: &BotAction) -> Result<bool> {
        Ok(self.denied_check != Some("bot_membership_changed"))
    }
    async fn guild_joined_at_ns(&self, _: i64) -> Result<Option<i64>> {
        Ok(self.live_joined_at_ns)
    }
    async fn authorized(&self, _: &BotAction) -> Result<bool> {
        anyhow::ensure!(
            self.denied_check != Some("permission_check_unavailable"),
            "no reply"
        );
        Ok(self.denied_check != Some("permission_revoked"))
    }
    async fn valid_log_channel(&self, _: i64, _: i64) -> Result<bool> {
        Ok(true)
    }
    async fn unban(&self, guild: i64, user: i64, reason: &str) -> Outcome {
        assert!(!self.forbid_unban, "unexpected unban");
        self.unbans.lock().push((guild, user, reason.to_owned()));
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.outcome
    }
    async fn ban_refusal(&self, _: &BotAction, _: i64) -> Result<Option<&'static str>> {
        Ok(None)
    }
    async fn ban(&self, _: i64, _: i64, _: u8, _: &str) -> Outcome {
        if let Some((db, job, race)) = &self.ban_race {
            for (n, write) in race.iter().enumerate() {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                if let Some(saved) = write.run(db, job, n).await {
                    self.pending_deliveries.lock().push(saved);
                }
            }
        }
        Outcome::succeeded("banned")
    }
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
    f.assert_status(&refused, "failed", Some("ban_in_progress"), "slot-busy")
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
async fn a_denied_or_unavailable_check_never_dispatches() {
    let core = CoreTemplate::new();
    for outcome in [
        "permission_revoked",
        "permission_check_unavailable",
        "bot_membership_changed",
    ] {
        let f = Fixture::from_core(&core);
        let job = f.enqueue(10, outcome, unban(99)).await;
        let mock = MockDiscord {
            denied_check: Some(outcome),
            ..Default::default()
        };
        f.drain(&mock).await;
        assert_eq!(mock.calls(), 0, "{outcome}");
        f.assert_status(&job, "failed", Some(outcome), outcome)
            .await;
    }
}

#[tokio::test]
async fn a_claimed_action_is_sent_once_and_a_lost_receipt_does_not_resend_it() {
    let f = Fixture::new();
    f.enqueue(10, "copied", unban(99)).await;
    let claim = db::claim_bot_action(&f.db, now()).await.unwrap().unwrap();
    let mock = MockDiscord::default();
    let limits = WorkerLimits::default();
    let (a, b) = tokio::join!(
        execute(&f.db, &mock, &claim, &limits),
        execute(&f.db, &mock, &claim, &limits)
    );
    a.unwrap();
    b.unwrap();
    assert_eq!(mock.calls(), 1);

    f.db.with_conn(|conn| {
        conn.execute_batch_bounded(
            "CREATE TRIGGER reject_receipt BEFORE INSERT ON events
             BEGIN SELECT RAISE(ABORT,'injected receipt failure'); END",
            1024,
        )
    })
    .await
    .unwrap();
    let job = f.enqueue(10, "lost-receipt", unban(98)).await;
    f.drain(&mock).await;
    assert_eq!(f.status(&job).await.state, "running");
    let reclaimed = db::claim_bot_action(&f.db, job.expires_at).await.unwrap();
    assert!(reclaimed.is_none());
    f.assert_status(&job, "uncertain", Some("worker_outcome_unknown"), "expired")
        .await;
    assert_eq!(mock.calls(), 2);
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
async fn a_moderator_demoted_during_the_bot_lookup_cannot_ban() {
    use hyper::service::{make_service_fn, service_fn};
    use hyper::{Body, Request, Response, Server};
    use serenity::model::guild::{Guild, Member, Role};
    use serenity::model::id::RoleId;
    use std::convert::Infallible;

    let f = Fixture::new();
    let joined_at = serenity::model::Timestamp::parse("2026-01-01T00:00:00Z").unwrap();
    db::enroll_guild(&f.db, 10, joined_at.timestamp_nanos_opt().unwrap())
        .await
        .unwrap();
    let mut guild = Guild::default();
    guild.id = GuildId::new(10);
    guild.owner_id = UserId::new(11);
    // The target holds role 25: below role 27, above role 20.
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
    let guild = serde_json::to_string(&guild).unwrap();
    let requests = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen = Arc::clone(&requests);
    let server = Server::bind(&([127, 0, 0, 1], 0).into());
    let http = serenity::http::HttpBuilder::new("fixture")
        .proxy(format!("http://{}", server.local_addr()))
        .ratelimiter_disabled(true)
        .build();
    let server = tokio::spawn(server.serve(make_service_fn(move |_| {
        let (seen, guild) = (Arc::clone(&seen), guild.clone());
        async move {
            Ok::<_, Infallible>(service_fn(move |request: Request<Body>| {
                let route = format!("{} {}", request.method(), request.uri().path());
                let mut seen = seen.lock();
                seen.push(route.clone());
                let bot = "GET /api/v10/guilds/10/members/7";
                let member = |id: u64, role: u64| {
                    let mut member = Member::default();
                    member.user.id = UserId::new(id);
                    member.roles = vec![RoleId::new(role)];
                    member.joined_at = (id == 7).then_some(joined_at);
                    serde_json::to_string(&member).unwrap()
                };
                let (status, body) = match route.as_str() {
                    "GET /api/v10/guilds/10" => (200, guild.clone()),
                    "GET /api/v10/guilds/10/members/7" => (200, member(7, 30)),
                    // The moderator is demoted by the time of the second bot lookup.
                    "GET /api/v10/guilds/10/members/42" => {
                        let demoted = seen.iter().filter(|route| *route == bot).count() > 1;
                        (200, member(42, if demoted { 20 } else { 27 }))
                    }
                    "GET /api/v10/guilds/10/members/99" => (200, member(99, 25)),
                    _ => (400, r#"{"code":0,"message":"unexpected"}"#.into()),
                };
                std::future::ready(Ok::<_, Infallible>(
                    Response::builder()
                        .status(status)
                        .header("content-type", "application/json")
                        .body(Body::from(body))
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
    let job = f.enqueue(10, "demoted", ban(99, None)).await;
    f.drain(&discord).await;
    server.abort();
    f.assert_status(&job, "failed", Some("target_role_not_below_moderator"), "")
        .await;
    let requests = requests.lock();
    assert!(!requests.iter().any(|route| route.starts_with("PUT ")));
    for once in [
        "GET /api/v10/guilds/10",
        "GET /api/v10/guilds/10/members/42",
    ] {
        let reads = requests.iter().filter(|route| *route == once).count();
        assert_eq!(reads, 1, "{once}: {requests:?}");
    }
}
