//! Discord gateway event handlers: basic member/message reports,
//! automod pipeline, and command dispatch.

use serenity::async_trait;
use serenity::client::{Context, EventHandler};
use serenity::gateway::ActivityData;
use serenity::http::{LightMethod, RatelimitInfo};
use serenity::model::channel::{GuildChannel, Message, PartialGuildChannel};
use serenity::model::event::{GuildMemberUpdateEvent, MessageUpdateEvent, ResumedEvent};
use serenity::model::gateway::Ready;
use serenity::model::guild::{Guild, Member, PartialGuild, Role, UnavailableGuild};
use serenity::model::id::{GuildId, MessageId, RoleId};
use serenity::model::prelude::{ChannelId, User};
use serenity::model::voice::VoiceState;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::automod::{MsgCtx, execute_pending};
use crate::commands;
use crate::db;
use crate::logging;
use crate::state::BotState;
use crate::templates;

pub struct Handler {
    pub app: Arc<BotState>,
}

impl Handler {
    fn app(&self) -> &Arc<BotState> {
        &self.app
    }

    fn observe_spam_message_delete(&self, guild: GuildId, channel: ChannelId, message: MessageId) {
        self.app
            .image_spam
            .deleted(guild.get(), channel.get(), message.get());
        self.app
            .text_spam
            .deleted(guild.get(), channel.get(), message.get());
    }

    // Serenity spawns this hook and does not await it before sleeping. The sleep
    // covers both a real provider throttle and a pre-emptive empty bucket. This
    // function awaits one pacing write attempt before it returns; the log sender
    // only schedules the coalesced persist task. A late commit cannot shorten
    // `request_after_ms` because the SQL keeps the max.
    pub(crate) async fn record_rate_limit_wait(&self, wait: RateLimitWait) {
        apply_rate_limit_wait(&self.app, wait).await;
    }
}

#[cfg(test)]
tokio::task_local! {
    static MEMBER_SYNC_FIXTURE_NOW_MS: i64;
}

/// Runs `future` with a fixed wall clock for member-sync rate-limit deadlines.
#[cfg(test)]
pub(crate) async fn with_member_sync_fixture_now<F>(now_ms: i64, future: F) -> F::Output
where
    F: std::future::Future,
{
    MEMBER_SYNC_FIXTURE_NOW_MS.scope(now_ms, future).await
}

pub(crate) fn member_sync_now_ms() -> i64 {
    #[cfg(test)]
    if let Ok(now) = MEMBER_SYNC_FIXTURE_NOW_MS.try_with(|now| *now) {
        return now;
    }
    chrono::Utc::now().timestamp_millis()
}

pub(crate) fn observe_member_sync_rate_limit_wait(app: &Arc<BotState>, wait: RateLimitWait) {
    let _logged = note_rate_limit_wait(app, &wait, Instant::now());
    if !member_sync_rate_limit_route(wait.global, &redact_rate_limit_path(&wait.path)) {
        return;
    }
    let deadline = member_sync_deadline_ms(member_sync_now_ms(), wait.timeout);
    app.arm_member_sync_rate_limit(deadline);
    app.ensure_member_sync_rate_limit_persist_task();
}

pub(crate) async fn apply_rate_limit_wait(app: &Arc<BotState>, wait: RateLimitWait) {
    observe_member_sync_rate_limit_wait(app, wait);
    app.persist_pending_member_sync_rate_limit().await;
}

#[derive(Clone)]
pub(crate) struct RateLimitWait {
    pub timeout: Duration,
    pub method: LightMethod,
    pub path: String,
    pub global: bool,
}

/// A ban, kick, or timeout suppresses the prefix command once it enters the
/// live path, even if a later execution guard skips the penalty.
fn automod_stops_prefix_commands(entered_live_path: bool, action: &str) -> bool {
    entered_live_path && matches!(action, "ban" | "kick" | "timeout")
}

pub(crate) fn member_sync_deadline_ms(now_ms: i64, timeout: Duration) -> i64 {
    now_ms.saturating_add(timeout.as_millis().min(i64::MAX as u128) as i64)
}

pub(crate) fn member_sync_rate_limit_route(global: bool, path: &str) -> bool {
    global || path.contains("/members") || path.contains("/bans") || path.contains("/audit-logs")
}

fn scrub_rate_limit_query(query: &str, token: &str) -> String {
    query
        .split('&')
        .map(|piece| {
            if let Some((key, value)) = piece.split_once('=') {
                let value = if value == token { "{token}" } else { value };
                format!("{key}={value}")
            } else if piece == token {
                "{token}".to_string()
            } else {
                piece.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("&")
}

pub(crate) fn redact_rate_limit_path(path: &str) -> String {
    let (route_plus_query, fragment_opt) = match path.split_once('#') {
        Some((route_plus_query, fragment)) => (route_plus_query, Some(fragment)),
        None => (path, None),
    };
    let (route, query_opt) = match route_plus_query.split_once('?') {
        Some((route, query)) => (route, Some(query)),
        None => (route_plus_query, None),
    };

    let (origin, path_part) = if let Some(rest) = route.strip_prefix("https://") {
        match rest.find('/') {
            Some(slash_idx) => (
                route[..8 + slash_idx].to_string(),
                route[8 + slash_idx..].to_string(),
            ),
            None => return path.to_string(),
        }
    } else if let Some(rest) = route.strip_prefix("http://") {
        match rest.find('/') {
            Some(slash_idx) => (
                route[..7 + slash_idx].to_string(),
                route[7 + slash_idx..].to_string(),
            ),
            None => return path.to_string(),
        }
    } else {
        (String::new(), route.to_string())
    };

    if !path_part.starts_with('/') {
        return path.to_string();
    }

    let segments: Vec<&str> = path_part.split('/').collect();
    let mut token_segment_idx: Option<usize> = None;
    let mut original_token: Option<&str> = None;
    let mut idx = 0;
    while idx < segments.len() {
        if segments[idx] == "webhooks" {
            let candidate = idx + 2;
            if candidate < segments.len() && !segments[candidate].is_empty() {
                token_segment_idx = Some(candidate);
                original_token = Some(segments[candidate]);
                break;
            }
        } else if segments[idx] == "interactions" {
            let token_candidate = idx + 2;
            let callback_candidate = idx + 3;
            if callback_candidate < segments.len()
                && segments[callback_candidate] == "callback"
                && token_candidate < segments.len()
                && !segments[token_candidate].is_empty()
            {
                token_segment_idx = Some(token_candidate);
                original_token = Some(segments[token_candidate]);
                break;
            }
        }
        idx += 1;
    }

    let (Some(token_segment_idx), Some(token)) = (token_segment_idx, original_token) else {
        return path.to_string();
    };

    let mut redacted_segments = segments;
    redacted_segments[token_segment_idx] = "{token}";
    let redacted_path = redacted_segments.join("/");

    let mut result = format!("{origin}{redacted_path}");
    if let Some(query) = query_opt {
        result.push('?');
        result.push_str(&scrub_rate_limit_query(query, token));
    }
    if let Some(fragment) = fragment_opt {
        result.push('#');
        if fragment == token {
            result.push_str("{token}");
        } else {
            result.push_str(fragment);
        }
    }
    result
}

pub(crate) fn rate_limit_throttle_key(
    method: LightMethod,
    global: bool,
    redacted_path: &str,
) -> String {
    let scope = if global { "global" } else { "route" };
    format!(
        "{method:?} {scope} {}",
        normalize_rate_limit_route(redacted_path)
    )
}

fn normalize_rate_limit_route(path: &str) -> String {
    let without_fragment = path.split_once('#').map(|(head, _)| head).unwrap_or(path);
    let route = without_fragment
        .split_once('?')
        .map(|(head, _)| head)
        .unwrap_or(without_fragment);
    let mut out = String::with_capacity(route.len());
    for (index, segment) in route.split('/').enumerate() {
        if index > 0 {
            out.push('/');
        }
        if !segment.is_empty() && segment.bytes().all(|byte| byte.is_ascii_digit()) {
            out.push_str("{id}");
        } else {
            out.push_str(segment);
        }
    }
    out
}

pub(crate) fn note_rate_limit_wait(
    app: &crate::state::BotState,
    wait: &RateLimitWait,
    now: Instant,
) -> bool {
    let path = redact_rate_limit_path(&wait.path);
    let key = rate_limit_throttle_key(wait.method, wait.global, &path);
    let mut waits = app.rate_limit_waits.lock();
    if !waits.admit(key, now) {
        return false;
    }
    tracing::warn!(
        method = ?wait.method,
        path = %path,
        global = wait.global,
        timeout_ms = u64::try_from(wait.timeout.as_millis()).unwrap_or(u64::MAX),
        "rate-limit wait"
    );
    true
}

fn role_sets_differ(a: &[RoleId], b: &[RoleId]) -> bool {
    if a == b {
        return false;
    }
    if a.len() <= 16 && b.len() <= 16 {
        return a.iter().any(|role| !b.contains(role)) || b.iter().any(|role| !a.contains(role));
    }
    let before: std::collections::HashSet<RoleId> = a.iter().copied().collect();
    let after: std::collections::HashSet<RoleId> = b.iter().copied().collect();
    before != after
}

pub(crate) fn clear_remembered_if_bot_roles_changed(
    app: &BotState,
    guild_id: u64,
    bot_user_id: serenity::model::id::UserId,
    member_user_id: serenity::model::id::UserId,
    old_roles: Option<&[RoleId]>,
    new_roles: &[RoleId],
) {
    if member_user_id != bot_user_id {
        return;
    }
    let changed = match old_roles {
        None => !new_roles.is_empty(),
        Some(old_roles) => role_sets_differ(old_roles, new_roles),
    };
    if changed {
        app.remembered_discord_targets.clear_guild(guild_id);
    }
}

/// Whether a member update can change their WebUI access: their role set
/// changed, or the previous roles are unknown.
fn member_roles_may_have_changed(old: Option<&Member>, roles: &[RoleId]) -> bool {
    old.is_none_or(|old| role_sets_differ(&old.roles, roles))
}

pub(crate) fn clear_remembered_if_subject_roles_changed(
    app: &BotState,
    guild_id: u64,
    user_id: u64,
    old_roles: Option<&[RoleId]>,
    new_roles: &[RoleId],
) {
    let roles_changed = old_roles.is_none_or(|old_roles| role_sets_differ(old_roles, new_roles));
    if roles_changed {
        app.remembered_discord_targets
            .clear_member_moderation_rejections(guild_id, user_id);
    }
}

async fn emit_activity(
    app: &Arc<BotState>,
    ctx: &Context,
    guild_id: GuildId,
    reports: Vec<crate::activity_log::ActivityReport>,
) {
    if guild_id.get() == 0 {
        return;
    }
    for report in reports {
        logging::emit(app, ctx, guild_id, report.event, report.vars).await;
    }
}

fn log_message_diagnostic(msg: &Message, guild_id: GuildId) {
    tracing::debug!(
        "message {} in guild {} channel {}: {} bytes, {} attachments",
        msg.id,
        guild_id,
        msg.channel_id,
        msg.content.len(),
        msg.attachments.len()
    );
}

fn user_display(member: &Member) -> String {
    member.display_name().to_string()
}

fn audit_case_action(
    action: serenity::model::guild::audit_log::Action,
) -> Option<crate::db::guild_data::CaseAction> {
    use serenity::model::guild::audit_log::{Action, MemberAction};
    match action {
        Action::Member(MemberAction::Kick) => Some(crate::db::guild_data::CaseAction::Kick),
        Action::Member(MemberAction::BanAdd) => Some(crate::db::guild_data::CaseAction::Ban),
        Action::Member(MemberAction::BanRemove) => Some(crate::db::guild_data::CaseAction::Unban),
        _ => None,
    }
}

pub(crate) fn record_unresolved_gateway_observation(suppressed_by_owned_action: bool) -> bool {
    // Directory state is only a snapshot. Equal saved state does not identify
    // this delivered action after a missed opposite Gateway event, so recording
    // depends only on whether this delivery is the bot's own suppressed echo.
    !suppressed_by_owned_action
}

/// Audit attribution belongs only to the row this delivery inserted.
/// An existing bot row keeps the actor and reason the command already stored.
fn gateway_ban_row_to_attribute(write: db::GatewayBanWrite) -> Option<i64> {
    match write {
        db::GatewayBanWrite::Recorded { row_id } => Some(row_id),
        db::GatewayBanWrite::OwnedByBot { .. } | db::GatewayBanWrite::Existing { .. } => None,
    }
}

pub(crate) fn gateway_ban_audit_permit<'a>(
    app: &'a BotState,
    observation: &logging::MemberAuditObservation,
) -> Option<tokio::sync::SemaphorePermit<'a>> {
    // Even without a writable row or report, a successful claim can disambiguate
    // the next ban. Leave observations that cannot claim anything unresolved.
    if !app.member_audits.can_claim_eagerly(observation) {
        return None;
    }
    app.log_delivery_slots.try_acquire().ok()
}

// Apply display attribution and emit the report after the eager lookup.
#[tracing::instrument(
    name = "bot.gateway.finish_ban",
    skip_all,
    fields(guild_id = guild_id.get(), target_user_id = banned_user.id.get())
)]
pub(crate) async fn finish_gateway_ban(
    app: &Arc<BotState>,
    sink: &impl logging::LogDelivery,
    guild_id: GuildId,
    banned_user: &User,
    extra: BTreeMap<String, String>,
    observation: Option<logging::MemberAuditObservation>,
    write: Option<(db::GuildEnrollment, db::GatewayBanWrite)>,
) {
    let ban_row = write.and_then(|(enrollment, write)| {
        gateway_ban_row_to_attribute(write).map(|row_id| (enrollment, row_id))
    });
    if let Some((enrollment, row_id)) = ban_row.as_ref()
        && let Some(moderator_id) = extra.get("actor_id").and_then(|id| id.parse::<i64>().ok())
    {
        let _ = db::attribute_enrolled_ban(
            &app.db,
            Some(enrollment.clone()),
            *row_id,
            banned_user.id.get() as i64,
            moderator_id,
            extra.get("actor_name").map(String::as_str),
            extra
                .get("reason")
                .map(String::as_str)
                .unwrap_or("No reason provided"),
        )
        .await;
    }
    let (_, late_audit) = logging::emit_member_event_to(
        app,
        sink,
        guild_id,
        "member_ban",
        banned_user,
        extra,
        observation,
    )
    .await;
    // If the audit entry appeared during the report's bounded retry, keep
    // the displayed ban row consistent with the report that used it.
    if let (Some((enrollment, row_id)), Some(context)) = (ban_row, late_audit) {
        let moderator_id = context
            .get("actor_id")
            .and_then(|id| id.parse::<i64>().ok());
        if let Some(moderator_id) = moderator_id {
            let _ = db::attribute_enrolled_ban(
                &app.db,
                Some(enrollment),
                row_id,
                banned_user.id.get() as i64,
                moderator_id,
                context.get("actor_name").map(String::as_str),
                context
                    .get("reason")
                    .map(String::as_str)
                    .unwrap_or("No reason provided"),
            )
            .await;
        }
    }
}

#[tracing::instrument(
    name = "bot.gateway.persist_ban_observation",
    skip_all,
    fields(
        guild_id = enrollment.as_ref().map(|e| e.guild_id),
        target_user_id = user,
        owned_by_bot = owned_by_bot,
    )
)]
pub(crate) async fn persist_gateway_ban_observation(
    app: &BotState,
    enrollment: Option<db::GuildEnrollment>,
    user: u64,
    mut in_flight: crate::state::GatewayBanObservation,
    owned_by_bot: bool,
    write: impl std::future::Future<Output = anyhow::Result<db::GatewayBanWrite>> + Send + 'static,
) -> anyhow::Result<db::GatewayBanWrite> {
    let observed_at_ms = in_flight.observed.timestamp_millis();
    // Cancellation must retry with this captured membership, never a later one.
    in_flight.enrollment = enrollment.clone();
    // Keep the write future and its observation in one task. Cancelling the
    // gateway callback must not discard a result that SQL may already commit.
    let persistence = tokio::spawn(async move {
        let result = write.await;
        in_flight.finish().await;
        result
    });
    let result = persistence
        .await
        .map_err(|error| anyhow::anyhow!("gateway ban persistence task failed: {error}"))?;
    // finish retries queued audits independently of this callback's lifetime.
    if !owned_by_bot && let Ok(db::GatewayBanWrite::Existing { row_id }) = result {
        // Another audit callback may already have split and acknowledged this
        // observation. Resolve persisted lineage/time, not the last queue entry
        // or whichever ban happens to be active now.
        match db::gateway_ban_split_for_observation(
            &app.db,
            enrollment,
            user as i64,
            row_id,
            observed_at_ms,
        )
        .await
        {
            Ok(Some(row_id)) => return Ok(db::GatewayBanWrite::Recorded { row_id }),
            Ok(None) => {}
            Err(error) => tracing::warn!("gateway ban split lookup failed: {error:#}"),
        }
    }
    result
}

// Enqueue and reconcile with the enrollment captured by this audit callback.
#[tracing::instrument(
    name = "bot.gateway.reconcile_ban_audit",
    skip_all,
    fields(guild_id = guild, target_user_id = user, entry_id = entry_id)
)]
pub(crate) async fn reconcile_received_gateway_ban_audit(
    app: &Arc<BotState>,
    enrollment: Option<db::GuildEnrollment>,
    guild: u64,
    user: u64,
    entry_id: i64,
    attribution: db::GatewayBanAuditAttribution,
) -> bool {
    app.queue_attributed_gateway_manual_ban_audit_entry(guild, user, entry_id, attribution);
    let app = Arc::clone(app);
    let reconcile = tokio::spawn(async move {
        let matched = app
            .reconcile_gateway_manual_ban_audit_entry(enrollment, guild, user, entry_id)
            .await?;
        if matched {
            app.drop_gateway_manual_ban_audit_entry(guild, user, entry_id);
        }
        Ok::<_, anyhow::Error>(matched)
    });
    match reconcile.await {
        Ok(Ok(matched)) => matched,
        Ok(Err(error)) => {
            tracing::warn!("gateway manual ban audit reconcile deferred: {error:#}");
            false
        }
        Err(error) => {
            tracing::warn!("gateway manual ban audit task failed: {error:#}");
            false
        }
    }
}

#[cfg(test)]
pub(crate) async fn reconcile_pending_gateway_ban_audits(
    app: &BotState,
    enrollment: Option<db::GuildEnrollment>,
    guild: u64,
    user: u64,
) {
    let entries = app.pending_gateway_manual_ban_audit_entries(guild, user);
    reconcile_gateway_ban_audits(app, enrollment, guild, user, entries).await;
}

// Pending entries survive transient SQL errors and duplicate audit deliveries.
// Successful reconciliation (including an already persisted ID) is the only ack.
pub(crate) async fn reconcile_gateway_ban_audits(
    app: &BotState,
    enrollment: Option<db::GuildEnrollment>,
    guild: u64,
    user: u64,
    entries: Vec<i64>,
) {
    for entry_id in entries {
        match app
            .reconcile_gateway_manual_ban_audit_entry(enrollment.clone(), guild, user, entry_id)
            .await
        {
            Ok(true) => app.drop_gateway_manual_ban_audit_entry(guild, user, entry_id),
            Ok(false) => {}
            Err(error) => tracing::warn!("gateway manual ban audit reconcile failed: {error:#}"),
        }
    }
}

/// Member-directory precheck for a gateway ban must finish before the ban observation write.
pub(crate) async fn gateway_ban_directory_precheck_then_observe(
    app: &Arc<BotState>,
    guild_id: u64,
    user: &User,
    observed_at_ms: i64,
) -> bool {
    let member_was_banned =
        match crate::member_directory::member_directory_shows_banned(app, guild_id, user.id.get())
            .await
        {
            Some(was_banned) => was_banned,
            None => {
                tracing::warn!(
                    guild_id,
                    user_id = user.id.get(),
                    "ban mirror precheck unavailable; assuming still banned"
                );
                true
            }
        };
    crate::member_directory::observe_ban(app, guild_id, user, observed_at_ms).await;
    member_was_banned
}

fn departure_joined_at_ms(
    decision: Option<&crate::db::guild_data::MemberDepartureDecision>,
    payload_joined_at_ms: Option<i64>,
    observed_joined_at_ms: Option<i64>,
) -> Option<i64> {
    match decision {
        Some(crate::db::guild_data::MemberDepartureDecision::NeedsVerification) => None,
        Some(crate::db::guild_data::MemberDepartureDecision::Applied(departure)) => {
            // A successful persistence decision is authoritative, including unknown stays.
            departure
                .as_ref()
                .and_then(|departure| departure.joined_at_ms)
        }
        None => payload_joined_at_ms.or(observed_joined_at_ms),
    }
}

fn select_update_authors(
    event: &MessageUpdateEvent,
    text_author: impl FnOnce(u64, u64, u64) -> Option<u64>,
    image_author: impl FnOnce(u64, u64, u64) -> Option<u64>,
    snippet_identity: impl FnOnce(u64, u64, u64) -> Option<(u64, bool)>,
) -> (Option<u64>, Option<u64>) {
    let Some(guild) = event.guild_id else {
        return (None, None);
    };
    let guild = guild.get();
    let channel = event.channel_id.get();
    let message = event.id.get();
    if let Some(author) = event
        .author
        .as_ref()
        .map(|user| user.id.get())
        .or_else(|| text_author(guild, channel, message))
        .or_else(|| image_author(guild, channel, message))
    {
        return (Some(author), Some(author));
    }
    let Some((author, webhook)) = snippet_identity(guild, channel, message) else {
        return (None, None);
    };
    // A cached author identifies a message for logging, but an untimestamped
    // refresh cannot turn an untracked old message into a new spam candidate.
    let update_author = (event.edited_timestamp.is_some() && !webhook).then_some(author);
    (Some(author), update_author)
}

pub(crate) struct UpdateObservation {
    pub author: Option<u64>,
    pub received: std::time::Instant,
    pub received_at: chrono::DateTime<chrono::Utc>,
}

/// Throttle for the "message content is empty" warning (missing intent).
static LAST_EMPTY_WARN: parking_lot::Mutex<Option<std::time::Instant>> =
    parking_lot::Mutex::new(None);

/// Without the Message Content intent, Discord blanks the content, embeds,
/// attachments, components and poll of other users' guild messages.
/// Attachment-, sticker- or embed-only posts, system messages and bot or
/// webhook messages can have empty content even with the intent, so only an
/// ordinary user message with nothing at all points to a missing intent.
fn content_intent_looks_missing(msg: &Message) -> bool {
    use serenity::model::channel::MessageType;
    matches!(msg.kind, MessageType::Regular | MessageType::InlineReply)
        && !msg.author.bot
        && msg.webhook_id.is_none()
        && msg.content.is_empty()
        && msg.attachments.is_empty()
        && msg.embeds.is_empty()
        && msg.sticker_items.is_empty()
        && msg.components.is_empty()
        && msg.poll.is_none()
        && msg.message_snapshots.is_empty()
        && msg.activity.is_none()
}

fn warn_empty_content_once(msg: &Message, last_warn: &parking_lot::Mutex<Option<Instant>>) {
    if !content_intent_looks_missing(msg) {
        return;
    }
    let mut last = last_warn.lock();
    let now = std::time::Instant::now();
    if last
        .map(|t| now.duration_since(t) > std::time::Duration::from_secs(120))
        .unwrap_or(true)
    {
        *last = Some(now);
        tracing::warn!(
            "received messages with empty content. If commands/automod do not react, \
             enable the Server Members and Message Content intents in the Discord \
             developer portal (Bot -> Privileged Gateway Intents) and restart the bot."
        );
    }
}

#[async_trait]
impl EventHandler for Handler {
    async fn ratelimit(&self, data: RatelimitInfo) {
        crate::resources::rate_limit_wait(
            &format!("{:?}", data.method),
            &redact_rate_limit_path(&data.path),
            data.global,
        );
        self.record_rate_limit_wait(RateLimitWait {
            timeout: data.timeout,
            method: data.method,
            path: data.path,
            global: data.global,
        })
        .await;
    }

    async fn resume(&self, _ctx: Context, _event: ResumedEvent) {
        crate::resources::gateway_event("resume");
        if !self.app.activation.allows_rule_trigger() {
            return;
        }
        let _rule_hold = self.app.activation.hold_rule();
        self.app.snapshots.install_collector(&self.app, &_ctx);
        self.app.snapshots.gap();
    }

    async fn ready(&self, ctx: Context, ready: Ready) {
        crate::resources::gateway_event("ready");
        self.app.activation.note_discord_connected();
        self.app.activation.publish_process_ready();
        if !self.app.activation.allows_started_notice() {
            tracing::info!("discord connected before this bot was ready; not posting started");
            return;
        }
        self.app.note_shard_ready(ctx.shard_id.0);
        self.app.snapshots.install_collector(&self.app, &ctx);
        self.app.snapshots.gap();
        tracing::info!(
            "logged in as {} ({} guilds, shard {})",
            ready.user.name,
            ready.guilds.len(),
            ctx.shard_id
        );
        ctx.set_presence(
            Some(ActivityData::playing(&self.app.cfg.bot.status)),
            serenity::model::user::OnlineStatus::Online,
        );
        // The launcher must not accept a replacement before Discord has sent
        // Ready; constructing the client does not make commands available.
        if let Err(error) = jmodguard::mark_child_ready() {
            tracing::error!("failed to signal bot readiness: {error}");
        }

        // Per-shard startup: seed + sync each guild once.
        if !self
            .app
            .slash_synced
            .swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            let app = Arc::clone(self.app());
            let refresh_app = Arc::clone(&app);
            let refresh_cache = Arc::clone(&ctx.cache);
            tokio::spawn(async move {
                let mut interval = tokio::time::interval(std::time::Duration::from_secs(60));
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    interval.tick().await;
                    for guild in refresh_cache.guilds() {
                        refresh_app
                            .snapshots
                            .refresh_scope(&refresh_app, &refresh_cache, guild)
                            .await;
                    }
                }
            });
            let maintenance_app = Arc::clone(&app);
            tokio::spawn(async move {
                loop {
                    let delay = maintenance_app.snapshots.maintain(&maintenance_app).await;
                    tokio::time::sleep(delay).await;
                }
            });
            // Servers added before this release (or whose lookup failed)
            // resolve their adder in a paced pass; startup enrollments that
            // commit after this scan request another one from `guild_create`.
            // Ready-gateway context makes the audit lookups answerable.
            crate::guild_directory::request_backfill(&app, &ctx.http, ctx.cache.current_user().id);
            let startup = async move {
                let guild_ids: Vec<GuildId> = ctx.cache.guilds();
                tracing::info!(
                    "connected as {} — {} guilds; commands are live. If commands do not respond, \
                     verify the Server Members + Message Content intents in the developer portal \
                     and restart.",
                    ctx.cache.current_user().name,
                    guild_ids.len()
                );
                let post_started = if guild_ids.is_empty() {
                    false
                } else {
                    match jmodguard::launcher_child::claim_started_notice() {
                        Ok(claimed) => claimed,
                        Err(error) => {
                            tracing::warn!(
                                "startup notice marker unavailable; suppressing notice: {error}"
                            );
                            false
                        }
                    }
                };
                let mut failed = false;
                for gid in guild_ids {
                    // Joining/ready does not insert guild_settings — inheritance
                    // from global must remain unblocked until an operator sets
                    // an intentional override.
                    if !commands::sync_slash_commands(&app, &ctx, gid).await {
                        failed = true;
                    }
                    if post_started {
                        logging::emit_system_notice(
                            &app,
                            &ctx.http,
                            gid,
                            format!("Bot started (v{})", env!("CARGO_PKG_VERSION")),
                        )
                        .await;
                    }
                }
                if failed {
                    app.retry_slash_registry_version();
                }
                tracing::info!("startup slash sync complete");
            };
            self.app.spawn_startup_notice_task(startup).await;
        }
    }

    async fn guild_create(&self, ctx: Context, guild: Guild, is_new: Option<bool>) {
        crate::resources::gateway_event("guild_create");
        if !self.app.activation.allows_rule_trigger() {
            return;
        }
        let _rule_hold = self.app.activation.hold_rule();
        self.app.member_joins.clear_guild(guild.id.get());
        let app = Arc::clone(self.app());
        let gid = guild.id;
        match crate::enrollment_repair::observe_gateway_membership(
            &app.db,
            &app.tenant,
            gid.get(),
            guild.joined_at.timestamp_nanos_opt(),
            guild.unavailable,
            true,
        )
        .await
        {
            Ok(()) => {
                app.snapshots.refresh_scope(&app, &ctx.cache, gid).await;
                crate::cases::retry_deferred_discord_audit_links(&app, Some(gid.get())).await;
            }
            Err(error) => {
                tracing::warn!(
                    guild_id = gid.get(),
                    "guild membership observation deferred: {error:#}"
                );
            }
        }
        // Directory facts are display-only and never gate the observation above.
        // An unavailable-guild event carries partial metadata, so it neither
        // refreshes facts nor identifies a membership to attribute an adder to.
        if !guild.unavailable {
            let icon_hash = guild.icon.as_ref().map(|hash| hash.to_string());
            crate::guild_directory::record_guild_observation(
                &app,
                gid.get(),
                &guild.name,
                icon_hash.as_deref(),
                guild.member_count,
                crate::guild_directory::now_ns(),
            )
            .await;
            crate::server_names::refresh_from_cache(&app, &ctx, gid.get());
            if is_new.unwrap_or(false) {
                let bot_user_id = ctx.cache.current_user().id.get();
                let joined_at_ns = guild.joined_at.timestamp_nanos_opt().unwrap_or_default();
                crate::guild_directory::capture_fresh_join_adder(
                    &app,
                    &ctx.http,
                    gid.get(),
                    bot_user_id,
                    joined_at_ns,
                )
                .await;
            } else {
                // A membership already present at startup is not a fresh join,
                // and its enrollment may commit after the Ready-time scan has
                // passed it: ask the paced backfill to visit it.
                crate::guild_directory::request_backfill(
                    &app,
                    &ctx.http,
                    ctx.cache.current_user().id,
                );
            }
        }
        if is_new.unwrap_or(false) {
            tracing::info!("joined new guild {gid} ({})", guild.name);
        }
        // Rejoin permits another attempt for a parked guild, never for a bad token.
        app.reset_slash_guild_retry(gid.get());
        app.remembered_discord_targets.clear_guild(gid.get());
        // No guild_settings seed on join — global inheritance stays unblocked.
        if !commands::sync_slash_commands(&app, &ctx, gid).await {
            app.retry_slash_registry_version();
        }

        self.app.invalidate_member_sync_scope();
    }

    async fn guild_delete(&self, ctx: Context, incomplete: UnavailableGuild, full: Option<Guild>) {
        crate::resources::gateway_event("guild_delete");
        if !self.app.activation.allows_rule_trigger() {
            return;
        }
        let _rule_hold = self.app.activation.hold_rule();
        self.app.invalidate_member_sync_scope();
        if !incomplete.unavailable {
            self.app.forget_slash_guild(incomplete.id.get()).await;
        }
        self.app.snapshots.clear_guild(&ctx.cache, incomplete.id);
        self.app.member_joins.clear_guild(incomplete.id.get());
        self.app.image_spam.invalidate_guild(incomplete.id.get());
        self.app.recent_messages.forget_guild(incomplete.id.get());
        self.app.text_spam.invalidate_guild(incomplete.id.get());
        if incomplete.unavailable {
            crate::member_directory::mark_guild_gap(
                self.app(),
                incomplete.id.get(),
                "guild gateway unavailable",
            )
            .await;
        }
        let joined = full
            .filter(|guild| guild.id == incomplete.id)
            .and_then(|guild| guild.joined_at.timestamp_nanos_opt());
        if let Err(error) = crate::enrollment_repair::observe_gateway_membership(
            &self.app().db,
            &self.app().tenant,
            incomplete.id.get(),
            joined,
            incomplete.unavailable,
            false,
        )
        .await
        {
            tracing::warn!(
                guild_id = incomplete.id.get(),
                "guild retirement lacks confirmed membership or database access: {error:#}"
            );
        }
    }

    async fn guild_member_addition(&self, ctx: Context, new_member: Member) {
        crate::resources::gateway_event("guild_member_addition");
        self.app.automod.onboarding_matches.observe(
            new_member.guild_id,
            new_member.user.id,
            new_member
                .joined_at
                .map(|joined_at| (joined_at, new_member.roles.as_slice())),
        );
        if !self.app.activation.allows_rule_trigger() {
            return;
        }
        let _rule_hold = self.app.activation.hold_rule();
        let app = Arc::clone(self.app());
        let guild_id = new_member.guild_id;
        let uid = new_member.user.id.get();
        crate::server_names::refresh_for_member_grants(
            &app,
            &ctx,
            guild_id.get(),
            new_member.user.id,
        );
        app.member_joins.take(guild_id.get(), uid);
        app.automod.member_joined(guild_id.get(), uid);
        let observed_at_ms = chrono::Utc::now().timestamp_millis();
        // Bind the counter to the membership that observed this event; a
        // replacement enrollment during the awaits below must refuse it.
        let enrollment = crate::cases::capture(&app, guild_id.get()).await;
        let membership_refresh =
            crate::member_directory::observe_join(&app, &new_member, observed_at_ms).await;
        logging::emit_member_event(
            &app,
            &ctx,
            guild_id,
            "member_join",
            &new_member.user,
            logging::member_join_vars(new_member.joined_at, chrono::Utc::now()),
            None,
        )
        .await;
        if let Some(enrollment) = enrollment {
            crate::logging::log_persistence_result(
                "member join counter",
                db::bump_member_daily(&app.db, enrollment, observed_at_ms, 1, 0).await,
            );
        }
        let (current_stay, durable_pending) =
            crate::member_directory::current_rejoin_note(&app, guild_id.get(), uid).await;
        if membership_refresh {
            if let Some(stay_id) = current_stay.as_deref() {
                app.rejoin_note_deliveries
                    .retain_current_stay(guild_id.get(), uid, stay_id);
            } else {
                app.rejoin_note_deliveries.clear_member(guild_id.get(), uid);
            }
        }
        let retry_undelivered = current_stay.as_deref().is_some_and(|stay_id| {
            app.rejoin_note_deliveries
                .pending_redelivery(guild_id.get(), uid, stay_id)
        });
        if (membership_refresh || retry_undelivered || durable_pending)
            && let Some(stay_id) = current_stay.as_deref()
            && let Some(in_flight) =
                app.rejoin_note_deliveries
                    .begin_in_flight(guild_id.get(), uid, stay_id)
        {
            let outcome = crate::member_rejoin::maybe_emit_member_rejoin(
                &app,
                &ctx,
                guild_id,
                &new_member.user,
            )
            .await;
            let settled = matches!(
                outcome,
                crate::member_rejoin::MemberRejoinEmitOutcome::Sent
                    | crate::member_rejoin::MemberRejoinEmitOutcome::NoNote
            );
            in_flight.complete(settled);
            if settled {
                crate::member_directory::clear_pending_rejoin_note(
                    &app,
                    guild_id.get(),
                    uid,
                    stay_id,
                )
                .await;
            }
        }
        crate::onboarding_trap::on_join(&app, &ctx.http, &ctx.cache, &new_member).await;
    }

    async fn guild_member_removal(
        &self,
        ctx: Context,
        guild_id: GuildId,
        user: User,
        member_data: Option<Member>,
    ) {
        crate::resources::gateway_event("guild_member_removal");
        self.app
            .automod
            .onboarding_matches
            .observe(guild_id, user.id, None);
        self.app.access_marks.member(guild_id.get(), user.id.get());
        if !self.app.activation.allows_rule_trigger() {
            return;
        }
        let _rule_hold = self.app.activation.hold_rule();
        self.app
            .image_spam
            .invalidate_author(guild_id.get(), user.id.get());
        self.app
            .text_spam
            .invalidate_author(guild_id.get(), user.id.get());
        let app = Arc::clone(self.app());
        crate::server_names::refresh_for_member_grants(&app, &ctx, guild_id.get(), user.id);
        let observed_join = app.member_joins.take(guild_id.get(), user.id.get());
        let departed_at = chrono::Utc::now();
        let enrollment = crate::cases::capture(&app, guild_id.get()).await;
        let expected_joined_at_ms = member_data
            .as_ref()
            .and_then(|member| member.joined_at)
            .map(|joined| joined.timestamp_millis());
        let departed = crate::member_directory::observe_departure(
            &app,
            guild_id.get(),
            &user,
            departed_at.timestamp_millis(),
            expected_joined_at_ms,
        )
        .await;
        if matches!(
            departed,
            Some(crate::db::guild_data::MemberDepartureDecision::NeedsVerification)
        ) {
            // A paced target check will either discard this stale remove or
            // emit the leave with the saved duration once absence is proven.
            return;
        }
        if matches!(
            departed,
            Some(crate::db::guild_data::MemberDepartureDecision::Applied(_))
        ) {
            app.rejoin_note_deliveries
                .clear_member(guild_id.get(), user.id.get());
        }
        let joined_at_ms = departure_joined_at_ms(
            departed.as_ref(),
            expected_joined_at_ms,
            observed_join.map(|joined| joined.timestamp_millis()),
        );
        let extra = logging::member_join_vars_ms(joined_at_ms, departed_at);
        logging::emit_member_event(&app, &ctx, guild_id, "member_leave", &user, extra, None).await;
        // Count every departure that emits `member_leave`, including one the
        // member directory could not persist, in the membership captured when
        // the event arrived.
        if let Some(enrollment) = enrollment {
            crate::logging::log_persistence_result(
                "member leave counter",
                db::bump_member_daily(&app.db, enrollment, departed_at.timestamp_millis(), 0, 1)
                    .await,
            );
        }
    }

    async fn guild_ban_addition(&self, ctx: Context, guild_id: GuildId, banned_user: User) {
        crate::resources::gateway_event("guild_ban_addition");
        if !self.app.activation.allows_rule_trigger() {
            return;
        }
        // Capture ownership before any await: an unban can clear remembered
        // ownership while this callback waits, but this already-started echo keeps
        // its own identity without restoring that state. Its dispatch can still
        // revoke ownership on a definitive failure before persistence.
        let echo = self
            .app
            .consume_gateway_ban_echo(guild_id.get(), banned_user.id.get());
        let _rule_hold = self.app.activation.hold_rule();
        let in_flight = self
            .app
            .begin_gateway_ban_observation(guild_id.get(), banned_user.id.get())
            .await;
        let observed = in_flight.observed;
        let observation = self.app.member_audits.observe_event(
            guild_id.get(),
            banned_user.id.get(),
            "member_ban",
            observed.timestamp_millis(),
        );
        let app = Arc::clone(self.app());
        let joined = ctx
            .cache
            .guild(guild_id)
            .and_then(|guild| guild.joined_at.timestamp_nanos_opt());
        // The detached owner receives the actual payload before any SQL await.
        // It retries storage; the durable inbox completes partial work on restart.
        let persistence = crate::gateway_ban_persistence::receive_ban(
            Arc::clone(&app),
            in_flight,
            guild_id.get(),
            banned_user.clone(),
            echo,
            joined,
        );
        let write = match persistence.await {
            Ok(Ok((enrollment, write))) => write.map(|write| (enrollment, write)),
            Ok(Err(error)) => {
                tracing::warn!("gateway ban persistence deferred or membership retired: {error:#}");
                None
            }
            Err(error) => {
                tracing::error!("gateway ban persistence owner failed: {error:#}");
                None
            }
        };
        let mut extra = if let Some(observation) = observation.as_ref()
            && let Some(_permit) = gateway_ban_audit_permit(&app, observation)
        {
            logging::lookup_member_audit(&app, ctx.http.as_ref(), guild_id, observation)
                .await
                .unwrap_or_default()
        } else {
            BTreeMap::new()
        };
        extra.insert("time".into(), observed.to_rfc3339());
        finish_gateway_ban(
            &app,
            ctx.http.as_ref(),
            guild_id,
            &banned_user,
            extra,
            observation,
            write,
        )
        .await;
    }

    async fn guild_ban_removal(&self, ctx: Context, guild_id: GuildId, unbanned_user: User) {
        crate::resources::gateway_event("guild_ban_removal");
        if !self.app.activation.allows_rule_trigger() {
            return;
        }
        // A ban after this unban is a new ban, even inside the echo window.
        self.app
            .clear_gateway_ban_echo(guild_id.get(), unbanned_user.id.get());
        let _rule_hold = self.app.activation.hold_rule();
        let observed = chrono::Utc::now();
        let observation = self.app.member_audits.observe_event(
            guild_id.get(),
            unbanned_user.id.get(),
            "member_unban",
            observed.timestamp_millis(),
        );
        let app = Arc::clone(self.app());
        let joined = ctx
            .cache
            .guild(guild_id)
            .and_then(|guild| guild.joined_at.timestamp_nanos_opt());
        let suppressed = app.consume_gateway_case_suppression(
            crate::state::GatewayCaseAction::Unban,
            guild_id.get(),
            unbanned_user.id.get(),
        );
        let persistence = crate::gateway_ban_persistence::receive_unban(
            Arc::clone(&app),
            guild_id.get(),
            unbanned_user.id.get(),
            observed,
            joined,
            suppressed,
            None,
        );
        crate::member_directory::observe_unban(
            &app,
            guild_id.get(),
            &unbanned_user,
            observed.timestamp_millis(),
        )
        .await;
        match persistence.await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::warn!("gateway unban persistence deferred: {error:#}"),
            Err(error) => tracing::error!("gateway unban persistence owner failed: {error:#}"),
        }
        let mut extra = BTreeMap::new();
        extra.insert("time".into(), observed.to_rfc3339());
        logging::emit_member_event(
            &app,
            &ctx,
            guild_id,
            "member_unban",
            &unbanned_user,
            extra,
            observation,
        )
        .await;
    }

    async fn guild_audit_log_entry_create(
        &self,
        ctx: Context,
        entry: serenity::model::guild::audit_log::AuditLogEntry,
        guild_id: GuildId,
    ) {
        crate::resources::gateway_event("guild_audit_log_entry_create");
        if !self.app.activation.allows_rule_trigger() {
            return;
        }
        let _rule_hold = self.app.activation.hold_rule();
        let Some(action) = audit_case_action(entry.action) else {
            return;
        };
        let Some(target) = entry.target_id else {
            return;
        };
        let Ok(entry_id) = i64::try_from(entry.id.get()) else {
            return;
        };
        let bot_user = ctx.cache.current_user().id.get();
        if entry.user_id.get() != bot_user
            && matches!(
                action,
                crate::db::guild_data::CaseAction::Ban | crate::db::guild_data::CaseAction::Unban
            )
        {
            if matches!(action, crate::db::guild_data::CaseAction::Ban) {
                let guild = guild_id.get();
                let user = target.get();
                let (joined, moderator_name) = {
                    let guild_ref = ctx.cache.guild(guild_id);
                    let joined = guild_ref
                        .as_ref()
                        .and_then(|guild| guild.joined_at.timestamp_nanos_opt());
                    let moderator_name = guild_ref
                        .as_ref()
                        .and_then(|guild| guild.members.get(&entry.user_id))
                        .map(|member| member.user.name.clone())
                        .or_else(|| ctx.cache.user(entry.user_id).map(|user| user.name.clone()));
                    (joined, moderator_name)
                };
                let persistence = crate::gateway_ban_persistence::receive_audit(
                    Arc::clone(&self.app),
                    crate::gateway_ban_persistence::GatewayBanAuditObservation {
                        guild,
                        user,
                        entry_id,
                        attribution: db::GatewayBanAuditAttribution {
                            moderator_id: entry.user_id.get() as i64,
                            moderator_name,
                            reason: entry
                                .reason
                                .as_deref()
                                .map(jmodguard::ban_reason::without_tag)
                                .filter(|reason| !reason.trim().is_empty())
                                .unwrap_or("No reason provided")
                                .to_owned(),
                        },
                        case_reason: entry
                            .reason
                            .as_ref()
                            .map(|reason| jmodguard::ban_reason::without_tag(reason).to_owned()),
                        joined,
                        enrollment: None,
                    },
                );
                match persistence.await {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => {
                        tracing::warn!("gateway ban audit persistence deferred: {error:#}")
                    }
                    Err(error) => {
                        tracing::error!("gateway ban audit persistence owner failed: {error:#}")
                    }
                }
            }
            // The audit snowflake is the durable action identity. A repeat ban
            // or unban has a different ID; a replay of this entry is idempotent.
            if matches!(action, crate::db::guild_data::CaseAction::Unban)
                && let Some(enrollment) = crate::cases::capture(self.app(), guild_id.get()).await
            {
                let data = crate::db::guild_data::CaseData {
                    redacted: Default::default(),
                    ban_attempt_tag: None,
                    source: crate::db::guild_data::CaseSource::DiscordAudit { entry_id },
                    action: action.clone(),
                    outcome: crate::db::guild_data::CaseOutcome::Succeeded,
                    subject_id: target.get() as i64,
                    actor_id: i64::try_from(entry.user_id.get()).ok(),
                    occurred_at_ms: entry.id.created_at().timestamp_millis(),
                    reason: entry
                        .reason
                        .clone()
                        .map(|reason| jmodguard::ban_reason::without_tag(&reason).to_owned()),
                    evidence: crate::db::guild_data::CaseEvidence::Unavailable,
                };
                if crate::cases::record_data(&self.app().tenant, enrollment, data)
                    .await
                    .is_none()
                {
                    crate::member_directory::mark_user_gap(
                        self.app(),
                        guild_id.get(),
                        target.get() as i64,
                        "ban audit case persistence unavailable",
                    )
                    .await;
                }
            }
        }
        crate::cases::await_discord_audit(
            self.app(),
            bot_user,
            entry.user_id.get(),
            action,
            guild_id.get(),
            target.get(),
            entry_id,
        )
        .await;
    }

    async fn message(&self, ctx: Context, msg: Message) {
        crate::resources::gateway_event("message");
        if !self.app.activation.allows_rule_trigger() {
            return;
        }
        let _rule_hold = self.app.activation.hold_rule();
        let received = std::time::Instant::now();
        let received_at = chrono::Utc::now();
        let image_revision = self.app.image_spam.revision();
        let text_revision = self.app.text_spam.revision();
        let app = Arc::clone(self.app());
        let Some(guild_id) = msg.guild_id else { return };
        if !app.snapshots.collector_active(&ctx) {
            app.snapshots.gap();
        }
        app.member_joins.remember(
            guild_id.get(),
            msg.author.id.get(),
            msg.member.as_ref().and_then(|member| member.joined_at),
        );

        if msg.webhook_id.is_none() && msg.author.id != ctx.cache.current_user().id {
            app.recent_messages.remember(
                guild_id.get(),
                msg.author.id.get(),
                msg.channel_id.get(),
                msg.id.get(),
                msg.timestamp.timestamp_millis(),
            );
        }

        // Capture the already-delivered identity before configuration loading
        // yields, so a fast partial edit can still apply its user-ID filter.
        crate::logging::remember_message_create(
            &app,
            guild_id.get(),
            msg.channel_id.get(),
            msg.id.get(),
            Some(msg.author.id.get()),
            msg.webhook_id.is_some(),
        );

        warn_empty_content_once(&msg, &LAST_EMPTY_WARN);
        log_message_diagnostic(&msg, guild_id);

        app.automod.maybe_prune();

        let cfg = match app.configs.get(&app.db, guild_id.get()).await {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!("message: config load failed: {e:#}");
                return;
            }
        };
        tracing::debug!(
            "config for guild {guild_id}: prefix={:?}, bot_name={:?}, {} commands, {} rules, {} templates",
            cfg.settings.prefix,
            cfg.settings.bot_name,
            cfg.commands.len(),
            cfg.rules.len(),
            cfg.templates.len()
        );

        crate::image_spam::observe(
            &app,
            &ctx,
            &cfg,
            &msg,
            received,
            received_at,
            image_revision,
        );
        crate::text_spam::observe(&app, &ctx, &cfg, &msg, received, received_at, text_revision);
        // Generic rules and prefix commands retain their existing bot exemption.
        if msg.author.bot {
            return;
        }

        // automod
        let member_roles: Vec<u64> = msg
            .member
            .as_deref()
            .map(|partial| partial.roles.iter().map(|role| role.get()).collect())
            .unwrap_or_default();
        let joined_secs_ago = app
            .automod
            .member_joined_at(guild_id.get(), msg.author.id.get())
            .map(|t| t.elapsed().as_secs());
        let account_age_days = {
            let created = msg.author.created_at();
            let now = chrono::Utc::now().timestamp();
            (now - created.unix_timestamp()).max(0) as u64 / 86400
        };

        let (is_moderator, can_mention_everyone, mention_permission_unknown) = {
            let guild = ctx.cache.guild(guild_id);
            let scope = crate::commands::author_message_scope(
                app.cfg.bot.owner_id,
                guild.as_deref(),
                msg.channel_id,
                msg.author.id,
                msg.member.as_deref(),
            );
            (
                scope.is_moderator,
                scope.mention == crate::commands::MentionPermission::Allowed,
                scope.mention == crate::commands::MentionPermission::Unknown,
            )
        };

        let (everyone_mentions, here_mentions, role_mentions) = message_mention_counts(&msg);
        let msg_ctx = MsgCtx {
            guild_id: guild_id.get(),
            message_id: msg.id.get(),
            channel_id: msg.channel_id.get(),
            author_id: msg.author.id.get(),
            content: &msg.content,
            attachment_count: msg.attachments.len(),
            sticker_count: msg.sticker_items.len(),
            everyone_mentions,
            here_mentions,
            role_mentions,
            joined_secs_ago,
            account_age_days: Some(account_age_days),
            member_roles: &member_roles,
            is_moderator,
            can_mention_everyone,
            mention_permission_unknown,
            received: Some(tokio::time::Instant::from_std(received)),
        };
        let mut stop_commands = false;
        if let Some(pending) = app.automod.evaluate(&cfg, &msg_ctx) {
            let member = msg.member.as_deref().cloned().map(Member::from);
            let display = member
                .as_ref()
                .map(user_display)
                .unwrap_or_else(|| msg.author.name.clone());
            let entered_live_path = execute_pending(
                &app,
                &ctx,
                crate::automod::PendingInvocation {
                    guild_id,
                    target: &msg.author,
                    provided_member: member,
                    display_name: &display,
                    msg_id: Some(msg.id.get()),
                    msg_channel: Some(msg.channel_id.get()),
                    pending: &pending,
                },
            )
            .await;
            stop_commands =
                automod_stops_prefix_commands(entered_live_path, &pending.action.action);
        }

        if !stop_commands {
            let cfg_arc = Arc::clone(&cfg);
            let _ = commands::handle_prefix(&app, &ctx.http, &ctx.cache, cfg_arc, &msg, Some(&ctx))
                .await;
        }
    }

    async fn message_update(
        &self,
        ctx: Context,
        _old: Option<Message>,
        _new: Option<Message>,
        event: MessageUpdateEvent,
    ) {
        crate::resources::gateway_event("message_update");
        if !self.app.activation.allows_rule_trigger() {
            return;
        }
        let _rule_hold = self.app.activation.hold_rule();
        let received = std::time::Instant::now();
        let received_at = chrono::Utc::now();
        let image_revision = self.app.image_spam.revision();
        let text_revision = self.app.text_spam.revision();
        let (known_author_id, detector_update_author_id) = select_update_authors(
            &event,
            |guild, channel, message| self.app.text_spam.author_of(guild, channel, message),
            |guild, channel, message| self.app.image_spam.author_of(guild, channel, message),
            |guild, channel, message| {
                logging::known_message_identity(&self.app, guild, channel, message)
            },
        );
        logging::remember_message_update(&self.app, &event, known_author_id);
        if !self.app.snapshots.collector_active(&ctx) {
            self.app.snapshots.report_unhooked_edit(
                &self.app,
                &ctx,
                &event,
                known_author_id,
                received_at,
            );
        }
        if let Some(guild) = event.guild_id {
            if let Some(author) = known_author_id {
                self.app.member_joins.remember(
                    guild.get(),
                    author,
                    event
                        .member
                        .as_ref()
                        .and_then(|member| member.as_ref())
                        .and_then(|member| member.joined_at),
                );
            }
            let channel = event.channel_id.get();
            let message = event.id.get();
            let update = UpdateObservation {
                author: detector_update_author_id,
                received,
                received_at,
            };
            match self.app.configs.get(&self.app.db, guild.get()).await {
                Ok(cfg) => {
                    crate::image_spam::observe_update(
                        &self.app,
                        &ctx,
                        &cfg,
                        &event,
                        &update,
                        image_revision,
                    );
                    crate::text_spam::observe_update(
                        &self.app,
                        &ctx,
                        &cfg,
                        &event,
                        &update,
                        text_revision,
                    );
                }
                Err(e) => {
                    tracing::warn!("message_update: config load failed: {e:#}");
                    self.app
                        .image_spam
                        .invalidate(guild.get(), channel, message);
                    self.app.text_spam.invalidate(guild.get(), channel, message);
                }
            }
        }
    }

    async fn message_delete(
        &self,
        ctx: Context,
        channel_id: ChannelId,
        deleted_message_id: MessageId,
        guild_id: Option<GuildId>,
    ) {
        crate::resources::gateway_event("message_delete");
        if !self.app.activation.allows_rule_trigger() {
            return;
        }
        let _rule_hold = self.app.activation.hold_rule();
        let Some(guild_id) = guild_id else { return };
        let hooked = self.app.snapshots.collector_active(&ctx);
        if !hooked {
            self.app
                .snapshots
                .unhooked_delete(guild_id, channel_id, &[deleted_message_id]);
        }
        self.observe_spam_message_delete(guild_id, channel_id, deleted_message_id);
        let observation = logging::claim_cleanup_gateway(
            &self.app,
            guild_id,
            channel_id,
            deleted_message_id,
            None,
            crate::automod_delete_marks::GatewayDeleteOrigin::Single,
        );
        self.app
            .recent_messages
            .forget(guild_id.get(), channel_id.get(), deleted_message_id.get());
        if let Some(observation) = observation {
            logging::persist_cleanup_observations(&self.app, &[observation]).await;
        }
        if !hooked
            && let Some(report) = logging::observed_delete_report(
                &self.app,
                guild_id,
                channel_id,
                deleted_message_id,
                None,
            )
        {
            logging::emit(&self.app, &ctx, guild_id, report.event, report.vars).await;
        }
    }

    async fn message_delete_bulk(
        &self,
        ctx: Context,
        channel_id: ChannelId,
        multiple_deleted_messages_ids: Vec<MessageId>,
        guild_id: Option<GuildId>,
    ) {
        crate::resources::gateway_event("message_delete_bulk");
        if !self.app.activation.allows_rule_trigger() {
            return;
        }
        let _rule_hold = self.app.activation.hold_rule();
        let Some(guild_id) = guild_id else { return };
        let hooked = self.app.snapshots.collector_active(&ctx);
        if !hooked {
            self.app.snapshots.unhooked_delete(
                guild_id,
                channel_id,
                &multiple_deleted_messages_ids,
            );
        }
        let mut observations = Vec::new();
        for id in &multiple_deleted_messages_ids {
            self.observe_spam_message_delete(guild_id, channel_id, *id);
            observations.extend(logging::claim_cleanup_gateway(
                &self.app,
                guild_id,
                channel_id,
                *id,
                None,
                crate::automod_delete_marks::GatewayDeleteOrigin::Bulk,
            ));
            self.app
                .recent_messages
                .forget(guild_id.get(), channel_id.get(), id.get());
        }
        logging::persist_cleanup_observations(&self.app, &observations).await;
        if !hooked {
            let ids = crate::snapshot_capture::unique_ids(&multiple_deleted_messages_ids);
            let cfg = self
                .app
                .configs
                .get(&self.app.db, guild_id.get())
                .await
                .ok();
            let automod_individual = cfg
                .as_ref()
                .is_some_and(|cfg| logging::channel_for(cfg, "automod_delete").is_some());
            let mut transcript = logging::BulkTranscript::new(ids.len());
            let peeled = crate::snapshot_capture::peel_automod_bulk_chunk(
                &self.app,
                guild_id,
                channel_id,
                &ids,
                &mut transcript,
                automod_individual,
            );
            for report in peeled {
                logging::emit(&self.app, &ctx, report.guild_id, report.event, report.vars).await;
            }
            let pending = transcript.pending_automod.clone();
            if transcript.worth_sending() {
                if !pending.is_empty() {
                    logging::begin_bulk_delivery(&self.app, guild_id, channel_id, &pending);
                }
                let outcome =
                    logging::emit_retained_bulk(&self.app, &ctx, guild_id, channel_id, transcript)
                        .await;
                if !pending.is_empty() {
                    logging::settle_bulk_delivery(
                        &self.app,
                        ctx.http.as_ref(),
                        guild_id,
                        channel_id,
                        &pending,
                        outcome,
                    )
                    .await;
                }
            } else if !pending.is_empty() {
                logging::settle_bulk_delivery(
                    &self.app,
                    ctx.http.as_ref(),
                    guild_id,
                    channel_id,
                    &pending,
                    logging::BulkDeliveryOutcome::Failed,
                )
                .await;
            }
        }
    }

    async fn guild_member_update(
        &self,
        ctx: Context,
        old_if_available: Option<Member>,
        new_if_available: Option<Member>,
        event: GuildMemberUpdateEvent,
    ) {
        crate::resources::gateway_event("guild_member_update");
        self.app.automod.onboarding_matches.observe(
            event.guild_id,
            event.user.id,
            Some((event.joined_at, &event.roles)),
        );
        let roles_changed = member_roles_may_have_changed(old_if_available.as_ref(), &event.roles);
        if roles_changed {
            self.app
                .access_marks
                .member(event.guild_id.get(), event.user.id.get());
        }
        if !self.app.activation.allows_rule_trigger() {
            return;
        }
        let _rule_hold = self.app.activation.hold_rule();
        if roles_changed {
            if event.user.id == ctx.cache.current_user().id {
                crate::server_names::refresh_from_cache(&self.app, &ctx, event.guild_id.get());
            } else {
                crate::server_names::refresh_for_member_grants(
                    &self.app,
                    &ctx,
                    event.guild_id.get(),
                    event.user.id,
                );
            }
        }
        self.app
            .image_spam
            .invalidate_author(event.guild_id.get(), event.user.id.get());
        self.app
            .text_spam
            .invalidate_author(event.guild_id.get(), event.user.id.get());
        let app = Arc::clone(self.app());
        crate::member_directory::observe_update(
            &app,
            &event,
            chrono::Utc::now().timestamp_millis(),
        )
        .await;
        if let Some(new) = &new_if_available {
            let old_roles = old_if_available
                .as_ref()
                .map(|member| member.roles.as_slice());
            clear_remembered_if_bot_roles_changed(
                &self.app,
                new.guild_id.get(),
                ctx.cache.current_user().id,
                new.user.id,
                old_roles,
                &new.roles,
            );
            clear_remembered_if_subject_roles_changed(
                &self.app,
                new.guild_id.get(),
                new.user.id.get(),
                old_roles,
                &new.roles,
            );
        }
        if roles_changed
            || old_if_available
                .as_ref()
                .is_some_and(|old| old.joined_at != Some(event.joined_at))
        {
            crate::onboarding_trap::on_update(
                &app,
                &ctx.http,
                &ctx.cache,
                old_if_available.as_ref(),
                &event,
            )
            .await;
        }
        let Some(new) = new_if_available else { return };
        let guild_id = new.guild_id;
        let old_to = old_if_available
            .as_ref()
            .and_then(|member| member.communication_disabled_until);
        let new_to = new.communication_disabled_until;
        if old_to != new_to {
            let enrollment = crate::cases::capture(&app, guild_id.get()).await;
            let mut vars =
                templates::user_vars(new.user.id.get(), &new.user.name, new.display_name());
            if new_to.is_some() {
                vars.insert("duration".into(), "timed out".into());
                vars.insert("reason".into(), "moderation action".into());
                logging::emit(&app, &ctx, guild_id, "timeout_add", vars).await;
                crate::logging::log_persistence_result(
                    "timeout_add event",
                    db::insert_enrolled_event(
                        &app.db,
                        enrollment.clone(),
                        "timeout_add",
                        Some(new.user.id.get() as i64),
                        None,
                        &serde_json::json!({"until": new_to.map(|t| t.to_string())}),
                    )
                    .await,
                );
            } else {
                vars.insert("reason".into(), "timeout expired or removed".into());
                logging::emit(&app, &ctx, guild_id, "timeout_remove", vars).await;
                crate::logging::log_persistence_result(
                    "timeout_remove event",
                    db::insert_enrolled_event(
                        &app.db,
                        enrollment.clone(),
                        "timeout_remove",
                        Some(new.user.id.get() as i64),
                        None,
                        &serde_json::json!({}),
                    )
                    .await,
                );
            }
        }
        if let Some(old) = old_if_available {
            // Diff only. These reports do not write a row and do not wait
            // behind moderation: delivery uses the existing non-blocking slot.
            let reports = crate::activity_log::member_activity_reports(
                &crate::activity_log::MemberView::from_member(&old),
                &crate::activity_log::MemberView::from_member(&new),
            );
            emit_activity(&app, &ctx, guild_id, reports).await;

            let old_roles: std::collections::HashSet<u64> =
                old.roles.iter().map(|r| r.get()).collect();
            let added: Vec<u64> = new
                .roles
                .iter()
                .map(|r| r.get())
                .filter(|id| !old_roles.contains(id))
                .collect();
            if !added.is_empty() {
                let cfg = match app.configs.get(&app.db, guild_id.get()).await {
                    Ok(c) => c,
                    Err(_) => return,
                };
                let member_roles: Vec<u64> = new.roles.iter().map(|r| r.get()).collect();
                let (is_moderator, _) = ctx.cache.guild(guild_id).map_or((false, false), |g| {
                    let level = crate::commands::perm_level(&app, &g.roles, &new);
                    (level >= crate::commands::PermLevel::Mod, false)
                });
                if let Some((rule_id, rule, action)) = jmodguard::custom_rules::honeypot_role_added(
                    &cfg.rules,
                    &added,
                    new.user.id.get(),
                    &member_roles,
                    is_moderator,
                ) {
                    let pending = crate::automod::PendingAction::from_custom(
                        rule_id,
                        rule,
                        action,
                        serde_json::json!({}),
                        false,
                    );
                    execute_pending(
                        &app,
                        &ctx,
                        crate::automod::PendingInvocation {
                            guild_id,
                            target: &new.user,
                            provided_member: Some(new.clone()),
                            display_name: new.display_name(),
                            msg_id: None,
                            msg_channel: None,
                            pending: &pending,
                        },
                    )
                    .await;
                }
            }
        }
    }

    async fn voice_state_update(&self, ctx: Context, old: Option<VoiceState>, new: VoiceState) {
        crate::resources::gateway_event("voice_state_update");
        if !self.app.activation.allows_rule_trigger() {
            return;
        }
        let Some(guild_id) = new.guild_id else {
            return;
        };
        let member = crate::activity_log::MemberView::from_voice(&new);
        let old_channel = old
            .as_ref()
            .and_then(|state| state.channel_id.map(|id| id.get()));
        let new_channel = new.channel_id.map(|id| id.get());
        if let Some(report) = crate::activity_log::voice_report(&member, old_channel, new_channel) {
            emit_activity(&self.app, &ctx, guild_id, vec![report]).await;
        }
    }

    async fn guild_update(
        &self,
        _ctx: Context,
        _old_data_if_available: Option<Guild>,
        new_data: PartialGuild,
    ) {
        crate::resources::gateway_event("guild_update");
        // Serenity 0.12.5 does not refresh its cached owner on GuildUpdate.
        // The cached value can match the incoming owner after a real transfer.
        self.app.access_marks.guild(new_data.id.get());
    }

    async fn guild_role_create(&self, ctx: Context, new: Role) {
        crate::resources::gateway_event("guild_role_create");
        if !self.app.activation.allows_rule_trigger() {
            return;
        }
        crate::server_names::refresh_from_cache(&self.app, &ctx, new.guild_id.get());
        let view = crate::activity_log::RoleView::from_role(&new);
        if let Some(report) = crate::activity_log::role_change_report(
            crate::activity_log::RoleAction::Created,
            None,
            Some(&view),
        ) {
            emit_activity(&self.app, &ctx, new.guild_id, vec![report]).await;
        }
    }

    async fn guild_role_delete(
        &self,
        ctx: Context,
        guild_id: GuildId,
        removed_role_id: RoleId,
        removed_role_data_if_available: Option<Role>,
    ) {
        crate::resources::gateway_event("guild_role_delete");
        self.app.access_marks.guild(guild_id.get());
        if !self.app.activation.allows_rule_trigger() {
            return;
        }
        crate::server_names::refresh_from_cache(&self.app, &ctx, guild_id.get());
        let view = removed_role_data_if_available
            .as_ref()
            .map(crate::activity_log::RoleView::from_role)
            .unwrap_or_else(|| {
                crate::activity_log::RoleView::unknown(removed_role_id.get(), guild_id.get())
            });
        if let Some(report) = crate::activity_log::role_change_report(
            crate::activity_log::RoleAction::Deleted,
            Some(&view),
            None,
        ) {
            emit_activity(&self.app, &ctx, guild_id, vec![report]).await;
        }
    }

    async fn guild_role_update(
        &self,
        ctx: Context,
        old_data_if_available: Option<Role>,
        new: Role,
    ) {
        crate::resources::gateway_event("guild_role_update");
        if old_data_if_available
            .as_ref()
            .is_none_or(|old| old.permissions != new.permissions)
        {
            self.app.access_marks.guild(new.guild_id.get());
        }
        if !self.app.activation.allows_rule_trigger() {
            return;
        }
        self.app
            .remembered_discord_targets
            .clear_guild(new.guild_id.get());
        crate::server_names::refresh_from_cache(&self.app, &ctx, new.guild_id.get());
        let new_view = crate::activity_log::RoleView::from_role(&new);
        let old_view = old_data_if_available
            .as_ref()
            .map(crate::activity_log::RoleView::from_role);
        if let Some(report) = crate::activity_log::role_change_report(
            crate::activity_log::RoleAction::Updated,
            old_view.as_ref(),
            Some(&new_view),
        ) {
            emit_activity(&self.app, &ctx, new.guild_id, vec![report]).await;
        }
    }

    async fn channel_create(&self, ctx: Context, channel: GuildChannel) {
        crate::resources::gateway_event("channel_create");
        if !self.app.activation.allows_rule_trigger() {
            return;
        }
        crate::server_names::refresh_from_cache(&self.app, &ctx, channel.guild_id.get());
    }

    async fn category_create(&self, ctx: Context, category: GuildChannel) {
        crate::resources::gateway_event("category_create");
        if !self.app.activation.allows_rule_trigger() {
            return;
        }
        crate::server_names::refresh_from_cache(&self.app, &ctx, category.guild_id.get());
    }

    async fn category_delete(&self, ctx: Context, category: GuildChannel) {
        crate::resources::gateway_event("category_delete");
        if !self.app.activation.allows_rule_trigger() {
            return;
        }
        crate::server_names::refresh_from_cache(&self.app, &ctx, category.guild_id.get());
    }

    async fn channel_update(&self, ctx: Context, old: Option<GuildChannel>, new: GuildChannel) {
        crate::resources::gateway_event("channel_update");
        if !self.app.activation.allows_rule_trigger() {
            return;
        }
        if old.as_ref().map(|channel| &channel.permission_overwrites)
            != Some(&new.permission_overwrites)
        {
            self.app
                .remembered_discord_targets
                .clear_guild(new.guild_id.get());
        }
        crate::server_names::refresh_from_cache(&self.app, &ctx, new.guild_id.get());
    }

    async fn channel_delete(
        &self,
        ctx: Context,
        channel: GuildChannel,
        _messages: Option<Vec<Message>>,
    ) {
        crate::resources::gateway_event("channel_delete");
        if !self.app.activation.allows_rule_trigger() {
            return;
        }
        crate::server_names::refresh_from_cache(&self.app, &ctx, channel.guild_id.get());
    }

    async fn thread_create(&self, ctx: Context, thread: GuildChannel) {
        crate::resources::gateway_event("thread_create");
        if !self.app.activation.allows_rule_trigger() {
            return;
        }
        let Some(view) = crate::activity_log::ThreadView::from_guild(&thread) else {
            return;
        };
        if let Some(report) = crate::activity_log::thread_created(&view) {
            emit_activity(&self.app, &ctx, thread.guild_id, vec![report]).await;
        }
    }

    async fn thread_update(&self, ctx: Context, old: Option<GuildChannel>, new: GuildChannel) {
        crate::resources::gateway_event("thread_update");
        if !self.app.activation.allows_rule_trigger() {
            return;
        }
        let Some(new_view) = crate::activity_log::ThreadView::from_guild(&new) else {
            return;
        };
        let old_view = old
            .as_ref()
            .and_then(crate::activity_log::ThreadView::from_guild);
        if let Some(report) = crate::activity_log::thread_updated(old_view.as_ref(), &new_view) {
            emit_activity(&self.app, &ctx, new.guild_id, vec![report]).await;
        }
    }

    async fn thread_delete(
        &self,
        ctx: Context,
        thread: PartialGuildChannel,
        full_thread_data: Option<GuildChannel>,
    ) {
        crate::resources::gateway_event("thread_delete");
        if !self.app.activation.allows_rule_trigger() {
            return;
        }
        let Some(view) =
            crate::activity_log::ThreadView::from_deleted(&thread, full_thread_data.as_ref())
        else {
            return;
        };
        if let Some(report) = crate::activity_log::thread_deleted(&view) {
            emit_activity(&self.app, &ctx, thread.guild_id, vec![report]).await;
        }
    }

    async fn interaction_create(
        &self,
        ctx: Context,
        interaction: serenity::model::prelude::Interaction,
    ) {
        crate::resources::gateway_event("interaction_create");
        if !self.app.activation.allows_rule_trigger() {
            return;
        }
        let _rule_hold = self.app.activation.hold_rule();
        let app = Arc::clone(self.app());
        commands::handle_interaction(&app, &ctx, interaction).await;
    }
}

/// Extracts `(everyone_mentions, here_mentions, role_mentions)` from a Discord
/// message. Discord exposes a single `mention_everyone` boolean covering both
/// `@everyone` and `@here`, so count it once rather than doubling it.
fn message_mention_counts(msg: &Message) -> (usize, usize, usize) {
    (
        usize::from(msg.mention_everyone),
        0,
        msg.mention_roles.len(),
    )
}

#[cfg(test)]
mod tests {
    use super::{
        Handler, audit_case_action, automod_stops_prefix_commands,
        clear_remembered_if_bot_roles_changed, clear_remembered_if_subject_roles_changed,
        departure_joined_at_ms, gateway_ban_directory_precheck_then_observe,
        gateway_ban_row_to_attribute, log_message_diagnostic, member_roles_may_have_changed,
        persist_gateway_ban_observation, reconcile_pending_gateway_ban_audits,
        reconcile_received_gateway_ban_audit, record_unresolved_gateway_observation,
        select_update_authors, warn_empty_content_once,
    };
    use crate::db::guild_data::{
        CaseAction, CaseEvidence, CaseId, CaseOutcome, CaseSource, MemberDeparture,
        MemberDepartureDecision, MemberObservation,
    };
    use crate::discord::{AutomodRestAction, DiscordRestTarget};
    use crate::logging::{self, persistence_log_tests::CapturedLog};
    use crate::state::{BotState, CachedGuildConfig, ConfigCacheGateway, GatewayCaseAction};
    use crate::{config::BotProcessConfig, db, db::Db};
    use jmodguard::db::SqlExecutor;
    use serenity::client::EventHandler;
    use serenity::model::channel::{Message, MessageType};
    use serenity::model::event::{Event, GuildCreateEvent, GuildDeleteEvent, MessageUpdateEvent};
    use serenity::model::guild::audit_log::{Action, MemberAction};
    use serenity::model::guild::{Guild, Member, UnavailableGuild};
    use serenity::model::id::{ApplicationId, ChannelId, GuildId, MessageId, RoleId, UserId};
    use serenity::model::user::User;
    use std::cell::RefCell;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    const AUDIT_1: i64 = 1_212_912_186_163_200_001;
    const AUDIT_2: i64 = 1_212_912_311_992_320_001;
    const T0: &str = "2024-03-01T00:00:00Z";
    const T30: &str = "2024-03-01T00:00:30Z";

    pub(super) struct TempDb(PathBuf);

    impl TempDb {
        pub(super) fn unique(prefix: &str) -> Self {
            Self(std::env::temp_dir().join(format!("{prefix}_{:032x}.db", rand::random::<u128>())))
        }

        pub(super) fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDb {
        fn drop(&mut self) {
            crate::tenant::remove_sidecars(&self.0);
            for suffix in ["", "-wal", "-shm"] {
                let _ = std::fs::remove_file(format!("{}{suffix}", self.0.display()));
            }
        }
    }

    fn copy_db_file(src: &Path, dst: &Path) {
        std::fs::copy(src, dst).unwrap();
        let wal = format!("{}-wal", src.display());
        if Path::new(&wal).exists() {
            std::fs::copy(wal, format!("{}-wal", dst.display())).unwrap();
        }
    }

    fn copy_dir_with_perms(src: &Path, dst: &Path) {
        std::fs::create_dir_all(dst).unwrap();
        std::fs::set_permissions(dst, std::fs::metadata(src).unwrap().permissions()).unwrap();
        for entry in std::fs::read_dir(src).unwrap() {
            let entry = entry.unwrap();
            let target = dst.join(entry.file_name());
            if entry.file_type().unwrap().is_dir() {
                copy_dir_with_perms(&entry.path(), &target);
            } else {
                std::fs::copy(entry.path(), &target).unwrap();
                std::fs::set_permissions(&target, entry.metadata().unwrap().permissions()).unwrap();
            }
        }
    }

    pub(super) fn open_state(path: &Path) -> Arc<BotState> {
        let mut cfg = BotProcessConfig::default();
        cfg.db.path = path.to_path_buf();
        BotState::new(cfg, Db::open(path, 2).unwrap()).unwrap()
    }

    struct EnrolledTemplate {
        db: TempDb,
        scope: db::GuildEnrollment,
    }

    impl EnrolledTemplate {
        async fn new(activate_tenant: bool) -> Self {
            let db = TempDb::unique("handlers_enrolled_tpl");
            let scope = {
                let app = open_state(db.path());
                app.activation.mark_lock_held(true);
                let scope = db::enroll_guild(&app.db, 10, 100).await.unwrap().unwrap();
                if activate_tenant {
                    app.tenant.activate(scope.clone()).await.unwrap();
                }
                scope
            };
            Self { db, scope }
        }

        fn open(&self, prefix: &str) -> TestApp {
            let db = TempDb::unique(prefix);
            copy_db_file(self.db.path(), db.path());
            let src_guild = PathBuf::from(format!("{}.guild.db", self.db.path().display()));
            if src_guild.exists() {
                copy_db_file(
                    &src_guild,
                    &PathBuf::from(format!("{}.guild.db", db.path().display())),
                );
            }
            let src_evidence = PathBuf::from(format!("{}.evidence", self.db.path().display()));
            if src_evidence.exists() {
                copy_dir_with_perms(
                    &src_evidence,
                    &PathBuf::from(format!("{}.evidence", db.path().display())),
                );
            }
            let app = open_state(db.path());
            TestApp {
                app,
                scope: self.scope.clone(),
                db,
            }
        }
    }

    struct TestApp {
        // Drop BotState before TempDb unlinks SQLite files and sidecars.
        app: Arc<BotState>,
        scope: db::GuildEnrollment,
        db: TempDb,
    }

    impl TestApp {
        async fn enrolled(prefix: &str) -> Self {
            let db = TempDb::unique(prefix);
            let app = open_state(db.path());
            let scope = db::enroll_guild(&app.db, 10, 100).await.unwrap().unwrap();
            Self { app, scope, db }
        }

        fn bare(prefix: &str) -> (Arc<BotState>, TempDb) {
            let db = TempDb::unique(prefix);
            (open_state(db.path()), db)
        }

        fn path(&self) -> &Path {
            self.db.path()
        }

        fn reopen(self) -> Self {
            let Self { app, scope, db } = self;
            drop(app);
            let app = open_state(db.path());
            Self { app, scope, db }
        }

        async fn claim_active(&self) {
            assert!(
                db::claim_active_bot(
                    &self.app.db,
                    self.app.activation.instance(),
                    jmodguard::control::now_ms(),
                    Arc::new(AtomicBool::new(false)),
                )
                .await
                .unwrap()
            );
            self.app.activation.mark_lock_held(true);
            self.app.activation.note_discord_connected();
        }

        async fn init_member_directory(&self) {
            self.app.tenant.activate(self.scope.clone()).await.unwrap();
            let (store, scope) = self.app.tenant.live(self.scope.clone()).await.unwrap();
            store
                .initialize_member_directory(scope, 42, 1_000)
                .await
                .unwrap();
        }

        async fn record_ban(
            &self,
            user_id: i64,
            at: Option<&str>,
            was_banned: bool,
        ) -> db::GatewayBanWrite {
            self.record_ban_input(ban_input(user_id, at, was_banned))
                .await
        }

        async fn record_ban_input(&self, input: db::GatewayBanInput<'_>) -> db::GatewayBanWrite {
            db::record_gateway_ban(&self.app.db, Some(self.scope.clone()), input)
                .await
                .unwrap()
        }

        async fn record_echo_ban(
            &self,
            user_id: i64,
            echo: &crate::state::GatewayBanEcho,
        ) -> db::GatewayBanWrite {
            self.record_ban_input(db::GatewayBanInput {
                user_name: Some("member"),
                owned_by_bot: echo.owned_by_bot,
                operation_id: echo.operation_id.as_deref(),
                ..ban_input(user_id, None, true)
            })
            .await
        }

        fn queue_audit(&self, user_id: u64, entry_id: i64) {
            self.app
                .queue_gateway_manual_ban_audit_entry(10, user_id, entry_id);
        }

        fn queue_attr_audit(&self, entry_id: i64, mod_id: i64, reason: &str) {
            self.app.queue_attributed_gateway_manual_ban_audit_entry(
                10,
                55,
                entry_id,
                audit_attr(mod_id, None, reason),
            );
        }

        async fn get_config(&self, guild: u64) -> Arc<CachedGuildConfig> {
            self.app.configs.get(&self.app.db, guild).await.unwrap()
        }

        async fn attribute_ban(
            &self,
            row_id: i64,
            user_id: i64,
            mod_id: i64,
            mod_name: Option<&str>,
            reason: &str,
        ) {
            db::attribute_enrolled_ban(
                &self.app.db,
                Some(self.scope.clone()),
                row_id,
                user_id,
                mod_id,
                mod_name,
                reason,
            )
            .await
            .unwrap();
        }

        async fn unban(&self, user_id: i64) {
            db::mark_enrolled_unbanned(&self.app.db, Some(self.scope.clone()), user_id)
                .await
                .unwrap();
        }

        async fn bans(&self) -> Vec<db::BanRow> {
            db::list_enrolled_bans(&self.app.db, self.scope.clone(), 10)
                .await
                .unwrap()
        }

        async fn ban_events(&self, user_id: i64) -> Vec<db::EventRow> {
            db::query_enrolled_events(
                &self.app.db,
                self.scope.clone(),
                Some("member_ban"),
                Some(user_id),
                50,
            )
            .await
            .unwrap()
        }

        async fn reconcile_audits(&self, user_id: u64) {
            reconcile_pending_gateway_ban_audits(&self.app, Some(self.scope.clone()), 10, user_id)
                .await;
        }

        fn pending_audits(&self, user_id: u64) -> Vec<i64> {
            self.app
                .pending_gateway_manual_ban_audit_entries(10, user_id)
        }

        async fn exec_sql(&self, sql: &'static str) {
            exec_db_sql(&self.app.db, sql).await;
        }

        async fn receive_ban(&self, obs: crate::state::GatewayBanObservation, user: User) {
            crate::gateway_ban_persistence::receive_ban(
                Arc::clone(&self.app),
                obs,
                10,
                user,
                self.app.consume_gateway_ban_echo(10, 55),
                Some(100),
            )
            .await
            .unwrap()
            .unwrap();
        }

        fn last_known_is(&self, guild: u64, expected: &Arc<CachedGuildConfig>) -> bool {
            self.app
                .configs
                .last_known(guild)
                .is_some_and(|cfg| Arc::ptr_eq(&cfg, expected))
        }

        async fn patch_prefix(&self, guild: i64, prefix: &str) {
            db::patch_settings(&self.app.db, guild, Some(Some(prefix.into())), None, None)
                .await
                .unwrap();
        }

        async fn config_session(
            &self,
        ) -> (
            serenity::client::Context,
            impl Fn(u64, i64) -> Guild + use<>,
            impl Fn(u64, bool) -> UnavailableGuild + use<>,
        ) {
            self.claim_active().await;
            let (ctx, _) = stub_discord_context(&self.app, false).await;
            let (create, delete) = gateway_config_events(&self.app, &ctx);
            (ctx, create, delete)
        }
    }

    async fn exec_db_sql(db: &Db, sql: &'static str) {
        db.with_conn(move |conn| conn.execute_batch_bounded(sql, 4096))
            .await
            .unwrap();
    }

    fn ban_input(
        user_id: i64,
        occurred_at: Option<&str>,
        member_was_banned: bool,
    ) -> db::GatewayBanInput<'_> {
        db::GatewayBanInput {
            user_id,
            user_name: None,
            user_display_name: None,
            occurred_at,
            owned_by_bot: false,
            operation_id: None,
            member_was_banned,
        }
    }

    fn enrolled_ban_input<'a>(
        user_id: i64,
        moderator_id: i64,
        moderator_name: &'a str,
        reason: &'a str,
    ) -> db::EnrolledBanInput<'a> {
        db::EnrolledBanInput {
            user_id,
            user_name: Some("member"),
            user_display_name: None,
            moderator_id: Some(moderator_id),
            moderator_name: Some(moderator_name),
            reason,
            occurred_at: None,
        }
    }

    fn audit_attr(
        moderator_id: i64,
        moderator_name: Option<&str>,
        reason: &str,
    ) -> db::GatewayBanAuditAttribution {
        db::GatewayBanAuditAttribution {
            moderator_id,
            moderator_name: moderator_name.map(str::to_owned),
            reason: reason.into(),
        }
    }

    fn utc(rfc3339: &str) -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::parse_from_rfc3339(rfc3339)
            .unwrap()
            .to_utc()
    }

    fn test_user(id: u64, name: &str) -> User {
        let mut user = User::default();
        user.id = UserId::new(id);
        user.name = name.into();
        user
    }

    fn event_audit_id(event: &db::EventRow) -> Option<String> {
        let data: serde_json::Value = serde_json::from_str(event.data.as_deref().unwrap()).unwrap();
        data.get("audit_entry_id").map(|v| {
            v.as_str()
                .unwrap_or_else(|| panic!("audit_entry_id must be a string, got {v}"))
                .to_owned()
        })
    }

    #[test]
    fn pure_handler_routing_and_attribution_guards() {
        for action in ["timeout", "kick", "ban"] {
            assert!(!automod_stops_prefix_commands(false, action), "{action}");
            assert!(automod_stops_prefix_commands(true, action), "{action}");
        }
        for action in ["delete", "warn", "log"] {
            assert!(!automod_stops_prefix_commands(true, action), "{action}");
        }

        let mut old = Member::default();
        old.roles = vec![RoleId::new(1), RoleId::new(2)];
        let (r1, r2, r3) = (RoleId::new(1), RoleId::new(2), RoleId::new(3));
        for (label, prev, next, expected) in [
            ("reordered", Some(&old), &[r2, r1][..], false),
            ("removed", Some(&old), &[r1][..], true),
            ("added", Some(&old), &[r1, r2, r3][..], true),
            ("unknown", None, &[r1][..], true),
        ] {
            assert_eq!(
                member_roles_may_have_changed(prev, next),
                expected,
                "{label}"
            );
        }

        assert!(record_unresolved_gateway_observation(false));
        assert!(!record_unresolved_gateway_observation(true));

        assert_eq!(
            gateway_ban_row_to_attribute(db::GatewayBanWrite::Recorded { row_id: 4 }),
            Some(4)
        );
        assert_eq!(
            gateway_ban_row_to_attribute(db::GatewayBanWrite::Existing { row_id: 4 }),
            None
        );
        assert_eq!(
            gateway_ban_row_to_attribute(db::GatewayBanWrite::OwnedByBot { row_id: 4 }),
            None
        );

        for (action, expected) in [
            (Action::Member(MemberAction::Kick), Some(CaseAction::Kick)),
            (Action::Member(MemberAction::BanAdd), Some(CaseAction::Ban)),
            (
                Action::Member(MemberAction::BanRemove),
                Some(CaseAction::Unban),
            ),
            (Action::Member(MemberAction::Update), None),
            (Action::GuildUpdate, None),
        ] {
            assert_eq!(audit_case_action(action), expected, "{action:?}");
        }
    }

    #[test]
    fn message_diagnostics_respect_configured_level() {
        const CHILD_LEVEL: &str = "JMODGUARD_TEST_MESSAGE_LOG_LEVEL";
        if let Ok(level) = std::env::var(CHILD_LEVEL) {
            let mut cfg = crate::config::LogConfig::default();
            if level != "default" {
                cfg.level = level;
            }
            cfg.directory = Default::default();
            crate::init_tracing(&cfg, "bot");
            let mut msg = Message::default();
            msg.id = MessageId::new(111111111111111111);
            msg.channel_id = ChannelId::new(222222222222222222);
            msg.author.id = UserId::new(333333333333333333);
            msg.content = "private message text".into();
            log_message_diagnostic(&msg, GuildId::new(444444444444444444));
            tracing::info!("startup log probe");
            tracing::error!("error log probe");
            return;
        }

        // Each subprocess has its own global subscriber and environment.
        for (level, rust_log, diagnostic, info) in [
            ("default", None, false, true),
            ("info", None, false, true),
            ("info", Some("jmodguard=debug"), false, true),
            ("warn", Some("debug"), false, false),
            ("debug", Some("off"), true, true),
        ] {
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command
                .args([
                    "--exact",
                    "handlers::tests::message_diagnostics_respect_configured_level",
                    "--nocapture",
                ])
                .env(CHILD_LEVEL, level)
                .env_remove("RUST_LOG");
            if let Some(rust_log) = rust_log {
                command.env("RUST_LOG", rust_log);
            }
            let output = command.output().unwrap();
            assert!(output.status.success(), "{output:?}");
            let logs = String::from_utf8(output.stdout).unwrap();
            assert_eq!(
                logs.contains("message 111111111111111111"),
                diagnostic,
                "level={level}, RUST_LOG={rust_log:?}: {logs}"
            );
            assert_eq!(logs.contains("startup log probe"), info, "{logs}");
            assert!(logs.contains("error log probe"), "{logs}");
            assert!(!logs.contains("333333333333333333"), "{logs}");
            assert!(!logs.contains("private message text"), "{logs}");
        }
    }

    #[test]
    fn empty_content_warning_skips_legitimately_empty_messages() {
        const HINT: &str = "received messages with empty content";
        let make = |f: fn(&mut Message)| {
            let mut msg = Message::default();
            msg.guild_id = Some(GuildId::new(444444444444444444));
            f(&mut msg);
            msg
        };
        let ignored = [
            make(|m| {
                m.attachments.push(
                    serde_json::from_value(serde_json::json!({
                        "id": "1", "filename": "a.png", "size": 1,
                        "url": "https://cdn.example/a.png", "proxy_url": "https://cdn.example/a.png"
                    }))
                    .unwrap(),
                );
            }),
            make(|m| {
                m.sticker_items.push(
                    serde_json::from_value(
                        serde_json::json!({"id": "2", "name": "wave", "format_type": 1}),
                    )
                    .unwrap(),
                );
            }),
            make(|m| m.embeds.push(Default::default())),
            make(|m| m.kind = MessageType::MemberJoin),
            make(|m| m.author.bot = true),
            make(|m| m.webhook_id = Some(serenity::model::id::WebhookId::new(3))),
        ];

        let log = CapturedLog::default();
        let last_warn = parking_lot::Mutex::new(None);
        tracing::dispatcher::with_default(&log.dispatch(), || {
            for msg in &ignored {
                warn_empty_content_once(msg, &last_warn);
            }
        });
        assert_eq!(log.text().matches(HINT).count(), 0, "{}", log.text());

        let plain = make(|_| {});
        tracing::dispatcher::with_default(&log.dispatch(), || {
            warn_empty_content_once(&plain, &last_warn);
            warn_empty_content_once(&plain, &last_warn);
        });
        let text = log.text();
        assert_eq!(text.matches(HINT).count(), 1, "{text}");
        assert!(text.contains("Message Content intents"), "{text}");
    }

    #[tokio::test]
    async fn gateway_ban_audit_attribution_snapshot_and_cancellation() {
        let tpl = EnrolledTemplate::new(false).await;

        // 1. Exact audit replaces inferred attribution but resists replay and late heuristics.
        let exact = async {
            let env = tpl.open("exact_attribution");
            let row_id =
                gateway_ban_row_to_attribute(env.record_ban(55, Some(T0), false).await).unwrap();
            env.attribute_ban(row_id, 55, 88, Some("inferred actor"), "inferred reason")
                .await;
            env.unban(55).await;
            reconcile_received_gateway_ban_audit(
                &env.app,
                Some(env.scope.clone()),
                10,
                55,
                AUDIT_1,
                audit_attr(77, None, "exact reason"),
            )
            .await;
            let rows = env.bans().await;
            assert_eq!(rows[0].moderator_id, Some(77));
            assert_eq!(rows[0].reason.as_deref(), Some("exact reason"));
            assert!(rows[0].moderator_name.is_none());
            assert!(!rows[0].active, "attribution must not undo unban");

            reconcile_received_gateway_ban_audit(
                &env.app,
                Some(env.scope.clone()),
                10,
                55,
                AUDIT_1,
                audit_attr(99, Some("replay"), "changed replay"),
            )
            .await;
            env.attribute_ban(
                row_id,
                55,
                88,
                Some("late inferred actor"),
                "late inferred reason",
            )
            .await;
            env.attribute_ban(row_id, 55, 77, Some("confirmed name"), "display reason")
                .await;
            let rows = env.bans().await;
            assert_eq!(rows[0].moderator_id, Some(77));
            assert_eq!(rows[0].moderator_name.as_deref(), Some("confirmed name"));
            assert_eq!(rows[0].reason.as_deref(), Some("exact reason"));
            assert_eq!(env.ban_events(55).await[0].actor_id, Some(77));
        };

        // 2. Existing ban observation survives audit arriving either side of SQL commit.
        let existing = |after_write: bool| {
            let tpl = &tpl;
            async move {
                let env = tpl.open("existing_audit");
                env.record_ban(55, Some(T0), false).await;
                let pending = env.pending_audits(55);
                assert!(pending.is_empty());
                let mut in_flight = env.app.begin_gateway_ban_observation(10, 55).await;
                in_flight.observed = utc(T30);
                let result = persist_gateway_ban_observation(
                    &env.app,
                    Some(env.scope.clone()),
                    55,
                    in_flight,
                    false,
                    {
                        let (app, scope) = (Arc::clone(&env.app), env.scope.clone());
                        async move {
                            if !after_write {
                                app.queue_attributed_gateway_manual_ban_audit_entry(
                                    10,
                                    55,
                                    AUDIT_2,
                                    audit_attr(77, None, "second ban reason"),
                                );
                                reconcile_pending_gateway_ban_audits(
                                    &app,
                                    Some(scope.clone()),
                                    10,
                                    55,
                                )
                                .await;
                                assert_eq!(
                                    app.pending_gateway_manual_ban_audit_entries(10, 55),
                                    vec![AUDIT_2]
                                );
                            }
                            db::record_gateway_ban_with_audit(
                                &app.db,
                                Some(scope),
                                ban_input(55, Some(T30), true),
                                db::GatewayBanAuditEntries::Pending(pending),
                            )
                            .await
                        }
                    },
                )
                .await
                .unwrap();
                if !after_write {
                    gateway_ban_row_to_attribute(result)
                        .expect("post-write split must hand its row to attribution");
                } else {
                    assert!(matches!(result, db::GatewayBanWrite::Existing { .. }));
                    env.queue_attr_audit(AUDIT_2, 77, "second ban reason");
                    env.reconcile_audits(55).await;
                }
                assert!(
                    env.pending_audits(55).is_empty(),
                    "after_write={after_write}"
                );
                let rows = env.bans().await;
                assert_eq!(rows.len(), 2);
                assert_eq!(rows.iter().filter(|r| r.active).count(), 1);
                let active = rows.iter().find(|r| r.active).unwrap();
                assert_eq!(active.moderator_id, Some(77));
                assert_eq!(active.reason.as_deref(), Some("second ban reason"));
                assert!(active.moderator_name.is_none());
                assert!(
                    rows.iter()
                        .filter(|r| !r.active)
                        .all(|r| r.moderator_id.is_none())
                );

                env.attribute_ban(active.id, 55, 77, Some("moderator"), "later display reason")
                    .await;
                env.attribute_ban(active.id, 55, 88, Some("other actor"), "unrelated reason")
                    .await;
                let enriched = env
                    .bans()
                    .await
                    .into_iter()
                    .find(|r| r.id == active.id)
                    .unwrap();
                assert_eq!(enriched.moderator_id, Some(77));
                assert_eq!(enriched.moderator_name.as_deref(), Some("moderator"));
                assert_eq!(enriched.reason.as_deref(), Some("second ban reason"));

                let events = env.ban_events(55).await;
                assert_eq!(events.len(), 2);
                let audit_text = AUDIT_2.to_string();
                let matched: Vec<_> = events
                    .iter()
                    .filter(|e| event_audit_id(e).as_deref() == Some(audit_text.as_str()))
                    .collect();
                assert_eq!(matched.len(), 1);
                assert!(matched[0].created_at.starts_with("2024-03-01T00:00:30"));
            }
        };
        tokio::join!(exact, existing(false), existing(true));

        // 3. Caller cancellation after commit still reconciles queued attribution.
        {
            let env = tpl.open("cancelled_write");
            let mut observation = env.app.begin_gateway_ban_observation(10, 55).await;
            observation.observed = utc(T0);
            env.queue_attr_audit(AUDIT_1, 77, "committed reason");
            let (committed_tx, committed_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = tokio::sync::oneshot::channel();
            let callback = {
                let (app, scope) = (Arc::clone(&env.app), env.scope.clone());
                tokio::spawn(async move {
                    let (w_app, w_scope) = (Arc::clone(&app), scope.clone());
                    persist_gateway_ban_observation(
                        &app,
                        Some(scope),
                        55,
                        observation,
                        false,
                        async move {
                            let result = db::record_gateway_ban(
                                &w_app.db,
                                Some(w_scope),
                                ban_input(55, Some(T0), false),
                            )
                            .await;
                            let _ = committed_tx.send(());
                            let _ = release_rx.await;
                            result
                        },
                    )
                    .await
                })
            };
            committed_rx.await.unwrap();
            callback.abort();
            assert!(callback.await.unwrap_err().is_cancelled());
            let _ = release_tx.send(());
            tokio::time::pause();
            tokio::time::timeout(Duration::from_secs(3), async {
                while !env.pending_audits(55).is_empty() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("caller cancellation must not discard a committed write result");
            let rows = env.bans().await;
            assert_eq!(rows[0].moderator_id, Some(77));
            assert_eq!(rows[0].reason.as_deref(), Some("committed reason"));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn in_flight_same_subject_audit_never_binds_to_the_younger_commit() {
        let tpl = EnrolledTemplate::new(false).await;
        let case = |completion: &'static str| {
            let tpl = &tpl;
            async move {
                let mut env = tpl.open("in_flight_audit");
                tokio::time::sleep(Duration::from_millis(5)).await;
                let first = env.app.begin_gateway_ban_observation(10, 55).await;
                let audit = ((first.observed.timestamp_millis() - 1_420_070_400_000) << 22) + 1;
                let user: User = serde_json::from_value(serde_json::json!({
                    "id": "55", "username": "received-name", "discriminator": "0", "avatar": null
                }))
                .unwrap();
                env.unban(55).await;
                tokio::time::sleep(Duration::from_millis(20)).await;
                let second = env.app.begin_gateway_ban_observation(10, 55).await;
                env.receive_ban(second, user.clone()).await;
                env.queue_audit(55, audit);
                env.reconcile_audits(55).await;
                assert_eq!(env.pending_audits(55), vec![audit]);
                match completion {
                    "saved" => env.receive_ban(first, user).await,
                    "cancelled" => drop(first),
                    _ => first.finish().await,
                }
                if completion == "restart" {
                    env = env.reopen();
                    env.queue_audit(55, audit);
                }
                env.reconcile_audits(55).await;
                assert_eq!(env.pending_audits(55), vec![audit], "{completion}");
                assert!(
                    env.ban_events(55)
                        .await
                        .iter()
                        .all(|e| event_audit_id(e).is_none()),
                    "{completion}"
                );
            }
        };
        tokio::join!(
            case("saved"),
            case("failed"),
            case("cancelled"),
            case("restart")
        );
    }

    #[tokio::test]
    async fn gateway_ban_audit_fencing_interleavings_and_write_failures() {
        let tpl = EnrolledTemplate::new(false).await;

        // 1. Callback starting after fence sample keeps an earlier audit pending.
        let late_flight = async {
            let env = tpl.open("late_flight");
            let mut first = env.app.begin_gateway_ban_observation(10, 55).await;
            let at = first.observed + chrono::Duration::seconds(2);
            first.observed = at;
            let cutoff = first.audit_after_ms();
            let mut second = env.app.begin_gateway_ban_observation(10, 55).await;
            second.observed = at + chrono::Duration::seconds(1);
            let audit = (((at - chrono::Duration::seconds(1)).timestamp_millis()
                - 1_420_070_400_000)
                << 22)
                + 1;
            let at_str = at.to_rfc3339();
            db::record_gateway_ban_with_audit(
                &env.app.db,
                Some(env.scope.clone()),
                ban_input(55, Some(&at_str), false),
                db::GatewayBanAuditEntries::Observed {
                    pending: vec![],
                    audit_after_ms: cutoff,
                },
            )
            .await
            .unwrap();
            first.finish().await;
            env.queue_audit(55, audit);
            env.reconcile_audits(55).await;
            assert_eq!(env.pending_audits(55), vec![audit]);
            let events = env.ban_events(55).await;
            assert_eq!(events.len(), 1);
            assert!(event_audit_id(&events[0]).is_none());
            drop(second);
        };

        // 2. Pending ban audits cover delivery interleavings, read errors, restarts, and replays.
        let interleaving = |arrival: &'static str| {
            let tpl = &tpl;
            async move {
                let mut env = tpl.open("audit_interleaving");
                if arrival == "before_gateway" {
                    env.queue_audit(55, AUDIT_1);
                    env.reconcile_audits(55).await;
                }
                env.reconcile_audits(55).await;
                let mut observation = env.app.begin_gateway_ban_observation(10, 55).await;
                observation.observed = utc(T0);
                let first = persist_gateway_ban_observation(
                    &env.app,
                    Some(env.scope.clone()),
                    55,
                    observation,
                    false,
                    {
                        let (app, scope) = (Arc::clone(&env.app), env.scope.clone());
                        async move {
                            if matches!(arrival, "before_commit" | "read_error") {
                                if arrival == "read_error" {
                                    exec_db_sql(
                                        &app.db,
                                        "ALTER TABLE events RENAME TO unavailable_events",
                                    )
                                    .await;
                                }
                                app.queue_gateway_manual_ban_audit_entry(10, 55, AUDIT_1);
                                reconcile_pending_gateway_ban_audits(
                                    &app,
                                    Some(scope.clone()),
                                    10,
                                    55,
                                )
                                .await;
                                assert_eq!(
                                    app.pending_gateway_manual_ban_audit_entries(10, 55),
                                    vec![AUDIT_1]
                                );
                                if arrival == "read_error" {
                                    exec_db_sql(
                                        &app.db,
                                        "ALTER TABLE unavailable_events RENAME TO events",
                                    )
                                    .await;
                                }
                            }
                            db::record_gateway_ban(
                                &app.db,
                                Some(scope),
                                ban_input(55, Some(T0), false),
                            )
                            .await
                        }
                    },
                )
                .await
                .unwrap();
                if arrival == "restart" {
                    env.queue_audit(55, AUDIT_1);
                    env = env.reopen();
                    assert!(env.pending_audits(55).is_empty());
                }
                if matches!(arrival, "after_commit" | "restart") {
                    env.queue_audit(55, AUDIT_1);
                    env.reconcile_audits(55).await;
                }
                assert!(env.pending_audits(55).is_empty(), "{arrival}");
                env.queue_audit(55, AUDIT_1);
                env.queue_audit(55, AUDIT_1);
                assert_eq!(env.pending_audits(55), vec![AUDIT_1]);
                env.reconcile_audits(55).await;
                env.unban(55).await;
                let second = env.record_ban(55, Some(T30), true).await;
                assert_ne!(
                    first, second,
                    "{arrival}: the next ban must get its own row"
                );
                let events = env.ban_events(55).await;
                assert_eq!(events.len(), 2);
                for event in events {
                    let expected = (event.created_at == T0).then(|| AUDIT_1.to_string());
                    assert_eq!(event_audit_id(&event), expected, "{arrival}");
                }
            }
        };

        // 3. Pending audits survive failed row commit and isolate concurrent users.
        let write_failure = async {
            let env = tpl.open("audit_retry");
            env.queue_audit(55, AUDIT_1);
            env.queue_audit(56, AUDIT_1 + 1);
            env.exec_sql("CREATE TRIGGER fail_ban_event BEFORE INSERT ON events BEGIN SELECT RAISE(ABORT, 'injected ban write failure'); END;").await;
            let error = db::record_gateway_ban(
                &env.app.db,
                Some(env.scope.clone()),
                ban_input(55, Some(T0), false),
            )
            .await
            .unwrap_err();
            assert!(format!("{error:#}").contains("injected ban write failure"));
            env.reconcile_audits(55).await;
            assert_eq!(env.pending_audits(55), vec![AUDIT_1]);
            assert!(env.bans().await.is_empty());
            env.exec_sql("DROP TRIGGER fail_ban_event").await;

            let save = |user| {
                let env = &env;
                async move {
                    env.record_ban(user, Some(T0), false).await;
                    env.reconcile_audits(user as u64).await;
                }
            };
            tokio::join!(save(55), save(56));
            for (user, expected) in [(55, AUDIT_1), (56, AUDIT_1 + 1)] {
                assert!(env.pending_audits(user).is_empty());
                let events = env.ban_events(user as i64).await;
                assert_eq!(events.len(), 1);
                assert_eq!(
                    event_audit_id(&events[0]).as_deref(),
                    Some(expected.to_string().as_str())
                );
            }
        };

        tokio::join!(
            late_flight,
            interleaving("before_gateway"),
            interleaving("before_commit"),
            interleaving("after_commit"),
            interleaving("read_error"),
            interleaving("restart"),
            write_failure,
        );
    }

    #[tokio::test]
    async fn gateway_ban_live_path_precheck_and_distinct_manual_bans() {
        let tpl = EnrolledTemplate::new(true).await;
        let run = |late_audit: bool| {
            let tpl = &tpl;
            async move {
                let env = tpl.open("gateway_ban_live");
                env.app.reset_gateway_ban_path_test_phases();
                env.init_member_directory().await;
                let user = test_user(55, "member");
                let record_step = |occurred_at: &'static str, precheck: bool| {
                    let env = &env;
                    async move {
                        if !late_audit {
                            env.reconcile_audits(55).await;
                        }
                        let entries = if late_audit {
                            db::GatewayBanAuditEntries::from(None)
                        } else {
                            db::GatewayBanAuditEntries::Pending(env.pending_audits(55))
                        };
                        let input = db::GatewayBanInput {
                            user_name: Some("member"),
                            ..ban_input(55, Some(occurred_at), precheck)
                        };
                        let write = db::record_gateway_ban_with_audit(
                            &env.app.db,
                            Some(env.scope.clone()),
                            input,
                            entries,
                        )
                        .await
                        .unwrap();
                        if !late_audit {
                            env.reconcile_audits(55).await;
                        }
                        let db::GatewayBanWrite::Recorded { row_id } = write else {
                            panic!(
                                "live-path ban must insert, got {write:?} (late_audit={late_audit})"
                            );
                        };
                        row_id
                    }
                };

                if !late_audit {
                    env.queue_audit(55, AUDIT_1);
                }
                let precheck =
                    gateway_ban_directory_precheck_then_observe(&env.app, 10, &user, 5_000).await;
                assert!(!precheck, "late_audit={late_audit}");
                assert_eq!(
                    env.app.gateway_ban_path_test_phases(),
                    ["precheck", "observe"],
                    "late_audit={late_audit}"
                );
                let first_id = record_step("2024-03-01T00:00:00+00:00", precheck).await;

                if late_audit {
                    assert!(
                        db::reconcile_gateway_manual_ban_audit_entry(
                            &env.app.db,
                            Some(env.scope.clone()),
                            10,
                            55,
                            AUDIT_1,
                        )
                        .await
                        .unwrap()
                    );
                    env.app.drop_gateway_manual_ban_audit_entry(10, 55, AUDIT_1);
                } else {
                    env.queue_audit(55, AUDIT_2);
                }

                let precheck =
                    gateway_ban_directory_precheck_then_observe(&env.app, 10, &user, 35_000).await;
                assert!(precheck, "late_audit={late_audit}");
                if late_audit {
                    assert!(env.pending_audits(55).is_empty());
                    env.unban(55).await;
                }
                let second_id = record_step("2024-03-01T00:00:30+00:00", precheck).await;
                assert_ne!(first_id, second_id, "late_audit={late_audit}");
                let rows = env.bans().await;
                assert_eq!(rows.iter().filter(|r| r.active).count(), 1);
                assert_eq!(rows.iter().find(|r| r.active).unwrap().id, second_id);
            }
        };
        tokio::join!(run(true), run(false));
    }

    #[tokio::test(start_paused = true)]
    async fn role_changes_clear_remembered_discord_targets() {
        let (app, _db) = TestApp::bare("jmg-role-clear");
        let now = tokio::time::Instant::now().into_std();
        let (guild, user) = (42_u64, 99_u64);
        let (bot, other) = (UserId::new(1), UserId::new(2));
        let (role_a, role_b) = (RoleId::new(10), RoleId::new(11));

        let channel = DiscordRestTarget::GuildChannel { guild, channel: 99 };
        app.remembered_discord_targets
            .remember_permanent_for_test(channel, now);
        assert!(app.remembered_discord_targets.blocked(channel, now));
        clear_remembered_if_bot_roles_changed(&app, guild, bot, other, Some(&[role_a]), &[role_a]);
        assert!(app.remembered_discord_targets.blocked(channel, now));
        clear_remembered_if_bot_roles_changed(&app, guild, bot, bot, Some(&[role_a]), &[role_b]);
        assert!(!app.remembered_discord_targets.blocked(channel, now));

        let member = |action| DiscordRestTarget::AutomodMember {
            guild,
            user,
            action,
        };
        let mod_targets = [
            member(AutomodRestAction::Kick),
            member(AutomodRestAction::Ban),
            member(AutomodRestAction::Timeout),
        ];
        let delete = DiscordRestTarget::AutomodDelete { guild, channel: 5 };
        for target in mod_targets.into_iter().chain([delete]) {
            app.remembered_discord_targets
                .remember_permanent_for_test(target, now);
        }
        clear_remembered_if_subject_roles_changed(&app, guild, user, Some(&[role_a]), &[role_a]);
        assert!(
            mod_targets
                .iter()
                .all(|&t| app.remembered_discord_targets.blocked(t, now))
        );
        clear_remembered_if_subject_roles_changed(
            &app,
            guild,
            user,
            Some(&[role_a]),
            &[role_a, role_b],
        );
        assert!(
            mod_targets
                .iter()
                .all(|&t| !app.remembered_discord_targets.blocked(t, now))
        );
        assert!(app.remembered_discord_targets.blocked(delete, now));

        // Cache miss (`None`) conservatively clears remembered moderation actions.
        app.remembered_discord_targets
            .remember_permanent_for_test(mod_targets[0], now);
        assert!(app.remembered_discord_targets.blocked(mod_targets[0], now));
        clear_remembered_if_subject_roles_changed(&app, guild, user, None, &[role_a]);
        assert!(!app.remembered_discord_targets.blocked(mod_targets[0], now));
    }

    #[tokio::test]
    async fn gateway_ban_and_unban_echo_suppression() {
        let tpl = EnrolledTemplate::new(false).await;

        // 1. Failed dispatch releasing ban suppression preserves the manual record & Gateway case.
        let released = async {
            let env = tpl.open("released_ban_echo");
            env.claim_active().await;
            env.app.tenant.activate(env.scope.clone()).await.unwrap();
            let operation = CaseId::new();
            let token = env.app.suppress_next_gateway_case(
                GatewayCaseAction::Ban,
                10,
                20,
                Some(operation.as_str()),
            );
            let captured = env.app.consume_gateway_ban_echo(10, 20);
            env.app.release_gateway_case_suppression(token);
            let echo = captured.resolve();
            let write = env.record_echo_ban(20, &echo).await;
            let recorded_case = if record_unresolved_gateway_observation(echo.suppress_case) {
                crate::cases::record(
                    &env.app,
                    Some(env.scope.clone()),
                    crate::cases::CaseEntry {
                        action: CaseAction::Ban,
                        outcome: CaseOutcome::Succeeded,
                        subject: 20,
                        actor: None,
                        reason: None,
                        evidence: CaseEvidence::Unavailable,
                    },
                    CaseSource::GatewayObservation {
                        observation_id: CaseId::new(),
                    },
                )
                .await
            } else {
                None
            };
            assert_eq!(env.ban_events(20).await.len(), 1);
            let case_id = recorded_case.expect("manual ban needs its Gateway case");
            let (store, scope) = env.app.tenant.live(env.scope.clone()).await.unwrap();
            let case = store
                .case(scope, case_id, crate::tenant::case_limits())
                .await
                .unwrap()
                .unwrap();
            assert!(matches!(case.source, CaseSource::GatewayObservation { .. }));
            let row_id = gateway_ban_row_to_attribute(write).unwrap();
            env.attribute_ban(row_id, 20, 77, Some("moderator"), "manual reason")
                .await;
            let rows = env.bans().await;
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].moderator_id, Some(77));
            assert_eq!(rows[0].reason.as_deref(), Some("manual reason"));
            assert!(!echo.owned_by_bot && echo.operation_id.is_none());
            assert!(env.app.gateway_ban_echo_operation(10, 20).is_none());
        };

        // 2. Delayed ban echo preserves subsequent manual and bot rebans after unban.
        let delayed = |next_operation: Option<&'static str>, application_writes_first: bool| {
            let tpl = &tpl;
            async move {
                let env = tpl.open("delayed_ban_echo");
                db::record_enrolled_ban_with_identity(
                    &env.app.db,
                    Some(env.scope.clone()),
                    enrolled_ban_input(20, 42, "bot", "bot reason"),
                )
                .await
                .unwrap();
                env.app.suppress_next_gateway_case(
                    GatewayCaseAction::Ban,
                    10,
                    20,
                    Some("old-attempt"),
                );
                let delayed = env.app.consume_gateway_ban_echo(10, 20);
                if let Some(op) = next_operation {
                    env.app
                        .suppress_next_gateway_case(GatewayCaseAction::Ban, 10, 20, Some(op));
                }
                env.app.clear_gateway_ban_echo(10, 20);
                let delayed = delayed.resolve();
                assert!(delayed.suppress_case && delayed.owned_by_bot);
                assert_eq!(delayed.operation_id.as_deref(), Some("old-attempt"));
                let old_write = env.record_echo_ban(20, &delayed).await;
                assert!(matches!(old_write, db::GatewayBanWrite::Existing { .. }));

                env.unban(20).await;
                let application_row = if application_writes_first {
                    db::record_enrolled_ban_if_absent(
                        &env.app.db,
                        Some(env.scope.clone()),
                        enrolled_ban_input(20, 42, "bot", "new bot reason"),
                        db::BanRecord::Fresh,
                        next_operation,
                    )
                    .await
                    .unwrap()
                } else {
                    None
                };
                let next = env.app.consume_gateway_ban_echo(10, 20).resolve();
                assert_eq!(
                    record_unresolved_gateway_observation(next.suppress_case),
                    next_operation.is_none()
                );
                assert_eq!(next.owned_by_bot, next_operation.is_some());
                assert_eq!(next.operation_id.as_deref(), next_operation);
                let write = env.record_echo_ban(20, &next).await;
                let events = env.ban_events(20).await;
                let (row_id, expected_mod, expected_reason) =
                    if let Some(operation) = next_operation {
                        assert!(events.is_empty());
                        assert!(gateway_ban_row_to_attribute(write).is_none());
                        let row_id = match (write, application_row) {
                            (db::GatewayBanWrite::Existing { row_id }, Some(saved)) => {
                                assert_eq!(row_id, saved);
                                row_id
                            }
                            (db::GatewayBanWrite::OwnedByBot { row_id }, None) => {
                                let completed = db::record_enrolled_ban_if_absent(
                                    &env.app.db,
                                    Some(env.scope.clone()),
                                    enrolled_ban_input(20, 42, "bot", "new bot reason"),
                                    db::BanRecord::Fresh,
                                    Some(operation),
                                )
                                .await
                                .unwrap();
                                assert_eq!(completed, Some(row_id));
                                row_id
                            }
                            other => panic!("unexpected bot reban writes: {other:?}"),
                        };
                        (row_id, 42, "new bot reason")
                    } else {
                        assert_eq!(events.len(), 1);
                        let row_id = gateway_ban_row_to_attribute(write).unwrap();
                        env.attribute_ban(row_id, 20, 77, Some("moderator"), "manual reason")
                            .await;
                        (row_id, 77, "manual reason")
                    };
                let rows = env.bans().await;
                assert_eq!(rows.len(), 2);
                assert_eq!(rows.iter().filter(|r| r.active).count(), 1);
                let row = rows.iter().find(|r| r.id == row_id).unwrap();
                assert!(row.active);
                assert_eq!(row.moderator_id, Some(expected_mod));
                assert_eq!(row.reason.as_deref(), Some(expected_reason));
            }
        };

        // 3. Dashboard unban echo suppresses gateway unban so one event records the dashboard actor.
        let dashboard_unban = async {
            let env = tpl.open("dashboard_unban_echo");
            env.app.activation.mark_lock_held(true);
            env.app.tenant.activate(env.scope.clone()).await.unwrap();
            db::record_enrolled_ban_with_identity(
                &env.app.db,
                Some(env.scope.clone()),
                enrolled_ban_input(99, 1, "mod", "spam"),
            )
            .await
            .unwrap();
            let _token = env
                .app
                .suppress_next_gateway_case(GatewayCaseAction::Unban, 10, 99, None);
            env.unban(99).await;
            let suppressed =
                env.app
                    .consume_gateway_case_suppression(GatewayCaseAction::Unban, 10, 99);
            assert!(suppressed);
            if !suppressed {
                db::record_gateway_unban_event(&env.app.db, Some(env.scope.clone()), 99, None)
                    .await
                    .unwrap();
            }
            db::insert_event(
                &env.app.db,
                10,
                "member_unban",
                Some(99),
                Some(42),
                &serde_json::json!({"source": "dashboard"}),
            )
            .await
            .unwrap();
            let (count, actor): (i64, Option<i64>) = env
                .app
                .db
                .with_conn(|conn| {
                    let count = conn.query_row(
                        "SELECT COUNT(*) FROM events WHERE guild_id=10 AND event_type='member_unban'",
                        (),
                        |r| Ok(r.get(0)?),
                    )?;
                    let actor = conn.query_row(
                        "SELECT actor_id FROM events WHERE guild_id=10 AND event_type='member_unban' LIMIT 1",
                        (),
                        |r| Ok(r.get(0)?),
                    )?;
                    Ok((count, actor))
                })
                .await
                .unwrap();
            assert_eq!((count, actor), (1, Some(42)));
        };

        tokio::join!(
            released,
            delayed(None, false),
            delayed(Some("new-attempt"), false),
            delayed(Some("new-attempt"), true),
            dashboard_unban,
        );
    }

    #[tokio::test]
    async fn departure_duration_respects_directory_decision_and_fallbacks() {
        let env = TestApp::enrolled("departure_unknown").await;
        env.init_member_directory().await;
        let (store, scope) = env.app.tenant.live(env.scope.clone()).await.unwrap();
        store
            .observe_member(
                scope,
                MemberObservation {
                    user_id: 7,
                    username: None,
                    global_name: None,
                    nickname: None,
                    joined_at_ms: None,
                    observed_at_ms: 2_000,
                    is_join: false,
                },
            )
            .await
            .unwrap();
        let user = test_user(7, "");
        let saved = crate::member_directory::observe_departure(&env.app, 10, &user, 5_000, None)
            .await
            .unwrap();
        assert!(
            matches!(&saved, MemberDepartureDecision::Applied(Some(d)) if d.joined_at_ms.is_none())
        );
        let no_stay =
            crate::member_directory::observe_departure(&env.app, 10, &user, 5_000, Some(1_000))
                .await
                .unwrap();
        assert!(matches!(no_stay, MemberDepartureDecision::Applied(None)));

        let departed_at = chrono::DateTime::from_timestamp_millis(5_000).unwrap();
        for (decision, payload) in [(&no_stay, Some(1_000)), (&saved, None)] {
            env.app.member_joins.remember(
                10,
                7,
                Some(serenity::all::Timestamp::from_unix_timestamp(1).unwrap()),
            );
            let cached = env
                .app
                .member_joins
                .take(10, 7)
                .map(|j| j.timestamp_millis());
            let vars = logging::member_join_vars_ms(
                departure_joined_at_ms(Some(decision), payload, cached),
                departed_at,
            );
            assert_eq!(vars["joined"], "Unavailable");
            assert_eq!(vars["duration"], "Unavailable");
        }

        let known_stay = MemberDepartureDecision::Applied(Some(MemberDeparture {
            user_id: 7,
            joined_at_ms: Some(100),
            departed_at_ms: 300,
            completed_stay_ms: Some(200),
        }));
        let ambiguous = MemberDepartureDecision::NeedsVerification;
        assert_eq!(
            departure_joined_at_ms(None, Some(1_000), Some(2_000)),
            Some(1_000)
        );
        assert_eq!(departure_joined_at_ms(None, None, Some(2_000)), Some(2_000));
        assert_eq!(
            departure_joined_at_ms(Some(&ambiguous), Some(200), Some(100)),
            None
        );
        assert_eq!(
            departure_joined_at_ms(Some(&known_stay), None, None),
            Some(100)
        );
        assert_eq!(
            departure_joined_at_ms(Some(&known_stay), Some(200), None),
            Some(100)
        );
    }

    #[test]
    fn gateway_update_looks_up_only_the_author_fallbacks_it_needs() {
        let mut event: MessageUpdateEvent = serde_json::from_value(serde_json::json!({
            "id": "123", "channel_id": "456", "guild_id": "789"
        }))
        .unwrap();
        let resolve = |event: &MessageUpdateEvent, text, image, snip, visited: &[&str]| {
            let lookups = RefCell::new(Vec::new());
            let observe = |src, g, c, m| {
                assert_eq!((g, c, m), (789, 456, 123));
                lookups.borrow_mut().push(src);
            };
            let authors = select_update_authors(
                event,
                |g, c, m| {
                    observe("text", g, c, m);
                    text
                },
                |g, c, m| {
                    observe("image", g, c, m);
                    image
                },
                |g, c, m| {
                    observe("snippet", g, c, m);
                    snip
                },
            );
            assert_eq!(lookups.into_inner(), visited);
            authors
        };

        let (snip, all) = (Some((4, false)), &["text", "image", "snippet"][..]);
        event.author = Some(test_user(1, ""));
        assert_eq!(
            resolve(&event, Some(2), Some(3), snip, &[]),
            (Some(1), Some(1))
        );
        event.author = None;
        assert_eq!(
            resolve(&event, Some(2), Some(3), snip, &["text"]),
            (Some(2), Some(2))
        );
        assert_eq!(
            resolve(&event, None, Some(3), snip, &["text", "image"]),
            (Some(3), Some(3))
        );
        assert_eq!(resolve(&event, None, None, snip, all), (Some(4), None));
        event.edited_timestamp = Some(serenity::model::Timestamp::from_unix_timestamp(1).unwrap());
        assert_eq!(resolve(&event, None, None, snip, all), (Some(4), Some(4)));
        assert_eq!(resolve(&event, None, None, None, all), (None, None));
        event.guild_id = None;
        assert_eq!(resolve(&event, Some(2), Some(3), snip, &[]), (None, None));
    }

    #[test]
    fn webhook_snippet_author_stays_available_to_logging_but_not_detectors() {
        let (app, _db) = TestApp::bare("webhook_snip");
        logging::remember_message_create(&app, 789, 456, 123, Some(42), true);
        let mut update: MessageUpdateEvent = serde_json::from_value(serde_json::json!({
            "id": "123", "channel_id": "456", "guild_id": "789",
            "edited_timestamp": "2026-09-21T00:00:01.000Z",
            "attachments": [{
                "id": "1", "filename": "image.jpg", "size": 100,
                "url": "https://cdn.discordapp.com/attachments/456/1/image.jpg",
                "proxy_url": "https://cdn.discordapp.com/attachments/456/1/image.jpg"
            }]
        }))
        .unwrap();
        logging::remember_message_update(&app, &update, Some(42));
        let resolve = |event: &MessageUpdateEvent| {
            select_update_authors(
                event,
                |g, c, m| app.text_spam.author_of(g, c, m),
                |g, c, m| app.image_spam.author_of(g, c, m),
                |g, c, m| logging::known_message_identity(&app, g, c, m),
            )
        };
        assert_eq!(resolve(&update), (Some(42), None));
        update.edited_timestamp = None;
        assert_eq!(resolve(&update), (Some(42), None));
        update.channel_id = ChannelId::new(457);
        assert_eq!(resolve(&update), (None, None));
    }

    async fn stub_discord_context(
        app: &Arc<BotState>,
        replace: bool,
    ) -> (
        serenity::client::Context,
        tokio::sync::oneshot::Receiver<db::GuildEnrollment>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let (replaced, replacement) = tokio::sync::oneshot::channel();
        let app = Arc::clone(app);
        tokio::spawn(async move {
            let mut replaced = Some(replaced);
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut request = Vec::new();
                let mut buf = [0u8; 4096];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    request.extend_from_slice(&buf[..n]);
                }
                if replace && let Some(replaced) = replaced.take() {
                    db::retire_guild_enrollment(&app.db, 10, 100).await.unwrap();
                    let next = db::enroll_guild(&app.db, 10, 200).await.unwrap().unwrap();
                    let _ = replaced.send(next);
                }
                let body = r#"{"code":10003,"message":"Unknown Channel"}"#;
                let response = format!(
                    "HTTP/1.1 404 Fixture\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            }
        });
        let http = Arc::new(
            serenity::http::HttpBuilder::new("fixture")
                .proxy(format!("http://{address}"))
                .application_id(ApplicationId::new(1))
                .ratelimiter_disabled(true)
                .build(),
        );
        let ctx = crate::commands::mod_reason_dm::fixture_context_for_dm_order_test(
            http,
            Arc::new(serenity::cache::Cache::new()),
        )
        .await;
        (ctx, replacement)
    }

    async fn member_counts(app: &BotState, enrollment: db::GuildEnrollment) -> (i64, i64) {
        let analytics = db::enrolled_guild_analytics(&app.db, enrollment, 1)
            .await
            .unwrap();
        (analytics.series[0].joins, analytics.series[0].leaves)
    }

    #[tokio::test]
    async fn member_counters_track_fallback_leaves_and_stay_with_observing_enrollment() {
        let tpl = EnrolledTemplate::new(false).await;
        let user: User = serde_json::from_value(serde_json::json!({
            "id": "99", "username": "member", "discriminator": "0001", "avatar": null
        }))
        .unwrap();

        let fallback_leave = async {
            let env = tpl.open("leave_counter");
            env.claim_active().await;
            let (ctx, _) = stub_discord_context(&env.app, false).await;
            Handler {
                app: Arc::clone(&env.app),
            }
            .guild_member_removal(ctx, GuildId::new(10), user.clone(), None)
            .await;
            assert_eq!(member_counts(&env.app, env.scope.clone()).await, (0, 1));
        };
        let rebind = |event: &'static str| {
            let (tpl, user) = (&tpl, user.clone());
            async move {
                let env = tpl.open("counter_rebind");
                env.claim_active().await;
                db::upsert_log_channel(&env.app.db, 10, event, 999)
                    .await
                    .unwrap();
                let (ctx, replacement) = stub_discord_context(&env.app, true).await;
                let handler = Handler {
                    app: Arc::clone(&env.app),
                };
                if event == "member_join" {
                    let member = serde_json::from_value(serde_json::json!({
                        "guild_id": "10",
                        "user": {"id": "99", "username": "member", "discriminator": "0001", "avatar": null},
                        "roles": [], "joined_at": "2026-01-01T00:00:00Z", "deaf": false, "mute": false, "flags": 0
                    }))
                    .unwrap();
                    handler.guild_member_addition(ctx, member).await;
                } else {
                    handler
                        .guild_member_removal(ctx, GuildId::new(10), user, None)
                        .await;
                }
                let replacement = replacement.await.expect("log delivery reached Discord");
                assert_eq!(
                    member_counts(&env.app, replacement).await,
                    (0, 0),
                    "{event}"
                );
            }
        };
        tokio::join!(
            fallback_leave,
            rebind("member_join"),
            rebind("member_leave")
        );
    }

    fn gateway_config_events(
        app: &Arc<BotState>,
        ctx: &serenity::client::Context,
    ) -> (
        impl Fn(u64, i64) -> Guild + use<>,
        impl Fn(u64, bool) -> UnavailableGuild + use<>,
    ) {
        let _gateway = ConfigCacheGateway::new(app);
        let collector = Arc::new(ConfigCacheGateway::collector(
            Arc::downgrade(app),
            ctx.shard_id,
        ));
        let (creates, cache_c, cache_d) = (
            Arc::clone(&collector),
            Arc::clone(&ctx.cache),
            Arc::clone(&ctx.cache),
        );
        let create = move |guild, joined_at_ns| {
            let mut cached = Guild::default();
            cached.id = GuildId::new(guild);
            cached.joined_at = chrono::DateTime::from_timestamp_nanos(joined_at_ns).into();
            let mut event: GuildCreateEvent =
                serde_json::from_value(serde_json::to_value(cached).unwrap()).unwrap();
            assert!((creates.0)(&Event::GuildCreate(event.clone())));
            cache_c.update(&mut event);
            event.guild
        };
        let delete = move |guild: u64, unavailable| {
            let mut event: GuildDeleteEvent = serde_json::from_value(
                serde_json::json!({"id": guild.to_string(), "unavailable": unavailable}),
            )
            .unwrap();
            assert!((collector.0)(&Event::GuildDelete(event.clone())));
            cache_d.update(&mut event);
            event.guild
        };
        (create, delete)
    }

    fn run_single_blocking_worker<R>(future: impl std::future::Future<Output = R>) -> R {
        tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap()
            .block_on(future)
    }

    async fn hold_in_flight_config_load<T>(
        mut load: std::pin::Pin<&mut impl std::future::Future>,
        while_blocked: impl FnOnce() -> T,
    ) -> T {
        let (started, running) = tokio::sync::oneshot::channel();
        let (release, blocked) = std::sync::mpsc::channel();
        let worker = tokio::task::spawn_blocking(move || {
            started.send(()).unwrap();
            let _ = blocked.recv();
        });
        running.await.unwrap();
        tokio::select! {
            biased;
            _ = load.as_mut() => panic!("config load finished while its blocking worker was held"),
            _ = std::future::ready(()) => {}
        }
        let result = while_blocked();
        release.send(()).unwrap();
        worker.await.unwrap();
        result
    }

    #[test]
    fn config_cache_departure_fencing() {
        let tpl = run_single_blocking_worker(EnrolledTemplate::new(false));

        // 1. Confirmed departure releases compiled config and fences in-flight loads across rejoin.
        run_single_blocking_worker(async {
            let env = tpl.open("config_departure");
            let (ctx, create, delete) = env.config_session().await;
            create(10, 100);
            let handler = Handler {
                app: Arc::clone(&env.app),
            };
            let loaded = env.get_config(10).await;
            let released = Arc::downgrade(&loaded);
            handler
                .guild_delete(ctx.clone(), delete(10, true), None)
                .await;
            assert!(env.last_known_is(10, &loaded));
            create(10, 100);
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(16)).await;

            let mut stale = Box::pin(env.app.configs.get(&env.app.db, 10));
            let departure = hold_in_flight_config_load(stale.as_mut(), || {
                let d = delete(10, false);
                assert!(env.app.configs.last_known(10).is_none());
                d
            })
            .await;
            drop(loaded);

            create(10, 200);
            let rejoined = env.get_config(10).await;
            handler.guild_delete(ctx.clone(), departure, None).await;
            let late = stale.await.unwrap();
            assert!(!Arc::ptr_eq(&late, &rejoined));
            let late_weak = Arc::downgrade(&late);
            drop(late);
            assert!(late_weak.upgrade().is_none());
            assert!(released.upgrade().is_none());
            assert!(env.last_known_is(10, &rejoined));
            let rejoined_weak = Arc::downgrade(&rejoined);
            drop(rejoined);
            delete(10, false);
            assert!(rejoined_weak.upgrade().is_none());
        });

        // 2. Confirmed departure during an outage fences pending loads and delayed create callbacks.
        run_single_blocking_worker(async {
            let env = tpl.open("config_departure_outage");
            let (ctx, create, delete) = env.config_session().await;
            let delayed_create = create(10, 100);
            let handler = Handler {
                app: Arc::clone(&env.app),
            };
            handler
                .guild_delete(ctx.clone(), delete(10, true), None)
                .await;
            let mut pending = Box::pin(env.app.configs.get(&env.app.db, 10));
            let departure =
                hold_in_flight_config_load(pending.as_mut(), || delete(10, false)).await;

            handler.guild_delete(ctx.clone(), departure, None).await;
            handler
                .guild_create(ctx.clone(), delayed_create, Some(false))
                .await;
            drop(env.get_config(10).await);
            assert!(env.app.configs.last_known(10).is_none());

            create(10, 200);
            delete(10, true);
            let during_outage = env.get_config(10).await;
            let old = pending.await.unwrap();
            assert!(!Arc::ptr_eq(&old, &during_outage));
            let old_weak = Arc::downgrade(&old);
            drop(old);
            assert!(old_weak.upgrade().is_none());
            assert!(env.last_known_is(10, &during_outage));
        });

        // 3. Another guild's departure preserves an active guild's in-flight cold load.
        run_single_blocking_worker(async {
            let env = tpl.open("config_departure_other");
            let (_ctx, create, delete) = env.config_session().await;
            create(10, 100);
            create(11, 100);
            let mut cold = Box::pin(env.app.configs.get(&env.app.db, 11));
            hold_in_flight_config_load(cold.as_mut(), || {
                delete(10, false);
            })
            .await;
            let loaded = cold.await.unwrap();
            assert!(env.last_known_is(11, &loaded));
        });
    }

    #[cfg(debug_assertions)]
    async fn buffer_primary_config_read(
        db: &Db,
        guild: i64,
        read: std::pin::Pin<&mut impl std::future::Future>,
    ) {
        db.test_inject_next_config_snapshot(
            db::load_config_parts_with_version(db, guild).await.unwrap(),
        );
        hold_in_flight_config_load(read, || {}).await;
        db.with_conn(|_| Ok(())).await.unwrap();
    }

    #[cfg(debug_assertions)]
    #[test]
    fn primary_config_read_invalidation_and_departure_fencing() {
        let tpl = run_single_blocking_worker(EnrolledTemplate::new(false));

        // 1. Primary read recovers after one invalidation and seeds cache + fallback.
        run_single_blocking_worker(async {
            let env = tpl.open("primary_config_invalidation");
            let (_ctx, create, _) = env.config_session().await;
            create(10, 100);
            env.patch_prefix(10, "updated!").await;
            let reader = Db::open(env.path(), 1).unwrap();
            let mut pending = Box::pin(env.app.configs.get(&reader, 10));
            buffer_primary_config_read(&reader, 10, pending.as_mut()).await;
            env.app.invalidate_configs();
            let loaded = pending.await.expect("one invalidation must allow recovery");
            assert_eq!(loaded.settings.prefix, "updated!");
            assert!(env.last_known_is(10, &loaded));
            assert!(Arc::ptr_eq(
                &env.app.configs.get(&reader, 10).await.unwrap(),
                &loaded
            ));
            drop(reader);
        });

        // 2. Late primary read from a departed membership preserves current revision and fallbacks.
        run_single_blocking_worker(async {
            let env = tpl.open("departed_primary_config");
            let (_ctx, create, delete) = env.config_session().await;
            create(10, 100);
            create(11, 100);
            env.patch_prefix(10, "previous!").await;
            let old_reader = Db::open(env.path(), 1).unwrap();
            let mut late = Box::pin(env.app.configs.get(&old_reader, 10));
            buffer_primary_config_read(&old_reader, 10, late.as_mut()).await;

            delete(10, false);
            env.patch_prefix(10, "rejoined!").await;
            create(10, 200);
            let rejoined = env.get_config(10).await;
            let other = env.get_config(11).await;
            assert_eq!(rejoined.settings.prefix, "rejoined!");

            let late = late.await;
            assert!(env.last_known_is(10, &rejoined));
            assert!(env.last_known_is(11, &other));
            assert_eq!(late.unwrap().settings.prefix, "rejoined!");
            drop(old_reader);
        });
    }
}

#[cfg(test)]
mod rate_limit_tests {
    use super::tests::{TempDb, open_state};
    use super::{
        Handler, RateLimitWait, member_sync_deadline_ms, message_mention_counts,
        note_rate_limit_wait, observe_member_sync_rate_limit_wait, redact_rate_limit_path,
        with_member_sync_fixture_now,
    };
    use crate::db::Db;
    use crate::logging::{CoreTemplate, persistence_log_tests::CapturedLog};
    use crate::state::BotState;
    use jmodguard::db::SqlExecutor;
    use serenity::http::{LightMethod, Route};
    use serenity::model::id::{ApplicationId, InteractionId, MessageId, WebhookId};
    use std::sync::Arc;
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};
    use tracing::instrument::WithSubscriber;

    const NOW_MS: i64 = 1_900_000_000_000;
    const TOKEN_A: &str = "synthetic_token_r4303412353";
    const TOKEN_B: &str = "synthetic_token_r4303412353_other";

    fn wait(secs: u64, method: LightMethod, path: &str, global: bool) -> RateLimitWait {
        RateLimitWait {
            timeout: Duration::from_secs(secs),
            method,
            path: path.into(),
            global,
        }
    }

    struct RateLimitFixture {
        // Drop Handler/BotState before TempDb removes SQLite files.
        handler: Handler,
        app: Arc<BotState>,
        db: TempDb,
    }

    impl RateLimitFixture {
        fn open(core: Option<&CoreTemplate>) -> Self {
            let db = TempDb::unique("rate_limit_hook");
            if let Some(core) = core {
                core.copy_to(db.path());
            }
            let app = open_state(db.path());
            let handler = Handler {
                app: Arc::clone(&app),
            };
            Self { handler, app, db }
        }

        fn with_bot_id(core: Option<&CoreTemplate>, bot_id: i64) -> Self {
            let fx = Self::open(core);
            fx.app.member_sync_bot_id.store(bot_id, Ordering::Relaxed);
            fx
        }

        async fn record(&self, secs: u64, path: &str, global: bool, log: Option<&CapturedLog>) {
            let fut =
                self.handler
                    .record_rate_limit_wait(wait(secs, LightMethod::Get, path, global));
            if let Some(log) = log {
                fut.with_subscriber(log.dispatch()).await;
            } else {
                fut.await;
            }
        }

        fn until_ms(&self) -> i64 {
            self.app
                .member_sync_rate_limit_until_ms
                .load(Ordering::Relaxed)
        }

        fn epochs(&self) -> (u64, u64) {
            (
                self.app
                    .member_sync_rate_limit_epoch
                    .load(Ordering::Acquire),
                self.app
                    .member_sync_rate_limit_persisted_epoch
                    .load(Ordering::Acquire),
            )
        }

        async fn pacing(&self, bot_id: i64) -> Option<i64> {
            pacing_deadline(&self.app, bot_id).await
        }

        async fn set_reject_trigger(&self, install: bool) {
            let sql = if install {
                "CREATE TRIGGER reject_pacing_extend BEFORE UPDATE ON member_sync_pacing BEGIN SELECT RAISE(ABORT, 'fixture pacing failure'); END;"
            } else {
                "DROP TRIGGER reject_pacing_extend;"
            };
            self.app
                .db
                .with_conn(|c| c.execute_batch_bounded(sql, 65_536))
                .await
                .unwrap();
        }

        async fn wait_epoch_persisted(&self, timeout: Duration) {
            tokio::time::timeout(timeout, async {
                while self.epochs().0 != self.epochs().1 {
                    self.app.member_sync_pacing_persisted.notified().await;
                }
            })
            .await
            .expect("member sync pacing epoch must be acknowledged");
        }

        fn note(&self, method: LightMethod, path: &str, global: bool, at: Instant) -> bool {
            note_rate_limit_wait(&self.app, &wait(1, method, path, global), at)
        }

        fn keys(&self) -> Vec<String> {
            self.app.rate_limit_waits.lock().keys().cloned().collect()
        }
    }

    async fn pacing_deadline(app: &BotState, bot_id: i64) -> Option<i64> {
        app.db
            .with_conn(move |conn| {
                let present: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM member_sync_pacing WHERE bot_id=?1",
                    [bot_id],
                    |r| Ok(r.get(0)?),
                )?;
                if present == 0 {
                    return Ok(None);
                }
                conn.query_row(
                    "SELECT request_after_ms FROM member_sync_pacing WHERE bot_id=?1",
                    [bot_id],
                    |r| Ok(r.get(0)?),
                )
                .map(Some)
            })
            .await
            .unwrap()
    }

    fn rate_limit_wait_lines(text: &str) -> usize {
        text.lines()
            .filter(|line| line.contains("rate-limit wait"))
            .count()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hook_saves_persists_concurrently_and_monotonically_extends_member_deadline() {
        let core = CoreTemplate::new();

        // 1. Simulated clock persistence, log fields, duplicate suppression, and reopen enforcement.
        let simulated_and_reopen = async {
            let fx = RateLimitFixture::with_bot_id(Some(&core), 42);
            let log = CapturedLog::default();
            let member_wait = wait(60, LightMethod::Get, "/guilds/1/members", false);
            with_member_sync_fixture_now(
                NOW_MS,
                fx.handler.record_rate_limit_wait(member_wait.clone()),
            )
            .with_subscriber(log.dispatch())
            .await;
            let stored = fx.until_ms();
            assert_eq!(stored, NOW_MS + 60_000);
            assert_eq!(fx.pacing(42).await, Some(stored));
            let text = log.text();
            assert_eq!(rate_limit_wait_lines(&text), 1);
            assert!(
                text.contains("WARN") && text.contains("/guilds/1/members") && text.contains("Get")
            );
            assert!(!text.contains("429"));

            with_member_sync_fixture_now(NOW_MS, fx.handler.record_rate_limit_wait(member_wait))
                .with_subscriber(log.dispatch())
                .await;
            assert_eq!(rate_limit_wait_lines(&log.text()), 1);
            assert_eq!(fx.until_ms(), stored);

            let db_path = fx.app.db.path().to_path_buf();
            let _keep_db = fx.db;
            drop(fx.handler);
            drop(fx.app);

            let reopened = Db::open(&db_path, 2).unwrap();
            for (now, allowed) in [(stored - 1, false), (stored, true)] {
                assert_eq!(
                    crate::db::claim_member_sync_request(
                        &reopened,
                        42,
                        "after-restart".into(),
                        now,
                        15_000,
                        90_000,
                    )
                    .await
                    .unwrap()
                    .is_some(),
                    allowed
                );
            }
        };

        // 2. Late shorter wait cannot shorten the deadline; a later longer wait extends it.
        let monotonic = async {
            let fx = RateLimitFixture::with_bot_id(Some(&core), 42);
            let log = CapturedLog::default();
            fx.record(90, "/guilds/1/members", false, Some(&log)).await;
            let high = fx.until_ms();
            fx.record(10, "/guilds/1/members", false, Some(&log)).await;
            assert_eq!(fx.until_ms(), high);
            assert_eq!(fx.pacing(42).await, Some(high));
            fx.record(120, "/guilds/1/bans", false, Some(&log)).await;
            let newer = fx.until_ms();
            assert!(newer > high);
            assert_eq!(fx.pacing(42).await, Some(newer));
        };

        // 3. Concurrent routes commit the maximum eligible deadline across tasks.
        let concurrent = async {
            let fx = RateLimitFixture::with_bot_id(Some(&core), 42);
            let log = CapturedLog::default();
            let dispatch = log.dispatch();
            let handler = Arc::new(fx.handler);
            let mut joins = Vec::new();
            for (secs, path) in [
                (30, "/guilds/1/members"),
                (90, "/guilds/1/bans"),
                (120, "/channels/9/messages"),
            ] {
                let (handler, dispatch) = (Arc::clone(&handler), dispatch.clone());
                joins.push(tokio::spawn(async move {
                    with_member_sync_fixture_now(
                        NOW_MS,
                        handler.record_rate_limit_wait(wait(secs, LightMethod::Get, path, false)),
                    )
                    .with_subscriber(dispatch)
                    .await;
                }));
            }
            for join in joins {
                join.await.unwrap();
            }
            let stored = fx
                .app
                .member_sync_rate_limit_until_ms
                .load(Ordering::Relaxed);
            assert_eq!(stored, NOW_MS + 90_000);
            assert_eq!(pacing_deadline(&fx.app, 42).await, Some(stored));
            assert_eq!(rate_limit_wait_lines(&log.text()), 3);
        };
        tokio::join!(simulated_and_reopen, monotonic, concurrent);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn route_filter_arms_member_sync_only_for_eligible_routes_and_redacts_webhooks() {
        let core = CoreTemplate::new();

        // 1. Standard route filtering (including thread-members non-match).
        let standard = async {
            let fx = RateLimitFixture::with_bot_id(Some(&core), 42);
            let log = CapturedLog::default();
            fx.record(5, "/channels/1/messages", false, Some(&log))
                .await;
            assert_eq!(fx.until_ms(), 0);
            assert_eq!(fx.pacing(42).await, None);
            assert_eq!(rate_limit_wait_lines(&log.text()), 1);

            let mut previous = 0;
            for (secs, path, global) in [
                (30, "/guilds/1/members", false),
                (60, "/guilds/1/bans", false),
                (90, "/guilds/1/audit-logs", false),
                (120, "/gateway/bot", true),
            ] {
                fx.record(secs, path, global, Some(&log)).await;
                let stored = fx.until_ms();
                assert!(stored > previous, "{path}");
                assert_eq!(fx.pacing(42).await, Some(stored));
                previous = stored;
            }
            fx.record(150, "/channels/1/thread-members", false, Some(&log))
                .await;
            assert_eq!(fx.until_ms(), previous);
            assert_eq!(fx.pacing(42).await, Some(previous));
            let text = log.text();
            assert_eq!(rate_limit_wait_lines(&text), 6);
            assert!(!text.contains("429"));
        };

        // 2. Webhook token segments matching route keywords never arm member sync and are redacted.
        let webhooks = async {
            let fx = RateLimitFixture::with_bot_id(Some(&core), 42);
            let log = CapturedLog::default();
            for suffix in ["members", "bans", "audit-logs"] {
                let path = format!("https://discord.com/api/v10/webhooks/42/{suffix}");
                fx.record(30, &path, false, Some(&log)).await;
                assert_eq!(fx.until_ms(), 0);
                assert_eq!(fx.pacing(42).await, None);
            }
            fx.record(60, "/guilds/1/members", false, Some(&log)).await;
            let members_deadline = fx.until_ms();
            assert!(members_deadline > 0);
            assert_eq!(fx.pacing(42).await, Some(members_deadline));

            let global_wh = format!("https://discord.com/api/v10/webhooks/42/{TOKEN_A}");
            fx.record(90, &global_wh, true, Some(&log)).await;
            assert!(fx.until_ms() > members_deadline);
            let text = log.text();
            for forbidden in [
                TOKEN_A,
                "/webhooks/42/members",
                "/webhooks/42/bans",
                "/webhooks/42/audit-logs",
            ] {
                assert!(!text.contains(forbidden), "leaked {forbidden}: {text}");
            }
        };
        tokio::join!(standard, webhooks);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn failed_pacing_write_rolls_back_and_recovers_across_retry_paths() {
        let core = CoreTemplate::new();
        let run = |mode: &'static str| {
            let core = &core;
            async move {
                let fx = RateLimitFixture::open(Some(core));
                if mode == "republish_bot_id" {
                    fx.app.publish_member_sync_bot_id(42).await;
                    assert_eq!(fx.pacing(42).await, None, "{mode}");
                } else {
                    fx.app.member_sync_bot_id.store(42, Ordering::Relaxed);
                }
                let log = CapturedLog::default();
                fx.record(30, "/guilds/1/members", false, Some(&log)).await;
                let kept = fx.pacing(42).await.unwrap();

                fx.set_reject_trigger(true).await;
                fx.record(90, "/guilds/1/bans", false, Some(&log)).await;
                let pending = fx.until_ms();
                assert!(pending > kept, "{mode}");
                assert_eq!(fx.pacing(42).await, Some(kept), "{mode}");
                let (epoch, persisted) = fx.epochs();
                assert!(epoch > persisted, "{mode}");
                assert!(log.text().contains("/guilds/1/bans"), "{mode}");

                fx.set_reject_trigger(false).await;
                match mode {
                    "next_wait" => {
                        fx.record(90, "/guilds/1/bans", false, None).await;
                        let final_deadline = fx.until_ms();
                        assert!(final_deadline >= pending, "{mode}");
                        assert_eq!(fx.pacing(42).await, Some(final_deadline), "{mode}");
                    }
                    "republish_bot_id" => {
                        fx.app.publish_member_sync_bot_id(42).await;
                        assert_eq!(fx.until_ms(), pending, "{mode}");
                        assert_eq!(fx.pacing(42).await, Some(pending), "{mode}");
                        let (e, p) = fx.epochs();
                        assert_eq!(e, p);
                    }
                    "background_retry" => {
                        fx.wait_epoch_persisted(Duration::from_secs(5)).await;
                        assert_eq!(fx.until_ms(), pending, "{mode}");
                        assert_eq!(fx.pacing(42).await, Some(pending), "{mode}");
                    }
                    _ => unreachable!(),
                }
            }
        };
        tokio::join!(
            run("next_wait"),
            run("republish_bot_id"),
            run("background_retry")
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn member_sync_pacing_publication_and_exit_handoff() {
        use serenity::all::{Cache, CurrentUser, UserUpdateEvent};
        let core = CoreTemplate::new();

        // 1. Missing bot_id stays silent without persisting until member_sync::run publishes it.
        let publish = async {
            let fx = RateLimitFixture::open(Some(&core));
            assert_eq!(fx.app.member_sync_bot_id.load(Ordering::Relaxed), 0);
            let log = CapturedLog::default();
            fx.record(60, "/guilds/1/members", false, Some(&log)).await;
            let stored = fx.until_ms();
            assert!(stored > 0);
            let (epoch, persisted) = fx.epochs();
            assert!(epoch > 0 && persisted == 0);
            assert_eq!(fx.pacing(42).await, None);
            assert_eq!(fx.pacing(0).await, None);
            let text = log.text();
            assert_eq!(rate_limit_wait_lines(&text), 1);
            assert!(!text.contains("failed to persist") && !text.contains("429"));

            let cache = Arc::new(Cache::new());
            let mut user = CurrentUser::default();
            user.id = serenity::model::id::UserId::new(42);
            let mut event: UserUpdateEvent =
                serde_json::from_value(serde_json::to_value(user).unwrap()).unwrap();
            cache.update(&mut event);

            let worker = tokio::spawn(crate::member_sync::run(
                Arc::clone(&fx.app),
                Arc::new(serenity::http::Http::new("unused")),
                cache,
            ));
            fx.wait_epoch_persisted(Duration::from_secs(5)).await;
            worker.abort();
            let _ = worker.await;
            assert_eq!(fx.epochs(), (epoch, epoch));
            assert_eq!(fx.pacing(42).await, Some(stored));
        };

        // 2. Exit handoff reclaims an epoch armed while the previous persist task is exiting.
        let handoff = async {
            let fx = RateLimitFixture::with_bot_id(Some(&core), 42);
            let at_exit = Arc::new(tokio::sync::Notify::new());
            let (release_exit, exit_released) = std::sync::mpsc::channel::<()>();
            let exit_released = parking_lot::Mutex::new(exit_released);
            fx.app
                .set_member_sync_rate_limit_persist_exit_hook(Some(Arc::new({
                    let at_exit = Arc::clone(&at_exit);
                    move || {
                        at_exit.notify_one();
                        let _ = exit_released.lock().recv();
                    }
                })));
            fx.record(2, "/guilds/1/members", false, None).await;
            tokio::time::timeout(Duration::from_secs(5), at_exit.notified())
                .await
                .expect("persist task must reach exit handoff");
            assert_eq!(fx.epochs().0, fx.epochs().1);

            observe_member_sync_rate_limit_wait(
                &fx.app,
                wait(90, LightMethod::Get, "/guilds/1/members", false),
            );
            assert!(fx.epochs().0 > fx.epochs().1);

            drop(release_exit);
            fx.wait_epoch_persisted(Duration::from_secs(5)).await;
            assert_eq!(fx.pacing(42).await, Some(fx.until_ms()));
            fx.app.set_member_sync_rate_limit_persist_exit_hook(None);
        };
        tokio::join!(publish, handoff);
    }

    #[tokio::test(start_paused = true)]
    async fn rate_limit_wait_log_throttling_normalization_and_token_redaction() {
        use LightMethod::{Get, Patch, Post};
        // Purely in-memory throttle map tests; no SQLite state is written across subcases.
        let fx = RateLimitFixture::open(None);
        let t0 = tokio::time::Instant::now().into_std();
        let at = |secs| t0 + Duration::from_secs(secs);
        let run_seq = |seq: &[(LightMethod, &str, bool, u64, bool)]| {
            *fx.app.rate_limit_waits.lock() = Default::default();
            let log = CapturedLog::default();
            tracing::dispatcher::with_default(&log.dispatch(), || {
                for &(method, path, global, secs, expected) in seq {
                    assert_eq!(
                        fx.note(method, path, global, at(secs)),
                        expected,
                        "{method:?} {path} global={global} @{secs}s"
                    );
                }
            });
            log.text()
        };

        // 1. Per-route and per-method 60s throttle window.
        let text = run_seq(&[
            (Get, "/guilds/1/members", false, 0, true),
            (Get, "/guilds/1/members", false, 30, false),
            (Post, "/guilds/1/members", false, 0, true),
            (Get, "/channels/1/messages", false, 0, true),
            (Get, "/guilds/1/members", false, 60, true),
        ]);
        assert_eq!(rate_limit_wait_lines(&text), 4);
        assert!(!text.contains("429"));

        // 2. Global wait logs independently after a local wait on the same route.
        let text = run_seq(&[
            (Get, "/guilds/1/members", false, 0, true),
            (Get, "/guilds/1/members", true, 30, true),
            (Get, "/guilds/1/members", true, 40, false),
            (Get, "/guilds/1/members", false, 30, false),
        ]);
        assert_eq!(rate_limit_wait_lines(&text), 2);
        assert!(text.contains("global=true"));

        let interaction = |id, token| {
            Route::InteractionResponse {
                interaction_id: InteractionId::new(id),
                token,
            }
            .path()
            .into_owned()
        };
        let webhook_orig = |token| {
            Route::WebhookOriginalInteractionResponse {
                application_id: ApplicationId::new(100),
                token,
            }
            .path()
            .into_owned()
        };

        // 3. Distinct resource IDs share one normalized throttle key and never leak IDs/tokens.
        let text = run_seq(&[
            (Get, "/guilds/1/members", false, 0, true),
            (Get, "/guilds/999/members", false, 1, false),
        ]);
        assert_eq!(fx.keys(), ["Get route /guilds/{id}/members"]);
        assert!(text.contains("/guilds/1/members"));

        let (post_200, post_201) = (interaction(200, TOKEN_A), interaction(201, TOKEN_A));
        let log = CapturedLog::default();
        tracing::dispatcher::with_default(&log.dispatch(), || {
            assert!(fx.note(Get, "/guilds/3/bans", false, at(1)));
            assert!(fx.note(Post, &post_200, false, at(1)));
            assert!(!fx.note(Post, &post_201, false, at(2)));
        });
        assert!(!log.text().contains(TOKEN_A));
        let keys = fx.keys();
        assert!(keys.iter().any(|k| {
            k == "Post route https://discord.com/api/v10/interactions/{id}/{token}/callback"
        }));
        assert!(keys.iter().all(|k| {
            !k.contains("/interactions/200/")
                && !k.contains("/interactions/201/")
                && !k.contains(TOKEN_A)
        }));

        // 4. Interaction and webhook tokens are redacted in logs and shared across tokens in keys.
        let (patch_a, patch_b) = (webhook_orig(TOKEN_A), webhook_orig(TOKEN_B));
        let (post_a, post_b) = (interaction(200, TOKEN_A), interaction(200, TOKEN_B));
        assert!(patch_a.contains(TOKEN_A) && post_a.contains(TOKEN_A));
        let text = run_seq(&[
            (Patch, &patch_a, false, 0, true),
            (Post, &post_a, false, 0, true),
            (Patch, &patch_b, false, 30, false),
            (Post, &post_b, false, 30, false),
        ]);
        assert_eq!(rate_limit_wait_lines(&text), 2);
        for required in [
            "WARN",
            "Patch",
            "Post",
            "{token}",
            "/messages/@original",
            "/callback",
        ] {
            assert!(text.contains(required), "missing {required}: {text}");
        }
        for forbidden in [TOKEN_A, TOKEN_B, "429"] {
            assert!(!text.contains(forbidden), "unexpected {forbidden}: {text}");
        }
        let keys = fx.keys();
        assert_eq!(keys.len(), 2);
        for expected in [
            "Patch route https://discord.com/api/v10/webhooks/{id}/{token}/messages/@original",
            "Post route https://discord.com/api/v10/interactions/{id}/{token}/callback",
        ] {
            assert!(keys.iter().any(|k| k == expected), "missing {expected}");
        }
        assert!(
            keys.iter()
                .all(|k| !k.contains(TOKEN_A) && !k.contains(TOKEN_B))
        );
        let log = CapturedLog::default();
        tracing::dispatcher::with_default(&log.dispatch(), || {
            assert!(fx.note(Patch, &patch_a, false, at(60)));
        });
        let text = log.text();
        assert_eq!(rate_limit_wait_lines(&text), 1);
        assert!(!text.contains(TOKEN_A) && !text.contains(TOKEN_B));
    }

    #[test]
    fn deadline_millis_clamps_to_i64() {
        let max = i64::MAX;
        for now in [0, 10, max / 2, max - 1, max] {
            let room = (max - now) as u64;
            for millis in [0, 1, 5, room.saturating_sub(1), room, room + 1, u64::MAX] {
                for nanos in [0, 999_999] {
                    let w = Duration::from_millis(millis) + Duration::from_nanos(nanos);
                    let expected = (u128::from(now as u64) + u128::from(millis)).min(max as u128);
                    assert_eq!(member_sync_deadline_ms(now, w) as u128, expected);
                }
            }
            assert_eq!(member_sync_deadline_ms(now, Duration::MAX), max);
        }
    }

    #[test]
    fn redact_rate_limit_path_keeps_safe_routes_and_edges() {
        let (application_id, interaction_id, webhook_id, message_id) = (
            ApplicationId::new(100),
            InteractionId::new(200),
            WebhookId::new(300),
            MessageId::new(55),
        );
        let token = TOKEN_A;
        for (route, expected) in [
            (
                Route::WebhookOriginalInteractionResponse {
                    application_id,
                    token,
                },
                "https://discord.com/api/v10/webhooks/100/{token}/messages/@original",
            ),
            (
                Route::InteractionResponse {
                    interaction_id,
                    token,
                },
                "https://discord.com/api/v10/interactions/200/{token}/callback",
            ),
            (
                Route::WebhookWithToken { webhook_id, token },
                "https://discord.com/api/v10/webhooks/300/{token}",
            ),
            (
                Route::WebhookFollowupMessages {
                    application_id,
                    token,
                },
                "https://discord.com/api/v10/webhooks/100/{token}",
            ),
            (
                Route::WebhookMessage {
                    webhook_id,
                    token,
                    message_id,
                },
                "https://discord.com/api/v10/webhooks/300/{token}/messages/55",
            ),
            (
                Route::WebhookFollowupMessage {
                    application_id,
                    token,
                    message_id,
                },
                "https://discord.com/api/v10/webhooks/100/{token}/messages/55",
            ),
            (
                Route::Webhook { webhook_id },
                "https://discord.com/api/v10/webhooks/300",
            ),
        ] {
            let input = route.path().into_owned();
            assert!(input.contains(TOKEN_A) || !expected.contains("{token}"));
            let redacted = redact_rate_limit_path(&input);
            assert_eq!(redacted, expected);
            assert!(!redacted.contains(TOKEN_A));
            if expected.contains("messages/55") {
                assert!(redacted.contains("55"));
            }
        }

        // `{T}` expands to TOKEN_A on input and `{token}` on expected output.
        for template in [
            "/webhooks/100/{T}/messages/@original",
            "/interactions/200/{T}/callback",
            "/webhooks/100/{T}/messages/55",
            "/webhooks/300/{T}/slack",
            "/webhooks/300/{T}/github",
            "/webhooks/100/{T}/messages/@original/extra",
            "/interactions/200/{T}/callback/extra",
            "/webhooks/100/{T}/",
            "/webhooks/100/{T}/messages/@original/",
            "/webhooks//{T}/messages/@original",
            "https://discord.com/api/v10/webhooks/100/{T}/messages/@original?wait=true",
            "/webhooks/100/{T}?wait=true&token={T}",
            "/interactions/200/{T}/callback?wait=true",
            "/webhooks/100/{T}/messages/@original?",
            "/webhooks/100/{T}/messages/@original#frag",
            "/webhooks/100/{T}#{T}",
            "http://discord.com:443/api/v10/webhooks/100/{T}/messages/@original",
        ] {
            let input = template.replace("{T}", TOKEN_A);
            let expected = template.replace("{T}", "{token}");
            let redacted = redact_rate_limit_path(&input);
            assert_eq!(redacted, expected, "{input}");
            assert!(!redacted.contains(TOKEN_A));
            if expected.contains("messages/55") {
                assert!(redacted.contains("55"));
            }
        }

        for input in [
            "",
            "/guilds/1/members",
            "/guilds/1/bans",
            "/guilds/1/audit-logs",
            "/channels/1/messages",
            "/channels/1/thread-members",
            "/gateway/bot",
            "/channels/1/webhooks",
            "/guilds/1/webhooks",
            "/webhooks/300",
            "/webhooks/300/",
            "/interactions/200",
            "/interactions/200/",
            "/interactions/200/callback",
            &format!("/interactions/200/{TOKEN_A}"),
            &format!("webhooks/100/{TOKEN_A}"),
            "https://discord.com/api/v10",
            "https://discord.com/api/v10/guilds/1/members",
            "https://discord.com/api/v10/channels/1/webhooks",
            "/guilds/1/members?limit=1000",
            &format!("/guilds/1/members?token={TOKEN_A}"),
        ] {
            assert_eq!(redact_rate_limit_path(input), input, "{input}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn broadcast_mention_counts_once_in_mention_spam_window() {
        let mut msg: serenity::model::channel::Message =
            serde_json::from_value(serde_json::json!({
                "id": "10", "channel_id": "20",
                "author": { "id": "30", "username": "alice", "discriminator": "0000" },
                "content": "@everyone hello", "timestamp": "2026-01-01T00:00:00Z",
                "tts": false, "mention_everyone": true, "mentions": [], "mention_roles": [],
                "attachments": [], "embeds": [], "pinned": false, "type": 0
            }))
            .unwrap();
        assert_eq!(message_mention_counts(&msg), (1, 0, 0));

        let engine = crate::automod::AutomodEngine::new();
        let cfg = crate::state::CachedGuildConfig {
            version: 1,
            durable_version: 1,
            loaded_at: tokio::time::Instant::now().into_std(),
            settings: crate::types::GuildSettings::default(),
            rules: crate::types::RULE_IDS
                .into_iter()
                .zip(crate::defaults::default_rules())
                .map(|(id, mut r)| {
                    r.enabled = id == "mention_spam";
                    (id.to_owned(), r)
                })
                .collect(),
            commands: Default::default(),
            templates: Default::default(),
            log_channels: Default::default(),
            log_filters: Default::default(),
            known_bad_hashes: None,
            regexes: Default::default(),
            known_spam: Default::default(),
            custom_patterns: Default::default(),
            custom_words: Default::default(),
        };
        let roles = [];
        let eval = |msg: &serenity::model::channel::Message| {
            let (e, h, r) = message_mention_counts(msg);
            engine.evaluate(
                &cfg,
                &crate::automod::MsgCtx {
                    guild_id: 1,
                    message_id: msg.id.get(),
                    channel_id: msg.channel_id.get(),
                    author_id: msg.author.id.get(),
                    content: &msg.content,
                    attachment_count: 0,
                    sticker_count: 0,
                    everyone_mentions: e,
                    here_mentions: h,
                    role_mentions: r,
                    joined_secs_ago: None,
                    account_age_days: Some(30),
                    member_roles: &roles,
                    is_moderator: false,
                    can_mention_everyone: true,
                    mention_permission_unknown: false,
                    received: None,
                },
            )
        };
        for id in 1..=5u64 {
            msg.id = MessageId::new(id);
            assert!(eval(&msg).is_none(), "message {id} must not exceed limit 5");
        }
        msg.id = MessageId::new(6);
        let fired = eval(&msg).expect("6th broadcast mention must trigger mention_spam");
        assert_eq!(fired.rule_id, "mention_spam");
        assert_eq!(fired.evidence["mentions"], serde_json::json!(1));
    }
}
