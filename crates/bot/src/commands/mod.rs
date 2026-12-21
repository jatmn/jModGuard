//! Data-driven command engine: commands live in the database (per-guild with
//! global fallback), dispatch through a shared pipeline (permission check,
//! cooldown, behavior execution), and mirror to Discord slash commands.

pub mod behaviors;
pub mod mod_reason_dm;
pub mod plans;
mod usage;
pub mod userinfo;
pub mod voice_lookup;

use anyhow::Result;
use serenity::builder::{
    Builder, CreateAllowedMentions, CreateCommand, CreateCommandOption, CreateEmbed, CreateMessage,
    EditInteractionResponse,
};
use serenity::client::Context;
use serenity::model::application::{CommandDataOptionValue, CommandOptionType, Interaction};
use serenity::model::prelude::{
    ChannelId, GuildId, PartialMember, Permissions, Role, RoleId, UserId,
};
use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::state::{BotState, CachedGuildConfig};
use crate::templates;
use crate::types::{Behavior, CommandDef};
use crate::{db, logging};

use std::collections::HashMap as StdHashMap;

// ---------------------------------------------------------------------------
// args
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct Args {
    parts: Vec<String>,
    pos: usize,
}

impl Args {
    pub fn new(raw: &str) -> Self {
        Self {
            parts: raw.split_whitespace().map(|s| s.to_string()).collect(),
            pos: 0,
        }
    }

    pub fn from_parts(parts: Vec<String>) -> Self {
        Self { parts, pos: 0 }
    }

    pub fn next_arg(&mut self) -> Option<String> {
        let v = self.parts.get(self.pos).cloned();
        if v.is_some() {
            self.pos += 1;
        }
        v
    }

    fn required(&mut self, name: &'static str) -> Result<String, usage::ArgumentError> {
        self.next_arg()
            .filter(|arg| !arg.trim().is_empty())
            .ok_or_else(|| usage::ArgumentError::missing(name))
    }

    fn number<T: std::str::FromStr>(
        &mut self,
        name: &'static str,
        expected: &'static str,
    ) -> Result<Option<T>, usage::ArgumentError> {
        self.next_arg()
            .map(|arg| {
                arg.parse()
                    .map_err(|_| usage::ArgumentError::invalid(name, expected))
            })
            .transpose()
    }

    pub fn peek(&self) -> Option<&str> {
        self.parts.get(self.pos).map(|s| s.as_str())
    }

    pub fn rest(&mut self) -> String {
        let rest: Vec<String> = self.parts[self.pos.min(self.parts.len())..].to_vec();
        self.pos = self.parts.len();
        rest.join(" ")
    }

    pub fn is_empty(&self) -> bool {
        self.pos >= self.parts.len()
    }

    pub(crate) fn strip_dm_flag(&mut self) -> bool {
        mod_reason_dm::take_prefix_dm_flag(&mut self.parts)
    }
}

// ---------------------------------------------------------------------------
// permission model
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum PermLevel {
    Everyone,
    Mod,
    Admin,
    Owner,
}

impl PermLevel {
    pub fn parse(s: &str) -> Self {
        match s.to_lowercase().as_str() {
            "owner" => Self::Owner,
            "admin" => Self::Admin,
            "mod" => Self::Mod,
            _ => Self::Everyone,
        }
    }
}

/// Computes the caller's effective permission level for a guild.
pub fn perm_level(
    app: &BotState,
    guild_roles: &StdHashMap<serenity::model::id::RoleId, Role>,
    member: &serenity::model::guild::Member,
) -> PermLevel {
    permission_level(
        app.cfg.bot.owner_id,
        guild_roles,
        member.user.id.get(),
        member.roles.iter().map(|role| role.get()),
    )
}

pub fn permission_level(
    owner_id: u64,
    guild_roles: &StdHashMap<RoleId, Role>,
    user_id: u64,
    role_ids: impl IntoIterator<Item = u64>,
) -> PermLevel {
    if user_id == owner_id {
        return PermLevel::Owner;
    }
    let mut bits = 0u64;
    for role_id in role_ids {
        if let Some(role) = guild_roles.get(&RoleId::new(role_id)) {
            bits |= role.permissions.bits();
        }
    }
    let perms = Permissions::from_bits_truncate(bits);
    if perms.contains(Permissions::ADMINISTRATOR) || perms.contains(Permissions::MANAGE_GUILD) {
        return PermLevel::Admin;
    }
    let mod_perms = Permissions::from_bits_truncate(
        Permissions::KICK_MEMBERS.bits()
            | Permissions::BAN_MEMBERS.bits()
            | Permissions::MANAGE_MESSAGES.bits()
            | Permissions::MODERATE_MEMBERS.bits(),
    );
    if perms.intersects(mod_perms) {
        return PermLevel::Mod;
    }
    PermLevel::Everyone
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModeratorStatus {
    Moderator,
    Member,
    /// The guild or a required role is not cached, so status cannot be resolved.
    Unknown,
}

/// Guild-cache lookup. A miss is [`ModeratorStatus::Unknown`], not a member.
pub fn cached_moderator_status(
    app: &BotState,
    cache: &serenity::cache::Cache,
    guild_id: GuildId,
    user_id: u64,
    role_ids: &[u64],
) -> ModeratorStatus {
    let Some(guild) = cache.guild(guild_id) else {
        return ModeratorStatus::Unknown;
    };
    if role_ids
        .iter()
        .any(|id| !guild.roles.contains_key(&RoleId::new(*id)))
    {
        return ModeratorStatus::Unknown;
    }
    if permission_level(
        app.cfg.bot.owner_id,
        &guild.roles,
        user_id,
        role_ids.iter().copied(),
    ) >= PermLevel::Mod
    {
        ModeratorStatus::Moderator
    } else {
        ModeratorStatus::Member
    }
}

/// `true` only when the cache shows moderator or higher. Unknown is `false`,
/// so admission still sees the message; kick and ban must consult
/// [`cached_moderator_status`] before punishing the member.
pub fn cached_is_moderator(
    app: &BotState,
    ctx: &Context,
    guild_id: GuildId,
    user_id: u64,
    role_ids: &[u64],
) -> bool {
    cached_moderator_status(app, &ctx.cache, guild_id, user_id, role_ids)
        == ModeratorStatus::Moderator
}

/// Whether this member can use Mention Everyone in the channel.
///
/// `Unknown` means the channel is not in `guild.channels` or `guild.threads`,
/// a thread's parent channel is not cached, or the guild or member needed for
/// that lookup is missing. That is not a deny: the message can still be
/// deleted, but kick and ban are withheld.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum MentionPermission {
    Allowed,
    Denied,
    Unknown,
}

/// Moderator bit and mention permission for one gateway message.
///
/// The author id is the message author. `PartialMember::user` is often null,
/// and `Member::from` then fills a default user id that must not be used here.
pub(crate) struct MessageAuthorScope {
    pub is_moderator: bool,
    pub mention: MentionPermission,
}

/// Mention permission for one gateway message.
///
/// A missing guild cache entry or a message with no member is unknown, not a
/// cached deny. The author is not treated as a moderator.
pub(crate) fn author_message_scope(
    owner_id: u64,
    guild: Option<&serenity::model::guild::Guild>,
    channel_id: ChannelId,
    author_id: UserId,
    partial: Option<&serenity::model::guild::PartialMember>,
) -> MessageAuthorScope {
    match (guild, partial) {
        (Some(guild), Some(partial)) => {
            message_author_scope(owner_id, guild, channel_id, author_id, partial)
        }
        _ => MessageAuthorScope {
            is_moderator: false,
            mention: MentionPermission::Unknown,
        },
    }
}

pub(crate) fn message_author_scope(
    owner_id: u64,
    guild: &serenity::model::guild::Guild,
    channel_id: ChannelId,
    author_id: UserId,
    partial: &serenity::model::guild::PartialMember,
) -> MessageAuthorScope {
    let is_moderator = permission_level(
        owner_id,
        &guild.roles,
        author_id.get(),
        partial.roles.iter().map(|role| role.get()),
    ) >= PermLevel::Mod;
    MessageAuthorScope {
        is_moderator,
        mention: mention_permission_for_member(
            guild,
            channel_id,
            author_id,
            &partial.roles,
            Some(partial),
        ),
    }
}

/// Mention Everyone in this channel, including overwrites and thread parents.
///
/// Application ownership is not a Discord permission. True only when the
/// channel permission is [`MentionPermission::Allowed`].
pub fn can_mention_everyone_in(
    guild: &serenity::model::guild::Guild,
    channel_id: ChannelId,
    user_id: UserId,
    role_ids: &[RoleId],
) -> bool {
    mention_permission_in(guild, channel_id, user_id, role_ids) == MentionPermission::Allowed
}

pub(crate) fn mention_permission_in(
    guild: &serenity::model::guild::Guild,
    channel_id: ChannelId,
    user_id: UserId,
    role_ids: &[RoleId],
) -> MentionPermission {
    mention_permission_for_member(guild, channel_id, user_id, role_ids, None)
}

fn mention_permission_for_member(
    guild: &serenity::model::guild::Guild,
    channel_id: ChannelId,
    user_id: UserId,
    role_ids: &[RoleId],
    gateway_member: Option<&PartialMember>,
) -> MentionPermission {
    let Some(channel) = channel_for_member_permissions(guild, channel_id) else {
        return MentionPermission::Unknown;
    };
    if !guild.roles.contains_key(&RoleId::new(guild.id.get()))
        || role_ids.iter().any(|id| !guild.roles.contains_key(id))
    {
        return MentionPermission::Unknown;
    }
    // Serenity asserts that an embedded user matches the supplied ID. When
    // they differ, keep the gateway author ID and reuse the role-only path.
    let fallback;
    let member = match gateway_member {
        Some(member) if member.user.as_ref().is_none_or(|user| user.id == user_id) => member,
        _ => {
            fallback = partial_member(guild.id, role_ids);
            let Some(member) = fallback.as_ref() else {
                return MentionPermission::Unknown;
            };
            member
        }
    };
    let perms = guild.partial_member_permissions_in(channel, user_id, member);
    if perms.contains(Permissions::MENTION_EVERYONE) {
        MentionPermission::Allowed
    } else {
        MentionPermission::Denied
    }
}

/// Whether `user_id` with `role_ids` may see `channel_id`, including overwrites
/// and thread parents. Prefer the gateway author id over `Member::user.id` when
/// the member payload omitted `user` (prefix commands).
pub(crate) fn member_can_view_channel(
    guild: &serenity::model::guild::Guild,
    user_id: UserId,
    role_ids: &[RoleId],
    channel_id: ChannelId,
) -> bool {
    member_has_channel_permission(
        guild,
        user_id,
        role_ids,
        channel_id,
        Permissions::VIEW_CHANNEL,
    )
}

/// Parent `VIEW_CHANNEL` does not grant access to a private thread. Effective
/// `MANAGE_THREADS` does. The gateway cache does not store other users' thread
/// membership, so an uncached membership does not grant access.
pub(crate) fn private_thread_visible_to(
    guild: &serenity::model::guild::Guild,
    user_id: UserId,
    role_ids: &[RoleId],
    channel_id: ChannelId,
) -> bool {
    let Some(channel) = cached_channel(guild, channel_id) else {
        return true;
    };
    if channel.kind != serenity::model::channel::ChannelType::PrivateThread {
        return true;
    }
    member_has_channel_permission(
        guild,
        user_id,
        role_ids,
        channel_id,
        Permissions::MANAGE_THREADS,
    ) || cached_caller_is_thread_member(channel, user_id)
}

fn member_has_channel_permission(
    guild: &serenity::model::guild::Guild,
    user_id: UserId,
    role_ids: &[RoleId],
    channel_id: ChannelId,
    permission: Permissions,
) -> bool {
    let Some(channel) = channel_for_member_permissions(guild, channel_id) else {
        return false;
    };
    if !guild.roles.contains_key(&RoleId::new(guild.id.get()))
        || role_ids.iter().any(|id| !guild.roles.contains_key(id))
    {
        return false;
    }
    let Some(partial) = partial_member(guild.id, role_ids) else {
        return false;
    };
    guild
        .partial_member_permissions_in(channel, user_id, &partial)
        .contains(permission)
}

/// `GuildChannel.member` is the current gateway user and has no user id.
/// It must not be treated as this caller's membership.
fn cached_caller_is_thread_member(
    _thread: &serenity::model::channel::GuildChannel,
    _actor: UserId,
) -> bool {
    false
}

/// `PartialMember` is `non_exhaustive`, so tests and this helper share a decode.
fn partial_member(
    guild_id: GuildId,
    role_ids: &[RoleId],
) -> Option<serenity::model::guild::PartialMember> {
    let roles: Vec<String> = role_ids.iter().map(|id| id.get().to_string()).collect();
    serde_json::from_value(serde_json::json!({
        "deaf": false,
        "joined_at": null,
        "mute": false,
        "nick": null,
        "roles": roles,
        "pending": false,
        "premium_since": null,
        "guild_id": guild_id.get().to_string(),
        "user": null,
        "permissions": null,
        "unusual_dm_activity_until": null,
        "avatar": null,
        "banner": null,
        "avatar_decoration_data": null,
    }))
    .ok()
}

fn is_thread(kind: serenity::model::channel::ChannelType) -> bool {
    matches!(
        kind,
        serenity::model::channel::ChannelType::PublicThread
            | serenity::model::channel::ChannelType::PrivateThread
            | serenity::model::channel::ChannelType::NewsThread
    )
}

fn cached_channel(
    guild: &serenity::model::guild::Guild,
    channel_id: ChannelId,
) -> Option<&serenity::model::channel::GuildChannel> {
    guild
        .channels
        .get(&channel_id)
        .or_else(|| guild.threads.iter().find(|thread| thread.id == channel_id))
}

fn channel_for_member_permissions(
    guild: &serenity::model::guild::Guild,
    channel_id: ChannelId,
) -> Option<&serenity::model::channel::GuildChannel> {
    if let Some(channel) = guild.channels.get(&channel_id) {
        return permission_channel(guild, channel);
    }
    let thread = guild
        .threads
        .iter()
        .find(|thread| thread.id == channel_id)?;
    permission_channel(guild, thread)
}

fn permission_channel<'a>(
    guild: &'a serenity::model::guild::Guild,
    channel: &'a serenity::model::channel::GuildChannel,
) -> Option<&'a serenity::model::channel::GuildChannel> {
    if is_thread(channel.kind) {
        let parent_id = channel.parent_id?;
        return guild.channels.get(&parent_id);
    }
    Some(channel)
}

/// Guild-level permissions from roles (owner bypass included).
pub fn guild_permissions(
    guild_roles: &StdHashMap<serenity::model::id::RoleId, Role>,
    member: &serenity::model::guild::Member,
) -> Permissions {
    let mut bits = 0u64;
    for role_id in &member.roles {
        if let Some(role) = guild_roles.get(role_id) {
            bits |= role.permissions.bits();
        }
    }
    Permissions::from_bits_truncate(bits)
}

/// Gateway `Member` payloads must use the message/interaction author id for
/// permission checks. `PartialMember::user` is often null and `Member::from`
/// then fills a default user id that must not win over the cached member row.
fn actor_member_for_command(
    actor: UserId,
    member: serenity::model::guild::Member,
) -> serenity::model::guild::Member {
    let mut member = member;
    member.user.id = actor;
    member
}

/// Discord supplies the caller's current roles on each message/interaction; the
/// guild member cache can lag behind role removals. Prefer invocation data when
/// present and use the cache only as a fallback.
fn resolve_actor_member_for_enforcement(
    actor: UserId,
    member_from_invocation: Option<serenity::model::guild::Member>,
    cached_member: Option<serenity::model::guild::Member>,
) -> Option<serenity::model::guild::Member> {
    member_from_invocation
        .or(cached_member)
        .map(|member| actor_member_for_command(actor, member))
}

/// Resolves (guild roles, caller member) for command enforcement, preferring
/// invocation-supplied member data when present and falling back to the guild
/// member cache, then an HTTP guild fetch. Never holds a cache reference across
/// `.await`.
async fn guild_snapshot(
    ctx: &Context,
    guild_id: GuildId,
    member_from_msg: Option<serenity::model::guild::Member>,
    actor: UserId,
) -> Option<(StdHashMap<RoleId, Role>, serenity::model::guild::Member)> {
    if let Some(guild) = ctx.cache.guild(guild_id) {
        let member = resolve_actor_member_for_enforcement(
            actor,
            member_from_msg,
            guild.members.get(&actor).cloned(),
        );
        return member.map(|m| (guild.roles.clone(), m));
    }
    tracing::warn!("guild {guild_id} not in cache; falling back to HTTP fetch");
    match ctx.http.get_guild(guild_id).await {
        Ok(guild) => {
            // REST guild payload carries roles but no member map.
            let member = resolve_actor_member_for_enforcement(actor, member_from_msg, None);
            member.map(|m| (guild.roles.clone(), m))
        }
        Err(e) => {
            tracing::warn!("HTTP guild fetch for {guild_id} failed: {e}");
            None
        }
    }
}

const COMMAND_PERMISSION_DENIED: &str = "you don't have permission to use that command";

struct StatusAccess<'a> {
    app: &'a BotState,
    actor: UserId,
    enrollment: db::GuildEnrollment,
}

impl<'a> StatusAccess<'a> {
    async fn capture(app: &'a BotState, guild: GuildId, actor: UserId) -> Option<Self> {
        let enrollment = status_enrollment(app, i64::try_from(guild.get()).ok()?, actor).await?;
        Some(Self {
            app,
            actor,
            enrollment,
        })
    }

    async fn is_current(&self) -> bool {
        status_enrollment(self.app, self.enrollment.guild_id, self.actor)
            .await
            .as_ref()
            == Some(&self.enrollment)
    }
}

async fn status_enrollment(
    app: &BotState,
    guild: i64,
    actor: UserId,
) -> Option<db::GuildEnrollment> {
    db::system_admin_command_enrollment(
        &app.db,
        guild,
        i64::try_from(actor.get()).ok()?,
        actor.get() == app.cfg.bot.owner_id,
    )
    .await
    .inspect_err(|error| {
        tracing::warn!("system admin command access cannot be verified: {error:#}")
    })
    .ok()
    .flatten()
}

fn check_enforcement(
    app: &BotState,
    _cfg: &CachedGuildConfig,
    cmd: &CommandDef,
    guild_roles: &StdHashMap<serenity::model::id::RoleId, Role>,
    member: &serenity::model::guild::Member,
    channel_id: serenity::model::id::ChannelId,
) -> Result<(), String> {
    if !cmd.enabled {
        return Err("that command is disabled".into());
    }
    let level = perm_level(app, guild_roles, member);
    let required = PermLevel::parse(&cmd.permission);
    // A granted role replaces only this level check, and never for `owner`.
    let granted = required < PermLevel::Owner
        && cmd
            .grant_roles
            .iter()
            .any(|r| member.roles.contains(&RoleId::new(*r)));
    // The fixed system commands check the separate, instance-level grant.
    let fixed_system_command = cmd.behavior.is_system_admin_only()
        && crate::defaults::is_system_admin_command_label(&cmd.name);
    if level < required && !granted && !fixed_system_command {
        return Err(COMMAND_PERMISSION_DENIED.into());
    }
    if !cmd.roles.is_empty()
        && !cmd
            .roles
            .iter()
            .any(|r| member.roles.contains(&RoleId::new(*r)))
    {
        return Err("this command is restricted to specific roles".into());
    }
    if !cmd.channels.is_empty() && !cmd.channels.contains(&channel_id.get()) {
        return Err("this command is restricted to specific channels".into());
    }
    Ok(())
}

/// Caller context passed to behavior executors.
pub struct CmdEnv<'a> {
    pub app: &'a Arc<BotState>,
    pub ctx: &'a Context,
    pub cmd: &'a CommandDef,
    pub guild_id: GuildId,
    pub channel_id: serenity::model::id::ChannelId,
    pub actor: serenity::model::id::UserId,
    pub actor_member: serenity::model::guild::Member,
    pub args: Args,
    /// When true, DM the moderation reason to the target before kick/ban.
    pub dm: bool,
    /// Source message (prefix commands) — None for slash commands.
    pub source_message: Option<serenity::model::id::MessageId>,
}

pub(super) async fn refuse_fenced_discord_mutation(env: &CmdEnv<'_>) -> Result<()> {
    if db::guild_stores::guild_is_write_fenced(&env.app.db, env.guild_id.get() as i64).await? {
        return Err(db::guild_stores::GuildWriteFenced.into());
    }
    Ok(())
}

pub struct BehaviorOutcome {
    pub response: Option<String>,
    pub vars: BTreeMap<String, String>,
    /// Events already emitted by this invocation, including best-effort sends.
    /// A matching configured outcome event must not produce a second report.
    pub emitted_log_events: Vec<String>,
    /// True when the behavior's visible effect already landed in the
    /// invocation channel (e.g. `!say` posting there), so a confirmation
    /// reply would be redundant. Prefix dispatch sends nothing; slash
    /// dispatch withdraws the deferred answer (or answers ephemerally when
    /// the defer failed — an interaction must always be answered).
    pub suppress_response: bool,
    /// Behavior output presented as one log-style embed (Stats). It is sent
    /// in place of `response`, which stays the plain-text form: a response
    /// template using `{response}` gets that text and no embed, and it is the
    /// fallback when Discord refuses the embed for missing permissions.
    pub embed: Option<jmodguard::log_embeds::LogEmbed>,
}

// ---------------------------------------------------------------------------
// prefix dispatch
// ---------------------------------------------------------------------------

// Test builds leak two dispatchers before the prefix-check event can register.
// tracing-core's single-dispatcher path (`Rebuilder::JustOne`) takes no
// registry lock: a registration that already chose it can store
// `Interest::never` after a later rebuild. `Once` finishes both dispatchers
// before any thread reaches that event, and two of them keep later
// registrations on the locked multi-dispatcher path. Non-test builds omit this.
#[cfg(test)]
fn install_prefix_check_interest() {
    use std::sync::Once;
    use tracing::subscriber::Subscriber;

    struct ForceSometimes;
    impl Subscriber for ForceSometimes {
        fn register_callsite(
            &self,
            _: &'static tracing::Metadata<'static>,
        ) -> tracing::subscriber::Interest {
            tracing::subscriber::Interest::sometimes()
        }

        fn max_level_hint(&self) -> Option<tracing::level_filters::LevelFilter> {
            Some(tracing::level_filters::LevelFilter::DEBUG)
        }

        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            false
        }

        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }

        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

        fn event(&self, _: &tracing::Event<'_>) {}

        fn enter(&self, _: &tracing::span::Id) {}

        fn exit(&self, _: &tracing::span::Id) {}
    }

    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        std::mem::forget(tracing::Dispatch::new(ForceSometimes));
        std::mem::forget(tracing::Dispatch::new(ForceSometimes));
    });
}

pub async fn handle_prefix(
    app: &Arc<BotState>,
    http: &serenity::http::Http,
    cache: &serenity::cache::Cache,
    cfg: Arc<CachedGuildConfig>,
    msg: &serenity::model::channel::Message,
    ctx: Option<&Context>,
) -> Result<bool> {
    if msg.author.bot || msg.author.id.get() == cache.current_user().id.get() {
        return Ok(false);
    }
    let Some(guild_id) = msg.guild_id else {
        return Ok(false);
    };
    let prefix = &cfg.settings.prefix;
    #[cfg(test)]
    install_prefix_check_interest();
    tracing::debug!(
        content_len = msg.content.len(),
        starts = !prefix.is_empty() && msg.content.starts_with(prefix.as_str()),
        "prefix check"
    );
    if prefix.is_empty() || !msg.content.starts_with(prefix.as_str()) {
        return Ok(false);
    }
    let body = &msg.content[prefix.len()..];
    let mut it = body.splitn(2, char::is_whitespace);
    let Some(name) = it.next() else {
        return Ok(false);
    };
    if name.is_empty() {
        return Ok(false);
    }
    let raw_args = it.next().unwrap_or("");

    let Some(cmd) = cfg.find_command(name) else {
        tracing::debug!(
            "no command matched prefix input `{name}` in guild {guild_id} (prefix `{prefix}`)"
        );
        // Give the user feedback instead of silence: reply only to short
        // inputs so stray characters can't trigger spam.
        prefix_unknown_command_reply(
            app,
            msg.channel_id,
            http,
            guild_id.get(),
            UnknownCommandInput {
                name,
                prefix,
                raw_args,
                body,
            },
        )
        .await;
        return Ok(false);
    };
    let cmd = cmd.clone();
    let status = if cmd.behavior.is_system_admin_only() {
        let Some(access) = StatusAccess::capture(app, guild_id, msg.author.id).await else {
            raced_channel_say(
                app,
                msg.channel_id,
                http,
                guild_id.get(),
                COMMAND_PERMISSION_DENIED.into(),
            )
            .await;
            return Ok(true);
        };
        Some(access)
    } else {
        None
    };
    let ctx =
        ctx.ok_or_else(|| anyhow::anyhow!("prefix command dispatch requires gateway context"))?;

    // Resolve the caller's member data and the guild's roles. The cache is
    // preferred; if the guild is not cached (e.g. still flagged unavailable),
    // fall back to an HTTP guild fetch so commands still work.
    let member_from_msg = msg
        .member
        .clone()
        .map(|m| serenity::model::guild::Member::from(*m));
    let Some((guild_roles, member)) =
        guild_snapshot(ctx, guild_id, member_from_msg, msg.author.id).await
    else {
        tracing::warn!(
            "could not resolve member data for {} in {guild_id}",
            msg.author.id
        );
        return Ok(false);
    };

    if let Err(reason) = check_enforcement(app, &cfg, &cmd, &guild_roles, &member, msg.channel_id) {
        let text = format!("{} — {reason}", member.display_name());
        if raced_channel_say(app, msg.channel_id, http, guild_id.get(), text).await
            == RacedWrite::Cutoff
        {
            tracing::warn!("enforcement denial reply suppressed after writer cutoff");
        }
        return Ok(true);
    }

    if !cooldown_check(app, guild_id, msg.author.id, &cmd) {
        if raced_channel_say(
            app,
            msg.channel_id,
            http,
            guild_id.get(),
            "that command is on cooldown".into(),
        )
        .await
            == RacedWrite::Cutoff
        {
            tracing::warn!("cooldown reply suppressed after writer cutoff");
        }
        return Ok(true);
    }

    let mut args = Args::new(raw_args);
    let dm = if mod_reason_dm::command_supports_reason_dm(&cmd.behavior) {
        args.strip_dm_flag()
    } else {
        false
    };
    let userinfo_identity = if matches!(cmd.behavior, Behavior::UserInfo) {
        let target = match args.peek() {
            Some(token) => user_id_from_token(token),
            None => Some(msg.author.id),
        };
        target.and_then(|target| {
            std::iter::once(&msg.author)
                .chain(&msg.mentions)
                .find_map(|user| userinfo::InvocationIdentity::from_user(user, target))
        })
    } else {
        None
    };
    let env = CmdEnv {
        app,
        ctx,
        cmd: &cmd,
        guild_id,
        channel_id: msg.channel_id,
        actor: msg.author.id,
        actor_member: member,
        args,
        dm,
        source_message: Some(msg.id),
    };
    tracing::info!(
        "command `{}` invoked by {} in guild {} (channel {})",
        cmd.name,
        msg.author.id,
        guild_id,
        msg.channel_id
    );
    let outcome = match behaviors::run_with_userinfo_identity(
        &env,
        userinfo_identity,
        status.as_ref().map(|access| &access.enrollment),
    )
    .await
    {
        Ok(o) => o,
        Err(e) => {
            tracing::warn!("command `{}` failed: {e:#}", cmd.name);
            if status.is_some() {
                return Ok(true);
            }
            let argument = e.downcast_ref::<usage::ArgumentError>();
            let reply = match argument {
                Some(error) => usage::reply(error, &cfg, &cmd, usage::Invocation::Prefix(name)),
                None => format!("error: {e:#}"),
            };
            let message = text_message(
                reply,
                argument.is_some() || suppress_untrusted_mentions(&cmd.behavior),
            );
            if raced_channel_message(
                app,
                msg.channel_id,
                http,
                guild_id.get(),
                message,
                None,
                argument.is_some().then_some(&ctx.http),
            )
            .await
                == RacedWrite::Cutoff
            {
                tracing::warn!(
                    "command `{}` error reply suppressed after writer cutoff: {e:#}",
                    cmd.name
                );
            }
            return Ok(true);
        }
    };
    send_outcome(
        app,
        http,
        cache,
        OutcomeContext {
            cmd: &cmd,
            guild_id,
            channel_id: msg.channel_id,
            actor_id: msg.author.id,
        },
        outcome,
        status.as_ref(),
    )
    .await;
    Ok(true)
}

struct UnknownCommandInput<'a> {
    name: &'a str,
    prefix: &'a str,
    raw_args: &'a str,
    body: &'a str,
}

async fn prefix_unknown_command_reply(
    app: &Arc<BotState>,
    channel_id: serenity::model::id::ChannelId,
    http: &serenity::http::Http,
    guild_id: u64,
    input: UnknownCommandInput<'_>,
) {
    let UnknownCommandInput {
        name,
        prefix,
        raw_args,
        body,
    } = input;
    if raw_args.is_empty() && body.chars().count() <= 32 {
        let reply = format!("Unknown command `{name}`. Use `{prefix}help` to list commands.");
        if raced_channel_say(app, channel_id, http, guild_id, reply).await == RacedWrite::Cutoff {
            tracing::warn!("unknown-command reply suppressed after writer cutoff");
        }
    }
}

// ---------------------------------------------------------------------------
// slash commands
// ---------------------------------------------------------------------------

/// Registers guild slash commands from the command registry.
pub async fn sync_slash_commands(app: &Arc<BotState>, ctx: &Context, guild_id: GuildId) -> bool {
    let target = match db::get_slash_registry_version(&app.db).await {
        Ok(version) => version.max(app.acknowledged_slash_registry_version()),
        Err(error) => {
            tracing::warn!("slash sync: registry version load failed for {guild_id}: {error:#}");
            return false;
        }
    };
    sync_slash_commands_versioned_http(app, ctx, guild_id, target).await
}

/// Registry-poll variant: command rows and the version that identifies them
/// are read from one database snapshot. A lagging replica is retried instead
/// of allowing Discord to accept stale rows under a newer acknowledged version.
pub async fn sync_slash_commands_versioned_http(
    app: &Arc<BotState>,
    http: impl serenity::http::CacheHttp,
    guild_id: GuildId,
    target_version: u64,
) -> bool {
    let mut registrations = app.slash_registrations.lock().await;
    // A poll may have captured this guild before its leave event. Check after
    // taking the lock so a completed cleanup cannot be undone by that poll.
    // Treat unavailable guilds as pending too; guild-create will retry them.
    if http
        .cache()
        .is_some_and(|cache| cache.guild(guild_id).is_none())
    {
        return false;
    }
    let expected_revision = app.slash_registry_revision();
    if !app.slash_sync_due(
        guild_id.get(),
        target_version,
        &expected_revision,
        std::time::Instant::now(),
    ) {
        return false;
    }
    let (mut loaded_version, mut loaded_revision, mut commands) =
        match db::load_slash_commands_with_version(&app.db, guild_id.get() as i64).await {
            Ok(loaded) => loaded,
            Err(error) => {
                tracing::warn!(
                    "slash sync: versioned registry load failed for {guild_id}: {error:#}"
                );
                return false;
            }
        };
    if loaded_version != target_version || loaded_revision != expected_revision {
        match db::load_slash_commands_with_version_primary(&app.db, guild_id.get() as i64).await {
            Ok((version, revision, primary_commands)) => {
                loaded_version = version;
                loaded_revision = revision;
                commands = primary_commands;
            }
            Err(error) => {
                tracing::warn!(
                    "slash sync: primary registry load failed for {guild_id}: {error:#}"
                );
                return false;
            }
        }
    }
    if loaded_version != target_version || loaded_revision != expected_revision {
        tracing::warn!(
            "slash sync: registry snapshot {loaded_version}/{loaded_revision} for {guild_id} did not match expected {target_version}/{expected_revision}; will retry"
        );
        return false;
    }
    if !app.activation.may_record() {
        return false;
    }
    set_slash_commands(
        app,
        http.http(),
        guild_id,
        &commands,
        target_version,
        &expected_revision,
        &mut registrations,
    )
    .await
}

async fn set_slash_commands(
    app: &BotState,
    http: impl AsRef<serenity::http::Http>,
    guild_id: GuildId,
    registry: &std::collections::HashMap<String, CommandDef>,
    target: u64,
    revision: &str,
    registrations: &mut crate::state::SlashRegistrations,
) -> bool {
    let commands = slash_commands(registry);
    // Serenity sends this same serialization as the PUT body.
    let payload = match serde_json::to_string(&commands) {
        Ok(payload) => payload,
        Err(error) => {
            tracing::warn!("slash sync: cannot serialize commands for {guild_id}: {error}");
            return false;
        }
    };
    if registrations.matches(guild_id.get(), &payload) {
        return true;
    }
    // A failed or cancelled PUT may still reach Discord. Do not retain the
    // previous payload as proof that a later edit reverting to it needs no PUT.
    registrations.remove(guild_id.get());
    tracing::info!(
        guild_id = guild_id.get(),
        target,
        "syncing Discord slash commands"
    );
    let sync = tokio::time::timeout(
        crate::discord::DISCORD_REST_TIMEOUT,
        guild_id.set_commands(http.as_ref(), commands),
    );
    match crate::discord::race_discord_call(&app.activation, sync).await {
        crate::discord::DiscordCall::Cancelled => false,
        crate::discord::DiscordCall::Finished(Ok(Ok(_))) => {
            registrations.insert(guild_id.get(), payload);
            app.reset_slash_guild_retry(guild_id.get());
            true
        }
        crate::discord::DiscordCall::Finished(Ok(Err(e))) => {
            let class = crate::discord::classify_retry(&e);
            app.slash_sync_failed(
                guild_id.get(),
                target,
                revision,
                class,
                crate::discord::http_error_response(&e),
            );
            if class == crate::discord::RetryClass::Transient {
                tracing::warn!("slash sync deferred for {guild_id}: {e}");
            }
            false
        }
        crate::discord::DiscordCall::Finished(Err(_)) => {
            app.slash_sync_failed(
                guild_id.get(),
                target,
                revision,
                crate::discord::RetryClass::Transient,
                None,
            );
            tracing::warn!("slash sync timed out for {guild_id}");
            false
        }
    }
}

fn slash_commands(registry: &std::collections::HashMap<String, CommandDef>) -> Vec<CreateCommand> {
    let mut commands: Vec<CreateCommand> = Vec::new();
    let mut ordered: Vec<_> = registry.iter().collect();
    ordered.sort_unstable_by_key(|(name, _)| *name);
    for (_, cmd) in ordered {
        if !cmd.enabled {
            continue;
        }
        // Legacy rows predate WebUI validation. Keep their previous behavior
        // rather than silently dropping commands when rebuilding Discord's
        // whole guild command set after an upgrade.
        let name = sanitize_slash_name(&cmd.name);
        let description = slash_description(&cmd.description);
        let mut builder = CreateCommand::new(name).description(description);
        for opt in behaviors::slash_spec(&cmd.behavior) {
            let description = templates::render(opt.description, &BTreeMap::new());
            let mut o =
                CreateCommandOption::new(opt.kind, opt.name, &description).required(opt.required);
            if opt.kind == CommandOptionType::Integer {
                o = o.min_int_value(0);
            }
            builder = builder.add_option(o);
        }
        commands.push(builder);
    }
    commands
}

fn sanitize_slash_name(name: &str) -> String {
    let lowered: String = name
        .to_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let out = jmodguard::scalars::clip(lowered.trim_matches('-'), 32)
        .0
        .to_owned();
    if out.is_empty() {
        "command".to_string()
    } else {
        out
    }
}

fn slash_description(description: &str) -> String {
    if description.is_empty() {
        return "Custom command".to_string();
    }
    let (_, fit) = jmodguard::scalars::clip(description, 100);
    if fit != jmodguard::scalars::ScalarFit::Over {
        return description.to_string();
    }
    let (cut, _) = jmodguard::scalars::clip(description, 99);
    let mut out = String::with_capacity(cut.len() + '…'.len_utf8());
    out.push_str(cut);
    out.push('…');
    out
}

/// Owned data extracted from a `CommandInteraction` up front, because the
/// interaction itself is `!Send` (it borrows the cache) and must be dropped
/// before any `.await` in the dispatched future.
struct SlashCtx {
    id: serenity::model::id::InteractionId,
    token: String,
    channel_id: ChannelId,
    guild_id: GuildId,
    actor: UserId,
    member: Option<serenity::model::guild::Member>,
    name: String,
    options: Vec<(String, String)>,
}

pub async fn handle_interaction(app: &Arc<BotState>, ctx: &Context, interaction: Interaction) {
    if let Interaction::Component(interaction) = interaction {
        // Acknowledge already-posted cards without loading or applying an action.
        if interaction.data.custom_id.starts_with("jmgburst:") {
            use serenity::builder::{
                Builder, CreateInteractionResponse, CreateInteractionResponseMessage,
            };
            let content = crate::templates::render(
                crate::defaults::RETIRED_IMAGE_REVIEW,
                &std::collections::BTreeMap::new(),
            );
            if let Err(error) = CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content(content)
                    .ephemeral(true),
            )
            .execute(&ctx.http, (interaction.id, interaction.token.as_str()))
            .await
            {
                tracing::debug!(%error, "could not acknowledge retired image review");
            }
        }
        return;
    }
    let Interaction::Command(mut interaction) = interaction else {
        return;
    };

    let identity_target = interaction
        .data
        .options
        .iter()
        .find(|option| option.name == "user")
        .and_then(|option| match option.value {
            CommandDataOptionValue::User(id) => Some(id),
            _ => None,
        })
        .unwrap_or(interaction.user.id);
    let userinfo_identity =
        userinfo::InvocationIdentity::take_from_user(&mut interaction.user, identity_target)
            .or_else(|| {
                interaction
                    .data
                    .resolved
                    .users
                    .get_mut(&identity_target)
                    .and_then(|user| {
                        userinfo::InvocationIdentity::take_from_user(user, identity_target)
                    })
            });
    // Extract everything owned, then drop the interaction immediately.
    let slash = SlashCtx {
        id: interaction.id,
        token: interaction.token.clone(),
        channel_id: interaction.channel_id,
        guild_id: interaction.guild_id.unwrap_or_default(),
        actor: interaction.user.id,
        member: interaction.member.clone().map(|m| *m),
        name: interaction.data.name.clone(),
        options: interaction
            .data
            .options
            .iter()
            .map(|o| (o.name.clone(), option_value_string(Some(o.value.clone()))))
            .collect(),
    };
    drop(interaction);

    if slash.guild_id.get() == 0 {
        let _ = serenity::builder::CreateInteractionResponse::Message(
            serenity::builder::CreateInteractionResponseMessage::new()
                .content("this command only works inside a server")
                .ephemeral(true),
        )
        .execute(&ctx.http, (slash.id, slash.token.as_str()))
        .await;
        return;
    }
    let guild_id = slash.guild_id;

    // Resolve custom labels before choosing a defer when the config is ready.
    // On a slow read, keep the same future alive after a public defer.
    let shipped_privacy = crate::defaults::builtin_command_for_label(&slash.name)
        .map(|_| crate::defaults::is_system_admin_command_label(&slash.name));
    let load_config = app.configs.get(&app.db, guild_id.get());
    tokio::pin!(load_config);
    let (deferred, config) = match shipped_privacy {
        Some(private) => (
            Some(defer_slash(ctx, &slash, private).await),
            load_config.await,
        ),
        None => match tokio::time::timeout(Duration::from_millis(1500), load_config.as_mut()).await
        {
            Ok(config) => (None, config),
            Err(_) => (
                Some(defer_slash(ctx, &slash, false).await),
                load_config.await,
            ),
        },
    };

    let cfg = match config {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!("interaction: config load failed: {e:#}");
            respond(
                &app.activation,
                &slash,
                ctx,
                deferred.unwrap_or(SlashResponseState::Initial),
                "internal error",
                false,
            )
            .await;
            return;
        }
    };

    let Some(cmd) = cfg.find_command(&slash.name) else {
        tracing::debug!(
            "no slash command matched `{}` in guild {guild_id}",
            slash.name
        );
        respond(
            &app.activation,
            &slash,
            ctx,
            deferred.unwrap_or(SlashResponseState::Initial),
            "unknown command",
            false,
        )
        .await;
        return;
    };
    let cmd = cmd.clone();
    let private = cmd.behavior.is_system_admin_only();
    let deferred = match deferred {
        Some(state) => state,
        None => defer_slash(ctx, &slash, private).await,
    };
    let status = if private {
        let Some(access) = StatusAccess::capture(app, guild_id, slash.actor).await else {
            respond(
                &app.activation,
                &slash,
                ctx,
                deferred,
                COMMAND_PERMISSION_DENIED,
                false,
            )
            .await;
            return;
        };
        Some(access)
    } else {
        None
    };

    tracing::info!(
        "slash command `{}` invoked by {} in guild {}",
        cmd.name,
        slash.actor,
        guild_id
    );

    let actor_id = slash.actor;
    // Resolve roles + member via cache, falling back to HTTP (see
    // guild_snapshot). The interaction itself is dropped already.
    let snapshot = guild_snapshot(ctx, guild_id, slash.member.clone(), actor_id).await;
    let Some((guild_roles, member)) = snapshot else {
        respond(
            &app.activation,
            &slash,
            ctx,
            deferred,
            "guild not cached / member data unavailable",
            false,
        )
        .await;
        return;
    };

    if let Err(reason) = check_enforcement(app, &cfg, &cmd, &guild_roles, &member, slash.channel_id)
    {
        respond(
            &app.activation,
            &slash,
            ctx,
            deferred,
            &reason.to_string(),
            false,
        )
        .await;
        return;
    }
    if !cooldown_check(app, guild_id, actor_id, &cmd) {
        respond(
            &app.activation,
            &slash,
            ctx,
            deferred,
            "that command is on cooldown",
            false,
        )
        .await;
        return;
    }

    let (arg_parts, dm) = options_to_args_with_dm(&cmd, &slash.options);
    let env = CmdEnv {
        app,
        ctx,
        cmd: &cmd,
        guild_id,
        channel_id: slash.channel_id,
        actor: actor_id,
        actor_member: member,
        args: Args::from_parts(arg_parts),
        dm,
        source_message: None,
    };
    match behaviors::run_with_userinfo_identity(
        &env,
        userinfo_identity,
        status.as_ref().map(|access| &access.enrollment),
    )
    .await
    {
        Ok(outcome) => {
            if let Some(access) = &status
                && !access.is_current().await
            {
                respond(
                    &app.activation,
                    &slash,
                    ctx,
                    deferred,
                    COMMAND_PERMISSION_DENIED,
                    false,
                )
                .await;
                return;
            }
            if deliver_slash_success(
                &app.activation,
                &ctx.http,
                &slash,
                deferred,
                &cmd,
                &outcome,
                status.as_ref(),
            )
            .await
                != RacedWrite::Cutoff
            {
                log_outcome(
                    app,
                    &ctx.http,
                    &ctx.cache,
                    OutcomeContext {
                        cmd: &cmd,
                        guild_id,
                        channel_id: slash.channel_id,
                        actor_id,
                    },
                    outcome,
                )
                .await;
            }
        }
        Err(e) => {
            if status.is_some() {
                tracing::warn!("status command failed: {e:#}");
                respond(
                    &app.activation,
                    &slash,
                    ctx,
                    deferred,
                    "status unavailable",
                    false,
                )
                .await;
                return;
            }
            let argument = e.downcast_ref::<usage::ArgumentError>();
            let text = match argument {
                Some(error) => {
                    usage::reply(error, &cfg, &cmd, usage::Invocation::Slash(&slash.name))
                }
                None => format!("error: {e:#}"),
            };
            let delivery = respond(
                &app.activation,
                &slash,
                ctx,
                deferred,
                &text,
                argument.is_some() || suppress_untrusted_mentions(&cmd.behavior),
            )
            .await;
            // A public defer cannot become ephemeral. Give the caller time to
            // read the error, then remove that original interaction response.
            if argument.is_some()
                && deferred == SlashResponseState::DeferredPublic
                && delivery == RacedWrite::Finished
            {
                let http = Arc::clone(&ctx.http);
                schedule_usage_cleanup(&app.activation, async move {
                    http.delete_original_interaction_response(&slash.token)
                        .await
                });
            }
        }
    }
}

fn option_value_string(value: Option<CommandDataOptionValue>) -> String {
    match value {
        Some(CommandDataOptionValue::User(id)) => id.get().to_string(),
        Some(CommandDataOptionValue::Channel(id)) => id.get().to_string(),
        Some(CommandDataOptionValue::Role(id)) => id.get().to_string(),
        Some(CommandDataOptionValue::String(s)) => s,
        Some(CommandDataOptionValue::Integer(i)) => i.to_string(),
        Some(CommandDataOptionValue::Boolean(b)) => b.to_string(),
        Some(CommandDataOptionValue::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

pub(crate) fn options_to_args_with_dm(
    cmd: &CommandDef,
    options: &[(String, String)],
) -> (Vec<String>, bool) {
    let dm = if mod_reason_dm::command_supports_reason_dm(&cmd.behavior) {
        mod_reason_dm::slash_dm_flag(options)
    } else {
        false
    };
    let mut out = Vec::new();
    for spec in behaviors::slash_spec(&cmd.behavior) {
        if mod_reason_dm::slash_option_excluded_from_args(spec.name) {
            continue;
        }
        let s = options
            .iter()
            .find(|(n, _)| n == spec.name)
            .map(|(_, v)| v.clone())
            .unwrap_or_default();
        if !s.is_empty() {
            if matches!(cmd.behavior, Behavior::Ban { .. }) && spec.name == "minutes" {
                out.push(usage::BAN_MINUTES_FLAG.into());
            }
            // The positional timeout parser needs the minutes slot before
            // a slash reason, even when the moderator omits that option.
            if let Behavior::Timeout { default_minutes } = &cmd.behavior
                && spec.name == "reason"
                && out.len() == 1
            {
                out.push(default_minutes.to_string());
            }
            out.push(s);
        }
    }
    (out, dm)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SlashResponseState {
    Initial,
    DeferredPublic,
    DeferredEphemeral,
}

impl SlashResponseState {
    fn is_deferred(self) -> bool {
        self != Self::Initial
    }
}

async fn defer_slash(ctx: &Context, slash: &SlashCtx, private: bool) -> SlashResponseState {
    use serenity::builder::{CreateInteractionResponse, CreateInteractionResponseMessage};

    let mut message = CreateInteractionResponseMessage::new();
    if private {
        message = message.ephemeral(true);
    }
    let defer = CreateInteractionResponse::Defer(message);
    match defer
        .execute(&ctx.http, (slash.id, slash.token.as_str()))
        .await
    {
        Ok(()) if private => SlashResponseState::DeferredEphemeral,
        Ok(()) => SlashResponseState::DeferredPublic,
        Err(_) => SlashResponseState::Initial,
    }
}

async fn respond(
    activation: &crate::activation::Activation,
    slash: &SlashCtx,
    ctx: &Context,
    deferred: SlashResponseState,
    text: &str,
    suppress_mentions: bool,
) -> RacedWrite {
    let delivered = if deferred.is_deferred() {
        raced_slash_edit(
            activation,
            &ctx.http,
            slash.token.as_str(),
            text,
            suppress_mentions,
        )
        .await
    } else {
        raced_slash_create_message(
            activation,
            &ctx.http,
            slash.id,
            slash.token.as_str(),
            text,
            true,
            suppress_mentions,
        )
        .await
    };
    if delivered == RacedWrite::Cutoff {
        tracing::warn!(
            "slash response for `{name}` suppressed after writer cutoff",
            name = slash.name
        );
    }
    delivered
}

const USAGE_REPLY_LIFETIME: Duration = Duration::from_secs(30);

fn schedule_usage_cleanup(
    activation: &Arc<crate::activation::Activation>,
    delete: impl Future<Output = serenity::Result<()>> + Send + 'static,
) {
    let activation = Arc::clone(activation);
    let expires = tokio::time::Instant::now() + USAGE_REPLY_LIFETIME;
    tokio::spawn(async move {
        tokio::select! {
            () = tokio::time::sleep_until(expires) => {}
            () = activation.until_cutoff() => return,
        }
        if let crate::discord::DiscordCall::Finished(Err(error)) =
            crate::discord::race_discord_call(&activation, delete).await
        {
            tracing::debug!(%error, "could not delete temporary command usage reply");
        }
    });
}

/// Outcome of a cutoff-raced Discord write attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RacedWrite {
    /// Writer cutoff won before the call finished.
    Cutoff,
    /// The call finished (success or ordinary Discord error).
    Finished,
}

fn raced_write_chain(first: RacedWrite, second: RacedWrite) -> RacedWrite {
    if first == RacedWrite::Cutoff || second == RacedWrite::Cutoff {
        RacedWrite::Cutoff
    } else {
        RacedWrite::Finished
    }
}

fn suppress_untrusted_mentions(behavior: &Behavior) -> bool {
    // About includes the operator's free-text instance line.
    matches!(behavior, Behavior::UserInfo | Behavior::About)
}

fn no_mentions() -> CreateAllowedMentions {
    CreateAllowedMentions::new()
        .all_users(false)
        .all_roles(false)
        .everyone(false)
        .replied_user(false)
}

async fn raced_channel_say(
    app: &Arc<BotState>,
    channel_id: ChannelId,
    http: &serenity::http::Http,
    guild_id: u64,
    text: String,
) -> RacedWrite {
    raced_channel_text(app, channel_id, http, guild_id, text, false).await
}

async fn raced_channel_text(
    app: &Arc<BotState>,
    channel_id: ChannelId,
    http: &serenity::http::Http,
    guild_id: u64,
    text: String,
    suppress_mentions: bool,
) -> RacedWrite {
    raced_channel_message(
        app,
        channel_id,
        http,
        guild_id,
        text_message(text, suppress_mentions),
        None,
        None,
    )
    .await
}

fn text_message(text: String, suppress_mentions: bool) -> CreateMessage {
    let message = CreateMessage::new().content(text);
    if suppress_mentions {
        message.allowed_mentions(no_mentions())
    } else {
        message
    }
}

async fn raced_channel_message(
    app: &Arc<BotState>,
    channel_id: ChannelId,
    http: &serenity::http::Http,
    guild_id: u64,
    message: CreateMessage,
    fallback: Option<CreateMessage>,
    cleanup_http: Option<&Arc<serenity::http::Http>>,
) -> RacedWrite {
    let target = crate::discord::DiscordRestTarget::GuildChannel {
        guild: guild_id,
        channel: channel_id.get(),
    };
    if app
        .remembered_discord_targets
        .blocked(target, std::time::Instant::now())
    {
        return RacedWrite::Finished;
    }
    let recovery = app
        .remembered_discord_targets
        .capture_recovery_epoch(target);
    let call =
        crate::discord::race_discord_call(&app.activation, channel_id.send_message(http, message))
            .await;
    // Only the final attempt is remembered, so a refused embed whose plain-text
    // fallback succeeds does not park the channel.
    let refused =
        matches!(&call, crate::discord::DiscordCall::Finished(Err(error)) if embed_refused(error));
    let call = match fallback {
        Some(fallback) if refused => {
            tracing::warn!(
                "channel {channel_id} refused an embed reply for missing permissions; sending plain text"
            );
            crate::discord::race_discord_call(
                &app.activation,
                channel_id.send_message(http, fallback),
            )
            .await
        }
        _ => call,
    };
    match call {
        crate::discord::DiscordCall::Finished(Ok(posted)) => {
            app.remembered_discord_targets.forget(target);
            if let Some(http) = cleanup_http {
                let http = Arc::clone(http);
                let message_id = posted.id;
                schedule_usage_cleanup(&app.activation, async move {
                    channel_id.delete_message(&http, message_id).await
                });
            }
            RacedWrite::Finished
        }
        crate::discord::DiscordCall::Finished(Err(error)) => {
            app.remembered_discord_targets.observe_discord_error(
                recovery,
                &error,
                target,
                std::time::Instant::now(),
            );
            tracing::warn!("failed to send channel message: {error}");
            RacedWrite::Finished
        }
        crate::discord::DiscordCall::Cancelled => RacedWrite::Cutoff,
    }
}

async fn raced_slash_edit(
    activation: &crate::activation::Activation,
    http: &serenity::http::Http,
    token: &str,
    content: &str,
    suppress_mentions: bool,
) -> RacedWrite {
    let mut edit = EditInteractionResponse::new().content(content);
    if suppress_mentions {
        edit = edit.allowed_mentions(no_mentions());
    }
    raced_slash_edit_response(activation, http, token, edit, None, None).await
}

async fn raced_slash_edit_response(
    activation: &crate::activation::Activation,
    http: &serenity::http::Http,
    token: &str,
    edit: EditInteractionResponse,
    fallback: Option<EditInteractionResponse>,
    status: Option<&StatusAccess<'_>>,
) -> RacedWrite {
    let call = crate::discord::race_discord_call(activation, edit.execute(http, token)).await;
    let refused =
        matches!(&call, crate::discord::DiscordCall::Finished(Err(error)) if embed_refused(error));
    let call = match fallback {
        Some(fallback) if refused => {
            if let Some(access) = status
                && !access.is_current().await
            {
                return RacedWrite::Finished;
            }
            tracing::warn!("slash embed reply refused for missing permissions; sending plain text");
            crate::discord::race_discord_call(activation, fallback.execute(http, token)).await
        }
        _ => call,
    };
    match call {
        crate::discord::DiscordCall::Finished(Ok(_)) => RacedWrite::Finished,
        crate::discord::DiscordCall::Finished(Err(error)) => {
            tracing::warn!("failed to edit slash response: {error}");
            RacedWrite::Finished
        }
        crate::discord::DiscordCall::Cancelled => RacedWrite::Cutoff,
    }
}

async fn raced_slash_create_message(
    activation: &crate::activation::Activation,
    http: &serenity::http::Http,
    id: serenity::model::id::InteractionId,
    token: &str,
    content: &str,
    ephemeral: bool,
    suppress_mentions: bool,
) -> RacedWrite {
    let mut message = serenity::builder::CreateInteractionResponseMessage::new()
        .content(content)
        .ephemeral(ephemeral);
    if suppress_mentions {
        message = message.allowed_mentions(no_mentions());
    }
    raced_slash_create_response(activation, http, id, token, message, None, None).await
}

async fn raced_slash_create_response(
    activation: &crate::activation::Activation,
    http: &serenity::http::Http,
    id: serenity::model::id::InteractionId,
    token: &str,
    message: serenity::builder::CreateInteractionResponseMessage,
    fallback: Option<serenity::builder::CreateInteractionResponseMessage>,
    status: Option<&StatusAccess<'_>>,
) -> RacedWrite {
    let call = crate::discord::race_discord_call(
        activation,
        serenity::builder::CreateInteractionResponse::Message(message).execute(http, (id, token)),
    )
    .await;
    let refused =
        matches!(&call, crate::discord::DiscordCall::Finished(Err(error)) if embed_refused(error));
    let call = match fallback {
        Some(fallback) if refused => {
            if let Some(access) = status
                && !access.is_current().await
            {
                return RacedWrite::Finished;
            }
            tracing::warn!(
                "slash embed answer refused for missing permissions; sending plain text"
            );
            crate::discord::race_discord_call(
                activation,
                serenity::builder::CreateInteractionResponse::Message(fallback)
                    .execute(http, (id, token)),
            )
            .await
        }
        _ => call,
    };
    match call {
        crate::discord::DiscordCall::Finished(Ok(())) => RacedWrite::Finished,
        crate::discord::DiscordCall::Finished(Err(error)) => {
            tracing::warn!("failed to answer slash interaction: {error}");
            RacedWrite::Finished
        }
        crate::discord::DiscordCall::Cancelled => RacedWrite::Cutoff,
    }
}

const PRIVATE_STATUS_NOTICE: &str = "This command responds privately.";

async fn deliver_private_status_followup(
    http: &serenity::http::Http,
    slash: &SlashCtx,
    cmd: &CommandDef,
    outcome: &BehaviorOutcome,
    status: &StatusAccess<'_>,
) -> RacedWrite {
    use crate::discord::{DiscordCall, race_discord_call};
    use serenity::builder::CreateInteractionResponseFollowup;
    use serenity::model::channel::MessageFlags;

    // Discord can treat a follow-up sent directly after a defer as an edit
    // that ignores its ephemeral flag. Require confirmation the public
    // loading response was already completed with the generic notice.
    let activation = &status.app.activation;
    let edit = EditInteractionResponse::new().content(PRIVATE_STATUS_NOTICE);
    match race_discord_call(activation, edit.execute(http, &slash.token)).await {
        DiscordCall::Finished(Ok(message))
            if message.content == PRIVATE_STATUS_NOTICE
                && message
                    .flags
                    .is_none_or(|flags| !flags.contains(MessageFlags::LOADING)) => {}
        DiscordCall::Cancelled => return RacedWrite::Cutoff,
        _ => {
            tracing::warn!("could not verify completion of the public slash defer");
            return RacedWrite::Finished;
        }
    }

    let private = CreateInteractionResponseFollowup::new()
        .ephemeral(true)
        .allowed_mentions(no_mentions());
    let text = private.clone().content(render_outcome(cmd, outcome));
    let (reply, fallback) = if let Some(embed) = reply_embed(cmd, outcome) {
        let mut reply = private.embed(embed);
        if let Some(content) = embed_reply_content(cmd, outcome) {
            reply = reply.content(content);
        }
        (reply, Some(text))
    } else {
        (text, None)
    };
    let has_fallback = fallback.is_some();
    for (attempt, message) in Some(reply).into_iter().chain(fallback).enumerate() {
        if !status.is_current().await {
            return RacedWrite::Finished;
        }
        match race_discord_call(activation, message.execute(http, (None, &slash.token))).await {
            DiscordCall::Finished(Ok(_)) => return RacedWrite::Finished,
            DiscordCall::Cancelled => return RacedWrite::Cutoff,
            DiscordCall::Finished(Err(error))
                if attempt == 0 && has_fallback && embed_refused(&error) => {}
            DiscordCall::Finished(Err(error)) => {
                tracing::warn!("failed to follow up privately with slash status: {error}");
                return RacedWrite::Finished;
            }
        }
    }
    RacedWrite::Finished
}

async fn deliver_slash_success(
    activation: &crate::activation::Activation,
    http: &serenity::http::Http,
    slash: &SlashCtx,
    deferred: SlashResponseState,
    cmd: &CommandDef,
    outcome: &BehaviorOutcome,
    status: Option<&StatusAccess<'_>>,
) -> RacedWrite {
    if cmd.behavior.is_system_admin_only() {
        let Some(access) = status else {
            return RacedWrite::Finished;
        };
        if deferred == SlashResponseState::DeferredPublic {
            return deliver_private_status_followup(http, slash, cmd, outcome, access).await;
        }
    }
    let answer = slash_answer(cmd, outcome);
    let text = render_outcome(cmd, outcome);
    let suppress_mentions = suppress_untrusted_mentions(&cmd.behavior);
    match answer {
        SlashAnswer::Withdraw => {
            if deferred.is_deferred() {
                withdraw_deferred_slash_answer(activation, http, slash.token.as_str(), &cmd.name)
                    .await
            } else {
                raced_slash_create_message(
                    activation,
                    http,
                    slash.id,
                    slash.token.as_str(),
                    &text,
                    true,
                    suppress_mentions,
                )
                .await
            }
        }
        SlashAnswer::Public | SlashAnswer::Ephemeral => {
            if let Some(embed) = reply_embed(cmd, outcome) {
                // Same embed, disabled mentions and plain-text fallback as prefix.
                let content = embed_reply_content(cmd, outcome);
                return if deferred.is_deferred() {
                    let mut edit = EditInteractionResponse::new()
                        .embed(embed)
                        .allowed_mentions(no_mentions());
                    if let Some(content) = content {
                        edit = edit.content(content);
                    }
                    let mut fallback = EditInteractionResponse::new().content(text);
                    if suppress_mentions {
                        fallback = fallback.allowed_mentions(no_mentions());
                    }
                    raced_slash_edit_response(
                        activation,
                        http,
                        slash.token.as_str(),
                        edit,
                        Some(fallback),
                        status,
                    )
                    .await
                } else {
                    let public = answer == SlashAnswer::Public;
                    let mut message = serenity::builder::CreateInteractionResponseMessage::new()
                        .embed(embed)
                        .ephemeral(!public)
                        .allowed_mentions(no_mentions());
                    if let Some(content) = content {
                        message = message.content(content);
                    }
                    let mut fallback = serenity::builder::CreateInteractionResponseMessage::new()
                        .content(text)
                        .ephemeral(!public);
                    if suppress_mentions {
                        fallback = fallback.allowed_mentions(no_mentions());
                    }
                    raced_slash_create_response(
                        activation,
                        http,
                        slash.id,
                        slash.token.as_str(),
                        message,
                        Some(fallback),
                        status,
                    )
                    .await
                };
            }
            if deferred.is_deferred() {
                raced_slash_edit(
                    activation,
                    http,
                    slash.token.as_str(),
                    &text,
                    suppress_mentions,
                )
                .await
            } else {
                raced_slash_create_message(
                    activation,
                    http,
                    slash.id,
                    slash.token.as_str(),
                    &text,
                    answer != SlashAnswer::Public,
                    suppress_mentions,
                )
                .await
            }
        }
    }
}

// ---------------------------------------------------------------------------
// shared pipeline
// ---------------------------------------------------------------------------

fn truncate_to_char_limit(text: &str, max_units: usize) -> String {
    jmodguard::scalars::clip(text, max_units).0.to_owned()
}

const DISCORD_MESSAGE_LIMIT: usize = 2000;

fn render_outcome(cmd: &CommandDef, outcome: &BehaviorOutcome) -> String {
    // A skipped plan step stays visible whatever the response template, and
    // the reply body gives up room for it.
    let Some(notice) = outcome
        .vars
        .get(plans::PLAN_STEP_SKIPPED_VAR)
        .filter(|notice| !notice.is_empty())
    else {
        return render_outcome_within(cmd, outcome, DISCORD_MESSAGE_LIMIT);
    };
    let notice = truncate_to_char_limit(notice, DISCORD_MESSAGE_LIMIT);
    let limit = DISCORD_MESSAGE_LIMIT.saturating_sub(notice.chars().count() + 1);
    if limit == 0 || (cmd.response.is_empty() && outcome.response.is_none()) {
        return notice;
    }
    let body = render_outcome_within(cmd, outcome, limit);
    if body.is_empty() {
        notice
    } else {
        format!("{body}\n{notice}")
    }
}

fn render_outcome_within(cmd: &CommandDef, outcome: &BehaviorOutcome, limit: usize) -> String {
    // Commands that publish behavior text leave `response` empty. That text is
    // already produced (warnings, ban reasons, regex samples, help, voice).
    // It is never a template, and kick/ban variables must not be applied to it.
    if cmd.response.is_empty() {
        return match outcome.response.as_deref() {
            Some(text) => truncate_to_char_limit(text, limit),
            None => "done".to_string(),
        };
    }
    let clause = outcome
        .vars
        .get("mod_reason_dm_clause")
        .map(|s| s.as_str())
        .unwrap_or("");
    let clause_units = clause.chars().count();
    let body_limit = limit.saturating_sub(clause_units);
    let mut vars = outcome.vars.clone();
    vars.insert(
        "response".into(),
        outcome.response.clone().unwrap_or_default(),
    );
    // Keep stored defaults readable by older bots during a rollout or
    // rollback. Only the current process substitutes compact presentation;
    // other custom response text and raw numeric variables stay unchanged.
    let response = match (&cmd.behavior, cmd.response.as_str()) {
        (Behavior::Timeout { .. }, "Timed out {target} for {minutes} minutes | {reason}") => {
            "Timed out {target} for {duration} | {reason}"
        }
        (Behavior::Slowmode { .. }, "Slowmode set to {seconds}s") => "Slowmode set to {duration}",
        (Behavior::Kick { .. }, "Kicked {target} | {reason}")
            if vars.contains_key("mod_reason_dm_clause") =>
        {
            "Kicked {target} | {reason}{mod_reason_dm_clause}"
        }
        (Behavior::Ban { .. }, "Banned {target} | {reason}")
            if vars.contains_key("mod_reason_dm_clause") =>
        {
            "Banned {target} | {reason}{mod_reason_dm_clause}"
        }
        _ => &cmd.response,
    };
    // A built-in's shipped reply gets its map emoji; custom replies opt in with `{emoji}`.
    let shipped = crate::defaults::default_commands()
        .iter()
        .any(|d| d.name.eq_ignore_ascii_case(&cmd.name) && d.response == cmd.response);
    let decorated =
        shipped.then(|| jmodguard::emoji::decorate_template(command_emoji(cmd), response));
    if !shipped
        && response.contains("{emoji}")
        && !vars.contains_key("emoji")
        && let Some(emoji) = command_emoji(cmd)
    {
        vars.insert("emoji".into(), emoji.into());
    }
    let template = decorated.as_deref().unwrap_or(response);
    if response.contains("{mod_reason_dm_clause}") {
        return templates::render_bounded(template, &vars, limit);
    }
    let mut render_vars = vars.clone();
    render_vars.remove("mod_reason_dm_clause");
    let rendered = templates::render_bounded(template, &render_vars, body_limit);
    if !clause.is_empty()
        && matches!(
            (&cmd.behavior, response),
            (
                Behavior::Kick { .. },
                "Kicked {target} | {reason}" | "Kicked {target} | {reason}{mod_reason_dm_clause}"
            ) | (
                Behavior::Ban { .. },
                "Banned {target} | {reason}" | "Banned {target} | {reason}{mod_reason_dm_clause}"
            )
        )
    {
        return format!("{rendered}{clause}");
    }
    rendered
}

/// The embed to send for a confirmed reply. A customized response that uses
/// `{response}` already carries the plain-text form, so it gets no embed.
fn reply_embed(cmd: &CommandDef, outcome: &BehaviorOutcome) -> Option<CreateEmbed> {
    outcome
        .embed
        .clone()
        .filter(|_| outcome.confirmation() == Confirmation::Needed)
        .filter(|_| !cmd.response.contains("{response}"))
        .map(crate::logging::discord_embed)
}

/// Message text sent above an embed: only a customized response.
fn embed_reply_content(cmd: &CommandDef, outcome: &BehaviorOutcome) -> Option<String> {
    if cmd.response.is_empty() {
        return None;
    }
    let text = render_outcome(cmd, outcome);
    (!text.is_empty()).then_some(text)
}

/// Discord refuses an embed reply without Embed Links (or Send Messages) with
/// 403/50013. The plain-text reply is then tried once instead.
fn embed_refused(error: &serenity::Error) -> bool {
    crate::discord::http_error_response(error) == Some((403, 50013))
}

/// Map emoji for a command reply: the built-in command sharing this behavior,
/// otherwise the custom-command emoji.
fn command_emoji(cmd: &CommandDef) -> Option<&'static str> {
    let kind = std::mem::discriminant(&cmd.behavior);
    crate::defaults::default_commands()
        .into_iter()
        .find(|d| std::mem::discriminant(&d.behavior) == kind)
        .and_then(|d| jmodguard::emoji::reply(&d.name))
        .or_else(|| jmodguard::emoji::title("plan_executed", &BTreeMap::new()))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Confirmation {
    Needed,
    EffectAlreadyVisible,
}

impl BehaviorOutcome {
    fn confirmation(&self) -> Confirmation {
        if self.suppress_response {
            Confirmation::EffectAlreadyVisible
        } else {
            Confirmation::Needed
        }
    }
}

/// Text to post in the invocation channel after a prefix command, or None
/// when there is nothing to post. A behavior whose visible effect already
/// landed in the invocation channel (`suppress_response`, e.g. `!say`
/// posting there) gets no confirmation reply — it would be redundant.
fn prefix_response_text(cmd: &CommandDef, outcome: &BehaviorOutcome) -> Option<String> {
    if outcome.confirmation() == Confirmation::EffectAlreadyVisible {
        return None;
    }
    let text = render_outcome(cmd, outcome);
    (!text.is_empty()).then_some(text)
}

/// How the slash dispatcher answers a successful interaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SlashAnswer {
    /// Public reply: edit the deferred answer, or send a public initial
    /// response when the defer failed.
    Public,
    /// Ephemeral initial response when the defer failed. An accepted defer
    /// retains the visibility set when it was sent.
    Ephemeral,
    /// The behavior's visible effect already landed in the invocation channel
    /// (e.g. same-channel `/say`): delete the deferred answer so no redundant
    /// confirmation appears; when the defer failed, answer ephemerally
    /// instead (an interaction must always be answered).
    Withdraw,
}

fn slash_answer(cmd: &CommandDef, outcome: &BehaviorOutcome) -> SlashAnswer {
    if outcome.confirmation() == Confirmation::EffectAlreadyVisible {
        SlashAnswer::Withdraw
    } else if cmd.behavior.is_system_admin_only()
        || (outcome.response.is_none() && outcome.embed.is_none() && cmd.response.is_empty())
    {
        SlashAnswer::Ephemeral
    } else {
        SlashAnswer::Public
    }
}

/// When delete is rejected, edit the deferred placeholder to this instead of
/// leaving the loading/"done" confirmation visible after same-channel say.
const WITHDRAW_DEFERRED_FALLBACK_CONTENT: &str = "\u{200b}";

/// Remove the public deferred interaction placeholder after a suppressed
/// confirmation. Prefer delete; on failure log and edit to minimal content.
/// `true` when the withdraw finished without cutoff.
async fn withdraw_deferred_slash_answer(
    activation: &crate::activation::Activation,
    http: &serenity::http::Http,
    token: &str,
    command_name: &str,
) -> RacedWrite {
    let delete = match crate::discord::race_discord_call(
        activation,
        http.delete_original_interaction_response(token),
    )
    .await
    {
        crate::discord::DiscordCall::Cancelled => return RacedWrite::Cutoff,
        crate::discord::DiscordCall::Finished(Ok(())) => return RacedWrite::Finished,
        crate::discord::DiscordCall::Finished(Err(error)) => {
            tracing::warn!(
                "failed to delete deferred slash answer for `{command_name}`: {error:#}; editing to minimal content"
            );
            RacedWrite::Finished
        }
    };
    raced_write_chain(
        delete,
        raced_slash_edit(
            activation,
            http,
            token,
            WITHDRAW_DEFERRED_FALLBACK_CONTENT,
            false,
        )
        .await,
    )
}

fn prefix_messages(
    cmd: &CommandDef,
    outcome: &BehaviorOutcome,
    source: Option<&str>,
) -> Option<(CreateMessage, Option<CreateMessage>)> {
    let suppress_mentions = suppress_untrusted_mentions(&cmd.behavior);
    let text = prefix_response_text(cmd, outcome).map(|text| {
        let text = match source {
            Some(source) => {
                let body_limit = DISCORD_MESSAGE_LIMIT - source.encode_utf16().count() - 1;
                let body = jmodguard::log_embeds::clip(&text, body_limit);
                format!("{source}\n{body}")
            }
            None => text,
        };
        text_message(text, suppress_mentions)
    });
    if let Some(embed) = reply_embed(cmd, outcome) {
        let mut message = CreateMessage::new()
            .embed(embed)
            .allowed_mentions(no_mentions());
        if let Some(content) = embed_reply_content(cmd, outcome) {
            message = message.content(content);
        }
        Some((message, text))
    } else {
        text.map(|message| (message, None))
    }
}

async fn raced_status_dm(
    http: &serenity::http::Http,
    status: &StatusAccess<'_>,
    message: CreateMessage,
    fallback: Option<CreateMessage>,
) -> RacedWrite {
    use crate::discord::{DISCORD_REST_TIMEOUT, DiscordCall, race_discord_call};

    let channel = match race_discord_call(
        &status.app.activation,
        tokio::time::timeout(DISCORD_REST_TIMEOUT, status.actor.create_dm_channel(http)),
    )
    .await
    {
        DiscordCall::Finished(Ok(Ok(channel)))
            if channel.recipient.id == status.actor
                && channel.kind == serenity::model::channel::ChannelType::Private =>
        {
            channel.id
        }
        DiscordCall::Cancelled => return RacedWrite::Cutoff,
        _ => {
            tracing::warn!("could not open the caller's status DM");
            return RacedWrite::Finished;
        }
    };
    let has_fallback = fallback.is_some();
    for (attempt, message) in Some(message).into_iter().chain(fallback).enumerate() {
        if !status.is_current().await {
            return RacedWrite::Finished;
        }
        match race_discord_call(
            &status.app.activation,
            tokio::time::timeout(DISCORD_REST_TIMEOUT, channel.send_message(http, message)),
        )
        .await
        {
            DiscordCall::Finished(Ok(Ok(_))) => return RacedWrite::Finished,
            DiscordCall::Cancelled => return RacedWrite::Cutoff,
            DiscordCall::Finished(Ok(Err(error)))
                if attempt == 0 && has_fallback && embed_refused(&error) => {}
            _ => {
                tracing::warn!("could not deliver the caller's status DM");
                return RacedWrite::Finished;
            }
        }
    }
    RacedWrite::Finished
}

#[derive(Clone, Copy)]
struct OutcomeContext<'a> {
    cmd: &'a CommandDef,
    guild_id: GuildId,
    channel_id: ChannelId,
    actor_id: serenity::model::id::UserId,
}

async fn send_outcome(
    app: &Arc<BotState>,
    http: &serenity::http::Http,
    cache: &serenity::cache::Cache,
    ctx: OutcomeContext<'_>,
    mut outcome: BehaviorOutcome,
    status: Option<&StatusAccess<'_>>,
) {
    let source = status.map(|status| format!("Server ID: `{}`", status.enrollment.guild_id));
    if let Some(source) = &source
        && let Some(embed) = &mut outcome.embed
    {
        embed.description = format!("{source}\n{}", embed.description);
    }
    let write = match prefix_messages(ctx.cmd, &outcome, source.as_deref()) {
        Some((message, fallback)) if ctx.cmd.behavior.is_system_admin_only() => {
            let Some(access) = status else { return };
            raced_status_dm(http, access, message, fallback).await
        }
        Some((message, fallback)) => {
            raced_channel_message(
                app,
                ctx.channel_id,
                http,
                ctx.guild_id.get(),
                message,
                fallback,
                None,
            )
            .await
        }
        None => RacedWrite::Finished,
    };
    if write == RacedWrite::Cutoff {
        return;
    }
    log_outcome(app, http, cache, ctx, outcome).await;
}

async fn log_outcome(
    app: &Arc<BotState>,
    http: &serenity::http::Http,
    cache: &serenity::cache::Cache,
    ctx: OutcomeContext<'_>,
    outcome: BehaviorOutcome,
) {
    let OutcomeContext {
        cmd,
        guild_id,
        channel_id: source_channel_id,
        actor_id,
    } = ctx;
    if cmd.log_event.is_empty() || outcome.emitted_log_events.contains(&cmd.log_event) {
        return;
    }
    let vars = command_log_vars_in_guild(
        &cmd.name,
        &cmd.log_event,
        &outcome.vars,
        cache,
        Some(guild_id),
        actor_id,
        source_channel_id,
    );
    logging::emit_to(app, http, guild_id, &cmd.log_event, vars).await;
}

/// Log identity is independent of reply identity: reply `{user}` remains the
/// caller, while a log's user is the resolved target (or caller without one).
#[cfg(test)]
fn command_log_vars(
    command: &str,
    event: &str,
    response_vars: &BTreeMap<String, String>,
    cache: &serenity::cache::Cache,
    actor_id: UserId,
    source_channel_id: ChannelId,
) -> BTreeMap<String, String> {
    command_log_vars_in_guild(
        command,
        event,
        response_vars,
        cache,
        None,
        actor_id,
        source_channel_id,
    )
}

fn cached_username(
    cache: &serenity::cache::Cache,
    guild_id: Option<GuildId>,
    user_id: UserId,
) -> Option<String> {
    guild_id
        .and_then(|gid| cache.guild(gid))
        .and_then(|guild| guild.members.get(&user_id).map(|m| m.user.name.clone()))
        .or_else(|| cache.user(user_id).map(|user| user.name.clone()))
}

fn command_log_vars_in_guild(
    command: &str,
    event: &str,
    response_vars: &BTreeMap<String, String>,
    cache: &serenity::cache::Cache,
    guild_id: Option<GuildId>,
    actor_id: UserId,
    source_channel_id: ChannelId,
) -> BTreeMap<String, String> {
    let mut vars = response_vars.clone();
    let actor_name =
        cached_username(cache, guild_id, actor_id).unwrap_or_else(|| actor_id.to_string());
    // Behaviors already know the moderator's display name, even on a cold cache.
    vars.entry("actor".into())
        .or_insert_with(|| format!("{actor_name} (<@{actor_id}>)"));
    vars.insert("actor_id".into(), actor_id.to_string());
    let target = vars
        .get("target_id")
        .and_then(|id| id.parse::<u64>().ok())
        .filter(|id| *id != 0);
    let (user_id, user_name) = match target {
        Some(id) => {
            let name = vars
                .get("target")
                .cloned()
                .or_else(|| cached_username(cache, guild_id, UserId::new(id)))
                .unwrap_or_else(|| id.to_string());
            (id, name)
        }
        None => (
            actor_id.get(),
            vars.get("user").cloned().unwrap_or(actor_name),
        ),
    };
    vars.extend(templates::user_vars(user_id, &user_name, &user_name));
    vars.insert("command".into(), command.to_string());
    vars.insert("source_channel_id".into(), source_channel_id.to_string());
    if event == "mod_action" {
        vars.entry("action".into())
            .or_insert_with(|| command.to_string());
        vars.entry("reason".into())
            .or_insert_with(|| "-".to_string());
    }
    vars
}

fn cooldown_check(
    app: &BotState,
    guild_id: GuildId,
    user: serenity::model::id::UserId,
    cmd: &CommandDef,
) -> bool {
    if cmd.cooldown_secs == 0 {
        return true;
    }
    let key = (guild_id.get(), user.get(), cmd.name.clone());
    let now = Instant::now();
    app.cooldowns
        .admit(key, now, Duration::from_secs(cmd.cooldown_secs))
        == crate::state::CommandAdmission::Allowed
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserNameMatch {
    Unique(serenity::model::id::UserId),
    NotFound,
    Ambiguous,
}

/// A mention or raw id token. Zero and values that do not fit in a snowflake
/// are `None`; this does not call [`UserId::new`].
fn user_id_from_token(trimmed: &str) -> Option<UserId> {
    if let Some(inner) = trimmed
        .strip_prefix("<@")
        .and_then(|token| token.strip_suffix('>'))
        .map(|token| token.trim_start_matches('!'))
    {
        return inner.parse().ok();
    }
    if !trimmed.is_empty() && trimmed.bytes().all(|byte| byte.is_ascii_digit()) {
        return trimmed.parse().ok();
    }
    None
}

fn member_matches_name_token(member: &serenity::model::guild::Member, lower: &str) -> bool {
    let matches = |name: &str| {
        if name.is_ascii() {
            name.eq_ignore_ascii_case(lower)
        } else {
            name.to_lowercase() == lower
        }
    };
    matches(&member.user.name)
        || member.nick.as_deref().is_some_and(matches)
        || member.user.global_name.as_deref().is_some_and(matches)
}

pub fn resolve_user_name_in_guild(
    guild: &serenity::model::guild::Guild,
    token: &str,
) -> UserNameMatch {
    let trimmed = token.trim();
    if let Some(id) = user_id_from_token(trimmed) {
        return UserNameMatch::Unique(id);
    }
    let lower = trimmed.to_lowercase();
    let mut matches = guild
        .members
        .values()
        .filter(|member| member_matches_name_token(member, &lower))
        .map(|member| member.user.id);
    match matches.next() {
        None => UserNameMatch::NotFound,
        Some(id) if matches.next().is_none() => UserNameMatch::Unique(id),
        Some(_) => UserNameMatch::Ambiguous,
    }
}

/// Resolves a user from a mention, raw ID, or cached member name/nick search.
pub fn resolve_user_name(ctx: &Context, guild_id: GuildId, token: &str) -> UserNameMatch {
    let trimmed = token.trim();
    if let Some(id) = user_id_from_token(trimmed) {
        return UserNameMatch::Unique(id);
    }
    let Some(guild) = ctx.cache.guild(guild_id) else {
        return UserNameMatch::NotFound;
    };
    resolve_user_name_in_guild(&guild, token)
}

/// Resolves a user from a mention (`<@123>` / `<@!123>`), raw ID, or member
/// name/nick search.
pub async fn resolve_user(
    ctx: &Context,
    guild_id: GuildId,
    token: &str,
) -> Option<serenity::model::id::UserId> {
    match resolve_user_name(ctx, guild_id, token) {
        UserNameMatch::Unique(id) => Some(id),
        UserNameMatch::NotFound | UserNameMatch::Ambiguous => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logging::CoreTemplate;
    use crate::logging::persistence_log_tests::CapturedLog;
    use crate::state::SlashResyncPlan;
    use serenity::model::channel::{
        ChannelType, GuildChannel, Message, PermissionOverwrite, PermissionOverwriteType,
    };
    use serenity::model::guild::{Guild, Member};
    use serenity::model::id::{ApplicationId, InteractionId};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    #[derive(Default)]
    struct ProxyState {
        status: AtomicUsize,
        calls: AtomicUsize,
        /// Guild and payload of each slash command registration.
        puts: parking_lot::Mutex<Vec<(u64, serde_json::Value)>>,
        /// Signals `received`, then holds the next reply until `resume`.
        hold_next: AtomicBool,
        received: tokio::sync::Notify,
        resume: tokio::sync::Notify,
    }

    /// Loopback Discord that counts each complete request and answers it with
    /// the current status. Only slash registrations may succeed.
    struct DiscordProxy {
        http: serenity::http::Http,
        state: Arc<ProxyState>,
        server: tokio::task::JoinHandle<()>,
    }

    impl DiscordProxy {
        async fn start(status: usize, code: u32) -> Self {
            use tokio::io::AsyncWriteExt as _;
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let http = serenity::http::HttpBuilder::new("fixture")
                .proxy(format!("http://{}", listener.local_addr().unwrap()))
                .application_id(ApplicationId::new(1))
                .ratelimiter_disabled(true)
                .build();
            let state = Arc::new(ProxyState::default());
            state.status.store(status, Ordering::SeqCst);
            let shared = Arc::clone(&state);
            let server = tokio::spawn(async move {
                loop {
                    let (mut stream, _) = listener.accept().await.unwrap();
                    let (headers, body) = read_request(&mut stream).await;
                    let put = headers.strip_prefix("PUT ");
                    if let Some(route) = put {
                        let path = route.split_whitespace().next().unwrap();
                        let mut segments = path.split('/').skip_while(|part| *part != "guilds");
                        let guild = segments.nth(1).unwrap().parse().unwrap();
                        let payload = serde_json::from_slice(&body).unwrap();
                        shared.puts.lock().push((guild, payload));
                    }
                    shared.calls.fetch_add(1, Ordering::SeqCst);
                    if shared.hold_next.swap(false, Ordering::SeqCst) {
                        shared.received.notify_one();
                        shared.resume.notified().await;
                    }
                    let status = shared.status.load(Ordering::SeqCst);
                    let body = if status == 200 {
                        assert!(put.is_some(), "unexpected request: {headers}");
                        "[]".to_owned()
                    } else {
                        format!(r#"{{"code":{code},"message":"fixture rejection"}}"#)
                    };
                    let response = format!(
                        "HTTP/1.1 {status} Fixture\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    stream.write_all(response.as_bytes()).await.unwrap();
                }
            });
            Self {
                http,
                state,
                server,
            }
        }

        fn calls(&self) -> usize {
            self.state.calls.load(Ordering::SeqCst)
        }

        fn set_status(&self, status: usize) {
            self.state.status.store(status, Ordering::SeqCst);
        }

        fn clear_puts(&self) {
            self.state.puts.lock().clear();
        }

        fn put_guilds(&self) -> Vec<u64> {
            let puts = self.state.puts.lock();
            puts.iter().map(|(guild, _)| *guild).collect()
        }

        /// Fails if the server already stopped on an unexpected request.
        async fn stop(self) {
            self.server.abort();
            assert!(self.server.await.unwrap_err().is_cancelled());
        }
    }

    async fn read_request(stream: &mut tokio::net::TcpStream) -> (String, Vec<u8>) {
        use tokio::io::AsyncReadExt as _;
        let mut request = Vec::new();
        loop {
            let mut buf = [0; 4096];
            let n = stream.read(&mut buf).await.unwrap();
            assert!(n > 0, "the client closed an unfinished request");
            request.extend_from_slice(&buf[..n]);
            let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") else {
                continue;
            };
            let headers = String::from_utf8_lossy(&request[..end]).into_owned();
            let length = headers
                .lines()
                .filter_map(|line| line.split_once(':'))
                .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                .map_or(0, |(_, value)| value.trim().parse().unwrap());
            if request.len() >= end + 4 + length {
                return (headers, request[end + 4..end + 4 + length].to_vec());
            }
        }
    }

    struct CommandTestDirectory(std::path::PathBuf);

    impl Drop for CommandTestDirectory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    pub(super) struct CommandTestFixture {
        // Fields drop in order, so the database closes before its directory is removed.
        pub(super) app: Arc<BotState>,
        _directory: CommandTestDirectory,
    }

    impl CommandTestFixture {
        pub(super) fn new() -> Self {
            Self::open(None)
        }

        fn open(core: Option<&CoreTemplate>) -> Self {
            let path =
                std::env::temp_dir().join(format!("cmd_test_{:032x}", rand::random::<u128>()));
            std::fs::create_dir(&path).unwrap();
            let directory = CommandTestDirectory(path);
            let path = directory.0.join("core.db");
            if let Some(core) = core {
                core.copy_to(&path);
            }
            let db = db::Db::open(&path, 2).unwrap();
            let app = BotState::new(Default::default(), db).unwrap();
            Self {
                app,
                _directory: directory,
            }
        }
    }

    /// A fresh app that may write, and a Discord that refuses every request.
    async fn rejecting_fixture() -> (DiscordProxy, CommandTestFixture) {
        let fixture = CommandTestFixture::new();
        fixture.app.activation.mark_lock_held(true);
        (DiscordProxy::start(403, 50013).await, fixture)
    }

    fn guild_config(loaded_at: Instant) -> CachedGuildConfig {
        CachedGuildConfig {
            version: 1,
            durable_version: 1,
            loaded_at,
            settings: Default::default(),
            rules: Default::default(),
            commands: Default::default(),
            templates: Default::default(),
            log_channels: Default::default(),
            log_filters: Default::default(),
            known_bad_hashes: None,
            known_spam: Default::default(),
            regexes: Default::default(),
            custom_words: Default::default(),
            custom_patterns: Default::default(),
        }
    }

    fn shipped_command(name: &str) -> CommandDef {
        crate::defaults::default_commands()
            .into_iter()
            .find(|cmd| cmd.name == name)
            .unwrap_or_else(|| panic!("{name} is a shipped command"))
    }

    fn say_cmd(response: &str) -> CommandDef {
        CommandDef {
            permission: "mod".into(),
            response: response.into(),
            ..crate::defaults::custom_command_fixture("say")
        }
    }

    fn vars<const N: usize>(pairs: [(&str, &str); N]) -> BTreeMap<String, String> {
        pairs.map(|(key, value)| (key.into(), value.into())).into()
    }

    fn outcome(response: Option<&str>, suppress_response: bool) -> BehaviorOutcome {
        BehaviorOutcome {
            response: response.map(str::to_string),
            vars: BTreeMap::new(),
            emitted_log_events: Vec::new(),
            suppress_response,
            embed: None,
        }
    }

    fn outcome_with_vars(
        response: Option<&str>,
        vars: BTreeMap<String, String>,
    ) -> BehaviorOutcome {
        BehaviorOutcome {
            vars,
            ..outcome(response, false)
        }
    }

    fn role(id: u64, permissions: Permissions) -> Role {
        let mut role = Role::default();
        role.id = RoleId::new(id);
        role.name = "r".into();
        role.permissions = permissions;
        role
    }

    /// Lists the guild's own ID in `roles` when its default role is cached.
    fn guild(id: u64, owner: u64, roles: &[(u64, Permissions)]) -> Guild {
        let mut guild = Guild::default();
        guild.id = GuildId::new(id);
        guild.name = "g".into();
        guild.owner_id = UserId::new(owner);
        for &(id, permissions) in roles {
            guild.roles.insert(RoleId::new(id), role(id, permissions));
        }
        guild
    }

    fn channel(
        guild: &Guild,
        id: u64,
        kind: ChannelType,
        overwrites: Vec<PermissionOverwrite>,
    ) -> GuildChannel {
        let mut channel = GuildChannel::default();
        channel.id = ChannelId::new(id);
        channel.guild_id = guild.id;
        channel.name = "c".into();
        channel.kind = kind;
        channel.permission_overwrites = overwrites;
        channel
    }

    fn for_role(role: u64) -> PermissionOverwriteType {
        PermissionOverwriteType::Role(RoleId::new(role))
    }

    fn for_member(user: u64) -> PermissionOverwriteType {
        PermissionOverwriteType::Member(UserId::new(user))
    }

    fn allow(kind: PermissionOverwriteType, allow: Permissions) -> PermissionOverwrite {
        PermissionOverwrite {
            allow,
            deny: Permissions::empty(),
            kind,
        }
    }

    fn deny(kind: PermissionOverwriteType, deny: Permissions) -> PermissionOverwrite {
        PermissionOverwrite {
            allow: Permissions::empty(),
            deny,
            kind,
        }
    }

    fn member(user_id: u64, role_ids: &[u64]) -> Member {
        let mut member = Member::default();
        member.user.id = UserId::new(user_id);
        member.roles = role_ids.iter().copied().map(RoleId::new).collect();
        member
    }

    async fn sync_slash(
        app: &Arc<BotState>,
        proxy: &DiscordProxy,
        guild: u64,
        version: u64,
    ) -> bool {
        sync_slash_commands_versioned_http(app, &proxy.http, GuildId::new(guild), version).await
    }

    async fn pending_slash(app: &BotState) -> Option<u64> {
        app.pending_slash_registry_version().await.unwrap()
    }

    fn planned_guilds(app: &BotState, version: u64, cached: &[u64]) -> Vec<u64> {
        match app.plan_slash_resync(version, cached) {
            SlashResyncPlan::Sync { guilds, .. } => guilds,
            SlashResyncPlan::Defer => panic!("{version} must reconcile some of {cached:?}"),
        }
    }

    async fn save_command(app: &BotState, guild: i64, command: &CommandDef) {
        db::upsert_command(&app.db, guild, &command.name, command)
            .await
            .unwrap();
    }

    /// Stores a global command without the version change of a normal save.
    async fn seed_global_command(app: &BotState, command: &CommandDef) {
        use crate::db::SqlExecutor;
        let name = command.name.clone();
        let data = serde_json::to_string(command).unwrap();
        app.db
            .with_conn(move |conn| {
                conn.execute_bounded(
                    "INSERT INTO commands(guild_id,name,data) VALUES (0, ?1, ?2)",
                    crate::db::params![name, data],
                    64 * 1024 * 1024,
                )?;
                Ok(())
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn slash_http_saves_registration_and_failure_retries() {
        let proxy = DiscordProxy::start(200, 0).await;
        let fixture = CommandTestFixture::new();
        let app = &fixture.app;
        app.activation.mark_lock_held(true);
        let sync = |guild, version| sync_slash(app, &proxy, guild, version);
        let target = app.acknowledged_slash_registry_version();
        assert!(sync(10, target).await);
        assert_eq!(proxy.calls(), 1);
        let mut command = crate::defaults::custom_command_fixture("slashfixture");
        seed_global_command(app, &command).await;
        let before = db::get_primary_versions(&app.db).await.unwrap();
        save_command(app, 0, &command).await;
        assert_eq!(db::get_primary_versions(&app.db).await.unwrap(), before);
        assert_eq!(pending_slash(app).await, None);
        assert_eq!(proxy.calls(), 1, "no poll-triggered PUT");

        // Establish another guild before a guild-local edit.
        assert!(sync(20, target).await);
        assert_eq!(proxy.calls(), 2);
        command.description.push_str(" changed");
        save_command(app, 10, &command).await;
        let changed = pending_slash(app).await.unwrap();
        assert_eq!(changed, target + 1);
        assert_eq!(planned_guilds(app, changed, &[10, 20]), [10, 20]);
        proxy.clear_puts();
        assert!(sync(10, changed).await);
        assert!(sync(20, changed).await);
        assert_eq!(
            proxy.put_guilds(),
            [10],
            "only the edited guild should receive a PUT"
        );
        assert_eq!(proxy.calls(), 3);
        assert!(app.finish_slash_resync(changed, Default::default()));
        save_command(app, 10, &command).await;
        assert_eq!(pending_slash(app).await, None);
        assert_eq!(proxy.calls(), 3, "unchanged guild save");

        // Join and startup dispatch do not depend on a pending version.
        db::enroll_guild(&app.db, 30, 100).await.unwrap();
        assert!(sync(30, changed).await);
        assert_eq!(proxy.calls(), 4);
        let restarted = BotState::new(Default::default(), app.db.clone()).unwrap();
        restarted.activation.mark_lock_held(true);
        assert_eq!(pending_slash(&restarted).await, None);
        assert!(sync_slash(&restarted, &proxy, 10, changed).await);
        assert_eq!(proxy.calls(), 5);

        // A new global command changes every guild's effective payload.
        let mut global = command.clone();
        global.name = "shared".into();
        global.aliases.clear();
        save_command(app, 0, &global).await;
        let changed = pending_slash(app).await.unwrap();
        proxy.clear_puts();
        for guild in [10, 20, 30] {
            assert!(sync(guild, changed).await, "guild {guild}");
        }
        assert_eq!(proxy.put_guilds(), [10, 20, 30]);
        {
            // Guild 10 keeps its local edit; the others share one payload.
            let registrations = app.slash_registrations.lock().await;
            assert!(registrations.shares_payload(20, 30));
            assert!(!registrations.shares_payload(10, 20));
            assert_eq!(registrations.distinct_payloads(), 2);
        }
        app.commit_slash_registry_version(changed);

        // A second save during a PUT must survive completion of the old pass.
        command.description = "first concurrent edit".into();
        save_command(app, 10, &command).await;
        let first = pending_slash(app).await.unwrap();
        app.plan_slash_resync(first, &[10, 20, 30]);
        proxy.state.hold_next.store(true, Ordering::SeqCst);
        let (synced, second) = tokio::join!(sync(10, first), async {
            proxy.state.received.notified().await;
            command.description = "second concurrent edit".into();
            save_command(app, 10, &command).await;
            let second = pending_slash(app).await.unwrap();
            proxy.state.resume.notify_one();
            second
        });
        assert!(synced);
        assert!(!app.finish_slash_resync(first, Default::default()));
        proxy.clear_puts();
        let (a, b) = tokio::join!(sync(10, second), sync(10, second));
        assert!(a && b);
        assert!(sync(20, second).await);
        assert!(sync(30, second).await);
        assert!(!sync(10, first).await);
        assert_eq!(
            proxy.put_guilds(),
            [10],
            "concurrent syncs must not duplicate PUTs"
        );
        {
            let sent = proxy.state.puts.lock();
            let commands = sent[0].1.as_array().unwrap();
            let edited = commands.iter().find(|cmd| cmd["name"] == "slashfixture");
            assert_eq!(edited.unwrap()["description"], "second concurrent edit");
        }
        app.commit_slash_registry_version(second);

        // A transient failure must retry without another configuration write.
        command.description = "retry this edit".into();
        save_command(app, 10, &command).await;
        let changed = pending_slash(app).await.unwrap();
        app.plan_slash_resync(changed, &[10, 20, 30]);
        proxy.set_status(503);
        assert!(!sync(10, changed).await);
        assert!(!app.finish_slash_resync(changed, [10].into()));
        proxy.set_status(200);
        proxy.clear_puts();
        assert!(!sync(10, changed).await);
        assert!(
            proxy.put_guilds().is_empty(),
            "backoff must suppress the PUT"
        );
        assert_eq!(pending_slash(app).await, Some(changed));
        assert_eq!(planned_guilds(app, changed, &[10, 20, 30]), [10]);
        assert!(app.slash_sync_due(
            10,
            changed,
            &app.slash_registry_revision(),
            app.slash_retry_deadline_for_test(10),
        ));
        // The first retry waits 30 seconds plus up to 7 seconds of jitter.
        app.elapse_slash_retry_backoff_for_test(10, Duration::from_secs(38));
        assert!(
            sync(10, changed).await,
            "HTTP sync must retry after the backoff elapses",
        );
        assert!(app.finish_slash_resync(changed, Default::default()));
        assert_eq!(proxy.put_guilds(), [10]);

        // A failed PUT may have applied remotely. Reverting to the
        // last successful payload must still send the restored value.
        let restored = command.clone();
        command.description = "uncertain edit".into();
        save_command(app, 10, &command).await;
        let uncertain = pending_slash(app).await.unwrap();
        proxy.set_status(503);
        assert!(!sync(10, uncertain).await);
        save_command(app, 10, &restored).await;
        let changed = pending_slash(app).await.unwrap();
        proxy.set_status(200);
        proxy.clear_puts();
        assert!(sync(10, changed).await);
        assert_eq!(proxy.put_guilds(), [10], "restore requires a PUT");
        app.commit_slash_registry_version(changed);

        // A confirmed leave forgets success and pending failures; rejoin PUTs again.
        app.retry_slash_registry_version();
        app.plan_slash_resync(changed, &[10, 20, 30]);
        assert!(!app.finish_slash_resync(changed, [10].into()));
        assert_eq!(app.slash_registrations.lock().await.distinct_payloads(), 2);
        app.forget_slash_guild(10).await;
        {
            let registrations = app.slash_registrations.lock().await;
            assert!(!registrations.contains(10));
            assert_eq!(registrations.distinct_payloads(), 1, "unused payload freed");
            assert!(registrations.shares_payload(20, 30));
        }
        proxy.clear_puts();
        // An older poll can still hold the departed guild's ID.
        let cached_http = (&Arc::new(serenity::cache::Cache::default()), &proxy.http);
        assert!(
            !sync_slash_commands_versioned_http(app, cached_http, GuildId::new(10), changed).await
        );
        assert!(proxy.put_guilds().is_empty());
        assert!(!app.slash_registrations.lock().await.contains(10));
        assert!(!app.finish_slash_resync(changed, [10].into()));
        assert_eq!(
            planned_guilds(app, changed, &[20, 30]),
            [20, 30],
            "left guild must not block the remaining guilds"
        );
        assert!(sync(20, changed).await);
        assert!(sync(30, changed).await);
        assert!(app.finish_slash_resync(changed, Default::default()));
        assert!(proxy.put_guilds().is_empty());
        assert!(sync(10, changed).await);
        assert_eq!(proxy.put_guilds(), [10]);
        proxy.stop().await;
    }

    #[tokio::test]
    async fn slash_http_failures_stop_or_back_off_by_status() {
        let core = CoreTemplate::new();
        for (status, code) in [
            (403, 50013),
            (404, 10004),
            (400, 50035),
            (400, 50001),
            (503, 0),
            (401, 0),
        ] {
            let row = format!("HTTP {status} code {code}");
            let proxy = DiscordProxy::start(status, code).await;
            let fixture = CommandTestFixture::open(Some(&core));
            let app = &fixture.app;
            app.activation.mark_lock_held(true);
            let target = app.acknowledged_slash_registry_version();
            let due_at = |at| app.slash_sync_due(10, target, &app.slash_registry_revision(), at);
            assert!(!sync_slash(app, &proxy, 10, target).await, "{row}");
            assert_eq!(proxy.calls(), 1, "{row}");
            let poll_interval = Duration::from_secs(5);
            if status == 503 {
                app.elapse_slash_retry_backoff_for_test(10, poll_interval);
            }
            assert!(!due_at(app.start + poll_interval), "{row}");
            assert!(!sync_slash(app, &proxy, 10, target).await, "{row}");
            assert_eq!(proxy.calls(), 1, "{row}: next poll must not send REST");
            match status {
                401 => {
                    app.reset_slash_guild_retry(10);
                    assert_eq!(pending_slash(app).await, None);
                    assert!(!sync_slash(app, &proxy, 20, target).await);
                    assert!(!app.slash_sync_due(10, target + 1, "changed", app.start));
                    assert_eq!(proxy.calls(), 1);
                    let identify = tokio::time::timeout(
                        Duration::from_secs(2),
                        crate::gateway_budget::wait_for_gateway_identify(&proxy.http, &app.db),
                    );
                    assert!(identify.await.unwrap().is_err());
                    assert_eq!(
                        proxy.calls(),
                        2,
                        "gateway 401 must be surfaced without retrying"
                    );
                }
                503 => {
                    app.retry_slash_registry_version();
                    app.plan_slash_resync(target, &[10, 20]);
                    assert!(!app.finish_slash_resync(target, [10].into()));
                    let command = crate::defaults::custom_command_fixture("slashfixture");
                    seed_global_command(app, &command).await;
                    save_command(app, 0, &command).await;
                    assert_eq!(pending_slash(app).await, Some(target));
                    assert_eq!(
                        app.plan_slash_resync(target, &[10, 20]),
                        SlashResyncPlan::Sync {
                            guilds: vec![10],
                            invalidate: false,
                        }
                    );
                    // Five seconds have already elapsed on the saved retry.
                    assert!(due_at(
                        app.start + Duration::from_secs(3601) - poll_interval
                    ));
                }
                _ => {
                    assert!(!due_at(app.start + Duration::from_secs(7200)), "{row}");
                    assert!(
                        app.slash_sync_due(10, target + 1, "changed", app.start),
                        "{row}"
                    );
                    app.reset_slash_guild_retry(10);
                    assert!(due_at(app.start), "{row}");
                }
            }
            if matches!(status, 401 | 403 | 503) {
                let mut repair =
                    crate::enrollment_repair::EnrollmentRepair::new(Default::default(), app.start)
                        .unwrap();
                let source = crate::enrollment_repair::DiscordMembership {
                    http: &proxy.http,
                    bot_user_id: UserId::new(1),
                };
                let first = repair.step(&app.db, &app.tenant, &source).await;
                assert!(first.is_err(), "{row}");
                if status == 401 {
                    crate::enrollment_repair::tests::assert_auth_stopped_after_deadline(
                        &mut repair,
                    );
                }
                let next = repair.step(&app.db, &app.tenant, &source).await;
                assert!(next.unwrap().is_none(), "{row}");
                assert_eq!(
                    proxy.calls(),
                    if status == 401 { 3 } else { 2 },
                    "{row}: enrollment errors must not repeat on the next poll"
                );
            }
            proxy.stop().await;
        }
    }

    #[test]
    fn command_mod_action_log_vars_preserve_response_and_custom_keys() {
        let response = vars([
            ("user", "Moderator"),
            ("actor", "Moderator (<@7>)"),
            ("actor_id", "7"),
            ("target", "Target"),
            ("target_id", "91"),
            ("reason", "custom reason"),
            ("custom_key", "custom value"),
        ]);
        let cache = serenity::cache::Cache::default();
        let log_vars = |response| {
            let (actor, channel) = (UserId::new(7), ChannelId::new(1));
            command_log_vars("custom", "mod_action", response, &cache, actor, channel)
        };
        let logged = log_vars(&response);
        assert_eq!(logged["user"], "Target");
        assert_eq!(logged["mention"], "<@91>");
        assert_eq!(logged["user_id"], "91");
        for key in [
            "actor",
            "actor_id",
            "target",
            "target_id",
            "reason",
            "custom_key",
        ] {
            assert_eq!(logged[key], response[key]);
        }
        assert_eq!(response["user"], "Moderator");
        assert!(!response.contains_key("mention"));
        assert!(!response.contains_key("user_id"));
        let custom = "{user} {mention} {user_id} {actor} {actor_id} {custom_key}";
        assert_eq!(
            templates::render(custom, &logged),
            "Target <@91> 91 Moderator (<@7>) 7 custom value"
        );
        let mut id_only = response.clone();
        id_only.remove("target");
        let fallback = log_vars(&id_only);
        assert_eq!(fallback["user"], "91");
        assert_eq!(fallback["mention"], "<@91>");
        assert_eq!(fallback["user_id"], "91");
    }

    #[test]
    fn unrelated_commands_keep_literal_dm_tokens_in_args() {
        let say = shipped_command("say");
        let mut args = Args::new("use --dm");
        let dm = if mod_reason_dm::command_supports_reason_dm(&say.behavior) {
            args.strip_dm_flag()
        } else {
            false
        };
        assert!(!dm);
        assert_eq!(args.rest(), "use --dm");
    }

    /// Manual measurement of successful-registration state for 1,000 guilds on
    /// the default commands, ten with a local override. Builds and compares the
    /// real payloads; no Discord request is made. Run with `--ignored --nocapture`.
    #[test]
    #[ignore = "manual slash registration retention measurement"]
    fn measure_slash_registration_retention() {
        const GUILDS: u64 = 1_000;
        let defaults: std::collections::HashMap<String, CommandDef> =
            crate::defaults::default_commands()
                .into_iter()
                .map(|cmd| (cmd.name.clone(), cmd))
                .collect();
        let registry = |guild: u64| {
            let mut registry = defaults.clone();
            if guild.is_multiple_of(100) {
                let mut cmd = crate::defaults::custom_command_fixture("local");
                cmd.description = format!("guild {guild} override");
                registry.insert(cmd.name.clone(), cmd);
            }
            registry
        };
        let registries: Vec<_> = (1..=GUILDS).map(registry).collect();
        let mut registrations = crate::state::SlashRegistrations::default();
        for (guild, registry) in (1..=GUILDS).zip(&registries) {
            let payload = serde_json::to_string(&slash_commands(registry)).unwrap();
            assert!(!registrations.matches(guild, &payload));
            registrations.remove(guild);
            registrations.insert(guild, payload);
        }
        let mut unshared = 0;
        for (guild, registry) in (1..=GUILDS).zip(&registries) {
            let payload = serde_json::to_string(&slash_commands(registry)).unwrap();
            assert!(registrations.matches(guild, &payload));
            unshared += payload.len();
        }
        assert_eq!(registrations.distinct_payloads(), 11);
        println!(
            "guilds={GUILDS} distinct_payloads={} retained_payload_bytes={} unshared_payload_bytes={unshared}",
            registrations.distinct_payloads(),
            registrations.payload_bytes(),
        );
    }

    #[test]
    fn slash_dm_option_sets_flag_without_polluting_reason_args() {
        for (command, user, dm) in [
            ("kick", "42", true),
            ("ban", "7", false),
            ("ban", "7", true),
        ] {
            let options = [("user".into(), user.into()), ("dm".into(), dm.to_string())];
            assert_eq!(
                options_to_args_with_dm(&shipped_command(command), &options),
                (vec![user.to_owned()], dm),
                "{command} with dm={dm}"
            );
        }
    }

    #[test]
    fn response_templates_expand_only_their_own_tokens() {
        let kick = shipped_command("kick");
        let custom_kick = CommandDef {
            response: "Custom kick {target}".into(),
            ..kick.clone()
        };
        let kicked = vars([("target", "Member"), ("reason", "spam")]);
        let mut kicked_with_dm = kicked.clone();
        kicked_with_dm.insert("mod_reason_dm_clause".into(), " | Reason DM sent.".into());
        for (label, command, response, vars, expected) in [
            (
                "a custom command gets neither the DM clause nor foreign variables",
                &say_cmd("See {target} for details"),
                None,
                vars([
                    ("target", "Member"),
                    ("mod_reason_dm_clause", " | Reason DM sent."),
                ]),
                "See Member for details",
            ),
            (
                "the shipped reply gets the DM clause",
                &kick,
                None,
                kicked_with_dm.clone(),
                "👢 Kicked Member | spam | Reason DM sent.",
            ),
            (
                "a customized shipped command does not",
                &custom_kick,
                None,
                kicked_with_dm,
                "Custom kick Member",
            ),
            (
                "the shipped reply without a DM has no clause",
                &kick,
                None,
                kicked,
                "👢 Kicked Member | spam",
            ),
            (
                "a substituted value keeps its own tokens",
                &kick,
                Some("unused {user}"),
                vars([
                    ("target", "Member"),
                    ("reason", "spam {user}"),
                    ("user", "Moderator"),
                    ("response", "should not replace the template"),
                ]),
                "👢 Kicked Member | spam {user}",
            ),
            (
                "the response slot does not expand dynamic text",
                &say_cmd("{response}"),
                Some("hello {user}"),
                vars([("user", "Moderator")]),
                "hello {user}",
            ),
        ] {
            let outcome = outcome_with_vars(response, vars);
            assert_eq!(render_outcome(command, &outcome), expected, "{label}");
            assert_eq!(
                prefix_response_text(command, &outcome).as_deref(),
                Some(expected),
                "{label}"
            );
        }
    }

    #[test]
    fn near_limit_kick_confirmation_stays_deliverable_with_dm_clause() {
        let clause =
            mod_reason_dm::render_mod_reason_dm_clause(mod_reason_dm::ModReasonDmOutcome::Sent);
        let body = "x".repeat(2000usize.saturating_sub(clause.chars().count()));
        let custom = CommandDef {
            response: format!("{body}{{mod_reason_dm_clause}}"),
            ..shipped_command("kick")
        };
        let vars = vars([
            ("target", "Member"),
            ("reason", "spam"),
            ("mod_reason_dm_clause", &clause),
        ]);
        let rendered = render_outcome(&custom, &outcome_with_vars(None, vars));
        assert!(
            rendered.chars().count() <= 2000,
            "DM status made a valid custom confirmation undeliverable: {} characters",
            rendered.chars().count()
        );
        assert!(rendered.contains(jmodguard::defaults::MOD_REASON_DM_STATUS_SENT));
    }

    #[test]
    fn voice_not_cached_and_not_in_channel_replies_reach_operators() {
        let command = shipped_command("voice");
        let vars = vars([("target", "Alice"), ("target_id", "42")]);
        for (template, expected) in [
            (
                voice_lookup::GUILD_NOT_CACHED_TEMPLATE,
                "**Alice** voice state is not cached.",
            ),
            (
                voice_lookup::NOT_IN_CHANNEL_TEMPLATE,
                "**Alice** is not in a voice channel.",
            ),
            (
                voice_lookup::CHANNEL_UNAVAILABLE_TEMPLATE,
                "**Alice** is in a voice channel that cannot be reported.",
            ),
        ] {
            let text = templates::render(template, &vars);
            let outcome = outcome_with_vars(Some(&text), vars.clone());
            assert_eq!(render_outcome(&command, &outcome), expected);
            assert_eq!(
                prefix_response_text(&command, &outcome).as_deref(),
                Some(expected)
            );
        }
    }

    #[test]
    fn commands_without_a_response_template_keep_literal_output() {
        let literal = "kept `{user}` {actor} {actor_id} {guild} {channel} {source_channel_id} {target} {reason} {mod_reason_dm_clause} {response}";
        let outcome = outcome_with_vars(
            Some(literal),
            vars([
                ("user", "Moderator"),
                ("actor", "Mod (<@1>)"),
                ("actor_id", "1"),
                ("guild", "Server"),
                ("channel", "<#2>"),
                ("source_channel_id", "2"),
                ("target", "Member"),
                ("reason", "spam"),
                ("mod_reason_dm_clause", " | Reason DM sent."),
                ("response", "should-not-replace"),
            ]),
        );
        let mut commands = crate::defaults::default_commands();
        commands.retain(|command| command.response.is_empty());
        for name in ["warns", "banlist", "testregex", "voice"] {
            assert!(
                commands.iter().any(|command| command.name == name),
                "{name} publishes behavior text, not a response template"
            );
        }
        for command in commands {
            let name = &command.name;
            assert_eq!(render_outcome(&command, &outcome), literal, "{name}");
            assert_eq!(
                prefix_response_text(&command, &outcome).as_deref(),
                Some(literal),
                "{name}"
            );
        }
    }

    /// Every built-in reply gets exactly its map emoji once, in front of the
    /// unchanged plain reply; custom replies stay byte-for-byte or opt in with `{emoji}`.
    #[test]
    fn shipped_replies_get_one_map_emoji_and_custom_replies_opt_in() {
        let vars = vars([
            ("target", "Member {emoji}"),
            ("reason", "spam 🔨"),
            ("minutes", "5"),
            ("duration", "5m"),
            ("seconds", "5"),
            ("count", "3"),
            ("name", "Bot"),
            ("prefix", "?"),
        ]);
        let outcome = outcome_with_vars(None, vars.clone());
        let mut covered = 0;
        for cmd in crate::defaults::default_commands() {
            if cmd.response.is_empty() {
                continue;
            }
            let emoji = jmodguard::emoji::reply(&cmd.name).unwrap();
            let text = render_outcome(&cmd, &outcome);
            let plain = text.strip_prefix(&format!("{emoji} ")).expect(&text);
            assert!(
                !jmodguard::emoji::all().any(|e| plain.starts_with(e)),
                "{}: one emoji: {text}",
                cmd.name
            );
            // Values are untouched: the reason's own emoji and literal `{emoji}` stay as typed.
            let mut custom = cmd.clone();
            custom.response = format!("Custom {}", cmd.response);
            assert_eq!(
                render_outcome(&custom, &outcome),
                templates::render(&custom.response, &vars),
                "custom replies render exactly as before"
            );
            custom.response = "{emoji} done {target}".into();
            assert_eq!(
                render_outcome(&custom, &outcome),
                format!("{emoji} done Member {{emoji}}")
            );
            assert_eq!(render_outcome(&cmd, &outcome), text, "re-render is stable");
            covered += 1;
        }
        assert!(covered >= 10);
        assert_eq!(
            render_outcome(&say_cmd("{emoji} said"), &outcome),
            "⌨️ said",
            "custom behaviors use the custom-command emoji"
        );
    }

    #[test]
    fn compact_duration_responses_preserve_stored_and_custom_templates() {
        for (name, stored, seconds, compact, legacy) in [
            (
                "timeout",
                "Timed out {target} for {minutes} minutes | {reason}",
                5400,
                "Timed out Member for 1h 30m | test",
                "Timed out Member for 90 minutes | test",
            ),
            (
                "slowmode",
                "Slowmode set to {seconds}s",
                90,
                "Slowmode set to 1m 30s",
                "Slowmode set to 90s",
            ),
        ] {
            // Formatting follows behavior, even if the command is renamed or
            // its permissions change; those settings remain untouched.
            let mut command = CommandDef {
                name: "renamed".into(),
                permission: "owner".into(),
                response: stored.into(),
                ..shipped_command(name)
            };
            let mut old_vars = vars([
                ("target", "Member"),
                ("reason", "test"),
                ("minutes", "90"),
                ("seconds", "90"),
            ]);
            assert_eq!(templates::render(stored, &old_vars), legacy);
            let duration = templates::format_duration(seconds);
            old_vars.insert("duration".into(), duration.clone());
            let result = outcome_with_vars(None, old_vars);
            assert_eq!(
                prefix_response_text(&command, &result).as_deref(),
                Some(compact)
            );
            // Slash replies call the same renderer directly.
            assert_eq!(render_outcome(&command, &result), compact);
            assert_eq!(command.response, stored);
            assert_eq!(command.permission, "owner");

            command.response = "Custom {minutes}m / {seconds}s / {duration}".into();
            assert_eq!(
                render_outcome(&command, &result),
                format!("Custom 90m / 90s / {duration}")
            );
            command.response = stored.into();
            command.behavior = Behavior::Say;
            assert_eq!(render_outcome(&command, &result), legacy);
        }
    }

    #[test]
    fn say_confirmation_is_withdrawn_only_when_its_effect_is_visible() {
        use SlashAnswer::{Ephemeral, Public, Withdraw};
        const DONE: &str = "✅ Done.";
        for (template, reply, suppress, prefix, slash) in [
            // Same-channel say, with the default reply or a custom template.
            ("", None, true, None, Withdraw),
            (DONE, None, true, None, Withdraw),
            // Cross-channel say confirms. The bare default stays ephemeral.
            ("", None, false, Some("done"), Ephemeral),
            (DONE, None, false, Some(DONE), Public),
            // An inline behavior reply stays public.
            ("", Some("hi"), false, Some("hi"), Public),
        ] {
            let row = format!("template {template:?}, reply {reply:?}, suppress {suppress}");
            let (command, outcome) = (say_cmd(template), outcome(reply, suppress));
            assert_eq!(
                prefix_response_text(&command, &outcome).as_deref(),
                prefix,
                "{row}"
            );
            assert_eq!(slash_answer(&command, &outcome), slash, "{row}");
        }
        assert_eq!(
            prefix_response_text(&say_cmd(""), &outcome(Some(""), false)),
            None,
            "an empty rendered response sends nothing"
        );
    }

    #[test]
    fn mention_everyone_uses_channel_overwrites_not_application_ownership() {
        use MentionPermission::{Allowed, Denied, Unknown};
        type Caller = (u64, &'static [u64]);
        const GUILD: u64 = 100;
        const ROLE: u64 = 50;
        const CHANNEL: u64 = 7;
        const THREAD: u64 = 70;
        const ORPHAN_THREAD: u64 = 71;
        const UNCACHED: u64 = 404;
        const OWNER: Caller = (1, &[]);
        const APP_OWNER: Caller = (9, &[]);
        const MEMBER: Caller = (2, &[ROLE]);
        const ROLELESS: Caller = (2, &[]);
        const NONE: Permissions = Permissions::empty();
        const MENTION: Permissions = Permissions::MENTION_EVERYONE;

        let cached = |roles: &[(u64, Permissions)], overwrites| {
            let mut guild = guild(GUILD, OWNER.0, roles);
            let text = channel(&guild, CHANNEL, ChannelType::Text, overwrites);
            guild.channels.insert(text.id, text);
            for (id, parent) in [(THREAD, CHANNEL), (ORPHAN_THREAD, UNCACHED)] {
                let mut thread = channel(&guild, id, ChannelType::PublicThread, vec![]);
                thread.parent_id = Some(ChannelId::new(parent));
                guild.threads.push(thread);
            }
            guild
        };
        let check = |label, guild: &Guild, target, (user, roles): Caller, expected| {
            let roles = member(user, roles).roles;
            let (target, user) = (ChannelId::new(target), UserId::new(user));
            assert_eq!(
                mention_permission_in(guild, target, user, &roles),
                expected,
                "{label}"
            );
            assert_eq!(
                can_mention_everyone_in(guild, target, user, &roles),
                expected == Allowed,
                "{label}"
            );
        };

        let roles = [(GUILD, NONE), (ROLE, NONE)];
        let guild = cached(&roles, vec![allow(for_role(ROLE), MENTION)]);
        check("channel-only allow", &guild, CHANNEL, MEMBER, Allowed);
        check("guild owner", &guild, CHANNEL, OWNER, Allowed);
        // Owning the application is not a Discord permission.
        check("application owner", &guild, CHANNEL, APP_OWNER, Denied);
        check("parent channel allow", &guild, THREAD, MEMBER, Allowed);
        check("uncached parent", &guild, ORPHAN_THREAD, MEMBER, Unknown);
        check("uncached channel", &guild, UNCACHED, MEMBER, Unknown);

        let roles = [(GUILD, MENTION), (ROLE, NONE)];
        let guild = cached(&roles, vec![deny(for_role(GUILD), MENTION)]);
        check("channel deny", &guild, CHANNEL, ROLELESS, Denied);
        let guild = cached(&roles, vec![]);
        check("default role allow", &guild, CHANNEL, ROLELESS, Allowed);

        // A role missing from the cache is not a cached deny.
        let guild = cached(&[(GUILD, NONE)], vec![]);
        check("missing member role", &guild, CHANNEL, MEMBER, Unknown);
        let guild = cached(&[], vec![]);
        check("missing everyone role", &guild, CHANNEL, ROLELESS, Unknown);
    }

    #[test]
    fn member_cannot_view_channel_when_member_overwrite_denies_view() {
        const GUILD: u64 = 100;
        const ACTOR: u64 = 1;
        const VIEW: Permissions = Permissions::VIEW_CHANNEL;
        for (label, default_role, overwrites, visible) in [
            ("default role grants view", VIEW, vec![], true),
            (
                "default role overwrite",
                Permissions::empty(),
                vec![deny(for_role(GUILD), VIEW)],
                false,
            ),
            (
                "member overwrite beats the default role",
                VIEW,
                vec![deny(for_member(ACTOR), VIEW)],
                false,
            ),
        ] {
            let mut guild = guild(GUILD, 999, &[(GUILD, default_role)]);
            let voice = channel(&guild, 7, ChannelType::Voice, overwrites);
            guild.channels.insert(voice.id, voice);
            assert_eq!(
                member_can_view_channel(&guild, UserId::new(ACTOR), &[], ChannelId::new(7)),
                visible,
                "{label}"
            );
        }
    }

    #[test]
    fn enforcement_prefers_invocation_roles_and_falls_back_to_cache() {
        const ACTOR: u64 = 7;
        const MOD_ROLE: u64 = 50;
        let guild_roles = guild(1, 1, &[(MOD_ROLE, Permissions::BAN_MEMBERS)]).roles;
        let fixture = CommandTestFixture::new();
        let app = &fixture.app;
        let cfg = guild_config(app.start);
        let ban = shipped_command("ban");
        for (label, invocation, level, enforced) in [
            (
                "stale cached moderator roles must not override invocation payload",
                Some(member(ACTOR, &[])),
                PermLevel::Everyone,
                Err("you don't have permission to use that command".to_owned()),
            ),
            (
                "cache remains the fallback when invocation member data is absent",
                None,
                PermLevel::Mod,
                Ok(()),
            ),
        ] {
            let cached = Some(member(ACTOR, &[MOD_ROLE]));
            let resolved =
                resolve_actor_member_for_enforcement(UserId::new(ACTOR), invocation, cached)
                    .expect("invocation or cache member");
            assert_eq!(perm_level(app, &guild_roles, &resolved), level, "{label}");
            assert_eq!(
                check_enforcement(app, &cfg, &ban, &guild_roles, &resolved, ChannelId::new(1)),
                enforced,
                "{label}"
            );
        }
    }

    #[test]
    fn granted_roles_pass_only_the_mod_and_admin_level_check() {
        const GRANT: u64 = 60;
        const OTHER: u64 = 61;
        const NO_PERMISSION: Result<(), &str> =
            Err("you don't have permission to use that command");
        const NO_ROLE: Result<(), &str> = Err("this command is restricted to specific roles");
        const NO_CHANNEL: Result<(), &str> = Err("this command is restricted to specific channels");
        let none = Permissions::empty();
        let guild_roles = guild(1, 1, &[(GRANT, none), (OTHER, none)]).roles;
        let fixture = CommandTestFixture::new();
        let app = &fixture.app;
        let cfg = guild_config(app.start);
        for (permission, roles, channels, member_role, channel, expected) in [
            ("mod", vec![], vec![], GRANT, 1, Ok(())),
            ("mod", vec![], vec![], OTHER, 1, NO_PERMISSION),
            ("admin", vec![], vec![], GRANT, 1, Ok(())),
            ("owner", vec![], vec![], GRANT, 1, NO_PERMISSION),
            // The role and channel restrictions still apply to a granted member.
            ("mod", vec![OTHER], vec![], GRANT, 1, NO_ROLE),
            ("mod", vec![GRANT], vec![2], GRANT, 1, NO_CHANNEL),
            ("mod", vec![GRANT], vec![2], GRANT, 2, Ok(())),
        ] {
            let row = format!("{permission} {roles:?} {channels:?}: {member_role} in {channel}");
            let cmd = CommandDef {
                permission: permission.into(),
                grant_roles: vec![GRANT],
                roles,
                channels,
                ..shipped_command("ban")
            };
            let member = member(7, &[member_role]);
            let channel = ChannelId::new(channel);
            let checked = check_enforcement(app, &cfg, &cmd, &guild_roles, &member, channel);
            assert_eq!(checked, expected.map_err(str::to_owned), "{row}");
        }
    }

    #[test]
    fn prefix_voice_partial_member_with_member_deny_returns_channel_unavailable() {
        use super::voice_lookup::{VoiceLookupSnapshot, snapshot_cached_voice};
        use serenity::model::event::GuildCreateEvent;
        use serenity::model::voice::VoiceState;

        const GUILD: u64 = 10;
        const VOICE: u64 = 100;
        const ROLE: u64 = 50;
        const VIEW: Permissions = Permissions::VIEW_CHANNEL;
        let actor = UserId::new(7);
        let target = UserId::new(42);

        let mut guild = guild(GUILD, 99, &[(GUILD, Permissions::empty()), (ROLE, VIEW)]);
        let hidden = vec![deny(for_member(actor.get()), VIEW)];
        let voice = channel(&guild, VOICE, ChannelType::Voice, hidden);
        guild.channels.insert(voice.id, voice);
        let voice_state = serde_json::from_value::<VoiceState>(serde_json::json!({
            "channel_id": VOICE.to_string(),
            "deaf": false,
            "guild_id": GUILD.to_string(),
            "mute": false,
            "self_deaf": false,
            "self_mute": false,
            "self_stream": null,
            "self_video": false,
            "session_id": "fixture",
            "suppress": false,
            "user_id": target.to_string(),
        }))
        .unwrap();
        guild.voice_states.insert(target, voice_state);
        assert!(
            !guild.members.contains_key(&actor),
            "fixture must exercise the gateway partial path, not a cached author row"
        );

        let cache = serenity::cache::Cache::new();
        let mut event: GuildCreateEvent =
            serde_json::from_value(serde_json::to_value(guild).unwrap()).unwrap();
        cache.update(&mut event);

        let partial = partial_member(GuildId::new(GUILD), &[RoleId::new(ROLE)]).unwrap();
        assert!(partial.user.is_none());
        let from_gateway = Member::from(partial);
        assert_ne!(from_gateway.user.id, actor);
        let snapshot = |member: &Member| {
            let guild = GuildId::new(GUILD);
            snapshot_cached_voice(&cache, guild, member.user.id, &member.roles, target)
        };
        assert_eq!(
            snapshot(&from_gateway),
            VoiceLookupSnapshot::InChannel {
                channel_id: VOICE,
                channel_name: "c".into(),
            },
            "default partial user id must not drive member-specific view denies"
        );
        let actor_member = actor_member_for_command(actor, from_gateway);
        assert_eq!(actor_member.user.id, actor);
        assert_eq!(
            snapshot(&actor_member),
            VoiceLookupSnapshot::ChannelUnavailable
        );
    }

    fn everyone_attempt(mention: MentionPermission) -> Option<crate::automod::PendingAction> {
        use crate::automod::{AutomodEngine, MsgCtx};
        use crate::types::{ActionDef, RuleDef};

        let mut cfg = guild_config(Instant::now());
        cfg.rules.insert(
            "custom:0123456789abcdef".to_string(),
            RuleDef {
                name: "custom".into(),
                description: String::new(),
                enabled: true,
                dry_run: false,
                params: serde_json::json!({ "kind": "everyone_attempt" }),
                actions: vec![ActionDef {
                    at: 1,
                    action: "ban".into(),
                    duration_minutes: 0,
                    delete_days: 0,
                    purge_last_hour: false,
                    reason: "r".into(),
                }],
                whitelist_roles: vec![],
                whitelist_channels: vec![],
                whitelist_users: vec![],
                skip_moderators: false,
                include_channels: vec![],
                log_automod: true,
                open_case: true,
            },
        );
        let message = MsgCtx {
            guild_id: 100,
            message_id: 1,
            channel_id: 70,
            author_id: 42,
            content: "@everyone",
            attachment_count: 0,
            sticker_count: 0,
            everyone_mentions: 1,
            here_mentions: 0,
            role_mentions: 0,
            joined_secs_ago: None,
            account_age_days: Some(30),
            member_roles: &[],
            is_moderator: false,
            can_mention_everyone: mention == MentionPermission::Allowed,
            mention_permission_unknown: mention == MentionPermission::Unknown,
            received: None,
        };
        AutomodEngine::new().evaluate(&cfg, &message)
    }

    #[test]
    fn mention_check_uses_the_message_author_regardless_of_the_embedded_identity() {
        use serenity::model::user::User;

        const GUILD: u64 = 100;
        const AUTHOR: u64 = 42;
        const MENTION: Permissions = Permissions::MENTION_EVERYONE;
        let mut partial = partial_member(GuildId::new(GUILD), &[]).unwrap();
        assert!(partial.user.is_none(), "gateway partial has no user");
        assert_ne!(
            Member::from(partial.clone()).user.id,
            UserId::new(AUTHOR),
            "Member::from fills a default user id"
        );
        // Each author overwrite contradicts the default role.
        for (default_role, overwrite, expected) in [
            (
                Permissions::empty(),
                allow(for_member(AUTHOR), MENTION),
                MentionPermission::Allowed,
            ),
            (
                MENTION,
                deny(for_member(AUTHOR), MENTION),
                MentionPermission::Denied,
            ),
        ] {
            let mut guild = guild(GUILD, 1, &[(GUILD, default_role)]);
            let text = channel(&guild, 7, ChannelType::Text, vec![overwrite]);
            guild.channels.insert(text.id, text);
            for embedded_id in [None, Some(AUTHOR), Some(1)] {
                partial.user = embedded_id.map(|id| {
                    let mut user = User::default();
                    user.id = UserId::new(id);
                    user
                });
                let scope = author_message_scope(
                    1,
                    Some(&guild),
                    ChannelId::new(7),
                    UserId::new(AUTHOR),
                    Some(&partial),
                );
                assert!(!scope.is_moderator, "embedded identity {embedded_id:?}");
                assert_eq!(scope.mention, expected, "embedded identity {embedded_id:?}");
                let pending = everyone_attempt(scope.mention);
                if expected == MentionPermission::Allowed {
                    assert!(pending.is_none(), "author allow must prevent punishment");
                } else {
                    let pending = pending.expect("author deny still matches");
                    assert!(!pending.mention_permission_unknown);
                    assert_eq!(pending.action.action, "ban");
                }
            }
        }
    }

    /// Proves that a pending Discord write is polled, then dropped at the cutoff.
    async fn cutoff_cancels_pending_discord_write(activation: Arc<crate::activation::Activation>) {
        use tokio::sync::oneshot;
        let (polled, started) = oneshot::channel();
        let (alive, mut dropped) = oneshot::channel::<()>();
        let race_activation = Arc::clone(&activation);
        let task = tokio::spawn(async move {
            let stuck = async move {
                let _alive = alive;
                polled.send(()).unwrap();
                std::future::pending::<()>().await
            };
            crate::discord::race_discord_call(&race_activation, stuck).await
        });
        tokio::time::timeout(Duration::from_secs(2), started)
            .await
            .expect("the discord future must be polled while it is still pending")
            .unwrap();
        assert_eq!(dropped.try_recv(), Err(oneshot::error::TryRecvError::Empty));
        activation.cut_off();
        let raced = tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("cutoff must cancel the discord future")
            .unwrap();
        assert!(matches!(raced, crate::discord::DiscordCall::Cancelled));
        assert_eq!(
            dropped.try_recv(),
            Err(oneshot::error::TryRecvError::Closed),
            "dropping the future is the cancellation"
        );
    }

    #[tokio::test]
    async fn replies_are_suppressed_when_cutoff_wins_during_await() {
        let (proxy, fixture) = rejecting_fixture().await;
        let (app, http) = (&fixture.app, &proxy.http);
        cutoff_cancels_pending_discord_write(Arc::clone(&app.activation)).await;
        assert_eq!(
            raced_slash_create_message(
                &app.activation,
                http,
                InteractionId::new(1),
                "token",
                "error: writer lease is not held",
                true,
                false,
            )
            .await,
            RacedWrite::Cutoff
        );
        assert_eq!(
            raced_channel_say(app, ChannelId::new(1), http, 10, "pong".into()).await,
            RacedWrite::Cutoff
        );
        assert_eq!(
            raced_slash_edit(&app.activation, http, "token", "pong", false).await,
            RacedWrite::Cutoff,
            "deferred slash success edits must be cancellable at cutoff"
        );
        assert_eq!(proxy.calls(), 0, "no reply may reach Discord after cutoff");
        proxy.stop().await;
    }

    #[test]
    fn command_test_fixture_removes_its_scratch_directory_on_drop_and_unwind() {
        let fixture = CommandTestFixture::new();
        let path = fixture.app.db.path();
        assert!(path.is_file());
        let directory = path.parent().unwrap().to_path_buf();
        assert_eq!(directory.parent(), Some(std::env::temp_dir().as_path()));
        drop(fixture);
        assert!(!directory.exists());

        let fixture = CommandTestFixture::new();
        let directory = fixture.app.db.path().parent().unwrap().to_path_buf();
        let failure = std::thread::spawn(move || {
            let _fixture = fixture;
            std::panic::panic_any("command fixture unwind probe");
        })
        .join()
        .expect_err("the test thread must unwind");
        assert_eq!(
            failure.downcast_ref::<&str>(),
            Some(&"command fixture unwind probe")
        );
        assert!(!directory.exists());
    }

    /// Guild 1 logs `mod_action` to a channel, and the returned command reports it.
    async fn enable_command_log(app: &BotState) -> CommandDef {
        db::upsert_log_channel(&app.db, 1, "mod_action", 99)
            .await
            .unwrap();
        CommandDef {
            log_event: "mod_action".into(),
            ..say_cmd("ok")
        }
    }

    #[tokio::test]
    async fn send_outcome_still_logs_when_confirmation_send_fails() {
        let (proxy, fixture) = rejecting_fixture().await;
        let cmd = enable_command_log(&fixture.app).await;
        send_outcome(
            &fixture.app,
            &proxy.http,
            &serenity::cache::Cache::default(),
            OutcomeContext {
                cmd: &cmd,
                guild_id: GuildId::new(1),
                channel_id: ChannelId::new(2),
                actor_id: UserId::new(3),
            },
            outcome(None, false),
            None,
        )
        .await;
        assert!(
            proxy.calls() >= 2,
            "a failed confirmation must not skip the configured command log"
        );
        proxy.stop().await;
    }

    #[tokio::test]
    async fn slash_success_still_logs_when_confirmation_edit_fails() {
        let (proxy, fixture) = rejecting_fixture().await;
        let app = &fixture.app;
        let cmd = enable_command_log(app).await;
        let slash = SlashCtx {
            id: InteractionId::new(1),
            token: "token".into(),
            channel_id: ChannelId::new(2),
            guild_id: GuildId::new(1),
            actor: UserId::new(3),
            member: None,
            name: "say".into(),
            options: Vec::new(),
        };
        let outcome = outcome(None, false);
        let write = deliver_slash_success(
            &app.activation,
            &proxy.http,
            &slash,
            SlashResponseState::DeferredPublic,
            &cmd,
            &outcome,
            None,
        )
        .await;
        assert_ne!(write, RacedWrite::Cutoff);
        log_outcome(
            app,
            &proxy.http,
            &serenity::cache::Cache::default(),
            OutcomeContext {
                cmd: &cmd,
                guild_id: slash.guild_id,
                channel_id: slash.channel_id,
                actor_id: slash.actor,
            },
            outcome,
        )
        .await;
        assert!(
            proxy.calls() >= 2,
            "a failed slash confirmation must not skip the configured command log"
        );
        proxy.stop().await;
    }

    #[tokio::test]
    async fn handle_prefix_unknown_command_reply_suppressed_when_cutoff_wins_during_await() {
        let (proxy, fixture) = rejecting_fixture().await;
        proxy.state.hold_next.store(true, Ordering::SeqCst);
        let app = &fixture.app;
        let mut reply = Box::pin(prefix_unknown_command_reply(
            app,
            ChannelId::new(20),
            &proxy.http,
            10,
            UnknownCommandInput {
                name: "nosuch",
                prefix: "!",
                raw_args: "",
                body: "nosuch",
            },
        ));
        tokio::select! {
            () = &mut reply => panic!("the held reply must still be pending"),
            sent = tokio::time::timeout(
                Duration::from_millis(2_500),
                proxy.state.received.notified(),
            ) => sent.expect("the unknown-command reply must reach Discord before the cutoff"),
        }
        app.activation.cut_off();
        tokio::time::timeout(Duration::from_secs(2), reply)
            .await
            .expect(
                "cutoff must cancel the unknown-command reply without waiting for REST timeout",
            );
        assert_eq!(proxy.calls(), 1);
        proxy.stop().await;
    }

    #[tokio::test]
    async fn raced_channel_say_skips_after_permanent_channel_failure() {
        let (proxy, fixture) = rejecting_fixture().await;
        let app = &fixture.app;
        let say = || raced_channel_say(app, ChannelId::new(30), &proxy.http, 10, "hello".into());
        say().await;
        assert_eq!(proxy.calls(), 1);
        say().await;
        assert_eq!(
            proxy.calls(),
            1,
            "remembered 403 must not issue another REST call"
        );
        app.invalidate_configs();
        say().await;
        assert_eq!(
            proxy.calls(),
            2,
            "config invalidation must clear remembered channel failures"
        );
        proxy.stop().await;
    }

    #[tokio::test]
    async fn oversized_prefix_reply_does_not_block_valid_follow_up() {
        let (proxy, fixture) = rejecting_fixture().await;
        let say = |text| raced_channel_say(&fixture.app, ChannelId::new(40), &proxy.http, 10, text);
        say("x".repeat(2001)).await;
        assert_eq!(proxy.calls(), 0);
        say("hello".into()).await;
        assert_eq!(
            proxy.calls(),
            1,
            "payload validation failures must not park the channel"
        );
        proxy.stop().await;
    }

    async fn dispatch_prefix(
        app: &Arc<BotState>,
        http: &serenity::http::Http,
        cfg: &Arc<CachedGuildConfig>,
        author: u64,
        content: &str,
    ) -> bool {
        let mut msg = Message::default();
        msg.content = content.into();
        msg.guild_id = Some(GuildId::new(10));
        msg.channel_id = ChannelId::new(20);
        msg.author.id = UserId::new(author);
        let cache = serenity::cache::Cache::default();
        handle_prefix(app, http, &cache, Arc::clone(cfg), &msg, None)
            .await
            .expect("prefix dispatch should complete")
    }

    /// Captures this thread's debug logs until the guard drops. The prefix
    /// tests exercise callsite registration, so this must not register a
    /// second dispatcher as `CapturedLog::dispatch` does.
    fn capture_debug_logs() -> (CapturedLog, tracing::subscriber::DefaultGuard) {
        let log = CapturedLog::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .without_time()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        (log, tracing::subscriber::set_default(subscriber))
    }

    async fn assert_prefix_check_log_is_private(
        app: &Arc<BotState>,
        cfg: &Arc<CachedGuildConfig>,
        log: &CapturedLog,
        round: usize,
    ) {
        log.0.lock().clear();
        let http = serenity::http::Http::new("unused");
        assert!(!dispatch_prefix(app, &http, cfg, 2, "SENTINEL_PRIVATE_MESSAGE").await);
        let text = log.text();
        assert!(
            text.contains("prefix check"),
            "round {round} missed the diagnostic"
        );
        assert!(
            !text.contains("SENTINEL_PRIVATE_MESSAGE"),
            "round {round} logged message content"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn prefix_check_logs_no_message_content() {
        let (log, _guard) = capture_debug_logs();
        let fixture = CommandTestFixture::new();
        let cfg = Arc::new(guild_config(fixture.app.start));
        assert_prefix_check_log_is_private(&fixture.app, &cfg, &log, 0).await;
    }

    #[test]
    fn prefix_check_logs_survive_concurrent_registration() {
        const WORKERS: usize = 8;
        const ROUNDS: usize = 50;
        let runtime = || {
            tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap()
        };
        let barrier = std::sync::Barrier::new(WORKERS + 1);
        let fixture = CommandTestFixture::new();
        let app = &fixture.app;
        let cfg = Arc::new(guild_config(app.start));
        std::thread::scope(|scope| {
            for _ in 0..WORKERS {
                scope.spawn(|| {
                    let runtime = runtime();
                    barrier.wait();
                    runtime.block_on(async {
                        for _ in 0..ROUNDS {
                            let http = serenity::http::Http::new("unused");
                            dispatch_prefix(app, &http, &cfg, 3, "parallel-prefix").await;
                        }
                    });
                });
            }
            barrier.wait();
            runtime().block_on(async {
                // One subscriber must stay registered for every round.
                let (log, _guard) = capture_debug_logs();
                for round in 0..ROUNDS {
                    assert_prefix_check_log_is_private(app, &cfg, &log, round).await;
                }
            });
        });
    }

    #[tokio::test]
    async fn handle_prefix_unknown_command_uses_raced_channel_say() {
        let (proxy, fixture) = rejecting_fixture().await;
        let cfg = Arc::new(guild_config(fixture.app.start));
        assert!(!dispatch_prefix(&fixture.app, &proxy.http, &cfg, 2, "!nosuch").await);
        assert_eq!(
            proxy.calls(),
            1,
            "unknown-command feedback must attempt exactly one raced channel send"
        );
        proxy.stop().await;
    }
}
