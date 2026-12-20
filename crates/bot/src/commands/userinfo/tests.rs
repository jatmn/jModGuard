use super::*;
use crate::commands::Args;
use crate::commands::mod_reason_dm::fixture_context_for_dm_order_test as test_context;
use crate::db::guild_data::{
    CaseAction, CaseData, CaseEvidence, CaseId, CaseLimits, CaseOutcome, CaseSource,
    GuildDataScope, GuildDataStore, MemberObservation,
};
use crate::logging::CoreTemplate;
use crate::state::BotState;
use crate::types::{Behavior, CommandDef, PlanStep};
use serenity::all::{Cache, Guild, GuildCreateEvent, Member, Role, RoleId, User, UserId};
use serenity::model::channel::{
    ChannelType, GuildChannel, Message, MessageFlags, PermissionOverwrite, PermissionOverwriteType,
};
use serenity::model::id::{ChannelId, GuildId, InteractionId, MessageId};
use serenity::model::permissions::Permissions;
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

const GUILD: u64 = 10;
const ACTOR: u64 = 7;
const TARGET: u64 = 91;
const ROLE: u64 = 50;
const DM: u64 = 80;
// The joined timestamp deliberately contains the same digits as a hidden channel.
const JOINED_AT_WITH_HIDDEN_CHANNEL_DIGITS: &str = "2024-01-01T00:00:00.802Z";

struct TempDbPath(PathBuf);

impl Drop for TempDbPath {
    fn drop(&mut self) {
        crate::tenant::remove_sidecars(&self.0);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", self.0.display()));
        }
    }
}

struct EnrolledTemplate(TempDbPath);

impl EnrolledTemplate {
    async fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "userinfo_enrolled_tpl_{:032x}.db",
            rand::random::<u128>()
        ));
        {
            let app =
                BotState::new(Default::default(), crate::db::Db::open(&path, 2).unwrap()).unwrap();
            app.activation.mark_lock_held(true);
            let enrollment = crate::db::enroll_guild(&app.db, GUILD as i64, 100)
                .await
                .unwrap()
                .unwrap();
            app.tenant.activate(enrollment).await.unwrap();
        }
        Self(TempDbPath(path))
    }

    fn copy_to(&self, dest: &std::path::Path) {
        let copy_db = |src: &std::path::Path, dst: &std::path::Path| {
            std::fs::copy(src, dst).unwrap();
            let wal = format!("{}-wal", src.display());
            if std::path::Path::new(&wal).exists() {
                std::fs::copy(wal, format!("{}-wal", dst.display())).unwrap();
            }
        };
        fn copy_dir(src: &std::path::Path, dst: &std::path::Path) {
            std::fs::create_dir_all(dst).unwrap();
            std::fs::set_permissions(dst, std::fs::metadata(src).unwrap().permissions()).unwrap();
            for entry in std::fs::read_dir(src).unwrap() {
                let entry = entry.unwrap();
                let target = dst.join(entry.file_name());
                if entry.file_type().unwrap().is_dir() {
                    copy_dir(&entry.path(), &target);
                } else {
                    std::fs::copy(entry.path(), &target).unwrap();
                    std::fs::set_permissions(&target, entry.metadata().unwrap().permissions())
                        .unwrap();
                }
            }
        }
        copy_db(&self.0.0, dest);
        copy_db(
            &PathBuf::from(format!("{}.guild.db", self.0.0.display())),
            &PathBuf::from(format!("{}.guild.db", dest.display())),
        );
        let src_evidence = PathBuf::from(format!("{}.evidence", self.0.0.display()));
        if src_evidence.exists() {
            copy_dir(
                &src_evidence,
                &PathBuf::from(format!("{}.evidence", dest.display())),
            );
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

    fn open_enrolled(template: &EnrolledTemplate, prefix: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("{prefix}_{:032x}.db", rand::random::<u128>()));
        template.copy_to(&path);
        let app =
            BotState::new(Default::default(), crate::db::Db::open(&path, 2).unwrap()).unwrap();
        app.activation.mark_lock_held(true);
        Self {
            app,
            _cleanup: TempDbPath(path),
        }
    }

    async fn enroll_active(&self) -> crate::db::GuildEnrollment {
        let enrollment = crate::db::enroll_guild(&self.app.db, GUILD as i64, 100)
            .await
            .unwrap()
            .unwrap();
        self.app.tenant.activate(enrollment.clone()).await.unwrap();
        enrollment
    }

    async fn enroll_ready(&self) -> (crate::db::GuildEnrollment, GuildDataStore, GuildDataScope) {
        let enrollment = self.enroll_active().await;
        let (store, scope) = self.app.tenant.live(enrollment.clone()).await.unwrap();
        store
            .initialize_member_directory(scope.clone(), 100, 1_000)
            .await
            .unwrap();
        while !store
            .backfill_member_case_index(scope.clone(), 100, 100)
            .await
            .unwrap()
        {}
        (enrollment, store, scope)
    }

    async fn record_case(
        &self,
        enrollment: &crate::db::GuildEnrollment,
        action: CaseAction,
        subject: u64,
        reason: &str,
    ) {
        crate::cases::record(
            &self.app,
            Some(enrollment.clone()),
            crate::cases::CaseEntry {
                action,
                outcome: CaseOutcome::Succeeded,
                subject,
                actor: Some(ACTOR),
                reason: Some(reason.into()),
                evidence: CaseEvidence::Unavailable,
            },
            crate::cases::application_source(),
        )
        .await;
    }
}

fn default_cmd(name: &str) -> CommandDef {
    jmodguard::defaults::default_commands()
        .into_iter()
        .find(|cmd| cmd.name == name)
        .unwrap_or_else(|| panic!("missing default command {name}"))
}

fn custom_plan_cmd(
    name: &str,
    permission: &str,
    log_event: &str,
    steps: Vec<PlanStep>,
) -> CommandDef {
    let mut cmd = default_cmd("warn");
    cmd.name = name.into();
    cmd.permission = permission.into();
    cmd.log_event = log_event.into();
    cmd.behavior = Behavior::Plan { steps };
    cmd
}

fn make_role(guild_id: u64, id: u64, name: &str, permissions: Permissions) -> Role {
    let mut role = Role::default();
    role.id = RoleId::new(id);
    role.guild_id = GuildId::new(guild_id);
    role.name = name.into();
    role.permissions = permissions;
    role
}

fn make_channel(guild_id: u64, id: u64, kind: ChannelType, name: &str) -> GuildChannel {
    let mut channel = GuildChannel::default();
    channel.id = ChannelId::new(id);
    channel.guild_id = GuildId::new(guild_id);
    channel.kind = kind;
    channel.name = name.into();
    channel
}

fn cache_guild(cache: &Cache, guild: Guild) {
    let mut event: GuildCreateEvent =
        serde_json::from_value(serde_json::to_value(guild).unwrap()).unwrap();
    cache.update(&mut event);
}

fn voice_state(
    guild_id: Option<u64>,
    channel_id: u64,
    user_id: u64,
) -> serenity::model::voice::VoiceState {
    let mut payload = serde_json::json!({
        "channel_id": channel_id.to_string(), "user_id": user_id.to_string(),
        "session_id": "sess", "deaf": false, "mute": false, "self_deaf": false,
        "self_mute": false, "self_video": false, "suppress": false
    });
    if let Some(guild_id) = guild_id {
        payload["guild_id"] = serde_json::json!(guild_id.to_string());
    }
    serde_json::from_value(payload).unwrap()
}

fn remember_guild(
    cache: &Cache,
    guild_id: u64,
    member: Option<Member>,
    voice: Option<serenity::model::voice::VoiceState>,
) {
    let mut guild = Guild::default();
    guild.id = GuildId::new(guild_id);
    guild.owner_id = UserId::new(99);
    guild.name = "fixture".into();
    guild.roles.insert(
        RoleId::new(guild_id),
        make_role(guild_id, guild_id, "", Permissions::VIEW_CHANNEL),
    );
    guild.roles.insert(
        RoleId::new(ROLE),
        make_role(guild_id, ROLE, "Mod", Permissions::empty()),
    );
    if let Some(member) = member {
        guild.members.insert(member.user.id, member);
    }
    if let Some(voice) = voice {
        let channel_id = voice.channel_id;
        guild.voice_states.insert(voice.user_id, voice);
        if let Some(channel_id) = channel_id {
            guild.channels.insert(
                channel_id,
                make_channel(guild_id, channel_id.get(), ChannelType::Text, "Lobby"),
            );
        }
    }
    cache_guild(cache, guild);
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

fn snapshot_for(user_id: u64, roles: Vec<String>) -> MemberSnapshot {
    MemberSnapshot {
        user_id,
        username: Some("u".into()),
        global_name: None,
        nick: None,
        joined_at: None,
        roles,
        roles_cached: true,
        voice: VoiceSnapshot::NotInChannel,
        member_cached: true,
        guild_cached: true,
    }
}

fn cmd_env<'a>(
    app: &'a Arc<BotState>,
    ctx: &'a serenity::client::Context,
    cmd: &'a CommandDef,
    actor: u64,
    actor_member: Member,
    args: &str,
) -> crate::commands::CmdEnv<'a> {
    crate::commands::CmdEnv {
        app,
        ctx,
        cmd,
        guild_id: GuildId::new(GUILD),
        channel_id: ChannelId::new(1),
        actor: UserId::new(actor),
        actor_member,
        args: Args::new(args),
        dm: false,
        source_message: None,
    }
}

fn slash_ctx(name: &str) -> super::super::SlashCtx {
    super::super::SlashCtx {
        id: InteractionId::new(1),
        token: "token".into(),
        channel_id: ChannelId::new(2),
        guild_id: GuildId::new(GUILD),
        actor: UserId::new(ACTOR),
        member: None,
        name: name.into(),
        options: Vec::new(),
    }
}

fn outcome_ctx(cmd: &CommandDef) -> super::super::OutcomeContext<'_> {
    super::super::OutcomeContext {
        cmd,
        guild_id: GuildId::new(GUILD),
        channel_id: ChannelId::new(2),
        actor_id: UserId::new(ACTOR),
    }
}

fn simple_outcome(
    response: Option<String>,
    embed: Option<jmodguard::log_embeds::LogEmbed>,
) -> super::super::BehaviorOutcome {
    super::super::BehaviorOutcome {
        response,
        vars: BTreeMap::new(),
        emitted_log_events: Vec::new(),
        suppress_response: false,
        embed,
    }
}

fn contains_unescaped(text: &str, needle: &str) -> bool {
    text.match_indices(needle)
        .any(|(index, _)| !text[..index].ends_with('\\'))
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

fn custom_stats_command(name: &str, response: &str) -> CommandDef {
    let mut command = default_cmd("stats");
    command.name = name.into();
    command.aliases.clear();
    command.usage = format!("!{name}");
    command.response = response.into();
    command
}

fn assert_plain_stats(text: &str) {
    for part in [
        "**📊 Stats (this server)**\n\n**⏱️ Uptime:** `",
        "\n**📋 Cases:** `unavailable`\n**⚠️ Warns:** `0`\n**🔨 Bans:** `0`",
        "\n\n**Release status**\n**bot:** ",
        "\n**api:** ",
        "\n**webui:** ",
        "\n\n**Container use**\n**Bot CPU:** `",
        "\n**Bot memory (real program use):** `",
        "\n**API CPU:** `unavailable`",
        "\n**API memory (real program use):** `unavailable`",
    ] {
        assert!(text.contains(part), "{part:?} missing from {text}");
    }
    assert!(!text.contains("pid"), "{text}");
}

fn has_embed(payload: &serde_json::Value) -> bool {
    payload["embeds"].as_array().is_some_and(|e| !e.is_empty())
}

#[derive(Default)]
struct StatusDmFixture {
    hold_open: AtomicBool,
    opened: tokio::sync::Notify,
    resume: tokio::sync::Notify,
    reject_messages: AtomicBool,
    slash_ack: tokio::sync::Notify,
    leave_public_defer_loading: AtomicBool,
}

#[derive(Default)]
struct ProxyConfig {
    reject_all: bool,
    reject_embeds: bool,
    reject_user_lookup: bool,
    deleted: Option<tokio::sync::mpsc::UnboundedSender<String>>,
    messages: Vec<Message>,
    status_dm: Option<Arc<StatusDmFixture>>,
    banned: Arc<AtomicBool>,
}

/// `reject_embeds` answers any request carrying an embed with Discord's
/// Missing Permissions (403/50013), as a channel without Embed Links does.
async fn capturing_proxy_with(
    config: ProxyConfig,
) -> (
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
            let is_callback = route.contains("/interactions/1/token/callback");
            if !config.reject_all
                && !config.reject_user_lookup
                && let Some(response) =
                    crate::commands::mod_reason_dm::fixture_owned_guild_response(route, ACTOR)
            {
                let _ = stream.write_all(response.as_bytes()).await;
                continue;
            }
            let (status, body) = if config.reject_all {
                ("403 Forbidden", "{}".into())
            } else if config.reject_user_lookup {
                (
                    "404 Not Found",
                    r#"{"code":10013,"message":"fixture"}"#.into(),
                )
            } else if route.starts_with("POST ")
                && route.contains("/users/@me/channels")
                && let Some(dm) = &config.status_dm
            {
                if dm.hold_open.swap(false, Ordering::SeqCst) {
                    dm.opened.notify_one();
                    dm.resume.notified().await;
                }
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
            } else if route.starts_with("POST ")
                && route.contains("/channels/80/messages")
                && config
                    .status_dm
                    .as_ref()
                    .is_some_and(|dm| dm.reject_messages.load(Ordering::SeqCst))
            {
                (
                    "403 Forbidden",
                    r#"{"code":50007,"message":"Cannot send messages to this user"}"#.into(),
                )
            } else if config.reject_embeds && request.contains("\"embeds\":[{") {
                (
                    "403 Forbidden",
                    r#"{"code":50013,"message":"Missing Permissions"}"#.into(),
                )
            } else if route.starts_with("GET ") && route.contains("/bans/") {
                if config.banned.load(Ordering::SeqCst) {
                    (
                        "200 OK",
                        serde_json::json!({"user": target_member(GUILD, TARGET, None).user, "reason": "test reason"}).to_string(),
                    )
                } else {
                    (
                        "404 Not Found",
                        r#"{"code":10026,"message":"Unknown Ban"}"#.into(),
                    )
                }
            } else if route.starts_with("PATCH ") && route.contains("/members/") {
                (
                    "200 OK",
                    serde_json::to_string(&target_member(GUILD, TARGET, None)).unwrap(),
                )
            } else if route.starts_with("PATCH ") && route.contains("/channels/") {
                (
                    "200 OK",
                    serde_json::to_string(&make_channel(GUILD, 1, ChannelType::Text, "")).unwrap(),
                )
            } else if route.starts_with("POST ") && route.contains("/messages/bulk-delete") {
                ("204 No Content", String::new())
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
                    if message.content == super::super::PRIVATE_STATUS_NOTICE
                        && config
                            .status_dm
                            .as_ref()
                            .is_some_and(|t| t.leave_public_defer_loading.load(Ordering::SeqCst))
                    {
                        message.flags = Some(MessageFlags::LOADING);
                    }
                }
                ("200 OK", serde_json::to_string(&message).unwrap())
            } else if route.starts_with("GET ") && route.contains("/messages") {
                ("200 OK", serde_json::to_string(&config.messages).unwrap())
            } else if route.starts_with("GET ") && route.contains("/users/93 ") {
                let mut user = target_member(GUILD, 93, None).user;
                user.name = "restidentity".into();
                ("200 OK", serde_json::to_string(&user).unwrap())
            } else {
                ("204 No Content", String::new())
            };
            if route.contains("/bans/") {
                if route.starts_with("PUT ") {
                    config.banned.store(true, Ordering::SeqCst);
                } else if route.starts_with("DELETE ") {
                    config.banned.store(false, Ordering::SeqCst);
                }
            }
            if route.starts_with("DELETE ")
                && let Some(deleted) = &config.deleted
            {
                let _ = deleted.send(route.to_owned());
            }
            slot.lock().push(request);
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes()).await;
            if is_callback && let Some(transport) = &config.status_dm {
                transport.slash_ack.notify_one();
            }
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
    deleted: tokio::sync::mpsc::UnboundedReceiver<String>,
    status_dm: Arc<StatusDmFixture>,
    cfg: Arc<crate::state::CachedGuildConfig>,
    temp: TempApp,
}

impl Drop for StatsDispatch {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl StatsDispatch {
    async fn open(
        core: Option<&CoreTemplate>,
        reject_embeds: bool,
        custom: Vec<CommandDef>,
    ) -> Self {
        let temp = TempApp::open(core, "stats_embed_dispatch");
        Self::open_temp(temp, reject_embeds, custom).await
    }

    async fn open_temp(temp: TempApp, reject_embeds: bool, custom: Vec<CommandDef>) -> Self {
        let mut commands = jmodguard::defaults::default_commands()
            .into_iter()
            .map(|cmd| (cmd.name.clone(), cmd))
            .collect::<HashMap<_, _>>();
        for custom in custom {
            if custom.behavior.is_system_admin_only() {
                // A custom Stats row could have been saved by an older build.
                use crate::db::SqlExecutor;
                let (name, data) = (custom.name.clone(), serde_json::to_string(&custom).unwrap());
                temp.app
                    .db
                    .with_conn(move |conn| {
                        conn.execute_bounded(
                            "INSERT INTO commands (guild_id, name, data) VALUES (?1, ?2, ?3)",
                            crate::db::params![GUILD as i64, name, data],
                            64 * 1024 * 1024,
                        )?;
                        Ok(())
                    })
                    .await
                    .unwrap();
            } else {
                crate::db::upsert_command(&temp.app.db, GUILD as i64, &custom.name, &custom)
                    .await
                    .unwrap();
            }
            commands.insert(custom.name.clone(), custom);
        }
        let cache = Arc::new(Cache::new());
        let (deletions, deleted) = tokio::sync::mpsc::unbounded_channel();
        let status_dm = Arc::new(StatusDmFixture::default());
        let (http, captured, server) = capturing_proxy_with(ProxyConfig {
            reject_embeds,
            deleted: Some(deletions),
            status_dm: Some(Arc::clone(&status_dm)),
            banned: Arc::new(AtomicBool::new(false)),
            ..Default::default()
        })
        .await;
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
            deleted,
            status_dm,
            cfg,
            temp,
        }
    }

    fn app(&self) -> &Arc<BotState> {
        &self.temp.app
    }

    async fn approve_guild(&self) {
        crate::db::enroll_test_dashboard_guild(&self.app().db, GUILD as i64, 10)
            .await
            .unwrap();
    }

    async fn grant_system_admin(&self) {
        crate::db::apply_control(
            &self.app().db,
            None,
            crate::db::ControlOp::GrantSystemAdmin {
                user_id: ACTOR as i64,
            },
            None,
        )
        .await
        .unwrap();
    }

    async fn revoke_system_admin(&self) {
        let grant = crate::db::list_system_admins(&self.app().db)
            .await
            .unwrap()
            .into_iter()
            .find(|grant| grant.user_id == ACTOR as i64)
            .unwrap();
        crate::db::apply_control(
            &self.app().db,
            None,
            crate::db::ControlOp::RevokeSystemAdmin {
                user_id: grant.user_id,
                grant_id: grant.grant_id,
            },
            None,
        )
        .await
        .unwrap();
    }

    async fn setup_approved_admin(&self, permissions: Permissions) {
        self.install(permissions);
        self.approve_guild().await;
        self.grant_system_admin().await;
    }

    fn install(&self, permissions: Permissions) {
        self.install_with(Permissions::empty(), permissions, true, |_| {});
    }

    fn install_with(
        &self,
        everyone_perms: Permissions,
        role_perms: Permissions,
        cache_actor: bool,
        configure: impl FnOnce(&mut Guild),
    ) {
        let mut guild = Guild::default();
        guild.id = GuildId::new(GUILD);
        guild.owner_id = UserId::new(99);
        guild.name = "fixture".into();
        guild.roles.insert(
            RoleId::new(GUILD),
            make_role(GUILD, GUILD, "", everyone_perms),
        );
        guild.roles.insert(
            RoleId::new(ROLE),
            make_role(GUILD, ROLE, "Staff", role_perms),
        );
        if cache_actor {
            let mut caller = target_member(GUILD, ACTOR, None);
            caller.user.name = "mod".into();
            caller.roles = vec![RoleId::new(ROLE)];
            guild.members.insert(caller.user.id, caller);
        }
        configure(&mut guild);
        cache_guild(&self.cache, guild);
    }

    fn author() -> User {
        let mut author = User::default();
        author.id = UserId::new(ACTOR);
        author.name = "mod".into();
        author
    }

    async fn prefix(&self, content: &str) {
        self.prefix_with_mentions(content, Vec::new()).await;
    }

    async fn prefix_with_mentions(&self, content: &str, mentions: Vec<User>) {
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
        message.mentions = mentions;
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
        self.slash_with_resolved(name, options, serde_json::json!({}))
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

    async fn slash_with_resolved(
        &self,
        name: &str,
        options: serde_json::Value,
        resolved: serde_json::Value,
    ) {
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
                "data": {"id": "3", "name": name, "type": 1, "options": options, "resolved": resolved}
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

    async fn userinfo_reports(&self, target: u64, label: &str) -> (String, String) {
        let extract = |kind: &str| {
            let requests = std::mem::take(&mut *self.captured.lock());
            let report = requests
                .iter()
                .find(|raw| raw.contains("**🔊 Voice:**"))
                .unwrap_or_else(|| {
                    panic!("{label} {kind} produced no userinfo report: {requests:?}")
                });
            message_fields(report)["content"]
                .as_str()
                .unwrap_or_else(|| panic!("{label} {kind} had no content"))
                .to_string()
        };
        self.captured.lock().clear();
        self.prefix(&format!("!userinfo {target}")).await;
        let prefix = extract("prefix");
        self.slash_with_options(
            "userinfo",
            serde_json::json!([{"name": "user", "type": 6, "value": target.to_string()}]),
        )
        .await;
        let slash = extract("slash");
        (prefix, slash)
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

    fn assert_slash_visibility(&self, ephemeral: bool) {
        let requests = self.captured.lock();
        let callbacks: Vec<_> = requests
            .iter()
            .filter(|r| {
                r.lines()
                    .next()
                    .is_some_and(|route| route.contains("/interactions/1/token/callback"))
            })
            .map(|r| request_json(r))
            .collect();
        assert_eq!(callbacks.len(), 1, "{callbacks:?}");
        assert_eq!(callbacks[0]["type"], 5, "{callbacks:?}");
        let flags = callbacks[0]["data"]["flags"].as_u64().unwrap_or(0);
        assert_eq!(
            flags & MessageFlags::EPHEMERAL.bits() != 0,
            ephemeral,
            "{callbacks:?}"
        );
    }

    fn private_reply(&self, slash: bool, label: &str) -> serde_json::Value {
        if slash {
            self.assert_slash_visibility(true);
        }
        let replies = self.replies();
        assert_eq!(replies.len(), 1, "{label}: {replies:?}");
        let (route, payload) = replies.into_iter().next().unwrap();
        let expected_route = if slash {
            route.starts_with("PATCH ") && route.contains("/webhooks/")
        } else {
            route.starts_with("POST ") && route.contains("/channels/80/messages")
        };
        assert!(expected_route, "{label}: {route}");
        payload
    }

    async fn slash_after_cold_config(&self, name: &str) {
        async fn hold(
            db: &crate::db::Db,
        ) -> (
            std::sync::mpsc::Sender<()>,
            tokio::task::JoinHandle<anyhow::Result<()>>,
        ) {
            let (ready, acquired) = tokio::sync::oneshot::channel();
            let (release, released) = std::sync::mpsc::channel();
            let db = db.clone();
            let task = tokio::spawn(async move {
                db.with_conn(move |_| {
                    let _ = ready.send(());
                    released.recv_timeout(std::time::Duration::from_secs(10))?;
                    Ok(())
                })
                .await
            });
            acquired.await.unwrap();
            (release, task)
        }

        assert!(self.app().configs.last_known(GUILD).is_none());
        let held = [hold(&self.app().db).await, hold(&self.app().db).await];
        let release_after_ack = async {
            tokio::time::timeout(
                std::time::Duration::from_secs(3),
                self.status_dm.slash_ack.notified(),
            )
            .await
            .expect("slash command must be acknowledged while the cold config read is blocked");
            self.assert_slash_visibility(false);
            for (release, task) in held {
                release.send(()).unwrap();
                task.await.unwrap().unwrap();
            }
        };
        tokio::join!(self.slash(name), release_after_ack);
    }

    async fn status_access(&self) -> super::super::StatusAccess<'_> {
        super::super::StatusAccess::capture(self.app(), GuildId::new(GUILD), UserId::new(ACTOR))
            .await
            .unwrap()
    }

    async fn deliver_initial_stats(
        &self,
        stats: &CommandDef,
        outcome: &super::super::BehaviorOutcome,
        access: &super::super::StatusAccess<'_>,
    ) {
        super::super::deliver_slash_success(
            &self.app().activation,
            self.http.as_ref(),
            &slash_ctx("stats"),
            super::super::SlashResponseState::Initial,
            stats,
            outcome,
            Some(access),
        )
        .await;
    }

    async fn for_command_logs(template: &EnrolledTemplate) -> Self {
        let temp = TempApp::open_enrolled(template, "command_log_row");
        let fx = Self::open_temp(temp, false, vec![]).await;
        fx.install_with(
            Permissions::VIEW_CHANNEL,
            Permissions::empty(),
            false,
            |guild| {
                guild
                    .members
                    .insert(UserId::new(TARGET), target_member(GUILD, TARGET, None));
            },
        );
        fx
    }

    fn log_posts(&self) -> Vec<serde_json::Value> {
        self.captured
            .lock()
            .iter()
            .filter(|r| {
                r.lines().next().unwrap().starts_with("POST ")
                    && r.contains("/channels/999/messages")
            })
            .map(|r| request_json(r))
            .collect()
    }

    // Real behavior execution, SQLite enrollment and REST serialization; only the
    // Discord service is a local HTTP fixture. Prefix and slash share log_outcome.
    async fn assert_command_reports(
        template: &EnrolledTemplate,
        cmd: CommandDef,
        args: &str,
        targeted: bool,
        invocations: usize,
        event: &str,
        custom: Option<(&str, &[&str])>,
    ) {
        let fx = Self::for_command_logs(template).await;
        crate::db::upsert_log_channel(&fx.app().db, GUILD as i64, event, 999)
            .await
            .unwrap();
        if let Some((template, _)) = custom {
            crate::db::upsert_template(&fx.app().db, GUILD as i64, event, template)
                .await
                .unwrap();
        }
        fx.app().configs.invalidate();

        let per_inv = custom.map_or(1, |(_, expected)| expected.len());
        let name = &cmd.name;
        let mut actor = target_member(GUILD, ACTOR, Some("Moderator"));
        actor.user.name = "Moderator".into();
        for invocation in 1..=invocations {
            let env = cmd_env(fx.app(), &fx.ctx, &cmd, ACTOR, actor.clone(), args);
            let outcome = crate::commands::behaviors::run(&env).await.unwrap();
            assert_eq!(
                outcome.vars["user"], "Moderator",
                "{name}: reply user must remain the actor"
            );
            crate::commands::log_outcome(
                fx.app(),
                fx.ctx.http.as_ref(),
                &fx.ctx.cache,
                crate::commands::OutcomeContext {
                    cmd: &cmd,
                    guild_id: GuildId::new(GUILD),
                    channel_id: ChannelId::new(1),
                    actor_id: UserId::new(ACTOR),
                },
                outcome,
            )
            .await;
            assert_eq!(
                fx.log_posts().len(),
                invocation * per_inv,
                "{name}: expected reports without extra outcome/automatic duplicates"
            );
        }
        let payloads = fx.log_posts();
        assert_eq!(
            payloads.len(),
            invocations * per_inv,
            "{name}: {payloads:?}"
        );
        for (index, payload) in payloads.iter().enumerate() {
            let embed = &payload["embeds"][0];
            if let Some((_, expected)) = custom {
                let desc = embed["description"].as_str().unwrap();
                assert_eq!(desc, expected[index % per_inv], "{name}");
                assert!(!desc.contains(['{', '}']), "{name}: {desc}");
                continue;
            }
            let fields = embed["fields"].as_array().unwrap();
            let field = |label_name: &str| {
                let label = format!(
                    "{} {label_name}",
                    jmodguard::emoji::label(label_name).unwrap()
                );
                fields.iter().find(|f| f["name"] == label).unwrap()["value"]
                    .as_str()
                    .unwrap()
            };
            if event == "plan_executed" {
                assert_eq!(field("Command"), format!("`{name}`"));
            } else {
                let expected_user = if targeted {
                    "targetuser · <@91>"
                } else {
                    "Moderator · <@7>"
                };
                assert_eq!(field("User"), expected_user, "{name}");
                assert_eq!(field("Moderator"), "Moderator (<@7>)");
            }
            for text in fields.iter().map(|f| f["value"].as_str().unwrap()) {
                assert!(
                    !text.contains(['{', '}']),
                    "{name}: unresolved placeholder: {text}"
                );
            }
        }
    }
}

// ============================================================================
// Userinfo unit tests: snapshots, formatting, sanitization, and clipping
// ============================================================================

#[test]
fn cached_and_uncached_member_snapshots_and_rendering() {
    let empty_snap = capture_member_snapshot(
        GuildId::new(GUILD),
        UserId::new(TARGET),
        UserId::new(8),
        &[],
        &Cache::new(),
    );
    assert!(!empty_snap.guild_cached && !snapshot_has_cached_user(&empty_snap));
    assert_eq!(format_voice(&empty_snap.voice), VOICE_NOT_CACHED);

    // Cached member + GuildCreate voice state without `guild_id`.
    let cache = Cache::new();
    remember_guild(
        &cache,
        GUILD,
        Some(target_member(GUILD, TARGET, Some("Nick"))),
        Some(voice_state(None, 700, TARGET)),
    );
    let snapshot = capture_member_snapshot(
        GuildId::new(GUILD),
        UserId::new(TARGET),
        UserId::new(8),
        &[],
        &cache,
    );
    assert!(snapshot.member_cached && snapshot_has_cached_user(&snapshot));
    assert_eq!(snapshot.nick.as_deref(), Some("Nick"));
    assert_eq!(snapshot.roles, vec!["Mod".to_string()]);
    assert!(matches!(
        snapshot.voice,
        VoiceSnapshot::Channel { id: 700, .. }
    ));

    let lines = vec![
        format_case_line("ban", Some("succeeded"), Some(1_700_000_000_000), None),
        format_case_line("warn", Some("succeeded"), Some(1_600_000_000_000), None),
    ];
    let body = render_userinfo_message(
        jmodguard::defaults::USER_INFO_TEMPLATE,
        &snapshot,
        &WarnsField::Count(2),
        lines,
    );
    for expected in [
        "`91`",
        "targetuser",
        "Nick",
        "Lobby",
        "**Warnings:** 2",
        "`ban`",
        "`warn`",
    ] {
        assert!(body.contains(expected), "missing {expected} in {body}");
    }

    let tag = jmodguard::ban_reason::BanAttemptTag::new();
    let tagged = jmodguard::ban_reason::discord_reason("spam links", Some(&tag));
    let line = format_case_line(
        "ban",
        Some("succeeded"),
        Some(1_700_000_000_000),
        Some(&tagged),
    );
    assert!(line.contains("spam links") && !line.contains("jmg:"));

    assert!(!jmodguard::defaults::USER_INFO_TEMPLATE.contains('/'));
    for (label, user_id, warns, cases, must_contain, must_not_contain) in [
        (
            "history unavailable",
            TARGET,
            0,
            CasesField::Unavailable,
            CASES_UNAVAILABLE,
            Some("none"),
        ),
        (
            "empty history",
            TARGET,
            0,
            CasesField::None,
            CASES_NONE,
            None,
        ),
        (
            "default template id",
            5,
            1,
            CasesField::None,
            "**ID:** `5`",
            None,
        ),
    ] {
        let body = render_userinfo_with_cases(
            jmodguard::defaults::USER_INFO_TEMPLATE,
            &snapshot_for(user_id, vec![]),
            &WarnsField::Count(warns),
            cases,
            vec![],
        );
        assert!(body.contains(must_contain), "{label}: {body}");
        if let Some(forbidden) = must_not_contain {
            assert!(!body.to_lowercase().contains(forbidden), "{label}: {body}");
        }
    }
}

#[test]
fn profile_and_case_text_is_sanitized_like_rejoin_reports() {
    let snapshot = MemberSnapshot {
        user_id: TARGET,
        username: Some("ada <@123>".into()),
        global_name: Some("Ada @everyone".into()),
        nick: Some("nick\n<@123> @everyone".into()),
        joined_at: None,
        roles: vec!["crew <@&55> @here".into()],
        roles_cached: true,
        voice: VoiceSnapshot::Channel {
            name: "room <@8> @here".into(),
            id: 7,
        },
        member_cached: true,
        guild_cached: true,
    };
    let line = format_case_line(
        "ban",
        Some("succeeded"),
        Some(1_700_000_000_000),
        Some("line1\n- Case #99: <@123> @everyone `break`"),
    );
    let body = render_userinfo_message(
        jmodguard::defaults::USER_INFO_TEMPLATE,
        &snapshot,
        &WarnsField::Count(0),
        vec![line],
    );
    let nick = body
        .lines()
        .find(|l| l.contains("**Nick:**"))
        .expect("nick line");
    assert!(
        nick.contains("nick \\<\\@123\\>") && nick.contains("\\@everyone"),
        "{nick}"
    );
    assert!(
        !contains_unescaped(nick, "<@123>") && !contains_unescaped(nick, "@everyone"),
        "nickname must not keep a live mention: {nick}"
    );
    for escaped in [
        "\\@everyone",
        "crew \\<\\@&55\\> \\@here",
        "room \\<\\@8\\> \\@here",
        "Case \\#99",
        "\\`break\\`",
    ] {
        assert!(body.contains(escaped), "missing {escaped} in {body}");
    }
    for raw in ["<@123>", "@everyone", "@here"] {
        assert!(!contains_unescaped(&body, raw), "unescaped {raw} in {body}");
    }
    let vars = userinfo_template_vars(
        &snapshot,
        &WarnsField::Count(0),
        &CasesField::None,
        &snapshot.roles,
        &[],
        "",
    );
    assert_eq!(vars["username"], "ada \\<\\@123\\>");
    assert_eq!(vars["global_name"], "Ada \\@everyone");
    assert_eq!(vars["nick"], "nick \\<\\@123\\> \\@everyone");
    assert_eq!(vars["display"], vars["nick"]);
    assert_eq!(vars["roles"], "crew \\<\\@&55\\> \\@here");
}

#[test]
fn userinfo_clipping_ladder_enforces_utf16_budget() {
    let mut long_snap = snapshot_for(
        42,
        (0..80)
            .map(|i| format!("role-{i}-with-long-name"))
            .collect(),
    );
    long_snap.joined_at = Some("2020-01-01T00:00:00Z".into());
    let case_lines = (0..8)
        .map(|i| format_case_line("ban", Some("succeeded"), Some(1_700_000_000_000 + i), None))
        .collect();
    let body = render_userinfo_message(
        jmodguard::defaults::USER_INFO_TEMPLATE,
        &long_snap,
        &WarnsField::Count(0),
        case_lines,
    );
    assert!(body.contains("`42`") && body.contains("clipped"));

    let exact = format!("a{}…", "🦀".repeat(999));
    let over = format!("ab{}…", "🦀".repeat(999));
    for (label, role, expected) in [
        ("exact 2000", exact.clone(), exact),
        ("over 2000", over, format!("{MISSING}{CLIPPED_SUFFIX}")),
    ] {
        assert_eq!(
            render_userinfo_message(
                "{roles}{clipped}",
                &snapshot_for(42, vec![role]),
                &WarnsField::Count(0),
                vec![],
            ),
            expected,
            "{label}"
        );
    }

    let template = "{roles} {cases}{cases}{clipped}";
    let newest = format!("{}…", "🦀".repeat(247));
    let older = format!("{}…", "x".repeat(494));
    let roles = vec!["r".repeat(100)];
    let two = format!("{newest}\n{older}");
    for (label, cases, expected, exact_len) in [
        (
            "drops roles and oldest case",
            vec![newest.clone(), older.clone(), "oldest".into()],
            format!("{MISSING} {two}{two}{CLIPPED_SUFFIX}"),
            Some(2000),
        ),
        (
            "drops second case when 1 unit over",
            vec![newest.clone(), format!("{older}y"), "oldest".into()],
            format!("{MISSING} {newest}{newest}{CLIPPED_SUFFIX}"),
            None,
        ),
        (
            "falls back to unavailable when single case overflows",
            vec!["🦀".repeat(1000)],
            format!("{MISSING} {CASES_UNAVAILABLE}{CASES_UNAVAILABLE}{CLIPPED_SUFFIX}"),
            None,
        ),
    ] {
        let rendered = render_userinfo_message(
            template,
            &snapshot_for(42, roles.clone()),
            &WarnsField::Count(0),
            cases,
        );
        assert_eq!(rendered, expected, "{label}");
        if let Some(len) = exact_len {
            assert_eq!(rendered.encode_utf16().count(), len, "{label}");
        }
    }
}

// ============================================================================
// Userinfo store, REST fallback, mention safety, and visibility tests
// ============================================================================

#[tokio::test]
async fn userinfo_store_case_loading_handles_noise_and_oversize_budget() {
    let temp = TempApp::open(None, "userinfo_store_cases");
    let (enrollment, store, scope) = temp.enroll_ready().await;

    // 1. Indexed cases remain visible past 12 join/depart stay rounds (> CASE_LINE_LIMIT).
    temp.record_case(&enrollment, CaseAction::Ban, TARGET, "indexed ban")
        .await;
    temp.record_case(&enrollment, CaseAction::Warning, TARGET, "indexed warn")
        .await;
    for round in 0..12_i64 {
        store
            .observe_member(
                scope.clone(),
                MemberObservation {
                    user_id: TARGET as i64,
                    username: Some(Some("targetuser".into())),
                    global_name: None,
                    nickname: None,
                    joined_at_ms: Some(500 + round),
                    observed_at_ms: 10_000 + round,
                    is_join: true,
                },
            )
            .await
            .unwrap();
        store
            .depart_member(scope.clone(), TARGET as i64, 20_000 + round)
            .await
            .unwrap();
    }
    let CasesField::Lines(lines) =
        load_case_lines_from_store(&store, scope.clone(), UserId::new(TARGET), None).await
    else {
        panic!("expected case lines");
    };
    assert_eq!(
        lines.len(),
        2,
        "both indexed cases must survive join/depart noise: {lines:?}"
    );
    assert!(
        lines.iter().any(|line| line.contains("`ban`"))
            && lines.iter().any(|line| line.contains("`warning`")),
        "both ban and warning cases must appear despite join/depart history: {lines:?}"
    );
    let body = render_userinfo_message(
        jmodguard::defaults::USER_INFO_TEMPLATE,
        &snapshot_for(TARGET, vec![]),
        &WarnsField::Count(0),
        lines,
    );
    assert!(
        !body.contains(CASES_NONE) && body.contains("`ban`") && body.contains("`warning`"),
        "{body}"
    );

    // 2. Oversize indexed payload is rejected under CaseLimits::default().
    const OVERSIZE_TARGET: u64 = 92;
    store
        .record_case(
            scope.clone(),
            CaseId::new(),
            CaseData {
                redacted: Default::default(),
                ban_attempt_tag: None,
                source: CaseSource::Application {
                    operation_id: CaseId::new(),
                },
                action: CaseAction::Ban,
                outcome: CaseOutcome::Succeeded,
                subject_id: OVERSIZE_TARGET as i64,
                actor_id: Some(ACTOR as i64),
                occurred_at_ms: 3_000,
                reason: Some("z".repeat(262_144)),
                evidence: CaseEvidence::Unavailable,
            },
            CaseLimits {
                max_record_bytes: 1_048_576,
                ..CaseLimits::default()
            },
        )
        .await
        .unwrap();
    let cases = load_case_lines_from_store(&store, scope, UserId::new(OVERSIZE_TARGET), None).await;
    assert!(
        matches!(cases, CasesField::Unavailable),
        "oversize indexed case must not surface through userinfo: {cases:?}"
    );
}

#[tokio::test]
async fn userinfo_run_resolves_targets_and_renders_warns_cases_and_rest_fallback() {
    let core = CoreTemplate::new();
    let cmd = default_cmd("userinfo");
    let (http, requested, server) = capturing_proxy_with(ProxyConfig {
        reject_user_lookup: true,
        ..Default::default()
    })
    .await;
    let http = Arc::new(http);

    let run_case =
        |action: CaseAction, reason: &'static str, cached: bool, actor: u64, args: &'static str| {
            let core = &core;
            let cmd = &cmd;
            let http = Arc::clone(&http);
            async move {
                let temp = TempApp::open(Some(core), "userinfo_run");
                let (enrollment, _, _) = temp.enroll_ready().await;
                crate::db::add_warn(
                    &temp.app.db,
                    GUILD as i64,
                    TARGET as i64,
                    ACTOR as i64,
                    reason,
                )
                .await
                .unwrap();
                temp.record_case(&enrollment, action, TARGET, reason).await;
                let cache = Arc::new(Cache::new());
                remember_guild(
                    &cache,
                    GUILD,
                    cached.then(|| target_member(GUILD, TARGET, Some("Nick"))),
                    None,
                );
                let ctx = test_context(http, cache).await;
                if cached {
                    let actor_env = cmd_env(
                        &temp.app,
                        &ctx,
                        cmd,
                        ACTOR,
                        target_member(GUILD, ACTOR, Some("Mod")),
                        "",
                    );
                    assert_eq!(
                        super::resolve_userinfo_target(&actor_env, &mut actor_env.args.clone())
                            .await
                            .unwrap(),
                        UserId::new(ACTOR)
                    );
                    assert_eq!(
                        super::resolve_userinfo_target(&actor_env, &mut Args::new("91"))
                            .await
                            .unwrap(),
                        UserId::new(TARGET)
                    );
                }
                let actor_member = target_member(GUILD, actor, cached.then_some("Nick"));
                let env = cmd_env(&temp.app, &ctx, cmd, actor, actor_member, args);
                let mut vars = crate::commands::behaviors::behaviors_base_vars(&env);
                super::run(&env, Some(enrollment), &mut vars, None)
                    .await
                    .unwrap()
                    .response
                    .unwrap()
            }
        };

    // 1. Omitted user defaults to actor, numeric ID resolves locally, and cached member renders
    //    warns, emoji labels, ban case, and ID without calling Discord.
    let body = run_case(CaseAction::Ban, "visible", true, TARGET, "").await;
    assert!(
        body.contains("**⚠️ Warnings:** 1") && body.starts_with("**👤 User info**\n"),
        "{body}"
    );
    for line in jmodguard::defaults::USER_INFO_TEMPLATE.lines().skip(1) {
        if let Some(name) = jmodguard::emoji::line_label(line) {
            let emoji = jmodguard::emoji::label(name).unwrap();
            assert_eq!(
                body.matches(&format!("**{emoji} {name}:**")).count(),
                1,
                "{name}: {body}"
            );
        }
    }
    assert!(body.contains("`ban`") && body.contains("`91`"));
    assert!(
        requested.lock().is_empty(),
        "resolving or rendering a cached member must not call Discord"
    );

    // 2. Uncached member with failing REST lookup still renders warns and cases.
    let body = run_case(CaseAction::Warning, "logged", false, ACTOR, "91").await;
    assert!(
        body.contains(MISSING)
            && body.contains("**⚠️ Warnings:** 1")
            && body.contains("`warning`")
            && !body.contains("Discord API error"),
        "{body}"
    );
    let hits = requested.lock().clone();
    assert!(
        hits.iter().any(|req| req.contains("/users/91")),
        "user lookup must hit the local proxy, got {hits:?}"
    );
    server.abort();
}

#[tokio::test]
async fn userinfo_prefix_and_slash_replies_do_not_activate_mentions() {
    const USER_MENTION: &str = "<@123456789012345678>";
    const ROLE_MENTION: &str = "<@&50>";
    let snapshot = MemberSnapshot {
        user_id: TARGET,
        username: Some("ada".into()),
        global_name: Some("Ada".into()),
        nick: Some(format!("{USER_MENTION} @everyone")),
        joined_at: None,
        roles: vec![format!("{ROLE_MENTION} @here")],
        roles_cached: true,
        voice: VoiceSnapshot::Channel {
            name: format!("room {USER_MENTION} @here"),
            id: 7,
        },
        member_cached: true,
        guild_cached: true,
    };
    let line = format_case_line(
        "ban",
        Some("succeeded"),
        Some(1_700_000_000_000),
        Some(&format!("{USER_MENTION} {ROLE_MENTION} @everyone @here")),
    );
    let body = render_userinfo_message(
        jmodguard::defaults::USER_INFO_TEMPLATE,
        &snapshot,
        &WarnsField::Count(1),
        vec![line],
    );
    let temp = TempApp::open(None, "userinfo_mentions");
    let cache = Cache::new();
    let (http, captured, server) = capturing_proxy_with(ProxyConfig {
        reject_all: true,
        ..Default::default()
    })
    .await;
    let http = Arc::new(http);
    let mut userinfo = default_cmd("userinfo");
    userinfo.log_event.clear();
    let outcome = simple_outcome(Some(body), None);
    let slash = slash_ctx("userinfo");
    for state in [
        super::super::SlashResponseState::DeferredPublic,
        super::super::SlashResponseState::Initial,
    ] {
        super::super::deliver_slash_success(
            &temp.app.activation,
            http.as_ref(),
            &slash,
            state,
            &userinfo,
            &outcome,
            None,
        )
        .await;
    }
    super::super::send_outcome(
        &temp.app,
        http.as_ref(),
        &cache,
        outcome_ctx(&userinfo),
        outcome,
        None,
    )
    .await;
    let mut say = default_cmd("say");
    say.response.clear();
    say.log_event.clear();
    super::super::send_outcome(
        &temp.app,
        http.as_ref(),
        &cache,
        outcome_ctx(&say),
        simple_outcome(Some(format!("{USER_MENTION} @everyone")), None),
        None,
    )
    .await;

    let requests = captured.lock().clone();
    server.abort();
    assert_eq!(
        requests.len(),
        4,
        "deferred slash, initial slash, prefix, and say: {requests:?}"
    );
    for request in &requests[..3] {
        let payload = message_fields(request);
        assert_eq!(
            payload["allowed_mentions"]["parse"],
            serde_json::json!([]),
            "{payload}"
        );
        assert_eq!(payload["allowed_mentions"]["replied_user"], false);
        let content = payload["content"].as_str().unwrap();
        for raw in [USER_MENTION, ROLE_MENTION, "@everyone", "@here"] {
            assert!(
                !contains_unescaped(content, raw),
                "{raw} remained mentionable in {content}"
            );
        }
    }
    let say_payload = message_fields(&requests[3]);
    assert!(
        say_payload.get("allowed_mentions").is_none(),
        "say must keep Discord's normal mention parsing: {say_payload}"
    );
    let say_content = say_payload["content"].as_str().unwrap();
    assert!(
        contains_unescaped(say_content, USER_MENTION)
            && contains_unescaped(say_content, "@everyone"),
        "{say_content}"
    );
}

#[tokio::test]
async fn userinfo_visibility_redacts_voice_invalid_mentions_and_private_threads() {
    use crate::commands::voice_lookup::{VoiceLookupSnapshot, snapshot_cached_voice};
    const VOICE: u64 = 700;
    const PARENT: u64 = 800;
    const VISIBLE_CASE_CHANNEL: u64 = 801;
    const HIDDEN_CASE_CHANNEL: u64 = 802;
    const PUBLIC_ARCHIVED: u64 = 803;
    const PRIVATE_ARCHIVED: u64 = 804;
    const OVERFLOW: &str = "18446744073709551616";
    const VOICE_TARGET: u64 = 91;
    const INVALID_TARGET: u64 = 92;
    const THREAD_TARGET: u64 = 93;

    let fx = StatsDispatch::open(None, false, vec![]).await;
    let (enrollment, _, _) = fx.temp.enroll_ready().await;
    for (subject, reason) in [
        (
            VOICE_TARGET,
            format!("see <#{VISIBLE_CASE_CHANNEL}> and <#{HIDDEN_CASE_CHANNEL}>"),
        ),
        (
            INVALID_TARGET,
            format!("<#0> <@0> <@&0> <#{OVERFLOW}> <@{OVERFLOW}> <@&{OVERFLOW}> <#{VOICE}>"),
        ),
        (
            THREAD_TARGET,
            format!(
                "see <#{PARENT}> <#{HIDDEN_CASE_CHANNEL}> <#{PUBLIC_ARCHIVED}> <#{PRIVATE_ARCHIVED}>"
            ),
        ),
    ] {
        fx.temp
            .record_case(&enrollment, CaseAction::Warning, subject, &reason)
            .await;
    }

    let case_reason = |content: &str| {
        content
            .lines()
            .find_map(|line| line.split_once(" — see ").map(|(_, reason)| reason))
            .unwrap_or_else(|| panic!("no fixture case reason in {content}"))
            .to_string()
    };
    let voice_line = |content: &str| {
        content
            .lines()
            .find(|line| line.contains("**🔊 Voice:**"))
            .unwrap_or_else(|| panic!("no voice line in {content}"))
            .to_string()
    };
    let add_target_with_voice = |guild: &mut Guild, target_id: u64| {
        let mut target = target_member(GUILD, target_id, Some("Nick"));
        target.joined_at = Some(JOINED_AT_WITH_HIDDEN_CHANNEL_DIGITS.parse().unwrap());
        guild.members.insert(target.user.id, target);
        guild.voice_states.insert(
            UserId::new(target_id),
            voice_state(Some(GUILD), VOICE, target_id),
        );
    };

    // 1. Voice channel visibility (visible, hidden via member deny overwrite, uncached).
    for (label, voice_name, hidden, expect_visible) in [
        ("visible", Some("Lobby"), false, true),
        ("hidden", Some("Secret staff room"), true, false),
        ("uncached", None, false, false),
    ] {
        fx.install_with(
            Permissions::empty(),
            Permissions::MANAGE_MESSAGES | Permissions::VIEW_CHANNEL,
            true,
            |guild| {
                guild.channels.insert(
                    ChannelId::new(VISIBLE_CASE_CHANNEL),
                    make_channel(GUILD, VISIBLE_CASE_CHANNEL, ChannelType::Text, "notes"),
                );
                if let Some(name) = voice_name {
                    let mut voice = make_channel(GUILD, VOICE, ChannelType::Voice, name);
                    if hidden {
                        voice.permission_overwrites = vec![PermissionOverwrite {
                            kind: PermissionOverwriteType::Member(UserId::new(ACTOR)),
                            allow: Permissions::empty(),
                            deny: Permissions::VIEW_CHANNEL,
                        }];
                    }
                    guild.channels.insert(voice.id, voice);
                }
                add_target_with_voice(guild, VOICE_TARGET);
            },
        );
        if hidden {
            let guild = fx.cache.guild(GuildId::new(GUILD)).unwrap();
            assert_eq!(
                crate::commands::permission_level(0, &guild.roles, ACTOR, [ROLE]),
                crate::commands::PermLevel::Mod
            );
            assert!(!crate::commands::member_can_view_channel(
                &guild,
                UserId::new(ACTOR),
                &[RoleId::new(ROLE)],
                ChannelId::new(VOICE),
            ));
            assert_eq!(
                snapshot_cached_voice(
                    &fx.cache,
                    GuildId::new(GUILD),
                    UserId::new(ACTOR),
                    &[RoleId::new(ROLE)],
                    UserId::new(VOICE_TARGET),
                ),
                VoiceLookupSnapshot::ChannelUnavailable
            );
        }
        let (prefix, slash) = fx.userinfo_reports(VOICE_TARGET, label).await;
        for report in [&prefix, &slash] {
            assert!(report.contains("**👤 User info**"), "{label}: {report}");
            assert_eq!(
                case_reason(report),
                format!(r"\<\#{VISIBLE_CASE_CHANNEL}\> and {VOICE_UNAVAILABLE}"),
                "{label}"
            );
            let voice = voice_line(report);
            if expect_visible {
                assert!(voice.contains("Lobby") && voice.contains("700"), "{voice}");
            } else {
                assert!(voice.contains(VOICE_UNAVAILABLE), "{label}: {voice}");
                for leaked in ["Secret", "700"] {
                    assert!(!voice.contains(leaked), "{label}: {voice}");
                }
                for leaked in ["Secret staff room", "Ghost", &format!("`{VOICE}`")] {
                    assert!(!report.contains(leaked), "{label}: {report}");
                }
            }
        }
    }

    // 2. Invalid/zero/overflow mention IDs are redacted and never resolve.
    fx.install_with(
        Permissions::VIEW_CHANNEL,
        Permissions::MANAGE_MESSAGES,
        false,
        |guild| {
            guild.channels.insert(
                ChannelId::new(VOICE),
                make_channel(GUILD, VOICE, ChannelType::Text, "notes"),
            );
            guild.members.insert(
                UserId::new(INVALID_TARGET),
                target_member(GUILD, INVALID_TARGET, Some("Nick")),
            );
        },
    );
    for token in ["0", "<@0>", OVERFLOW, &format!("<@{OVERFLOW}>")] {
        assert_eq!(
            crate::commands::resolve_user_name(&fx.ctx, GuildId::new(GUILD), token),
            crate::commands::UserNameMatch::NotFound,
            "{token}"
        );
    }
    let (prefix, slash) = fx.userinfo_reports(INVALID_TARGET, "invalid ids").await;
    for content in [prefix, slash] {
        let cases = content
            .lines()
            .find(|line| line.contains('`') && line.contains("unavailable"))
            .unwrap_or_else(|| panic!("no case line in {content}"));
        assert!(
            cases.matches("unavailable").count() >= 6 && cases.contains("700"),
            "{cases}"
        );
        for forbidden in ["#0", "<@0", "<@&0", OVERFLOW] {
            assert!(!cases.contains(forbidden), "{forbidden} in {cases}");
        }
        assert!(content.contains("**👤 User info**"), "{content}");
    }

    // 3. Private thread visibility: requires Manage Threads (not denied on parent).
    let thread = |id: u64, kind: ChannelType, name: &str, archived: bool| {
        let mut channel = make_channel(GUILD, id, kind, name);
        channel.parent_id = Some(ChannelId::new(PARENT));
        channel.thread_metadata = Some(
            serde_json::from_value(serde_json::json!({
                "archived": archived, "auto_archive_duration": 60, "locked": false
            }))
            .unwrap(),
        );
        channel.member = Some(
            serde_json::from_value(serde_json::json!({
                "join_timestamp": "2024-01-01T00:00:00.000000+00:00", "flags": 0
            }))
            .unwrap(),
        );
        channel
    };
    let redacted =
        format!(r"\<\#{PARENT}\> {VOICE_UNAVAILABLE} \<\#{PUBLIC_ARCHIVED}\> {VOICE_UNAVAILABLE}");
    let full = format!(
        r"\<\#{PARENT}\> \<\#{HIDDEN_CASE_CHANNEL}\> \<\#{PUBLIC_ARCHIVED}\> \<\#{PRIVATE_ARCHIVED}\>"
    );

    for (label, manage_threads, deny_manage_threads, expect_visible) in [
        ("hidden", false, false, false),
        ("manage threads", true, false, true),
        ("manage threads denied", true, true, false),
    ] {
        let mut role_perms = Permissions::MANAGE_MESSAGES | Permissions::VIEW_CHANNEL;
        if manage_threads {
            role_perms |= Permissions::MANAGE_THREADS;
        }
        fx.install_with(Permissions::empty(), role_perms, true, |guild| {
            let mut parent = make_channel(GUILD, PARENT, ChannelType::Text, "notes");
            if deny_manage_threads {
                parent.permission_overwrites = vec![PermissionOverwrite {
                    kind: PermissionOverwriteType::Role(RoleId::new(ROLE)),
                    allow: Permissions::empty(),
                    deny: Permissions::MANAGE_THREADS,
                }];
            }
            guild.channels.insert(parent.id, parent);
            guild.channels.insert(
                ChannelId::new(VOICE),
                make_channel(GUILD, VOICE, ChannelType::Voice, "Lobby"),
            );
            guild.threads.extend([
                thread(
                    HIDDEN_CASE_CHANNEL,
                    ChannelType::PrivateThread,
                    "secret-thread",
                    false,
                ),
                thread(
                    PUBLIC_ARCHIVED,
                    ChannelType::PublicThread,
                    "open-archive",
                    true,
                ),
                thread(
                    PRIVATE_ARCHIVED,
                    ChannelType::PrivateThread,
                    "old-secret",
                    true,
                ),
            ]);
            add_target_with_voice(guild, THREAD_TARGET);
        });
        if !manage_threads {
            let guild = fx.cache.guild(GuildId::new(GUILD)).unwrap();
            let roles = [RoleId::new(ROLE)];
            assert_eq!(
                crate::commands::permission_level(0, &guild.roles, ACTOR, [ROLE]),
                crate::commands::PermLevel::Mod
            );
            assert!(
                guild
                    .threads
                    .iter()
                    .any(|t| t.id == ChannelId::new(HIDDEN_CASE_CHANNEL)
                        && t.kind == ChannelType::PrivateThread
                        && t.member.is_some()),
                "the private thread must be cached with the bot's membership"
            );
            assert!(crate::commands::member_can_view_channel(
                &guild,
                UserId::new(ACTOR),
                &roles,
                ChannelId::new(HIDDEN_CASE_CHANNEL),
            ));
            assert!(!crate::commands::private_thread_visible_to(
                &guild,
                UserId::new(ACTOR),
                &roles,
                ChannelId::new(HIDDEN_CASE_CHANNEL),
            ));
            assert!(crate::commands::private_thread_visible_to(
                &guild,
                UserId::new(ACTOR),
                &roles,
                ChannelId::new(PUBLIC_ARCHIVED),
            ));
        }
        let (prefix, slash) = fx.userinfo_reports(THREAD_TARGET, label).await;
        let expected = if expect_visible { &full } else { &redacted };
        for content in [&prefix, &slash] {
            assert_eq!(case_reason(content), *expected, "{label}: {content}");
            if !expect_visible {
                assert!(
                    !content.contains("secret-thread") && !content.contains("old-secret"),
                    "{label}: {content}"
                );
            }
            if !manage_threads {
                let voice = voice_line(content);
                assert!(voice.contains("Lobby") && voice.contains("700"), "{voice}");
            }
        }
    }
}

#[tokio::test]
async fn userinfo_dispatch_uses_exact_invocation_identity_on_cold_cache() {
    let fx = StatsDispatch::open(None, false, vec![]).await;
    fx.install_with(
        Permissions::empty(),
        Permissions::MANAGE_MESSAGES,
        false,
        |_| {},
    );
    let target = target_member(GUILD, TARGET, None).user;
    let user_options = serde_json::json!([{"name": "user", "type": 6, "value": "91"}]);
    let mut observed = Vec::new();
    let mut observe = || {
        let reads: Vec<_> = fx
            .captured
            .lock()
            .iter()
            .filter_map(|r| r.lines().next())
            .filter(|route| route.starts_with("GET ") && route.contains("/users/"))
            .map(str::to_owned)
            .collect();
        observed.push((
            reads,
            fx.sent("userinfo")["content"].as_str().unwrap().to_owned(),
        ));
    };

    fx.slash_with_resolved(
        "userinfo",
        user_options.clone(),
        serde_json::json!({"users": {"91": target}}),
    )
    .await;
    observe();
    fx.slash("userinfo").await;
    fx.assert_slash_visibility(false);
    observe();
    fx.prefix_with_mentions("!userinfo <@91>", vec![target])
        .await;
    observe();
    fx.prefix("!userinfo").await;
    observe();
    fx.prefix_with_mentions("!userinfo 93", vec![StatsDispatch::author()])
        .await;
    observe();
    let wrong = target_member(GUILD, 92, None).user;
    fx.slash_with_resolved(
        "userinfo",
        user_options,
        serde_json::json!({"users": {"91": wrong}}),
    )
    .await;
    observe();

    assert_eq!(
        observed.iter().map(|(r, _)| r.len()).collect::<Vec<_>>(),
        [0, 0, 0, 0, 1, 1],
        "slash target, slash self, prefix mention, prefix self, raw ID, mismatched resolved ID"
    );
    assert!(observed[4].0[0].contains("/users/93 ") && observed[5].0[0].contains("/users/91 "));
    for ((_, reply), name) in observed.iter().zip([
        "targetuser",
        "mod",
        "targetuser",
        "mod",
        "restidentity",
        MISSING,
    ]) {
        assert!(
            reply.contains(&format!("Username:** {name}")) && reply.contains("Roles:** missing"),
            "{reply}"
        );
    }
    for index in [0, 2] {
        assert!(observed[index].1.contains("Global name:** Target Display"));
    }
}

// ============================================================================
// Command moderation actions, log context, plans, and purge
// ============================================================================

#[tokio::test]
async fn command_mod_action_shipped_and_plan_matrix() {
    let template = EnrolledTemplate::new().await;
    for (name, args, targeted, invocations) in [
        ("warn", "91 test reason", true, 1),
        ("kick", "91 test reason", true, 1),
        ("ban", "91 test reason", true, 1),
        ("timeout", "91 5 test reason", true, 1),
        ("timeout", "91 0 test reason", true, 1),
        ("warns", "91", true, 1),
        ("userinfo", "91", true, 1),
        ("banlist", "", false, 1),
        ("softban", "91 test reason", true, 1),
        ("unban", "91 test reason", true, 1),
        ("warnclear", "91", true, 1),
        ("ban", "91 test reason", true, 2),
    ] {
        StatsDispatch::assert_command_reports(
            &template,
            default_cmd(name),
            args,
            targeted,
            invocations,
            "mod_action",
            None,
        )
        .await;
    }
    for explicit_log in [true, false] {
        let mut steps = vec![PlanStep::AddRole { role_id: ROLE }];
        if explicit_log {
            steps.push(PlanStep::Log {
                event: "mod_action".into(),
                template: "custom {user}".into(),
            });
        }
        StatsDispatch::assert_command_reports(
            &template,
            custom_plan_cmd("custom-plan", "mod", "mod_action", steps),
            "91",
            true,
            1,
            "mod_action",
            None,
        )
        .await;
    }
    StatsDispatch::assert_command_reports(
        &template,
        custom_plan_cmd(
            "review-plan",
            "mod",
            "plan_executed",
            vec![PlanStep::Reply {
                template: "hello {user}".into(),
            }],
        ),
        "",
        false,
        1,
        "plan_executed",
        None,
    )
    .await;
}

#[tokio::test]
async fn command_log_context_custom_and_plan_matrix() {
    let template = EnrolledTemplate::new().await;
    const STD_TPL: &str = "{command}|{channel}|{target}|{target_id}|{user}|{mention}|{user_id}|{actor}|{actor_id}|{action}|{reason}";
    const PLAN_TPL: &str =
        "{command}|{channel}|{target}|{target_id}|{user}|{mention}|{actor}|{content}|{response}";
    const PLAN_HEAD: &str = "review-plan|<#1>|targetuser|91|targetuser|<@91>|Moderator (<@7>)";

    // Command alias must not replace the behavior's action.
    for (name, args) in [
        ("warn", "91 test reason"),
        ("ban", "91 test reason"),
        ("timeout", "91 5 test reason"),
        ("kick", "91 test reason"),
        ("softban", "91 test reason"),
        ("unban", "91 test reason"),
    ] {
        let mut cmd = default_cmd(name);
        cmd.name = format!("review-{name}");
        let expected = format!(
            "review-{name}|<#1>|targetuser|91|targetuser|<@91>|91|Moderator (<@7>)|7|{name}|test reason"
        );
        StatsDispatch::assert_command_reports(
            &template,
            cmd,
            args,
            true,
            1,
            "mod_action",
            Some((STD_TPL, &[expected.as_str()])),
        )
        .await;
    }

    for (name, alias, args, targeted, tpl, expected) in [
        (
            "warnclear",
            "review-clear",
            "91",
            true,
            "{command}|{channel}|{target}|{target_id}|{user}|{mention}|{actor}|{action}|{reason}|{count}|{response}",
            "review-clear|<#1>|targetuser|91|targetuser|<@91>|Moderator (<@7>)|warnclear|0|0|Cleared 0 warnings for targetuser.",
        ),
        (
            "purge",
            "review-purge",
            "2",
            false,
            "{command}|{channel}|{actor}|{action}|{reason}|{count}",
            "review-purge|<#1>|Moderator (<@7>)|purge|0 deleted|0",
        ),
        (
            "slowmode",
            "review-slowmode",
            "75",
            false,
            "{command}|{channel}|{actor}|{action}|{reason}|{seconds}|{duration}",
            "review-slowmode|<#1>|Moderator (<@7>)|slowmode|1m 15s|75|1m 15s",
        ),
    ] {
        let mut cmd = default_cmd(name);
        cmd.name = alias.into();
        StatsDispatch::assert_command_reports(
            &template,
            cmd,
            args,
            targeted,
            1,
            "mod_action",
            Some((tpl, &[expected])),
        )
        .await;
    }

    for (minutes, duration, event) in [
        (5, "5m", "timeout_add"),
        (0, "0s", "timeout_remove"),
        (5, "5m", "mod_action"),
        (0, "0s", "mod_action"),
    ] {
        let mut cmd = default_cmd("timeout");
        cmd.name = "review-timeout".into();
        cmd.log_event = event.into();
        let expected = format!(
            "review-timeout|<#1>|targetuser|91|targetuser|<@91>|91|Moderator (<@7>)|7|{minutes}|{duration}|test reason"
        );
        StatsDispatch::assert_command_reports(
            &template,
            cmd,
            &format!("91 {minutes} test reason"),
            true,
            1,
            event,
            Some((
                "{command}|{channel}|{target}|{target_id}|{user}|{mention}|{user_id}|{actor}|{actor_id}|{minutes}|{duration}|{reason}",
                &[expected.as_str()],
            )),
        )
        .await;
    }

    for event in ["plan_executed", "mod_action"] {
        let cmd = custom_plan_cmd(
            "review-plan",
            "mod",
            event,
            vec![
                PlanStep::AddRole { role_id: ROLE },
                PlanStep::Reply {
                    template: "hello {user}".into(),
                },
                PlanStep::Log {
                    event: event.into(),
                    template: "step {command}: {target}".into(),
                },
                PlanStep::Log {
                    event: event.into(),
                    template: "duplicate".into(),
                },
            ],
        );
        let first = format!("{PLAN_HEAD}|step review-plan: targetuser|hello Moderator");
        let second = format!("{PLAN_HEAD}|duplicate|hello Moderator");
        StatsDispatch::assert_command_reports(
            &template,
            cmd,
            "91",
            true,
            2,
            event,
            Some((PLAN_TPL, &[first.as_str(), second.as_str()])),
        )
        .await;
    }

    for log_event in ["", "plan_executed"] {
        let cmd = custom_plan_cmd(
            "review-plan",
            "mod",
            log_event,
            vec![
                PlanStep::Log {
                    event: "plan_executed".into(),
                    template: "FIRST {command}: {user} in {channel}".into(),
                },
                PlanStep::Reply {
                    template: "hello {user}".into(),
                },
                PlanStep::Log {
                    event: "plan_executed".into(),
                    template: "SECOND {command}: {response}".into(),
                },
            ],
        );
        StatsDispatch::assert_command_reports(
            &template,
            cmd,
            "",
            false,
            1,
            "plan_executed",
            Some((
                "{content}|{command}|{channel}|{user}|{mention}|{actor}",
                &[
                    "FIRST review-plan: Moderator in <#1>|review-plan|<#1>|Moderator|<@7>|Moderator (<@7>)",
                    "SECOND review-plan: hello Moderator|review-plan|<#1>|Moderator|<@7>|Moderator (<@7>)",
                ],
            )),
        )
        .await;
    }

    let auto_expected = format!("{PLAN_HEAD}|hello Moderator|hello Moderator");
    StatsDispatch::assert_command_reports(
        &template,
        custom_plan_cmd(
            "review-plan",
            "mod",
            "plan_executed",
            vec![
                PlanStep::AddRole { role_id: ROLE },
                PlanStep::Reply {
                    template: "hello {user}".into(),
                },
            ],
        ),
        "91",
        true,
        1,
        "plan_executed",
        Some((PLAN_TPL, &[auto_expected.as_str()])),
    )
    .await;
}

#[tokio::test]
async fn command_plan_requires_moderator_permission_and_a_target_where_applicable() {
    let fx = StatsDispatch::open(None, false, vec![]).await;
    fx.install_with(
        Permissions::VIEW_CHANNEL,
        Permissions::empty(),
        true,
        |guild| {
            guild
                .members
                .insert(UserId::new(TARGET), target_member(GUILD, TARGET, None));
        },
    );

    for (step, permission, args, expected_error, expected_write) in [
        (
            PlanStep::AddRole { role_id: ROLE },
            "everyone",
            "91",
            Some("targeted action plans require the command permission to be mod or higher"),
            None,
        ),
        (
            PlanStep::Kick,
            "everyone",
            "91",
            Some("targeted action plans require the command permission to be mod or higher"),
            None,
        ),
        (
            PlanStep::Kick,
            "mod",
            "",
            Some("Missing argument `user`."),
            None,
        ),
        (
            PlanStep::AddRole { role_id: ROLE },
            "everyone",
            "",
            None,
            Some(("PUT", "/guilds/10/members/7/roles/50")),
        ),
        (
            PlanStep::AddRole { role_id: ROLE },
            "mod",
            "91",
            None,
            Some(("PUT", "/guilds/10/members/91/roles/50")),
        ),
        (
            PlanStep::Kick,
            "mod",
            "91",
            None,
            Some(("DELETE", "/guilds/10/members/91")),
        ),
    ] {
        let cmd = custom_plan_cmd("custom-plan", permission, "mod_action", vec![step]);
        let env = cmd_env(
            fx.app(),
            &fx.ctx,
            &cmd,
            ACTOR,
            target_member(GUILD, ACTOR, None),
            args,
        );
        let outcome = crate::commands::behaviors::run(&env).await;
        if let Some(error) = expected_error {
            assert_eq!(
                outcome.err().expect("plan must be denied").to_string(),
                error
            );
        } else {
            assert!(outcome.is_ok(), "{:?}", outcome.err());
        }
        let writes: Vec<_> = std::mem::take(&mut *fx.captured.lock())
            .into_iter()
            .filter_map(|request| {
                let mut line = request.lines().next()?.split_whitespace();
                let method = line.next()?.to_owned();
                let uri = line.next()?;
                let path = uri
                    .split_once("/api/v10")
                    .map_or(uri, |(_, p)| p)
                    .to_owned();
                (method != "GET").then_some((method, path))
            })
            .collect();
        let expected: Vec<_> = expected_write
            .into_iter()
            .map(|(m, p)| (m.to_owned(), p.to_owned()))
            .collect();
        assert_eq!(writes, expected);
    }
}

#[tokio::test]
async fn command_purge_caps_the_fetch_and_deletes_the_returned_messages() {
    let temp = TempApp::open(None, "command-purge");
    let cmd = default_cmd("purge");

    // 256 would wrap to zero when passed to Serenity as u8 without the clamp.
    for (count, ids) in [("256", &[41, 42][..]), ("1", &[41][..])] {
        let messages = ids
            .iter()
            .map(|&id| {
                let mut message = Message::default();
                message.id = MessageId::new(id);
                message.channel_id = ChannelId::new(1);
                message
            })
            .collect();
        let (http, requests, server) = capturing_proxy_with(ProxyConfig {
            messages,
            ..Default::default()
        })
        .await;
        let ctx = test_context(Arc::new(http), Arc::new(Cache::new())).await;
        let env = cmd_env(
            &temp.app,
            &ctx,
            &cmd,
            ACTOR,
            target_member(GUILD, ACTOR, None),
            count,
        );
        let outcome = crate::commands::behaviors::run(&env).await.unwrap();
        assert_eq!(outcome.vars["count"], ids.len().to_string());
        let requests = requests.lock();
        assert_eq!(requests.len(), 2, "{requests:?}");
        let get = requests[0].lines().next().unwrap();
        let (path, query) = get
            .split_whitespace()
            .nth(1)
            .unwrap()
            .split_once('?')
            .unwrap();
        let limit = if count == "1" { "limit=1" } else { "limit=100" };
        assert!(
            get.starts_with("GET ") && path.ends_with("/channels/1/messages"),
            "{get}"
        );
        assert!(query.split('&').any(|param| param == limit), "{get}");
        let delete = requests[1].lines().next().unwrap();
        if ids.len() == 1 {
            assert!(
                delete.starts_with("DELETE ") && delete.contains("/channels/1/messages/41 "),
                "{delete}"
            );
        } else {
            assert!(
                delete.starts_with("POST ") && delete.contains("/channels/1/messages/bulk-delete "),
                "{delete}"
            );
            assert_eq!(
                request_json(&requests[1])["messages"],
                serde_json::json!(["41", "42"])
            );
        }
        server.abort();
    }
}

// ============================================================================
// Command access settings, grant_roles, and usage / help dispatch
// ============================================================================

#[tokio::test]
async fn prefix_and_slash_command_access_settings_and_grant_roles() {
    const PLAN_REPLY: &str = "custom plan ran";
    const DENIED: &str = "you don't have permission to use that command";
    let core = CoreTemplate::new();
    let reply_plan = || Behavior::Plan {
        steps: vec![PlanStep::Reply {
            template: PLAN_REPLY.into(),
        }],
    };

    // 1. Prefix enforces enabled, roles, and channels settings.
    {
        let cases: [(_, _, &[_], &[_], _); 5] = [
            (
                "disabled",
                false,
                &[],
                &[],
                Some("that command is disabled"),
            ),
            (
                "wrong-role",
                true,
                &[60],
                &[],
                Some("this command is restricted to specific roles"),
            ),
            ("matching-role", true, &[60, ROLE], &[], None),
            (
                "wrong-channel",
                true,
                &[],
                &[3],
                Some("this command is restricted to specific channels"),
            ),
            ("matching-channel", true, &[], &[2], None),
        ];
        let commands = cases
            .iter()
            .map(|&(name, enabled, roles, channels, _)| CommandDef {
                name: name.into(),
                enabled,
                permission: "mod".into(),
                roles: roles.to_vec(),
                channels: channels.to_vec(),
                behavior: reply_plan(),
                ..jmodguard::defaults::custom_command_fixture(name)
            })
            .collect();
        let fx = StatsDispatch::open(Some(&core), false, commands).await;
        fx.install(Permissions::BAN_MEMBERS);
        for (name, _, _, _, expected_denial) in cases {
            fx.prefix(&format!("!{name}")).await;
            let reply = fx.sent(name);
            let content = reply["content"].as_str().unwrap();
            if let Some(reason) = expected_denial {
                assert!(
                    content.ends_with(&format!(" — {reason}")),
                    "{name}: {reply}"
                );
            } else {
                assert_eq!(content, PLAN_REPLY, "{name}: {reply}");
            }
        }
    }

    // 2. grant_roles admit prefix and slash callers without the permission level (except owner).
    {
        let cases = [
            ("granted", "mod", vec![ROLE], None),
            ("granted-admin", "admin", vec![ROLE], None),
            ("ungranted", "mod", vec![60], Some(DENIED)),
            ("owner-only", "owner", vec![ROLE], Some(DENIED)),
        ];
        let commands = cases
            .iter()
            .map(|(name, permission, grant_roles, _)| CommandDef {
                name: (*name).into(),
                permission: (*permission).into(),
                grant_roles: grant_roles.clone(),
                behavior: reply_plan(),
                ..jmodguard::defaults::custom_command_fixture(name)
            })
            .collect();
        let fx = StatsDispatch::open(Some(&core), false, commands).await;
        fx.install(Permissions::empty());
        for slash in [false, true] {
            for (name, _, _, denial) in &cases {
                if slash {
                    fx.slash(name).await;
                } else {
                    fx.prefix(&format!("!{name}")).await;
                }
                let replies: Vec<String> = fx
                    .replies()
                    .into_iter()
                    .filter_map(|(_, payload)| payload["content"].as_str().map(str::to_owned))
                    .collect();
                match denial {
                    Some(reason) => assert!(
                        replies.iter().any(|t| t.contains(reason))
                            && !replies.iter().any(|t| t == PLAN_REPLY),
                        "{name} slash={slash}: {replies:?}"
                    ),
                    None => assert!(
                        replies.iter().any(|t| t == PLAN_REPLY),
                        "{name} slash={slash}: {replies:?}"
                    ),
                }
            }
        }
    }
}

#[tokio::test]
async fn usage_prefix_errors_and_help_agree() {
    let mut fx = StatsDispatch::open(None, false, Vec::new()).await;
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
async fn public_usage_replies_expire_in_prefix_and_deferred_slash_dispatch() {
    let core = CoreTemplate::new();
    for slash in [false, true] {
        let mut fx = StatsDispatch::open(Some(&core), false, Vec::new()).await;
        fx.install(Permissions::BAN_MEMBERS);
        if slash {
            fx.slash("ban").await;
        } else {
            fx.prefix("!ban").await;
        }
        let help = if slash {
            "`/help command:ban`"
        } else {
            "`!help ban`"
        };
        assert!(
            fx.sent("missing ban user")["content"]
                .as_str()
                .unwrap()
                .contains(help)
        );
        assert!(
            fx.deleted.try_recv().is_err(),
            "the reply was removed immediately"
        );

        tokio::time::pause();
        tokio::time::advance(crate::commands::USAGE_REPLY_LIFETIME).await;
        tokio::time::resume();
        let route = tokio::time::timeout(std::time::Duration::from_secs(2), fx.deleted.recv())
            .await
            .expect("temporary reply did not expire")
            .unwrap();
        let path = if slash {
            "/webhooks/1/token/messages/@original"
        } else {
            "/channels/2/messages/77"
        };
        assert!(route.contains(path), "{route}");
    }
}

#[tokio::test]
async fn usage_slash_errors_help_and_zero_purge() {
    let fx = StatsDispatch::open(None, false, Vec::new()).await;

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
        let fx = StatsDispatch::open(Some(&core), false, vec![cleanup]).await;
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
    let fx = StatsDispatch::open(Some(&core), false, vec![self_service, targeted]).await;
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

// ============================================================================
// Stats / status authorization, embeds, DM security, cold config, and fallback
// ============================================================================

/// Both prefix labels and the slash command require a current system grant
/// and server approval. An admitted invocation sends one log-style embed.
#[tokio::test]
async fn stats_prefix_and_slash_require_system_admin_and_approved_server() {
    const DENIED: &str = "you don't have permission to use that command";
    let fx = StatsDispatch::open(None, false, Vec::new()).await;
    async fn assert_stats_denied(fx: &StatsDispatch, reason: &str) {
        for (slash, input) in [(false, "!stats"), (false, "!status"), (true, "stats")] {
            if slash {
                fx.slash(input).await;
            } else {
                fx.prefix(input).await;
            }
            let denied = fx.sent(&format!("{input}: {reason}"));
            assert_eq!(denied["content"], DENIED, "{input} ({reason}): {denied}");
            assert!(!has_embed(&denied), "{input} ({reason}): {denied}");
        }
    }

    fx.install(Permissions::MANAGE_GUILD | Permissions::VIEW_CHANNEL);
    crate::db::enroll_guild(&fx.app().db, GUILD as i64, 10)
        .await
        .unwrap();
    fx.grant_system_admin().await;
    assert_stats_denied(&fx, "system admin in unapproved server").await;

    let (db, actor, guild) = (&fx.app().db, ACTOR as i64, GUILD as i64);
    crate::db::grant_server_admin(db, actor).await.unwrap();
    let (grant, _) = crate::db::server_admin_enrollments(db, actor)
        .await
        .unwrap();
    crate::db::request_server_enrollment(db, actor, grant.grant_id, guild, "Test guild".into())
        .await
        .unwrap();
    let request = crate::db::pending_server_enrollments(db)
        .await
        .unwrap()
        .remove(0);
    crate::db::approve_server_enrollment(db, guild, request.request_id.clone(), 11)
        .await
        .unwrap();
    crate::db::finish_server_enrollment(db, guild, actor, request.request_id)
        .await
        .unwrap();

    fx.revoke_system_admin().await;
    assert_stats_denied(&fx, "server admin without a current system grant").await;

    fx.grant_system_admin().await;
    fx.install(Permissions::VIEW_CHANNEL);
    fx.prefix("!stats").await;
    let prefix = fx.private_reply(false, "allowed canonical prefix");
    fx.prefix("!status").await;
    let alias = fx.private_reply(false, "allowed alias");
    fx.slash("stats").await;
    let slash = fx.private_reply(true, "allowed slash");
    assert_eq!(
        prefix["embeds"][0]["description"],
        "Server ID: `10`\n**Server stats**"
    );
    assert_eq!(
        alias["embeds"][0]["description"],
        "Server ID: `10`\n**Server stats**"
    );
    assert_eq!(slash["embeds"][0]["description"], "**Server stats**");

    let expected_layout = [
        ("Uptime", true),
        ("Cases", true),
        ("Warns", true),
        ("Bans", true),
        ("Release status", false),
        ("Container use", false),
    ]
    .map(|(name, inline)| {
        (
            format!("{} {name}", jmodguard::emoji::label(name).unwrap()),
            inline,
        )
    });
    let cases_label = format!("{} Cases", jmodguard::emoji::label("Cases").unwrap());
    for payload in [&prefix, &alias, &slash] {
        assert!(
            payload["content"].as_str().is_none_or(str::is_empty),
            "{payload}"
        );
        assert_eq!(payload["allowed_mentions"]["parse"], serde_json::json!([]));
        let embeds = payload["embeds"].as_array().unwrap();
        assert_eq!(embeds.len(), 1, "{payload}");
        let embed = &embeds[0];
        assert_eq!(
            embed["title"],
            format!("{} Status", jmodguard::emoji::STATUS)
        );
        assert_eq!(embed["color"], jmodguard::log_embeds::YELLOW);
        let fields = embed["fields"].as_array().unwrap();
        let layout: Vec<_> = fields
            .iter()
            .map(|f| {
                (
                    f["name"].as_str().unwrap().to_owned(),
                    f["inline"].as_bool().unwrap(),
                )
            })
            .collect();
        assert_eq!(layout, expected_layout);
        for field in &fields[1..4] {
            assert_eq!(
                field["value"],
                if field["name"] == cases_label {
                    "`unavailable`"
                } else {
                    "`0`"
                }
            );
        }
        let value = |name: &str| {
            let label = format!("{} {name}", jmodguard::emoji::label(name).unwrap());
            fields.iter().find(|f| f["name"] == label).unwrap()["value"]
                .as_str()
                .unwrap()
                .to_string()
        };
        assert!(value("Uptime").starts_with('`') && value("Uptime").ends_with('`'));
        let releases = value("Release status");
        for component in ["bot", "api", "webui"] {
            assert!(
                releases
                    .lines()
                    .any(|l| l.starts_with(&format!("**{component}:** "))),
                "{releases}"
            );
        }
        let containers = value("Container use");
        for label in [
            "Bot CPU",
            "Bot memory (real program use)",
            "API CPU",
            "API memory (real program use)",
        ] {
            assert!(
                containers.contains(&format!("**{label}:** `")),
                "{containers}"
            );
        }
        assert!(!containers.contains("pid"), "{containers}");
    }
    let report_fields = |payload: &serde_json::Value| {
        let mut fields = payload["embeds"][0]["fields"].clone();
        fields[0]["value"] = serde_json::Value::Null;
        fields
    };
    assert_eq!(report_fields(&prefix), report_fields(&alias));
    assert_eq!(report_fields(&prefix), report_fields(&slash));

    // A non-deferred slash answer and an oversized embed use the same bounds.
    let mut stats = default_cmd("stats");
    stats.log_event.clear();
    let mut embed = crate::templates::stats_embed(0, Some(0), 0, 0, None, 0);
    embed.fields[4].value = format!("`{}`", "🦀".repeat(900));
    embed.fields.push(jmodguard::log_embeds::Field {
        name: "Container use".into(),
        value: "名".repeat(2000),
        inline: false,
    });
    let outcome = simple_outcome(None, Some(embed));
    let access = fx.status_access().await;
    fx.deliver_initial_stats(&stats, &outcome, &access).await;
    let initial = fx.sent("initial slash");
    super::super::send_outcome(
        fx.app(),
        fx.http.as_ref(),
        &fx.cache,
        outcome_ctx(&stats),
        outcome,
        Some(&access),
    )
    .await;
    let prefix = fx.private_reply(false, "oversized prefix");
    let ephemeral = MessageFlags::EPHEMERAL.bits();
    assert_eq!(
        initial["flags"].as_u64().unwrap_or(0) & ephemeral,
        ephemeral,
        "initial status reply is private"
    );
    let embed = &prefix["embeds"][0];
    assert!(
        embed["description"]
            .as_str()
            .unwrap()
            .starts_with("Server ID: `10`\n")
    );
    assert_eq!(initial["embeds"][0]["fields"], embed["fields"]);
    let units = |value: &serde_json::Value| value.as_str().unwrap().encode_utf16().count();
    let mut total = units(&embed["title"]) + units(&embed["description"]);
    for field in embed["fields"].as_array().unwrap() {
        assert!(
            units(&field["name"]) <= 256 && units(&field["value"]) <= 1024,
            "{field}"
        );
        total += units(&field["name"]) + units(&field["value"]);
    }
    assert!(total <= 6000);
    let releases = embed["fields"][4]["value"].as_str().unwrap();
    assert!(releases.ends_with('…'), "{releases}");
    assert!(
        releases
            .trim_start_matches('`')
            .trim_end_matches('…')
            .chars()
            .all(|c| c == '🦀'),
        "a surrogate pair was split: {releases}"
    );
    let containers = embed["fields"][5]["value"].as_str().unwrap();
    assert!(containers.trim_end_matches('…').chars().all(|c| c == '名'));
}

#[tokio::test]
async fn stats_dm_security_blocks_replacement_and_guild_fallback() {
    let core = CoreTemplate::new();

    // 1. Membership replacement between render and DM blocks delivery of the old request.
    {
        let fx = StatsDispatch::open(Some(&core), false, Vec::new()).await;
        fx.setup_approved_admin(Permissions::VIEW_CHANNEL).await;
        let original = fx.status_access().await.enrollment;
        fx.status_dm.hold_open.store(true, Ordering::SeqCst);
        let replace = async {
            tokio::time::timeout(
                std::time::Duration::from_secs(2),
                fx.status_dm.opened.notified(),
            )
            .await
            .expect("the status command reaches Discord's DM channel lookup");
            let db = &fx.app().db;
            crate::db::retire_guild_enrollment(db, GUILD as i64, original.joined_at_ns)
                .await
                .unwrap();
            let replacement = crate::db::enroll_test_dashboard_guild(db, GUILD as i64, 20)
                .await
                .unwrap();
            assert_ne!(original, replacement);
            fx.status_dm.resume.notify_one();
        };
        tokio::join!(fx.prefix("!stats"), replace);
        assert!(
            fx.replies().is_empty(),
            "the old request must send no status data"
        );

        fx.prefix("!stats").await;
        assert!(has_embed(&fx.private_reply(
            false,
            "new request in the approved replacement"
        )));
    }

    // 2. A blocked status DM (403/50007) never falls back to a guild channel.
    {
        let fx = StatsDispatch::open(Some(&core), false, Vec::new()).await;
        fx.setup_approved_admin(Permissions::VIEW_CHANNEL).await;
        fx.status_dm.reject_messages.store(true, Ordering::SeqCst);
        fx.prefix("!status").await;
        let replies = fx.replies();
        assert_eq!(replies.len(), 1, "{replies:?}");
        assert!(
            replies[0].0.contains("/channels/80/messages") && has_embed(&replies[0].1),
            "{replies:?}"
        );
    }
}

#[tokio::test]
async fn slow_custom_slash_command_completes_the_same_public_response() {
    let mut help = jmodguard::defaults::custom_command_fixture("delayed-help");
    help.behavior = Behavior::Help;
    help.response.clear();
    let fx = StatsDispatch::open(None, false, vec![help]).await;
    fx.install(Permissions::MANAGE_GUILD);
    fx.slash_after_cold_config("delayed-help").await;

    let replies = fx.replies();
    assert_eq!(replies.len(), 1, "{replies:?}");
    assert!(
        replies[0].0.starts_with("PATCH ")
            && replies[0].0.contains("/messages/@original")
            && replies[0].1["content"]
                .as_str()
                .unwrap()
                .contains("`delayed-help`"),
        "{replies:?}"
    );
}

#[tokio::test]
async fn slow_legacy_slash_stats_follows_the_confirmed_public_notice_privately() {
    let core = CoreTemplate::new();
    let run_case = |edit_confirmed: bool| {
        let core = &core;
        async move {
            let fx = StatsDispatch::open(
                Some(core),
                true,
                vec![custom_stats_command("late-report", "")],
            )
            .await;
            fx.setup_approved_admin(Permissions::MANAGE_GUILD).await;
            fx.status_dm
                .leave_public_defer_loading
                .store(!edit_confirmed, Ordering::SeqCst);
            fx.slash_after_cold_config("late-report").await;

            let replies = fx.replies();
            assert_eq!(
                replies.len(),
                if edit_confirmed { 3 } else { 1 },
                "edit_confirmed={edit_confirmed}: {replies:?}"
            );
            let (route, notice) = &replies[0];
            assert!(
                route.starts_with("PATCH ") && route.contains("/messages/@original"),
                "{route}"
            );
            assert_eq!(notice["content"], super::super::PRIVATE_STATUS_NOTICE);
            assert!(!has_embed(notice), "{notice}");
            if edit_confirmed {
                for (route, reply) in &replies[1..] {
                    assert!(
                        route.starts_with("POST ")
                            && route.contains("/webhooks/1/token ")
                            && !route.contains("/messages/"),
                        "{route}"
                    );
                    assert_eq!(
                        reply["flags"].as_u64().unwrap() & MessageFlags::EPHEMERAL.bits(),
                        MessageFlags::EPHEMERAL.bits(),
                        "{reply}"
                    );
                }
                assert!(has_embed(&replies[1].1) && !has_embed(&replies[2].1));
                assert_plain_stats(replies[2].1["content"].as_str().unwrap());
            }
        }
    };
    tokio::join!(run_case(true), run_case(false));
}

#[tokio::test]
async fn custom_stats_response_utf16_header_and_embed_fallback() {
    let core = CoreTemplate::new();

    // 1. Custom `{response}` gets plain-text stats without embed; other custom text sits above embed.
    {
        let mut report = custom_stats_command("report", "Server report:\n{response}");
        report.aliases = vec!["report-old".into()];
        let fx = StatsDispatch::open(
            Some(&core),
            false,
            vec![report, custom_stats_command("numbers", "Latest numbers:")],
        )
        .await;
        fx.install(Permissions::MANAGE_GUILD | Permissions::VIEW_CHANNEL);
        fx.approve_guild().await;
        for (is_slash, label) in [
            (false, "legacy custom prefix is also protected"),
            (true, "legacy custom slash is also protected"),
        ] {
            if is_slash {
                fx.slash("report").await;
            } else {
                fx.prefix("!report").await;
            }
            let denied = fx.sent(label);
            assert_eq!(denied["content"], super::super::COMMAND_PERMISSION_DENIED);
            assert!(!has_embed(&denied));
        }

        fx.grant_system_admin().await;
        fx.prefix("!report-old").await;
        let prefix = fx.private_reply(false, "prefix alias {response}");
        fx.slash("report").await;
        let slash = fx.private_reply(true, "slash {response}");
        for (payload, source) in [(&prefix, "Server ID: `10`\n"), (&slash, "")] {
            let content = payload["content"].as_str().unwrap();
            assert!(
                content.starts_with(&format!(
                    "{source}Server report:\n**📊 Stats (this server)**"
                )),
                "{content}"
            );
            assert_plain_stats(content);
            assert!(!has_embed(payload), "stats shown twice: {payload}");
        }

        fx.prefix("!numbers").await;
        let prefix = fx.private_reply(false, "prefix custom text");
        fx.slash("numbers").await;
        let slash = fx.private_reply(true, "slash custom text");
        for payload in [&prefix, &slash] {
            assert_eq!(payload["content"], "Latest numbers:");
            assert_eq!(
                payload["embeds"][0]["title"],
                format!("{} Status", jmodguard::emoji::STATUS)
            );
            assert_eq!(payload["allowed_mentions"]["parse"], serde_json::json!([]));
        }
    }

    // 2. Status DM reserves UTF-16 space for the source header, and refused embeds fall back
    //    to plain text without parking the channel across prefix, deferred slash, and initial slash.
    {
        let emoji = "🚀".repeat(1024);
        let fx = StatsDispatch::open(
            Some(&core),
            true,
            vec![
                custom_stats_command("wide-report", &format!("{emoji}{{response}}")),
                custom_stats_command("wide-caption", &emoji),
            ],
        )
        .await;
        fx.setup_approved_admin(Permissions::MANAGE_GUILD | Permissions::VIEW_CHANNEL)
            .await;

        for (command, attempts) in [("!wide-report", 1), ("!wide-caption", 2)] {
            fx.prefix(command).await;
            let replies = fx.replies();
            assert_eq!(replies.len(), attempts, "{command}: {replies:?}");
            let (route, plain) = replies.last().unwrap();
            assert!(
                route.contains("/channels/80/messages") && !has_embed(plain),
                "{route}"
            );
            let content = plain["content"].as_str().unwrap();
            assert!(content.starts_with("Server ID: `10`\n"), "{command}");
            let units = content.encode_utf16().count();
            assert!(units <= 2000, "{command} used {units} UTF-16 units");
        }

        let assert_fallback = |label: &str, method: &str| {
            let replies = fx.replies();
            assert_eq!(replies.len(), 2, "{label}: {replies:?}");
            let (embed_route, embed) = &replies[0];
            let (text_route, text) = &replies[1];
            assert!(has_embed(embed) && !has_embed(text), "{label}: {replies:?}");
            assert!(
                embed_route.starts_with(method) && embed_route == text_route,
                "{label}"
            );
            if label.ends_with("prefix") {
                assert!(
                    text_route.contains("/channels/80/messages"),
                    "{label}: {text_route}"
                );
            }
            let mut content = text["content"].as_str().unwrap();
            if label.ends_with("prefix") {
                content = content
                    .strip_prefix("Server ID: `10`\n")
                    .expect("DM fallback names the source");
            }
            assert!(
                content.starts_with("**📊 Stats (this server)**"),
                "{content}"
            );
            assert_plain_stats(content);
            text.clone()
        };

        // Twice: a fallback that was delivered must not silence the next reply.
        for round in ["first", "second"] {
            fx.prefix("!status").await;
            assert_fallback(&format!("{round} prefix"), "POST");
        }
        fx.slash("stats").await;
        fx.assert_slash_visibility(true);
        assert_fallback("deferred slash", "PATCH");

        let stats = custom_stats_command("stats", "");
        let embed = crate::templates::stats_with_container_use(
            crate::templates::stats_embed(5, None, 0, 0, Some(&[]), 0),
            &jmodguard::cgroup::ContainerSample::unavailable(),
            None,
        );
        let text = crate::templates::stats_text_with_container_use(
            crate::templates::stats_response_with_update_availability(5, None, 0, 0, Some(&[]), 0),
            &jmodguard::cgroup::ContainerSample::unavailable(),
            None,
        );
        let outcome = simple_outcome(Some(text), Some(embed));
        let access = fx.status_access().await;
        fx.deliver_initial_stats(&stats, &outcome, &access).await;
        let text = assert_fallback("initial slash", "POST");
        let ephemeral = MessageFlags::EPHEMERAL.bits();
        assert_eq!(text["flags"].as_u64().unwrap_or(0) & ephemeral, ephemeral);
    }
}
