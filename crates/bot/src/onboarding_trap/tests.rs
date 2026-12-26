use super::*;
use crate::db::guild_data::{CaseAction, CaseOutcome};
use crate::handlers::Handler;
use hyper::service::{make_service_fn, service_fn};
use hyper::{Body, Method, Response, Server};
use serenity::all::{EventHandler, Guild, HttpBuilder, Permissions, Role};
use std::convert::Infallible;
use std::pin::Pin;

const GUILD: u64 = 10;
const TRAP_ROLE: u64 = 20;
const NEW_TRAP_ROLE: u64 = 23;
const MEMBER: u64 = 30;
const REMOVAL_ROLES: [u64; 4] = [25, 24, 26, 27];
const DRY_RUN_ACTION: &str = "[DRY RUN] would attempt to remove selected roles, then would kick";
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

struct Call {
    method: Method,
    path: String,
    body: String,
    audit_reason: String,
}

async fn gateway_case(
    member: Member,
    discord_member: Member,
    guild: Guild,
    event_kind: &str,
    expected_kick: bool,
) {
    let path = std::env::temp_dir().join(format!(
        "onboarding_trap_{:032x}.db",
        rand::random::<u128>()
    ));
    let remove_roles = event_kind == "role removal ordered";
    let handoff_change = event_kind.ends_with(" at handoff");
    let config = jmodguard::config::BotProcessConfig::default();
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
    rule.enabled = true;
    rule.dry_run = event_kind == "dry run";
    rule.params =
        serde_json::json!({ "role_id": TRAP_ROLE.to_string(), "join_window_minutes": 30 });
    if remove_roles || rule.dry_run {
        rule.params["remove_role_ids"] = serde_json::json!(REMOVAL_ROLES.map(|id| id.to_string()));
        rule.params["cleanup_window_minutes"] = serde_json::json!(5);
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
    }
    crate::db::upsert_rule(&app.db, GUILD as i64, RULE_ID, &rule)
        .await
        .unwrap();
    for (event, channel) in [("member_kick", 70), ("automod", 71)] {
        crate::db::upsert_log_channel(&app.db, GUILD as i64, event, channel)
            .await
            .unwrap();
    }
    app.invalidate_configs();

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
    let bot_json = serde_json::to_string(&self::member(bot_id.get(), &[BOT_ROLE], now())).unwrap();
    let guild_json = serde_json::to_string(&guild).unwrap();
    let member_json = serde_json::to_string(&discord_member).unwrap();
    let server = tokio::spawn(server.serve(make_service_fn(move |_| {
        let captured = Arc::clone(&captured);
        let (guild_json, member_json) = (guild_json.clone(), member_json.clone());
        let (bot_path, bot_json) = (bot_path.clone(), bot_json.clone());
        async move {
            Ok::<_, Infallible>(service_fn(move |request| {
                let captured = Arc::clone(&captured);
                let (guild_json, member_json) = (guild_json.clone(), member_json.clone());
                let (bot_path, bot_json) = (bot_path.clone(), bot_json.clone());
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
                    let (status, body) = match call.method {
                        Method::GET if call.path.ends_with(&bot_path) => (200, bot_json),
                        Method::GET if call.path.contains("/members/") => (200, member_json),
                        Method::GET => (200, guild_json),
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
                    captured.lock().push(call);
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
    old.roles.clear();
    if handoff_change {
        use crate::discord::with_delete_connect_hook;

        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let hook = {
            let entered = Arc::clone(&entered);
            let release = Arc::clone(&release);
            Arc::new(move || {
                let entered = Arc::clone(&entered);
                let release = Arc::clone(&release);
                Box::pin(async move {
                    entered.notify_one();
                    release.notified().await;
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
                _ => unreachable!(),
            }
            release.notify_one();
        };
        tokio::join!(trigger, change);
    } else {
        handler
            .guild_member_update(
                ctx.clone(),
                Some(old),
                Some(member.clone()),
                update(&member),
            )
            .await;
    }
    if expected_kick || rule.dry_run {
        // Both events can replay an uncached old state. The server deliberately
        // still reports the same member so we exercise the process replay guard.
        tokio::join!(
            handler.guild_member_update(ctx.clone(), None, None, update(&member)),
            handler.guild_member_update(ctx, None, None, update(&member)),
        );
    }
    server.abort();
    let _ = server.await;
    let cases = store
        .case_ids(scope.clone(), None, 10, crate::tenant::case_limits())
        .await
        .unwrap();
    let effects = calls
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
    let effects = &effects[..];
    if expected_kick {
        let effects = if remove_roles {
            assert_eq!(effects[0].0, Method::DELETE);
            assert!(effects[0].1.ends_with("/members/30/roles/25"));
            assert_eq!(effects[1].0, Method::DELETE);
            assert!(effects[1].1.ends_with("/members/30/roles/24"));
            &effects[2..]
        } else {
            effects
        };
        assert_eq!(
            effects.len(),
            3 + usize::from(remove_roles),
            "{event_kind}: {effects:?}"
        );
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
        if remove_roles {
            assert_eq!(effects[2].0, Method::DELETE);
            assert!(effects[2].1.ends_with("/channels/77/messages/101"));
            assert!(effects[3].2.contains("tracked messages deleted (1)"));
        }
        let automod_log = effects.last().unwrap();
        assert!(automod_log.1.ends_with("/channels/71/messages"));
        assert!(automod_log.2.contains(REASON));
        assert!(automod_log.2.contains(r#"Channel","value":"none""#));
        if remove_roles {
            assert!(
                automod_log
                    .2
                    .contains("roles removed (2), unconfirmed or skipped (0)")
            );
        }
    } else {
        assert!(
            !effects.iter().any(|(method, path, _, _)| {
                *method == Method::DELETE && path.ends_with(&format!("/members/{}", member.user.id))
            }),
            "{event_kind}: sent an ineligible kick"
        );
        assert!(cases.is_empty(), "{event_kind}: {cases:?}");
        if handoff_change && event_kind != "kick cutoff at handoff" {
            assert_eq!(effects.len(), 1, "{effects:?}");
            assert!(effects[0].1.ends_with("/channels/71/messages"));
            assert!(effects[0].2.contains("kick cancelled before dispatch"));
        } else if rule.dry_run {
            assert_eq!(effects.len(), 1, "{effects:?}");
            assert!(effects[0].1.ends_with("/channels/71/messages"));
            assert!(effects[0].2.contains(DRY_RUN_ACTION), "{effects:?}");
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

/// One trapped member who joined `minutes` before the fixed event time.
async fn trapped_member_case(event_kind: &str, minutes: i64, roles: &[u64], confirmed: bool) {
    let now = Timestamp::from_millis(FIXTURE_NOW_MS).unwrap();
    let joined = Timestamp::from_millis(FIXTURE_NOW_MS - minutes * 60_000).unwrap();
    let member = member(MEMBER, roles, joined);
    let guild = guild(Permissions::empty());
    FIXTURE_NOW
        .scope(
            std::cell::Cell::new(now),
            gateway_case(member.clone(), member, guild, event_kind, confirmed),
        )
        .await;
}

#[tokio::test]
async fn writer_fence_lease_cutoff_and_gateway_leave_veto_a_connected_kick() {
    for event in [
        "kick fence at handoff",
        "kick cutoff at handoff",
        "kick leave at handoff",
    ] {
        trapped_member_case(event, 10, &[TRAP_ROLE], false).await;
    }
}

#[tokio::test]
async fn selected_role_removals_run_before_the_kick_and_cleanup() {
    // Cleanup stops at the join, and at five minutes for an older join.
    for minutes in [1, 10] {
        let roles = &[TRAP_ROLE, 24, 25, 26, 29];
        trapped_member_case("role removal ordered", minutes, roles, true).await;
    }
}

/// A dry run logs once, also when Discord repeats the event. It removes no
/// role, deletes no message and records no case.
#[tokio::test]
async fn dry_run_only_logs_and_ignores_replays() {
    trapped_member_case("dry run", 10, &[TRAP_ROLE, 24], false).await;
}

#[tokio::test]
async fn fresh_permissions_exempt_staff_and_the_guild_owner() {
    // Moderator, administrator, member of an all-staff server, guild owner.
    for (id, added, everyone, kicked) in [
        (MEMBER, &[TRAP_ROLE][..], Permissions::empty(), true),
        (31, &[TRAP_ROLE, 21], Permissions::empty(), false),
        (32, &[TRAP_ROLE, 22], Permissions::empty(), false),
        (33, &[TRAP_ROLE], Permissions::KICK_MEMBERS, false),
        (34, &[TRAP_ROLE], Permissions::empty(), false),
    ] {
        let joined_at = Timestamp::now();
        gateway_case(
            member(id, &[TRAP_ROLE], joined_at),
            member(id, added, joined_at),
            guild(everyone),
            "update",
            kicked,
        )
        .await;
    }
}
