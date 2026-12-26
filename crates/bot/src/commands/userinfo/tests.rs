use crate::commands::mod_reason_dm::fixture_context_for_dm_order_test as test_context;
use crate::logging::CoreTemplate;
use crate::state::BotState;
use crate::types::{Behavior, CommandDef, PlanStep};
use serenity::all::{Cache, Guild, GuildCreateEvent, Member, Role, RoleId, User, UserId};
use serenity::model::channel::{Message, MessageFlags};
use serenity::model::id::{ChannelId, GuildId, MessageId};
use serenity::model::permissions::Permissions;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

const GUILD: u64 = 10;
const ACTOR: u64 = 7;
const ROLE: u64 = 50;
const DM: u64 = 80;

struct TempDbPath(PathBuf);

impl Drop for TempDbPath {
    fn drop(&mut self) {
        crate::tenant::remove_sidecars(&self.0);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", self.0.display()));
        }
    }
}

struct TempApp {
    // Field drop order matters: drop BotState handles before TempDbPath unlinks files.
    app: Arc<BotState>,
    _cleanup: TempDbPath,
}

impl TempApp {
    fn open(core: Option<&CoreTemplate>, prefix: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("{prefix}_{:032x}.db", rand::random::<u128>()));
        if let Some(core) = core {
            core.copy_to(&path);
        }
        let app =
            BotState::new(Default::default(), crate::db::Db::open(&path, 2).unwrap()).unwrap();
        app.activation.mark_lock_held(true);
        Self {
            app,
            _cleanup: TempDbPath(path),
        }
    }
}

fn default_cmd(name: &str) -> CommandDef {
    jmodguard::defaults::default_commands()
        .into_iter()
        .find(|cmd| cmd.name == name)
        .unwrap_or_else(|| panic!("missing default command {name}"))
}

fn make_role(guild_id: u64, id: u64, name: &str, permissions: Permissions) -> Role {
    let mut role = Role::default();
    role.id = RoleId::new(id);
    role.guild_id = GuildId::new(guild_id);
    role.name = name.into();
    role.permissions = permissions;
    role
}

fn cache_guild(cache: &Cache, guild: Guild) {
    let mut event: GuildCreateEvent =
        serde_json::from_value(serde_json::to_value(guild).unwrap()).unwrap();
    cache.update(&mut event);
}

fn target_member(guild_id: u64, user_id: u64, nick: Option<&str>) -> Member {
    let mut user = User::default();
    user.id = UserId::new(user_id);
    user.name = "targetuser".into();
    user.global_name = Some("Target Display".into());
    let mut member = Member::default();
    member.user = user;
    member.guild_id = GuildId::new(guild_id);
    member.nick = nick.map(str::to_string);
    member.roles = vec![RoleId::new(ROLE)];
    member.joined_at = Some(serenity::model::prelude::Timestamp::now());
    member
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
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let captured = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let slot = Arc::clone(&captured);
    let server = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut request = Vec::new();
            let mut header_end = None;
            loop {
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    break;
                }
                request.extend_from_slice(&buf[..n]);
                header_end = header_end.or_else(|| {
                    request
                        .windows(4)
                        .position(|w| w == b"\r\n\r\n")
                        .map(|i| i + 4)
                });
                if let Some(end) = header_end {
                    let length = String::from_utf8_lossy(&request[..end])
                        .lines()
                        .find_map(|line| {
                            let (k, v) = line.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse::<usize>().ok())?
                        })
                        .unwrap_or(0);
                    if request.len() >= end + length {
                        break;
                    }
                }
            }
            let request = String::from_utf8_lossy(&request).into_owned();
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
    async fn open(core: Option<&CoreTemplate>, custom: Vec<CommandDef>) -> Self {
        let temp = TempApp::open(core, "stats_embed_dispatch");
        let mut commands = jmodguard::defaults::default_commands()
            .into_iter()
            .map(|cmd| (cmd.name.clone(), cmd))
            .collect::<HashMap<_, _>>();
        for custom in custom {
            crate::db::upsert_command(&temp.app.db, GUILD as i64, &custom.name, &custom)
                .await
                .unwrap();
            commands.insert(custom.name.clone(), custom);
        }
        let cache = Arc::new(Cache::new());
        let (http, captured, server) = capturing_proxy().await;
        let http = Arc::new(http);
        let ctx = test_context(Arc::clone(&http), Arc::clone(&cache)).await;
        let cfg = Arc::new(crate::state::CachedGuildConfig {
            version: 1,
            durable_version: 1,
            loaded_at: std::time::Instant::now(),
            settings: crate::types::GuildSettings {
                prefix: "!".into(),
                ..Default::default()
            },
            rules: Default::default(),
            commands,
            templates: Default::default(),
            log_channels: Default::default(),
            known_bad_hashes: Default::default(),
            known_spam: Default::default(),
            log_filters: Default::default(),
            regexes: crate::state::BadwordMatcher::default(),
            custom_words: Default::default(),
            custom_patterns: Default::default(),
        });
        Self {
            server,
            ctx,
            http,
            cache,
            captured,
            cfg,
            temp,
        }
    }

    fn app(&self) -> &Arc<BotState> {
        &self.temp.app
    }

    fn install(&self, permissions: Permissions) {
        let mut guild = Guild::default();
        guild.id = GuildId::new(GUILD);
        guild.owner_id = UserId::new(99);
        guild.name = "fixture".into();
        guild.roles.insert(
            RoleId::new(GUILD),
            make_role(GUILD, GUILD, "", Permissions::empty()),
        );
        guild.roles.insert(
            RoleId::new(ROLE),
            make_role(GUILD, ROLE, "Staff", permissions),
        );
        let mut caller = target_member(GUILD, ACTOR, None);
        caller.user.name = "mod".into();
        caller.roles = vec![RoleId::new(ROLE)];
        guild.members.insert(caller.user.id, caller);
        cache_guild(&self.cache, guild);
    }

    fn author() -> User {
        let mut author = User::default();
        author.id = UserId::new(ACTOR);
        author.name = "mod".into();
        author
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
        self.slash_with_options(name, serde_json::json!([])).await;
    }

    async fn slash_with_options(&self, name: &str, options: serde_json::Value) {
        let mut member = Member::default();
        member.user = Self::author();
        member.guild_id = GuildId::new(GUILD);
        member.roles = vec![RoleId::new(ROLE)];
        let interaction: serenity::model::application::Interaction =
            serde_json::from_value(serde_json::json!({
                "id": "1", "application_id": "1", "type": 2, "token": "token", "version": 1,
                "guild_id": GUILD.to_string(), "channel_id": "2", "locale": "en-US",
                "app_permissions": "0", "entitlements": [],
                "authorizing_integration_owners": {}, "attachment_size_limit": 10000000,
                "user": Self::author(), "member": member,
                "data": {"id": "3", "name": name, "type": 1, "options": options, "resolved": {}}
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

    async fn slash_help(&self, command: &str) -> String {
        self.slash_with_options(
            "help",
            serde_json::json!([{"name": "command", "type": 3, "value": command}]),
        )
        .await;
        self.sent(&format!("slash help {command}"))["content"]
            .as_str()
            .unwrap()
            .to_owned()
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

    fn sent(&self, label: &str) -> serde_json::Value {
        let replies = self.replies();
        assert_eq!(replies.len(), 1, "{label}: {replies:?}");
        replies.into_iter().next().unwrap().1
    }
}

#[tokio::test]
async fn usage_prefix_errors_and_help_agree() {
    let mut fx = StatsDispatch::open(None, Vec::new()).await;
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
            "`b 42 --minutes later",
            "Ban duration must be a positive whole number of minutes.",
            "`` `b <user> [--dm] [--minutes N] [reason] ``",
            "`` `b 42 --minutes 60 repeated spam ``",
            "`` `help ban ``",
        ),
        (
            "!purge later",
            "`count`",
            "`!purge [count]`",
            "`!purge 10`",
            "`!help purge`",
        ),
        (
            "!mute 42 later",
            "`minutes`",
            "`!mute <user> [minutes [reason]]`",
            "`!mute 42 60 repeated spam`",
            "`!help timeout`",
        ),
        (
            "!logchannel set mod_action",
            "Missing argument `channel`.",
            "`!logchannel set <event> <#channel>`",
            "`!logchannel set mod_action <#42>`",
            "`!help logchannel`",
        ),
    ] {
        Arc::get_mut(&mut fx.cfg).unwrap().settings.prefix = input[..1].to_owned();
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

    Arc::get_mut(&mut fx.cfg).unwrap().settings.prefix = "!".into();
    for input in ["!warn", "!help warn"] {
        fx.prefix(input).await;
        let text = fx.sent(input)["content"].as_str().unwrap().to_owned();
        assert!(
            text.contains("Usage: `!warn <user> [reason]`"),
            "{input}: {text}"
        );
    }

    fx.install(Permissions::MODERATE_MEMBERS);
    fx.prefix("!mute 42 repeated spam").await;
    let content = fx.sent("timeout reason without minutes")["content"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        content.contains("Invalid argument `minutes`.")
            && content.contains("Usage: `!mute <user> [minutes [reason]]`"),
        "{content}"
    );
}

#[tokio::test]
async fn usage_slash_errors_help_and_zero_purge() {
    let fx = StatsDispatch::open(None, Vec::new()).await;

    // 1. Zero purge rejected in both prefix and slash without GET/DELETE requests.
    fx.install(Permissions::MANAGE_MESSAGES);
    for slash in [false, true] {
        if slash {
            fx.slash_with_options(
                "purge",
                serde_json::json!([{"name": "count", "type": 4, "value": 0}]),
            )
            .await;
        } else {
            fx.prefix("!purge 0").await;
        }
        assert!(
            fx.captured.lock().iter().all(|raw| {
                let route = raw.lines().next().unwrap_or_default();
                !route.starts_with("GET ") && !route.starts_with("DELETE ")
            }),
            "zero count reached Discord message retrieval (slash={slash})"
        );
        let content = fx.sent("zero purge count")["content"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(content.contains("Invalid argument `count`."), "{content}");
    }

    // 2. Slash errors keep the failed action and show registered options; /help agrees.
    fx.install(Permissions::MANAGE_GUILD);
    for (command, options, problem, usage, example, help_cmd) in [
        (
            "testregex",
            serde_json::json!([
                {"name": "pattern", "type": 3, "value": "["},
                {"name": "sample", "type": 3, "value": "example spam"}
            ]),
            "Invalid argument `pattern`.",
            "/testregex pattern:<pattern> sample:<sample>",
            "/testregex pattern:spam sample:example spam",
            Some("`/help command:testregex`"),
        ),
        (
            "template",
            serde_json::json!([
                {"name": "action", "type": 3, "value": "set"},
                {"name": "event", "type": 3, "value": "mod_action"}
            ]),
            "Missing argument `text`.",
            "/template action:set event:<event> text:<text>",
            "/template action:set event:mod_action text:Please read the rules",
            None,
        ),
        (
            "logchannel",
            serde_json::json!([
                {"name": "action", "type": 3, "value": "set"},
                {"name": "event", "type": 3, "value": "mod_action"}
            ]),
            "Missing argument `channel`.",
            "/logchannel action:set event:<event> channel:<channel>",
            "/logchannel action:set event:mod_action channel:<#42>",
            None,
        ),
        (
            "rule",
            serde_json::json!([
                {"name": "name", "type": 3, "value": "mention_spam"},
                {"name": "action", "type": 3, "value": "dryrun"},
                {"name": "value", "type": 3, "value": "maybe"}
            ]),
            "Invalid argument `value`.",
            "/rule name:<name> action:dryrun [value:<value>]",
            "/rule name:mention_spam action:dryrun value:on",
            None,
        ),
    ] {
        fx.slash_with_options(command, options).await;
        let text = fx.sent(command)["content"].as_str().unwrap().to_owned();
        assert!(
            text.contains(problem)
                && text.contains(&format!("Usage: `{usage}`"))
                && text.contains(&format!("Example: `{example}`")),
            "{command}: {text}"
        );
        if let Some(expected_help) = help_cmd {
            assert!(text.contains(expected_help), "{command}: {text}");
            let help = fx.slash_help(command).await;
            assert!(help.contains(&format!("Usage: `{usage}`")), "{help}");
        }
    }
}

#[tokio::test]
async fn usage_custom_and_self_service_plans_advertise_valid_targets() {
    let core = CoreTemplate::new();

    // 1. Custom slash help matches required plan target regardless of saved prefix usage.
    for saved_usage in ["!cleanup <member-name>", ""] {
        let mut cleanup = default_cmd("kick");
        cleanup.name = "cleanup".into();
        cleanup.aliases.clear();
        cleanup.usage = saved_usage.into();
        cleanup.behavior = Behavior::Plan {
            steps: vec![PlanStep::Kick],
        };
        let fx = StatsDispatch::open(Some(&core), vec![cleanup]).await;
        fx.install(Permissions::MANAGE_GUILD);
        fx.slash("cleanup").await;
        let error = fx.sent("custom slash usage error");
        let slash_help = fx.slash_help("cleanup").await;
        fx.prefix("!help cleanup").await;
        let prefix_help = fx.sent("custom prefix help");

        assert!(
            slash_help.contains("Usage: `/cleanup user:<user>`"),
            "{slash_help}"
        );
        let content = error["content"].as_str().unwrap();
        assert!(
            content.contains("Missing argument `user`.")
                && content.contains("Usage: `/cleanup user:<user>`")
                && content.contains("`/help command:cleanup`"),
            "{content}"
        );
        let prefix_text = prefix_help["content"].as_str().unwrap();
        assert!(
            prefix_text.contains(&format!("Usage: `{saved_usage}`")),
            "{prefix_text}"
        );
    }

    // 2. Self-service plans only advertise usable targets and reject explicit target overrides.
    let mut self_service = default_cmd("kick");
    self_service.name = "join-role".into();
    self_service.aliases.clear();
    self_service.permission = "everyone".into();
    self_service.response.clear();
    self_service.log_event.clear();
    self_service.behavior = Behavior::Plan {
        steps: vec![PlanStep::AddRole { role_id: 51 }],
    };
    let mut targeted = self_service.clone();
    targeted.name = "grant-role".into();
    targeted.permission = "mod".into();
    let fx = StatsDispatch::open(Some(&core), vec![self_service, targeted]).await;
    fx.install(Permissions::MANAGE_GUILD);

    for (name, expected_usage) in [
        ("join-role", "Usage: `/join-role`"),
        ("grant-role", "Usage: `/grant-role [user:<user>]`"),
    ] {
        let text = fx.slash_help(name).await;
        assert!(text.contains(expected_usage), "{name}: {text}");
    }
    fx.slash_with_options(
        "join-role",
        serde_json::json!([{"name": "user", "type": 6, "value": "42"}]),
    )
    .await;
    assert!(
        !fx.captured.lock().iter().any(|raw| raw.starts_with("PUT ")),
        "an explicit target reached role assignment"
    );
    assert!(
        fx.sent("explicit target on self-service command")["content"]
            .as_str()
            .unwrap()
            .contains("targeted action plans require the command permission to be mod or higher")
    );

    fx.slash("join-role").await;
    let writes: Vec<_> = fx
        .captured
        .lock()
        .iter()
        .filter_map(|raw| {
            raw.lines()
                .next()
                .filter(|r| r.starts_with("PUT "))
                .map(str::to_owned)
        })
        .collect();
    assert_eq!(writes.len(), 1, "{writes:?}");
    assert!(
        writes[0].contains("/guilds/10/members/7/roles/51"),
        "{writes:?}"
    );
}

#[tokio::test]
async fn stats_needs_a_system_admin_not_just_a_server_admin() {
    let fx = StatsDispatch::open(None, Vec::new()).await;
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
