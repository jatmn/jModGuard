//! Owner alerts for boot repair version mismatches recorded by the launchers.

use crate::{db, discord, state::BotState};
use serenity::{
    builder::{CreateAllowedMentions, CreateMessage},
    http::Http,
    model::id::ChannelId,
};
use std::collections::BTreeMap;

/// Called by the existing configuration poll with the bot's shared HTTP client.
/// Each mismatch state is consumed before its single best-effort post.
pub async fn send_pending(app: &BotState, http: &Http) {
    if !app.activation.may_record() {
        return;
    }
    let (channel, due) = match db::take_boot_mismatch_alerts(&app.db).await {
        Ok(pending) => pending,
        Err(error) => {
            tracing::warn!(%error, "could not read boot mismatch alerts");
            return;
        }
    };
    for record in due {
        let running = if record.running.is_empty() {
            "nothing (application stopped)".to_owned()
        } else {
            format!("built-in build {}", record.running)
        };
        let Some(channel) = channel else {
            tracing::warn!(
                component = %record.component,
                running = %running,
                expected = %record.expected.release_id,
                reason = %record.reason,
                "boot repair version mismatch; no alert channel is set, see the Administration page"
            );
            continue;
        };
        let vars = BTreeMap::from([
            ("component".into(), record.component.clone()),
            ("running".into(), running),
            ("release".into(), record.expected.release_id),
            ("source_sha".into(), record.expected.source_sha),
            ("reason".into(), record.reason),
        ]);
        let text = crate::templates::render_bounded(
            "Boot repair alert: the {component} is running {running}, but the last recorded release is {release} (source {source_sha}). Repair failed: {reason}. Restore that release by hand.",
            &vars,
            2000,
        );
        let delivery = ChannelId::new(channel).send_message(
            http,
            CreateMessage::new().content(text).allowed_mentions(
                CreateAllowedMentions::new()
                    .empty_users()
                    .empty_roles()
                    .everyone(false),
            ),
        );
        let component = record.component.as_str();
        match discord::race_discord_call(
            &app.activation,
            tokio::time::timeout(discord::DISCORD_REST_TIMEOUT, delivery),
        )
        .await
        {
            discord::DiscordCall::Finished(Ok(Ok(_))) => {}
            discord::DiscordCall::Finished(Ok(Err(error))) => {
                tracing::warn!(component, %error, "boot mismatch alert post failed");
            }
            discord::DiscordCall::Finished(Err(_)) => {
                tracing::warn!(component, "boot mismatch alert post timed out");
            }
            discord::DiscordCall::Cancelled => {
                tracing::warn!(component, "boot mismatch alert cancelled at writer cutoff");
                return;
            }
        }
    }
}
