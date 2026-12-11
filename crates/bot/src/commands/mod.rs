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
    use crate::types::Behavior;
    #[tokio::test]
    async fn slash_http_saves_registration_and_failure_retries() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        const FIXTURE_CMD: &str = "slashfixture";
        for (status, code) in [
            (200, 0),
            (403, 50013),
            (404, 10004),
            (400, 50035),
            (400, 50001),
            (503, 0),
            (401, 0),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let calls = Arc::new(AtomicUsize::new(0));
            let count = Arc::clone(&calls);
            let response_status = Arc::new(AtomicUsize::new(status));
            let server_status = Arc::clone(&response_status);
            let requests = Arc::new(parking_lot::Mutex::new(Vec::new()));
            let received_requests = Arc::clone(&requests);
            let pause = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let server_pause = Arc::clone(&pause);
            let received = Arc::new(tokio::sync::Notify::new());
            let server_received = Arc::clone(&received);
            let resume = Arc::new(tokio::sync::Notify::new());
            let server_resume = Arc::clone(&resume);
            let server = tokio::spawn(async move {
                loop {
                    let (mut stream, _) = listener.accept().await.unwrap();
                    let mut request = Vec::new();
                    loop {
                        let mut buf = [0; 4096];
                        let n = stream.read(&mut buf).await.unwrap();
                        assert!(n > 0);
                        request.extend_from_slice(&buf[..n]);
                        if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                            let headers = String::from_utf8_lossy(&request[..end]);
                            let length: usize = headers
                                .lines()
                                .find_map(|line| {
                                    let (name, value) = line.split_once(':')?;
                                    name.eq_ignore_ascii_case("content-length")
                                        .then(|| value.trim().parse().unwrap())
                                })
                                .unwrap_or(0);
                            if request.len() >= end + 4 + length {
                                if request.starts_with(b"PUT ") {
                                    let route = headers
                                        .lines()
                                        .next()
                                        .unwrap()
                                        .split_whitespace()
                                        .nth(1)
                                        .unwrap();
                                    let mut segments = route.split('/');
                                    segments.find(|segment| *segment == "guilds").unwrap();
                                    let guild: u64 = segments.next().unwrap().parse().unwrap();
                                    let payload: serde_json::Value =
                                        serde_json::from_slice(&request[end + 4..end + 4 + length])
                                            .unwrap();
                                    received_requests.lock().push((guild, payload));
                                }
                                break;
                            }
                        }
                    }
                    count.fetch_add(1, Ordering::SeqCst);
                    if server_pause.swap(false, Ordering::SeqCst) {
                        server_received.notify_one();
                        server_resume.notified().await;
                    }
                    let status = server_status.load(Ordering::SeqCst);
                    let body = if status == 200 {
                        assert!(request.starts_with(b"PUT "));
                        "[]".to_owned()
                    } else {
                        format!(r#"{{"code":{code},"message":"fixture rejection"}}"#)
                    };
                    let response = format!(
                        "HTTP/1.1 {status} Error\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    stream.write_all(response.as_bytes()).await.unwrap();
                }
            });
            let path = std::env::temp_dir()
                .join(format!("slash_retry_{:032x}.db", rand::random::<u128>()));
            let db = db::Db::open(&path, 2).unwrap();
            let app = BotState::new(Default::default(), db).unwrap();
            app.activation.mark_lock_held(true);
            let http = serenity::http::HttpBuilder::new("fixture")
                .proxy(format!("http://{address}"))
                .application_id(serenity::model::id::ApplicationId::new(1))
                .ratelimiter_disabled(true)
                .build();
            let target = app.acknowledged_slash_registry_version();
            let guild = GuildId::new(10);
            if status == 200 {
                assert!(sync_slash_commands_versioned_http(&app, &http, guild, target).await);
                assert_eq!(calls.load(Ordering::SeqCst), 1);
                let mut command = crate::defaults::custom_command_fixture(FIXTURE_CMD);
                use crate::db::SqlExecutor;
                let fixture_seed = command.clone();
                app.db
                    .with_conn(move |conn| {
                        conn.execute_bounded(
                            "INSERT INTO commands(guild_id,name,data) VALUES (0, ?1, ?2)",
                            crate::db::params![
                                FIXTURE_CMD,
                                serde_json::to_string(&fixture_seed)
                                    .map_err(|e| anyhow::anyhow!(e))?
                            ],
                            64 * 1024 * 1024,
                        )?;
                        Ok(())
                    })
                    .await
                    .unwrap();
                let before = db::get_primary_versions(&app.db).await.unwrap();
                db::upsert_command(&app.db, 0, FIXTURE_CMD, &command)
                    .await
                    .unwrap();
                assert_eq!(db::get_primary_versions(&app.db).await.unwrap(), before);
                assert_eq!(app.pending_slash_registry_version().await.unwrap(), None);
                assert_eq!(calls.load(Ordering::SeqCst), 1, "no poll-triggered PUT");

                // Establish another guild before a guild-local edit.
                assert!(
                    sync_slash_commands_versioned_http(&app, &http, GuildId::new(20), target).await
                );
                assert_eq!(calls.load(Ordering::SeqCst), 2);
                command.description.push_str(" changed");
                db::upsert_command(&app.db, 10, FIXTURE_CMD, &command)
                    .await
                    .unwrap();
                let changed = app.pending_slash_registry_version().await.unwrap().unwrap();
                assert_eq!(changed, target + 1);
                let crate::state::SlashResyncPlan::Sync { guilds, .. } =
                    app.plan_slash_resync(changed, &[10, 20])
                else {
                    panic!("expected pending guild reconciliation");
                };
                for guild in guilds {
                    let before = calls.load(Ordering::SeqCst);
                    assert!(
                        sync_slash_commands_versioned_http(
                            &app,
                            &http,
                            GuildId::new(guild),
                            changed
                        )
                        .await
                    );
                    assert_eq!(
                        calls.load(Ordering::SeqCst) - before,
                        usize::from(guild == 10),
                        "only the edited guild should receive a PUT"
                    );
                }
                assert!(app.finish_slash_resync(changed, Default::default()));
                db::upsert_command(&app.db, 10, FIXTURE_CMD, &command)
                    .await
                    .unwrap();
                assert_eq!(app.pending_slash_registry_version().await.unwrap(), None);
                assert_eq!(calls.load(Ordering::SeqCst), 3, "unchanged guild save");

                // Join and startup dispatch do not depend on a pending version.
                db::enroll_guild(&app.db, 30, 100).await.unwrap();
                assert!(
                    sync_slash_commands_versioned_http(&app, &http, GuildId::new(30), changed)
                        .await
                );
                assert_eq!(calls.load(Ordering::SeqCst), 4);
                let restarted = BotState::new(Default::default(), app.db.clone()).unwrap();
                restarted.activation.mark_lock_held(true);
                assert_eq!(
                    restarted.pending_slash_registry_version().await.unwrap(),
                    None
                );
                assert!(
                    sync_slash_commands_versioned_http(&restarted, &http, guild, changed).await
                );
                assert_eq!(calls.load(Ordering::SeqCst), 5);

                // A new global command changes every guild's effective payload.
                let mut global = command.clone();
                global.name = "shared".into();
                global.aliases.clear();
                db::upsert_command(&app.db, 0, &global.name, &global)
                    .await
                    .unwrap();
                let changed = app.pending_slash_registry_version().await.unwrap().unwrap();
                requests.lock().clear();
                for guild in [10, 20, 30] {
                    assert!(
                        sync_slash_commands_versioned_http(
                            &app,
                            &http,
                            GuildId::new(guild),
                            changed
                        )
                        .await
                    );
                }
                assert_eq!(
                    requests
                        .lock()
                        .iter()
                        .map(|(guild, _)| *guild)
                        .collect::<Vec<_>>(),
                    vec![10, 20, 30]
                );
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
                db::upsert_command(&app.db, 10, FIXTURE_CMD, &command)
                    .await
                    .unwrap();
                let first = app.pending_slash_registry_version().await.unwrap().unwrap();
                app.plan_slash_resync(first, &[10, 20, 30]);
                pause.store(true, Ordering::SeqCst);
                let (synced, second) = tokio::join!(
                    sync_slash_commands_versioned_http(&app, &http, guild, first),
                    async {
                        received.notified().await;
                        command.description = "second concurrent edit".into();
                        db::upsert_command(&app.db, 10, FIXTURE_CMD, &command)
                            .await
                            .unwrap();
                        let second = app.pending_slash_registry_version().await.unwrap().unwrap();
                        resume.notify_one();
                        second
                    }
                );
                assert!(synced);
                assert!(!app.finish_slash_resync(first, Default::default()));
                requests.lock().clear();
                let (a, b) = tokio::join!(
                    sync_slash_commands_versioned_http(&app, &http, guild, second),
                    sync_slash_commands_versioned_http(&app, &http, guild, second),
                );
                assert!(a && b);
                for guild in [20, 30] {
                    assert!(
                        sync_slash_commands_versioned_http(
                            &app,
                            &http,
                            GuildId::new(guild),
                            second
                        )
                        .await
                    );
                }
                assert!(!sync_slash_commands_versioned_http(&app, &http, guild, first).await);
                {
                    let sent = requests.lock();
                    assert_eq!(sent.len(), 1, "concurrent syncs must not duplicate PUTs");
                    assert_eq!(sent[0].0, 10);
                    let stats = sent[0]
                        .1
                        .as_array()
                        .unwrap()
                        .iter()
                        .find(|cmd| cmd["name"] == FIXTURE_CMD)
                        .unwrap();
                    assert_eq!(stats["description"], "second concurrent edit");
                }
                app.commit_slash_registry_version(second);

                // A transient failure must retry without another configuration write.
                command.description = "retry this edit".into();
                db::upsert_command(&app.db, 10, FIXTURE_CMD, &command)
                    .await
                    .unwrap();
                let changed = app.pending_slash_registry_version().await.unwrap().unwrap();
                app.plan_slash_resync(changed, &[10, 20, 30]);
                response_status.store(503, Ordering::SeqCst);
                assert!(!sync_slash_commands_versioned_http(&app, &http, guild, changed).await);
                assert!(!app.finish_slash_resync(changed, [10].into_iter().collect()));
                response_status.store(200, Ordering::SeqCst);
                requests.lock().clear();
                assert!(!sync_slash_commands_versioned_http(&app, &http, guild, changed).await);
                assert!(requests.lock().is_empty(), "backoff must suppress the PUT");
                assert_eq!(
                    app.pending_slash_registry_version().await.unwrap(),
                    Some(changed)
                );
                let crate::state::SlashResyncPlan::Sync { guilds, .. } =
                    app.plan_slash_resync(changed, &[10, 20, 30])
                else {
                    panic!("expected retry");
                };
                assert_eq!(guilds, vec![10]);
                let retry_at = app.slash_retry_deadline_for_test(guild.get());
                assert!(app.slash_sync_due(
                    guild.get(),
                    changed,
                    &app.slash_registry_revision(),
                    retry_at,
                ));
                // The first retry waits 30 seconds plus up to 7 seconds of jitter.
                app.elapse_slash_retry_backoff_for_test(
                    guild.get(),
                    std::time::Duration::from_secs(38),
                );
                assert!(
                    sync_slash_commands_versioned_http(&app, &http, guild, changed).await,
                    "HTTP sync must retry after the backoff elapses",
                );
                assert!(app.finish_slash_resync(changed, Default::default()));
                assert_eq!(
                    requests
                        .lock()
                        .iter()
                        .map(|(guild, _)| *guild)
                        .collect::<Vec<_>>(),
                    vec![10]
                );

                // A failed PUT may have applied remotely. Reverting to the
                // last successful payload must still send the restored value.
                let restored = command.clone();
                command.description = "uncertain edit".into();
                db::upsert_command(&app.db, 10, FIXTURE_CMD, &command)
                    .await
                    .unwrap();
                let uncertain = app.pending_slash_registry_version().await.unwrap().unwrap();
                response_status.store(503, Ordering::SeqCst);
                assert!(!sync_slash_commands_versioned_http(&app, &http, guild, uncertain).await);
                db::upsert_command(&app.db, 10, FIXTURE_CMD, &restored)
                    .await
                    .unwrap();
                let changed = app.pending_slash_registry_version().await.unwrap().unwrap();
                response_status.store(200, Ordering::SeqCst);
                requests.lock().clear();
                assert!(sync_slash_commands_versioned_http(&app, &http, guild, changed).await);
                assert_eq!(requests.lock().len(), 1, "restore requires a PUT");
                app.commit_slash_registry_version(changed);

                // A confirmed leave forgets success and pending failures; rejoin PUTs again.
                app.retry_slash_registry_version();
                app.plan_slash_resync(changed, &[10, 20, 30]);
                assert!(!app.finish_slash_resync(changed, [10].into_iter().collect()));
                assert_eq!(app.slash_registrations.lock().await.distinct_payloads(), 2);
                app.forget_slash_guild(10).await;
                {
                    let registrations = app.slash_registrations.lock().await;
                    assert!(!registrations.contains(10));
                    assert_eq!(registrations.distinct_payloads(), 1, "unused payload freed");
                    assert!(registrations.shares_payload(20, 30));
                }
                let cache = Arc::new(serenity::cache::Cache::default());
                requests.lock().clear();
                // An older poll can still hold the departed guild's ID.
                assert!(
                    !sync_slash_commands_versioned_http(&app, (&cache, &http), guild, changed)
                        .await
                );
                assert!(requests.lock().is_empty());
                assert!(!app.slash_registrations.lock().await.contains(10));
                assert!(!app.finish_slash_resync(changed, [10].into_iter().collect()));
                let crate::state::SlashResyncPlan::Sync { guilds, .. } =
                    app.plan_slash_resync(changed, &[20, 30])
                else {
                    panic!("left guild must not block the remaining guilds");
                };
                requests.lock().clear();
                for guild in guilds {
                    assert!(
                        sync_slash_commands_versioned_http(
                            &app,
                            &http,
                            GuildId::new(guild),
                            changed
                        )
                        .await
                    );
                }
                assert!(app.finish_slash_resync(changed, Default::default()));
                assert!(requests.lock().is_empty());
                assert!(sync_slash_commands_versioned_http(&app, &http, guild, changed).await);
                assert_eq!(
                    requests
                        .lock()
                        .iter()
                        .map(|(guild, _)| *guild)
                        .collect::<Vec<_>>(),
                    vec![10]
                );
                server.abort();
                assert!(server.await.unwrap_err().is_cancelled());
                drop(restarted);
                drop(app);
                for suffix in ["", "-wal", "-shm"] {
                    let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
                }
                crate::tenant::remove_sidecars(&path);
                continue;
            }
            assert!(!sync_slash_commands_versioned_http(&app, &http, guild, target).await);
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            let poll_interval = std::time::Duration::from_secs(5);
            if status == 503 {
                app.elapse_slash_retry_backoff_for_test(10, poll_interval);
            }
            assert!(!app.slash_sync_due(
                10,
                target,
                &app.slash_registry_revision(),
                app.start + poll_interval
            ));
            assert!(!sync_slash_commands_versioned_http(&app, &http, guild, target).await);
            assert_eq!(
                calls.load(Ordering::SeqCst),
                1,
                "next poll must not send REST"
            );
            if status == 401 {
                app.reset_slash_guild_retry(10);
                assert!(
                    app.pending_slash_registry_version()
                        .await
                        .unwrap()
                        .is_none()
                );
                assert!(
                    !sync_slash_commands_versioned_http(&app, &http, GuildId::new(20), target)
                        .await
                );
                assert!(!app.slash_sync_due(10, target + 1, "changed", app.start));
                assert_eq!(calls.load(Ordering::SeqCst), 1);
                assert!(
                    tokio::time::timeout(
                        std::time::Duration::from_secs(2),
                        crate::gateway_budget::wait_for_gateway_identify(&http, &app.db)
                    )
                    .await
                    .unwrap()
                    .is_err()
                );
                assert_eq!(
                    calls.load(Ordering::SeqCst),
                    2,
                    "gateway 401 must be surfaced without retrying"
                );
            } else if status == 503 {
                app.retry_slash_registry_version();
                app.plan_slash_resync(target, &[10, 20]);
                assert!(!app.finish_slash_resync(target, [10].into_iter().collect()));
                let command = crate::defaults::custom_command_fixture(FIXTURE_CMD);
                use crate::db::SqlExecutor;
                let fixture_seed = command.clone();
                app.db
                    .with_conn(move |conn| {
                        conn.execute_bounded(
                            "INSERT INTO commands(guild_id,name,data) VALUES (0, ?1, ?2)",
                            crate::db::params![
                                FIXTURE_CMD,
                                serde_json::to_string(&fixture_seed)
                                    .map_err(|e| anyhow::anyhow!(e))?
                            ],
                            64 * 1024 * 1024,
                        )?;
                        Ok(())
                    })
                    .await
                    .unwrap();
                db::upsert_command(&app.db, 0, FIXTURE_CMD, &command)
                    .await
                    .unwrap();
                assert_eq!(
                    app.pending_slash_registry_version().await.unwrap(),
                    Some(target)
                );
                assert_eq!(
                    app.plan_slash_resync(target, &[10, 20]),
                    crate::state::SlashResyncPlan::Sync {
                        guilds: vec![10],
                        invalidate: false,
                    }
                );
                assert!(app.slash_sync_due(
                    10,
                    target,
                    &app.slash_registry_revision(),
                    // Five seconds have already elapsed on the saved retry.
                    app.start + std::time::Duration::from_secs(3601) - poll_interval
                ));
            } else {
                assert!(!app.slash_sync_due(
                    10,
                    target,
                    &app.slash_registry_revision(),
                    app.start + std::time::Duration::from_secs(7200)
                ));
                assert!(app.slash_sync_due(10, target + 1, "changed", app.start));
                app.reset_slash_guild_retry(10);
                assert!(app.slash_sync_due(10, target, &app.slash_registry_revision(), app.start));
            }
            if matches!(status, 401 | 403 | 503) {
                let mut repair =
                    crate::enrollment_repair::EnrollmentRepair::new(Default::default(), app.start)
                        .unwrap();
                let source = crate::enrollment_repair::DiscordMembership {
                    http: &http,
                    bot_user_id: serenity::model::id::UserId::new(1),
                };
                assert!(repair.step(&app.db, &app.tenant, &source).await.is_err());
                if status == 401 {
                    crate::enrollment_repair::tests::assert_auth_stopped_after_deadline(
                        &mut repair,
                    );
                }
                assert!(
                    repair
                        .step(&app.db, &app.tenant, &source)
                        .await
                        .unwrap()
                        .is_none()
                );
                assert_eq!(
                    calls.load(Ordering::SeqCst),
                    if status == 401 { 3 } else { 2 },
                    "enrollment errors must not repeat on the next poll"
                );
            }
            server.abort();
            assert!(server.await.unwrap_err().is_cancelled());
            drop(app);
            for suffix in ["", "-wal", "-shm"] {
                let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
            }
            crate::tenant::remove_sidecars(&path);
        }
    }

    fn say_cmd(response: &str) -> CommandDef {
        CommandDef {
            name: "say".into(),
            aliases: vec![],
            category: String::new(),
            description: String::new(),
            usage: String::new(),
            enabled: true,
            permission: "mod".into(),
            roles: vec![],
            grant_roles: vec![],
            channels: vec![],
            cooldown_secs: 0,
            behavior: Behavior::Say,
            response: response.into(),
            log_event: String::new(),
            builtin_override: false,
        }
    }

    #[test]
    fn command_mod_action_log_vars_preserve_response_and_custom_keys() {
        let response = BTreeMap::from([
            ("user".into(), "Moderator".into()),
            ("actor".into(), "Moderator (<@7>)".into()),
            ("actor_id".into(), "7".into()),
            ("target".into(), "Target".into()),
            ("target_id".into(), "91".into()),
            ("reason".into(), "custom reason".into()),
            ("custom_key".into(), "custom value".into()),
        ]);
        let cache = serenity::cache::Cache::default();
        let vars = command_log_vars(
            "custom",
            "mod_action",
            &response,
            &cache,
            UserId::new(7),
            ChannelId::new(1),
        );
        assert_eq!(vars["user"], "Target");
        assert_eq!(vars["mention"], "<@91>");
        assert_eq!(vars["user_id"], "91");
        for key in [
            "actor",
            "actor_id",
            "target",
            "target_id",
            "reason",
            "custom_key",
        ] {
            assert_eq!(vars[key], response[key]);
        }
        assert_eq!(response["user"], "Moderator");
        assert!(!response.contains_key("mention"));
        assert!(!response.contains_key("user_id"));
        let custom = "{user} {mention} {user_id} {actor} {actor_id} {custom_key}";
        assert_eq!(
            templates::render(custom, &vars),
            "Target <@91> 91 Moderator (<@7>) 7 custom value"
        );
        let mut id_only = response.clone();
        id_only.remove("target");
        let fallback = command_log_vars(
            "custom",
            "mod_action",
            &id_only,
            &cache,
            UserId::new(7),
            ChannelId::new(1),
        );
        assert_eq!(fallback["user"], "91");
        assert_eq!(fallback["mention"], "<@91>");
        assert_eq!(fallback["user_id"], "91");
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

    #[test]
    fn unrelated_commands_keep_literal_dm_tokens_in_args() {
        let say = crate::defaults::default_commands()
            .into_iter()
            .find(|c| c.name == "say")
            .unwrap();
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
        let kick = crate::defaults::default_commands()
            .into_iter()
            .find(|c| c.name == "kick")
            .unwrap();
        let (args, dm) = options_to_args_with_dm(
            &kick,
            &[("user".into(), "42".into()), ("dm".into(), "true".into())],
        );
        assert!(dm);
        assert_eq!(args, vec!["42"]);
        assert!(!args.iter().any(|part| part == "true"));

        let ban = crate::defaults::default_commands()
            .into_iter()
            .find(|c| c.name == "ban")
            .unwrap();
        let (args, dm) = options_to_args_with_dm(
            &ban,
            &[("user".into(), "7".into()), ("dm".into(), "false".into())],
        );
        assert!(!dm);
        assert_eq!(args, vec!["7"]);

        let (args, dm) = options_to_args_with_dm(
            &ban,
            &[("user".into(), "7".into()), ("dm".into(), "true".into())],
        );
        assert!(dm);
        assert_eq!(args, vec!["7"]);
    }

    #[test]
    fn behavior_dynamic_response_preserves_literal_template_tokens() {
        let testregex = crate::defaults::default_commands()
            .into_iter()
            .find(|c| c.name == "testregex")
            .unwrap();
        let outcome = BehaviorOutcome {
            response: Some("Normalized sample: `{user}`".into()),
            vars: BTreeMap::from([("user".into(), "Moderator".into())]),
            emitted_log_events: Vec::new(),
            suppress_response: false,
            embed: None,
        };
        assert_eq!(
            render_outcome(&testregex, &outcome),
            "Normalized sample: `{user}`"
        );
    }

    #[test]
    fn custom_command_response_does_not_append_dm_clause_or_substitute_foreign_vars() {
        let custom = say_cmd("See {target} for details");
        let outcome = BehaviorOutcome {
            response: None,
            vars: BTreeMap::from([
                ("target".into(), "Member".into()),
                ("mod_reason_dm_clause".into(), " | Reason DM sent.".into()),
            ]),
            emitted_log_events: Vec::new(),
            suppress_response: false,
            embed: None,
        };
        assert_eq!(render_outcome(&custom, &outcome), "See Member for details");
    }

    #[test]
    fn shipped_kick_ban_response_adds_dm_clause_only_for_defaults() {
        let kick = crate::defaults::default_commands()
            .into_iter()
            .find(|c| c.name == "kick")
            .unwrap();
        let mut with_dm = BehaviorOutcome {
            response: None,
            vars: BTreeMap::from([
                ("target".into(), "Member".into()),
                ("reason".into(), "spam".into()),
                ("mod_reason_dm_clause".into(), " | Reason DM sent.".into()),
            ]),
            emitted_log_events: Vec::new(),
            suppress_response: false,
            embed: None,
        };
        assert_eq!(
            render_outcome(&kick, &with_dm),
            "👢 Kicked Member | spam | Reason DM sent."
        );

        let mut custom = kick.clone();
        custom.response = "Custom kick {target}".into();
        assert_eq!(render_outcome(&custom, &with_dm), "Custom kick Member");

        with_dm.vars.remove("mod_reason_dm_clause");
        assert_eq!(render_outcome(&kick, &with_dm), "👢 Kicked Member | spam");
    }

    #[test]
    fn near_limit_kick_confirmation_stays_deliverable_with_dm_clause() {
        let kick = crate::defaults::default_commands()
            .into_iter()
            .find(|c| c.name == "kick")
            .unwrap();
        let mut custom = kick.clone();
        let clause =
            mod_reason_dm::render_mod_reason_dm_clause(mod_reason_dm::ModReasonDmOutcome::Sent);
        let clause_chars = clause.chars().count();
        let body = "x".repeat(2000usize.saturating_sub(clause_chars));
        custom.response = format!("{body}{{mod_reason_dm_clause}}");
        let outcome = BehaviorOutcome {
            response: None,
            vars: BTreeMap::from([
                ("target".into(), "Member".into()),
                ("reason".into(), "spam".into()),
                ("mod_reason_dm_clause".into(), clause),
            ]),
            emitted_log_events: Vec::new(),
            suppress_response: false,
            embed: None,
        };
        let rendered = render_outcome(&custom, &outcome);
        assert!(
            rendered.chars().count() <= 2000,
            "DM status made a valid custom confirmation undeliverable: {} characters",
            rendered.chars().count()
        );
        assert!(rendered.contains(jmodguard::defaults::MOD_REASON_DM_STATUS_SENT));
    }

    #[test]
    fn voice_not_cached_and_not_in_channel_replies_reach_operators() {
        let command = crate::defaults::default_commands()
            .into_iter()
            .find(|cmd| cmd.name == "voice")
            .expect("voice command");
        assert!(
            command.response.is_empty(),
            "voice must use outcome.response like warns/banlist"
        );
        let vars = BTreeMap::from([
            ("target".into(), "Alice".into()),
            ("target_id".into(), "42".into()),
        ]);
        let not_cached = BehaviorOutcome {
            response: Some(templates::render(
                super::voice_lookup::GUILD_NOT_CACHED_TEMPLATE,
                &vars,
            )),
            vars: vars.clone(),
            emitted_log_events: Vec::new(),
            suppress_response: false,
            embed: None,
        };
        let not_cached_text = render_outcome(&command, &not_cached);
        assert!(not_cached_text.contains("not cached"), "{not_cached_text}");
        assert!(
            !not_cached_text.contains("{channel_id}"),
            "{not_cached_text}"
        );
        assert_eq!(
            prefix_response_text(&command, &not_cached).as_deref(),
            Some(not_cached_text.as_str())
        );

        let not_in_channel = BehaviorOutcome {
            response: Some(templates::render(
                super::voice_lookup::NOT_IN_CHANNEL_TEMPLATE,
                &vars,
            )),
            vars: vars.clone(),
            emitted_log_events: Vec::new(),
            suppress_response: false,
            embed: None,
        };
        let not_in_text = render_outcome(&command, &not_in_channel);
        assert!(
            not_in_text.contains("not in a voice channel"),
            "{not_in_text}"
        );
        assert!(!not_in_text.contains("{channel_id}"), "{not_in_text}");
        assert_eq!(
            prefix_response_text(&command, &not_in_channel).as_deref(),
            Some(not_in_text.as_str())
        );

        let channel_unavailable = BehaviorOutcome {
            response: Some(templates::render(
                super::voice_lookup::CHANNEL_UNAVAILABLE_TEMPLATE,
                &vars,
            )),
            vars: vars.clone(),
            emitted_log_events: Vec::new(),
            suppress_response: false,
            embed: None,
        };
        let unavailable_text = render_outcome(&command, &channel_unavailable);
        assert!(
            unavailable_text.contains("cannot be reported"),
            "{unavailable_text}"
        );
        assert!(
            !unavailable_text.contains("not cached"),
            "{unavailable_text}"
        );
    }

    #[test]
    fn commands_without_a_response_template_keep_literal_output() {
        let literal = "kept {user} {actor} {actor_id} {guild} {channel} {source_channel_id} {target} {reason} {mod_reason_dm_clause} {response}";
        let vars = BTreeMap::from([
            ("user".into(), "Moderator".into()),
            ("actor".into(), "Mod (<@1>)".into()),
            ("actor_id".into(), "1".into()),
            ("guild".into(), "Server".into()),
            ("channel".into(), "<#2>".into()),
            ("source_channel_id".into(), "2".into()),
            ("target".into(), "Member".into()),
            ("reason".into(), "spam".into()),
            ("mod_reason_dm_clause".into(), " | Reason DM sent.".into()),
            ("response".into(), "should-not-replace".into()),
        ]);
        let mut saw_literal = false;
        for command in crate::defaults::default_commands() {
            if !command.response.is_empty() {
                continue;
            }
            saw_literal = true;
            let outcome = BehaviorOutcome {
                response: Some(literal.into()),
                vars: vars.clone(),
                emitted_log_events: Vec::new(),
                suppress_response: false,
                embed: None,
            };
            assert_eq!(
                render_outcome(&command, &outcome),
                literal,
                "{}",
                command.name
            );
            assert_eq!(
                prefix_response_text(&command, &outcome).as_deref(),
                Some(literal),
                "{}",
                command.name
            );
        }
        assert!(
            saw_literal,
            "shipped commands that publish behavior text must exist"
        );
    }

    #[test]
    fn dynamic_list_reasons_are_not_template_expanded() {
        for name in ["warns", "banlist", "testregex"] {
            let command = crate::defaults::default_commands()
                .into_iter()
                .find(|cmd| cmd.name == name)
                .unwrap_or_else(|| panic!("{name} command"));
            assert!(
                command.response.is_empty(),
                "{name} publishes behavior text, not a response template"
            );
            let outcome = BehaviorOutcome {
                response: Some(format!("stored reason `{{user}}` for {name}")),
                vars: BTreeMap::from([
                    ("user".into(), "Moderator".into()),
                    ("reason".into(), "Moderator".into()),
                    ("mod_reason_dm_clause".into(), " | Reason DM sent.".into()),
                ]),
                emitted_log_events: Vec::new(),
                suppress_response: false,
                embed: None,
            };
            let text = render_outcome(&command, &outcome);
            assert_eq!(text, format!("stored reason `{{user}}` for {name}"));
            assert_eq!(
                prefix_response_text(&command, &outcome).as_deref(),
                Some(text.as_str())
            );
        }
    }

    #[test]
    fn substituted_reason_keeps_tokens_inside_the_value() {
        let kick = crate::defaults::default_commands()
            .into_iter()
            .find(|cmd| cmd.name == "kick")
            .unwrap();
        let outcome = BehaviorOutcome {
            response: Some("unused {user}".into()),
            vars: BTreeMap::from([
                ("target".into(), "Member".into()),
                ("reason".into(), "spam {user}".into()),
                ("user".into(), "Moderator".into()),
                ("response".into(), "should not replace the template".into()),
            ]),
            emitted_log_events: Vec::new(),
            suppress_response: false,
            embed: None,
        };
        assert_eq!(
            render_outcome(&kick, &outcome),
            "👢 Kicked Member | spam {user}"
        );
    }

    /// Every built-in reply gets exactly its map emoji once, in front of the
    /// unchanged plain reply; custom replies stay byte-for-byte or opt in with `{emoji}`.
    #[test]
    fn shipped_replies_get_one_map_emoji_and_custom_replies_opt_in() {
        let vars = BTreeMap::from([
            ("target".into(), "Member {emoji}".into()),
            ("reason".into(), "spam 🔨".into()),
            ("minutes".into(), "5".into()),
            ("duration".into(), "5m".into()),
            ("seconds".into(), "5".into()),
            ("count".into(), "3".into()),
            ("name".into(), "Bot".into()),
            ("prefix".into(), "?".into()),
        ]);
        let outcome = BehaviorOutcome {
            response: None,
            vars: vars.clone(),
            emitted_log_events: Vec::new(),
            suppress_response: false,
            embed: None,
        };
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
    fn response_slot_does_not_expand_dynamic_text() {
        let command = say_cmd("{response}");
        let outcome = BehaviorOutcome {
            response: Some("hello {user}".into()),
            vars: BTreeMap::from([("user".into(), "Moderator".into())]),
            emitted_log_events: Vec::new(),
            suppress_response: false,
            embed: None,
        };
        assert_eq!(render_outcome(&command, &outcome), "hello {user}");
        assert_eq!(
            prefix_response_text(&command, &outcome).as_deref(),
            Some("hello {user}")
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
            let mut command = crate::defaults::default_commands()
                .into_iter()
                .find(|c| c.name == name)
                .unwrap();
            command.response = stored.into();
            // Formatting follows behavior, even if the command is renamed or
            // its permissions change; those settings remain untouched.
            command.name = "renamed".into();
            command.permission = "owner".into();
            let mut result = outcome(None, false);
            result.vars = BTreeMap::from([
                ("target".into(), "Member".into()),
                ("reason".into(), "test".into()),
                ("minutes".into(), "90".into()),
                ("seconds".into(), "90".into()),
                ("duration".into(), templates::format_duration(seconds)),
            ]);
            assert_eq!(
                prefix_response_text(&command, &result).as_deref(),
                Some(compact)
            );
            // Slash replies call the same renderer directly.
            assert_eq!(render_outcome(&command, &result), compact);
            assert_eq!(command.response, stored);
            assert_eq!(command.permission, "owner");
            let mut old_vars = result.vars.clone();
            old_vars.remove("duration");
            assert_eq!(templates::render(&command.response, &old_vars), legacy);

            command.response = "Custom {minutes}m / {seconds}s / {duration}".into();
            assert_eq!(
                render_outcome(&command, &result),
                format!("Custom 90m / 90s / {}", templates::format_duration(seconds))
            );
            command.response = stored.into();
            command.behavior = Behavior::Say;
            assert_eq!(render_outcome(&command, &result), legacy);
        }
    }

    #[test]
    fn prefix_same_channel_say_sends_no_confirmation() {
        // Default command falls back to "done" — suppressed same-channel.
        assert_eq!(
            prefix_response_text(&say_cmd(""), &outcome(None, true)),
            None
        );
        // A custom response template (e.g. "✅ Done.") is also suppressed.
        assert_eq!(
            prefix_response_text(&say_cmd("✅ Done."), &outcome(None, true)),
            None
        );
    }

    #[test]
    fn prefix_cross_channel_say_keeps_confirmation() {
        assert_eq!(
            prefix_response_text(&say_cmd(""), &outcome(None, false)),
            Some("done".to_string())
        );
        assert_eq!(
            prefix_response_text(&say_cmd("✅ Done."), &outcome(None, false)),
            Some("✅ Done.".to_string())
        );
    }

    #[test]
    fn prefix_empty_rendered_response_still_sends_nothing() {
        assert_eq!(
            prefix_response_text(&say_cmd(""), &outcome(Some(""), false)),
            None
        );
    }

    #[test]
    fn mention_everyone_uses_channel_overwrites_not_application_ownership() {
        use serenity::model::channel::{
            ChannelType, GuildChannel, PermissionOverwrite, PermissionOverwriteType,
        };
        use serenity::model::guild::{Guild, Role};
        use serenity::model::id::{ChannelId, GuildId, RoleId, UserId};

        const GUILD: u64 = 100;
        const OWNER: u64 = 1;
        const MEMBER: u64 = 2;
        const APP_OWNER: u64 = 9;
        const ROLE: u64 = 50;
        const CHANNEL: u64 = 7;
        const PARENT: u64 = 8;
        const THREAD: u64 = 70;

        fn role(id: u64, perms: Permissions) -> Role {
            let mut role = Role::default();
            role.id = RoleId::new(id);
            role.permissions = perms;
            role.name = "r".into();
            role
        }
        fn ch(
            id: u64,
            kind: ChannelType,
            parent: Option<u64>,
            overwrites: Vec<PermissionOverwrite>,
        ) -> GuildChannel {
            let mut channel = GuildChannel::default();
            channel.id = ChannelId::new(id);
            channel.guild_id = GuildId::new(GUILD);
            channel.kind = kind;
            channel.parent_id = parent.map(ChannelId::new);
            channel.permission_overwrites = overwrites;
            channel.name = "c".into();
            channel
        }
        let mut guild = Guild::default();
        guild.id = GuildId::new(GUILD);
        guild.owner_id = UserId::new(OWNER);
        guild.name = "g".into();
        guild
            .roles
            .insert(RoleId::new(GUILD), role(GUILD, Permissions::empty()));
        guild
            .roles
            .insert(RoleId::new(ROLE), role(ROLE, Permissions::empty()));
        guild.channels.insert(
            ChannelId::new(CHANNEL),
            ch(
                CHANNEL,
                ChannelType::Text,
                None,
                vec![PermissionOverwrite {
                    allow: Permissions::MENTION_EVERYONE,
                    deny: Permissions::empty(),
                    kind: PermissionOverwriteType::Role(RoleId::new(ROLE)),
                }],
            ),
        );
        assert!(
            super::can_mention_everyone_in(
                &guild,
                ChannelId::new(CHANNEL),
                UserId::new(MEMBER),
                &[RoleId::new(ROLE)],
            ),
            "channel-only allow"
        );
        assert!(
            super::can_mention_everyone_in(
                &guild,
                ChannelId::new(CHANNEL),
                UserId::new(OWNER),
                &[],
            ),
            "guild owner"
        );
        assert!(
            !super::can_mention_everyone_in(
                &guild,
                ChannelId::new(CHANNEL),
                UserId::new(APP_OWNER),
                &[],
            ),
            "application owner is not a Discord permission"
        );

        guild
            .roles
            .get_mut(&RoleId::new(GUILD))
            .unwrap()
            .permissions = Permissions::MENTION_EVERYONE;
        guild.channels.insert(
            ChannelId::new(CHANNEL),
            ch(
                CHANNEL,
                ChannelType::Text,
                None,
                vec![PermissionOverwrite {
                    allow: Permissions::empty(),
                    deny: Permissions::MENTION_EVERYONE,
                    kind: PermissionOverwriteType::Role(RoleId::new(GUILD)),
                }],
            ),
        );
        assert_eq!(
            super::mention_permission_in(&guild, ChannelId::new(CHANNEL), UserId::new(MEMBER), &[],),
            super::MentionPermission::Denied,
            "channel deny beats the default role"
        );

        guild.channels.insert(
            ChannelId::new(CHANNEL),
            ch(CHANNEL, ChannelType::Text, None, vec![]),
        );
        assert!(
            super::can_mention_everyone_in(
                &guild,
                ChannelId::new(CHANNEL),
                UserId::new(MEMBER),
                &[],
            ),
            "default role allow"
        );

        guild
            .roles
            .get_mut(&RoleId::new(GUILD))
            .unwrap()
            .permissions = Permissions::empty();
        guild.channels.insert(
            ChannelId::new(PARENT),
            ch(
                PARENT,
                ChannelType::Text,
                None,
                vec![PermissionOverwrite {
                    allow: Permissions::MENTION_EVERYONE,
                    deny: Permissions::empty(),
                    kind: PermissionOverwriteType::Role(RoleId::new(ROLE)),
                }],
            ),
        );
        guild
            .threads
            .push(ch(THREAD, ChannelType::PublicThread, Some(PARENT), vec![]));
        assert_eq!(
            super::mention_permission_in(
                &guild,
                ChannelId::new(THREAD),
                UserId::new(MEMBER),
                &[RoleId::new(ROLE)],
            ),
            super::MentionPermission::Allowed,
            "thread uses the parent channel"
        );
        assert!(
            everyone_attempt(true, false).is_none(),
            "a member allowed in the parent channel is not punished in the thread"
        );

        guild.threads.clear();
        guild
            .threads
            .push(ch(THREAD, ChannelType::PublicThread, Some(404), vec![]));
        assert_eq!(
            super::mention_permission_in(
                &guild,
                ChannelId::new(THREAD),
                UserId::new(MEMBER),
                &[RoleId::new(ROLE)],
            ),
            super::MentionPermission::Unknown,
            "a thread whose parent is not cached is unknown"
        );
        assert_eq!(
            super::mention_permission_in(
                &guild,
                ChannelId::new(404),
                UserId::new(MEMBER),
                &[RoleId::new(ROLE)],
            ),
            super::MentionPermission::Unknown,
            "a channel missing from the guild cache is unknown"
        );
        guild.roles.remove(&RoleId::new(ROLE));
        assert_eq!(
            super::mention_permission_in(
                &guild,
                ChannelId::new(CHANNEL),
                UserId::new(MEMBER),
                &[RoleId::new(ROLE)]
            ),
            super::MentionPermission::Unknown,
            "missing member role is not a cached deny"
        );
        guild.roles.remove(&RoleId::new(GUILD));
        assert_eq!(
            super::mention_permission_in(&guild, ChannelId::new(CHANNEL), UserId::new(MEMBER), &[]),
            super::MentionPermission::Unknown,
            "missing everyone role is not a cached deny"
        );
    }

    #[test]
    fn member_cannot_view_channel_when_member_overwrite_denies_view() {
        use serenity::model::channel::{
            ChannelType, GuildChannel, PermissionOverwrite, PermissionOverwriteType,
        };
        use serenity::model::guild::{Guild, Member, Role};
        use serenity::model::id::{ChannelId, GuildId, UserId};

        const GUILD: u64 = 100;
        const ACTOR: u64 = 1;
        const VOICE: u64 = 7;

        fn role(id: u64, perms: Permissions) -> Role {
            let mut role = Role::default();
            role.id = RoleId::new(id);
            role.permissions = perms;
            role
        }
        let mut guild = Guild::default();
        guild.id = GuildId::new(GUILD);
        guild.owner_id = UserId::new(999);
        guild
            .roles
            .insert(RoleId::new(GUILD), role(GUILD, Permissions::empty()));
        let mut channel = GuildChannel::default();
        channel.id = ChannelId::new(VOICE);
        channel.guild_id = guild.id;
        channel.kind = ChannelType::Voice;
        channel.permission_overwrites = vec![PermissionOverwrite {
            kind: PermissionOverwriteType::Role(RoleId::new(GUILD)),
            allow: Permissions::empty(),
            deny: Permissions::VIEW_CHANNEL,
        }];
        guild.channels.insert(channel.id, channel);
        let mut actor = Member::default();
        actor.user.id = UserId::new(ACTOR);
        actor.guild_id = guild.id;
        assert!(
            !super::member_can_view_channel(
                &guild,
                UserId::new(ACTOR),
                &actor.roles,
                ChannelId::new(VOICE),
            ),
            "member-specific deny must hide the channel"
        );
    }

    fn test_guild_member(user_id: u64, role_ids: &[u64]) -> serenity::model::guild::Member {
        use serenity::model::guild::Member;
        use serenity::model::id::UserId;
        let mut member = Member::default();
        member.user.id = UserId::new(user_id);
        member.roles = role_ids.iter().map(|id| RoleId::new(*id)).collect();
        member
    }

    #[test]
    fn enforcement_member_prefers_invocation_roles_over_stale_cache() {
        use serenity::model::guild::Role;

        const ACTOR: u64 = 7;
        const MOD_ROLE: u64 = 50;
        let actor = UserId::new(ACTOR);
        let mut mod_role = Role::default();
        mod_role.id = RoleId::new(MOD_ROLE);
        mod_role.permissions = Permissions::BAN_MEMBERS;
        let guild_roles = StdHashMap::from([(RoleId::new(MOD_ROLE), mod_role)]);

        let cached = test_guild_member(ACTOR, &[MOD_ROLE]);
        let invocation = test_guild_member(ACTOR, &[]);
        let resolved =
            super::resolve_actor_member_for_enforcement(actor, Some(invocation), Some(cached))
                .expect("invocation or cache member");

        let fixture = CommandTestFixture::new();
        let app = &fixture.app;
        assert_eq!(
            super::perm_level(app, &guild_roles, &resolved),
            PermLevel::Everyone,
            "stale cached moderator roles must not override invocation payload"
        );
    }

    #[test]
    fn enforcement_member_falls_back_to_cache_without_invocation_payload() {
        use serenity::model::guild::Role;

        const ACTOR: u64 = 7;
        const MOD_ROLE: u64 = 50;
        let actor = UserId::new(ACTOR);
        let mut mod_role = Role::default();
        mod_role.id = RoleId::new(MOD_ROLE);
        mod_role.permissions = Permissions::BAN_MEMBERS;
        let guild_roles = StdHashMap::from([(RoleId::new(MOD_ROLE), mod_role)]);

        let cached = test_guild_member(ACTOR, &[MOD_ROLE]);
        let resolved = super::resolve_actor_member_for_enforcement(actor, None, Some(cached))
            .expect("cached member");

        let fixture = CommandTestFixture::new();
        let app = &fixture.app;
        assert_eq!(
            super::perm_level(app, &guild_roles, &resolved),
            PermLevel::Mod,
            "cache remains the fallback when invocation member data is absent"
        );
    }

    #[test]
    fn check_enforcement_uses_invocation_roles_when_cache_still_moderator() {
        use crate::state::CachedGuildConfig;
        use crate::types::{CommandDef, GuildSettings};
        use serenity::model::guild::Role;
        use std::collections::HashMap;

        const ACTOR: u64 = 7;
        const MOD_ROLE: u64 = 50;
        let actor = UserId::new(ACTOR);
        let mut mod_role = Role::default();
        mod_role.id = RoleId::new(MOD_ROLE);
        mod_role.permissions = Permissions::BAN_MEMBERS;
        let guild_roles = StdHashMap::from([(RoleId::new(MOD_ROLE), mod_role)]);

        let cached = test_guild_member(ACTOR, &[MOD_ROLE]);
        let invocation = test_guild_member(ACTOR, &[]);
        let member =
            super::resolve_actor_member_for_enforcement(actor, Some(invocation), Some(cached))
                .expect("member");

        let fixture = CommandTestFixture::new();
        let app = &fixture.app;
        let cfg = CachedGuildConfig {
            version: 1,
            durable_version: 1,
            loaded_at: app.start,
            settings: GuildSettings::default(),
            rules: HashMap::new(),
            commands: HashMap::new(),
            templates: HashMap::new(),
            log_channels: HashMap::new(),
            log_filters: HashMap::new(),
            known_bad_hashes: None,
            known_spam: Default::default(),
            regexes: crate::state::BadwordMatcher::default(),
            custom_words: Default::default(),
            custom_patterns: HashMap::new(),
        };
        let ban_behavior = jmodguard::defaults::default_commands()
            .into_iter()
            .find(|cmd| cmd.name == "ban")
            .expect("ban")
            .behavior;
        let cmd = CommandDef {
            name: "ban".into(),
            aliases: vec![],
            category: "Moderation".into(),
            description: String::new(),
            usage: String::new(),
            enabled: true,
            permission: "mod".into(),
            roles: vec![],
            grant_roles: vec![],
            channels: vec![],
            cooldown_secs: 0,
            behavior: ban_behavior,
            response: String::new(),
            log_event: String::new(),
            builtin_override: false,
        };
        let denied =
            super::check_enforcement(app, &cfg, &cmd, &guild_roles, &member, ChannelId::new(1))
                .expect_err("demoted caller must not pass mod-gated enforcement");
        assert!(
            denied.contains("permission"),
            "expected permission denial, got {denied}"
        );
    }

    // The paused clock keeps the unused cache timestamp off the real clock.
    #[tokio::test(start_paused = true)]
    async fn granted_roles_pass_only_the_mod_and_admin_level_check() {
        use crate::state::CachedGuildConfig;
        use crate::types::{CommandDef, GuildSettings};
        use serenity::model::guild::Role;
        use std::collections::HashMap;

        const GRANT: u64 = 60;
        const OTHER: u64 = 61;
        let guild_roles =
            StdHashMap::from([GRANT, OTHER].map(|id| (RoleId::new(id), Role::default())));
        let fixture = CommandTestFixture::new();
        let app = &fixture.app;
        let cfg = CachedGuildConfig {
            version: 1,
            durable_version: 1,
            loaded_at: tokio::time::Instant::now().into_std(),
            settings: GuildSettings::default(),
            rules: HashMap::new(),
            commands: HashMap::new(),
            templates: HashMap::new(),
            log_channels: HashMap::new(),
            log_filters: HashMap::new(),
            known_bad_hashes: None,
            known_spam: Default::default(),
            regexes: crate::state::BadwordMatcher::default(),
            custom_words: Default::default(),
            custom_patterns: HashMap::new(),
        };
        let mut cmd = jmodguard::defaults::default_commands()
            .into_iter()
            .find(|cmd| cmd.name == "ban")
            .expect("ban");
        cmd.grant_roles = vec![GRANT];
        let granted = test_guild_member(7, &[GRANT]);
        let plain = test_guild_member(7, &[OTHER]);
        let check = |cmd: &CommandDef, member, channel| {
            super::check_enforcement(
                app,
                &cfg,
                cmd,
                &guild_roles,
                member,
                ChannelId::new(channel),
            )
        };

        assert_eq!(check(&cmd, &granted, 1), Ok(()));
        let denied = check(&cmd, &plain, 1).expect_err("no grant role");
        assert!(denied.contains("permission"), "{denied}");
        cmd.permission = "admin".into();
        assert_eq!(check(&cmd, &granted, 1), Ok(()));
        cmd.permission = "owner".into();
        let denied = check(&cmd, &granted, 1).expect_err("owner is never granted");
        assert!(denied.contains("permission"), "{denied}");

        // The role and channel restrictions still apply to a granted member.
        cmd.permission = "mod".into();
        cmd.roles = vec![OTHER];
        let denied = check(&cmd, &granted, 1).expect_err("role restriction");
        assert!(denied.contains("specific roles"), "{denied}");
        cmd.roles = vec![GRANT];
        cmd.channels = vec![2];
        let denied = check(&cmd, &granted, 1).expect_err("channel restriction");
        assert!(denied.contains("specific channels"), "{denied}");
        assert_eq!(check(&cmd, &granted, 2), Ok(()));
    }

    #[test]
    fn prefix_voice_partial_member_with_member_deny_returns_channel_unavailable() {
        use super::voice_lookup::{VoiceLookupSnapshot, snapshot_cached_voice};
        use serenity::model::channel::{
            ChannelType, GuildChannel, PermissionOverwrite, PermissionOverwriteType,
        };
        use serenity::model::event::GuildCreateEvent;
        use serenity::model::guild::{Guild, Member, PartialMember, Role};
        use serenity::model::id::{ChannelId, GuildId, RoleId, UserId};
        use serenity::model::voice::VoiceState;
        use std::sync::Arc;

        const GUILD: u64 = 10;
        const AUTHOR: u64 = 7;
        const TARGET: u64 = 42;
        const VOICE: u64 = 100;
        const ROLE: u64 = 50;

        fn role(id: u64, perms: Permissions) -> Role {
            let mut role = Role::default();
            role.id = RoleId::new(id);
            role.guild_id = GuildId::new(GUILD);
            role.permissions = perms;
            role
        }

        fn gateway_partial() -> PartialMember {
            serde_json::from_value(serde_json::json!({
                "deaf": false,
                "joined_at": null,
                "mute": false,
                "nick": null,
                "roles": [ROLE.to_string()],
                "pending": false,
                "premium_since": null,
                "guild_id": GUILD.to_string(),
                "user": null,
                "permissions": null,
                "unusual_dm_activity_until": null,
                "avatar": null,
                "banner": null,
                "avatar_decoration_data": null,
            }))
            .unwrap()
        }

        let mut guild = Guild::default();
        guild.id = GuildId::new(GUILD);
        guild.owner_id = UserId::new(99);
        guild
            .roles
            .insert(RoleId::new(GUILD), role(GUILD, Permissions::empty()));
        guild
            .roles
            .insert(RoleId::new(ROLE), role(ROLE, Permissions::VIEW_CHANNEL));
        let mut channel = GuildChannel::default();
        channel.id = ChannelId::new(VOICE);
        channel.guild_id = guild.id;
        channel.kind = ChannelType::Voice;
        channel.name = "Secret".into();
        channel.permission_overwrites = vec![PermissionOverwrite {
            kind: PermissionOverwriteType::Member(UserId::new(AUTHOR)),
            allow: Permissions::empty(),
            deny: Permissions::VIEW_CHANNEL,
        }];
        guild.channels.insert(channel.id, channel);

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
            "user_id": TARGET.to_string(),
        }))
        .unwrap();
        guild.voice_states.insert(UserId::new(TARGET), voice_state);

        let cache = Arc::new(serenity::cache::Cache::new());
        let mut event: GuildCreateEvent =
            serde_json::from_value(serde_json::to_value(guild).unwrap()).unwrap();
        cache.update(&mut event);

        let partial = gateway_partial();
        assert!(partial.user.is_none());
        let from_gateway = Member::from(partial);
        assert_ne!(from_gateway.user.id, UserId::new(AUTHOR));

        let actor = UserId::new(AUTHOR);
        assert!(
            cache
                .guild(GuildId::new(GUILD))
                .is_none_or(|g| !g.members.contains_key(&actor)),
            "fixture must exercise the gateway partial path, not a cached author row"
        );
        assert_eq!(
            snapshot_cached_voice(
                &cache,
                GuildId::new(GUILD),
                from_gateway.user.id,
                &from_gateway.roles,
                UserId::new(TARGET),
            ),
            VoiceLookupSnapshot::InChannel {
                channel_id: VOICE,
                channel_name: "Secret".into(),
            },
            "default partial user id must not drive member-specific view denies"
        );
        let actor_member = super::actor_member_for_command(actor, from_gateway);
        assert_eq!(actor_member.user.id, actor);

        let snapshot = snapshot_cached_voice(
            &cache,
            GuildId::new(GUILD),
            actor,
            &actor_member.roles,
            UserId::new(TARGET),
        );
        assert_eq!(snapshot, VoiceLookupSnapshot::ChannelUnavailable);
    }

    fn everyone_attempt(can_mention: bool, unknown: bool) -> Option<crate::automod::PendingAction> {
        use crate::automod::{AutomodEngine, MsgCtx};
        use crate::state::CachedGuildConfig;
        use crate::types::{ActionDef, GuildSettings, RuleDef};
        use std::collections::HashMap;
        use std::time::Instant;

        let mut rules = HashMap::new();
        rules.insert(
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
        let cfg = CachedGuildConfig {
            version: 1,
            durable_version: 1,
            loaded_at: Instant::now(),
            settings: GuildSettings::default(),
            rules,
            commands: HashMap::new(),
            templates: HashMap::new(),
            log_channels: HashMap::new(),
            known_bad_hashes: Default::default(),
            known_spam: Default::default(),
            log_filters: HashMap::new(),
            regexes: crate::state::BadwordMatcher::default(),
            custom_words: Default::default(),
            custom_patterns: HashMap::new(),
        };
        let roles = [];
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
            member_roles: &roles,
            is_moderator: false,
            can_mention_everyone: can_mention,
            mention_permission_unknown: unknown,
            received: None,
        };
        AutomodEngine::new().evaluate(&cfg, &message)
    }

    #[test]
    fn mention_check_uses_the_message_author_regardless_of_the_embedded_identity() {
        use serenity::model::channel::{
            ChannelType, GuildChannel, PermissionOverwrite, PermissionOverwriteType,
        };
        use serenity::model::guild::{Guild, Member, PartialMember, Role};
        use serenity::model::id::{ChannelId, GuildId, RoleId, UserId};
        use serenity::model::user::User;

        const GUILD: u64 = 100;
        const AUTHOR: u64 = 42;
        const CHANNEL: u64 = 7;

        fn role(id: u64, perms: Permissions) -> Role {
            let mut role = Role::default();
            role.id = RoleId::new(id);
            role.permissions = perms;
            role.name = "r".into();
            role
        }
        fn ch(id: u64, overwrites: Vec<PermissionOverwrite>) -> GuildChannel {
            let mut channel = GuildChannel::default();
            channel.id = ChannelId::new(id);
            channel.guild_id = GuildId::new(GUILD);
            channel.kind = ChannelType::Text;
            channel.permission_overwrites = overwrites;
            channel.name = "c".into();
            channel
        }
        fn gateway_partial() -> PartialMember {
            serde_json::from_value(serde_json::json!({
                "deaf": false,
                "joined_at": null,
                "mute": false,
                "nick": null,
                "roles": [],
                "pending": false,
                "premium_since": null,
                "guild_id": GUILD.to_string(),
                "user": null,
                "permissions": null,
                "unusual_dm_activity_until": null,
                "avatar": null,
                "banner": null,
                "avatar_decoration_data": null,
            }))
            .unwrap()
        }

        let mut partial = gateway_partial();
        assert!(partial.user.is_none(), "gateway partial has no user");
        assert_ne!(
            Member::from(partial.clone()).user.id,
            UserId::new(AUTHOR),
            "Member::from fills a default user id"
        );

        let mut guild = Guild::default();
        guild.id = GuildId::new(GUILD);
        guild.owner_id = UserId::new(1);
        guild.name = "g".into();
        guild
            .roles
            .insert(RoleId::new(GUILD), role(GUILD, Permissions::empty()));
        for (allow, deny, expected) in [
            (
                Permissions::MENTION_EVERYONE,
                Permissions::empty(),
                super::MentionPermission::Allowed,
            ),
            (
                Permissions::empty(),
                Permissions::MENTION_EVERYONE,
                super::MentionPermission::Denied,
            ),
        ] {
            guild
                .roles
                .get_mut(&RoleId::new(GUILD))
                .unwrap()
                .permissions = deny;
            guild.channels.insert(
                ChannelId::new(CHANNEL),
                ch(
                    CHANNEL,
                    vec![PermissionOverwrite {
                        allow,
                        deny,
                        kind: PermissionOverwriteType::Member(UserId::new(AUTHOR)),
                    }],
                ),
            );
            for embedded_id in [None, Some(AUTHOR), Some(1)] {
                partial.user = embedded_id.map(|id| {
                    let mut user = User::default();
                    user.id = UserId::new(id);
                    user
                });
                let scope = super::author_message_scope(
                    1,
                    Some(&guild),
                    ChannelId::new(CHANNEL),
                    UserId::new(AUTHOR),
                    Some(&partial),
                );
                assert!(!scope.is_moderator, "embedded identity {embedded_id:?}");
                assert_eq!(scope.mention, expected, "embedded identity {embedded_id:?}");
                let pending = everyone_attempt(
                    scope.mention == super::MentionPermission::Allowed,
                    scope.mention == super::MentionPermission::Unknown,
                );
                if deny.is_empty() {
                    assert!(pending.is_none(), "author allow must prevent punishment");
                } else {
                    let pending = pending.expect("author deny still matches");
                    assert!(!pending.mention_permission_unknown);
                    assert_eq!(pending.action.action, "ban");
                }
            }
        }
    }

    #[test]
    fn slash_suppressed_say_withdraws_the_answer() {
        // Same-channel say suppresses the confirmation regardless of whether
        // a custom response template (e.g. "✅ Done.") is configured.
        assert_eq!(
            slash_answer(&say_cmd(""), &outcome(None, true)),
            SlashAnswer::Withdraw
        );
        assert_eq!(
            slash_answer(&say_cmd("✅ Done."), &outcome(None, true)),
            SlashAnswer::Withdraw
        );
    }

    #[test]
    fn slash_answer_rule_unchanged_without_suppression() {
        // Default say (no template, no inline reply) keeps an ephemeral answer.
        assert_eq!(
            slash_answer(&say_cmd(""), &outcome(None, false)),
            SlashAnswer::Ephemeral
        );
        // A custom template stays public for cross-channel confirmations.
        assert_eq!(
            slash_answer(&say_cmd("✅ Done."), &outcome(None, false)),
            SlashAnswer::Public
        );
        // An inline behavior reply stays public.
        assert_eq!(
            slash_answer(&say_cmd(""), &outcome(Some("hi"), false)),
            SlashAnswer::Public
        );
    }

    struct StuckDiscordWrite {
        polled: std::sync::Arc<std::sync::atomic::AtomicBool>,
        dropped: std::sync::Arc<std::sync::atomic::AtomicBool>,
        started: std::sync::Arc<tokio::sync::Notify>,
    }

    impl StuckDiscordWrite {
        fn new() -> Self {
            Self {
                polled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
                dropped: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
                started: std::sync::Arc::new(tokio::sync::Notify::new()),
            }
        }
    }

    impl std::future::Future for StuckDiscordWrite {
        type Output = ();

        fn poll(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<()> {
            self.polled.store(true, std::sync::atomic::Ordering::SeqCst);
            self.started.notify_waiters();
            std::task::Poll::Pending
        }
    }

    impl Drop for StuckDiscordWrite {
        fn drop(&mut self) {
            self.dropped
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    async fn cutoff_cancels_pending_discord_write(
        activation: std::sync::Arc<crate::activation::Activation>,
    ) {
        let stuck = StuckDiscordWrite::new();
        let polled = std::sync::Arc::clone(&stuck.polled);
        let dropped = std::sync::Arc::clone(&stuck.dropped);
        let started = std::sync::Arc::clone(&stuck.started);
        let notified = started.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let race_activation = std::sync::Arc::clone(&activation);
        let task = tokio::spawn(async move {
            crate::discord::race_discord_call(&race_activation, stuck).await
        });
        tokio::select! {
            _ = tokio::time::sleep(std::time::Duration::from_secs(2)) => {
                panic!("the discord future must be polled while it is still pending");
            }
            _ = &mut notified => {}
        }
        assert!(polled.load(std::sync::atomic::Ordering::SeqCst));
        assert!(!dropped.load(std::sync::atomic::Ordering::SeqCst));
        activation.cut_off();
        let raced = tokio::time::timeout(std::time::Duration::from_secs(2), task)
            .await
            .expect("cutoff must cancel the discord future")
            .unwrap();
        assert!(matches!(raced, crate::discord::DiscordCall::Cancelled));
        assert!(
            dropped.load(std::sync::atomic::Ordering::SeqCst),
            "dropping the future is the cancellation"
        );
    }

    #[tokio::test]
    async fn respond_suppresses_reply_when_cutoff_wins_during_await() {
        let activation = std::sync::Arc::new(crate::activation::Activation::new());
        activation.mark_lock_held(true);
        cutoff_cancels_pending_discord_write(std::sync::Arc::clone(&activation)).await;
        let http = serenity::http::HttpBuilder::new("fixture")
            .application_id(serenity::model::id::ApplicationId::new(1))
            .ratelimiter_disabled(true)
            .build();
        assert_eq!(
            raced_slash_create_message(
                &activation,
                &http,
                serenity::model::id::InteractionId::new(1),
                "token",
                "error: writer lease is not held",
                true,
                false,
            )
            .await,
            RacedWrite::Cutoff
        );
    }

    #[tokio::test]
    async fn send_outcome_suppresses_reply_when_cutoff_wins_during_await() {
        let fixture = CommandTestFixture::new();
        let app = &fixture.app;
        app.activation.mark_lock_held(true);
        cutoff_cancels_pending_discord_write(std::sync::Arc::clone(&app.activation)).await;
        let http = serenity::http::HttpBuilder::new("fixture")
            .application_id(serenity::model::id::ApplicationId::new(1))
            .ratelimiter_disabled(true)
            .build();
        assert_eq!(
            raced_channel_say(app, ChannelId::new(1), &http, 10, "pong".into()).await,
            RacedWrite::Cutoff
        );
    }

    #[tokio::test]
    async fn slash_success_suppresses_reply_when_cutoff_wins_during_await() {
        let activation = std::sync::Arc::new(crate::activation::Activation::new());
        activation.mark_lock_held(true);
        cutoff_cancels_pending_discord_write(std::sync::Arc::clone(&activation)).await;
        let http = serenity::http::HttpBuilder::new("fixture")
            .application_id(serenity::model::id::ApplicationId::new(1))
            .ratelimiter_disabled(true)
            .build();
        assert_eq!(
            raced_slash_edit(&activation, &http, "token", "pong", false).await,
            RacedWrite::Cutoff,
            "deferred slash success edits must be cancellable at cutoff"
        );
    }

    async fn discord_rejecting_proxy() -> (
        serenity::http::Http,
        Arc<std::sync::atomic::AtomicUsize>,
        tokio::task::JoinHandle<()>,
    ) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        let server = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut request = Vec::new();
                loop {
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    request.extend_from_slice(&buf[..n]);
                    if request.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                counter.fetch_add(1, Ordering::SeqCst);
                let body = r#"{"code":50013,"message":"fixture"}"#;
                let response = format!(
                    "HTTP/1.1 403 Forbidden\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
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
        (http, calls, server)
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
            let path =
                std::env::temp_dir().join(format!("cmd_test_{:032x}", rand::random::<u128>()));
            std::fs::create_dir(&path).unwrap();
            let directory = CommandTestDirectory(path);
            let db = db::Db::open(&directory.0.join("core.db"), 2).unwrap();
            let app = BotState::new(Default::default(), db).unwrap();
            Self {
                app,
                _directory: directory,
            }
        }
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

    #[tokio::test]
    async fn send_outcome_still_logs_when_confirmation_send_fails() {
        use std::sync::atomic::Ordering;
        let (http, calls, server) = discord_rejecting_proxy().await;
        let fixture = CommandTestFixture::new();
        let app = &fixture.app;
        app.activation.mark_lock_held(true);
        db::upsert_log_channel(&app.db, 1, "mod_action", 99)
            .await
            .unwrap();
        let cache = serenity::cache::Cache::default();
        let http = Arc::new(http);
        let mut cmd = say_cmd("ok");
        cmd.log_event = "mod_action".into();
        send_outcome(
            app,
            http.as_ref(),
            &cache,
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
            calls.load(Ordering::SeqCst) >= 2,
            "a failed confirmation must not skip the configured command log"
        );
        server.abort();
    }

    #[tokio::test]
    async fn slash_success_still_logs_when_confirmation_edit_fails() {
        use std::sync::atomic::Ordering;
        let (http, calls, server) = discord_rejecting_proxy().await;
        let fixture = CommandTestFixture::new();
        let app = &fixture.app;
        app.activation.mark_lock_held(true);
        db::upsert_log_channel(&app.db, 1, "mod_action", 99)
            .await
            .unwrap();
        let cache = serenity::cache::Cache::default();
        let http = Arc::new(http);
        let mut cmd = say_cmd("ok");
        cmd.log_event = "mod_action".into();
        let slash = SlashCtx {
            id: serenity::model::id::InteractionId::new(1),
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
            http.as_ref(),
            &slash,
            SlashResponseState::DeferredPublic,
            &cmd,
            &outcome,
            None,
        )
        .await;
        assert_ne!(write, RacedWrite::Cutoff);
        if write != RacedWrite::Cutoff {
            log_outcome(
                app,
                http.as_ref(),
                &cache,
                OutcomeContext {
                    cmd: &cmd,
                    guild_id: slash.guild_id,
                    channel_id: slash.channel_id,
                    actor_id: slash.actor,
                },
                outcome,
            )
            .await;
        }
        assert!(
            calls.load(Ordering::SeqCst) >= 2,
            "a failed slash confirmation must not skip the configured command log"
        );
        server.abort();
    }

    #[tokio::test]
    async fn handle_prefix_unknown_command_reply_suppressed_when_cutoff_wins_during_await() {
        use tokio::io::AsyncReadExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let connected = Arc::new(tokio::sync::Notify::new());
        let flag = Arc::clone(&connected);
        let server = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                flag.notify_one();
                let mut buf = [0u8; 1024];
                while stream.read(&mut buf).await.unwrap_or(0) > 0 {}
            }
        });
        let http = serenity::http::HttpBuilder::new("fixture")
            .proxy(format!("http://{address}"))
            .application_id(serenity::model::id::ApplicationId::new(1))
            .ratelimiter_disabled(true)
            .build();
        let fixture = Arc::new(CommandTestFixture::new());
        let app = &fixture.app;
        app.activation.mark_lock_held(true);
        let http = Arc::new(http);
        let task = tokio::spawn({
            let fixture = Arc::clone(&fixture);
            let http = Arc::clone(&http);
            async move {
                prefix_unknown_command_reply(
                    &fixture.app,
                    ChannelId::new(20),
                    http.as_ref(),
                    10,
                    UnknownCommandInput {
                        name: "nosuch",
                        prefix: "!",
                        raw_args: "",
                        body: "nosuch",
                    },
                )
                .await
            }
        });
        tokio::time::timeout(
            std::time::Duration::from_millis(2_500),
            connected.notified(),
        )
        .await
        .expect("the unknown-command reply must reach Discord before the cutoff");
        app.activation.cut_off();
        tokio::time::timeout(std::time::Duration::from_secs(2), task)
            .await
            .expect("cutoff must cancel the unknown-command reply without waiting for REST timeout")
            .unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn raced_channel_say_skips_after_permanent_channel_failure() {
        use std::sync::atomic::Ordering;
        let (http, calls, server) = discord_rejecting_proxy().await;
        let fixture = CommandTestFixture::new();
        let app = &fixture.app;
        app.activation.mark_lock_held(true);
        raced_channel_say(app, ChannelId::new(30), &http, 10, "hello".into()).await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        raced_channel_say(app, ChannelId::new(30), &http, 10, "hello".into()).await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "remembered 403 must not issue another REST call"
        );
        app.invalidate_configs();
        raced_channel_say(app, ChannelId::new(30), &http, 10, "hello".into()).await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "config invalidation must clear remembered channel failures"
        );
        server.abort();
    }

    #[tokio::test]
    async fn oversized_prefix_reply_does_not_block_valid_follow_up() {
        use std::sync::atomic::Ordering;
        let (http, calls, server) = discord_rejecting_proxy().await;
        let fixture = CommandTestFixture::new();
        let app = &fixture.app;
        app.activation.mark_lock_held(true);
        raced_channel_say(app, ChannelId::new(40), &http, 10, "x".repeat(2001)).await;
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        raced_channel_say(app, ChannelId::new(40), &http, 10, "hello".into()).await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "payload validation failures must not park the channel"
        );
        server.abort();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn prefix_check_logs_no_message_content() {
        use std::io::Write;

        #[derive(Clone)]
        struct Capture(Arc<parking_lot::Mutex<Vec<u8>>>);
        impl Write for Capture {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let output = Capture(Arc::new(parking_lot::Mutex::new(Vec::new())));
        let writer = output.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .without_time()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        let fixture = CommandTestFixture::new();
        let app = &fixture.app;
        let cfg = Arc::new(CachedGuildConfig {
            version: 1,
            durable_version: 1,
            loaded_at: app.start,
            settings: crate::types::GuildSettings {
                prefix: "!".into(),
                ..Default::default()
            },
            rules: Default::default(),
            commands: Default::default(),
            templates: Default::default(),
            log_channels: Default::default(),
            known_bad_hashes: Default::default(),
            known_spam: Default::default(),
            log_filters: Default::default(),
            regexes: crate::state::BadwordMatcher::default(),
            custom_words: Default::default(),
            custom_patterns: Default::default(),
        });
        let mut msg = serenity::model::channel::Message::default();
        msg.content = "SENTINEL_PRIVATE_MESSAGE".into();
        msg.guild_id = Some(GuildId::new(10));
        msg.author.id = UserId::new(2);
        let result = handle_prefix(
            app,
            &serenity::http::Http::new("unused"),
            &serenity::cache::Cache::default(),
            cfg,
            &msg,
            None,
        )
        .await
        .unwrap();
        assert!(!result);
        let logs = String::from_utf8(output.0.lock().clone()).unwrap();
        assert!(
            logs.contains("prefix check"),
            "must exercise the diagnostic"
        );
        assert!(!logs.contains("SENTINEL_PRIVATE_MESSAGE"));
    }

    #[test]
    fn prefix_check_logs_survive_concurrent_registration() {
        use std::io::Write;
        use std::sync::Barrier;
        use std::thread;

        #[derive(Clone)]
        struct Capture(Arc<parking_lot::Mutex<Vec<u8>>>);
        impl Write for Capture {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        const WORKERS: usize = 8;
        const ROUNDS: usize = 50;
        let barrier = Arc::new(Barrier::new(WORKERS + 1));
        let fixture = Arc::new(CommandTestFixture::new());
        let cfg = Arc::new(CachedGuildConfig {
            version: 1,
            durable_version: 1,
            loaded_at: fixture.app.start,
            settings: crate::types::GuildSettings {
                prefix: "!".into(),
                ..Default::default()
            },
            rules: Default::default(),
            commands: Default::default(),
            templates: Default::default(),
            log_channels: Default::default(),
            known_bad_hashes: Default::default(),
            known_spam: Default::default(),
            log_filters: Default::default(),
            regexes: crate::state::BadwordMatcher::default(),
            custom_words: Default::default(),
            custom_patterns: Default::default(),
        });
        let mut workers = Vec::with_capacity(WORKERS);
        for _ in 0..WORKERS {
            let barrier = Arc::clone(&barrier);
            let fixture = Arc::clone(&fixture);
            let cfg = Arc::clone(&cfg);
            workers.push(thread::spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .build()
                    .unwrap();
                barrier.wait();
                runtime.block_on(async move {
                    for _ in 0..ROUNDS {
                        let mut msg = serenity::model::channel::Message::default();
                        msg.content = "parallel-prefix".into();
                        msg.guild_id = Some(GuildId::new(10));
                        msg.author.id = UserId::new(3);
                        handle_prefix(
                            &fixture.app,
                            &serenity::http::Http::new("unused"),
                            &serenity::cache::Cache::default(),
                            Arc::clone(&cfg),
                            &msg,
                            None,
                        )
                        .await
                        .unwrap();
                    }
                });
            }));
        }
        barrier.wait();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            let output = Capture(Arc::new(parking_lot::Mutex::new(Vec::new())));
            let writer = output.clone();
            let subscriber = tracing_subscriber::fmt()
                .with_max_level(tracing::Level::DEBUG)
                .without_time()
                .with_ansi(false)
                .with_writer(move || writer.clone())
                .finish();
            let _guard = tracing::subscriber::set_default(subscriber);
            for round in 0..ROUNDS {
                output.0.lock().clear();
                let mut msg = serenity::model::channel::Message::default();
                msg.content = "SENTINEL_PRIVATE_MESSAGE".into();
                msg.guild_id = Some(GuildId::new(10));
                msg.author.id = UserId::new(2);
                let result = handle_prefix(
                    &fixture.app,
                    &serenity::http::Http::new("unused"),
                    &serenity::cache::Cache::default(),
                    Arc::clone(&cfg),
                    &msg,
                    None,
                )
                .await
                .unwrap();
                assert!(!result);
                let logs = String::from_utf8(output.0.lock().clone()).unwrap();
                assert!(
                    logs.contains("prefix check"),
                    "round {round} missed the diagnostic"
                );
                assert!(
                    !logs.contains("SENTINEL_PRIVATE_MESSAGE"),
                    "round {round} logged message content"
                );
            }
        });
        for worker in workers {
            worker.join().unwrap();
        }
    }

    #[tokio::test]
    async fn handle_prefix_unknown_command_uses_raced_channel_say() {
        use crate::state::CachedGuildConfig;
        use crate::types::GuildSettings;
        use serenity::model::channel::Message;
        use serenity::model::user::User;
        use std::collections::HashMap;
        use std::sync::atomic::Ordering;

        let (http, calls, server) = discord_rejecting_proxy().await;
        let fixture = CommandTestFixture::new();
        let app = &fixture.app;
        app.activation.mark_lock_held(true);
        let cache = serenity::cache::Cache::default();
        let settings = GuildSettings {
            prefix: "!".into(),
            ..Default::default()
        };
        let cfg = Arc::new(CachedGuildConfig {
            version: 1,
            durable_version: 1,
            loaded_at: app.start,
            settings,
            rules: HashMap::new(),
            commands: HashMap::new(),
            templates: HashMap::new(),
            log_channels: HashMap::new(),
            known_bad_hashes: Default::default(),
            known_spam: Default::default(),
            log_filters: HashMap::new(),
            regexes: crate::state::BadwordMatcher::default(),
            custom_words: Default::default(),
            custom_patterns: HashMap::new(),
        });
        let mut author = User::default();
        author.id = UserId::new(2);
        let mut msg = Message::default();
        msg.content = "!nosuch".into();
        msg.guild_id = Some(GuildId::new(10));
        msg.channel_id = ChannelId::new(20);
        msg.author = author;
        let http = Arc::new(http);
        let result = handle_prefix(app, http.as_ref(), &cache, cfg, &msg, None)
            .await
            .expect("prefix dispatch should complete");
        assert!(!result);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "unknown-command feedback must attempt exactly one raced channel send"
        );
        server.abort();
    }
}
