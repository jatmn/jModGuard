use super::*;
use crate::types::{CommandDef, PlanStep};
use parking_lot::Mutex;
use serenity::model::event::GuildCreateEvent;
use serenity::model::guild::{Guild, Member, Role};
use serenity::model::id::{ApplicationId, GuildId, RoleId, UserId};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const OWNER: u64 = 11;
/// Holds the bottom role until a ban lookup for them, then the top role.
const PROMOTED_AT_HANDOFF: u64 = 90;
const MODERATOR: u64 = 7;
/// Holds the top role at the first read and no role afterwards.
const DEMOTED: u64 = 8;
const ABOVE: u64 = 91;
const EQUAL: u64 = 92;
const BELOW: u64 = 93;
const NOT_MEMBER: u64 = 94;
const UNREADABLE: u64 = 95;
const UNCACHED_ABOVE: u64 = 96;
/// Holds the bottom role at the first read and the top role afterwards.
const PROMOTED: u64 = 97;
/// Cached with the bottom role; Discord now reports the top role.
const STALE: u64 = 98;
/// Cached with the bottom role; Discord reports a role the guild read lacks.
const UNKNOWN_ROLE: u64 = 99;

const TOP: u64 = 300;
const MIDDLE: u64 = 200;
const BOTTOM: u64 = 100;
const ROLES: [(u64, u16); 3] = [(TOP, 30), (MIDDLE, 20), (BOTTOM, 10)];

fn member_json(id: u64, roles: &[u64]) -> String {
    serde_json::json!({
        "user": {"id": id.to_string(), "username": "fixture", "discriminator": "0", "avatar": null},
        "roles": roles.iter().map(u64::to_string).collect::<Vec<_>>(),
        "joined_at": "2020-01-01T00:00:00+00:00",
        "deaf": false,
        "mute": false,
        "flags": 0
    })
    .to_string()
}

fn guild_json() -> String {
    let roles: Vec<_> = ROLES
        .iter()
        .map(|(id, position)| {
            serde_json::json!({
                "id": id.to_string(), "name": "fixture", "color": 0,
                "colors": {"primary_color": 0}, "hoist": false,
                "position": position, "permissions": "0", "managed": false,
                "mentionable": false
            })
        })
        .collect();
    serde_json::json!({
        "id": "10", "name": "fixture", "owner_id": OWNER.to_string(), "verification_level": 0,
        "default_message_notifications": 0, "explicit_content_filter": 0, "roles": roles,
        "emojis": [], "features": [], "mfa_level": 0, "system_channel_flags": 0,
        "premium_tier": 0, "preferred_locale": "en-US", "nsfw_level": 0,
        "stickers": [], "premium_progress_bar_enabled": false
    })
    .to_string()
}

/// Discord's current member data, by how often that member was already read.
fn member_response(user: u64, earlier_reads: usize, ban_looked_up: bool) -> (u16, String) {
    let roles: &[u64] = match user {
        PROMOTED_AT_HANDOFF if ban_looked_up => &[TOP],
        PROMOTED_AT_HANDOFF => &[BOTTOM],
        OWNER => &[],
        MODERATOR | EQUAL => &[MIDDLE],
        ABOVE | UNCACHED_ABOVE | STALE => &[TOP],
        BELOW => &[BOTTOM],
        DEMOTED if earlier_reads == 0 => &[TOP],
        DEMOTED => &[],
        PROMOTED if earlier_reads == 0 => &[BOTTOM],
        PROMOTED => &[TOP],
        UNKNOWN_ROLE => &[400],
        NOT_MEMBER => {
            return (
                404,
                r#"{"code":10007,"message":"Unknown Member"}"#.to_owned(),
            );
        }
        _ => {
            return (
                403,
                r#"{"code":50001,"message":"Missing Access"}"#.to_owned(),
            );
        }
    };
    (200, member_json(user, roles))
}

#[derive(Default)]
struct Discord {
    requests: Vec<String>,
    member_reads: HashMap<u64, usize>,
    ban_lookups: HashSet<u64>,
    /// While set, every request checks whether that user's shared ban slot
    /// is held, as an authorized queued ban arriving then would.
    slot_probe: Option<(Arc<crate::state::BotState>, u64)>,
    slot_seen_held: bool,
}

async fn fixture_server(listener: tokio::net::TcpListener, discord: Arc<Mutex<Discord>>) {
    while let Ok((mut stream, _)) = listener.accept().await {
        let mut request = Vec::new();
        loop {
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).await.unwrap();
            assert_ne!(n, 0);
            request.extend_from_slice(&buf[..n]);
            if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                let headers = String::from_utf8_lossy(&request[..end]);
                let length = headers
                    .lines()
                    .filter_map(|line| line.split_once(':'))
                    .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                    .map(|(_, value)| value.trim().parse::<usize>().unwrap())
                    .unwrap_or(0);
                if request.len() >= end + 4 + length {
                    break;
                }
            }
        }
        let line = String::from_utf8_lossy(&request)
            .lines()
            .next()
            .unwrap_or_default()
            .to_owned();
        let path = line.split_whitespace().nth(1).unwrap_or_default();
        let path = path.split('?').next().unwrap_or_default();
        let user = path
            .rsplit('/')
            .next()
            .and_then(|id| id.parse::<u64>().ok())
            .unwrap_or(0);
        let (status, body) = {
            let mut discord = discord.lock();
            if let Some((app, user)) = &discord.slot_probe {
                let held =
                    crate::member_directory::begin_command_ban_in_progress(app, 10, *user).is_err();
                discord.slot_seen_held |= held;
            }
            let response = if line.starts_with("GET ") && path == "/api/v10/guilds/10" {
                (200, guild_json())
            } else if line.starts_with("GET ") && path.contains("/bans/") {
                discord.ban_lookups.insert(user);
                (404, r#"{"code":10026,"message":"Unknown Ban"}"#.to_owned())
            } else if line.starts_with("GET ") && path.contains("/members/") {
                let ban_looked_up = discord.ban_lookups.contains(&user);
                let reads = discord.member_reads.entry(user).or_default();
                let response = member_response(user, *reads, ban_looked_up);
                *reads += 1;
                response
            } else if line.starts_with("PATCH ") {
                (200, member_json(user, &[]))
            } else if line.starts_with("PUT ") || line.starts_with("DELETE ") {
                (204, String::new())
            } else {
                (404, r#"{"code":0,"message":"Not Found"}"#.to_owned())
            };
            discord.requests.push(line);
            response
        };
        let response = format!(
            "HTTP/1.1 {status} Fixture\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(response.as_bytes()).await.unwrap();
    }
}

fn member(id: u64, roles: &[u64]) -> Member {
    let mut member = Member::default();
    member.guild_id = GuildId::new(10);
    member.user.id = UserId::new(id);
    member.user.name = format!("user{id}");
    member.roles = roles.iter().map(|id| RoleId::new(*id)).collect();
    member
}

struct Fixture {
    discord: Arc<Mutex<Discord>>,
    server: tokio::task::JoinHandle<()>,
    ctx: serenity::client::Context,
}

/// A loopback Discord. With `cached`, the Gateway cache holds the guild and
/// the members ban, kick and timeout look up, as the cache last saw them.
async fn fixture(cached: bool) -> Fixture {
    let discord = Arc::new(Mutex::new(Discord::default()));
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(fixture_server(listener, Arc::clone(&discord)));
    let http = Arc::new(
        serenity::http::HttpBuilder::new("fixture")
            .proxy(format!("http://{address}"))
            .application_id(ApplicationId::new(1))
            .ratelimiter_disabled(true)
            .build(),
    );
    let cache = Arc::new(serenity::cache::Cache::new());
    if cached {
        let mut guild = Guild::default();
        guild.id = GuildId::new(10);
        guild.owner_id = UserId::new(OWNER);
        for (id, position) in ROLES {
            let mut role = Role::default();
            role.id = RoleId::new(id);
            role.guild_id = guild.id;
            role.position = position;
            guild.roles.insert(role.id, role);
        }
        for (id, roles) in [
            (OWNER, &[][..]),
            (MODERATOR, &[MIDDLE][..]),
            (ABOVE, &[TOP][..]),
            (EQUAL, &[MIDDLE][..]),
            (BELOW, &[BOTTOM][..]),
            (STALE, &[BOTTOM][..]),
            (UNKNOWN_ROLE, &[BOTTOM][..]),
        ] {
            guild.members.insert(UserId::new(id), member(id, roles));
        }
        let mut event: GuildCreateEvent =
            serde_json::from_value(serde_json::to_value(guild).unwrap()).unwrap();
        cache.update(&mut event);
    }
    let ctx = mod_reason_dm::fixture_context_for_dm_order_test(http, cache).await;
    Fixture {
        discord,
        server,
        ctx,
    }
}

async fn app() -> (Arc<crate::state::BotState>, std::path::PathBuf) {
    let path = std::env::temp_dir().join(format!("rank_{:032x}.db", rand::random::<u128>()));
    let app =
        crate::state::BotState::new(Default::default(), db::Db::open(&path, 2).unwrap()).unwrap();
    app.activation.mark_lock_held(true);
    let enrollment = db::enroll_guild(&app.db, 10, 100).await.unwrap().unwrap();
    app.tenant.activate(enrollment).await.unwrap();
    (app, path)
}

fn remove_app(app: Arc<crate::state::BotState>, path: std::path::PathBuf) {
    drop(app);
    crate::tenant::remove_sidecars(&path);
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
}

/// A shipped command, or a custom command whose plan ends with `plan_<step>`.
async fn command(app: &crate::state::BotState, name: &str, steps: &[PlanStep]) -> CommandDef {
    let config = app.configs.get(&app.db, 10).await.unwrap();
    let Some(step) = name.strip_prefix("plan_") else {
        return config.commands.get(name).expect("shipped").clone();
    };
    let mut command = config.commands.get("kick").expect("shipped").clone();
    command.name = name.into();
    let mut steps = steps.to_vec();
    steps.push(match step {
        "ban" => PlanStep::Ban { delete_days: 0 },
        "kick" => PlanStep::Kick,
        _ => PlanStep::Timeout { minutes: 5 },
    });
    command.behavior = Behavior::Plan { steps };
    command
}

fn refusal(name: &str, template: &str) -> String {
    jmodguard::templates::render_bounded(
        template,
        &BTreeMap::from([("command".into(), name.to_owned())]),
        2000,
    )
}

fn mutation(name: &str) -> &'static str {
    match name.trim_start_matches("plan_") {
        "ban" | "softban" => "PUT /api/v10/guilds/10/bans/",
        "kick" => "DELETE /api/v10/guilds/10/members/",
        _ => "PATCH /api/v10/guilds/10/members/",
    }
}

/// Runs one invocation; returns its result and every Discord request it made.
async fn invoke(
    fixture: &Fixture,
    app: &Arc<crate::state::BotState>,
    command: &CommandDef,
    actor: Member,
    target: u64,
    dm: bool,
) -> (Result<BehaviorOutcome>, Vec<String>) {
    {
        let mut discord = fixture.discord.lock();
        let slot_probe = discord.slot_probe.take();
        *discord = Discord {
            slot_probe,
            ..Discord::default()
        };
    }
    let env = CmdEnv {
        app,
        ctx: &fixture.ctx,
        cmd: command,
        guild_id: GuildId::new(10),
        channel_id: ChannelId::new(1),
        actor: actor.user.id,
        actor_member: actor,
        args: Args::new(&format!("{target} 5 reason")),
        dm,
        source_message: None,
    };
    let outcome = run(&env).await;
    let requests = std::mem::take(&mut fixture.discord.lock().requests);
    (outcome, requests)
}

/// Ban, softban, kick, timeout and custom-command moderation steps refuse a
/// member at or above the caller's highest role, and the server owner, before
/// Discord is called, as queued WebUI bans do. Rank comes from Discord's
/// current guild and member data, not a stale cache. The server owner outranks
/// every role, and someone outside the server is banned by ID.
#[tokio::test]
async fn moderation_commands_refuse_targets_not_below_the_caller() {
    let fixture = fixture(true).await;
    for name in [
        "ban",
        "softban",
        "kick",
        "timeout",
        "plan_ban",
        "plan_kick",
        "plan_timeout",
    ] {
        let (app, path) = app().await;
        let command = command(&app, name, &[]).await;
        let by_id = matches!(name, "ban" | "softban" | "plan_ban");
        let below = refusal(
            name,
            jmodguard::defaults::TARGET_ROLE_NOT_BELOW_MODERATOR_TEMPLATE,
        );
        let owner = refusal(name, jmodguard::defaults::CANNOT_MODERATE_OWNER_TEMPLATE);
        let unavailable = refusal(
            name,
            jmodguard::defaults::ROLE_HIERARCHY_UNAVAILABLE_TEMPLATE,
        );
        let mut cases = vec![
            (MODERATOR, &[MIDDLE][..], ABOVE, Some(&below)),
            (MODERATOR, &[MIDDLE][..], EQUAL, Some(&below)),
            (MODERATOR, &[MIDDLE][..], OWNER, Some(&owner)),
            (MODERATOR, &[MIDDLE][..], STALE, Some(&below)),
            (MODERATOR, &[MIDDLE][..], UNKNOWN_ROLE, Some(&unavailable)),
            // The invocation snapshot shows a role Discord no longer lists.
            (MODERATOR, &[TOP][..], EQUAL, Some(&below)),
            (MODERATOR, &[MIDDLE][..], BELOW, None),
            (OWNER, &[][..], ABOVE, None),
        ];
        if by_id {
            cases.extend([
                (MODERATOR, &[MIDDLE][..], NOT_MEMBER, None),
                (MODERATOR, &[MIDDLE][..], UNCACHED_ABOVE, Some(&below)),
                (MODERATOR, &[MIDDLE][..], UNREADABLE, Some(&unavailable)),
            ]);
        }
        for (actor, roles, target, refused) in cases {
            // A refusal must also come before the requested reason DM.
            let dm = refused.is_some() && matches!(name, "ban" | "kick");
            let (outcome, requests) =
                invoke(&fixture, &app, &command, member(actor, roles), target, dm).await;
            match refused {
                Some(message) => {
                    let error = outcome.err().unwrap_or_else(|| {
                        panic!("{name}: {actor} -> {target} must be refused: {requests:?}")
                    });
                    assert_eq!(&error.to_string(), message, "{name}: {actor} -> {target}");
                    assert!(
                        requests.iter().all(|line| line.starts_with("GET ")),
                        "{name}: {actor} -> {target} must not change Discord: {requests:?}"
                    );
                }
                None => {
                    if let Err(error) = outcome {
                        panic!("{name}: {actor} -> {target} failed: {error:#}; {requests:?}");
                    }
                    let sent = format!("{}{target}", mutation(name));
                    assert!(
                        requests.iter().any(|line| line.starts_with(&sent)),
                        "{name}: {actor} -> {target}: {requests:?}"
                    );
                }
            }
        }
        remove_app(app, path);
    }
    fixture.server.abort();
    let _ = fixture.server.await;
}

fn skipped_notice(name: &str) -> String {
    jmodguard::templates::render_bounded(
        jmodguard::defaults::PLAN_STEP_SKIPPED_TEMPLATE,
        &BTreeMap::from([
            ("step".into(), name.trim_start_matches("plan_").to_owned()),
            (
                "reason".into(),
                refusal(
                    name,
                    jmodguard::defaults::TARGET_ROLE_NOT_BELOW_MODERATOR_TEMPLATE,
                ),
            ),
        ]),
        2000,
    )
}

/// A plan rechecks rank before each moderation step: a target promoted, or a
/// caller demoted, after the plan started never reaches the moderation write.
/// The rendered reply reports the skipped step whatever the success template,
/// even when earlier steps' text fills Discord's message limit.
#[tokio::test]
async fn plans_recheck_rank_before_each_moderation_step() {
    let fixture = fixture(true).await;
    let long = "x".repeat(2000);
    for name in ["plan_ban", "plan_kick", "plan_timeout"] {
        let (app, path) = app().await;
        let skipped = skipped_notice(name);
        // The reply ends with the notice; a full-length body is cut to make room.
        for (template, earlier, expected) in [
            (
                "{response}",
                "first step",
                Some(format!("first step\n{skipped}")),
            ),
            ("Done!", "first step", Some(format!("Done!\n{skipped}"))),
            ("{response}", long.as_str(), None),
        ] {
            let mut command = command(
                &app,
                name,
                &[
                    PlanStep::Reply {
                        template: earlier.into(),
                    },
                    PlanStep::Wait { secs: 0 },
                ],
            )
            .await;
            command.response = template.into();
            for (actor, roles, target) in [
                (MODERATOR, &[MIDDLE][..], PROMOTED),
                (DEMOTED, &[TOP][..], BELOW),
            ] {
                let (outcome, requests) = invoke(
                    &fixture,
                    &app,
                    &command,
                    member(actor, roles),
                    target,
                    false,
                )
                .await;
                let outcome = outcome.unwrap_or_else(|error| {
                    panic!("{name}: {actor} -> {target} failed: {error:#}; {requests:?}")
                });
                assert!(
                    requests.iter().all(|line| line.starts_with("GET ")),
                    "{name}: {actor} -> {target} must not change Discord: {requests:?}"
                );
                let reply = crate::commands::render_outcome(&command, &outcome);
                if let Some(expected) = &expected {
                    assert_eq!(&reply, expected, "{name} {template}: {actor} -> {target}");
                }
                assert!(
                    reply.ends_with(&format!("\n{skipped}")) && reply.chars().count() <= 2000,
                    "{name} {template}: {actor} -> {target}: {reply}"
                );
            }
        }
        remove_app(app, path);
    }
    fixture.server.abort();
    let _ = fixture.server.await;
}

/// A ban command already refused by rank never holds the target's shared ban
/// slot, so an authorized queued ban for that member meanwhile can take it.
#[tokio::test]
async fn refused_ban_never_holds_the_shared_ban_slot() {
    let fixture = fixture(true).await;
    let (app, path) = app().await;
    let command = command(&app, "ban", &[]).await;
    fixture.discord.lock().slot_probe = Some((Arc::clone(&app), ABOVE));
    let (outcome, requests) = invoke(
        &fixture,
        &app,
        &command,
        member(MODERATOR, &[MIDDLE]),
        ABOVE,
        false,
    )
    .await;
    let probe = {
        let mut discord = fixture.discord.lock();
        discord.slot_probe = None;
        discord.slot_seen_held
    };
    assert_eq!(
        outcome.err().map(|error| error.to_string()),
        Some(refusal(
            "ban",
            jmodguard::defaults::TARGET_ROLE_NOT_BELOW_MODERATOR_TEMPLATE
        )),
        "{requests:?}"
    );
    assert!(!probe, "the refused ban held the slot: {requests:?}");
    remove_app(app, path);
    fixture.server.abort();
    let _ = fixture.server.await;
}

/// Notices for many skipped steps stay within one reply: the first in full,
/// then one summary naming every later skipped step.
#[tokio::test]
async fn many_skipped_steps_stay_within_the_reply_limit() {
    let fixture = fixture(true).await;
    let (app, path) = app().await;
    let mut command = command(
        &app,
        "plan_ban",
        &vec![PlanStep::Timeout { minutes: 5 }; 15],
    )
    .await;
    command.name = "moderation_review".into();
    command.response = "{response}".into();
    let (outcome, requests) = invoke(
        &fixture,
        &app,
        &command,
        member(MODERATOR, &[MIDDLE]),
        PROMOTED,
        false,
    )
    .await;
    let outcome = outcome.unwrap_or_else(|error| panic!("{error:#}; {requests:?}"));
    assert!(
        requests.iter().all(|line| line.starts_with("GET ")),
        "{requests:?}"
    );
    let reply = crate::commands::render_outcome(&command, &outcome);
    assert!(reply.chars().count() <= 2000, "{reply}");
    assert!(
        reply.contains("`timeout`") && reply.contains("`ban`"),
        "{reply}"
    );
    assert!(reply.ends_with("`timeout` ×14, `ban` ×1."), "{reply}");
    remove_app(app, path);
    fixture.server.abort();
    let _ = fixture.server.await;
}

/// Ban and plan ban steps check rank after the ban lookup that may wait on
/// Discord, right before bookkeeping and the ban: a target promoted during
/// that lookup is not banned, and leaves no pending ban attempt behind.
#[tokio::test]
async fn ban_rechecks_rank_after_the_ban_lookup() {
    let fixture = fixture(true).await;
    for name in ["ban", "plan_ban"] {
        let (app, path) = app().await;
        let mut command = command(&app, name, &[]).await;
        command.response = "{response}".into();
        let (outcome, requests) = invoke(
            &fixture,
            &app,
            &command,
            member(MODERATOR, &[MIDDLE]),
            PROMOTED_AT_HANDOFF,
            false,
        )
        .await;
        assert!(
            requests.iter().all(|line| line.starts_with("GET ")),
            "{name} must not ban: {requests:?}"
        );
        assert!(
            requests
                .iter()
                .any(|line| line.starts_with("GET /api/v10/guilds/10/bans/")),
            "{name} must reach the ban lookup: {requests:?}"
        );
        let below = refusal(
            name,
            jmodguard::defaults::TARGET_ROLE_NOT_BELOW_MODERATOR_TEMPLATE,
        );
        match name {
            "ban" => assert_eq!(outcome.err().map(|error| error.to_string()), Some(below)),
            _ => {
                let outcome = outcome.expect("a skipped step does not fail the plan");
                assert_eq!(
                    crate::commands::render_outcome(&command, &outcome),
                    skipped_notice(name)
                );
            }
        }
        let enrollment = crate::cases::capture(&app, 10).await.unwrap();
        let (store, scope) = app.tenant.live(enrollment).await.unwrap();
        assert_eq!(
            store
                .case_count(scope, crate::tenant::case_limits())
                .await
                .unwrap(),
            0,
            "{name} must not leave a ban attempt"
        );
        drop(store);
        remove_app(app, path);
    }
    fixture.server.abort();
    let _ = fixture.server.await;
}

/// Without the guild in the Gateway cache, rank comes from Discord's guild
/// read, as command admission's own fallback does.
#[tokio::test]
async fn uncached_guild_uses_discord_guild_data() {
    let fixture = fixture(false).await;
    for name in ["ban", "softban", "plan_ban"] {
        let (app, path) = app().await;
        let command = command(&app, name, &[]).await;
        let actor = || member(MODERATOR, &[MIDDLE]);
        let (outcome, requests) = invoke(&fixture, &app, &command, actor(), BELOW, false).await;
        if let Err(error) = outcome {
            panic!("{name}: {error:#}; {requests:?}");
        }
        let sent = format!("{}{BELOW}", mutation(name));
        assert!(
            requests.iter().any(|line| line.starts_with(&sent)),
            "{name}: {requests:?}"
        );
        let (outcome, requests) = invoke(&fixture, &app, &command, actor(), ABOVE, false).await;
        assert_eq!(
            outcome.err().map(|error| error.to_string()),
            Some(refusal(
                name,
                jmodguard::defaults::TARGET_ROLE_NOT_BELOW_MODERATOR_TEMPLATE
            )),
            "{name}: {requests:?}"
        );
        assert!(
            requests.iter().all(|line| line.starts_with("GET ")),
            "{name}: {requests:?}"
        );
        remove_app(app, path);
    }
    fixture.server.abort();
    let _ = fixture.server.await;
}

/// A caller admitted only through a command's granted role still meets the
/// role hierarchy: refused before any Discord write or reason DM when the
/// target is not below them, and allowed against a lower-ranked target.
#[tokio::test]
async fn granted_callers_still_meet_the_role_hierarchy() {
    let fixture = fixture(true).await;
    // No role in this server carries a moderation permission.
    let guild_roles = fixture
        .ctx
        .cache
        .guild(GuildId::new(10))
        .expect("cached guild")
        .roles
        .clone();
    for name in ["ban", "kick", "timeout"] {
        let (app, path) = app().await;
        let cfg = app.configs.get(&app.db, 10).await.unwrap();
        let mut command = command(&app, name, &[]).await;
        let caller = member(MODERATOR, &[MIDDLE]);
        let admit = |command: &CommandDef| {
            crate::commands::check_enforcement(
                &app,
                &cfg,
                command,
                &guild_roles,
                &caller,
                ChannelId::new(1),
            )
        };
        assert_eq!(
            admit(&command),
            Err("you don't have permission to use that command".to_owned()),
            "{name}"
        );
        command.grant_roles = vec![MIDDLE];
        assert_eq!(admit(&command), Ok(()), "{name}");

        let below = refusal(
            name,
            jmodguard::defaults::TARGET_ROLE_NOT_BELOW_MODERATOR_TEMPLATE,
        );
        for target in [ABOVE, EQUAL] {
            // The refusal must also come before the requested reason DM.
            let dm = name != "timeout";
            let (outcome, requests) =
                invoke(&fixture, &app, &command, caller.clone(), target, dm).await;
            assert_eq!(
                outcome.err().map(|error| error.to_string()),
                Some(below.clone()),
                "{name} -> {target}: {requests:?}"
            );
            assert!(
                requests.iter().all(|line| line.starts_with("GET ")),
                "{name} -> {target} must not change Discord: {requests:?}"
            );
        }
        let (outcome, requests) =
            invoke(&fixture, &app, &command, caller.clone(), BELOW, false).await;
        if let Err(error) = outcome {
            panic!("{name} -> {BELOW} failed: {error:#}; {requests:?}");
        }
        let sent = format!("{}{BELOW}", mutation(name));
        assert!(
            requests.iter().any(|line| line.starts_with(&sent)),
            "{name} -> {BELOW}: {requests:?}"
        );
        remove_app(app, path);
    }
    fixture.server.abort();
    let _ = fixture.server.await;
}
