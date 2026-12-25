//! Best-effort container-image reminders for completed application updates.

use crate::{db, discord, state::BotState};
use serenity::{builder::CreateMessage, http::Http, model::id::UserId};
use std::collections::BTreeMap;

/// Called by the existing configuration poll with the bot's shared HTTP client.
pub async fn send_pending(app: &BotState, http: &Http) {
    for component in ["bot", "api"] {
        if !app.activation.may_record() {
            return;
        }
        let release = match db::take_container_image_reminder(&app.db, component).await {
            Ok(Some(release)) => release,
            Ok(None) => continue,
            Err(error) => {
                tracing::warn!(component, %error, "could not read container image reminder");
                continue;
            }
        };
        if app.cfg.bot.owner_id == 0 {
            tracing::warn!(
                component,
                "container image reminder DM skipped; admin account is unset"
            );
            continue;
        }
        let vars = BTreeMap::from([
            ("component".into(), component.into()),
            ("release".into(), release.release_id),
            ("source_sha".into(), release.source_sha),
        ]);
        let text = crate::templates::render_bounded(
            "The {component} in-app self-update to {release} (source {source_sha}) completed. Please cut a matching container image so a container replacement can start that version directly.",
            &vars,
            2000,
        );
        let admin = UserId::new(app.cfg.bot.owner_id);
        let delivery = admin.direct_message(
            http,
            CreateMessage::new().content(text).allowed_mentions(
                serenity::builder::CreateAllowedMentions::new()
                    .empty_users()
                    .empty_roles()
                    .everyone(false),
            ),
        );
        match discord::race_discord_call(
            &app.activation,
            tokio::time::timeout(discord::DISCORD_REST_TIMEOUT, delivery),
        )
        .await
        {
            discord::DiscordCall::Finished(Ok(Ok(_))) => {}
            discord::DiscordCall::Finished(Ok(Err(error))) => {
                tracing::warn!(component, %error, "container image reminder DM failed");
            }
            discord::DiscordCall::Finished(Err(_)) => {
                tracing::warn!(component, "container image reminder DM timed out");
            }
            discord::DiscordCall::Cancelled => {
                tracing::warn!(
                    component,
                    "container image reminder DM cancelled at writer cutoff"
                );
                return;
            }
        }
    }
}
