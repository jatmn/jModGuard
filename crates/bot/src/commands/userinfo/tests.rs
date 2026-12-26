use crate::commands::mod_reason_dm::fixture_context_for_dm_order_test as test_context;
use crate::state::BotState;
use serenity::all::{Cache, Guild, GuildCreateEvent, Member, Role, RoleId, User, UserId};
use serenity::model::channel::{Message, MessageFlags};
use serenity::model::id::{ChannelId, GuildId, MessageId};
use serenity::model::permissions::Permissions;
use std::path::PathBuf;
use std::sync::Arc;

const GUILD: u64 = 10;
const ACTOR: u64 = 7;
const ROLE: u64 = 50;
const DM: u64 = 80;

/// Drops the bot state before it removes the database files.
struct TempApp {
    app: Option<Arc<BotState>>,
    path: PathBuf,
}

impl Drop for TempApp {
    fn drop(&mut self) {
        drop(self.app.take());
        crate::tenant::remove_sidecars(&self.path);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", self.path.display()));
        }
    }
}

fn request_json(raw: &str) -> serde_json::Value {
    let (_, body) = raw
        .split_once("\r\n\r\n")
        .unwrap_or_else(|| panic!("request had no body: {raw}"));
    serde_json::from_str(body).unwrap_or_else(|error| panic!("{error} in {body}"))
}

/// Channel posts and deferred edits put the message at the top level. The
/// initial interaction callback wraps that same object in `data`.
fn message_fields(raw: &str) -> serde_json::Value {
    let payload = request_json(raw);
    payload
        .get("data")
        .filter(|data| data.is_object())
        .cloned()
        .unwrap_or(payload)
}

async fn capturing_proxy() -> (
    serenity::http::Http,
    Arc<parking_lot::Mutex<Vec<String>>>,
    tokio::task::JoinHandle<()>,
) {
    use tokio::io::AsyncWriteExt;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let captured = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let slot = Arc::clone(&captured);
    let server = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let request = crate::logging::tests::read_proxied_request(&mut stream)
                .await
                .unwrap();
            let request = String::from_utf8(request).unwrap();
            let route = request.lines().next().unwrap_or_default();
            if let Some(response) =
                crate::commands::mod_reason_dm::fixture_owned_guild_response(route, ACTOR)
            {
                let _ = stream.write_all(response.as_bytes()).await;
                continue;
            }
            let (status, body) = if route.starts_with("POST ")
                && route.contains("/users/@me/channels")
            {
                assert_eq!(
                    &request_json(&request)["recipient_id"],
                    &serde_json::json!(ACTOR.to_string())
                );
                (
                    "200 OK",
                    serde_json::json!({
                        "id": DM.to_string(),
                        "type": 1,
                        "recipients": [StatsDispatch::author()],
                    })
                    .to_string(),
                )
            } else if (route.starts_with("POST ") && route.contains("/messages"))
                || route.contains("/webhooks/")
                    && (route.starts_with("PATCH ") || route.starts_with("POST "))
            {
                let mut message = Message::default();
                message.id = MessageId::new(77);
                if route.contains("/webhooks/") {
                    let payload = request_json(&request);
                    message.content = payload["content"].as_str().unwrap_or_default().to_owned();
                    message.flags = payload["flags"]
                        .as_u64()
                        .map(MessageFlags::from_bits_retain);
                }
                ("200 OK", serde_json::to_string(&message).unwrap())
            } else {
                ("204 No Content", String::new())
            };
            slot.lock().push(request);
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes()).await;
        }
    });
    let http = serenity::http::HttpBuilder::new("fixture")
        .proxy(format!("http://{address}"))
        .application_id(serenity::model::id::ApplicationId::new(1))
        .ratelimiter_disabled(true)
        .build();
    (http, captured, server)
}

/// One guild, one caller and the payload-capturing Discord proxy for the
/// real prefix (`handle_prefix`) and slash (`handle_interaction`) dispatch.
struct StatsDispatch {
    server: tokio::task::JoinHandle<()>,
    ctx: serenity::client::Context,
    http: Arc<serenity::http::Http>,
    cache: Arc<Cache>,
    captured: Arc<parking_lot::Mutex<Vec<String>>>,
    cfg: Arc<crate::state::CachedGuildConfig>,
    temp: TempApp,
}

impl Drop for StatsDispatch {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl StatsDispatch {
    async fn open() -> Self {
        let path =
            std::env::temp_dir().join(format!("stats_dispatch_{:032x}.db", rand::random::<u128>()));
        let app =
            BotState::new(Default::default(), crate::db::Db::open(&path, 2).unwrap()).unwrap();
        app.activation.mark_lock_held(true);
        let cfg = app.configs.get(&app.db, GUILD).await.unwrap();
        let cache = Arc::new(Cache::new());
        let (http, captured, server) = capturing_proxy().await;
        let http = Arc::new(http);
        let ctx = test_context(Arc::clone(&http), Arc::clone(&cache)).await;
        Self {
            server,
            ctx,
            http,
            cache,
            captured,
            cfg,
            temp: TempApp {
                app: Some(app),
                path,
            },
        }
    }

    fn app(&self) -> &Arc<BotState> {
        self.temp.app.as_ref().unwrap()
    }

    fn install(&self, permissions: Permissions) {
        let mut guild = Guild::default();
        guild.id = GuildId::new(GUILD);
        guild.owner_id = UserId::new(99);
        for (id, permissions) in [(GUILD, Permissions::empty()), (ROLE, permissions)] {
            let mut role = Role::default();
            role.id = RoleId::new(id);
            role.guild_id = guild.id;
            role.permissions = permissions;
            guild.roles.insert(role.id, role);
        }
        guild.members.insert(UserId::new(ACTOR), Self::caller());
        let mut event: GuildCreateEvent =
            serde_json::from_value(serde_json::to_value(guild).unwrap()).unwrap();
        self.cache.update(&mut event);
    }

    fn author() -> User {
        let mut author = User::default();
        author.id = UserId::new(ACTOR);
        author.name = "mod".into();
        author
    }

    fn caller() -> Member {
        let mut member = Member::default();
        member.user = Self::author();
        member.guild_id = GuildId::new(GUILD);
        member.roles = vec![RoleId::new(ROLE)];
        member
    }

    async fn prefix(&self, content: &str) {
        let partial: serenity::model::guild::PartialMember =
            serde_json::from_value(serde_json::json!({
                "deaf": false, "joined_at": null, "mute": false, "nick": null,
                "roles": [ROLE.to_string()], "pending": false, "premium_since": null,
                "guild_id": GUILD.to_string(), "user": null, "permissions": null,
                "unusual_dm_activity_until": null, "avatar": null, "banner": null,
                "avatar_decoration_data": null,
            }))
            .unwrap();
        let mut message = Message::default();
        message.id = MessageId::new(9);
        message.content = content.into();
        message.guild_id = Some(GuildId::new(GUILD));
        message.channel_id = ChannelId::new(2);
        message.author = Self::author();
        message.member = Some(Box::new(partial));
        crate::commands::handle_prefix(
            self.app(),
            self.http.as_ref(),
            &self.cache,
            Arc::clone(&self.cfg),
            &message,
            Some(&self.ctx),
        )
        .await
        .unwrap();
    }

    async fn slash(&self, name: &str) {
        let interaction: serenity::model::application::Interaction =
            serde_json::from_value(serde_json::json!({
                "id": "1", "application_id": "1", "type": 2, "token": "token", "version": 1,
                "guild_id": GUILD.to_string(), "channel_id": "2", "locale": "en-US",
                "app_permissions": "0", "entitlements": [],
                "authorizing_integration_owners": {}, "attachment_size_limit": 10000000,
                "user": Self::author(), "member": Self::caller(),
                "data": {"id": "3", "name": name, "type": 1, "options": [], "resolved": {}}
            }))
            .unwrap();
        // Keep the future on the heap so nested debug frames fit on the test thread.
        Box::pin(crate::commands::handle_interaction(
            self.app(),
            &self.ctx,
            interaction,
        ))
        .await;
    }

    /// Reply bodies sent to Discord (non-empty content or embeds), in order,
    /// with the HTTP route; the slash defer callback is left out.
    fn replies(&self) -> Vec<(String, serde_json::Value)> {
        std::mem::take(&mut *self.captured.lock())
            .iter()
            .filter(|raw| raw.starts_with("POST ") || raw.starts_with("PATCH "))
            .map(|raw| {
                (
                    raw.lines().next().unwrap_or_default().to_string(),
                    message_fields(raw),
                )
            })
            .filter(|(_, payload)| {
                payload["content"]
                    .as_str()
                    .is_some_and(|text| !text.is_empty())
                    || payload["embeds"].as_array().is_some_and(|e| !e.is_empty())
            })
            .collect()
    }
}

#[tokio::test]
async fn usage_prefix_errors_and_help_agree() {
    let fx = StatsDispatch::open().await;
    fx.install(Permissions::MANAGE_GUILD);

    for (input, problem, usage, example, help) in [
        (
            "!ban",
            "I need a user",
            "`!ban <user> [--dm] [--minutes N] [reason]`",
            "`!ban 42 --minutes 60 repeated spam`",
            "`!help ban`",
        ),
        (
            "!purge later",
            "`count`",
            "`!purge [count]`",
            "`!purge 10`",
            "`!help purge`",
        ),
    ] {
        fx.prefix(input).await;
        assert_eq!(fx.captured.lock().len(), 1, "{input}");
        let replies = fx.replies();
        let [(route, payload)] = replies.as_slice() else {
            panic!("{input} should send one usage reply: {replies:?}");
        };
        assert!(route.contains("/channels/2/messages"), "{route}");
        let content = payload["content"].as_str().unwrap();
        assert!(
            content.contains(problem)
                && content.contains(&format!("Usage: {usage}"))
                && content.contains(&format!("Example: {example}"))
                && content.contains(help),
            "{input}: {content}"
        );
        assert_eq!(payload["allowed_mentions"]["parse"], serde_json::json!([]));
    }
}

#[tokio::test]
async fn stats_needs_a_system_admin_not_just_a_server_admin() {
    let fx = StatsDispatch::open().await;
    fx.install(Permissions::MANAGE_GUILD | Permissions::VIEW_CHANNEL);
    let (db, actor, guild) = (&fx.app().db, ACTOR as i64, GUILD as i64);
    crate::db::enroll_guild(db, guild, 10).await.unwrap();
    // An approved server and its server admin still do not open these commands.
    crate::db::grant_server_admin(db, actor).await.unwrap();
    let (grant, _) = crate::db::server_admin_enrollments(db, actor)
        .await
        .unwrap();
    crate::db::request_server_enrollment(db, actor, grant.grant_id, guild, "Test".into())
        .await
        .unwrap();
    let request = crate::db::pending_server_enrollments(db)
        .await
        .unwrap()
        .remove(0)
        .request_id;
    crate::db::approve_server_enrollment(db, guild, request.clone(), 11)
        .await
        .unwrap();
    crate::db::finish_server_enrollment(db, guild, actor, request)
        .await
        .unwrap();
    for granted in [false, true] {
        if granted {
            let grant = crate::db::ControlOp::GrantSystemAdmin { user_id: actor };
            crate::db::apply_control(db, None, grant, None)
                .await
                .unwrap();
        }
        for slash in [false, true] {
            if slash {
                fx.slash("stats").await;
            } else {
                fx.prefix("!stats").await;
            }
            let private_ack = fx.captured.lock().iter().any(|raw| {
                raw.lines()
                    .next()
                    .is_some_and(|route| route.contains("/interactions/1/token/callback"))
                    && request_json(raw)["data"]["flags"]
                        .as_u64()
                        .is_some_and(|flags| flags & MessageFlags::EPHEMERAL.bits() != 0)
            });
            let replies = fx.replies();
            let [(route, reply)] = &replies[..] else {
                panic!("slash {slash}: {replies:?}");
            };
            let title = &reply["embeds"][0]["title"];
            if !granted {
                assert_eq!(
                    reply["content"],
                    "you don't have permission to use that command"
                );
                assert!(title.is_null(), "slash {slash}: {reply}");
                continue;
            }
            assert_eq!(*title, format!("{} Status", jmodguard::emoji::STATUS));
            let private = if slash {
                private_ack && route.contains("/webhooks/")
            } else {
                route.contains(&format!("/channels/{DM}/messages"))
            };
            assert!(private, "slash {slash}: {route}");
        }
    }
}

/// Case reasons can name a private thread. Only a caller who may manage threads
/// in its parent channel sees the thread's ID.
#[test]
fn private_thread_ids_in_case_reasons_are_redacted_for_other_callers() {
    use serenity::model::channel::{ChannelType, GuildChannel};
    let mut guild = Guild::default();
    guild.id = GuildId::new(GUILD);
    guild.owner_id = UserId::new(99);
    for (id, permissions) in [
        (GUILD, Permissions::VIEW_CHANNEL),
        (ROLE, Permissions::MANAGE_THREADS),
    ] {
        let mut role = Role::default();
        role.id = RoleId::new(id);
        role.permissions = permissions;
        guild.roles.insert(role.id, role);
    }
    let mut parent = GuildChannel::default();
    parent.id = ChannelId::new(100);
    parent.guild_id = guild.id;
    let mut thread = parent.clone();
    thread.id = ChannelId::new(101);
    thread.parent_id = Some(parent.id);
    thread.kind = ChannelType::PrivateThread;
    guild.channels.insert(parent.id, parent);
    guild.threads.push(thread);
    let reason = "spam in <#100> and <#101>";
    for (roles, visible) in [(&[][..], false), (&[RoleId::new(ROLE)][..], true)] {
        let view = super::ChannelView {
            guild: &guild,
            actor_id: UserId::new(ACTOR),
            actor_roles: roles,
        };
        let line = super::redact_unviewable_channel_mentions(reason, Some(view));
        assert!(line.contains("<#100>"), "{line}");
        assert_eq!(line.contains("101"), visible, "{line}");
    }
}

/// A channel that is hidden from only this caller is neither named nor
/// identified in the voice line of their `!userinfo` reply.
#[test]
fn a_voice_channel_hidden_from_the_caller_is_not_reported() {
    use serenity::model::channel::{GuildChannel, PermissionOverwrite, PermissionOverwriteType};
    let (guild_id, target) = (GuildId::new(GUILD), UserId::new(42));
    let mut guild = Guild::default();
    guild.id = guild_id;
    guild.owner_id = UserId::new(99);
    let mut everyone = Role::default();
    everyone.id = RoleId::new(GUILD);
    everyone.permissions = Permissions::VIEW_CHANNEL;
    guild.roles.insert(everyone.id, everyone);
    let mut channel = GuildChannel::default();
    channel.id = ChannelId::new(100);
    channel.guild_id = guild_id;
    channel.name = "Secret".into();
    channel.permission_overwrites = vec![PermissionOverwrite {
        kind: PermissionOverwriteType::Member(UserId::new(ACTOR)),
        allow: Permissions::empty(),
        deny: Permissions::VIEW_CHANNEL,
    }];
    guild.channels.insert(channel.id, channel);
    let state = serde_json::from_value(serde_json::json!({
        "channel_id": "100", "deaf": false, "guild_id": "10", "mute": false,
        "self_deaf": false, "self_mute": false, "self_stream": null, "self_video": false,
        "session_id": "fixture", "suppress": false, "user_id": "42",
    }))
    .unwrap();
    guild.voice_states.insert(target, state);
    let cache = Cache::new();
    let mut event: GuildCreateEvent =
        serde_json::from_value(serde_json::to_value(guild).unwrap()).unwrap();
    cache.update(&mut event);
    for (actor, visible) in [(ACTOR, false), (8, true)] {
        let actor = UserId::new(actor);
        let snapshot = super::capture_member_snapshot(guild_id, target, actor, &[], &cache);
        let voice = super::format_voice(&snapshot.voice);
        assert_eq!(voice.contains("Secret"), visible, "{voice}");
        assert_eq!(voice.contains("100"), visible, "{voice}");
    }
}
