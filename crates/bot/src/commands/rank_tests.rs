use super::*;
use crate::types::PlanStep;
use serenity::model::event::GuildCreateEvent;
use serenity::model::guild::{Guild, Member, Role};
use serenity::model::id::{ApplicationId, GuildId, RoleId, UserId};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const OWNER: u64 = 11;
const MODERATOR: u64 = 7;
const ABOVE: u64 = 91;
const EQUAL: u64 = 92;
const BELOW: u64 = 93;
const NOT_MEMBER: u64 = 94;
const UNREADABLE: u64 = 95;
const UNCACHED_ABOVE: u64 = 96;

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

async fn fixture_server(listener: tokio::net::TcpListener, requests: Arc<Mutex<Vec<String>>>) {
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
        let (status, body) = if line.starts_with("GET ") && path.contains("/bans/") {
            (404, r#"{"code":10026,"message":"Unknown Ban"}"#.to_owned())
        } else if line.starts_with("GET ") && path.contains("/members/") {
            match user {
                NOT_MEMBER => (
                    404,
                    r#"{"code":10007,"message":"Unknown Member"}"#.to_owned(),
                ),
                UNCACHED_ABOVE => (200, member_json(user, &[30])),
                _ => (
                    403,
                    r#"{"code":50001,"message":"Missing Access"}"#.to_owned(),
                ),
            }
        } else if line.starts_with("PATCH ") {
            (200, member_json(user, &[]))
        } else if line.starts_with("PUT ") || line.starts_with("DELETE ") {
            (204, String::new())
        } else {
            (404, r#"{"code":0,"message":"Not Found"}"#.to_owned())
        };
        requests.lock().unwrap().push(line);
        let response = format!(
            "HTTP/1.1 {status} Fixture\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(response.as_bytes()).await.unwrap();
    }
}

/// Ban, softban, kick, timeout and custom-command moderation steps refuse a
/// member at or above the caller's highest role, and the server owner, before
/// Discord is called, as queued WebUI bans do. The server owner outranks every
/// role, and someone outside the server is banned by ID without a rank check.
#[tokio::test]
async fn moderation_commands_refuse_targets_not_below_the_caller() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(fixture_server(listener, Arc::clone(&requests)));
    let http = Arc::new(
        serenity::http::HttpBuilder::new("fixture")
            .proxy(format!("http://{address}"))
            .application_id(ApplicationId::new(1))
            .ratelimiter_disabled(true)
            .build(),
    );
    let cache = Arc::new(serenity::cache::Cache::new());
    let mut guild = Guild::default();
    guild.id = GuildId::new(10);
    guild.owner_id = UserId::new(OWNER);
    for (id, position) in [(30, 30), (20, 20), (10, 10)] {
        let mut role = Role::default();
        role.id = RoleId::new(id);
        role.guild_id = guild.id;
        role.position = position;
        guild.roles.insert(role.id, role);
    }
    for (id, roles) in [
        (OWNER, &[][..]),
        (MODERATOR, &[20][..]),
        (ABOVE, &[30][..]),
        (EQUAL, &[20][..]),
        (BELOW, &[10][..]),
    ] {
        let mut member = Member::default();
        member.guild_id = guild.id;
        member.user.id = UserId::new(id);
        member.user.name = format!("user{id}");
        member.roles = roles.iter().map(|id| RoleId::new(*id)).collect();
        guild.members.insert(member.user.id, member);
    }
    let cached_members = guild.members.clone();
    let mut event: GuildCreateEvent =
        serde_json::from_value(serde_json::to_value(guild).unwrap()).unwrap();
    cache.update(&mut event);
    let ctx = mod_reason_dm::fixture_context_for_dm_order_test(http, cache).await;

    // (command, mutation request prefix, can ban by ID)
    let commands = [
        ("ban", "PUT /api/v10/guilds/10/bans/", true),
        ("softban", "PUT /api/v10/guilds/10/bans/", true),
        ("kick", "DELETE /api/v10/guilds/10/members/", false),
        ("timeout", "PATCH /api/v10/guilds/10/members/", false),
        ("plan_ban", "PUT /api/v10/guilds/10/bans/", true),
        ("plan_kick", "DELETE /api/v10/guilds/10/members/", false),
        ("plan_timeout", "PATCH /api/v10/guilds/10/members/", false),
    ];
    for (name, mutation, by_id) in commands {
        let path = std::env::temp_dir().join(format!("rank_{:032x}.db", rand::random::<u128>()));
        let app = Arc::new(
            crate::state::BotState::new(Default::default(), db::Db::open(&path, 2).unwrap())
                .unwrap(),
        );
        app.activation.mark_lock_held(true);
        let enrollment = db::enroll_guild(&app.db, 10, 100).await.unwrap().unwrap();
        app.tenant.activate(enrollment).await.unwrap();
        let config = app.configs.get(&app.db, 10).await.unwrap();
        let command = match name.strip_prefix("plan_") {
            None => config.commands.get(name).expect("shipped").clone(),
            Some(step) => {
                let mut command = config.commands.get("kick").expect("shipped").clone();
                command.name = name.into();
                command.behavior = Behavior::Plan {
                    steps: vec![match step {
                        "ban" => PlanStep::Ban { delete_days: 0 },
                        "kick" => PlanStep::Kick,
                        _ => PlanStep::Timeout { minutes: 5 },
                    }],
                };
                command
            }
        };
        let refusal = |template: &str| {
            jmodguard::templates::render_bounded(
                template,
                &std::collections::BTreeMap::from([("command".into(), name.to_owned())]),
                2000,
            )
        };
        let below = refusal(jmodguard::defaults::TARGET_ROLE_NOT_BELOW_MODERATOR_TEMPLATE);
        let owner = refusal(jmodguard::defaults::CANNOT_MODERATE_OWNER_TEMPLATE);
        let unavailable = refusal(jmodguard::defaults::ROLE_HIERARCHY_UNAVAILABLE_TEMPLATE);
        let mut cases = vec![
            (MODERATOR, ABOVE, Some(below.clone())),
            (MODERATOR, EQUAL, Some(below.clone())),
            (MODERATOR, OWNER, Some(owner)),
            (MODERATOR, BELOW, None),
            (OWNER, ABOVE, None),
        ];
        if by_id {
            cases.extend([
                (MODERATOR, NOT_MEMBER, None),
                (MODERATOR, UNCACHED_ABOVE, Some(below)),
                (MODERATOR, UNREADABLE, Some(unavailable)),
            ]);
        }
        for (actor, target, refused) in cases {
            requests.lock().unwrap().clear();
            let env = CmdEnv::new(
                &app,
                &ctx,
                &command,
                GuildId::new(10),
                ChannelId::new(1),
                UserId::new(actor),
                cached_members[&UserId::new(actor)].clone(),
                Args::new(&format!("{target} 5 reason")),
                false,
                None,
            );
            let outcome = run(&env).await;
            let requests = requests.lock().unwrap().clone();
            let mutated = requests
                .iter()
                .any(|line| line.starts_with(&format!("{mutation}{target}")));
            match refused {
                Some(message) => {
                    let error = outcome.err().unwrap_or_else(|| {
                        panic!("{name}: {actor} -> {target} must be refused: {requests:?}")
                    });
                    assert_eq!(error.to_string(), message, "{name}: {actor} -> {target}");
                    assert!(
                        !requests.iter().any(|line| !line.starts_with("GET ")),
                        "{name}: {actor} -> {target} must not reach Discord: {requests:?}"
                    );
                }
                None => {
                    if let Err(error) = outcome {
                        panic!("{name}: {actor} -> {target} failed: {error:#}; {requests:?}");
                    }
                    assert!(mutated, "{name}: {actor} -> {target}: {requests:?}");
                }
            }
        }
        drop(config);
        drop(app);
        crate::tenant::remove_sidecars(&path);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }
    server.abort();
    let _ = server.await;
}
