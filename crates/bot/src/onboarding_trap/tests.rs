use super::*;
use crate::db::guild_data::{CaseAction, CaseOutcome};
use crate::handlers::Handler;
use hyper::service::{make_service_fn, service_fn};
use hyper::{Body, Method, Response, Server};
use serenity::all::{ChannelId, EventHandler, Guild, HttpBuilder, MessageId, Permissions, Role};
use std::convert::Infallible;
use std::future::poll_fn;
use std::pin::{Pin, pin};
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::Poll;

const GUILD: u64 = 10;
const TRAP_ROLE: u64 = 20;
const NEW_TRAP_ROLE: u64 = 23;
const MEMBER: u64 = 30;
const REMOVAL_ROLES: [u64; 4] = [25, 24, 26, 27];
const BOT_ROLE: u64 = 40;
const BOT_KICK_ROLE: u64 = 41;
const EXEMPT_ROLE: u64 = 29;
const FIXTURE_NOW_MS: i64 = 1_767_225_600_000;
const REASON: &str = "[Automod] Kicked for suspected bot (onboarding)";

fn member(id: u64, roles: &[u64], joined_at: Timestamp) -> Member {
    let mut member = Member::default();
    member.guild_id = GuildId::new(GUILD);
    member.user.id = UserId::new(id);
    member.user.name = "member".into();
    member.roles = roles.iter().copied().map(RoleId::new).collect();
    member.joined_at = Some(joined_at);
    member
}

fn update(member: &Member) -> GuildMemberUpdateEvent {
    serde_json::from_value(serde_json::json!({
        "guild_id": member.guild_id,
        "user": member.user,
        "roles": member.roles,
        "joined_at": member.joined_at,
    }))
    .unwrap()
}

fn guild(everyone: Permissions) -> Guild {
    let mut guild = Guild::default();
    guild.id = GuildId::new(GUILD);
    guild.owner_id = UserId::new(34);
    for (id, permissions) in [
        (GUILD, everyone),
        (TRAP_ROLE, Permissions::empty()),
        (21, Permissions::MANAGE_MESSAGES),
        (22, Permissions::ADMINISTRATOR),
        (NEW_TRAP_ROLE, Permissions::empty()),
        (24, Permissions::empty()),
        (25, Permissions::empty()),
        (26, Permissions::empty()),
        (27, Permissions::empty()),
        (EXEMPT_ROLE, Permissions::empty()),
        (
            BOT_ROLE,
            Permissions::MANAGE_ROLES | Permissions::KICK_MEMBERS,
        ),
        (BOT_KICK_ROLE, Permissions::KICK_MEMBERS),
    ] {
        let mut role = Role::default();
        role.id = RoleId::new(id);
        role.guild_id = guild.id;
        role.position = id as u16;
        role.managed = id == 26;
        role.permissions = permissions;
        guild.roles.insert(role.id, role);
    }
    guild
}

#[test]
fn join_window_includes_its_boundary_and_zero_checks_older_members() {
    let now = Timestamp::from_millis(Timestamp::now().timestamp_millis()).unwrap();
    let joined_at = Timestamp::from_millis(now.timestamp_millis() - 30 * 60 * 1000).unwrap();
    let member = member(MEMBER, &[TRAP_ROLE], joined_at);
    let event = RoleEvent {
        guild: member.guild_id,
        user: &member.user,
        display_name: member.display_name(),
        roles: &member.roles,
        old_roles: Some(&[]),
        joined_at,
    };
    let role = RoleId::new(TRAP_ROLE);
    let later = Timestamp::from_millis(now.timestamp_millis() + 1).unwrap();
    assert!(matches_role(&event, role, 30, now));
    assert!(!matches_role(&event, role, 30, later));
    assert!(matches_role(&event, role, 0, later));
    assert!(!matches_role(
        &event,
        role,
        0,
        Timestamp::from_millis(1).unwrap()
    ));
}

#[test]
fn saturated_replay_history_keeps_new_live_stays_eligible() {
    let recent = RecentMatches::default();
    let guild = GuildId::new(GUILD);
    let role = RoleId::new(TRAP_ROLE);
    let joined_at = Timestamp::now();
    let pending = (guild, UserId::new(MEMBER));
    let _in_flight = recent
        .claim(pending, joined_at, role, false, (0, 0))
        .unwrap();
    for dry in [true, false] {
        for index in 0..=MATCH_LIMIT {
            let subject = (guild, UserId::new(100 + index as u64));
            let claim = recent.claim(subject, joined_at, role, dry, (0, 0)).unwrap();
            assert!(claim.complete(dry, |_| true));
        }
    }
    assert!(
        recent
            .claim(pending, joined_at, role, false, (0, 0))
            .is_none()
    );
    let fresh = (GuildId::new(GUILD + 1), UserId::new(MEMBER));
    let claim = recent.claim(fresh, joined_at, role, false, (0, 0)).unwrap();
    assert!(claim.complete(false, |_| true));
    assert!(!claim.complete(false, |_| true));
}

#[test]
fn replay_history_pressure_keeps_other_guilds_recent_matches() {
    let recent = RecentMatches::default();
    let quiet = (GuildId::new(GUILD), UserId::new(MEMBER));
    let busy_guild = GuildId::new(GUILD + 1);
    let role = RoleId::new(TRAP_ROLE);
    let joined_at = Timestamp::from_millis(1).unwrap();

    for dry_run in [false, true] {
        let claim = recent
            .claim(quiet, joined_at, role, dry_run, (0, 0))
            .unwrap();
        assert!(claim.complete(dry_run, |_| true));
        drop(claim);

        for index in 0..MATCH_LIMIT {
            let subject = (busy_guild, UserId::new(100 + index as u64));
            let claim = recent
                .claim(subject, joined_at, role, dry_run, (0, 0))
                .unwrap();
            assert!(claim.complete(dry_run, |_| true));
        }

        assert!(
            recent
                .claim(quiet, joined_at, role, dry_run, (0, 0))
                .is_none()
        );
        let oldest_busy = (busy_guild, UserId::new(100));
        assert!(
            recent
                .claim(oldest_busy, joined_at, role, dry_run, (0, 0))
                .is_some()
        );
    }
}

#[test]
fn saturated_replay_history_lets_a_new_guild_retain_multiple_stays() {
    let recent = RecentMatches::default();
    let busy_guild = GuildId::new(GUILD);
    let fresh_guild = GuildId::new(GUILD + 1);
    let role = RoleId::new(TRAP_ROLE);
    let joined_at = Timestamp::from_millis(1).unwrap();

    for dry_run in [false, true] {
        for id in 100..100 + MATCH_LIMIT as u64 {
            let subject = (busy_guild, UserId::new(id));
            let claim = recent
                .claim(subject, joined_at, role, dry_run, (0, 0))
                .unwrap();
            assert!(claim.complete(dry_run, |_| true));
        }

        let fresh_subjects = [MEMBER, MEMBER + 1].map(|id| (fresh_guild, UserId::new(id)));
        for subject in fresh_subjects {
            let claim = recent
                .claim(subject, joined_at, role, dry_run, (0, 0))
                .unwrap();
            assert!(claim.complete(dry_run, |_| true));
        }
        for subject in fresh_subjects {
            assert!(
                recent
                    .claim(subject, joined_at, role, dry_run, (0, 0))
                    .is_none(),
                "both new stays should still reject replay"
            );
        }
    }
}

#[test]
fn invalidated_claim_cannot_complete_or_release_its_successor() {
    let recent = RecentMatches::default();
    let subject = (GuildId::new(GUILD), UserId::new(MEMBER));
    let role = RoleId::new(TRAP_ROLE);
    let joined_at = Timestamp::now();
    let first = recent
        .claim(subject, joined_at, role, false, (0, 0))
        .unwrap();
    assert!(
        recent
            .claim(subject, joined_at, role, false, (0, 0))
            .is_none()
    );
    recent.observe(subject.0, subject.1, Some((joined_at, &[])));
    let successor = recent
        .claim(subject, joined_at, role, false, (0, 0))
        .unwrap();

    assert!(!first.complete(false, |_| true));
    drop(first);
    assert!(
        recent
            .claim(subject, joined_at, role, false, (0, 0))
            .is_none()
    );
    assert!(successor.complete(false, |_| true));
    drop(successor);
    assert!(
        recent
            .claim(subject, joined_at, role, false, (0, 0))
            .is_none()
    );
}

async fn poll_once<F: Future>(mut future: Pin<&mut F>) -> Poll<F::Output> {
    poll_fn(|cx| Poll::Ready(future.as_mut().poll(cx))).await
}

#[tokio::test]
async fn repeated_replacements_cancel_stalled_preflights_and_only_latest_dispatches() {
    use std::cell::Cell;

    // Use one of the per-mode permits so each handoff hits the production cap.
    let recent = &RecentMatches {
        claims: Mutex::default(),
        preflights: std::array::from_fn(|_| Semaphore::new(1)),
    };
    let ready = &Semaphore::new(0);
    let lookup_count = &Cell::new(0);
    let subject = (GuildId::new(GUILD), UserId::new(MEMBER));
    let joined_at = Timestamp::now();
    let role = RoleId::new(TRAP_ROLE);
    let grant = |revision| async move {
        let claim = recent
            .claim(subject, joined_at, role, false, (0, revision))
            .unwrap();
        claim
            .preflight(async {
                lookup_count.set(lookup_count.get() + 1);
                let _response = ready.acquire().await.ok()?;
                claim.complete(false, |_| true).then_some(revision)
            })
            .await
    };
    let mut pending = Box::pin(grant(1));
    assert!(poll_once(pending.as_mut()).await.is_pending());
    assert_eq!(lookup_count.get(), 1);
    for revision in 2..=8 {
        let mut successor = Box::pin(grant(revision));
        assert!(poll_once(successor.as_mut()).await.is_pending());
        assert_eq!(
            lookup_count.get(),
            revision - 1,
            "obsolete lookup still owns the permit"
        );
        assert!(
            recent
                .claim(subject, joined_at, role, false, (0, revision - 1))
                .is_none()
        );
        assert_eq!(poll_once(pending.as_mut()).await, Poll::Ready(None));
        assert!(poll_once(successor.as_mut()).await.is_pending());
        assert_eq!(
            lookup_count.get(),
            revision,
            "latest lookup used the released permit"
        );
        pending = successor;
    }
    ready.add_permits(1);
    assert_eq!(pending.await, Some(8));
    assert!(
        recent
            .claim(subject, joined_at, role, false, (0, 9))
            .is_none()
    );
}

#[test]
fn committed_kick_keeps_same_stay_reserved_even_if_replay_history_is_evicted() {
    let recent = RecentMatches::default();
    let subject = (GuildId::new(GUILD), UserId::new(MEMBER));
    let joined_at = Timestamp::now();
    let claim = recent
        .claim(subject, joined_at, RoleId::new(TRAP_ROLE), false, (0, 1))
        .unwrap();
    assert!(claim.complete(false, |_| true));
    recent.claims.lock().history[0].evict_oldest(None);
    recent.observe(subject.0, subject.1, Some((joined_at, &[])));
    assert!(
        recent
            .claim(
                subject,
                joined_at,
                RoleId::new(NEW_TRAP_ROLE),
                false,
                (0, 2)
            )
            .is_none()
    );
}

struct Call {
    method: Method,
    path: String,
    body: String,
    audit_reason: String,
}

async fn advance_rest_clock(duration: Duration) {
    // Advance only after the loopback server receives a request.
    tokio::time::pause();
    tokio::time::advance(duration).await;
    tokio::time::resume();
}

#[derive(Default)]
struct DelayedCleanupLog {
    first_delete: Notify,
    release_delete: Notify,
    log_post: Notify,
    release_log: Notify,
    next_delete: Notify,
}

struct DiscordLookupChange {
    after_removal: bool,
    changed: AtomicBool,
    target_read: Notify,
    target_json: String,
    guild_json: String,
}

fn first_role_removal_attempted(calls: &Mutex<Vec<Call>>) -> bool {
    calls
        .lock()
        .iter()
        .any(|call| call.method == Method::DELETE && call.path.ends_with("/members/30/roles/25"))
}

async fn hold_core_connections(
    app: &BotState,
) -> Vec<(
    tokio::sync::oneshot::Sender<()>,
    tokio::task::JoinHandle<()>,
)> {
    let mut holders = Vec::new();
    for _ in 0..2 {
        let db = app.db.clone();
        let (held, acquired) = tokio::sync::oneshot::channel();
        let (release, resume) = tokio::sync::oneshot::channel::<()>();
        let holder = tokio::spawn(async move {
            db.with_conn(move |_| {
                held.send(()).unwrap();
                let _ = resume.blocking_recv();
                Ok(())
            })
            .await
            .unwrap();
        });
        acquired.await.unwrap();
        holders.push((release, holder));
    }
    holders
}

async fn gateway_case(
    member: Member,
    discord_member: Member,
    guild: Guild,
    event_kind: &str,
    minutes: u32,
    dry: bool,
    expected_kick: bool,
) {
    let path = std::env::temp_dir().join(format!(
        "onboarding_trap_{:032x}.db",
        rand::random::<u128>()
    ));
    let delayed_log =
        (event_kind == "cleanup slow delete log").then(|| Arc::new(DelayedCleanupLog::default()));
    let ungrouped = event_kind == "cleanup ungrouped" || delayed_log.is_some();
    let rejections = event_kind == "cleanup rejected destination";
    let remove_roles = event_kind.starts_with("role removal");
    let removal_paused = event_kind == "role removal promotion";
    let revoke_bot_kick = event_kind == "role removal bot lost kick";
    let owner_during_bot_lookup = event_kind == "role removal bot lookup new owner";
    let target_during_bot_lookup = matches!(
        event_kind,
        "role removal bot lookup rejoin"
            | "role removal bot lookup exempt role"
            | "role removal bot lookup target unavailable"
    );
    let target_unavailable = event_kind == "role removal bot lookup target unavailable";
    let target_during_guild_lookup = event_kind == "role removal guild lookup exempt role";
    let stalled_guild = event_kind == "role removal guild lookup stalled";
    let stalled_primary = event_kind == "role removal primary lookup stalled";
    let removal_cancelled =
        removal_paused || revoke_bot_kick || target_during_bot_lookup || target_during_guild_lookup;
    let removal_rejected = event_kind == "role removal partial";
    let bot_lookup_timeout = event_kind == "role removal bot lookup timeout";
    let bot_lookup_error = event_kind == "role removal bot lookup error";
    let bot_lookup_failed = bot_lookup_timeout || bot_lookup_error;
    let kick_timeout = event_kind == "cleanup kick timeout";
    let kick_server_error = event_kind == "cleanup kick server error";
    let kick_unconfirmed = kick_server_error || kick_timeout;
    let kick_late = event_kind == "cleanup late kick";
    let cleanup_late = event_kind == "cleanup late delete";
    let role_removal_late = event_kind == "role removal late confirmation";
    let case_fenced = event_kind == "cleanup kick case fenced";
    let handoff_change = event_kind.ends_with(" at handoff");
    let selection_changed = event_kind == "role removal selection at handoff";
    let removal_vetoed = selection_changed || event_kind == "role removal membership at handoff";
    let mut config = jmodguard::config::BotProcessConfig::default();
    if ungrouped {
        config.log.group_automod_cleanup_deletes = false;
    }
    if delayed_log.is_some() {
        config.log.discord_timeout_secs = 15;
    }
    let app = BotState::new(config, crate::db::Db::open(&path, 2).unwrap()).unwrap();
    assert!(
        crate::db::claim_active_bot(
            &app.db,
            app.activation.instance(),
            jmodguard::control::now_ms(),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
        .await
        .unwrap()
    );
    app.activation.mark_lock_held(true);
    app.activation.note_discord_connected();
    let enrollment = crate::db::enroll_guild(&app.db, GUILD as i64, 100)
        .await
        .unwrap()
        .unwrap();
    app.tenant.activate(enrollment.clone()).await.unwrap();
    let (store, scope) = app.tenant.live(enrollment).await.unwrap();
    let mut rule = crate::types::RULE_IDS
        .into_iter()
        .zip(crate::defaults::default_rules())
        .find(|(id, _)| *id == RULE_ID)
        .unwrap()
        .1;
    rule.enabled = event_kind != "disabled";
    rule.dry_run = dry;
    rule.params =
        serde_json::json!({ "role_id": TRAP_ROLE.to_string(), "join_window_minutes": minutes });
    if remove_roles {
        rule.params["remove_role_ids"] = serde_json::json!(REMOVAL_ROLES.map(|id| id.to_string()));
    }
    if event_kind == "role removal bot lookup exempt role" || target_during_guild_lookup {
        rule.whitelist_roles.push(EXEMPT_ROLE);
    }
    if event_kind.starts_with("cleanup") || event_kind == "role removal ordered" {
        if event_kind != "cleanup off" {
            rule.params["cleanup_window_minutes"] = serde_json::json!(5);
        }
        let now_ms = now().timestamp_millis();
        let joined_at_ms = member.joined_at.unwrap().timestamp_millis();
        for (guild, author, id, at_ms) in [
            (GUILD, MEMBER, 101, now_ms - 1_000),
            (GUILD, MEMBER, 102, joined_at_ms - 1),
            (GUILD, MEMBER, 103, now_ms - 301_000),
            (GUILD, MEMBER, 104, now_ms + 60_000),
            (GUILD, MEMBER + 1, 105, now_ms - 1_000),
            (GUILD + 1, MEMBER, 106, now_ms - 1_000),
        ] {
            app.recent_messages.remember(guild, author, 77, id, at_ms);
        }
        if rejections {
            for (channel, id) in [(78, 109), (78, 108), (77, 107)] {
                app.recent_messages
                    .remember(GUILD, MEMBER, channel, id, now_ms - 1_000);
            }
        }
        if delayed_log.is_some() || cleanup_late {
            app.recent_messages
                .remember(GUILD, MEMBER, 77, 110, now_ms - 1_000);
        }
    }
    crate::db::upsert_rule(&app.db, GUILD as i64, RULE_ID, &rule)
        .await
        .unwrap();
    for (event, channel) in [("member_kick", 70), ("automod", 71)] {
        crate::db::upsert_log_channel(&app.db, GUILD as i64, event, channel)
            .await
            .unwrap();
    }
    if ungrouped {
        crate::db::upsert_log_channel(&app.db, GUILD as i64, "automod_delete", 72)
            .await
            .unwrap();
    }
    app.invalidate_configs();

    let fenced = event_kind == "retry after fence";
    let fence = || async {
        use crate::db::SqlExecutor as _;
        let destination = scope.placement().store_id().as_str().to_owned();
        app.db
            .with_conn(move |conn| {
                conn.execute_bounded(
                    "INSERT INTO guild_write_fences(
                    guild_id,generation,phase,destination_store_id,destination_revision,created_at
                 ) VALUES(?1,?2,'freeze',?3,?2,unixepoch())",
                    crate::db::params![GUILD as i64, format!("{:032x}", 9_u128), destination],
                    64 * 1024,
                )?;
                Ok(())
            })
            .await
            .unwrap();
    };
    if fenced {
        fence().await;
    }
    let staff_veto = Arc::new(AtomicBool::new(event_kind == "retry after staff veto"));
    let server_staff_veto = staff_veto.clone();
    let mut staff_member = discord_member.clone();
    staff_member.roles.push(RoleId::new(21));
    let staff_json = serde_json::to_string(&staff_member).unwrap();

    let calls = Arc::new(Mutex::new(Vec::<Call>::new()));
    let captured = Arc::clone(&calls);
    let server = Server::bind(&([127, 0, 0, 1], 0).into());
    let http = Arc::new(
        HttpBuilder::new("fixture")
            .proxy(format!("http://{}", server.local_addr()))
            .ratelimiter_disabled(true)
            .build(),
    );
    let ctx = crate::commands::mod_reason_dm::fixture_context_for_dm_order_test(
        http,
        Arc::new(Cache::new()),
    )
    .await;
    let bot_id = ctx.cache.current_user().id;
    let bot_path = format!("/members/{bot_id}");
    let mut bot = self::member(bot_id.get(), &[BOT_ROLE], now());
    let bot_without_kick_json = revoke_bot_kick.then(|| {
        let json = serde_json::to_string(&bot).unwrap();
        bot.roles.push(RoleId::new(BOT_KICK_ROLE));
        json
    });
    let bot_json = serde_json::to_string(&bot).unwrap();
    let guild_json = serde_json::to_string(&guild).unwrap();
    let member_json = serde_json::to_string(&discord_member).unwrap();
    let rest_change = (owner_during_bot_lookup
        || target_during_bot_lookup
        || target_during_guild_lookup)
        .then(|| {
            let mut guild = guild.clone();
            let mut target = discord_member.clone();
            match event_kind {
                "role removal bot lookup new owner" => guild.owner_id = target.user.id,
                "role removal bot lookup rejoin" => target.joined_at = Some(now()),
                "role removal bot lookup exempt role" | "role removal guild lookup exempt role" => {
                    target.roles.push(RoleId::new(EXEMPT_ROLE));
                }
                "role removal bot lookup target unavailable" => {}
                _ => unreachable!(),
            }
            Arc::new(DiscordLookupChange {
                after_removal: target_during_bot_lookup,
                changed: AtomicBool::new(false),
                target_read: Notify::new(),
                target_json: serde_json::to_string(&target).unwrap(),
                guild_json: serde_json::to_string(&guild).unwrap(),
            })
        });
    let server_rest_change = rest_change.clone();
    let mut member_with_new_role = discord_member.clone();
    member_with_new_role.roles.push(RoleId::new(NEW_TRAP_ROLE));
    let member_with_new_role_json = serde_json::to_string(&member_with_new_role).unwrap();
    let new_role_granted = Arc::new(AtomicBool::new(false));
    let server_new_role_granted = Arc::clone(&new_role_granted);
    let change_cleanup_on_kick = matches!(
        event_kind,
        "cleanup disabled during kick"
            | "cleanup user exemption"
            | "cleanup role exemption"
            | "cleanup kick case fenced"
    );
    let pause = (event_kind.starts_with("during dispatch")
        || change_cleanup_on_kick
        || removal_paused
        || stalled_guild
        || stalled_primary)
        .then(|| {
            Arc::new((
                tokio::sync::Notify::new(),
                tokio::sync::Notify::new(),
                AtomicBool::new(true),
            ))
        });
    let server_pause = pause.clone();
    let server_delayed_log = delayed_log.clone();
    let server = tokio::spawn(server.serve(make_service_fn(move |_| {
        let captured = Arc::clone(&captured);
        let (guild_json, member_json) = (guild_json.clone(), member_json.clone());
        let (bot_path, bot_json) = (bot_path.clone(), bot_json.clone());
        let bot_without_kick_json = bot_without_kick_json.clone();
        let rest_change = server_rest_change.clone();
        let staff_json = staff_json.clone();
        let staff_veto = server_staff_veto.clone();
        let new_role_granted = Arc::clone(&server_new_role_granted);
        let member_with_new_role_json = member_with_new_role_json.clone();
        let pause = server_pause.clone();
        let delayed_log = server_delayed_log.clone();
        async move {
            Ok::<_, Infallible>(service_fn(move |request| {
                let captured = Arc::clone(&captured);
                let (guild_json, member_json) = (guild_json.clone(), member_json.clone());
                let (bot_path, bot_json) = (bot_path.clone(), bot_json.clone());
                let bot_without_kick_json = bot_without_kick_json.clone();
                let rest_change = rest_change.clone();
                let staff_json = staff_json.clone();
                let staff_veto = staff_veto.clone();
                let new_role_granted = Arc::clone(&new_role_granted);
                let member_with_new_role_json = member_with_new_role_json.clone();
                let pause = pause.clone();
                let delayed_log = delayed_log.clone();
                async move {
                    let (parts, body) = request.into_parts();
                    let body = hyper::body::to_bytes(body).await.unwrap();
                    let call = Call {
                        method: parts.method,
                        path: parts.uri.path().to_owned(),
                        body: String::from_utf8(body.to_vec()).unwrap(),
                        audit_reason: parts.headers.get("x-audit-log-reason")
                            .map(|value| value.to_str().unwrap().to_owned()).unwrap_or_default(),
                    };
                    let paused_method = if change_cleanup_on_kick || removal_paused { Method::DELETE } else { Method::GET };
                    let paused_path = if stalled_guild {
                        call.path.ends_with(&format!("/guilds/{GUILD}"))
                    } else {
                        call.path.contains("/members/")
                    };
                    if let Some(pause) = pause
                        && call.method == paused_method
                        && paused_path
                        && pause.2.swap(false, Ordering::Relaxed)
                    {
                        pause.0.notify_one();
                        pause.1.notified().await;
                    }
                    if let Some(delayed) = &delayed_log && call.method == Method::DELETE {
                        if call.path.ends_with("/channels/77/messages/110") {
                            delayed.first_delete.notify_one();
                            delayed.release_delete.notified().await;
                        } else if call.path.ends_with("/channels/77/messages/101") {
                            delayed.next_delete.notify_one();
                        }
                    }
                    let is_kick = call.method == Method::DELETE
                        && call.path.ends_with(&format!("/members/{MEMBER}"));
                    let (status, body) = match call.method {
                        Method::GET if call.path.ends_with(&bot_path) => {
                            let after_removal = first_role_removal_attempted(&captured);
                            if let Some(change) = &rest_change
                                && !target_during_guild_lookup
                                && change.after_removal == after_removal
                            {
                                if after_removal {
                                    // Let a concurrent target GET capture the old member before
                                    // changing the REST state. A sequenced lookup starts only
                                    // after the bot response and sees the changed member.
                                    let _ = tokio::time::timeout(
                                        Duration::from_secs(1), change.target_read.notified(),
                                    ).await;
                                }
                                change.changed.store(true, Ordering::Relaxed);
                            }
                            match (after_removal, bot_without_kick_json) {
                                (true, _) if bot_lookup_timeout => {
                                    advance_rest_clock(
                                        DISCORD_REST_TIMEOUT + Duration::from_secs(1),
                                    )
                                    .await;
                                    std::future::pending().await
                                }
                                (true, _) if bot_lookup_error || target_during_bot_lookup => (
                                    403, r#"{"code":50013,"message":"Missing Permissions"}"#.into(),
                                ),
                                (true, Some(json)) => (200, json),
                                _ => (200, bot_json),
                            }
                        }
                        Method::GET if target_unavailable && call.path.contains("/members/")
                            && rest_change.as_ref().is_some_and(|change| {
                                change.changed.load(Ordering::Relaxed)
                            }) => (404, r#"{"code":10007,"message":"Unknown Member"}"#.into()),
                        Method::GET if call.path.contains("/members/") => {
                            if kick_late {
                                advance_rest_clock(DISPATCH_EVIDENCE_WINDOW - Duration::from_secs(1)).await;
                            }
                            let body = if let Some(change) = &rest_change {
                                if change.changed.load(Ordering::Relaxed) {
                                    change.target_json.clone()
                                } else {
                                    if first_role_removal_attempted(&captured) {
                                        change.target_read.notify_one();
                                    }
                                    member_json
                                }
                            } else if staff_veto.load(Ordering::Relaxed) {
                                staff_json
                            } else if new_role_granted.load(Ordering::Relaxed) {
                                member_with_new_role_json
                            } else {
                                member_json
                            };
                            (200, body)
                        }
                        Method::GET => {
                            if target_during_guild_lookup
                                && first_role_removal_attempted(&captured)
                                && let Some(change) = &rest_change
                            {
                                let _ = tokio::time::timeout(
                                    Duration::from_secs(1), change.target_read.notified(),
                                ).await;
                                change.changed.store(true, Ordering::Relaxed);
                            }
                            let body = rest_change
                                .as_ref()
                                .filter(|change| change.changed.load(Ordering::Relaxed))
                                .map_or(guild_json, |change| change.guild_json.clone());
                            (200, body)
                        }
                        Method::DELETE if removal_rejected && call.path.ends_with("/roles/25") => (
                            403, r#"{"code":50013,"message":"Missing Permissions"}"#.into(),
                        ),
                        Method::DELETE if rejections && call.path.contains("/channels/78/messages/") => (
                            403, r#"{"code":50013,"message":"Missing Permissions"}"#.into(),
                        ),
                        Method::DELETE if rejections && call.path.ends_with("/channels/77/messages/107") => (
                            404, r#"{"code":10008,"message":"Unknown Message"}"#.into(),
                        ),
                        Method::DELETE if is_kick && kick_server_error => (
                            500, r#"{"code":0,"message":"Internal Server Error"}"#.into(),
                        ),
                        Method::DELETE => (204, String::new()),
                        Method::POST => (200, serde_json::json!({
                            "id": "91", "channel_id": "70",
                            "author": {"id": "1", "username": "fixture", "discriminator": "0", "avatar": null},
                            "content": "", "timestamp": "2026-01-01T00:00:00Z", "tts": false,
                            "mention_everyone": false, "mentions": [], "mention_roles": [],
                            "attachments": [], "embeds": [], "pinned": false, "type": 0
                        }).to_string()),
                        _ => (500, String::new()),
                    };
                    let park_log = call.method == Method::POST && call.path.ends_with("/channels/72/messages");
                    let late_role_removal = role_removal_late && call.method == Method::DELETE
                        && call.path.ends_with("/roles/25");
                    let cleanup_delay = if cleanup_late && call.method == Method::DELETE {
                        if call.path.ends_with("/channels/77/messages/110") {
                            Duration::from_secs(28)
                        } else if call.path.ends_with("/channels/77/messages/101") {
                            Duration::from_secs(3)
                        } else {
                            Duration::ZERO
                        }
                    } else {
                        Duration::ZERO
                    };
                    captured.lock().push(call);
                    if is_kick && kick_timeout {
                        advance_rest_clock(DISCORD_REST_TIMEOUT + Duration::from_secs(1)).await;
                        std::future::pending::<()>().await;
                    }
                    if (kick_late && is_kick) || late_role_removal {
                        advance_rest_clock(DISPATCH_EVIDENCE_WINDOW + Duration::from_secs(1)).await;
                    }
                    if !cleanup_delay.is_zero() {
                        advance_rest_clock(cleanup_delay).await;
                    }
                    if let Some(delayed) = &delayed_log && park_log {
                        delayed.log_post.notify_one();
                        delayed.release_log.notified().await;
                    }
                    Ok::<_, Infallible>(Response::builder()
                        .status(status).header("content-type", "application/json")
                        .body(Body::from(body)).unwrap())
                }
            }))
        }
    })));

    let handler = Handler {
        app: Arc::clone(&app),
    };
    let mut old = member.clone();
    if event_kind != "unchanged" {
        old.roles.clear();
    }
    if event_kind.starts_with("retry after ") {
        assert!(calls.lock().iter().all(|call| call.method == Method::GET));
        assert!(
            store
                .case_ids(scope.clone(), None, 10, crate::tenant::case_limits())
                .await
                .unwrap()
                .is_empty()
        );
        staff_veto.store(false, Ordering::Relaxed);
        if fenced {
            use crate::db::SqlExecutor as _;
            app.db
                .with_conn(|conn| {
                    conn.execute_bounded(
                        "DELETE FROM guild_write_fences WHERE guild_id=?1",
                        crate::db::params![GUILD as i64],
                        64 * 1024,
                    )?;
                    Ok(())
                })
                .await
                .unwrap();
        }
        handler
            .guild_member_update(ctx.clone(), None, None, update(&member))
            .await;
    }
    let mut changed_rule = rule.clone();
    if let Some(pause) = pause {
        let removed_before_claim =
            event_kind == "during dispatch: new trap role removed before claim";
        let trigger_finished = Notify::new();
        let refresh_entered = Arc::new(Notify::new());
        let trigger = REFRESH_RULE_ENTERED.scope(Arc::clone(&refresh_entered), async {
            handler
                .guild_member_update(ctx.clone(), None, None, update(&member))
                .await;
            trigger_finished.notify_one();
        });
        let contradict = async {
            let wait_for_request = if stalled_guild || stalled_primary {
                30
            } else {
                5
            };
            tokio::time::timeout(Duration::from_secs(wait_for_request), pause.0.notified())
                .await
                .unwrap();
            let mut latest = member.clone();
            match event_kind {
                "role removal guild lookup stalled" => {
                    advance_rest_clock(DISPATCH_EVIDENCE_WINDOW + Duration::from_secs(1)).await;
                    tokio::time::timeout(Duration::from_secs(15), trigger_finished.notified())
                        .await
                        .expect("stalled guild lookup must cancel dispatch");
                    return;
                }
                "role removal primary lookup stalled" => {
                    let holders = hold_core_connections(&app).await;
                    let refresh_wait = refresh_entered.notified();
                    tokio::pin!(refresh_wait);
                    refresh_wait.as_mut().enable();
                    pause.1.notify_one();
                    tokio::time::timeout(Duration::from_secs(5), refresh_wait)
                        .await
                        .expect("stalled primary did not reach rule refresh");
                    advance_rest_clock(DISPATCH_EVIDENCE_WINDOW + Duration::from_secs(1)).await;
                    let finished =
                        tokio::time::timeout(Duration::from_secs(15), trigger_finished.notified())
                            .await;
                    for (release, holder) in holders {
                        release.send(()).unwrap();
                        holder.await.unwrap();
                    }
                    finished.expect("stalled primary must cancel dispatch");
                    return;
                }
                "during dispatch: role removed" | "during dispatch: regrant" => {
                    latest.roles.clear()
                }
                "during dispatch: join window expired" => {
                    let expires_at_ms =
                        member.joined_at.unwrap().timestamp_millis() + i64::from(minutes) * 60_000;
                    FIXTURE_NOW.with(|now| {
                        now.set(Timestamp::from_millis(expires_at_ms + 1).unwrap());
                    });
                }
                "during dispatch: rejoined" => {
                    latest.joined_at = Some(Timestamp::now());
                    latest.roles.clear();
                }
                "during dispatch: promoted" | "role removal promotion" => {
                    latest.roles.push(RoleId::new(21))
                }
                "during dispatch: left" => {
                    handler
                        .guild_member_removal(
                            ctx.clone(),
                            member.guild_id,
                            member.user.clone(),
                            Some(member.clone()),
                        )
                        .await;
                }
                "during dispatch: disabled"
                | "during dispatch: dry run"
                | "during dispatch: new trap role"
                | "during dispatch: new trap role grant"
                | "during dispatch: new trap role removed before claim" => {
                    match event_kind {
                        "during dispatch: disabled" => changed_rule.enabled = false,
                        "during dispatch: dry run" => changed_rule.dry_run = true,
                        _ => {
                            changed_rule.params["role_id"] =
                                serde_json::json!(NEW_TRAP_ROLE.to_string());
                        }
                    }
                    changed_rule = db::compare_and_set_onboarding_trap(
                        &app.db,
                        GUILD as i64,
                        None,
                        &rule,
                        &changed_rule,
                    )
                    .await
                    .unwrap();
                    app.invalidate_configs();
                    if event_kind == "during dispatch: new trap role grant" || removed_before_claim
                    {
                        new_role_granted.store(true, Ordering::Relaxed);
                        latest.roles.push(RoleId::new(NEW_TRAP_ROLE));
                    }
                }
                "cleanup disabled during kick"
                | "cleanup user exemption"
                | "cleanup role exemption" => {
                    match event_kind {
                        "cleanup disabled during kick" => {
                            changed_rule.params["cleanup_window_minutes"] = serde_json::json!(0);
                        }
                        "cleanup user exemption" => changed_rule.whitelist_users.push(MEMBER),
                        _ => changed_rule.whitelist_roles.push(TRAP_ROLE),
                    }
                    db::compare_and_set_onboarding_trap(
                        &app.db,
                        GUILD as i64,
                        None,
                        &rule,
                        &changed_rule,
                    )
                    .await
                    .unwrap();
                }
                "cleanup kick case fenced" => fence().await,
                _ => unreachable!(),
            }
            if removed_before_claim {
                // Occupy both core connections so the grant and removal record
                // Gateway roles before either can enter trap matching.
                let holders = hold_core_connections(&app).await;
                assert!(ctx.cache.guild(member.guild_id).is_none());
                let mut grant = pin!(handler.guild_member_update(
                    ctx.clone(),
                    Some(member.clone()),
                    None,
                    update(&latest)
                ));
                assert!(poll_once(grant.as_mut()).await.is_pending());
                let mut removal = pin!(handler.guild_member_update(
                    ctx.clone(),
                    Some(latest.clone()),
                    None,
                    update(&member)
                ));
                assert!(poll_once(removal.as_mut()).await.is_pending());
                for (release, holder) in holders {
                    release.send(()).unwrap();
                    holder.await.unwrap();
                }
                tokio::join!(grant, removal);
                assert!(
                    calls
                        .lock()
                        .iter()
                        .any(|call| call.method == Method::GET && call.path.contains("/members/")),
                    "the delayed grant must reach the stale REST lookup"
                );
            } else if latest.roles != member.roles {
                handler
                    .guild_member_update(ctx.clone(), Some(member.clone()), None, update(&latest))
                    .await;
            }
            if event_kind == "during dispatch: regrant" {
                handler
                    .guild_member_update(ctx.clone(), Some(latest), None, update(&member))
                    .await;
            }
            if matches!(
                event_kind,
                "during dispatch: regrant" | "during dispatch: new trap role grant"
            ) {
                assert_eq!(
                    calls
                        .lock()
                        .iter()
                        .filter(|call| call.method == Method::DELETE)
                        .count(),
                    1,
                    "the qualifying grant must dispatch while the original lookup is still parked"
                );
                tokio::time::timeout(Duration::from_secs(5), trigger_finished.notified())
                    .await
                    .expect("the superseded handler must finish before the lookup is released");
            }
            pause.1.notify_one();
        };
        tokio::join!(trigger, contradict);
    } else if handoff_change {
        use crate::discord::with_delete_connect_hook;
        use std::sync::atomic::AtomicUsize;

        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let connect_count = AtomicUsize::new(0);
        let pause_at = usize::from(event_kind.starts_with("cleanup"));
        let hook = {
            let entered = Arc::clone(&entered);
            let release = Arc::clone(&release);
            Arc::new(move || {
                let entered = Arc::clone(&entered);
                let release = Arc::clone(&release);
                let index = connect_count.fetch_add(1, Ordering::Relaxed);
                Box::pin(async move {
                    if index == pause_at {
                        entered.notify_one();
                        release.notified().await;
                    }
                }) as Pin<Box<dyn Future<Output = ()> + Send>>
            })
        };
        let trigger = with_delete_connect_hook(
            hook,
            handler.guild_member_update(
                ctx.clone(),
                Some(old),
                Some(member.clone()),
                update(&member),
            ),
        );
        let change = async {
            tokio::time::timeout(Duration::from_secs(4), entered.notified())
                .await
                .expect("guarded DELETE must establish a connection");
            match event_kind {
                "kick fence at handoff" => fence().await,
                "kick cutoff at handoff" => app.activation.note_lease_lost(),
                "kick leave at handoff" => {
                    app.automod
                        .onboarding_matches
                        .observe(member.guild_id, member.user.id, None)
                }
                "role removal membership at handoff" => app.automod.onboarding_matches.observe(
                    member.guild_id,
                    member.user.id,
                    Some((member.joined_at.unwrap(), &[RoleId::new(TRAP_ROLE)])),
                ),
                "cleanup forget at handoff" => app.recent_messages.forget(GUILD, 77, 101),
                "cleanup rule at handoff" | "role removal selection at handoff" => {
                    if selection_changed {
                        changed_rule.params["remove_role_ids"] = serde_json::json!(["24"]);
                    } else {
                        changed_rule.params["cleanup_window_minutes"] = serde_json::json!(0);
                    }
                    db::compare_and_set_onboarding_trap(
                        &app.db,
                        GUILD as i64,
                        None,
                        &rule,
                        &changed_rule,
                    )
                    .await
                    .unwrap();
                }
                _ => unreachable!(),
            }
            release.notify_one();
        };
        tokio::join!(trigger, change);
    } else if let Some(delayed) = &delayed_log {
        let trigger = handler.guild_member_update(
            ctx.clone(),
            Some(old),
            Some(member.clone()),
            update(&member),
        );
        let echo = async {
            tokio::time::timeout(Duration::from_secs(5), delayed.first_delete.notified())
                .await
                .expect("the first DELETE must start");
            handler
                .message_delete(
                    ctx.clone(),
                    ChannelId::new(77),
                    MessageId::new(110),
                    Some(GuildId::new(GUILD)),
                )
                .await;
            delayed.release_delete.notify_one();
            tokio::time::timeout(Duration::from_secs(5), delayed.log_post.notified())
                .await
                .expect("REST completion must report the early Gateway echo");
            let next =
                tokio::time::timeout(Duration::from_secs(3), delayed.next_delete.notified()).await;
            delayed.release_log.notify_one();
            next.expect("the next DELETE must reach Discord while the log POST is parked");
        };
        tokio::join!(trigger, echo);
    } else {
        match event_kind {
            "join" => {
                handler
                    .guild_member_addition(ctx.clone(), member.clone())
                    .await
            }
            "uncached" => {
                handler
                    .guild_member_update(ctx.clone(), None, None, update(&member))
                    .await
            }
            _ => {
                handler
                    .guild_member_update(
                        ctx.clone(),
                        Some(old),
                        Some(member.clone()),
                        update(&member),
                    )
                    .await
            }
        }
    }
    let downgraded = event_kind == "during dispatch: dry run";
    if downgraded {
        // The downgraded match already logged in the dry-run mode.
        handler
            .guild_member_update(ctx.clone(), None, None, update(&member))
            .await;
        {
            let calls = calls.lock();
            let effects: Vec<_> = calls
                .iter()
                .filter(|call| call.method != Method::GET)
                .collect();
            assert_eq!(effects.len(), 1);
            assert_eq!(effects[0].method, Method::POST);
            assert!(effects[0].path.ends_with("/channels/71/messages"));
            assert!(effects[0].body.contains("[DRY RUN]"));
        }
        assert!(
            store
                .case_ids(scope.clone(), None, 10, crate::tenant::case_limits())
                .await
                .unwrap()
                .is_empty()
        );
        db::compare_and_set_onboarding_trap(&app.db, GUILD as i64, None, &changed_rule, &rule)
            .await
            .unwrap();
        app.invalidate_configs();
    }
    if ungrouped && delayed_log.is_none() {
        handler
            .message_delete(
                ctx.clone(),
                ChannelId::new(77),
                MessageId::new(101),
                Some(GuildId::new(GUILD)),
            )
            .await;
    }
    if expected_kick || dry || removal_cancelled || kick_unconfirmed {
        // Both events can replay an uncached old state. The server deliberately
        // still reports the same member so we exercise the process replay guard.
        let replay = if new_role_granted.load(Ordering::Relaxed) {
            &member_with_new_role
        } else {
            &member
        };
        tokio::join!(
            handler.guild_member_update(ctx.clone(), None, None, update(replay)),
            handler.guild_member_update(ctx, None, None, update(replay)),
        );
    }
    server.abort();
    let _ = server.await;
    if let Some(change) = rest_change {
        assert!(
            change.changed.load(Ordering::Relaxed),
            "the lookup must change Discord state"
        );
    }

    let cases = store
        .case_ids(scope.clone(), None, 10, crate::tenant::case_limits())
        .await
        .unwrap();
    let mut effects = calls
        .lock()
        .iter()
        .filter(|call| call.method != Method::GET)
        .map(|call| {
            (
                call.method.clone(),
                call.path.clone(),
                call.body.clone(),
                call.audit_reason.clone(),
            )
        })
        .collect::<Vec<_>>();
    if ungrouped {
        let reports = effects
            .iter()
            .filter(|effect| {
                effect.0 == Method::POST && effect.1.ends_with("/channels/72/messages")
            })
            .collect::<Vec<_>>();
        assert_eq!(reports.len(), 1, "REST success and its echo: {effects:?}");
        assert!(reports[0].2.contains(&rule.name));
        let logged_message = if delayed_log.is_some() { 110 } else { 101 };
        assert!(
            reports[0]
                .2
                .contains(&format!("/channels/10/77/{logged_message}"))
        );
        effects.retain(|effect| !effect.1.ends_with("/channels/72/messages"));
    }
    let effects = if downgraded {
        &effects[1..]
    } else {
        &effects[..]
    };
    if kick_unconfirmed {
        assert_eq!(effects.len(), 2, "{event_kind}: {effects:?}");
        assert_eq!(effects[0].0, Method::DELETE);
        assert!(effects[0].1.ends_with("/members/30"));
        assert!(effects[1].1.ends_with("/channels/71/messages"));
        assert!(effects[1].2.contains("kick outcome uncertain"));
        assert_eq!(cases.len(), 1);
        let case = store
            .case(scope, cases[0].clone(), crate::tenant::case_limits())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(case.outcome, CaseOutcome::Uncertain);
    } else if case_fenced {
        assert!(cases.is_empty());
        assert_eq!(effects.len(), 3, "{event_kind}: {effects:?}");
        assert_eq!(effects[0].0, Method::DELETE);
        assert!(effects[0].1.ends_with("/members/30"));
        assert!(effects[1].1.ends_with("/channels/70/messages"));
        assert!(effects[1].2.contains("Automod"));
        assert!(effects[2].1.ends_with("/channels/71/messages"));
        assert!(effects[2].2.contains("tracked messages deleted (0)"));
    } else if expected_kick {
        let effects =
            if remove_roles && event_kind != "role removal no permission" && !removal_vetoed {
                assert_eq!(effects[0].0, Method::DELETE);
                assert!(effects[0].1.ends_with("/members/30/roles/25"));
                if bot_lookup_failed {
                    &effects[1..]
                } else {
                    assert_eq!(effects[1].0, Method::DELETE);
                    assert!(effects[1].1.ends_with("/members/30/roles/24"));
                    &effects[2..]
                }
            } else {
                effects
            };
        let deletes_recent = matches!(event_kind, "cleanup" | "role removal ordered")
            || kick_late
            || cleanup_late
            || ungrouped;
        let delete_count = if rejections {
            3
        } else if delayed_log.is_some() || cleanup_late {
            2
        } else {
            usize::from(deletes_recent)
        };
        assert_eq!(effects.len(), 3 + delete_count, "{event_kind}: {effects:?}");
        assert_eq!(effects[0].0, Method::DELETE);
        assert!(
            effects[0]
                .1
                .ends_with(&format!("/members/{}", member.user.id))
        );
        assert_eq!(
            effects[0].3,
            "%5BAutomod%5D%20Kicked%20for%20suspected%20bot%20%28onboarding%29"
        );
        assert_eq!(cases.len(), 1);
        let (indexed, _) = store
            .member_subject_case_entries(scope.clone(), member.user.id.get() as i64, 8)
            .await
            .unwrap();
        assert!(
            indexed.is_empty(),
            "the live member index must omit the private case"
        );
        store
            .initialize_member_directory(scope.clone(), 42, 1_000)
            .await
            .unwrap();
        assert!(
            store
                .backfill_member_case_index(scope.clone(), 42, 100)
                .await
                .unwrap()
        );
        let (listed, _) = store
            .member_case_entries(
                scope.clone(),
                member.user.id.get() as i64,
                8,
                crate::tenant::case_limits(),
            )
            .await
            .unwrap();
        assert!(
            listed.is_empty(),
            "the backfill must keep the private trap case out of member case summaries"
        );
        let case = store
            .case(scope, cases[0].clone(), crate::tenant::case_limits())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(case.action, CaseAction::Kick);
        assert_eq!(case.outcome, CaseOutcome::Succeeded);
        assert_eq!(case.reason.as_deref(), Some(REASON));
        assert!(effects[1].1.ends_with("/channels/70/messages"));
        assert!(effects[1].2.contains(cases[0].as_str()));
        if handoff_change && event_kind.starts_with("cleanup") {
            assert!(effects[2].2.contains("tracked messages deleted (0)"));
        }
        if delayed_log.is_some() || cleanup_late {
            assert_eq!(effects[2].0, Method::DELETE);
            assert!(effects[2].1.ends_with("/channels/77/messages/110"));
            assert_eq!(effects[3].0, Method::DELETE);
            assert!(effects[3].1.ends_with("/channels/77/messages/101"));
            assert!(effects[4].2.contains("tracked messages deleted (2)"));
        } else if deletes_recent {
            assert_eq!(effects[2].0, Method::DELETE);
            assert!(effects[2].1.ends_with("/channels/77/messages/101"));
            assert!(effects[3].2.contains("tracked messages deleted (1)"));
        }
        if rejections {
            let destinations = effects[2..5]
                .iter()
                .map(|effect| {
                    assert_eq!(effect.0, Method::DELETE);
                    effect.1.split("/channels/").last().unwrap()
                })
                .collect::<Vec<_>>();
            assert_eq!(
                destinations,
                ["78/messages/109", "77/messages/107", "77/messages/101"]
            );
            assert!(effects[5].2.contains("tracked messages deleted (1)"));
        }
        let automod_log = effects.last().unwrap();
        assert!(automod_log.1.ends_with("/channels/71/messages"));
        assert!(automod_log.2.contains(REASON));
        assert!(automod_log.2.contains(r#"Channel","value":"none""#));
        if remove_roles {
            let (confirmed, unconfirmed) = match event_kind {
                "role removal no permission" => (0, 2),
                "role removal selection at handoff" | "role removal membership at handoff" => {
                    (0, 1)
                }
                "role removal partial"
                | "role removal bot lookup timeout"
                | "role removal bot lookup error" => (1, 1),
                _ => (2, 0),
            };
            assert!(automod_log.2.contains(&format!(
                "roles removed ({confirmed}), unconfirmed or skipped ({unconfirmed})"
            )));
        }
    } else {
        assert!(
            !effects.iter().any(|(method, path, _, _)| {
                *method == Method::DELETE && path.ends_with(&format!("/members/{}", member.user.id))
            }),
            "{event_kind}: sent an ineligible kick"
        );
        assert!(cases.is_empty(), "{event_kind}: {cases:?}");
        if dry {
            assert_eq!(effects.len(), 1, "{effects:?}");
            assert!(effects[0].1.ends_with("/channels/71/messages"));
            assert!(effects[0].2.contains("[DRY RUN]"));
            if event_kind == "cleanup" {
                assert!(effects[0].2.contains("would clean tracked messages"));
            }
            if remove_roles {
                let action = if event_kind == "role removal dry-run" {
                    "[DRY RUN] would attempt to remove selected roles, then would kick"
                } else {
                    "[DRY RUN] would kick"
                };
                assert!(effects[0].2.contains(action), "{effects:?}");
            }
        } else if removal_cancelled {
            assert_eq!(effects.len(), 2, "{effects:?}");
            assert_eq!(effects[0].0, Method::DELETE);
            assert!(effects[0].1.ends_with("/members/30/roles/25"));
            assert!(effects[1].1.ends_with("/channels/71/messages"));
            assert!(
                effects[1]
                    .2
                    .contains("kick cancelled after role removal attempt")
            );
        } else if handoff_change && event_kind != "kick cutoff at handoff" {
            assert_eq!(effects.len(), 1, "{effects:?}");
            assert!(effects[0].1.ends_with("/channels/71/messages"));
            assert!(effects[0].2.contains("kick cancelled before dispatch"));
        } else {
            assert!(effects.is_empty(), "{event_kind}: {effects:?}");
        }
    }
    drop(handler);
    drop(store);
    drop(app);
    crate::tenant::remove_sidecars(&path);
    std::fs::remove_file(path).unwrap();
}

#[tokio::test]
async fn trap_cleans_only_tracked_messages_in_the_stay_after_a_confirmed_kick() {
    for (event, dry, joined_minutes_ago) in [
        ("cleanup", false, 1),
        ("cleanup", false, 10),
        ("cleanup", true, 1),
        ("cleanup off", false, 1),
        ("cleanup disabled during kick", false, 1),
        ("cleanup user exemption", false, 1),
        ("cleanup role exemption", false, 1),
    ] {
        let joined_at = Timestamp::from_millis(
            Timestamp::now().timestamp_millis() - joined_minutes_ago * 60_000,
        )
        .unwrap();
        let member = member(MEMBER, &[TRAP_ROLE], joined_at);
        gateway_case(
            member.clone(),
            member,
            guild(Permissions::empty()),
            event,
            30,
            dry,
            !dry,
        )
        .await;
    }
}

async fn confirmed_kick_cleanup_case(event_kind: &str, confirmed: bool) {
    let now = Timestamp::from_millis(FIXTURE_NOW_MS).unwrap();
    let joined = Timestamp::from_millis(FIXTURE_NOW_MS - 60_000).unwrap();
    let member = member(MEMBER, &[TRAP_ROLE], joined);
    FIXTURE_NOW
        .scope(
            std::cell::Cell::new(now),
            gateway_case(
                member.clone(),
                member,
                guild(Permissions::empty()),
                event_kind,
                30,
                false,
                confirmed,
            ),
        )
        .await;
}

#[tokio::test]
async fn late_discord_kick_confirmation_still_records_logs_and_cleans() {
    confirmed_kick_cleanup_case("cleanup late kick", true).await;
}

#[tokio::test]
async fn indeterminate_kick_error_and_response_timeout_stay_uncertain() {
    for event in ["cleanup kick server error", "cleanup kick timeout"] {
        confirmed_kick_cleanup_case(event, false).await;
    }
}

#[tokio::test]
async fn late_cleanup_confirmation_still_counts_the_delete() {
    confirmed_kick_cleanup_case("cleanup late delete", true).await;
}

#[tokio::test]
async fn missing_case_id_does_not_suppress_the_confirmed_kick_log() {
    confirmed_kick_cleanup_case("cleanup kick case fenced", true).await;
}

#[tokio::test]
async fn late_role_removal_confirmation_survives_evidence_expiry() {
    role_removal_kick_case("role removal late confirmation").await;
}

#[tokio::test]
async fn writer_fence_lease_cutoff_and_gateway_leave_veto_a_connected_kick() {
    for event in [
        "kick fence at handoff",
        "kick cutoff at handoff",
        "kick leave at handoff",
    ] {
        confirmed_kick_cleanup_case(event, false).await;
    }
}

#[tokio::test]
async fn role_selection_changed_during_connect_skips_the_old_removal() {
    role_removal_kick_case("role removal selection at handoff").await;
}

#[tokio::test]
async fn a_selected_role_lost_during_connect_skips_the_old_removal() {
    let now = Timestamp::from_millis(FIXTURE_NOW_MS).unwrap();
    let member = member(MEMBER, &[TRAP_ROLE, 25], now);
    FIXTURE_NOW
        .scope(
            std::cell::Cell::new(now),
            gateway_case(
                member.clone(),
                member,
                guild(Permissions::empty()),
                "role removal membership at handoff",
                30,
                false,
                true,
            ),
        )
        .await;
}

#[tokio::test]
async fn cleanup_rechecks_the_rule_and_message_after_connect() {
    for event in ["cleanup rule at handoff", "cleanup forget at handoff"] {
        confirmed_kick_cleanup_case(event, true).await;
    }
}

#[tokio::test]
async fn join_window_expiring_during_the_target_lookup_prevents_dispatch() {
    let now = Timestamp::from_millis(FIXTURE_NOW_MS).unwrap();
    let joined = Timestamp::from_millis(FIXTURE_NOW_MS - 59_000).unwrap();
    let member = member(MEMBER, &[TRAP_ROLE], joined);
    FIXTURE_NOW
        .scope(
            std::cell::Cell::new(now),
            gateway_case(
                member.clone(),
                member,
                guild(Permissions::empty()),
                "during dispatch: join window expired",
                1,
                false,
                false,
            ),
        )
        .await;
}

#[tokio::test(start_paused = true)]
async fn rate_limit_waits_gate_dispatch_and_retries_without_hiding_confirmations() {
    use crate::discord::{http_error_response, with_rate_limit_wait_hook};
    use std::sync::atomic::AtomicUsize;

    let path = std::env::temp_dir().join(format!(
        "onboarding_rest_{:032x}.db",
        rand::random::<u128>()
    ));
    let app = BotState::new(
        jmodguard::config::BotProcessConfig::default(),
        crate::db::Db::open(&path, 2).unwrap(),
    )
    .unwrap();
    app.activation.mark_lock_held(true);
    let server = Server::bind(&([127, 0, 0, 1], 0).into());
    let http = HttpBuilder::new("fixture")
        .proxy(format!("http://{}", server.local_addr()))
        .build();
    let sent = Arc::new(AtomicUsize::new(0));
    let server_sent = Arc::clone(&sent);
    let received = Arc::new(Notify::new());
    let server_received = Arc::clone(&received);
    let release = Arc::new(Notify::new());
    let server_release = Arc::clone(&release);
    let server = tokio::spawn(server.serve(make_service_fn(move |_| {
        let sent = Arc::clone(&server_sent);
        let received = Arc::clone(&server_received);
        let release = Arc::clone(&server_release);
        async move {
            Ok::<_, Infallible>(service_fn(move |request| {
                let sent = Arc::clone(&sent);
                let received = Arc::clone(&received);
                let release = Arc::clone(&release);
                async move {
                    assert_eq!(request.method(), Method::DELETE);
                    assert!(request.uri().path().ends_with("/members/30"));
                    let response = match sent.fetch_add(1, Ordering::SeqCst) {
                        0 => Response::builder()
                            .status(429)
                            .header("retry-after", "60")
                            .body(Body::from(r#"{"code":0,"message":"Rate limited"}"#)),
                        1 => Response::builder()
                            .status(429)
                            .header("retry-after", "0.01")
                            .body(Body::from(r#"{"code":0,"message":"Rate limited"}"#)),
                        2 => {
                            received.notify_one();
                            release.notified().await;
                            Response::builder()
                                .status(204)
                                .header("x-ratelimit-limit", "1")
                                .header("x-ratelimit-remaining", "0")
                                .header("x-ratelimit-reset-after", "60")
                                .body(Body::empty())
                        }
                        _ => panic!("unexpected DELETE retry"),
                    };
                    Ok::<_, Infallible>(response.unwrap())
                }
            }))
        }
    })));
    let route = Route::GuildMember {
        guild_id: GUILD.into(),
        user_id: MEMBER.into(),
    };
    let routes = http.ratelimiter.as_ref().unwrap().routes();
    let bucket = Arc::clone(
        routes
            .write()
            .await
            .entry(route.ratelimiting_bucket())
            .or_default(),
    );
    let dispatch = |window| {
        delete_before_dispatch_deadline(
            &app,
            &http,
            route,
            REASON,
            tokio::time::Instant::now() + window,
            || true,
            || std::future::ready(true),
        )
    };

    let held = bucket.lock().await;
    assert!(matches!(
        dispatch(DISPATCH_EVIDENCE_WINDOW).await,
        DeleteDispatch::Unsent
    ));
    // Loopback I/O needs the real clock so idle auto-advance cannot race the
    // response. Advance manually only when the client enters the rate wait.
    tokio::time::resume();
    drop(held);
    assert_eq!(sent.load(Ordering::SeqCst), 0);

    let waiting = Arc::new(Notify::new());
    let rate_wait_started = Arc::clone(&waiting);
    let (outcome, ()) = tokio::join!(
        with_rate_limit_wait_hook(
            Arc::new(move || rate_wait_started.notify_one()),
            dispatch(DISPATCH_EVIDENCE_WINDOW),
        ),
        async {
            tokio::time::timeout(Duration::from_secs(3), waiting.notified())
                .await
                .unwrap();
            advance_rest_clock(DISPATCH_EVIDENCE_WINDOW + Duration::from_secs(1)).await;
        },
    );
    assert!(matches!(
        outcome,
        DeleteDispatch::Finished(Err(error))
            if http_error_response(&error) == Some((429, 0))
    ));
    assert_eq!(sent.load(Ordering::SeqCst), 1);

    let quota_wait = Arc::new(Notify::new());
    let quota_wait_hook = Arc::clone(&quota_wait);
    let quota_wait_sends = Arc::clone(&sent);
    let kick = with_rate_limit_wait_hook(
        Arc::new(move || {
            if quota_wait_sends.load(Ordering::SeqCst) == 3 {
                quota_wait_hook.notify_one();
            }
        }),
        dispatch(DISPATCH_EVIDENCE_WINDOW),
    );
    let park_bookkeeping = async {
        tokio::time::timeout(Duration::from_secs(3), received.notified())
            .await
            .unwrap();
        let held = bucket.lock().await;
        release.notify_one();
        tokio::time::timeout(Duration::from_secs(3), quota_wait.notified())
            .await
            .expect("successful response must queue its quota update");
        advance_rest_clock(DISCORD_REST_TIMEOUT + Duration::from_secs(1)).await;
        drop(held);
    };
    let (result, ()) = tokio::join!(kick, park_bookkeeping);
    assert!(matches!(result, DeleteDispatch::Finished(Ok(()))));
    assert_eq!(sent.load(Ordering::SeqCst), 3);

    let reset_wait = Arc::new(Notify::new());
    let reset_wait_hook = Arc::clone(&reset_wait);
    let (next, ()) = tokio::join!(
        with_rate_limit_wait_hook(
            Arc::new(move || reset_wait_hook.notify_one()),
            dispatch(DISPATCH_EVIDENCE_WINDOW),
        ),
        async {
            tokio::time::timeout(Duration::from_secs(3), reset_wait.notified())
                .await
                .expect("the next DELETE must honor the exhausted bucket");
            advance_rest_clock(DISPATCH_EVIDENCE_WINDOW + Duration::from_secs(1)).await;
        },
    );
    assert!(matches!(next, DeleteDispatch::Unsent));
    assert_eq!(sent.load(Ordering::SeqCst), 3);
    server.abort();
    let _ = server.await;
    drop(app);
    crate::tenant::remove_sidecars(&path);
    std::fs::remove_file(path).unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_vetoed_delete_preserves_the_last_route_slot() {
    use serenity::http::{LightMethod, Request};
    use std::sync::atomic::AtomicUsize;

    let path = std::env::temp_dir().join(format!(
        "onboarding_route_slot_{:032x}.db",
        rand::random::<u128>()
    ));
    let app = BotState::new(
        jmodguard::config::BotProcessConfig::default(),
        crate::db::Db::open(&path, 2).unwrap(),
    )
    .unwrap();
    app.activation.mark_lock_held(true);
    let server = Server::bind(&([127, 0, 0, 1], 0).into());
    let http = HttpBuilder::new("fixture")
        .proxy(format!("http://{}", server.local_addr()))
        .build();
    let sent = Arc::new(AtomicUsize::new(0));
    let server_sent = Arc::clone(&sent);
    let server = tokio::spawn(server.serve(make_service_fn(move |_| {
        let sent = Arc::clone(&server_sent);
        async move {
            Ok::<_, Infallible>(service_fn(move |request| {
                assert_eq!(request.method(), Method::DELETE);
                sent.fetch_add(1, Ordering::SeqCst);
                std::future::ready(Ok::<_, Infallible>(
                    Response::builder().status(204).body(Body::empty()).unwrap(),
                ))
            }))
        }
    })));
    let route = Route::GuildMember {
        guild_id: GUILD.into(),
        user_id: MEMBER.into(),
    };
    let request = Request::new(route, LightMethod::Delete);
    let routes = http.ratelimiter.as_ref().unwrap().routes();
    let bucket = Arc::clone(
        routes
            .write()
            .await
            .entry(route.ratelimiting_bucket())
            .or_default(),
    );
    let response = reqwest::Response::from(
        hyper1::Response::builder()
            .status(204)
            .header("x-ratelimit-limit", "1")
            .header("x-ratelimit-remaining", "1")
            .header("x-ratelimit-reset-after", "60")
            .body("")
            .unwrap(),
    );
    bucket
        .lock()
        .await
        .post_hook(&response, &request, &|_| {}, false)
        .await
        .unwrap();
    let dispatch = |allowed| {
        let bucket = &bucket;
        delete_before_dispatch_deadline(
            &app,
            &http,
            route,
            REASON,
            tokio::time::Instant::now() + DISPATCH_EVIDENCE_WINDOW,
            || true,
            move || {
                assert!(
                    bucket.try_lock().is_err(),
                    "hold the route lock through handoff"
                );
                std::future::ready(allowed)
            },
        )
    };
    tokio::time::resume();
    assert!(matches!(dispatch(false).await, DeleteDispatch::Unsent));
    assert_eq!(sent.load(Ordering::SeqCst), 0);
    assert_eq!(bucket.lock().await.remaining(), 1, "a veto must not debit");
    let valid = tokio::time::timeout(Duration::from_secs(3), dispatch(true))
        .await
        .expect("the valid DELETE must not wait for the reset");
    assert!(matches!(valid, DeleteDispatch::Finished(Ok(()))));
    assert_eq!(sent.load(Ordering::SeqCst), 1);
    assert_eq!(
        bucket.lock().await.remaining(),
        0,
        "the sent DELETE uses the last slot"
    );
    server.abort();
    let _ = server.await;
    drop(app);
    crate::tenant::remove_sidecars(&path);
    std::fs::remove_file(path).unwrap();
}

#[tokio::test(start_paused = true)]
async fn guarded_delete_never_sends_when_tls_setup_outlasts_evidence() {
    use tokio::io::AsyncReadExt;

    let path =
        std::env::temp_dir().join(format!("onboarding_tls_{:032x}.db", rand::random::<u128>()));
    let app = BotState::new(
        jmodguard::config::BotProcessConfig::default(),
        crate::db::Db::open(&path, 2).unwrap(),
    )
    .unwrap();
    app.activation.mark_lock_held(true);
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let http = HttpBuilder::new("fixture")
        .proxy(format!("https://{}", listener.local_addr().unwrap()))
        .ratelimiter_disabled(true)
        .build();
    let deadline = tokio::time::Instant::now() + DISPATCH_EVIDENCE_WINDOW;
    tokio::time::resume();
    let dispatch = delete_before_dispatch_deadline(
        &app,
        &http,
        Route::GuildMember {
            guild_id: GUILD.into(),
            user_id: MEMBER.into(),
        },
        REASON,
        deadline,
        || true,
        || std::future::ready(true),
    );
    let peer = async {
        let (mut socket, _) = tokio::time::timeout(Duration::from_secs(3), listener.accept())
            .await
            .unwrap()
            .unwrap();
        let mut header = [0; 5];
        socket.read_exact(&mut header).await.unwrap();
        assert_eq!(header[0], 22, "the connection must be waiting on TLS");
        let mut hello = vec![0; usize::from(u16::from_be_bytes([header[3], header[4]]))];
        socket.read_exact(&mut hello).await.unwrap();
        assert_eq!(hello[0], 1, "expected TLS ClientHello");
        advance_rest_clock(DISPATCH_EVIDENCE_WINDOW + Duration::from_secs(1)).await;
        let mut after_hello = [0; 1];
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), socket.read(&mut after_hello))
                .await
                .unwrap()
                .unwrap(),
            0,
            "expired handshake must close before sending or retrying a DELETE",
        );
    };
    let (result, ()) = tokio::join!(dispatch, peer);
    assert!(matches!(result, DeleteDispatch::Unsent));
    assert!(
        tokio::time::timeout(Duration::ZERO, listener.accept())
            .await
            .is_err()
    );
    drop(app);
    crate::tenant::remove_sidecars(&path);
    std::fs::remove_file(path).unwrap();
}

#[tokio::test]
async fn trap_cleanup_attributes_the_delete_once_without_grouping() {
    let member = member(
        MEMBER,
        &[TRAP_ROLE],
        Timestamp::from_millis(Timestamp::now().timestamp_millis() - 60_000).unwrap(),
    );
    gateway_case(
        member.clone(),
        member,
        guild(Permissions::empty()),
        "cleanup ungrouped",
        30,
        false,
        true,
    )
    .await;
}

#[tokio::test]
async fn trap_cleanup_skips_denied_destinations_but_not_unknown_messages() {
    let member = member(
        MEMBER,
        &[TRAP_ROLE],
        Timestamp::from_millis(Timestamp::now().timestamp_millis() - 60_000).unwrap(),
    );
    gateway_case(
        member.clone(),
        member,
        guild(Permissions::empty()),
        "cleanup rejected destination",
        30,
        false,
        true,
    )
    .await;
}

#[tokio::test]
async fn trap_cleanup_dispatches_next_delete_while_the_previous_log_is_parked() {
    let joined_at = Timestamp::from_millis(Timestamp::now().timestamp_millis() - 60_000).unwrap();
    let member = member(MEMBER, &[TRAP_ROLE], joined_at);
    gateway_case(
        member.clone(),
        member,
        guild(Permissions::empty()),
        "cleanup slow delete log",
        30,
        false,
        true,
    )
    .await;
}

#[tokio::test]
async fn newer_gateway_membership_vetoes_a_stale_dispatch_response() {
    for event in [
        "during dispatch: role removed",
        "during dispatch: rejoined",
        "during dispatch: promoted",
        "during dispatch: left",
    ] {
        let joined_at =
            Timestamp::from_millis(Timestamp::now().timestamp_millis() - 60_000).unwrap();
        let member = member(MEMBER, &[TRAP_ROLE], joined_at);
        gateway_case(
            member.clone(),
            member,
            guild(Permissions::empty()),
            event,
            30,
            false,
            false,
        )
        .await;
    }
}

#[tokio::test]
async fn a_disable_or_role_change_saved_during_member_lookup_prevents_the_kick() {
    for event in [
        "during dispatch: disabled",
        "during dispatch: new trap role",
    ] {
        let member = member(MEMBER, &[TRAP_ROLE], Timestamp::now());
        gateway_case(
            member.clone(),
            member,
            guild(Permissions::empty()),
            event,
            30,
            false,
            false,
        )
        .await;
    }
}

#[tokio::test]
async fn a_grant_for_the_new_trap_role_supersedes_the_parked_old_role_match() {
    let member = member(MEMBER, &[TRAP_ROLE], Timestamp::now());
    gateway_case(
        member.clone(),
        member,
        guild(Permissions::empty()),
        "during dispatch: new trap role grant",
        30,
        false,
        true,
    )
    .await;
}

#[tokio::test]
async fn gateway_role_removal_while_the_replacement_waits_for_the_directory_vetoes_the_kick() {
    let joined_at = Timestamp::from_millis(1).unwrap();
    let member = member(MEMBER, &[TRAP_ROLE], joined_at);
    gateway_case(
        member.clone(),
        member,
        guild(Permissions::empty()),
        "during dispatch: new trap role removed before claim",
        0,
        false,
        false,
    )
    .await;
}

#[tokio::test]
async fn a_downgrade_during_member_lookup_logs_dry_and_preserves_the_live_claim() {
    let member = member(MEMBER, &[TRAP_ROLE], Timestamp::now());
    gateway_case(
        member.clone(),
        member,
        guild(Permissions::empty()),
        "during dispatch: dry run",
        30,
        false,
        true,
    )
    .await;
}

#[tokio::test]
async fn a_regrant_during_member_lookup_can_dispatch_once_for_the_same_stay() {
    let member = member(MEMBER, &[TRAP_ROLE], Timestamp::now());
    gateway_case(
        member.clone(),
        member,
        guild(Permissions::empty()),
        "during dispatch: regrant",
        30,
        false,
        true,
    )
    .await;
}

#[tokio::test]
async fn onboarding_trap_retries_the_same_stay_after_fence_or_staff_veto() {
    for event in ["retry after fence", "retry after staff veto"] {
        let member = member(MEMBER, &[TRAP_ROLE], Timestamp::now());
        gateway_case(
            member.clone(),
            member,
            guild(Permissions::empty()),
            event,
            30,
            false,
            true,
        )
        .await;
    }
}

#[tokio::test]
async fn join_role_update_and_uncached_update_each_kick_once() {
    for event in ["join", "update", "uncached"] {
        let member = member(MEMBER, &[TRAP_ROLE], Timestamp::now());
        gateway_case(
            member.clone(),
            member,
            guild(Permissions::empty()),
            event,
            30,
            false,
            true,
        )
        .await;
    }
}

#[tokio::test]
async fn dry_run_only_logs_and_ignores_replays() {
    let member = member(MEMBER, &[TRAP_ROLE], Timestamp::now());
    gateway_case(
        member.clone(),
        member,
        guild(Permissions::empty()),
        "join",
        30,
        true,
        false,
    )
    .await;
}

#[tokio::test]
async fn fresh_permissions_exempt_moderators_admins_and_the_guild_owner() {
    for (id, added, everyone) in [
        (31, &[TRAP_ROLE, 21][..], Permissions::empty()),
        (32, &[TRAP_ROLE, 22][..], Permissions::empty()),
        (33, &[TRAP_ROLE][..], Permissions::KICK_MEMBERS),
        (34, &[TRAP_ROLE][..], Permissions::empty()),
        (35, &[TRAP_ROLE, 99][..], Permissions::empty()),
    ] {
        let joined_at = Timestamp::now();
        gateway_case(
            member(id, &[TRAP_ROLE], joined_at),
            member(id, added, joined_at),
            guild(everyone),
            "update",
            30,
            false,
            false,
        )
        .await;
    }
}

#[tokio::test]
async fn disabled_unchanged_outside_window_and_stale_stay_do_not_act() {
    let joined_at = Timestamp::now();
    let recent = member(MEMBER, &[TRAP_ROLE], joined_at);
    let older = member(
        MEMBER,
        &[TRAP_ROLE],
        Timestamp::from_millis(joined_at.timestamp_millis() - 31 * 60 * 1000).unwrap(),
    );
    for (state, event_member, fresh_member) in [
        ("disabled", &recent, &recent),
        ("unchanged", &recent, &recent),
        ("expired", &older, &older),
        ("stale stay", &recent, &older),
    ] {
        gateway_case(
            event_member.clone(),
            fresh_member.clone(),
            guild(Permissions::empty()),
            state,
            30,
            false,
            false,
        )
        .await;
    }
}

#[tokio::test]
async fn selected_role_removals_run_before_the_kick_and_cleanup() {
    let member = member(
        MEMBER,
        &[TRAP_ROLE, 24, 25, 26, 29],
        Timestamp::from_millis(FIXTURE_NOW_MS - 60_000).unwrap(),
    );
    FIXTURE_NOW
        .scope(
            std::cell::Cell::new(Timestamp::from_millis(FIXTURE_NOW_MS).unwrap()),
            gateway_case(
                member.clone(),
                member,
                guild(Permissions::empty()),
                "role removal ordered",
                30,
                false,
                true,
            ),
        )
        .await;
}

#[tokio::test]
async fn losing_the_bots_kick_role_after_a_removal_stops_the_sequence() {
    let now = Timestamp::from_millis(FIXTURE_NOW_MS).unwrap();
    let member = member(MEMBER, &[TRAP_ROLE, 24, 25], now);
    let mut guild = guild(Permissions::empty());
    guild
        .roles
        .get_mut(&RoleId::new(BOT_ROLE))
        .unwrap()
        .permissions = Permissions::MANAGE_ROLES;
    FIXTURE_NOW
        .scope(
            std::cell::Cell::new(now),
            gateway_case(
                member.clone(),
                member,
                guild,
                "role removal bot lost kick",
                30,
                false,
                false,
            ),
        )
        .await;
}

async fn role_removal_kick_case(event_kind: &str) {
    let now = Timestamp::from_millis(FIXTURE_NOW_MS).unwrap();
    let member = member(MEMBER, &[TRAP_ROLE, 24, 25], now);
    FIXTURE_NOW
        .scope(
            std::cell::Cell::new(now),
            gateway_case(
                member.clone(),
                member,
                guild(Permissions::empty()),
                event_kind,
                30,
                false,
                true,
            ),
        )
        .await;
}

#[tokio::test]
async fn bot_member_lookup_timeout_skips_further_removal_and_kicks() {
    role_removal_kick_case("role removal bot lookup timeout").await;
}

#[tokio::test]
async fn bot_member_lookup_error_skips_further_removal_and_kicks() {
    role_removal_kick_case("role removal bot lookup error").await;
}

#[tokio::test]
async fn fallback_kick_rechecks_a_rejoin_during_the_bot_lookup() {
    let target = member(
        MEMBER,
        &[TRAP_ROLE, 24, 25],
        Timestamp::from_millis(Timestamp::now().timestamp_millis() - 60_000).unwrap(),
    );
    gateway_case(
        target.clone(),
        target,
        guild(Permissions::empty()),
        "role removal bot lookup rejoin",
        30,
        false,
        false,
    )
    .await;
}

#[tokio::test]
async fn fallback_kick_rechecks_an_exempt_role_gained_during_the_bot_lookup() {
    let target = member(MEMBER, &[TRAP_ROLE, 24, 25], Timestamp::now());
    gateway_case(
        target.clone(),
        target,
        guild(Permissions::empty()),
        "role removal bot lookup exempt role",
        30,
        false,
        false,
    )
    .await;
}

#[tokio::test]
async fn fallback_kick_requires_a_successful_target_refresh() {
    let target = member(MEMBER, &[TRAP_ROLE, 24, 25], Timestamp::now());
    gateway_case(
        target.clone(),
        target,
        guild(Permissions::empty()),
        "role removal bot lookup target unavailable",
        30,
        false,
        false,
    )
    .await;
}

#[tokio::test]
async fn initial_dispatch_rechecks_ownership_after_the_bot_lookup() {
    let target = member(MEMBER, &[TRAP_ROLE, 24, 25], Timestamp::now());
    gateway_case(
        target.clone(),
        target,
        guild(Permissions::empty()),
        "role removal bot lookup new owner",
        30,
        false,
        false,
    )
    .await;
}

#[tokio::test]
async fn post_removal_dispatch_rechecks_an_exempt_role_gained_during_the_guild_lookup() {
    let target = member(MEMBER, &[TRAP_ROLE, 24, 25], Timestamp::now());
    gateway_case(
        target.clone(),
        target,
        guild(Permissions::empty()),
        "role removal guild lookup exempt role",
        30,
        false,
        false,
    )
    .await;
}

#[tokio::test]
async fn stalled_mandatory_evidence_prevents_mutation() {
    for event_kind in [
        "role removal guild lookup stalled",
        "role removal primary lookup stalled",
    ] {
        let target = member(MEMBER, &[TRAP_ROLE, 24, 25], Timestamp::now());
        gateway_case(
            target.clone(),
            target,
            guild(Permissions::empty()),
            event_kind,
            30,
            false,
            false,
        )
        .await;
    }
}

#[tokio::test(start_paused = true)]
async fn an_expired_dispatch_cannot_resume_a_parked_mutation() {
    let attempted = AtomicBool::new(false);
    let expires_at = tokio::time::Instant::now() + DISPATCH_EVIDENCE_WINDOW;
    let result = before_dispatch_deadline(expires_at, async {
        tokio::time::sleep_until(expires_at).await;
        attempted.store(true, Ordering::Relaxed);
    })
    .await;
    assert!(result.is_none());
    assert!(!attempted.load(Ordering::Relaxed));
}

#[tokio::test]
async fn partial_role_removal_or_missing_manage_roles_does_not_prevent_the_kick() {
    let member = member(MEMBER, &[TRAP_ROLE, 24, 25], Timestamp::now());
    for (scenario, bot_permissions) in [
        (
            "role removal partial",
            Permissions::MANAGE_ROLES | Permissions::KICK_MEMBERS,
        ),
        ("role removal no permission", Permissions::KICK_MEMBERS),
    ] {
        let mut guild = guild(Permissions::empty());
        guild
            .roles
            .get_mut(&RoleId::new(BOT_ROLE))
            .unwrap()
            .permissions = bot_permissions;
        gateway_case(
            member.clone(),
            member.clone(),
            guild,
            scenario,
            30,
            false,
            true,
        )
        .await;
    }
}

#[tokio::test]
async fn dry_run_role_removal_logs_without_mutation_and_ignores_replays() {
    let now = Timestamp::from_millis(FIXTURE_NOW_MS).unwrap();
    let both = Permissions::MANAGE_ROLES | Permissions::KICK_MEMBERS;
    for (roles, permissions, position, expected_preview) in [
        (&[TRAP_ROLE, 24][..], both, 40, true),
        (&[TRAP_ROLE], both, 40, false),
        (&[TRAP_ROLE, 26], both, 40, false),
        (&[TRAP_ROLE, 24], Permissions::KICK_MEMBERS, 40, false),
        (&[TRAP_ROLE, 24], Permissions::MANAGE_ROLES, 40, false),
        (&[TRAP_ROLE, 24], both, 23, false),
    ] {
        let member = member(MEMBER, roles, now);
        let mut guild = guild(Permissions::empty());
        let bot_role = guild.roles.get_mut(&RoleId::new(BOT_ROLE)).unwrap();
        bot_role.permissions = permissions;
        bot_role.position = position;
        let scenario = if expected_preview {
            "role removal dry-run"
        } else {
            "role removal dry-run skipped"
        };
        FIXTURE_NOW
            .scope(
                std::cell::Cell::new(now),
                gateway_case(member.clone(), member, guild, scenario, 30, true, false),
            )
            .await;
    }
}

#[tokio::test]
async fn a_gateway_promotion_during_role_removal_cancels_remaining_actions() {
    let member = member(MEMBER, &[TRAP_ROLE, 24, 25], Timestamp::now());
    gateway_case(
        member.clone(),
        member,
        guild(Permissions::empty()),
        "role removal promotion",
        30,
        false,
        false,
    )
    .await;
}
