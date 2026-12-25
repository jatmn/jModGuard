//! Optional moderator reason DM before kick or ban.

use serenity::model::id::UserId;
use std::collections::BTreeMap;
use std::future::Future;
use std::time::Duration;

use super::CmdEnv;
use crate::types::Behavior;

pub(crate) const MOD_REASON_DM_TIMEOUT: Duration = Duration::from_secs(5);
pub(super) const PREFIX_DM_FLAG: &str = "--dm";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ModReasonDmOutcome {
    Sent,
    NotSent,
    Uncertain,
    Cancelled,
}

/// Recognize `--dm` only in the documented position: immediately after the target user.
pub(crate) fn take_prefix_dm_flag(parts: &mut Vec<String>) -> bool {
    if parts.len() >= 2 && parts[1] == PREFIX_DM_FLAG {
        parts.remove(1);
        return true;
    }
    false
}

pub(crate) fn slash_dm_flag(options: &[(String, String)]) -> bool {
    options
        .iter()
        .any(|(name, value)| name == "dm" && value == "true")
}

pub(crate) fn slash_option_excluded_from_args(name: &str) -> bool {
    name == "dm"
}

pub(crate) fn command_supports_reason_dm(behavior: &Behavior) -> bool {
    matches!(behavior, Behavior::Kick { .. } | Behavior::Ban { .. })
}

pub(crate) fn classify_mod_reason_dm_delivery_error(error: &serenity::Error) -> ModReasonDmOutcome {
    if matches!(
        error,
        serenity::Error::Http(serenity::http::HttpError::UnsuccessfulRequest(response))
            if (400..500).contains(&response.status_code.as_u16()) && response.status_code.as_u16() != 408
    ) {
        ModReasonDmOutcome::NotSent
    } else {
        ModReasonDmOutcome::Uncertain
    }
}

pub(crate) async fn bounded_mod_reason_dm_future<F>(future: F) -> ModReasonDmOutcome
where
    F: Future<Output = ModReasonDmOutcome>,
{
    match tokio::time::timeout(MOD_REASON_DM_TIMEOUT, future).await {
        Ok(outcome) => outcome,
        Err(_) => ModReasonDmOutcome::Uncertain,
    }
}

pub(crate) fn mod_reason_dm_vars(
    guild: &str,
    action: &str,
    reason: &str,
    actor: &str,
) -> BTreeMap<String, String> {
    let mut vars = BTreeMap::new();
    vars.insert("guild".into(), guild.into());
    vars.insert("action".into(), action.into());
    vars.insert("reason".into(), reason.into());
    vars.insert("actor".into(), actor.into());
    vars
}

pub(crate) fn render_mod_reason_dm_body(vars: &BTreeMap<String, String>) -> String {
    render_shipped_dm(jmodguard::defaults::MOD_REASON_DM_TEMPLATE, vars)
}

/// Shipped DM text with its map emoji: title by `{action}` (or the failure kind), label emoji.
fn render_shipped_dm(template: &str, vars: &BTreeMap<String, String>) -> String {
    let kind = vars.get("action").map_or("failed", String::as_str);
    let template = jmodguard::emoji::decorate_template(jmodguard::emoji::reply(kind), template);
    jmodguard::templates::render_bounded(&template, vars, 2000)
}

/// Production DM text preparation: strips ban attempt tags before render.
pub(crate) fn render_mod_reason_dm_body_for_reason(
    guild: &str,
    action: &str,
    reason: &str,
    actor: &str,
) -> String {
    let clean = jmodguard::ban_reason::without_tag(reason);
    let vars = mod_reason_dm_vars(guild, action, clean, actor);
    render_mod_reason_dm_body(&vars)
}

pub(crate) fn moderation_failure_error(
    message: impl std::fmt::Display,
    dm: Option<ModReasonDmOutcome>,
) -> anyhow::Error {
    let mut text = message.to_string();
    if let Some(outcome) = dm {
        text.push_str(&render_mod_reason_dm_clause(outcome));
    }
    anyhow::Error::msg(text)
}

#[derive(PartialEq, Eq)]
enum FailureFollowup {
    Suppressed,
    Eligible,
}

impl FailureFollowup {
    fn after(dm: Option<ModReasonDmOutcome>) -> Self {
        match dm {
            Some(ModReasonDmOutcome::Sent | ModReasonDmOutcome::Uncertain) => Self::Eligible,
            None | Some(ModReasonDmOutcome::NotSent | ModReasonDmOutcome::Cancelled) => {
                Self::Suppressed
            }
        }
    }
}

pub(crate) fn dm_outcome_may_have_delivered(dm_outcome: Option<ModReasonDmOutcome>) -> bool {
    FailureFollowup::after(dm_outcome) == FailureFollowup::Eligible
}

pub(crate) async fn send_mod_reason_dm_moderation_failed_followup(
    env: &CmdEnv<'_>,
    target: UserId,
    dm_outcome: Option<ModReasonDmOutcome>,
) {
    if !dm_outcome_may_have_delivered(dm_outcome) {
        return;
    }
    bounded_mod_reason_dm_future(send_mod_reason_dm_moderation_failed_followup_inner(
        env, target,
    ))
    .await;
}

async fn send_mod_reason_dm_moderation_failed_followup_inner(
    env: &CmdEnv<'_>,
    target: UserId,
) -> ModReasonDmOutcome {
    if !env.app.activation.may_record() {
        return ModReasonDmOutcome::Cancelled;
    }
    let guild = env
        .ctx
        .cache
        .guild(env.guild_id)
        .map(|g| g.name.clone())
        .unwrap_or_else(|| env.guild_id.to_string());
    let mut vars = BTreeMap::new();
    vars.insert("guild".into(), guild);
    let text = render_shipped_dm(
        jmodguard::defaults::MOD_REASON_DM_MODERATION_FAILED_TEMPLATE,
        &vars,
    );
    deliver_mod_reason_dm(env, target, &text).await
}

async fn deliver_mod_reason_dm(env: &CmdEnv<'_>, target: UserId, text: &str) -> ModReasonDmOutcome {
    let channel = match crate::discord::race_discord_call(
        &env.app.activation,
        env.ctx
            .http
            .create_private_channel(&serde_json::json!({"recipient_id": target.to_string()})),
    )
    .await
    {
        crate::discord::DiscordCall::Cancelled => return ModReasonDmOutcome::Cancelled,
        crate::discord::DiscordCall::Finished(Err(error)) => {
            return classify_mod_reason_dm_delivery_error(&error);
        }
        crate::discord::DiscordCall::Finished(Ok(channel)) => channel,
    };
    match crate::discord::race_discord_call(&env.app.activation, channel.say(&env.ctx.http, text))
        .await
    {
        crate::discord::DiscordCall::Cancelled => ModReasonDmOutcome::Cancelled,
        crate::discord::DiscordCall::Finished(Ok(_)) => ModReasonDmOutcome::Sent,
        crate::discord::DiscordCall::Finished(Err(error)) => {
            classify_mod_reason_dm_delivery_error(&error)
        }
    }
}

pub(crate) fn render_mod_reason_dm_clause(outcome: ModReasonDmOutcome) -> String {
    let status = match outcome {
        ModReasonDmOutcome::Sent => jmodguard::defaults::MOD_REASON_DM_STATUS_SENT,
        ModReasonDmOutcome::NotSent => jmodguard::defaults::MOD_REASON_DM_STATUS_NOT_SENT,
        ModReasonDmOutcome::Uncertain => jmodguard::defaults::MOD_REASON_DM_STATUS_UNCERTAIN,
        ModReasonDmOutcome::Cancelled => return String::new(),
    };
    let mut vars = BTreeMap::new();
    vars.insert("dm_status".into(), status.into());
    jmodguard::templates::render(jmodguard::defaults::MOD_REASON_DM_CLAUSE_TEMPLATE, &vars)
}

pub(crate) async fn send_mod_reason_dm(
    env: &CmdEnv<'_>,
    target: UserId,
    action: &str,
    reason: &str,
) -> ModReasonDmOutcome {
    bounded_mod_reason_dm_future(send_mod_reason_dm_inner(
        env,
        target,
        action,
        reason,
        jmodguard::defaults::MOD_REASON_DM_TEMPLATE,
    ))
    .await
}

pub(crate) async fn send_mod_reason_dm_already_removed(
    env: &CmdEnv<'_>,
    target: UserId,
    action: &str,
    reason: &str,
) -> ModReasonDmOutcome {
    bounded_mod_reason_dm_future(send_mod_reason_dm_inner(
        env,
        target,
        action,
        reason,
        jmodguard::defaults::MOD_REASON_DM_ALREADY_REMOVED_TEMPLATE,
    ))
    .await
}

async fn send_mod_reason_dm_inner(
    env: &CmdEnv<'_>,
    target: UserId,
    action: &str,
    reason: &str,
    template: &str,
) -> ModReasonDmOutcome {
    let guild = env
        .ctx
        .cache
        .guild(env.guild_id)
        .map(|g| g.name.clone())
        .unwrap_or_else(|| env.guild_id.to_string());
    let actor = format!("{} (<@{}>)", env.actor_member.display_name(), env.actor);
    let text = if template == jmodguard::defaults::MOD_REASON_DM_TEMPLATE {
        render_mod_reason_dm_body_for_reason(&guild, action, reason, &actor)
    } else {
        let clean = jmodguard::ban_reason::without_tag(reason);
        let vars = mod_reason_dm_vars(&guild, action, clean, &actor);
        render_shipped_dm(template, &vars)
    };

    deliver_mod_reason_dm(env, target, &text).await
}

#[cfg(test)]
#[path = "../../test_support/command_context.rs"]
mod command_context;
#[cfg(test)]
pub(crate) use command_context::fixture_context as fixture_context_for_dm_order_test;

/// Answers a ban, kick or timeout command's role-hierarchy reads for a server
/// that `owner` owns: the guild, and any member, without roles. `None` for
/// any other request.
#[cfg(test)]
pub(crate) fn fixture_owned_guild_response(request_line: &str, owner: u64) -> Option<String> {
    let path = request_line
        .strip_prefix("GET /api/v10/guilds/")?
        .split([' ', '?'])
        .next()?;
    let body = match path.split('/').collect::<Vec<_>>()[..] {
        [guild] => serde_json::json!({
            "id": guild, "name": "fixture", "owner_id": owner.to_string(),
            "verification_level": 0, "default_message_notifications": 0,
            "explicit_content_filter": 0, "roles": [], "emojis": [], "features": [],
            "mfa_level": 0, "system_channel_flags": 0, "premium_tier": 0,
            "preferred_locale": "en-US", "nsfw_level": 0, "stickers": [],
            "premium_progress_bar_enabled": false
        }),
        [_, "members", user] => serde_json::json!({
            "user": {"id": user, "username": "fixture", "discriminator": "0", "avatar": null},
            "roles": [], "joined_at": "2020-01-01T00:00:00+00:00",
            "deaf": false, "mute": false, "flags": 0
        }),
        _ => return None,
    }
    .to_string();
    Some(format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    ))
}
