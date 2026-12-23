//! What `/api/me` says when a server access check could not finish.
//!
//! The browser gets fixed categories and names from the user's own Discord
//! list. The underlying error text goes to the API log only.

use super::state::ApiState;
use super::{ApiError, GuildAccessError, oauth};
use crate::db::guild_data::TenantDataError;
use crate::tenant::TenantError;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DiscoveryCheck {
    /// The user's Discord server list.
    ServerList,
    /// The roles that can open a server the user does not manage.
    RoleAccess,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DiscoveryFailureReason {
    RateLimited,
    TimedOut,
    DiscordUnavailable,
    DatabaseUnavailable,
    Internal,
}

#[derive(Debug, serde::Serialize)]
pub(crate) struct MeDiscoveryFailureWire {
    pub(crate) check: DiscoveryCheck,
    /// Absent when the failure is not about one server.
    pub(crate) guild_id: Option<String>,
    pub(crate) guild_name: Option<String>,
    pub(crate) reason: DiscoveryFailureReason,
    /// Seconds until Discord takes this request again, when it named a wait.
    pub(crate) retry_after: Option<u64>,
}

/// One access check without an answer.
pub(super) struct DiscoveryFailure {
    pub(super) check: DiscoveryCheck,
    pub(super) guild_id: Option<String>,
    pub(super) reason: DiscoveryFailureReason,
    pub(super) retry_after: Option<Duration>,
    /// For the API log only.
    pub(super) cause: String,
}

/// Identity of a logged failure: a repeat of the same one stays quiet.
pub(super) type LoggedFailure = (DiscoveryCheck, Option<String>, DiscoveryFailureReason);

impl DiscoveryFailure {
    pub(super) fn role_access(
        guild_id: Option<String>,
        reason: DiscoveryFailureReason,
        cause: String,
    ) -> Self {
        Self {
            check: DiscoveryCheck::RoleAccess,
            guild_id,
            reason,
            retry_after: None,
            cause,
        }
    }

    /// The failure behind one server's role check, or `None` when the error is
    /// a definite "no role is mapped here".
    pub(super) fn from_role_check(guild_id: String, error: &ApiError) -> Option<Self> {
        let error = &error.0;
        let (reason, cause) = match error.downcast_ref::<RoleCheckError>() {
            Some(RoleCheckError::NoGuildData(cause)) => {
                tracing::debug!(guild_id, "role access not listed: {cause}");
                return None;
            }
            Some(RoleCheckError::Unfinished(reason, cause)) => (*reason, cause.clone()),
            None if error.is::<oauth::DiscordRateLimit>() => {
                (DiscoveryFailureReason::RateLimited, format!("{error:#}"))
            }
            // Unreadable access marks deny without another cause.
            None if error.is::<GuildAccessError>() => (
                DiscoveryFailureReason::DatabaseUnavailable,
                format!("{error:#}"),
            ),
            None => (DiscoveryFailureReason::Internal, format!("{error:#}")),
        };
        Some(Self {
            retry_after: error
                .downcast_ref::<oauth::DiscordRateLimit>()
                .map(|limit| limit.retry_after),
            ..Self::role_access(Some(guild_id), reason, cause)
        })
    }

    pub(super) fn wire(self, guilds: &[oauth::DiscordGuild]) -> MeDiscoveryFailureWire {
        MeDiscoveryFailureWire {
            check: self.check,
            guild_name: guilds
                .iter()
                .find(|guild| Some(&guild.id) == self.guild_id.as_ref())
                .map(|guild| guild.name.clone()),
            guild_id: self.guild_id,
            reason: self.reason,
            retry_after: self.retry_after.map(oauth::retry_after_header_secs),
        }
    }
}

/// Why a role check has no answer. Requests see the
/// [`GuildAccessError::Unverified`] around it; the text is for the API log.
#[derive(Debug)]
pub(super) enum RoleCheckError {
    /// The server has no stored data for this bot membership (the bot is
    /// joining, leaving or rejoining), so no role is mapped in it.
    NoGuildData(String),
    Unfinished(DiscoveryFailureReason, String),
}

impl RoleCheckError {
    pub(super) fn access_roles(error: &anyhow::Error) -> Self {
        let cause = format!("access roles unavailable: {error:#}");
        if matches!(
            error.downcast_ref::<TenantError>(),
            Some(TenantError::Unplaced | TenantError::Membership)
        ) || matches!(
            error.downcast_ref::<TenantDataError>(),
            Some(TenantDataError::Membership)
        ) {
            Self::NoGuildData(cause)
        } else {
            Self::Unfinished(DiscoveryFailureReason::DatabaseUnavailable, cause)
        }
    }

    pub(super) fn cause(&self) -> &str {
        match self {
            Self::NoGuildData(cause) | Self::Unfinished(_, cause) => cause,
        }
    }

    pub(super) fn unverified(self) -> ApiError {
        ApiError(anyhow::Error::new(self).context(GuildAccessError::Unverified))
    }
}

impl std::fmt::Display for RoleCheckError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the role check has no answer")
    }
}

impl std::error::Error for RoleCheckError {}

/// Warns once per unfinished check. A page repeats `/api/me` while it waits, so
/// an unchanged failure is logged again only after it cleared or changed reason.
pub(super) fn log_new_failures(app: &ApiState, user_id: u64, failures: &[DiscoveryFailure]) {
    let logged = app.discovery_failures.get(&user_id);
    let logged = logged.as_ref().map_or(&[][..], |entry| entry.1.as_slice());
    let current: Vec<LoggedFailure> = failures
        .iter()
        .map(|failure| (failure.check, failure.guild_id.clone(), failure.reason))
        .collect();
    if current == logged {
        return;
    }
    for (failure, key) in failures.iter().zip(&current) {
        if !logged.contains(key) {
            tracing::warn!(
                user_id,
                guild_id = failure.guild_id.as_deref(),
                check = ?failure.check,
                reason = ?failure.reason,
                "server access check could not finish: {}",
                failure.cause
            );
        }
    }
    app.discovery_failures
        .insert(user_id, (Instant::now(), current));
}
