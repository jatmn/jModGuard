use super::*;
use crate::bot_actions::Limits;
use crate::db::{SqlExecutor, params};
use crate::logging::CoreTemplate;
use parking_lot::Mutex;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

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

    fn probed(core: &CoreTemplate) -> (Self, Arc<db::StartupProbe>) {
        let probe = Arc::new(db::StartupProbe::default());
        let f = {
            let _probe = db::enter_startup_probe(Some(probe.clone()));
            Self::from_core(core)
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

    async fn expire(&self, app: &crate::state::BotState, discord: &impl DiscordActions, at: i64) {
        expire_bans(&self.db, Some(app), discord, at, &WorkerLimits::default())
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

/// Gateway events that arrive while Discord handles a queued ban.
#[derive(Clone, Copy, Debug)]
enum BanRace {
    Echo,
    Unban,
    Reban,
}

impl BanRace {
    async fn run(self, db: &Db, job: &BotAction, n: usize) {
        let operation_id = matches!(self, Self::Echo).then(|| job.id.clone());
        let payload = match self {
            Self::Unban => db::GatewayBanPayload::Unban { suppressed: false },
            Self::Echo | Self::Reban => db::GatewayBanPayload::Ban {
                user_name: "target".into(),
                user_display_name: None,
                owned_by_bot: operation_id.is_some(),
                operation_id,
                member_was_banned: true,
                pending_audits: Vec::new(),
                overlapping_deliveries: Vec::new(),
                audit_after_ms: 0,
            },
        };
        let delivery = db::GatewayBanDelivery {
            id: format!("{}-{n}", job.id),
            enrollment: db::guild_enrollment(db, 10).await.unwrap().unwrap(),
            user_id: 99,
            observed_at: chrono::Utc::now().to_rfc3339(),
            payload,
            case: None,
        };
        let saved = db::save_gateway_ban_delivery(db, delivery).await.unwrap();
        db::apply_gateway_ban_delivery(db, saved.id).await.unwrap();
    }
}

#[derive(Default)]
struct MockDiscord {
    denied_check: Option<&'static str>,
    calls: AtomicUsize,
    unbans: Mutex<Vec<(i64, i64)>>,
    live_joined_at_ns: Option<i64>,
    /// When set, only these guilds answer a membership check. The rest hang.
    answering: Option<Vec<i64>>,
    checks: Mutex<Vec<i64>>,
    /// Records during each unban whether a command could take the ban slot.
    slot_probe: Option<Arc<crate::state::BotState>>,
    slot_free: Mutex<Vec<bool>>,
    ban_race: Option<(Db, BotAction, &'static [BanRace])>,
}

impl MockDiscord {
    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[serenity::async_trait]
impl DiscordActions for MockDiscord {
    async fn membership_matches(&self, _: &BotAction) -> Result<bool> {
        Ok(self.denied_check != Some("bot_membership_changed"))
    }
    async fn guild_joined_at_ns(&self, guild: i64) -> Result<Option<i64>> {
        self.checks.lock().push(guild);
        if self.answering.as_ref().is_some_and(|g| !g.contains(&guild)) {
            std::future::pending::<()>().await;
        }
        Ok(self.live_joined_at_ns.or(Some(1)))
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
    async fn unban(&self, guild: i64, user: i64, _: &str) -> Outcome {
        if let Some(app) = &self.slot_probe {
            let slot = crate::member_directory::begin_command_ban_in_progress(
                app,
                guild as u64,
                user as u64,
            );
            self.slot_free.lock().push(slot.is_ok());
        }
        self.unbans.lock().push((guild, user));
        self.calls.fetch_add(1, Ordering::SeqCst);
        Outcome::succeeded("unbanned")
    }
    async fn ban_refusal(&self, _: &BotAction, _: i64) -> Result<Option<&'static str>> {
        Ok(None)
    }
    async fn ban(&self, _: i64, _: i64, _: u8, _: &str) -> Outcome {
        if let Some((db, job, race)) = &self.ban_race {
            for (n, event) in race.iter().enumerate() {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                event.run(db, job, n).await;
            }
        }
        Outcome::succeeded("banned")
    }
}

#[tokio::test]
async fn stale_action_advisory_opens_no_primary_write_transaction() {
    let core = CoreTemplate::new();
    for fenced_overdue in [false, true] {
        let (primary, probe) = Fixture::probed(&core);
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
    let run = async |discord: &MockDiscord, until: i64, guild: i64| {
        while clock() < until {
            let at = clock();
            f.expire(&app, discord, at).await;
            if discord.unbans.lock().contains(&(guild, 20)) {
                return Some(at);
            }
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
        None
    };
    let answering = |guilds: &[i64]| MockDiscord {
        answering: Some(guilds.to_vec()),
        ..Default::default()
    };
    let discord = answering(&[healthy]);
    assert_eq!(run(&discord, steady, healthy).await, None);
    let checks = std::mem::take(&mut *discord.checks.lock());
    for guild in &failing {
        assert!(checks.contains(guild), "guild {guild} never checked");
    }
    let poll = clock();
    assert_eq!(run(&discord, steady + 60, healthy).await, Some(poll));

    let discord = answering(&[healthy, recovered]);
    let bound = clock()
        + EXPIRY_CHECK_RETRY_MAX_SECS
        + i64::try_from(failing.len()).unwrap() * i64::from(limits.request_timeout_secs);
    assert!(run(&discord, bound, recovered).await.is_some());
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
async fn queued_ban_completion_keeps_a_later_unban_or_ban() {
    use BanRace::*;
    let core = CoreTemplate::new();
    // Which ban is active in the end: the queued one, the later one, or none.
    let cases: [(&'static [BanRace], Option<bool>); 4] = [
        (&[Echo], Some(true)),
        (&[Unban, Echo], Some(true)),
        (&[Echo, Unban], None),
        (&[Echo, Unban, Reban], Some(false)),
    ];
    for (race, queued_active) in cases {
        let f = Fixture::from_core(&core);
        let job = f.enqueue(10, "race", ban(99, Some(30))).await;
        let discord = MockDiscord {
            ban_race: Some((f.db.clone(), job.clone(), race)),
            ..Default::default()
        };
        let before = now();
        f.drain(&discord).await;

        assert_eq!(f.status(&job).await.state, "succeeded", "{race:?}");
        assert_eq!(discord.calls(), 0, "{race:?}: no unban is sent");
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
        assert_eq!(audited, 1, "{race:?}");
        let rows = f.ban_rows().await;
        let (mine, other): (Vec<_>, Vec<_>) =
            rows.iter().partition(|r| r.0.as_ref() == Some(&job.id));
        let [(_, active, moderator, deadline)] = mine[..] else {
            panic!("{race:?}: {rows:?}");
        };
        assert_eq!(*active, queued_active == Some(true), "{race:?}: {rows:?}");
        assert_eq!(*moderator, Some(42), "{race:?}: {rows:?}");
        let due = before + 1800..=now() + 1800;
        assert_eq!(
            deadline.is_some_and(|at| due.contains(&at)),
            *active,
            "{race:?}: {rows:?}"
        );
        assert!(*active || deadline.is_none(), "{race:?}: {rows:?}");
        let next = f.next_expiry(i64::MAX).await;
        assert_eq!(
            next.map(|ban| (Some(ban.expires_at), Some(ban.enrollment.id))),
            active.then(|| (*deadline, job.enrollment_id.clone())),
            "{race:?}"
        );
        let later: Vec<_> = other.iter().filter(|r| r.1).collect();
        assert_eq!(later.len(), usize::from(queued_active == Some(false)));
        assert!(later.iter().all(|r| r.3.is_none()), "{race:?}: {rows:?}");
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
    let f = Fixture::new();
    let app = f.app();
    f.seed_timed_bans_on(&app, 10, &[20], 100).await;
    let discord = MockDiscord {
        slot_probe: Some(Arc::clone(&app)),
        ..Default::default()
    };

    let command = crate::member_directory::begin_command_ban_in_progress(&app, 10, 20).unwrap();
    f.expire(&app, &discord, 100).await;
    assert_eq!(discord.calls(), 0);
    assert!(f.next_expiry(100).await.is_some());
    drop(command);

    f.expire(&app, &discord, 100).await;
    assert_eq!(*discord.slot_free.lock(), vec![false]);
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
