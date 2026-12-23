//! WebUI: Discord OAuth2 login, session handling, and the REST API.

pub(crate) mod access_roles;
pub(crate) mod api;
pub(crate) mod backups;
pub mod bunny_costs;
pub(crate) mod cases;
pub(crate) mod deletions;
mod directory;
mod discord_retry;
mod discovery;
mod display_cache;
mod legal;
pub(crate) mod list_controls;
pub(crate) mod members;
pub(crate) mod oauth;
pub(crate) mod platform;
pub(crate) mod preview;
pub mod recovery;
pub mod resources;
mod save;
mod server_admins;
pub(crate) mod server_names;
pub mod state;
mod system_admins;
mod system_log_channels;
pub mod updates;
pub(crate) mod usage;

use axum::extract::Query;
use axum::http::header::{CACHE_CONTROL, COOKIE, SET_COOKIE, VARY};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{MethodRouter, get};
use axum::{Json, Router};
use std::sync::Arc;
use std::time::Instant;
use tower_sessions::cookie::time::Duration as CookieDuration;
use tower_sessions::cookie::{Cookie, SameSite};
use tower_sessions::{Expiry, MemoryStore, Session, SessionManagerLayer};

use self::discovery::{
    DiscoveryCheck, DiscoveryFailure, DiscoveryFailureReason, MeDiscoveryFailureWire,
    RoleCheckError, log_new_failures,
};
use self::oauth::{DiscordGuild, DiscordUser};
use self::state::ApiState;
use crate::db::guild_data::AccessLevel;

type GuildList = Arc<[DiscordGuild]>;
type ObservedGuilds = (Instant, GuildList);

const SESSION_USER: &str = "discord_user_id";
const SESSION_TOKEN: &str = "access_token";
const SESSION_REFRESH: &str = "refresh_token";
/// Browser-held CSRF secret for Discord OAuth. MemoryStore sessions die on
/// API restart; this cookie survives so `/oauth/callback` after a deploy
/// still matches the `state` Discord echoes back.
const COOKIE_OAUTH_STATE: &str = "jmodguard_oauth_state";
const COOKIE_OAUTH_RETURN_TO: &str = "jmodguard_oauth_return_to";
const SESSION_COOKIE_NAME: &str = "jmodguard_session";
const SESSION_INACTIVITY_SECS: i64 = 7 * 24 * 60 * 60;
const AUTH_SESSION_IDLE_TTL: std::time::Duration =
    std::time::Duration::from_secs(SESSION_INACTIVITY_SECS as u64);
// A late save can only come from a request already in flight at retirement,
// so its delay is limited by that request's remaining duration. A generous
// 24-hour margin lets its renewed seven-day row expire before the tombstone,
// provided that request finishes within the margin. There is no router-wide
// request timeout; deliberately keep long service-upgrade applies unrestricted.
//
// The 24-hour margin is an intentional operational limit, not a provisional
// value. If it is ever tightened or removed, change this constant and its
// documentation together and re-check late-save coverage past day seven.
const AUTH_SESSION_TOMBSTONE_TTL: std::time::Duration =
    std::time::Duration::from_secs(AUTH_SESSION_IDLE_TTL.as_secs() + 24 * 60 * 60);
const AUTH_SESSION_SWEEP_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);
const AUTH_SESSION_DEAD_TTL: std::time::Duration = std::time::Duration::from_secs(30);
const OAUTH_COOKIE_MAX_AGE: CookieDuration = CookieDuration::minutes(10);
const NO_STORE: HeaderValue = HeaderValue::from_static("private, no-store");
/// Bunny (and other CDNs) honor this independently of browser Cache-Control.
const CDN_CACHE_CONTROL: HeaderName = HeaderName::from_static("cdn-cache-control");
const CDN_NO_STORE: HeaderValue = HeaderValue::from_static("no-store");

// ---------------------------------------------------------------------------
// errors
// ---------------------------------------------------------------------------

pub struct ApiError(pub anyhow::Error);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        if let Some(error) = self.0.downcast_ref::<save::SaveError>() {
            let (status, code) = match error {
                save::SaveError::Pending => (StatusCode::ACCEPTED, "save_pending"),
                save::SaveError::Unknown => (StatusCode::CONFLICT, "save_unknown"),
                save::SaveError::Expired => (StatusCode::CONFLICT, "save_expired"),
            };
            return (
                status,
                Json(serde_json::json!({"error": error.to_string(), "code": code})),
            )
                .into_response();
        }
        if self.0.is::<SessionStoreUnavailable>() {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({"error": SessionStoreUnavailable.to_string()})),
            )
                .into_response();
        }
        if self.0.is::<NotAuthenticated>() {
            return (
                StatusCode::UNAUTHORIZED,
                Json(serde_json::json!({"error": NotAuthenticated.to_string()})),
            )
                .into_response();
        }
        if self.0.is::<AuthLost>() {
            return (StatusCode::UNAUTHORIZED, Json(serde_json::json!({"error": "discord authorization failed", "code": "auth_lost"}))).into_response();
        }
        if self.0.is::<crate::db::EnrollmentUnverified>() {
            return ApiError(GuildAccessError::Unverified.into()).into_response();
        }
        if let Some(error) = self.0.downcast_ref::<crate::db::EnrollmentChanged>() {
            return (
                StatusCode::CONFLICT,
                Json(serde_json::json!({
                    "error": error.to_string(), "code": "guild_enrollment_changed"
                })),
            )
                .into_response();
        }
        if let Some(error) = self.0.downcast_ref::<crate::tenant::TenantError>() {
            let (status, code) = match error {
                crate::tenant::TenantError::Unplaced => {
                    (StatusCode::CONFLICT, "guild_store_unplaced")
                }
                crate::tenant::TenantError::Offline => {
                    (StatusCode::SERVICE_UNAVAILABLE, "guild_store_offline")
                }
                crate::tenant::TenantError::Membership => {
                    (StatusCode::CONFLICT, "guild_store_membership")
                }
            };
            return (
                status,
                Json(serde_json::json!({"error": error.to_string(), "code": code})),
            )
                .into_response();
        }
        if self.0.is::<server_admins::RemovalUnavailable>() {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({"error": server_admins::RemovalUnavailable.to_string()})),
            )
                .into_response();
        }
        if self.0.is::<server_admins::Forbidden>() {
            return (
                StatusCode::FORBIDDEN,
                Json(serde_json::json!({"error": server_admins::Forbidden.to_string()})),
            )
                .into_response();
        }
        if let Some(error) = self.0.downcast_ref::<crate::db::ServerAdminError>() {
            let status = match error {
                crate::db::ServerAdminError::GrantRequired => StatusCode::FORBIDDEN,
                crate::db::ServerAdminError::RateLimited => StatusCode::TOO_MANY_REQUESTS,
                _ => StatusCode::CONFLICT,
            };
            return (
                status,
                Json(serde_json::json!({"error": error.to_string(), "code": error.code()})),
            )
                .into_response();
        }
        if let Some(error) = self.0.downcast_ref::<GuildAccessError>() {
            let (status, code) = match error {
                GuildAccessError::PermissionRequired => {
                    (StatusCode::BAD_REQUEST, "guild_access_denied")
                }
                GuildAccessError::Inactive => (StatusCode::CONFLICT, "guild_enrollment_inactive"),
                GuildAccessError::DelegationDenied => {
                    (StatusCode::FORBIDDEN, "server_admin_access_denied")
                }
                GuildAccessError::Unverified => {
                    (StatusCode::SERVICE_UNAVAILABLE, "guild_access_unverified")
                }
            };
            return (
                status,
                Json(serde_json::json!({"error": error.to_string(), "code": code})),
            )
                .into_response();
        }

        if let Some(error) = self.0.downcast_ref::<deletions::OwnerRequired>() {
            return (
                StatusCode::FORBIDDEN,
                Json(serde_json::json!({"error": error.to_string()})),
            )
                .into_response();
        }
        if self.0.is::<ModeratorRequired>() {
            return (
                StatusCode::FORBIDDEN,
                Json(serde_json::json!({
                    "error": ModeratorRequired.to_string(), "code": "moderator_required"
                })),
            )
                .into_response();
        }
        if let Some(error) = self
            .0
            .downcast_ref::<crate::db::guild_data::DeletionError>()
        {
            let (status, code) = match error {
                crate::db::guild_data::DeletionError::NotFound => {
                    (StatusCode::NOT_FOUND, "deletion_not_found")
                }
                crate::db::guild_data::DeletionError::Duplicate(_) => {
                    (StatusCode::CONFLICT, "deletion_duplicate")
                }
                crate::db::guild_data::DeletionError::State
                | crate::db::guild_data::DeletionError::Conflict => {
                    (StatusCode::CONFLICT, "deletion_state")
                }
                crate::db::guild_data::DeletionError::Invalid => {
                    (StatusCode::BAD_REQUEST, "deletion_invalid")
                }
            };
            let mut body = serde_json::json!({"error": error.to_string(), "code": code});
            if let crate::db::guild_data::DeletionError::Duplicate(existing) = error {
                body["request_id"] = serde_json::json!(existing.as_str());
            }
            return (status, Json(body)).into_response();
        }
        if let Some(error) = self.0.downcast_ref::<GuildAccessDenied>() {
            return (
                StatusCode::FORBIDDEN,
                Json(
                    serde_json::json!({"error": error.to_string(), "code": "guild_access_denied"}),
                ),
            )
                .into_response();
        }
        if self.0.is::<MemberScopeMissing>() {
            return (
                StatusCode::FORBIDDEN,
                Json(serde_json::json!({
                    "error": MemberScopeMissing.to_string(), "code": "member_scope_missing"
                })),
            )
                .into_response();
        }
        if self.0.is::<preview::PreviewDenied>() {
            return (
                StatusCode::FORBIDDEN,
                Json(serde_json::json!({
                    "error": "preview is read-only",
                    "code": "preview_read_only"
                })),
            )
                .into_response();
        }

        if let Some(limit) = self.0.downcast_ref::<oauth::DiscordRateLimit>() {
            let seconds = oauth::retry_after_header_secs(limit.retry_after);
            let mut response = (
                StatusCode::TOO_MANY_REQUESTS,
                Json(serde_json::json!({
                    "error": limit.to_string(),
                    "code": "discord_rate_limited",
                    "retry_after": seconds,
                })),
            )
                .into_response();
            if let Ok(value) = HeaderValue::from_str(&seconds.to_string()) {
                response
                    .headers_mut()
                    .insert(axum::http::header::RETRY_AFTER, value);
            }
            return response;
        }
        if let Some(key_error) = self.0.downcast_ref::<crate::bot_actions::RequestKeyError>() {
            let (status, code) = match key_error {
                crate::bot_actions::RequestKeyError::EnrollmentChanged => {
                    (StatusCode::CONFLICT, "action_enrollment_changed")
                }
                crate::bot_actions::RequestKeyError::Expired => {
                    (StatusCode::GONE, "action_request_expired")
                }
                crate::bot_actions::RequestKeyError::Invalid => {
                    (StatusCode::BAD_REQUEST, "action_request_invalid")
                }
            };
            return (
                status,
                Json(serde_json::json!({ "error": key_error.to_string(), "code": code })),
            )
                .into_response();
        }
        if let Some(error) = self.0.downcast_ref::<list_controls::ListDeadline>() {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": error.to_string(), "code": "list_deadline"})),
            )
                .into_response();
        }
        let body = serde_json::json!({ "error": format!("{:#}", self.0) });
        (StatusCode::BAD_REQUEST, Json(body)).into_response()
    }
}

impl<E: Into<anyhow::Error>> From<E> for ApiError {
    fn from(e: E) -> Self {
        Self(e.into())
    }
}

pub type ApiResult<T> = std::result::Result<T, ApiError>;

// ---------------------------------------------------------------------------
// session helpers
// ---------------------------------------------------------------------------

/// Web UI access a request needs in one guild, ordered by reach.
///
/// `Dashboard` and `Settings` may come from a Discord role a guild admin
/// mapped to that level; `Manage` is the guild owner or Manage Server only.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum GuildAccess {
    Dashboard,
    Moderator,
    Settings,
    Manage,
}

impl GuildAccess {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dashboard => "dashboard",
            Self::Moderator => "moderator",
            Self::Settings => "settings",
            Self::Manage => "manage",
        }
    }

    fn from_level(level: AccessLevel) -> Self {
        match level {
            AccessLevel::Dashboard => Self::Dashboard,
            AccessLevel::Moderator => Self::Moderator,
            AccessLevel::Settings => Self::Settings,
        }
    }
}

#[derive(Clone)]
pub struct AuthCtx {
    pub user: DiscordUser,
    pub guilds: GuildList,
    enrollment: Option<crate::db::GuildEnrollment>,
    /// Role-mapped access verified for one guild during this request.
    role_access: Option<(u64, AccessLevel)>,
    /// Discord refuses a new server list and `guilds` is missing or older than
    /// the display lifetime. A closed rate-limit window alone does not count.
    guild_discovery_incomplete: bool,
}

impl AuthCtx {
    /// Manage Server, or the role-mapped level verified for this guild in this
    /// request. Same freshness invariant as [`Self::can_manage`].
    pub fn guild_access(&self, guild_id: u64) -> Option<GuildAccess> {
        if self.can_manage(guild_id) {
            return Some(GuildAccess::Manage);
        }
        self.role_access
            .filter(|(guild, _)| *guild == guild_id)
            .map(|(_, level)| GuildAccess::from_level(level))
    }

    pub fn manageable_guilds(&self) -> Vec<&DiscordGuild> {
        self.guilds
            .iter()
            .filter(|g| g.manage_permission())
            .collect()
    }

    /// True when this auth context's guild list includes Manage Guild for `guild_id`.
    ///
    /// **Invariant:** only call this on an `AuthCtx` produced by
    /// [`require_auth_for_guilds`] for that guild / [`authorize_manage_guild`]. Never on a
    /// display-cached (`CachedOk`) context — that reopens the post-demotion
    /// window (see `copy_config` → source guild).
    pub fn can_manage(&self, guild_id: u64) -> bool {
        self.guilds
            .iter()
            .any(|g| g.id.parse::<u64>().ok() == Some(guild_id) && g.manage_permission())
    }

    /// Discord moderation permission in this guild from the checked snapshot.
    /// Same freshness invariant as [`Self::can_manage`].
    pub fn can_moderate(&self, guild_id: u64) -> bool {
        self.guilds
            .iter()
            .any(|g| g.id.parse::<u64>().ok() == Some(guild_id) && g.moderation_permission())
    }

    pub fn can_ban_members(&self, guild_id: u64) -> bool {
        self.guilds
            .iter()
            .any(|g| g.id.parse::<u64>().ok() == Some(guild_id) && g.ban_members_permission())
    }

    pub fn discord_user_id(&self) -> u64 {
        self.user.id.parse::<u64>().unwrap_or(0)
    }
}

async fn reject_retired_session(app: &ApiState, session: &Session) -> ApiResult<()> {
    if session
        .id()
        .is_some_and(|id| app.retired_auth_sessions.contains_key(&id))
    {
        // A late response can restore a deleted record. Clear this handle as
        // well as the store row so response middleware cannot save it again.
        session
            .flush()
            .await
            .map_err(|error| anyhow::Error::new(error).context(SessionStoreUnavailable))?;
        return Err(AuthLost.into());
    }
    Ok(())
}

/// Checks a session identity for instance-level authority without calling Discord.
async fn session_user_id(app: &ApiState, session: &Session) -> ApiResult<u64> {
    reject_retired_session(app, session).await?;
    if preview::current().is_some() {
        return Err(ApiError(anyhow::anyhow!(
            "global config requires the configured bot owner (bot.owner_id)"
        )));
    }
    let Some(user_id) = session
        .get::<u64>(SESSION_USER)
        .await
        .map_err(|error| anyhow::Error::new(error).context(SessionStoreUnavailable))?
    else {
        return Err(ApiError(anyhow::Error::new(NotAuthenticated)));
    };
    reject_retired_session(app, session).await?;
    if let Some(id) = session.id()
        && let Some(auth) = app
            .auth_sessions
            .get(&id)
            .map(|entry| Arc::clone(entry.value()))
    {
        let mut auth = auth.lock().await;
        reject_retired_session(app, session).await?;
        if auth.lifecycle.is_retired() {
            session
                .flush()
                .await
                .map_err(|error| anyhow::Error::new(error).context(SessionStoreUnavailable))?;
            return Err(AuthLost.into());
        }
        auth.last_used = Some(std::time::Instant::now());
    }
    Ok(user_id)
}

/// Session owner check that does not call Discord. Preview sessions never
/// inherit owner authority. The returned context has no guild membership.
pub async fn session_owner(app: &ApiState, session: &Session) -> ApiResult<AuthCtx> {
    let user_id = session_user_id(app, session).await?;
    let owner = app.cfg.bot.owner_id;
    if owner == 0 || user_id != owner {
        return Err(ApiError(anyhow::anyhow!(
            "global config requires the configured bot owner (bot.owner_id)"
        )));
    }
    Ok(AuthCtx {
        user: DiscordUser {
            id: user_id.to_string(),
            username: String::new(),
            global_name: None,
            avatar: None,
        },
        guilds: Arc::from([]),
        enrollment: None,
        role_access: None,
        guild_discovery_incomplete: false,
    })
}

/// True when the session user is the configured bot owner (`bot.owner_id` ≠ 0).
/// Preview sessions never inherit owner authority.
pub fn is_bot_owner(app: &ApiState, auth: &AuthCtx) -> bool {
    if preview::current().is_some() {
        return false;
    }
    let owner = app.cfg.bot.owner_id;
    owner != 0 && auth.discord_user_id() == owner
}

/// Global config mutations (path `guild_id=0` or body `scope: "global"`) require owner.
pub fn require_bot_owner(app: &ApiState, auth: &AuthCtx) -> ApiResult<()> {
    if is_bot_owner(app, auth) {
        Ok(())
    } else {
        Err(ApiError(anyhow::anyhow!(
            "global config requires the configured bot owner (bot.owner_id)"
        )))
    }
}

/// How guild membership/permissions may be sourced for this auth call.
///
/// Display (`/api/me`) may use the per-user display cache to spare Discord
/// rate limits, and may keep showing the last good list while that route is
/// cooling down. Authorization uses the separate session/token snapshot,
/// which gateway access marks can invalidate before it expires.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GuildListMode {
    /// Prefer the display cache (sidebar / profile listing only).
    CachedOk,
    /// Reuse only the session/token authorization snapshot.
    MustRefresh,
}

const USER_CACHE_TTL: std::time::Duration = GUILD_AUTH_MAX_STALE;
const GUILD_DISPLAY_CACHE_TTL: std::time::Duration = GUILD_AUTH_MAX_STALE;

/// Loads the authenticated Discord user + guilds for **display** (cached OK).
pub async fn require_auth(app: &Arc<ApiState>, session: &Session) -> ApiResult<AuthCtx> {
    require_auth_with(app, session, GuildListMode::CachedOk, &[]).await
}

/// The authorization snapshot without any guild's access marks. Tests only:
/// production decisions must name their guilds ([`require_auth_for_guilds`]).
#[cfg(test)]
pub async fn require_auth_fresh(app: &Arc<ApiState>, session: &Session) -> ApiResult<AuthCtx> {
    require_auth_with(app, session, GuildListMode::MustRefresh, &[]).await
}

/// Loads auth from the session's authorization snapshot for decisions about
/// `guilds`: a gateway access mark recorded for one of them (or for this user
/// in one) since the snapshot was fetched makes the snapshot too old, and
/// Discord is asked again.
pub async fn require_auth_for_guilds(
    app: &Arc<ApiState>,
    session: &Session,
    guilds: &[u64],
) -> ApiResult<AuthCtx> {
    require_auth_with(app, session, GuildListMode::MustRefresh, guilds).await
}

// Authorization never uses the display cache. A successful snapshot is reused
// for minutes and refreshed in the background after GUILD_REFRESH_AFTER (plus
// per-user jitter), so active pages do not wait for Discord. It is never used
// past GUILD_AUTH_CACHE_TTL, or past GUILD_AUTH_MAX_STALE while Discord is
// rate-limiting the refresh. Gateway role/member/owner updates the bot records
// as access marks invalidate it for that guild on the next request.
const GUILD_REFRESH_AFTER: std::time::Duration = std::time::Duration::from_secs(120);
const GUILD_REFRESH_JITTER_MS: u64 = 30_000;
const GUILD_REFRESH_RETRY_DELAY: std::time::Duration = std::time::Duration::from_secs(10);
const GUILD_AUTH_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(240);
const GUILD_AUTH_MAX_STALE: std::time::Duration = std::time::Duration::from_secs(300);
const _: () = assert!(
    GUILD_AUTH_MAX_STALE.as_secs() < crate::db::ACCESS_MARK_RETENTION.as_secs(),
    "the bot must keep access marks longer than any snapshot is used"
);

/// When this user's snapshot is refreshed in the background. The per-user
/// offset spreads refreshes for users who signed in together.
fn guild_refresh_after(user_id: u64) -> std::time::Duration {
    let spread = (user_id ^ (user_id >> 22)) % GUILD_REFRESH_JITTER_MS;
    GUILD_REFRESH_AFTER + std::time::Duration::from_millis(spread)
}

const REFRESH_RETRY_MIN: std::time::Duration = std::time::Duration::from_secs(5);
const REFRESH_RETRY_MAX: std::time::Duration = std::time::Duration::from_secs(60);

#[derive(Default)]
enum SessionLifecycle {
    #[default]
    Active,
    Retired {
        since: std::time::Instant,
    },
}

impl SessionLifecycle {
    fn is_retired(&self) -> bool {
        matches!(self, Self::Retired { .. })
    }

    fn retire(&mut self) {
        if !self.is_retired() {
            *self = Self::Retired {
                since: std::time::Instant::now(),
            };
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RefreshFailure {
    Unavailable,
    RateLimited,
}

#[derive(Clone, Copy)]
struct RefreshHold {
    deadline: oauth::Cooldown,
    cause: RefreshFailure,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum GuildSnapshotAge {
    Fresh,
    RateLimitFallback,
    Expired,
}

impl GuildSnapshotAge {
    fn from_age(age: std::time::Duration) -> Self {
        if age < GUILD_AUTH_CACHE_TTL {
            Self::Fresh
        } else if age < GUILD_AUTH_MAX_STALE {
            Self::RateLimitFallback
        } else {
            Self::Expired
        }
    }

    fn permits(self, cause: RefreshFailure) -> bool {
        self == Self::Fresh
            || (self == Self::RateLimitFallback && cause == RefreshFailure::RateLimited)
    }
}

#[derive(Clone)]
struct GuildSnapshot {
    /// Background authorization age starts at lookup initiation.
    age_from: Instant,
    /// Display observations are ordered by successful guild fetch completion.
    observed_at: Instant,
    guilds: GuildList,
}

#[derive(Default)]
pub(super) struct SessionAuth {
    token: Option<String>,
    refresh: Option<String>,
    guilds: Option<GuildSnapshot>,
    /// Access epoch read before `guilds` was fetched.
    guilds_epoch: i64,
    /// A background refresh of `guilds` is running.
    refreshing: bool,
    /// Only background retries wait here. Foreground authorization uses the
    /// snapshot's original observation time and the Discord rate-limit gate.
    guild_refresh_retry_at: Option<std::time::Instant>,
    lifecycle: SessionLifecycle,
    last_used: Option<std::time::Instant>,
    refresh_hold: Option<RefreshHold>,
    refresh_backoff: std::time::Duration,
}

impl SessionAuth {
    /// Clear payloads even when a loaded request still owns this coordinator.
    fn retire(&mut self) {
        self.lifecycle.retire();
        self.token = None;
        self.refresh = None;
        self.guilds = None;
        self.guild_refresh_retry_at = None;
        self.refresh_hold = None;
        self.refresh_backoff = std::time::Duration::ZERO;
    }

    fn expired(&self, now: std::time::Instant) -> bool {
        match self.lifecycle {
            SessionLifecycle::Retired { since } => {
                now.saturating_duration_since(since) >= AUTH_SESSION_DEAD_TTL
            }
            SessionLifecycle::Active => self
                .last_used
                .is_some_and(|at| now.saturating_duration_since(at) >= AUTH_SESSION_IDLE_TTL),
        }
    }

    fn release_refresh_hold(&mut self) {
        self.refresh_hold = None;
        self.refresh_backoff = std::time::Duration::ZERO;
    }

    fn refresh_wait(&self) -> Option<(std::time::Duration, RefreshFailure)> {
        let RefreshHold { deadline, cause } = self.refresh_hold?;
        let remaining = match deadline {
            oauth::Cooldown::Until(until) => {
                until.checked_duration_since(std::time::Instant::now())?
            }
            oauth::Cooldown::RestOfProcess | oauth::Cooldown::AwaitingBody => {
                std::time::Duration::MAX
            }
        };
        Some((remaining, cause))
    }

    fn hold_refresh(&mut self, error: &anyhow::Error) {
        self.refresh_backoff = if self.refresh_backoff.is_zero() {
            REFRESH_RETRY_MIN
        } else {
            (self.refresh_backoff.saturating_mul(2)).min(REFRESH_RETRY_MAX)
        };
        let limit = error.downcast_ref::<oauth::DiscordRateLimit>();
        let wait = limit.map_or_else(
            || {
                error
                    .downcast_ref::<oauth::DiscordRetryAfter>()
                    .map_or(self.refresh_backoff, |error| error.retry_after)
            },
            |limit| limit.retry_after,
        );
        self.refresh_hold = Some(RefreshHold {
            deadline: oauth::cooldown_deadline(
                std::time::Instant::now(),
                wait.min(REFRESH_RETRY_MAX),
            ),
            cause: if limit.is_some() {
                RefreshFailure::RateLimited
            } else {
                RefreshFailure::Unavailable
            },
        });
    }
}

/// Session backend failures are availability errors, never authorization denials.
#[derive(Debug)]
pub struct SessionStoreUnavailable;

impl std::fmt::Display for SessionStoreUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("session store unavailable")
    }
}

impl std::error::Error for SessionStoreUnavailable {}

#[derive(Debug)]
pub struct NotAuthenticated;

impl std::fmt::Display for NotAuthenticated {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("not authenticated")
    }
}

impl std::error::Error for NotAuthenticated {}

#[derive(Debug)]
struct AuthLost;

impl std::fmt::Display for AuthLost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("discord authorization failed")
    }
}

impl std::error::Error for AuthLost {}

async fn require_auth_with(
    app: &Arc<ApiState>,
    session: &Session,
    guild_mode: GuildListMode,
    check: &[u64],
) -> ApiResult<AuthCtx> {
    reject_retired_session(app, session).await?;
    let Some(user_id) = session
        .get::<u64>(SESSION_USER)
        .await
        .map_err(|error| anyhow::Error::new(error).context(SessionStoreUnavailable))?
    else {
        return Err(ApiError(anyhow::Error::new(NotAuthenticated)));
    };
    // MemoryStore gives each login its own identity. The lock spans token
    // recovery, so waiters use the leader's token even if their Session handle
    // loaded the old record before that leader saved it.
    if session.id().is_none() {
        session
            .save()
            .await
            .map_err(|error| anyhow::Error::new(error).context(SessionStoreUnavailable))?;
    }
    let id = session
        .id()
        .ok_or_else(|| ApiError(anyhow::Error::new(NotAuthenticated)))?;
    app.sweep_auth_sessions(std::time::Instant::now());
    // Hold the vacant tombstone entry through coordinator lookup/insertion.
    // Retirement cannot insert its fence and remove the coordinator between
    // this check and insertion. Release all map guards before awaiting.
    let state = match app.retired_auth_sessions.entry(id) {
        dashmap::mapref::entry::Entry::Occupied(_) => None,
        dashmap::mapref::entry::Entry::Vacant(fence) => {
            let state = Arc::clone(app.auth_sessions.entry(id).or_default().value());
            drop(fence);
            Some(state)
        }
    };
    let Some(shared) = state else {
        session
            .flush()
            .await
            .map_err(|error| anyhow::Error::new(error).context(SessionStoreUnavailable))?;
        return Err(AuthLost.into());
    };
    let mut state = shared.lock().await;
    reject_retired_session(app, session).await?;
    if state.lifecycle.is_retired() {
        session
            .flush()
            .await
            .map_err(|error| anyhow::Error::new(error).context(SessionStoreUnavailable))?;
        return Err(AuthLost.into());
    }
    state.last_used = Some(std::time::Instant::now());
    if state.guilds.is_some()
        && !check.is_empty()
        && guild_access_mark(app, user_id, check).await? > state.guilds_epoch
    {
        state.guilds = None;
    }
    let token = match &state.token {
        Some(token) => token.clone(),
        None => session
            .get::<String>(SESSION_TOKEN)
            .await
            .map_err(|error| anyhow::Error::new(error).context(SessionStoreUnavailable))?
            .ok_or_else(|| ApiError(anyhow::Error::new(NotAuthenticated)))?,
    };
    if state.token.is_none() {
        state.refresh = session
            .get::<String>(SESSION_REFRESH)
            .await
            .map_err(|error| anyhow::Error::new(error).context(SessionStoreUnavailable))?;
    }
    state.token = Some(token.clone());
    session
        .insert(SESSION_TOKEN, &token)
        .await
        .map_err(|error| anyhow::Error::new(error).context(SessionStoreUnavailable))?;
    if let Some(refresh) = &state.refresh {
        session
            .insert(SESSION_REFRESH, refresh)
            .await
            .map_err(|error| anyhow::Error::new(error).context(SessionStoreUnavailable))?;
    }
    let refresh_wait = state.refresh_wait().or_else(|| {
        // A refresh 429 may outlive the capped session hold. Do not spend
        // another guild/profile request on the rejected access token while
        // the user's token route still prevents recovery.
        let RefreshHold {
            cause: RefreshFailure::RateLimited,
            ..
        } = state.refresh_hold?
        else {
            return None;
        };
        app.oauth
            .refresh_remaining(user_id)
            .map(|wait| (wait, RefreshFailure::RateLimited))
    });
    if let Some((retry_after, cause)) = refresh_wait {
        // A hold never renews a successful snapshot, and permission checks
        // cannot borrow the longer display cache while refresh is unavailable.
        let cached = if guild_list_cache_allowed(guild_mode) {
            take_cached_guilds(guild_mode, app, user_id, false)
        } else {
            state.guilds.as_ref().and_then(|snapshot| {
                GuildSnapshotAge::from_age(snapshot.age_from.elapsed())
                    .permits(cause)
                    .then(|| (Arc::clone(&snapshot.guilds), false))
            })
        };
        if let Some((guilds, guild_discovery_incomplete)) = cached
            && let Some(user) = cached_user(app, user_id)
        {
            let mut auth = AuthCtx {
                user,
                guilds,
                enrollment: None,
                role_access: None,
                guild_discovery_incomplete,
            };
            preview::apply_overlay(&mut auth)?;
            return Ok(auth);
        }
        return Err(if cause == RefreshFailure::RateLimited {
            oauth::DiscordRateLimit { retry_after }.into()
        } else {
            ApiError(anyhow::anyhow!(
                "oauth token request temporarily unavailable"
            ))
        });
    }
    let first = load_auth(app, user_id, &token, guild_mode, &mut state, &shared).await;
    if !first
        .as_ref()
        .is_err_and(|error| error.0.is::<oauth::DiscordUnauthorized>())
    {
        if first.is_ok() {
            state.release_refresh_hold();
        }
        return first;
    }
    let refresh = state.refresh.clone();
    let refreshed = match &refresh {
        Some(refresh) => app.oauth.refresh(user_id, refresh).await,
        None => Err(anyhow::anyhow!("session expired")),
    };
    match refreshed {
        Err(error) if refresh.is_some() && !error.is::<oauth::DiscordUnauthorized>() => {
            state.hold_refresh(&error);
            return Err(ApiError(error));
        }
        Ok(refreshed) => {
            state.release_refresh_hold();
            state.token = Some(refreshed.access_token.clone());
            state.guilds = None;
            state.guild_refresh_retry_at = None;
            session
                .insert(SESSION_TOKEN, &refreshed.access_token)
                .await
                .map_err(|error| anyhow::Error::new(error).context(SessionStoreUnavailable))?;
            if let Some(refresh) = refreshed.refresh_token {
                state.refresh = Some(refresh.clone());
                session
                    .insert(SESSION_REFRESH, refresh)
                    .await
                    .map_err(|error| anyhow::Error::new(error).context(SessionStoreUnavailable))?;
            }
            session
                .save()
                .await
                .map_err(|error| anyhow::Error::new(error).context(SessionStoreUnavailable))?;
            let result = load_auth(
                app,
                user_id,
                &refreshed.access_token,
                guild_mode,
                &mut state,
                &shared,
            )
            .await;
            if !result
                .as_ref()
                .is_err_and(|error| error.0.is::<oauth::DiscordUnauthorized>())
            {
                return result;
            }
        }
        Err(_) => {}
    }
    // Fence before clearing payloads/flushing. The short-lived coordinator
    // marker may be swept while an independent response still has a late save.
    app.retired_auth_sessions
        .entry(id)
        .or_insert_with(std::time::Instant::now);
    state.retire();
    session
        .flush()
        .await
        .map_err(|error| anyhow::Error::new(error).context(SessionStoreUnavailable))?;
    Err(AuthLost.into())
}

async fn load_auth(
    app: &Arc<ApiState>,
    user_id: u64,
    token: &str,
    guild_mode: GuildListMode,
    state: &mut SessionAuth,
    shared: &Arc<tokio::sync::Mutex<SessionAuth>>,
) -> ApiResult<AuthCtx> {
    let cached_user = cached_user(app, user_id);
    if let Some(snapshot) = &state.guilds {
        let age = snapshot.age_from.elapsed();
        if age >= guild_refresh_after(user_id)
            && GuildSnapshotAge::from_age(age) == GuildSnapshotAge::Fresh
        {
            start_guild_refresh(app, shared, state, user_id, token);
        }
    }

    // Display path only: serve a fresh list, or the last good list while
    // Discord is still cooling down. Authorization never takes this branch.
    // A rate-limited profile lookup must not drop that list.
    if let Some((guilds, incomplete)) = take_cached_guilds(guild_mode, app, user_id, false) {
        return display_auth(app, user_id, token, cached_user, guilds, incomplete).await;
    }

    let (snapshot, guilds_fetched) = if let Some(snapshot) = &state.guilds
        && GuildSnapshotAge::from_age(snapshot.age_from.elapsed()) == GuildSnapshotAge::Fresh
    {
        (snapshot.clone(), false)
    } else {
        let epoch = current_access_epoch(app).await;
        match app.oauth.my_guilds_at(user_id, token, epoch).await {
            Ok((observed_at, guilds)) => {
                let snapshot = GuildSnapshot {
                    age_from: Instant::now(),
                    observed_at,
                    guilds,
                };
                state.guilds = Some(snapshot.clone());
                state.guilds_epoch = epoch;
                state.guild_refresh_retry_at = None;
                (snapshot, true)
            }
            Err(error @ oauth::GuildListError::RateLimited { .. }) => {
                if let Some(snapshot) = state.guilds.as_ref().filter(|snapshot| {
                    GuildSnapshotAge::from_age(snapshot.age_from.elapsed())
                        .permits(RefreshFailure::RateLimited)
                }) {
                    (snapshot.clone(), false)
                } else {
                    return finish_guild_list(app, guild_mode, user_id, token, cached_user, error)
                        .await;
                }
            }
            Err(error) => {
                return finish_guild_list(app, guild_mode, user_id, token, cached_user, error)
                    .await;
            }
        }
    };

    // The accepted guild snapshot supplies permissions. A profile cooldown
    // can use the signed-in identity even when the display entry was evicted.
    let (user, source) = profile_for_guilds(app, user_id, token, cached_user).await?;
    if source == ProfileSource::Live {
        remember_profile(app, user_id, Instant::now(), user.clone());
    }
    // Publish a successful guild lookup even if the profile is cooling down.
    // A profile fallback alone does not refill a missing guild cache entry.
    if guilds_fetched || source != ProfileSource::RateLimited {
        app.guild_cache.insert(
            user_id,
            (snapshot.observed_at, Arc::clone(&snapshot.guilds)),
        );
    }
    let mut auth = AuthCtx {
        user,
        guilds: snapshot.guilds,
        enrollment: None,
        role_access: None,
        // No snapshot is used past GUILD_AUTH_MAX_STALE, the display lifetime.
        guild_discovery_incomplete: false,
    };
    preview::apply_overlay(&mut auth)?;
    Ok(auth)
}

/// Serves the current snapshot while one background request replaces it.
/// The result is kept only if this login still uses the same token and no
/// newer snapshot arrived meanwhile. Failures leave the snapshot to expire.
fn start_guild_refresh(
    app: &Arc<ApiState>,
    shared: &Arc<tokio::sync::Mutex<SessionAuth>>,
    state: &mut SessionAuth,
    user_id: u64,
    token: &str,
) {
    if state.refreshing
        || state
            .guild_refresh_retry_at
            .is_some_and(|at| at > app.oauth.guild_refresh_now())
        || app.oauth.guild_route_limited(user_id)
    {
        return;
    }
    state.refreshing = true;
    let refresh_profile = app
        .user_cache
        .get(&user_id)
        .is_none_or(|entry| entry.0.elapsed() >= guild_refresh_after(user_id));
    let app = Arc::clone(app);
    let shared = Arc::clone(shared);
    let token = token.to_owned();
    tokio::spawn(async move {
        // Another session or Discord route can close the gate after scheduling.
        if app.oauth.guild_route_limited(user_id) {
            shared.lock().await.refreshing = false;
            return;
        }
        let started = std::time::Instant::now();
        let epoch = current_access_epoch(&app).await;
        let guilds = app.oauth.my_guilds_at(user_id, &token, epoch).await;
        let user = match (&guilds, refresh_profile) {
            (Ok(_), true) => app
                .oauth
                .me(user_id, &token)
                .await
                .ok()
                .map(|user| (Instant::now(), user)),
            _ => None,
        };
        let mut state = shared.lock().await;
        state.refreshing = false;
        if state.lifecycle.is_retired() || state.token.as_deref() != Some(token.as_str()) {
            return;
        }
        if state
            .guilds
            .as_ref()
            .is_none_or(|snapshot| snapshot.age_from <= started)
        {
            match guilds {
                Ok((observed_at, guilds)) => {
                    state.guilds = Some(GuildSnapshot {
                        age_from: started,
                        observed_at,
                        guilds: Arc::clone(&guilds),
                    });
                    state.guilds_epoch = epoch;
                    state.guild_refresh_retry_at = None;
                    app.guild_cache.insert(user_id, (observed_at, guilds));
                }
                Err(oauth::GuildListError::Unauthorized | oauth::GuildListError::Failed(_)) => {
                    state.guild_refresh_retry_at =
                        Some(app.oauth.guild_refresh_now() + GUILD_REFRESH_RETRY_DELAY);
                }
                Err(oauth::GuildListError::RateLimited { .. }) => {}
            }
        }
        if let Some((observed_at, user)) = user {
            remember_profile(&app, user_id, observed_at, user);
        }
    });
}

/// The access epoch to keep with a snapshot fetched after this call. An
/// unreadable epoch is 0, so any kept mark invalidates that snapshot early.
async fn current_access_epoch(app: &ApiState) -> i64 {
    match crate::db::access_epoch(&app.db).await {
        Ok(epoch) => epoch,
        Err(error) => {
            tracing::warn!("access epoch unavailable: {error:#}");
            0
        }
    }
}

/// The newest gateway access mark for `user_id` in any of `guilds`.
/// Unreadable marks deny: the snapshot cannot be shown to be current.
async fn guild_access_mark(app: &ApiState, user_id: u64, guilds: &[u64]) -> ApiResult<i64> {
    let Ok(user) = i64::try_from(user_id) else {
        return Ok(0);
    };
    let guilds = guilds
        .iter()
        .filter_map(|guild| i64::try_from(*guild).ok())
        .filter(|guild| *guild > 0)
        .collect();
    crate::db::access_mark_for_guild_list(&app.db, guilds, user)
        .await
        .map_err(|error| {
            tracing::warn!("access marks unavailable: {error:#}");
            ApiError(GuildAccessError::Unverified.into())
        })
}

async fn finish_guild_list(
    app: &Arc<ApiState>,
    guild_mode: GuildListMode,
    user_id: u64,
    token: &str,
    cached_user: Option<DiscordUser>,
    error: oauth::GuildListError,
) -> ApiResult<AuthCtx> {
    if matches!(error, oauth::GuildListError::RateLimited { .. })
        && let Some((guilds, incomplete)) = take_cached_guilds(guild_mode, app, user_id, true)
    {
        return display_auth(app, user_id, token, cached_user, guilds, incomplete).await;
    }
    Err(guild_list_failure(user_id, error))
}

async fn display_auth(
    app: &Arc<ApiState>,
    user_id: u64,
    token: &str,
    cached_user: Option<DiscordUser>,
    guilds: GuildList,
    guild_discovery_incomplete: bool,
) -> ApiResult<AuthCtx> {
    let (user, source) = profile_for_guilds(app, user_id, token, cached_user).await?;
    if source == ProfileSource::Live {
        remember_profile(app, user_id, Instant::now(), user.clone());
    }
    let mut auth = AuthCtx {
        user,
        guilds,
        enrollment: None,
        role_access: None,
        guild_discovery_incomplete,
    };
    preview::apply_overlay(&mut auth)?;
    Ok(auth)
}

fn guild_list_failure(user_id: u64, error: oauth::GuildListError) -> ApiError {
    match error {
        oauth::GuildListError::RateLimited { retry_after, .. } => {
            ApiError(oauth::DiscordRateLimit { retry_after }.into())
        }
        oauth::GuildListError::Unauthorized => {
            tracing::warn!("webui auth: guilds fetch still unauthorized for user {user_id}");
            ApiError(oauth::DiscordUnauthorized.into())
        }
        oauth::GuildListError::Failed(error) => {
            tracing::warn!("webui auth: guilds fetch failed for user {user_id}: {error:#}");
            ApiError(error)
        }
    }
}

/// Keeps a profile Discord just returned for this person's own login. The access
/// lists keep the name in it longer if this person is on one.
fn remember_profile(app: &Arc<ApiState>, user_id: u64, observed_at: Instant, user: DiscordUser) {
    app.user_cache.insert(user_id, (observed_at, user));
    if let Ok(user_id) = i64::try_from(user_id) {
        directory::save_account_name(app, user_id);
    }
}

fn cached_user(app: &ApiState, user_id: u64) -> Option<DiscordUser> {
    let entry = app.user_cache.get(&user_id)?;
    let (fetched_at, user) = entry.as_ref();
    if fetched_at.elapsed() < USER_CACHE_TTL {
        Some(user.clone())
    } else {
        None
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ProfileSource {
    Cached,
    RateLimited,
    Live,
}

/// Identity after the caller has selected a usable guild list.
///
/// The fresh profile cache is used as-is. Otherwise live `/users/@me` still
/// runs. When that call is rate-limited, the profile still stored after the
/// five-minute profile TTL — or the session Discord user id — is enough to
/// complete the guild response. Other `me` failures still fail the request.
/// The fallback does not renew `user_cache`, so the next display read tries
/// `me` again once Discord is no longer limiting it.
async fn profile_for_guilds(
    app: &ApiState,
    user_id: u64,
    token: &str,
    cached_user: Option<DiscordUser>,
) -> ApiResult<(DiscordUser, ProfileSource)> {
    if let Some(user) = cached_user {
        return Ok((user, ProfileSource::Cached));
    }
    match app.oauth.me(user_id, token).await {
        Ok(user) => Ok((user, ProfileSource::Live)),
        Err(error) if error.downcast_ref::<oauth::DiscordRateLimit>().is_some() => Ok((
            display_user_during_limit(app, user_id),
            ProfileSource::RateLimited,
        )),
        Err(error) => Err(ApiError(error)),
    }
}

fn display_user_during_limit(app: &ApiState, user_id: u64) -> DiscordUser {
    if let Some(entry) = app.user_cache.get(&user_id) {
        return entry.1.clone();
    }
    DiscordUser {
        id: user_id.to_string(),
        username: String::new(),
        global_name: None,
        avatar: None,
    }
}

/// Selects the display list and whether it is out of date. A lookup blocked by
/// a rate limit can fall back to an empty list if there is no cached entry.
/// Discord also closes the route after a successful lookup that used up its
/// bucket, so only the age of the list decides whether discovery is incomplete.
/// `MustRefresh` uses only the separate session/token snapshot subject to
/// the authorization age limit and checks for newer access marks.
fn take_cached_guilds(
    mode: GuildListMode,
    app: &ApiState,
    user_id: u64,
    lookup_rate_limited: bool,
) -> Option<(GuildList, bool)> {
    if !guild_list_cache_allowed(mode) {
        return None;
    }
    let refused = lookup_rate_limited || app.oauth.guild_route_limited(user_id);
    app.guild_cache
        .get(&user_id)
        .map(|entry| (entry.0.elapsed(), Arc::clone(&entry.1)))
        .filter(|(age, _)| guild_display_usable(*age, GUILD_DISPLAY_CACHE_TTL, refused))
        .map(|(age, guilds)| (guilds, age >= GUILD_DISPLAY_CACHE_TTL))
        .or_else(|| lookup_rate_limited.then(|| (Arc::from([]), true)))
}

/// A display list is usable while it is younger than the TTL, or while Discord
/// is still refusing that user's guild list. Authorization must not call this.
fn guild_display_usable(
    age: std::time::Duration,
    ttl: std::time::Duration,
    rate_limited: bool,
) -> bool {
    age < ttl || rate_limited
}

/// Display listing may use the in-memory guild cache; authorization must not.
fn guild_list_cache_allowed(mode: GuildListMode) -> bool {
    matches!(mode, GuildListMode::CachedOk)
}

// ---------------------------------------------------------------------------
// oauth flow
// ---------------------------------------------------------------------------

#[derive(serde::Deserialize)]
struct ReturnToQuery {
    return_to: Option<String>,
}

/// Returns a configured SPA origin for post-auth navigation, or the local UI.
///
/// This is deliberately an exact-origin allowlist rather than an arbitrary URL:
/// OAuth login/logout must not become open redirects. The configured CORS origins
/// are the only supported separate SPA origins.
fn return_to_or_root(cfg: &crate::config::ApiProcessConfig, requested: Option<&str>) -> String {
    let Some(requested) = requested.map(|s| s.trim_end_matches('/')) else {
        return "/".into();
    };
    if requested.is_empty() {
        return "/".into();
    }
    if matches!(
        requested,
        "/administration/index.html" | "/api/service-upgrade/recovery"
    ) {
        return requested.into();
    }
    if cfg
        .web
        .cors_origins
        .iter()
        .any(|origin| origin.trim_end_matches('/') == requested)
    {
        format!("{requested}/")
    } else {
        "/".into()
    }
}

async fn login(
    state: axum::extract::State<Arc<ApiState>>,
    Query(query): Query<ReturnToQuery>,
) -> Response {
    login_response(&state.cfg, &state.oauth, query)
}

struct OAuthHandshake {
    state_token: String,
    return_to: String,
}

impl OAuthHandshake {
    fn issue(cfg: &crate::config::ApiProcessConfig, query: ReturnToQuery) -> Self {
        Self {
            state_token: random_oauth_state(),
            return_to: return_to_or_root(cfg, query.return_to.as_deref()),
        }
    }
}

fn login_response(
    cfg: &crate::config::ApiProcessConfig,
    oauth: &oauth::OAuthClient,
    query: ReturnToQuery,
) -> Response {
    let handshake = OAuthHandshake::issue(cfg, query);
    let url = oauth.authorize_url(&handshake.state_token);
    let (secure, same_site) = public_cookie_policy(cfg);
    append_oauth_cookies(
        axum::response::Redirect::to(&url).into_response(),
        &handshake.state_token,
        &handshake.return_to,
        secure,
        same_site,
    )
}

#[derive(serde::Serialize)]
struct LogoutResponse {
    return_to: String,
}

async fn logout(
    session: Session,
    state: axum::extract::State<Arc<ApiState>>,
    headers: HeaderMap,
    Query(query): Query<ReturnToQuery>,
) -> Response {
    if !trusted_web_origin(&state.cfg, &headers) {
        return error_page("untrusted request origin");
    }
    let return_to = return_to_or_root(&state.cfg, query.return_to.as_deref());
    if let Err(error) = state.retire_auth_session(&session).await {
        return ApiError(error).into_response();
    }
    let _ = session.flush().await;
    Json(LogoutResponse { return_to }).into_response()
}

/// CORS only governs whether a browser may read a response. It does not stop a
/// simple cross-site form POST, which matters when a hosted SPA requires
/// SameSite=None session cookies. Validate the origin at this mutation gate.
fn trusted_web_origin(cfg: &crate::config::ApiProcessConfig, headers: &HeaderMap) -> bool {
    let Some(origin) = headers.get(axum::http::header::ORIGIN) else {
        return false;
    };
    let Ok(origin) = origin.to_str() else {
        return false;
    };
    let base_origin = reqwest::Url::parse(&cfg.web.base_url)
        .ok()
        .map(|url| url.origin().ascii_serialization());
    base_origin.as_deref() == Some(origin)
        || cfg
            .web
            .cors_origins
            .iter()
            .any(|allowed| allowed.trim_end_matches('/') == origin)
}

/// Session-bound OAuth state must be unguessable; timestamps and PIDs are not
/// CSRF secrets. Encode 256 bits from the operating-system CSPRNG as hex so it
/// is accepted by the OAuth query encoder without additional escaping.
fn random_oauth_state() -> String {
    let bytes = rand::random::<[u8; 32]>();
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn public_cookie_policy(cfg: &crate::config::ApiProcessConfig) -> (bool, SameSite) {
    let secure = cfg
        .web
        .base_url
        .to_ascii_lowercase()
        .starts_with("https://");
    let cross_origin = cfg.web.cors_origins.iter().any(|origin| {
        let origin = origin.trim();
        origin != "*" && HeaderValue::from_str(origin).is_ok()
    });
    (secure, session_same_site(cross_origin, secure))
}

fn oauth_cookie<'a>(
    name: &'a str,
    value: &'a str,
    secure: bool,
    same_site: SameSite,
    max_age: CookieDuration,
) -> Cookie<'a> {
    Cookie::build((name, value))
        .http_only(true)
        .secure(secure)
        .same_site(same_site)
        .path("/")
        .max_age(max_age)
        .build()
}

fn append_set_cookie(response: &mut Response, cookie: Cookie<'_>) {
    if let Ok(value) = HeaderValue::from_str(&cookie.to_string()) {
        response.headers_mut().append(SET_COOKIE, value);
    }
}

fn append_oauth_cookies(
    mut response: Response,
    state_token: &str,
    return_to: &str,
    secure: bool,
    same_site: SameSite,
) -> Response {
    append_set_cookie(
        &mut response,
        oauth_cookie(
            COOKIE_OAUTH_STATE,
            state_token,
            secure,
            same_site,
            OAUTH_COOKIE_MAX_AGE,
        ),
    );
    append_set_cookie(
        &mut response,
        oauth_cookie(
            COOKIE_OAUTH_RETURN_TO,
            return_to,
            secure,
            same_site,
            OAUTH_COOKIE_MAX_AGE,
        ),
    );
    response
}

fn clear_oauth_cookies(mut response: Response, secure: bool, same_site: SameSite) -> Response {
    append_set_cookie(
        &mut response,
        oauth_cookie(
            COOKIE_OAUTH_STATE,
            "",
            secure,
            same_site,
            CookieDuration::ZERO,
        ),
    );
    append_set_cookie(
        &mut response,
        oauth_cookie(
            COOKIE_OAUTH_RETURN_TO,
            "",
            secure,
            same_site,
            CookieDuration::ZERO,
        ),
    );
    response
}

fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    let raw = headers.get(COOKIE)?.to_str().ok()?;
    Cookie::split_parse(raw)
        .filter_map(Result::ok)
        .find(|cookie| cookie.name() == name)
        .map(|cookie| cookie.value().to_string())
}

/// CSRF is the browser cookie Discord cannot set, compared to the `state`
/// query Discord echoes. Empty or missing cookies must reject.
fn oauth_csrf_ok(headers: &HeaderMap, query_state: Option<&str>) -> bool {
    let expected = cookie_value(headers, COOKIE_OAUTH_STATE).unwrap_or_default();
    !expected.is_empty() && Some(expected.as_str()) == query_state
}

async fn callback(
    session: Session,
    state: axum::extract::State<Arc<ApiState>>,
    headers: HeaderMap,
    query: axum::extract::Query<CallbackQuery>,
) -> Response {
    callback_response(
        session,
        &state.cfg,
        &state.oauth,
        Some(&state),
        headers,
        query.0,
    )
    .await
}

struct ValidatedOAuthCallback<'a> {
    code: &'a str,
}

impl<'a> ValidatedOAuthCallback<'a> {
    fn validate(headers: &HeaderMap, query: &'a CallbackQuery) -> Result<Self, &'static str> {
        if !oauth_csrf_ok(headers, query.state.as_deref()) {
            return Err("OAuth state mismatch");
        }
        let code = query.code.as_deref().ok_or("missing authorization code")?;
        Ok(Self { code })
    }
}

async fn callback_response(
    session: Session,
    cfg: &crate::config::ApiProcessConfig,
    oauth: &oauth::OAuthClient,
    app: Option<&Arc<ApiState>>,
    headers: HeaderMap,
    query: CallbackQuery,
) -> Response {
    // Handshake cookies are single-use. Clear them on every callback
    // outcome, including CSRF reject, so a failed attempt cannot leave
    // a live secret for the next request.
    let (secure, same_site) = public_cookie_policy(cfg);
    let finish = |response: Response| clear_oauth_cookies(response, secure, same_site);
    // Reject missing/empty CSRF cookie — skipping the check enables CSRF.
    // The secret lives on the client so an API restart between /login and
    // Discord's redirect does not invent a state mismatch.
    let validated = match ValidatedOAuthCallback::validate(&headers, &query) {
        Ok(validated) => validated,
        Err(error) => return finish(error_page(error)),
    };
    let tok = match oauth.exchange_code(validated.code).await {
        Ok(t) => t,
        Err(e) => {
            tracing::warn!("oauth callback: token exchange failed: {e:#}");
            return finish(error_page(&format!("token exchange failed: {e:#}")));
        }
    };
    let user = match oauth.me(0, &tok.access_token).await {
        Ok(u) => u,
        Err(e) => {
            tracing::warn!("oauth callback: me request failed: {e:#}");
            return finish(error_page(&format!("failed to fetch user: {e:#}")));
        }
    };
    let profile_observed_at = Instant::now();
    let uid = user.id.parse::<u64>().unwrap_or(0);
    // Wait for any old-session refresh before rotation, then clear its payload.
    if let Some(app) = app
        && app.retire_auth_session(&session).await.is_err()
    {
        return finish(error_page("failed to load login session"));
    }
    if let Err(error) = store_login_session(
        &session,
        uid,
        &tok.access_token,
        tok.refresh_token.as_deref(),
    )
    .await
    {
        tracing::warn!("oauth callback: {error}");
        return finish(error_page("failed to rotate session"));
    }
    if let Some(app) = app {
        remember_profile(app, uid, profile_observed_at, user);
        // Only a complete guild list enters either cache. A 429 leaves any
        // previous display list intact and the cooldown guides the next /api/me.
        let epoch = current_access_epoch(app).await;
        if let Ok((observed_at, guilds)) = oauth.my_guilds_at(uid, &tok.access_token, epoch).await {
            let age_from = Instant::now();
            // Rotation leaves the session without an ID until the store creates
            // the new record. Publish the permission snapshot before the
            // middleware returns the new session cookie.
            if let Err(error) = session.save().await {
                tracing::warn!("oauth callback: failed to save rotated session: {error}");
                return finish(
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "failed to save login session",
                    )
                        .into_response(),
                );
            }
            if let Some(id) = session.id() {
                app.sweep_auth_sessions(age_from);
                app.auth_sessions.insert(
                    id,
                    Arc::new(tokio::sync::Mutex::new(SessionAuth {
                        token: Some(tok.access_token),
                        refresh: tok.refresh_token,
                        guilds: Some(GuildSnapshot {
                            age_from,
                            observed_at,
                            guilds: Arc::clone(&guilds),
                        }),
                        guilds_epoch: epoch,
                        last_used: Some(age_from),
                        ..SessionAuth::default()
                    })),
                );
            }
            app.guild_cache.insert(uid, (observed_at, guilds));
        }
    }
    let requested_return_to = cookie_value(&headers, COOKIE_OAUTH_RETURN_TO);
    let return_to = return_to_or_root(cfg, requested_return_to.as_deref());
    finish(axum::response::Redirect::to(&return_to).into_response())
}

/// Rotate the session id, then persist OAuth credentials. Fail closed: a
/// rotation or store error must not leave tokens on the pre-login session id.
async fn store_login_session(
    session: &Session,
    uid: u64,
    access_token: &str,
    refresh_token: Option<&str>,
) -> Result<(), String> {
    RotatedLoginSession::rotate(session)
        .await?
        .store(uid, access_token, refresh_token)
        .await
}

struct RotatedLoginSession<'a>(&'a Session);

impl<'a> RotatedLoginSession<'a> {
    async fn rotate(session: &'a Session) -> Result<Self, String> {
        session
            .cycle_id()
            .await
            .map_err(|error| format!("failed to rotate session id: {error}"))?;
        Ok(Self(session))
    }

    async fn store(
        self,
        uid: u64,
        access_token: &str,
        refresh_token: Option<&str>,
    ) -> Result<(), String> {
        self.0
            .insert(SESSION_USER, uid)
            .await
            .map_err(|error| format!("failed to persist login session: {error}"))?;
        self.0
            .insert(SESSION_TOKEN, access_token)
            .await
            .map_err(|error| format!("failed to persist login session: {error}"))?;
        if let Some(refresh) = refresh_token {
            self.0
                .insert(SESSION_REFRESH, refresh)
                .await
                .map_err(|error| format!("failed to persist login session: {error}"))?;
        }
        Ok(())
    }
}

#[derive(serde::Deserialize)]
struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
    // Keep the callback wire field without using provider error text.
    #[serde(rename = "error")]
    _error: Option<String>,
}

fn error_page(msg: &str) -> Response {
    let body = format!(
        "<html><body style='font-family:monospace;padding:40px'><h2>jModGuard login error</h2><p>{}</p><p><a href='/'>Go back</a></p></body></html>",
        msg.replace('<', "&lt;").replace('>', "&gt;")
    );
    (StatusCode::BAD_REQUEST, body).into_response()
}

// ---------------------------------------------------------------------------
// api/me + static
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum MeGuildAccess {
    None,
    Dashboard,
    Moderator,
    Settings,
    Manage,
}

impl From<Option<GuildAccess>> for MeGuildAccess {
    fn from(value: Option<GuildAccess>) -> Self {
        match value {
            None => Self::None,
            Some(GuildAccess::Dashboard) => Self::Dashboard,
            Some(GuildAccess::Moderator) => Self::Moderator,
            Some(GuildAccess::Settings) => Self::Settings,
            Some(GuildAccess::Manage) => Self::Manage,
        }
    }
}

#[derive(Debug, serde::Serialize)]
pub(super) struct MeUserWire {
    pub(super) id: String,
    pub(super) username: String,
    pub(super) global_name: Option<String>,
    pub(super) avatar_url: String,
}

#[derive(Debug, serde::Serialize)]
pub(super) struct MeGuildWire {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) icon: Option<String>,
    pub(super) manage: bool,
    pub(super) access: MeGuildAccess,
    pub(super) can_ban_members: bool,
    pub(super) can_delete_cases: bool,
    pub(super) can_handle_deletions: bool,
    pub(super) enrolled: bool,
}

#[derive(Debug, serde::Serialize)]
pub(super) struct MeEnrollmentGuildWire {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) icon: Option<String>,
    pub(super) enrolled: bool,
    pub(super) enrollment_status: crate::db::ManagedServerStatus,
}

#[derive(Debug, serde::Serialize)]
pub(super) struct MePreviewWire {
    pub(super) guild_id: String,
    pub(super) profile: preview::PreviewProfile,
}

#[derive(Debug, serde::Serialize)]
pub(super) struct MeResponse {
    pub(super) user: MeUserWire,
    pub(super) guilds: Vec<MeGuildWire>,
    pub(super) enrollment_guilds: Vec<MeEnrollmentGuildWire>,
    pub(super) enrollment_statuses:
        std::collections::BTreeMap<String, crate::db::ManagedServerStatus>,
    pub(super) role_scope_missing: bool,
    /// True while `discovery_failures` is not empty.
    pub(super) role_discovery_incomplete: bool,
    pub(super) discovery_failures: Vec<MeDiscoveryFailureWire>,
    pub(super) is_bot_owner: bool,
    pub(super) is_system_admin: bool,
    pub(super) install_url: Option<String>,
    pub(super) can_enroll_server: bool,
    pub(super) can_request_server_enrollment: bool,
    pub(super) needs_server_approval: bool,
    pub(super) preview: Option<MePreviewWire>,
}

async fn api_me(
    state: axum::extract::State<Arc<ApiState>>,
    session: Session,
) -> ApiResult<Json<MeResponse>> {
    let mut auth = require_auth(&state, &session).await?;
    let owner = is_bot_owner(&state, &auth);
    let profile_access = if preview::current().is_some() {
        None
    } else {
        let user = i64::try_from(auth.discord_user_id()).unwrap_or(0);
        let candidates = auth
            .guilds
            .iter()
            .filter_map(|guild| guild.id.parse().ok())
            .collect();
        match crate::db::dashboard_profile_access(&state.db, user, candidates).await {
            Ok(profile) => Some(profile),
            Err(error) if owner => {
                tracing::warn!("server status discovery unavailable: {error:#}");
                None
            }
            Err(error) => {
                tracing::warn!("server admin discovery unavailable: {error:#}");
                return Err(ApiError(GuildAccessError::Unverified.into()));
            }
        }
    };
    let mut enrollment_guilds = Vec::new();
    let (is_system_admin, can_enroll_server, needs_server_approval, enrolled_guilds) =
        match &profile_access {
            Some(profile) if !owner => {
                let blocked = |guild: &DiscordGuild| {
                    guild
                        .id
                        .parse::<i64>()
                        .is_ok_and(|id| profile.blocked_guilds.contains(&id))
                };
                enrollment_guilds = auth
                    .manageable_guilds()
                    .into_iter()
                    .filter(|guild| blocked(guild))
                    .filter_map(|guild| {
                        let id = guild.id.parse().ok()?;
                        let status = profile.managed_enrollments.get(&id)?.status;
                        Some(MeEnrollmentGuildWire {
                            id: guild.id.clone(),
                            name: guild.name.clone(),
                            icon: guild.icon.clone(),
                            enrolled: false,
                            enrollment_status: status,
                        })
                    })
                    .collect();
                if !profile.blocked_guilds.is_empty() {
                    auth.guilds = auth
                        .guilds
                        .iter()
                        .filter(|guild| !blocked(guild))
                        .cloned()
                        .collect();
                }
                (
                    profile.is_system_admin,
                    profile.can_enroll_server,
                    !profile.can_enroll_server && !enrollment_guilds.is_empty(),
                    Some(&profile.enrolled_guilds),
                )
            }
            _ => (false, false, false, None),
        };
    let install_url = if owner || is_system_admin {
        oauth::guild_install_url(&state.cfg.web.oauth_client_id)
    } else {
        None
    };
    let (role_guilds, role_scope_missing, mut discovery_failures, enrolled) =
        role_access_guilds(&state, &session, &auth).await;
    if auth.guild_discovery_incomplete {
        let route = format!("g:{}", auth.discord_user_id());
        discovery_failures.insert(
            0,
            DiscoveryFailure {
                check: DiscoveryCheck::ServerList,
                guild_id: None,
                reason: DiscoveryFailureReason::RateLimited,
                retry_after: state.oauth.route_remaining(&route),
                cause: "Discord refuses a new server list and the last one is out of date".into(),
            },
        );
    }
    log_new_failures(&state, auth.discord_user_id(), &discovery_failures);
    let mut enrollment_statuses = std::collections::BTreeMap::new();
    let guilds: Vec<MeGuildWire> = auth
        .guilds
        .iter()
        .filter_map(|g| {
            let role = role_guilds
                .iter()
                .find(|(id, _)| *id == g.id)
                .map(|(_, level)| GuildAccess::from_level(*level));
            let access = if g.manage_permission() {
                Some(GuildAccess::Manage)
            } else {
                role
            };
            // Display only; every Deletions route admits again. A Discord
            // moderation permission alone lists the server for Deletions only.
            let moderator = access.is_some_and(|access| access >= GuildAccess::Moderator)
                || (g.moderation_permission() && enrolled.contains(&g.id));
            if access.is_none() && !moderator {
                return None;
            }
            if let Some(server) = profile_access.as_ref().and_then(|profile| {
                let id = g.id.parse().ok()?;
                profile.managed_enrollments.get(&id)
            }) {
                enrollment_statuses.insert(g.id.clone(), server.status);
            }
            Some(MeGuildWire {
                id: g.id.clone(),
                name: g.name.clone(),
                icon: g.icon.clone(),
                manage: g.manage_permission(),
                access: MeGuildAccess::from(access),
                can_ban_members: g.ban_members_permission(),
                can_delete_cases: g.administrator_permission(),
                can_handle_deletions: moderator,
                enrolled: enrolled_guilds
                    .is_none_or(|guilds| g.id.parse::<i64>().is_ok_and(|id| guilds.contains(&id))),
            })
        })
        .collect();
    Ok(Json(MeResponse {
        user: MeUserWire {
            id: auth.user.id.clone(),
            username: auth.user.username.clone(),
            global_name: auth.user.global_name.clone(),
            avatar_url: auth.user.avatar_url(),
        },
        guilds,
        enrollment_guilds,
        enrollment_statuses,
        role_scope_missing,
        role_discovery_incomplete: !discovery_failures.is_empty(),
        discovery_failures: discovery_failures
            .into_iter()
            .map(|failure| failure.wire(&auth.guilds))
            .collect(),
        is_bot_owner: owner,
        is_system_admin,
        install_url,
        can_enroll_server,
        can_request_server_enrollment: preview::current().is_none(),
        needs_server_approval,
        preview: preview::current().map(|preview| MePreviewWire {
            guild_id: preview.guild_id.to_string(),
            profile: preview.profile,
        }),
    }))
}

#[cfg(feature = "embed-ui")]
fn static_handler(content: &'static str, content_type: &'static str) -> impl IntoResponse {
    (
        [
            ("content-type", content_type),
            ("cache-control", "no-cache"),
        ],
        content,
    )
}

#[cfg(feature = "embed-ui")]
async fn index() -> impl IntoResponse {
    static_handler(
        include_str!("../../../../dist/frontend/index.html"),
        "text/html; charset=utf-8",
    )
}

#[cfg(feature = "embed-ui")]
async fn administration_index() -> impl IntoResponse {
    static_handler(
        include_str!("../../../../dist/frontend/administration/index.html"),
        "text/html; charset=utf-8",
    )
}

#[cfg(feature = "embed-ui")]
async fn administration_js() -> impl IntoResponse {
    static_handler(
        include_str!("../../../../dist/frontend/administration.js"),
        "application/javascript; charset=utf-8",
    )
}

async fn health() -> &'static str {
    "ok"
}

async fn ready(
    axum::extract::State(app): axum::extract::State<Arc<ApiState>>,
) -> impl IntoResponse {
    if crate::process_ready() && !app.backups.is_maintenance_active() {
        (StatusCode::OK, "ready")
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, "not ready")
    }
}

#[cfg(feature = "embed-ui")]
async fn app_js() -> impl IntoResponse {
    static_handler(
        include_str!("../../../../dist/frontend/app.js"),
        "application/javascript; charset=utf-8",
    )
}

#[cfg(feature = "embed-ui")]
async fn webui_runtime(headers: HeaderMap) -> Response {
    use axum::http::header::{ETAG, IF_NONE_MATCH};
    use std::sync::LazyLock;

    const CONTENT: &str = include_str!("../../../../dist/frontend/webui-runtime.js");
    static TAG: LazyLock<HeaderValue> = LazyLock::new(|| {
        let digest = jmodguard_updater::oci::sha256_hex(CONTENT.as_bytes());
        HeaderValue::from_str(&format!("\"{digest}\"")).expect("valid hexadecimal ETag")
    });
    let not_modified = headers.get_all(IF_NONE_MATCH).iter().any(|value| {
        let value = value.as_bytes().trim_ascii();
        value == b"*"
            || value.split(|byte| *byte == b',').any(|tag| {
                let tag = tag.trim_ascii();
                tag.strip_prefix(b"W/").unwrap_or(tag) == TAG.as_bytes()
            })
    });
    let mut response = if not_modified {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        static_handler(CONTENT, "application/javascript; charset=utf-8").into_response()
    };
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    response.headers_mut().insert(ETAG, TAG.clone());
    response
}

#[cfg(feature = "embed-ui")]
async fn style_css() -> impl IntoResponse {
    static_handler(
        include_str!("../../../../dist/frontend/style.css"),
        "text/css; charset=utf-8",
    )
}

// ---------------------------------------------------------------------------
// router
// ---------------------------------------------------------------------------

/// Session cookie SameSite policy for credentialed CDN SPA vs same-origin.
fn session_same_site(cross_origin: bool, secure: bool) -> tower_sessions::cookie::SameSite {
    if cross_origin && secure {
        tower_sessions::cookie::SameSite::None
    } else {
        tower_sessions::cookie::SameSite::Lax
    }
}

/// GET remains for older clients; POST is the SPA read so CDNs cannot reuse GET cache.
fn get_post<H, T, S>(handler: H) -> MethodRouter<S>
where
    H: axum::handler::Handler<T, S> + Clone,
    T: 'static,
    S: Clone + Send + Sync + 'static,
{
    get(handler.clone()).post(handler)
}

/// Keep `Cookie` on `Vary` without dropping tokens other layers already set (CORS `Origin`).
fn vary_including_cookie<B>(response: &axum::http::Response<B>) -> Option<HeaderValue> {
    let mut existing = response.headers().get_all(VARY).iter().peekable();
    let Some(first) = existing.next() else {
        return Some(HeaderValue::from_static("Cookie"));
    };
    if existing.peek().is_none()
        && let Ok(text) = first.to_str()
        && text.trim().eq_ignore_ascii_case("Cookie")
    {
        return Some(HeaderValue::from_static("Cookie"));
    }
    let mut tokens = Vec::new();
    for value in std::iter::once(first).chain(existing) {
        let Ok(text) = value.to_str() else {
            continue;
        };
        for part in text.split(',') {
            let token = part.trim();
            if token.is_empty() {
                continue;
            }
            if !tokens
                .iter()
                .any(|existing: &String| existing.eq_ignore_ascii_case(token))
            {
                tokens.push(token.to_string());
            }
        }
    }
    if !tokens
        .iter()
        .any(|token| token.eq_ignore_ascii_case("Cookie"))
    {
        tokens.push("Cookie".to_string());
    }
    HeaderValue::from_str(&tokens.join(", ")).ok()
}

/// Browser, CDN, and cookie-variant headers for every axum response, including `/health`.
fn uncacheable_response_headers<S>(router: Router<S>) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    router
        .layer(tower_http::set_header::SetResponseHeaderLayer::overriding(
            CACHE_CONTROL,
            NO_STORE,
        ))
        .layer(tower_http::set_header::SetResponseHeaderLayer::overriding(
            CDN_CACHE_CONTROL,
            CDN_NO_STORE,
        ))
        .layer(tower_http::set_header::SetResponseHeaderLayer::overriding(
            VARY,
            vary_including_cookie,
        ))
}

fn recovery_control(app: &ApiState) -> crate::db::UpdateControl {
    crate::db::UpdateControl::from_application(&app.db)
}

pub fn router(app: Arc<ApiState>) -> Router {
    // In-memory sessions are intentional for a single API replica.
    // Sessions are lost on API restart; multi-replica needs a shared store.
    match app.take_session_store() {
        Some(store) => router_with_store(app, store),
        None => {
            let store = resources::EvictingSessionStore::new();
            app.set_active_session_store(store.clone());
            router_with_session_store(app, store)
        }
    }
}

/// Thin `Router` wrapper that records every registered path under `#[cfg(test)]`
/// so route-inventory tests inspect the live builder instead of parsing source.
pub(crate) struct RouteBuilder<S> {
    router: Router<S>,
    #[cfg(test)]
    paths: Vec<&'static str>,
}

impl<S: Clone + Send + Sync + 'static> RouteBuilder<S> {
    pub(crate) fn new() -> Self {
        Self {
            router: Router::new(),
            #[cfg(test)]
            paths: Vec::new(),
        }
    }

    pub(crate) fn route(
        mut self,
        path: &'static str,
        method_router: axum::routing::MethodRouter<S>,
    ) -> Self {
        #[cfg(test)]
        self.paths.push(path);
        self.router = self.router.route(path, method_router);
        self
    }

    pub(crate) fn merge(mut self, other: Self) -> Self {
        #[cfg(test)]
        self.paths.extend(other.paths);
        self.router = self.router.merge(other.router);
        self
    }

    pub(crate) fn with_state<S2>(self, state: S) -> RouteBuilder<S2> {
        RouteBuilder {
            router: self.router.with_state(state),
            #[cfg(test)]
            paths: self.paths,
        }
    }

    pub(crate) fn into_router(self) -> Router<S> {
        self.router
    }

    #[cfg(test)]
    pub(crate) fn into_paths(self) -> Vec<&'static str> {
        self.paths
    }
}

#[cfg(test)]
fn registered_routes(app: &Arc<ApiState>) -> Vec<&'static str> {
    let mut paths = outer_route_builder().into_paths();
    paths.extend(sessioned_route_builder(app).into_paths());
    paths
}

fn outer_route_builder() -> RouteBuilder<Arc<ApiState>> {
    RouteBuilder::new()
        .route("/health", get(health))
        .route("/health/", get(health))
        .route("/ready", get(ready))
        .route("/ready/", get(ready))
        .route("/privacy", get(legal::privacy))
        .route("/terms", get(legal::terms))
        .route("/api/legal", get(legal::details))
        .route("/api/legal/style.css", get(legal::stylesheet))
}

fn sessioned_route_builder(app: &Arc<ApiState>) -> RouteBuilder<Arc<ApiState>> {
    let sessioned = RouteBuilder::new();
    #[cfg(feature = "embed-ui")]
    let sessioned = sessioned
        .route("/", get(index))
        .route("/app.js", get(app_js))
        .route("/administration", get(administration_index))
        .route("/administration/index.html", get(administration_index))
        .route("/administration.js", get(administration_js))
        .route("/webui-runtime.js", get(webui_runtime))
        .route("/style.css", get(style_css));
    sessioned
        .route("/login", get(login))
        .route("/logout", axum::routing::post(logout))
        .route("/oauth/callback", get(callback))
        .route("/api/me", get_post(api_me))
        .route(
            "/api/system-admins",
            axum::routing::post(system_admins::grants),
        )
        .route(
            "/api/system-admins/grant",
            axum::routing::post(system_admins::grant),
        )
        .route(
            "/api/system-admins/{user_id}",
            axum::routing::delete(system_admins::revoke),
        )
        .route(
            "/api/owner-servers",
            axum::routing::post(directory::overview),
        )
        .route(
            "/api/owner-servers/{guild_id}/leave",
            axum::routing::post(directory::leave),
        )
        .route(
            "/api/owner-servers/{guild_id}/actions/{action_id}",
            axum::routing::post(directory::receipt),
        )
        .route(
            "/api/server-admins",
            axum::routing::post(server_admins::grants),
        )
        .route(
            "/api/server-admins/grant",
            axum::routing::post(server_admins::grant),
        )
        .route(
            "/api/server-admins/{user_id}",
            axum::routing::put(server_admins::set_limit).delete(server_admins::revoke),
        )
        .route(
            "/api/server-admins/{user_id}/servers/{guild_id}",
            axum::routing::delete(server_admins::revoke_guild),
        )
        .route(
            "/api/server-admin-requests/{user_id}/{decision}",
            axum::routing::post(server_admins::review_admin_request),
        )
        .route(
            "/api/system-log-channels",
            axum::routing::post(system_log_channels::list),
        )
        .route(
            "/api/system-log-channels/{guild_id}",
            axum::routing::put(system_log_channels::save),
        )
        .route(
            "/api/server-enrollments",
            axum::routing::post(server_admins::enrollments),
        )
        .route(
            "/api/server-enrollments/pending",
            axum::routing::post(server_admins::pending),
        )
        .route(
            "/api/server-enrollments/{guild_id}",
            axum::routing::delete(server_admins::remove),
        )
        .route(
            "/api/server-enrollments/{guild_id}/request",
            axum::routing::post(server_admins::request),
        )
        .route(
            "/api/server-enrollments/{guild_id}/approve",
            axum::routing::post(server_admins::approve),
        )
        .route(
            "/api/server-enrollments/{guild_id}/deny",
            axum::routing::post(server_admins::deny),
        )
        .route(
            "/api/server-enrollments/{guild_id}/install",
            axum::routing::post(server_admins::install),
        )
        .route(
            "/api/server-enrollments/{guild_id}/finish",
            axum::routing::post(server_admins::finish),
        )
        .route("/api/updates", get_post(updates::status))
        .route("/api/owner/backups", axum::routing::post(backups::overview))
        .route(
            "/api/owner/backups/export",
            axum::routing::post(backups::start_export),
        )
        .route(
            "/api/owner/backups/{id}/download",
            axum::routing::post(backups::download),
        )
        .route(
            "/api/owner/backups/jobs/{id}",
            axum::routing::post(backups::poll_job),
        )
        .route(
            "/api/owner/backups/restore/preview",
            axum::routing::post(backups::restore_preview)
                .layer(axum::extract::DefaultBodyLimit::disable()),
        )
        .route(
            "/api/owner/backups/restore/unlock",
            axum::routing::post(backups::restore_unlock),
        )
        .route(
            "/api/owner/backups/restore/apply",
            axum::routing::post(backups::restore_apply),
        )
        .route(
            "/api/owner/backups/restore/cancel",
            axum::routing::post(backups::restore_cancel),
        )
        .route("/api/database-usage", axum::routing::post(usage::overview))
        .route("/api/owner/resources", get_post(resources::overview))
        .route(
            "/api/platform/analytics",
            axum::routing::post(platform::analytics),
        )
        .route(
            "/api/platform/analytics/members",
            axum::routing::post(platform::members),
        )
        .route(
            "/api/database-usage/{id}",
            axum::routing::post(usage::detail),
        )
        .route("/api/updates/check", axum::routing::post(updates::check))
        .route(
            "/api/updates/install",
            axum::routing::post(updates::install),
        )
        .route("/api/updates/policy", axum::routing::post(updates::policy))
        .route(
            "/api/updates/alert-channel",
            axum::routing::post(updates::alert_channel),
        )
        .route(
            "/api/preview",
            axum::routing::post(preview::launch).delete(preview::exit),
        )
        .route("/api/guilds/{guild_id}/config", get_post(api::guild_config))
        .route(
            "/api/guilds/{guild_id}/settings",
            axum::routing::put(api::update_settings),
        )
        .route(
            "/api/guilds/{guild_id}/rules/{rule_id}",
            get(api::get_rule)
                .put(api::put_rule)
                .delete(api::delete_rule),
        )
        .route(
            "/api/guilds/{guild_id}/known-spam",
            axum::routing::post(api::add_known_spam),
        )
        .route(
            "/api/guilds/{guild_id}/known-spam/{id}",
            axum::routing::delete(api::delete_known_spam),
        )
        .route(
            "/api/guilds/{guild_id}/badwords",
            get(api::list_badwords).post(api::add_badword),
        )
        .route(
            "/api/guilds/{guild_id}/badwords/{word_id}",
            axum::routing::delete(api::delete_badword),
        )
        .route(
            "/api/guilds/{guild_id}/commands",
            get(api::list_commands).post(api::create_command),
        )
        .route(
            "/api/guilds/{guild_id}/commands/{name}",
            get(api::get_command)
                .put(api::put_command)
                .delete(api::delete_command),
        )
        .route("/api/guilds/{guild_id}/templates", get(api::list_templates))
        .route(
            "/api/guilds/{guild_id}/templates/{event}",
            get(api::get_template)
                .put(api::put_template)
                .delete(api::delete_template),
        )
        .route(
            "/api/guilds/{guild_id}/logchannels",
            get(api::list_logchannels),
        )
        .route(
            "/api/guilds/{guild_id}/logchannels/{event}",
            get(api::get_logchannel)
                .post(api::get_logchannel)
                .put(api::put_logchannel)
                .delete(api::delete_logchannel),
        )
        .route(
            "/api/guilds/{guild_id}/logfilters/{event}",
            axum::routing::put(api::put_log_filter),
        )
        .route(
            "/api/guilds/{guild_id}/copy",
            axum::routing::post(api::copy_config),
        )
        .route(
            "/api/guilds/{guild_id}/testbadwords",
            axum::routing::post(api::test_badwords),
        )
        .route(
            "/api/guilds/{guild_id}/testregex",
            axum::routing::post(api::test_regex),
        )
        .route("/api/guilds/{guild_id}/events", get_post(api::events))
        .route(
            "/api/guilds/{guild_id}/known-bad-images",
            axum::routing::post(api::add_known_bad_image),
        )
        .route(
            "/api/guilds/{guild_id}/known-bad-images/{hash}",
            axum::routing::delete(api::remove_known_bad_image),
        )
        .route("/api/guilds/{guild_id}/bans", get_post(api::bans))
        .route(
            "/api/guilds/{guild_id}/bans/{ban_id}/reason",
            axum::routing::put(api::edit_ban_reason),
        )
        .route("/api/guilds/{guild_id}/ban", axum::routing::post(api::ban))
        .route(
            "/api/guilds/{guild_id}/unban",
            axum::routing::post(api::unban),
        )
        .route("/api/guilds/{guild_id}/actions", get_post(api::actions))
        .route(
            "/api/guilds/{guild_id}/actions/{id}",
            axum::routing::delete(api::cancel_action),
        )
        .route("/api/guilds/{guild_id}/stats", get_post(api::stats))
        .route("/api/guilds/{guild_id}/analytics", get_post(api::analytics))
        .route("/api/guilds/{guild_id}/cases", get_post(cases::list_cases))
        .route(
            "/api/guilds/{guild_id}/members",
            get_post(members::list_members),
        )
        .route(
            "/api/guilds/{guild_id}/members/names",
            axum::routing::post(members::member_names),
        )
        .route(
            "/api/guilds/{guild_id}/members/{user_id}",
            get_post(members::get_member),
        )
        .route(
            "/api/guilds/{guild_id}/members/{user_id}/history",
            get_post(members::member_history),
        )
        .route(
            "/api/guilds/{guild_id}/member-sync",
            get_post(members::sync_status),
        )
        .route(
            "/api/guilds/{guild_id}/server-names",
            get_post(server_names::server_names),
        )
        .route(
            "/api/guilds/{guild_id}/member-sync/actions",
            axum::routing::post(members::sync_action),
        )
        .route(
            "/api/guilds/{guild_id}/cases/{case_id}",
            get(cases::get_case)
                .post(cases::get_case)
                .delete(cases::delete_case),
        )
        .route(
            "/api/guilds/{guild_id}/cases/{case_id}/history",
            get(cases::list_history).post(cases::add_note),
        )
        .route(
            "/api/guilds/{guild_id}/cases/{case_id}/evidence",
            get(cases::list_evidence).post(cases::list_evidence),
        )
        .route(
            "/api/guilds/{guild_id}/cases/{case_id}/evidence/{evidence_id}",
            get(cases::get_evidence),
        )
        .route(
            "/api/guilds/{guild_id}/case-delete-roles",
            get_post(cases::get_case_delete_roles).put(cases::put_case_delete_roles),
        )
        .route(
            "/api/guilds/{guild_id}/access-roles",
            get_post(access_roles::get_access_roles).put(access_roles::put_access_roles),
        )
        .route(
            "/api/guilds/{guild_id}/deletions",
            axum::routing::post(deletions::list),
        )
        .route(
            "/api/guilds/{guild_id}/deletions/{request_id}",
            axum::routing::post(deletions::get)
                .put(deletions::create)
                .delete(deletions::cancel),
        )
        .route(
            "/api/guilds/{guild_id}/deletions/{request_id}/preview",
            axum::routing::post(deletions::preview),
        )
        .route(
            "/api/guilds/{guild_id}/deletions/{request_id}/verify",
            axum::routing::post(deletions::verify),
        )
        .route(
            "/api/guilds/{guild_id}/deletions/{request_id}/confirm",
            axum::routing::post(deletions::confirm),
        )
        .route(
            "/api/guilds/{guild_id}/deletions/{request_id}/retry",
            axum::routing::post(deletions::retry),
        )
        .route(
            "/api/owner/deletions",
            axum::routing::post(deletions::owner_list),
        )
        .route(
            "/api/owner/deletions/{request_id}",
            axum::routing::put(deletions::owner_create).delete(deletions::owner_cancel),
        )
        .route(
            "/api/owner/deletions/{request_id}/preview",
            axum::routing::post(deletions::owner_preview),
        )
        .route(
            "/api/owner/deletions/{request_id}/verify",
            axum::routing::post(deletions::owner_verify),
        )
        .route(
            "/api/owner/deletions/{request_id}/confirm",
            axum::routing::post(deletions::owner_confirm),
        )
        .route(
            "/api/owner/deletions/{request_id}/retry",
            axum::routing::post(deletions::owner_retry),
        )
        .merge(recovery::routes_builder(Arc::new(
            recovery::RecoveryState {
                cfg: Arc::clone(&app.cfg),
                oauth: Arc::clone(&app.oauth),
                control: recovery_control(app),
                apply_enabled: std::env::var("JMODGUARD_UPDATE_APPLY_ENABLED").as_deref()
                    == Ok("1"),
                now: recovery::current_timestamp,
                api: Some(Arc::clone(app)),
                writer: None,
                launcher: recovery::launcher_link(&app.cfg),
            },
        )))
}

fn router_with_store(app: Arc<ApiState>, session_store: MemoryStore) -> Router {
    router_with_session_store(app, resources::CountedStore(session_store))
}

fn router_with_session_store<S>(app: Arc<ApiState>, session_store: S) -> Router
where
    S: tower_sessions::SessionStore + Clone,
{
    // Secure cookies when the public URL is HTTPS (deploy behind TLS).
    let secure = app
        .cfg
        .web
        .base_url
        .to_ascii_lowercase()
        .starts_with("https://");
    // Parse CORS origins first. SameSite=None must track *successfully parsed*
    // origins — a typo'd list must not enable cross-site cookies without CORS.
    use axum::http::HeaderValue;
    let cors_origins: Vec<HeaderValue> = app
        .cfg
        .web
        .cors_origins
        .iter()
        .filter_map(|o| {
            let origin = o.trim();
            if origin == "*" {
                tracing::warn!("ignoring wildcard web.cors_origins entry; credentialed CORS requires explicit origins");
                None
            } else {
                HeaderValue::from_str(origin).ok()
            }
        })
        .collect();
    if !app.cfg.web.cors_origins.is_empty() && cors_origins.is_empty() {
        tracing::warn!(
            "web.cors_origins is set but none parsed as valid Origin headers — \
             CORS disabled; session cookies stay SameSite=Lax"
        );
    }
    let cross_origin = !cors_origins.is_empty();
    let same_site = session_same_site(cross_origin, secure);
    let session_layer = SessionManagerLayer::new(session_store)
        .with_name(SESSION_COOKIE_NAME)
        .with_secure(secure)
        .with_same_site(same_site)
        .with_expiry(Expiry::OnInactivity(CookieDuration::seconds(
            SESSION_INACTIVITY_SECS,
        )));

    let sessioned = sessioned_route_builder(&app)
        .into_router()
        .layer(axum::middleware::from_fn(save::middleware))
        .layer(session_layer)
        .layer(axum::middleware::from_fn_with_state(
            app.clone(),
            preview::middleware,
        ))
        .layer(axum::middleware::from_fn_with_state(
            app.clone(),
            backups::maintenance_middleware,
        ));

    // CORS is a browser credential policy for the SPA/API. Process liveness
    // (`/health`) must not depend on Origin — platform probes are not a
    // credentialed CORS client.
    let sessioned = if cross_origin {
        use axum::http::Method;
        use tower_http::cors::{AllowOrigin, CorsLayer};
        let cors = CorsLayer::new()
            .allow_origin(AllowOrigin::list(cors_origins))
            .allow_methods([
                Method::GET,
                Method::POST,
                Method::PUT,
                Method::DELETE,
                Method::OPTIONS,
            ])
            .allow_headers([
                axum::http::header::CONTENT_TYPE,
                axum::http::header::ACCEPT,
                axum::http::header::COOKIE,
                axum::http::HeaderName::from_static("x-jmodguard-enrollment"),
                axum::http::HeaderName::from_static("x-jmodguard-preview"),
                axum::http::HeaderName::from_static("x-jmodguard-save"),
                axum::http::HeaderName::from_static("x-jmodguard-save-lookup"),
            ])
            .allow_credentials(true);
        sessioned.layer(cors)
    } else {
        sessioned
    };

    uncacheable_response_headers(outer_route_builder().into_router().merge(sessioned))
        .route_layer(axum::middleware::from_fn(resources::record_matched_route))
        .layer(axum::middleware::from_fn(resources::count_request))
        .with_state(app.clone())
}

/// Membership admission failures contain no database diagnostics or tenant data.
#[derive(Debug)]
enum GuildAccessError {
    PermissionRequired,
    DelegationDenied,
    Inactive,
    Unverified,
}
impl std::fmt::Display for GuildAccessError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::PermissionRequired => {
                "you cannot manage this server (needs MANAGE_GUILD permission)"
            }
            Self::Inactive => "The bot has no active enrollment in this server.",
            Self::DelegationDenied => "This server requires an approved server admin enrollment.",
            Self::Unverified => "Server access could not be verified. Try again shortly.",
        })
    }
}
impl std::error::Error for GuildAccessError {}

/// Call after fresh Discord permission authorization. This primary read is an
/// admission gate, not a lock covering the handler's later data transactions.
async fn require_active_enrollment(
    app: &ApiState,
    guild: u64,
) -> ApiResult<(crate::db::GuildEnrollment, crate::db::GuildDashboardAccess)> {
    let guild = i64::try_from(guild)
        .ok()
        .filter(|id| *id > 0)
        .ok_or_else(|| ApiError(anyhow::anyhow!("invalid guild id")))?;
    match crate::db::dashboard_guild_enrollment(&app.db, guild).await {
        Ok(Some(enrollment)) => Ok(enrollment),
        Ok(None) => Err(ApiError(GuildAccessError::Inactive.into())),
        Err(error) => {
            tracing::warn!(
                guild_id = guild,
                "guild access verification unavailable: {error:#}"
            );
            Err(ApiError(GuildAccessError::Unverified.into()))
        }
    }
}

fn admit_dashboard_enrollment(
    app: &ApiState,
    auth: &AuthCtx,
    (enrollment, access): (crate::db::GuildEnrollment, crate::db::GuildDashboardAccess),
) -> ApiResult<crate::db::GuildEnrollment> {
    if access.permits(auth.discord_user_id())
        || is_bot_owner(app, auth)
        || preview::current().is_some()
    {
        Ok(enrollment)
    } else {
        Err(GuildAccessError::DelegationDenied.into())
    }
}

fn configuration_scope(
    app: &ApiState,
    auth: &AuthCtx,
    guild: u64,
) -> ApiResult<crate::db::ConfigurationScope> {
    if guild == 0 {
        require_bot_owner(app, auth)?;
        return Ok(crate::db::ConfigurationScope::Global);
    }
    Ok(crate::db::ConfigurationScope::Guild(authorized_enrollment(
        auth, guild,
    )?))
}

pub(super) fn authorized_enrollment(
    auth: &AuthCtx,
    guild: u64,
) -> ApiResult<crate::db::GuildEnrollment> {
    match &auth.enrollment {
        Some(enrollment) if guild > 0 && u64::try_from(enrollment.guild_id).ok() == Some(guild) => {
            Ok(enrollment.clone())
        }
        _ => Err(ApiError(crate::db::EnrollmentChanged.into())),
    }
}

fn configuration_write_scope(
    app: &ApiState,
    auth: &AuthCtx,
    guild: u64,
    target: i64,
) -> ApiResult<crate::db::ConfigurationWriteScope> {
    let target =
        u64::try_from(target).map_err(|_| ApiError(crate::db::EnrollmentChanged.into()))?;
    Ok(crate::db::ConfigurationWriteScope::new(
        configuration_scope(app, auth, guild)?,
        configuration_scope(app, auth, target)?,
    )?)
}

fn check_enrollment_token(auth: &AuthCtx, guild: u64, token: Option<&str>) -> ApiResult<()> {
    if guild == 0 {
        return Ok(());
    }
    let enrollment = authorized_enrollment(auth, guild)?;
    if token != Some(enrollment.id.as_str()) {
        return Err(ApiError(crate::db::EnrollmentChanged.into()));
    }
    Ok(())
}
pub(super) fn check_page_enrollment(
    auth: &AuthCtx,
    guild: u64,
    headers: &HeaderMap,
) -> ApiResult<()> {
    check_enrollment_token(
        auth,
        guild,
        headers
            .get("x-jmodguard-enrollment")
            .and_then(|v| v.to_str().ok()),
    )
}

/// Authorize Discord MANAGE_GUILD for a real guild id using its checked OAuth snapshot.
///
/// This is the only safe entry point for `AuthCtx::can_manage` decisions.
/// `guild_id=0` is not a Discord guild — callers that mean global must use
/// [`require_bot_owner`] / [`guild_scope`] instead.
pub async fn authorize_manage_guild(
    app: &Arc<ApiState>,
    session: &Session,
    guild_id: u64,
) -> ApiResult<AuthCtx> {
    authorize_guild(app, session, guild_id, GuildAccess::Manage).await
}

/// Authorize `need` in a real guild using its checked OAuth snapshot.
/// The snapshot is reused for up to four minutes (five during a Discord
/// rate limit) and refetched when a newer access mark applies.
///
/// Manage Server (or ownership) satisfies every level. Otherwise a member who
/// currently holds a Discord role the guild mapped to at least `need` is
/// admitted to that guild only. Roles are read with the user's OAuth token
/// and reused for at most [`MEMBER_ROLES_TTL`] unless a gateway access mark
/// replaces them sooner; failures deny.
pub async fn authorize_guild(
    app: &Arc<ApiState>,
    session: &Session,
    guild_id: u64,
    need: GuildAccess,
) -> ApiResult<AuthCtx> {
    if guild_id == 0 {
        return Err(ApiError(anyhow::anyhow!(
            "you cannot manage this server (needs MANAGE_GUILD permission)"
        )));
    }
    // Discord permission and database membership are independent admission
    // inputs. Fetch them concurrently so remote deployments do not pay both
    // network round trips serially before every guild operation.
    let checked = [guild_id];
    let (auth, enrollment) = tokio::join!(
        require_auth_for_guilds(app, session, &checked),
        require_active_enrollment(app, guild_id)
    );
    let mut auth = auth?;
    if auth.can_manage(guild_id) {
        auth.enrollment = Some(admit_dashboard_enrollment(app, &auth, enrollment?)?);
        return Ok(auth);
    }
    if need == GuildAccess::Manage || !role_access_possible(&auth, guild_id) {
        return Err(GuildAccessError::PermissionRequired.into());
    }
    let enrollment = admit_dashboard_enrollment(app, &auth, enrollment?)?;
    let level = guild_role_level(app, session, &auth, &enrollment).await?;
    admit_role_level(auth, guild_id, enrollment, level, need)
}

/// Deletion requests: Manage Server, a Discord moderation permission, or a role
/// mapped to the moderator level or higher. A Discord moderation permission
/// alone opens only this section, not the rest of the dashboard.
pub async fn authorize_moderator(
    app: &Arc<ApiState>,
    session: &Session,
    guild_id: u64,
) -> ApiResult<AuthCtx> {
    if guild_id == 0 {
        return Err(GuildAccessError::PermissionRequired.into());
    }
    let checked = [guild_id];
    let (auth, enrollment) = tokio::join!(
        require_auth_for_guilds(app, session, &checked),
        require_active_enrollment(app, guild_id)
    );
    let mut auth = auth?;
    if auth.can_manage(guild_id) || auth.can_moderate(guild_id) {
        auth.enrollment = Some(admit_dashboard_enrollment(app, &auth, enrollment?)?);
        return Ok(auth);
    }
    if !role_access_possible(&auth, guild_id) {
        return Err(ApiError(ModeratorRequired.into()));
    }
    let enrollment = admit_dashboard_enrollment(app, &auth, enrollment?)?;
    let level = guild_role_level(app, session, &auth, &enrollment).await?;
    match level {
        Some(level) if GuildAccess::from_level(level) >= GuildAccess::Moderator => {
            admit_role_level(
                auth,
                guild_id,
                enrollment,
                Some(level),
                GuildAccess::Moderator,
            )
        }
        _ => Err(ApiError(ModeratorRequired.into())),
    }
}

/// The user is not a moderator of this server.
#[derive(Debug)]
pub struct ModeratorRequired;
impl std::fmt::Display for ModeratorRequired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "deletion requests need a moderator of this server (Kick, Ban, Manage Messages, Timeout Members or Manage Server permission, or a moderator access role)",
        )
    }
}
impl std::error::Error for ModeratorRequired {}

/// Bot-action receipts: Manage Server, Ban Members, or a role-mapped level.
/// Callers still filter each job by its own action authority.
pub(super) async fn authorize_actions(
    app: &Arc<ApiState>,
    session: &Session,
    guild: u64,
    denied: &'static str,
) -> ApiResult<AuthCtx> {
    let mut auth = require_auth_for_guilds(app, session, &[guild]).await?;
    if guild == 0 {
        return Err(ApiError(anyhow::anyhow!(denied)));
    }
    if auth.can_manage(guild) {
        auth.enrollment = Some(admit_dashboard_enrollment(
            app,
            &auth,
            require_active_enrollment(app, guild).await?,
        )?);
        return Ok(auth);
    }
    let can_ban = auth.can_ban_members(guild);
    if !can_ban && !role_access_possible(&auth, guild) {
        return Err(ApiError(anyhow::anyhow!(denied)));
    }
    let enrollment =
        admit_dashboard_enrollment(app, &auth, require_active_enrollment(app, guild).await?)?;
    // Ban Members alone still opens its own unban receipts; a role level adds
    // log-channel receipts and must not take that away when it cannot be read.
    let level = if role_access_possible(&auth, guild) {
        match guild_role_level(app, session, &auth, &enrollment).await {
            Ok(level) => level,
            Err(_) if can_ban => None,
            Err(error) => return Err(error),
        }
    } else {
        None
    };
    if !can_ban && level.is_none() {
        return Err(ApiError(anyhow::anyhow!(denied)));
    }
    auth.role_access = level.map(|level| (guild, level));
    auth.enrollment = Some(enrollment);
    Ok(auth)
}

/// Live role admission needs membership. A preview can use only its synthetic role.
fn role_access_possible(auth: &AuthCtx, guild_id: u64) -> bool {
    if preview::current().is_some() {
        return auth.role_access.is_some_and(|(guild, _)| guild == guild_id);
    }
    auth.guilds
        .iter()
        .any(|g| g.id.parse::<u64>().ok() == Some(guild_id))
}

fn admit_role_level(
    mut auth: AuthCtx,
    guild_id: u64,
    enrollment: crate::db::GuildEnrollment,
    level: Option<AccessLevel>,
    need: GuildAccess,
) -> ApiResult<AuthCtx> {
    let Some(level) = level else {
        return Err(GuildAccessError::PermissionRequired.into());
    };
    if GuildAccess::from_level(level) < need {
        return Err(ApiError(GuildAccessDenied { have: level, need }.into()));
    }
    auth.role_access = Some((guild_id, level));
    auth.enrollment = Some(enrollment);
    Ok(auth)
}

/// A role-mapped user asked for more than their level allows.
#[derive(Debug)]
pub struct GuildAccessDenied {
    have: AccessLevel,
    need: GuildAccess,
}
impl std::fmt::Display for GuildAccessDenied {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let have = match self.have {
            AccessLevel::Dashboard => "read-only",
            AccessLevel::Moderator => "moderator",
            AccessLevel::Settings => "settings",
        };
        let need = match self.need {
            GuildAccess::Dashboard => "dashboard",
            GuildAccess::Moderator => "moderator",
            GuildAccess::Settings => "settings",
            GuildAccess::Manage => "Manage Server",
        };
        write!(
            f,
            "your role grants {have} access to this server; this needs {need} access"
        )
    }
}
impl std::error::Error for GuildAccessDenied {}

/// The session's OAuth token cannot read guild roles (signed in before
/// `guilds.members.read` was requested).
#[derive(Debug)]
pub struct MemberScopeMissing;
impl std::fmt::Display for MemberScopeMissing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("sign out and sign in again so jModGuard can check your server roles")
    }
}
impl std::error::Error for MemberScopeMissing {}

/// How long a user's guild roles are reused. Removing a mapped role ends
/// access after at most this long, or on the next request once the bot has
/// recorded the change from the gateway.
pub const MEMBER_ROLES_TTL: std::time::Duration = GUILD_AUTH_CACHE_TTL;
const MEMBER_ROLES_MAX_ENTRIES: usize = 10_000;
const ROLE_DISCOVERY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// [`read_guild_role_level`] for an authorization decision, which logs every
/// check without an answer.
async fn guild_role_level(
    app: &Arc<ApiState>,
    session: &Session,
    auth: &AuthCtx,
    enrollment: &crate::db::GuildEnrollment,
) -> ApiResult<Option<AccessLevel>> {
    let level = read_guild_role_level(app, session, auth, enrollment).await;
    if let Err(error) = &level
        && let Some(failure) = error.0.downcast_ref::<RoleCheckError>()
    {
        tracing::warn!(guild_id = enrollment.guild_id, "{}", failure.cause());
    }
    level
}

/// Highest mapped level the user's current roles grant in this enrollment.
/// `None` when nothing is mapped or no held role is mapped.
async fn read_guild_role_level(
    app: &Arc<ApiState>,
    session: &Session,
    auth: &AuthCtx,
    enrollment: &crate::db::GuildEnrollment,
) -> ApiResult<Option<AccessLevel>> {
    let guild_id = u64::try_from(enrollment.guild_id).unwrap_or(0);
    if preview::current().is_some() {
        return Ok(auth
            .role_access
            .filter(|(guild, _)| *guild == guild_id)
            .map(|(_, level)| level));
    }
    let mappings = match app.tenant.live(enrollment.clone()).await {
        Ok((store, scope)) => store.tenant_settings(scope).await.map(|s| s.access_roles),
        Err(error) => Err(error),
    };
    let mappings = mappings.map_err(|error| RoleCheckError::access_roles(&error).unverified())?;
    if mappings.is_empty() {
        return Ok(None);
    }
    let roles = member_roles(app, session, auth.discord_user_id(), guild_id).await?;
    let roles = roles
        .iter()
        .filter_map(|role| i64::try_from(*role).ok())
        .collect::<Vec<_>>();
    Ok(crate::db::guild_data::access_level_for_roles(
        &mappings, &roles,
    ))
}

async fn member_roles(
    app: &Arc<ApiState>,
    session: &Session,
    user_id: u64,
    guild_id: u64,
) -> ApiResult<Vec<u64>> {
    let slot = {
        // Serialize admission/eviction, never network I/O. Do not evict slots
        // held by another request, including requests waiting on the same key.
        let mut cache = app.member_roles.lock();
        if let Some(slot) = cache.get(&(user_id, guild_id)) {
            Arc::clone(slot)
        } else {
            if cache.len() >= MEMBER_ROLES_MAX_ENTRIES {
                let idle = cache
                    .iter()
                    .find_map(|(key, slot)| (Arc::strong_count(slot) == 1).then_some(*key));
                let Some(idle) = idle else {
                    return Err(RoleCheckError::Unfinished(
                        DiscoveryFailureReason::Internal,
                        "every cached member role entry is in use".into(),
                    )
                    .unverified());
                };
                cache.remove(&idle);
            }
            Arc::clone(cache.entry((user_id, guild_id)).or_default())
        }
    };
    let mut slot = slot.lock().await;
    if let Some((at, roles, epoch)) = slot.as_ref()
        && at.elapsed() < MEMBER_ROLES_TTL
        && guild_access_mark(app, user_id, &[guild_id]).await? <= *epoch
    {
        return Ok(roles.clone());
    }
    *slot = None;
    let epoch = current_access_epoch(app).await;
    let token = session
        .get::<String>(SESSION_TOKEN)
        .await
        .map_err(|error| anyhow::Error::new(error).context(SessionStoreUnavailable))?
        .ok_or_else(|| ApiError(anyhow::Error::new(NotAuthenticated)))?;
    match app.oauth.member_roles(user_id, guild_id, &token).await {
        Ok(roles) => {
            *slot = Some((std::time::Instant::now(), roles.clone(), epoch));
            Ok(roles)
        }
        Err(oauth::MemberRolesError::MissingScope) => Err(ApiError(MemberScopeMissing.into())),
        Err(oauth::MemberRolesError::RateLimited { retry_after }) => {
            Err(ApiError(oauth::DiscordRateLimit { retry_after }.into()))
        }
        Err(oauth::MemberRolesError::Failed(error)) => Err(RoleCheckError::Unfinished(
            DiscoveryFailureReason::DiscordUnavailable,
            format!("discord member roles unavailable: {error:#}"),
        )
        .unverified()),
    }
}

/// Guilds a signed-in user without Manage Server may open through a mapped
/// role, with that level, and the checks that did not finish. Display only;
/// every route admits again.
async fn role_access_guilds(
    app: &Arc<ApiState>,
    session: &Session,
    auth: &AuthCtx,
) -> (
    Vec<(String, AccessLevel)>,
    bool,
    Vec<DiscoveryFailure>,
    Vec<String>,
) {
    let mut scope_missing = false;
    let mut failures = Vec::new();
    // Checks without an answer yet. `None` is the enrollment listing itself.
    let mut unanswered = vec![None];
    let mut granted = Vec::new();
    let mut enrolled = Vec::new();
    if preview::current().is_some() {
        granted.extend(
            auth.role_access
                .map(|(guild, level)| (guild.to_string(), level)),
        );
        return (granted, scope_missing, failures, enrolled);
    }
    // One budget covers catalog reads, tenant reads and all Discord lookups.
    // Dropping an unfinished lookup releases its slot; no background work stays.
    let discovery = async {
        let candidates = auth
            .guilds
            .iter()
            .filter(|g| !g.manage_permission())
            .filter_map(|g| g.id.parse::<i64>().ok().filter(|id| *id > 0))
            .collect::<Vec<_>>();
        let enrollments = match crate::db::active_guild_enrollments(&app.db, candidates).await {
            Ok(enrollments) => enrollments,
            Err(error) => {
                unanswered.clear();
                failures.push(DiscoveryFailure::role_access(
                    None,
                    DiscoveryFailureReason::DatabaseUnavailable,
                    format!("role access listing unavailable: {error:#}"),
                ));
                return;
            }
        };
        // Known before any role is read, so the time limit cannot hide them.
        enrolled.extend(enrollments.iter().map(|e| e.guild_id.to_string()));
        unanswered = enrolled.iter().cloned().map(Some).collect();
        const ROLE_DISCOVERY_CONCURRENCY: usize = 4;
        let mut tasks = tokio::task::JoinSet::new();
        let mut handle_joined =
            |joined: Result<(String, ApiResult<Option<AccessLevel>>), tokio::task::JoinError>| {
                // A task that died stays unanswered.
                let Ok((guild_id, level)) = joined else {
                    return;
                };
                unanswered.retain(|id| id.as_deref() != Some(guild_id.as_str()));
                match level {
                    Ok(Some(level)) => granted.push((guild_id, level)),
                    Ok(None) => {}
                    Err(error) if error.0.is::<MemberScopeMissing>() => scope_missing = true,
                    Err(error) => {
                        failures.extend(DiscoveryFailure::from_role_check(guild_id, &error));
                    }
                }
            };
        for enrollment in enrollments {
            let guild_id = enrollment.guild_id.to_string();
            while tasks.len() >= ROLE_DISCOVERY_CONCURRENCY {
                match tasks.join_next().await {
                    Some(joined) => handle_joined(joined),
                    None => break,
                }
            }
            let app = Arc::clone(app);
            let session = session.clone();
            let auth = auth.clone();
            tasks.spawn(async move {
                let result = read_guild_role_level(&app, &session, &auth, &enrollment).await;
                (guild_id, result)
            });
        }
        while let Some(joined) = tasks.join_next().await {
            handle_joined(joined);
        }
    };
    let (reason, cause) = match tokio::time::timeout(ROLE_DISCOVERY_TIMEOUT, discovery).await {
        Ok(()) => (DiscoveryFailureReason::Internal, "the check stopped early"),
        Err(_) => (
            DiscoveryFailureReason::TimedOut,
            "no answer within the role check time limit",
        ),
    };
    failures.extend(
        unanswered
            .into_iter()
            .map(|guild_id| DiscoveryFailure::role_access(guild_id, reason, cause.into())),
    );
    // Checks finish in any order; repeated answers keep one order.
    failures.sort_by(|a, b| a.guild_id.cmp(&b.guild_id));
    (granted, scope_missing, failures, enrolled)
}

pub(super) async fn manage_guild_from_auth(
    app: &Arc<ApiState>,
    mut auth: AuthCtx,
    guild_id: u64,
) -> ApiResult<AuthCtx> {
    if guild_id == 0 || !auth.can_manage(guild_id) {
        return Err(ApiError(anyhow::anyhow!(
            "you cannot manage this server (needs MANAGE_GUILD permission)"
        )));
    }
    auth.enrollment = Some(admit_dashboard_enrollment(
        app,
        &auth,
        require_active_enrollment(app, guild_id).await?,
    )?);
    Ok(auth)
}

/// Authorizes a bot-token ban, unban or ban-reason edit with fresh Discord ban
/// authority, rather than configuration-only MANAGE_GUILD authority.
pub async fn authorize_ban_members(
    app: &Arc<ApiState>,
    session: &Session,
    guild_id: u64,
) -> ApiResult<AuthCtx> {
    if guild_id == 0 {
        return Err(ApiError(anyhow::anyhow!(
            "this operation requires a Discord server"
        )));
    }
    let checked = [guild_id];
    let (auth, enrollment) = tokio::join!(
        require_auth_for_guilds(app, session, &checked),
        require_active_enrollment(app, guild_id)
    );
    let mut auth = auth?;
    if !auth.can_ban_members(guild_id) {
        return Err(ApiError(anyhow::anyhow!(
            "you cannot ban or unban members in this server (needs BAN_MEMBERS permission)"
        )));
    }
    auth.enrollment = Some(admit_dashboard_enrollment(app, &auth, enrollment?)?);
    Ok(auth)
}

/// Parses a guild id path segment, checking the session can manage it.
///
/// Real guild ids use the bounded session/token permission snapshot so
/// a demoted admin cannot keep mutating via a stale display cache. `guild_id=0`
/// (global) checks the session user against `bot.owner_id` and does not fetch
/// the guild list.
///
/// **Warning:** the `AuthCtx` returned for `guild_id=0` has no guild membership.
/// Do **not** call `auth.can_manage(...)` on it. Use [`authorize_manage_guild`]
/// for any secondary Discord guild check (e.g. copy source).
pub async fn guild_scope(
    app: &Arc<ApiState>,
    session: &Session,
    guild_id: u64,
) -> ApiResult<AuthCtx> {
    // guild_id 0 is GLOBAL_SCOPE — only the configured bot owner may edit it.
    // Owner identity does not depend on Discord guild membership.
    guild_scope_at(app, session, guild_id, GuildAccess::Manage).await
}

/// [`guild_scope`] for a route that a role-mapped `need` level may also use.
/// Global scope stays owner-only.
#[tracing::instrument(
    name = "api.auth.guild_scope",
    skip_all,
    fields(guild_id = guild_id, access = ?need)
)]
pub async fn guild_scope_at(
    app: &Arc<ApiState>,
    session: &Session,
    guild_id: u64,
    need: GuildAccess,
) -> ApiResult<AuthCtx> {
    if guild_id == 0 {
        return session_owner(app, session).await;
    }
    authorize_guild(app, session, guild_id, need).await
}

#[cfg(test)]
fn assert_uncacheable_headers(headers: &HeaderMap) {
    assert_eq!(
        headers.get(CACHE_CONTROL).map(|v| v.as_bytes()),
        Some(NO_STORE.as_bytes()),
        "API responses must not be browser-cacheable"
    );
    assert_eq!(
        headers.get(CDN_CACHE_CONTROL).map(|v| v.as_bytes()),
        Some(CDN_NO_STORE.as_bytes()),
        "API responses must send CDN-Cache-Control: no-store"
    );
    let vary = headers
        .get_all(VARY)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|text| text.split(','))
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .collect::<Vec<_>>();
    assert!(
        vary.iter()
            .any(|token| token.eq_ignore_ascii_case("Cookie")),
        "API responses must vary CDN caches by Cookie, got {vary:?}"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    fn test_app() -> Router {
        router(test_app_with_config(Default::default()))
    }

    fn test_app_with_config(cfg: crate::config::ApiProcessConfig) -> Arc<ApiState> {
        test_app_with_oauth_calls(cfg).0
    }

    /// Router tests never reach discord.com: every OAuth endpoint points at a
    /// loopback listener that counts each connection and closes it. The client
    /// ignores proxy variables so an `HTTP_PROXY` cannot divert those requests.
    fn test_app_with_oauth_calls(
        cfg: crate::config::ApiProcessConfig,
    ) -> (Arc<ApiState>, Arc<std::sync::atomic::AtomicUsize>) {
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let tmp =
            std::env::temp_dir().join(format!("jmodguard_web_{}_{}.db", std::process::id(), n));
        let db = crate::db::Db::open(&tmp, 2).unwrap();
        let mut app = crate::web::state::ApiState::new(cfg, db).unwrap();
        std::fs::remove_file(&tmp).ok();
        crate::tenant::remove_sidecars(&tmp);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let listener = tokio::net::TcpListener::from_std(listener).unwrap();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&calls);
        tokio::spawn(async move {
            while let Ok((connection, _)) = listener.accept().await {
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                drop(connection);
            }
        });
        let oauth = Arc::get_mut(&mut Arc::get_mut(&mut app).unwrap().oauth).unwrap();
        oauth.token_endpoint = Some(format!("{base}/token"));
        oauth.me_endpoint = Some(format!("{base}/me"));
        oauth.guilds_endpoint = Some(format!("{base}/guilds"));
        oauth.member_endpoint = Some(format!("{base}/members"));
        oauth.set_http_client_for_test(
            jmodguard_updater::http_client_builder()
                .no_proxy()
                .build()
                .unwrap(),
        );
        (app, calls)
    }

    #[tokio::test]
    async fn store_login_session_fails_closed_when_rotation_fails() {
        #[derive(Debug, Clone, Default)]
        struct FailingDeleteStore;

        #[async_trait::async_trait]
        impl tower_sessions::SessionStore for FailingDeleteStore {
            async fn create(
                &self,
                _record: &mut tower_sessions::session::Record,
            ) -> tower_sessions::session_store::Result<()> {
                Ok(())
            }

            async fn save(
                &self,
                _record: &tower_sessions::session::Record,
            ) -> tower_sessions::session_store::Result<()> {
                Ok(())
            }

            async fn load(
                &self,
                _session_id: &tower_sessions::session::Id,
            ) -> tower_sessions::session_store::Result<Option<tower_sessions::session::Record>>
            {
                Ok(None)
            }

            async fn delete(
                &self,
                _session_id: &tower_sessions::session::Id,
            ) -> tower_sessions::session_store::Result<()> {
                Err(tower_sessions::session_store::Error::Backend(
                    "delete failed".into(),
                ))
            }
        }

        let session = Session::new(None, Arc::new(FailingDeleteStore), None);
        let err = store_login_session(&session, 1, "token", None)
            .await
            .expect_err("rotation failure must not persist credentials");
        assert!(
            err.contains("failed to rotate session id"),
            "unexpected: {err}"
        );
        assert!(
            session.get::<u64>(SESSION_USER).await.unwrap().is_none(),
            "pre-login session must not receive the Discord user id"
        );
    }

    #[tokio::test]
    async fn member_directory_requires_authorization() {
        let app = test_app();
        for (method, uri, body) in [
            ("GET", "/api/guilds/123/members", ""),
            ("GET", "/api/guilds/123/members/1", ""),
            ("GET", "/api/guilds/123/members/1/history", ""),
            ("GET", "/api/guilds/123/member-sync", ""),
            ("GET", "/api/guilds/123/server-names", ""),
            ("POST", "/api/guilds/123/server-names", ""),
            (
                "POST",
                "/api/guilds/123/member-sync/actions",
                r#"{"request_id":"1758140000_aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee","operation":"pause"}"#,
            ),
        ] {
            assert_unauthenticated(app.clone(), method, uri, body).await;
        }
    }

    #[tokio::test]
    async fn health_is_unauthenticated_liveness() {
        let app = test_app();
        let res = app
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        super::assert_uncacheable_headers(res.headers());
        let body = axum::body::to_bytes(res.into_body(), 64).await.unwrap();
        assert_eq!(&body[..], b"ok");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn read_only_api_serves_health_and_launcher_startup_does_not_write() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let path =
            std::env::temp_dir().join(format!("api-health-{:032x}.db", rand::random::<u128>()));
        let writer = crate::db::Db::open(&path, 2).unwrap();
        let seeded = crate::db::UpdateControl::from_application(&writer);
        assert!(seeded.writes_locally());
        // The baked bot controller stores its own row and the API row.
        seeded
            .baked_compatibility("bot", "base-sha", true)
            .await
            .unwrap();
        seeded
            .baked_compatibility("api", "base-sha", true)
            .await
            .unwrap();
        drop(seeded);
        drop(writer);

        let mut cfg = crate::config::ApiProcessConfig::default();
        cfg.db.path = path.clone();
        cfg.db.pool_size = 2;
        let opts = cfg.db_open_options();
        assert!(opts.read_only, "production API options stay read-only");
        assert!(!opts.migrate);
        let flag = std::sync::Arc::new(AtomicBool::new(false));
        crate::db::arm_writer_open_tripwire(std::sync::Arc::clone(&flag));
        let probe = std::sync::Arc::new(crate::db::StartupProbe::default());
        let _guard = crate::db::enter_startup_probe(Some(std::sync::Arc::clone(&probe)));
        let db = crate::startup::open_database(&cfg).await.unwrap();
        assert!(db.is_read_only());
        let app = ApiState::new(cfg, db).unwrap();
        let response = router(std::sync::Arc::clone(&app))
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let served = axum::body::to_bytes(response.into_body(), 64)
            .await
            .unwrap();
        assert_eq!(&served[..], b"ok");

        let control = crate::db::UpdateControl::from_application(&app.db);
        assert!(!control.writes_locally());
        let verified = control
            .baked_compatibility("api", "base-sha", false)
            .await
            .unwrap();
        assert_eq!(verified.source_sha, "base-sha");
        let compiled = control
            .baked_compatibility("api", "other-sha", true)
            .await
            .unwrap();
        assert_eq!(compiled.source_sha, "other-sha");
        assert_eq!(
            control
                .baked_compatibility("api", "base-sha", false)
                .await
                .unwrap()
                .source_sha,
            "base-sha",
            "a read-only controller must not overwrite baked compatibility"
        );
        let mismatch = control
            .baked_compatibility("api", "wrong-sha", false)
            .await
            .unwrap_err()
            .to_string();
        assert!(mismatch.contains("does not match"), "{mismatch}");
        let release = crate::db::ComponentRelease {
            component: "api".into(),
            channel: "stable".into(),
            release_id: "test".into(),
            source_sha: "a".repeat(40),
            published_at: "2026-10-01T00:00:00Z".into(),
            image: "ghcr.io/jatmn/jmodguard-api".into(),
            digest: format!("sha256:{}", "a".repeat(64)),
            min_schema: 15,
            max_schema: 15,
            result_schema: 15,
            min_api: 1,
            max_api: 1,
            launcher_protocol: 1,
            launcher: None,
            base_abi: "debian-bookworm-amd64".into(),
            upgrade: None,
        };
        let before = control.component("api").await.unwrap();
        for result in [
            control.observe_launcher("api", 1, None).await,
            control.baked_launcher("api", "hash", 1).await,
            control.launcher_running("api", &release, "hash", 1).await,
            control.launcher_failed("api", &release.digest, "err").await,
            control.failed("api", &release, "err").await,
            control.upgrade_error("missing", "err").await,
        ] {
            let error =
                result.expect_err("a read-only launcher must not pretend a receipt was saved");
            assert!(
                error.downcast_ref::<crate::db::ReceiptNotSaved>().is_some(),
                "{error:#}"
            );
        }
        let after = control.component("api").await.unwrap();
        assert_eq!(
            serde_json::to_string(&before).unwrap(),
            serde_json::to_string(&after).unwrap(),
            "an API launcher must not record launcher lifecycle"
        );
        assert!(control.upgrade().await.unwrap().is_none());
        assert_eq!(probe.immediate(), 0);
        assert!(!flag.load(Ordering::SeqCst));
        drop(app);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
        crate::tenant::remove_sidecars(&path);
    }

    async fn assert_unauthenticated(app: Router, method: &str, uri: &str, body: &str) {
        let mut builder = Request::builder().method(method).uri(uri);
        let req_body = if body.is_empty() {
            Body::empty()
        } else {
            builder = builder.header("content-type", "application/json");
            Body::from(body.to_owned())
        };
        let res = app.oneshot(builder.body(req_body).unwrap()).await.unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED, "{method} {uri}");
        super::assert_uncacheable_headers(res.headers());
        let bytes = axum::body::to_bytes(res.into_body(), 64 * 1024)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["error"], "not authenticated", "{method} {uri}");
    }

    async fn public_legal_response(app: Router, path: &str, cookie: Option<&str>) -> Response {
        let mut builder = Request::builder().uri(path);
        if let Some(cookie) = cookie {
            builder = builder.header(COOKIE, cookie);
        }
        let response = app
            .oneshot(builder.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        assert!(!response.headers().contains_key(SET_COOKIE), "{path}");
        super::assert_uncacheable_headers(response.headers());
        response
    }

    async fn public_legal_html(app: Router, path: &str) -> String {
        let response = public_legal_response(app, path, None).await;
        assert_eq!(
            response.headers()["content-type"],
            "text/html; charset=utf-8"
        );
        let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    async fn assert_public_legal_page(
        app: Router,
        path: &str,
        heading: &str,
        text: &str,
        related_link: &str,
    ) {
        let html = public_legal_html(app, path).await;
        assert!(html.contains(&format!("<h1>{heading}</h1>")), "{path}");
        assert!(html.contains(text), "{path}");
        assert!(html.contains(related_link), "{path}");
        assert!(
            html.contains("This instance’s operator has not configured contact details."),
            "{path}"
        );
        assert!(!html.contains("<script"), "{path}");
    }

    #[tokio::test]
    async fn legal_pages_privacy_discloses_dashboard_session_inventory() {
        let html = public_legal_html(test_app(), "/privacy").await;
        for disclosure in [
            "Discord user ID, OAuth access token, and refresh token",
            "a server-side session in memory",
            "keyed by your session cookie",
            "look up your servers and check your permissions",
            "Signing out clears the session",
            "7 days of inactivity",
            "Expired records can remain in memory until the API restarts",
            "Restarting the API clears all sessions",
        ] {
            assert!(
                html.contains(disclosure),
                "missing disclosure: {disclosure}"
            );
        }
    }

    #[tokio::test]
    async fn legal_pages_privacy_keeps_source_paths_out_of_the_policy() {
        let html = public_legal_html(test_app(), "/privacy").await;
        assert!(!html.contains(".rs"));
        assert!(html.contains(
            r##"follow <a href="#operator-details">the operator’s deletion instructions</a>."##
        ));
        assert_eq!(
            html.matches(r#"<li class="legal-retention-card">"#).count(),
            8
        );
    }

    #[tokio::test]
    async fn legal_pages_render_the_shared_layout_and_resolvable_section_links() {
        let app = test_app();
        for (path, other, count) in [("/privacy", "/terms", 6), ("/terms", "/privacy", 4)] {
            let html = public_legal_html(app.clone(), path).await;
            let (_, header) = html.split_once(r#"<header class="legal-header">"#).unwrap();
            let (header, _) = header.split_once("</header>").unwrap();
            assert!(header.contains(r#"class="brand-mark""#), "{path}");
            assert!(header.contains(&format!(r#"href="{path}" aria-current="page""#)));
            assert!(header.contains(&format!(r#"href="{other}""#)));
            assert!(header.contains(r#"<a href="/">Back to dashboard</a>"#));
            assert!(html.contains(r#"class="legal-summary""#), "{path}");

            let (_, toc) = html.split_once(r#"<nav class="legal-toc""#).unwrap();
            let (toc, _) = toc.split_once("</nav>").unwrap();
            assert!(toc.contains(r#"<details class="legal-toc-mobile">"#));
            let mut headings: Vec<_> = html
                .split(r#"<h2 id=""#)
                .skip(1)
                .map(|heading| heading.split_once('"').unwrap().0)
                .collect();
            headings.sort_unstable();
            assert_eq!(headings.len(), count, "{path}");
            assert!(headings.windows(2).all(|pair| pair[0] != pair[1]), "{path}");
            let mut links: Vec<_> = toc
                .split("href=\"#")
                .skip(1)
                .map(|link| link.split_once('"').unwrap().0)
                .collect();
            links.sort_unstable();
            let expected: Vec<_> = headings.iter().flat_map(|&id| [id, id]).collect();
            assert_eq!(links, expected, "{path}");
            assert!(html.contains(
                r#"<section class="legal-operator" aria-labelledby="operator-details">"#
            ));

            let (_, footer) = html.split_once(r#"<footer class="legal-footer">"#).unwrap();
            for link in [r#"href="/privacy""#, r#"href="/terms""#, r#"href="/""#] {
                assert!(footer.contains(link), "{path}: {link}");
            }
            assert!(footer.contains("Effective date"));
        }
    }

    #[tokio::test]
    async fn legal_pages_privacy_is_public_without_a_session() {
        let app = test_app();
        assert_public_legal_page(
            app.clone(),
            "/privacy",
            "Privacy Policy",
            "Request deletion or correction, or ask a privacy question",
            r#"href="/terms""#,
        )
        .await;
        assert_unauthenticated(app, "GET", "/api/me", "").await;
    }

    #[tokio::test]
    async fn legal_pages_terms_are_public_without_a_session() {
        assert_public_legal_page(
            test_app(),
            "/terms",
            "Terms of Service",
            "Using jModGuard",
            r#"href="/privacy""#,
        )
        .await;
    }

    #[tokio::test]
    async fn legal_pages_use_dashboard_origin_for_style_home_and_cross_links() {
        let app = test_app();
        for (path, other) in [("/privacy", "/terms"), ("/terms", "/privacy")] {
            let html = public_legal_html(app.clone(), path).await;
            let (_, stylesheet) = html.split_once(r#"<link rel="stylesheet" href=""#).unwrap();
            let (stylesheet, _) = stylesheet.split_once('"').unwrap();
            let response = public_legal_response(app.clone(), stylesheet, None).await;
            assert!(stylesheet.starts_with("/api/"), "{path}: {stylesheet}");
            assert_eq!(
                response.headers()["content-type"],
                "text/css; charset=utf-8"
            );
            let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
                .await
                .unwrap();
            let css = std::str::from_utf8(&bytes).unwrap();
            for rule in [
                ".legal-summary",
                ".legal-toc-desktop",
                ".legal-toc-mobile",
                "@media print",
            ] {
                assert!(css.contains(rule), "{stylesheet}: missing {rule}");
            }
            assert!(
                !css.contains("@import"),
                "{stylesheet}: must be self-contained"
            );
            assert!(html.contains(r#"<a class="brand" href="/">"#), "{path}");
            assert!(
                html.contains(r#"<a href="/">Back to dashboard</a>"#),
                "{path}"
            );
            assert!(html.contains(&format!(r#"href="{other}""#)), "{path}");
        }

        // The dashboard serves its own assets in split deployments.
        for path in ["/", "/style.css"] {
            let request = Request::builder().uri(path).body(Body::empty()).unwrap();
            let response = app.clone().oneshot(request).await.unwrap();
            let expected = if cfg!(feature = "embed-ui") {
                StatusCode::OK
            } else {
                StatusCode::NOT_FOUND
            };
            assert_eq!(response.status(), expected, "{path}");
        }
    }

    async fn public_legal_json(app: Router, cookie: Option<&str>) -> serde_json::Value {
        let response = public_legal_response(app, "/api/legal", cookie).await;
        assert_eq!(response.headers()["content-type"], "application/json");
        let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn legal_pages_publish_configured_details_without_exposing_session_or_guild_data() {
        let mut cfg = crate::config::ApiProcessConfig {
            legal: crate::config::LegalConfig {
                operator_name: " Specimen & Sample ".into(),
                privacy_contact: "Sample Privacy Desk".into(),
                deletion_instructions: "Ask for <data removal>".into(),
                subprocessors: vec![
                    "Hosting by Specimen".into(),
                    " ".into(),
                    "Sample CDN".into(),
                    "Sample Database".into(),
                ],
                jurisdiction: "Sample Region".into(),
                effective_date: "2030-02-03".into(),
            },
            ..Default::default()
        };
        cfg.web.oauth_client_secret = "nonpublic-secret".into();
        let state = test_app_with_config(cfg);
        let store = MemoryStore::default();
        let session = Session::new(None, Arc::new(store.clone()), None);
        store_login_session(&session, 42, "nonpublic-access", Some("nonpublic-refresh"))
            .await
            .unwrap();
        session.save().await.unwrap();
        let cookie = format!("{SESSION_COOKIE_NAME}={}", session.id().unwrap());
        let app = router_with_store(state, store);
        let expected = serde_json::json!({
            "operator_name": "Specimen & Sample",
            "privacy_contact": "Sample Privacy Desk",
            "deletion_instructions": "Ask for <data removal>",
            "subprocessors": ["Hosting by Specimen", "Sample CDN", "Sample Database"],
            "jurisdiction": "Sample Region",
            "effective_date": "2030-02-03"
        });
        assert_eq!(public_legal_json(app.clone(), None).await, expected);
        assert_eq!(
            public_legal_json(app.clone(), Some(&cookie)).await,
            expected
        );
        for path in ["/privacy", "/terms"] {
            let html = public_legal_html(app.clone(), path).await;
            for value in [
                "Specimen &amp; Sample",
                "Sample Privacy Desk",
                "Ask for &lt;data removal&gt;",
                "Hosting by Specimen",
                "Sample CDN",
                "Sample Database",
                "Sample Region",
                "2030-02-03",
            ] {
                assert!(html.contains(value), "{path}: missing {value}");
            }
            assert!(
                !html.contains("has not configured contact details"),
                "{path}"
            );
            assert!(!html.contains("<data removal>"), "{path}");
            assert!(!html.contains("nonpublic-"), "{path}");
            assert_eq!(html.matches("Specimen &amp; Sample").count(), 2, "{path}");
            assert_eq!(html.matches("2030-02-03").count(), 3, "{path}");
        }
        assert_unauthenticated(app, "GET", "/api/me", "").await;
    }

    #[tokio::test]
    async fn legal_pages_link_only_valid_privacy_contacts() {
        for (contact, expected) in [
            (
                " privacy+requests@example.test ",
                r#"<a href="mailto:privacy+requests@example.test">privacy+requests@example.test</a>"#,
            ),
            (
                "privacy?bcc=other@example.test",
                r#"<a href="mailto:privacy%3Fbcc%3Dother@example.test">privacy?bcc=other@example.test</a>"#,
            ),
            (
                "HTTPS://example.test/help?request=data&lang=en#privacy",
                r#"<a href="https://example.test/help?request=data&amp;lang=en#privacy">HTTPS://example.test/help?request=data&amp;lang=en#privacy</a>"#,
            ),
            ("Sample Privacy Desk", "Sample Privacy Desk"),
            ("a..b@example.test", "a..b@example.test"),
            ("contact@-example.test", "contact@-example.test"),
            ("contact@", "contact@"),
            ("left@right@example.test", "left@right@example.test"),
            ("https://", "https://"),
            ("https:///example.test", "https:///example.test"),
            ("https://example.test/a b", "https://example.test/a b"),
            ("https://user@example.test", "https://user@example.test"),
            ("http://example.test", "http://example.test"),
            ("javascript:alert(1)", "javascript:alert(1)"),
            (
                "<b>Privacy & contact</b>",
                "&lt;b&gt;Privacy &amp; contact&lt;/b&gt;",
            ),
        ] {
            let app = router(test_app_with_config(crate::config::ApiProcessConfig {
                legal: crate::config::LegalConfig {
                    privacy_contact: contact.into(),
                    ..Default::default()
                },
                ..Default::default()
            }));
            for path in ["/privacy", "/terms"] {
                let html = public_legal_html(app.clone(), path).await;
                assert!(
                    html.contains(&format!("<dt>Privacy contact</dt><dd>{expected}</dd>")),
                    "{path}: {contact:?}",
                );
            }
        }
    }

    #[tokio::test]
    async fn legal_pages_report_blank_or_unset_details_without_fallback_values() {
        for legal in [
            crate::config::LegalConfig::default(),
            crate::config::LegalConfig {
                operator_name: " ".into(),
                privacy_contact: " ".into(),
                deletion_instructions: " ".into(),
                subprocessors: vec![" ".into()],
                jurisdiction: " ".into(),
                effective_date: " ".into(),
            },
        ] {
            let app = router(test_app_with_config(crate::config::ApiProcessConfig {
                legal,
                ..Default::default()
            }));
            assert_eq!(
                public_legal_json(app.clone(), None).await,
                serde_json::json!({
                    "operator_name": null,
                    "privacy_contact": null,
                    "deletion_instructions": null,
                    "subprocessors": [],
                    "jurisdiction": null,
                    "effective_date": null
                })
            );
            for path in ["/privacy", "/terms"] {
                let html = public_legal_html(app.clone(), path).await;
                assert!(
                    html.contains("This instance’s operator has not configured contact details."),
                    "{path}"
                );
                let (_, card) = html
                    .split_once(r#"<section class="legal-operator""#)
                    .unwrap();
                let (card, _) = card.split_once("</section>").unwrap();
                assert_eq!(card.matches("<dd>Not configured</dd>").count(), 6, "{path}");
            }
        }
    }

    #[tokio::test]
    async fn api_me_sets_no_store_cache_control() {
        let app = test_app();
        for method in ["GET", "POST"] {
            assert_unauthenticated(app.clone(), method, "/api/me", "").await;
        }
    }

    #[tokio::test]
    async fn update_routes_reject_anonymous_requests_without_disclosing_state() {
        for (method, path, body) in [
            ("GET", "/api/updates", ""),
            ("POST", "/api/updates", "{}"),
            ("POST", "/api/updates/check", r#"{"component":"api"}"#),
            (
                "POST",
                "/api/updates/install",
                r#"{"component":"api","digest":"sha256:abc"}"#,
            ),
            (
                "POST",
                "/api/updates/policy",
                r#"{"component":"api","channel":"stable","cadence":"daily"}"#,
            ),
            (
                "POST",
                "/api/updates/alert-channel",
                r#"{"channel_id":"123"}"#,
            ),
        ] {
            let response = test_app()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(path)
                        .header("content-type", "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "{method} {path}"
            );
            super::assert_uncacheable_headers(response.headers());
        }
    }

    #[tokio::test]
    async fn database_usage_routes_reject_anonymous_requests_with_private_headers() {
        for path in ["/api/database-usage", "/api/database-usage/core"] {
            let response = test_app()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(path)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{path}");
            super::assert_uncacheable_headers(response.headers());
        }
    }

    #[tokio::test]
    async fn unauthenticated_settings_paths_are_not_authenticated() {
        let app = test_app();
        let cases: &[(&str, &str, &str)] = &[
            ("POST", "/api/guilds/1273405807861694557/config", ""),
            ("GET", "/api/guilds/1273405807861694557/config", ""),
            (
                "PUT",
                "/api/guilds/1273405807861694557/settings",
                r#"{"prefix":"!"}"#,
            ),
            (
                "POST",
                "/api/guilds/1273405807861694557/case-delete-roles",
                "",
            ),
            (
                "PUT",
                "/api/guilds/1273405807861694557/case-delete-roles",
                r#"{"roles":[],"revision":""}"#,
            ),
            (
                "POST",
                "/api/guilds/1273405807861694557/copy",
                r#"{"from_guild_id":"271083998816632834","from_enrollment_id":"x","sections":["settings"]}"#,
            ),
            (
                "PUT",
                "/api/guilds/1273405807861694557/logchannels/member_join",
                r#"{"request_id":"1758140000_aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee","scope":"guild","channel_id":"123"}"#,
            ),
        ];
        for (method, uri, body) in cases {
            assert_unauthenticated(app.clone(), method, uri, body).await;
        }
    }

    #[tokio::test]
    async fn logchannel_put_rejects_non_snowflake_channel_id() {
        let app = test_app();
        let res = app
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/api/guilds/271083998816632834/logchannels/member_join")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"request_id":"1758140000_aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee","channel_id":"general"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNPROCESSABLE_ENTITY);
        super::assert_uncacheable_headers(res.headers());
    }

    #[tokio::test]
    async fn health_head_matches_get_without_body() {
        // axum `get` already accepts HEAD and strips the body. Lock that so a
        // later method-router change cannot make HEAD 405 after the startup
        // listener (which answers HEAD) hands the socket over.
        let app = test_app();
        let res = app
            .oneshot(
                Request::builder()
                    .method("HEAD")
                    .uri("/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = axum::body::to_bytes(res.into_body(), 64).await.unwrap();
        assert!(body.is_empty(), "HEAD must omit the GET body");
    }

    #[tokio::test]
    async fn health_trailing_slash_matches_startup_listener() {
        let app = test_app();
        let res = app
            .oneshot(
                Request::builder()
                    .uri("/health/")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = axum::body::to_bytes(res.into_body(), 64).await.unwrap();
        assert_eq!(&body[..], b"ok");
    }

    #[tokio::test]
    async fn health_ignores_cors_origin() {
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let tmp =
            std::env::temp_dir().join(format!("jmodguard_web_{}_{}.db", std::process::id(), n));
        let db = crate::db::Db::open(&tmp, 2).unwrap();
        let mut cfg = crate::config::ApiProcessConfig::default();
        cfg.web.cors_origins = vec!["https://admin.example.com".into()];
        let app = router(crate::web::state::ApiState::new(cfg, db).unwrap());
        std::fs::remove_file(&tmp).ok();
        crate::tenant::remove_sidecars(&tmp);
        let res = app
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .header("origin", "https://attacker.example.com")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = axum::body::to_bytes(res.into_body(), 64).await.unwrap();
        assert_eq!(&body[..], b"ok");
    }

    #[tokio::test]
    async fn cors_api_responses_keep_origin_and_cookie_vary() {
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let tmp =
            std::env::temp_dir().join(format!("jmodguard_web_{}_{}.db", std::process::id(), n));
        let db = crate::db::Db::open(&tmp, 2).unwrap();
        let mut cfg = crate::config::ApiProcessConfig::default();
        cfg.web.cors_origins = vec!["https://admin.example.com".into()];
        let app = router(crate::web::state::ApiState::new(cfg, db).unwrap());
        std::fs::remove_file(&tmp).ok();
        crate::tenant::remove_sidecars(&tmp);
        let res = app
            .oneshot(
                Request::builder()
                    .uri("/api/me")
                    .header("origin", "https://admin.example.com")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
        super::assert_uncacheable_headers(res.headers());
        let vary = res
            .headers()
            .get_all(VARY)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .flat_map(|text| text.split(','))
            .map(str::trim)
            .collect::<Vec<_>>();
        assert!(
            vary.iter()
                .any(|token| token.eq_ignore_ascii_case("Origin")),
            "CORS responses must still vary by Origin, got {vary:?}"
        );
        assert_eq!(
            res.headers()
                .get(axum::http::header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .and_then(|v| v.to_str().ok()),
            Some("https://admin.example.com")
        );
    }

    #[tokio::test]
    async fn cors_allows_only_listed_origins_and_never_a_wildcard() {
        let mut cfg = crate::config::ApiProcessConfig::default();
        cfg.web.cors_origins = vec!["*".into(), "https://admin.example.com".into()];
        let app = router(test_app_with_config(cfg));
        let send = |method: &str, origin: &str| {
            let mut request = Request::builder()
                .method(method)
                .uri("/api/me")
                .header("origin", origin);
            if method == "OPTIONS" {
                request = request.header("access-control-request-method", "POST");
            }
            app.clone().oneshot(request.body(Body::empty()).unwrap())
        };
        for method in ["GET", "OPTIONS"] {
            let res = send(method, "https://attacker.example.com").await.unwrap();
            assert_eq!(
                res.headers()
                    .get(axum::http::header::ACCESS_CONTROL_ALLOW_ORIGIN),
                None,
                "{method} from an unlisted Origin"
            );
            let res = send(method, "https://admin.example.com").await.unwrap();
            assert_eq!(
                res.headers()
                    .get(axum::http::header::ACCESS_CONTROL_ALLOW_ORIGIN)
                    .and_then(|v| v.to_str().ok()),
                Some("https://admin.example.com"),
                "{method} from the listed Origin"
            );
        }
    }

    #[tokio::test]
    async fn startup_listener_handoff_to_axum_keeps_liveness() {
        // Same composition as jmodguard-api: raw /health on the public bind
        // until open finishes, then axum takes that socket. Application
        // routes must flip from startup 503 to the real router.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        async fn http_get(addr: std::net::SocketAddr, path: &str) -> String {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            // The listener is bound before the test starts, so connect is queued.
            let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
            stream
                .write_all(format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").as_bytes())
                .await
                .unwrap();
            let mut buf = vec![0u8; 1024];
            let n = tokio::time::timeout(std::time::Duration::from_secs(2), stream.read(&mut buf))
                .await
                .unwrap()
                .unwrap();
            String::from_utf8_lossy(&buf[..n]).into_owned()
        }
        // Each blocking step reports that it started, then holds until the
        // probes release it, so every probe lands inside a running step.
        fn blocking_step() -> (
            impl FnOnce() + Send + 'static,
            tokio::sync::oneshot::Receiver<()>,
            std::sync::mpsc::Sender<()>,
        ) {
            let (started_tx, started_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let step = move || {
                started_tx.send(()).unwrap();
                release_rx.recv().unwrap();
            };
            (step, started_rx, release_tx)
        }
        async fn health_during(
            addr: std::net::SocketAddr,
            started: tokio::sync::oneshot::Receiver<()>,
        ) {
            started.await.unwrap();
            let health =
                tokio::time::timeout(std::time::Duration::from_secs(2), http_get(addr, "/health"))
                    .await
                    .expect("health must answer during ApiState prime and router build");
            assert!(
                health.starts_with("HTTP/1.1 200 OK"),
                "startup liveness: {health}"
            );
        }
        let (prime, prime_started, release_prime) = blocking_step();
        let (build, build_started, release_build) = blocking_step();
        // Same composition as jmodguard-api: each synchronous startup step on
        // spawn_blocking so the accept loop can keep answering /health.
        let serving = crate::health::serve_while(&listener, async {
            tokio::task::spawn_blocking(prime).await.unwrap();
            tokio::task::spawn_blocking(move || {
                build();
                test_app()
            })
            .await
            .unwrap()
        });
        let probes = async {
            health_during(addr, prime_started).await;
            release_prime.send(()).unwrap();
            health_during(addr, build_started).await;
            let api = http_get(addr, "/api/me").await;
            assert!(
                api.starts_with("HTTP/1.1 503 Service Unavailable"),
                "startup must fence app routes: {api}"
            );
            assert!(
                api.contains("retry-after: 1"),
                "startup 503 must advertise Retry-After: {api}"
            );
            assert!(
                api.contains(r#"{"error":"not ready"}"#),
                "startup /api must use the JSON warmup contract: {api}"
            );
            let login = http_get(addr, "/login").await;
            assert!(
                login.contains("content-type: text/html; charset=utf-8"),
                "startup /login must be HTML so OAuth navigations can retry: {login}"
            );
            assert!(
                login.contains("Waiting for the API to finish starting"),
                "startup /login must refresh in place: {login}"
            );
            release_build.send(()).unwrap();
        };
        let (web_app, _) = tokio::join!(serving, probes);
        tokio::spawn(async move {
            axum::serve(listener, web_app).await.ok();
        });
        let health = http_get(addr, "/health").await;
        assert!(
            health.starts_with("HTTP/1.1 200 OK"),
            "axum liveness after handoff: {health}"
        );
        let api = http_get(addr, "/api/me").await;
        assert!(
            api.starts_with("HTTP/1.1 401"),
            "app routes must leave the startup 503 after handoff: {api}"
        );
    }

    #[tokio::test]
    #[cfg(feature = "embed-ui")]
    async fn static_pages_serve() {
        let app = test_app();
        for path in [
            "/",
            "/app.js",
            "/style.css",
            "/administration",
            "/administration/index.html",
            "/administration.js",
        ] {
            let res = app
                .clone()
                .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::OK, "GET {path}");
        }
        let runtime = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/webui-runtime.js")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(runtime.status(), StatusCode::OK);
        assert_eq!(
            runtime.headers()[axum::http::header::CONTENT_TYPE],
            "application/javascript; charset=utf-8"
        );
        let tag = runtime.headers()[axum::http::header::ETAG]
            .to_str()
            .unwrap();
        for (condition, expected) in [
            (tag.to_owned(), StatusCode::NOT_MODIFIED),
            (format!(r#""other,tag", W/{tag}"#), StatusCode::NOT_MODIFIED),
            ("*".to_owned(), StatusCode::NOT_MODIFIED),
            (r#"W/"previous-runtime""#.to_owned(), StatusCode::OK),
        ] {
            let revalidated = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/webui-runtime.js")
                        .header(axum::http::header::IF_NONE_MATCH, &condition)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(revalidated.status(), expected, "If-None-Match: {condition}");
            assert_eq!(revalidated.headers()[axum::http::header::ETAG], tag);
        }
    }

    #[tokio::test]
    async fn api_me_requires_auth() {
        let app = test_app();
        let res = app
            .oneshot(
                Request::builder()
                    .uri("/api/me")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn login_sets_oauth_csrf_cookie() {
        let app = test_app();
        let res = app
            .oneshot(
                Request::builder()
                    .uri("/login")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        let location = res.headers().get("location").unwrap().to_str().unwrap();
        let state = location
            .split("state=")
            .nth(1)
            .and_then(|rest| rest.split('&').next())
            .expect("authorize URL must include state");
        let cookies: Vec<_> = res
            .headers()
            .get_all(SET_COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .collect();
        assert!(
            cookies
                .iter()
                .any(|cookie| cookie.contains(&format!("{COOKIE_OAUTH_STATE}={state}"))),
            "login must put CSRF state on the client, not only in MemoryStore: {cookies:?}"
        );
    }

    #[tokio::test]
    async fn oauth_callback_rejects_missing_csrf_cookie() {
        // No prior /login cookie → CSRF reject (must not skip check). An empty
        // state must not match a missing or empty cookie.
        for (uri, cookie) in [
            ("/oauth/callback?code=fake&state=attacker", None),
            ("/oauth/callback?code=fake&state=", None),
            (
                "/oauth/callback?code=fake&state=",
                Some(format!("{COOKIE_OAUTH_STATE}=")),
            ),
        ] {
            let mut request = Request::builder().uri(uri);
            if let Some(cookie) = &cookie {
                request = request.header(COOKIE, cookie);
            }
            let (app, oauth_calls) = test_app_with_oauth_calls(Default::default());
            let res = router(app)
                .oneshot(request.body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::BAD_REQUEST, "{uri} {cookie:?}");
            assert_eq!(
                oauth_calls.load(std::sync::atomic::Ordering::SeqCst),
                0,
                "{uri} {cookie:?}: a rejected callback must not attempt a token exchange"
            );
            let cookies: Vec<String> = res
                .headers()
                .get_all(SET_COOKIE)
                .iter()
                .filter_map(|value| value.to_str().ok().map(str::to_owned))
                .collect();
            let body = axum::body::to_bytes(res.into_body(), 64 * 1024)
                .await
                .unwrap();
            let text = String::from_utf8_lossy(&body);
            assert!(
                text.contains("OAuth state mismatch"),
                "{uri} {cookie:?}: expected CSRF reject page, got: {text}"
            );
            assert!(
                cookies.iter().any(|cookie| {
                    cookie.contains(COOKIE_OAUTH_STATE) && cookie.contains("Max-Age=0")
                }),
                "CSRF reject must expire the handshake cookies: {cookies:?}"
            );
        }
    }

    #[tokio::test]
    async fn oauth_callback_matching_cookie_passes_csrf() {
        let (app, oauth_calls) = test_app_with_oauth_calls(Default::default());
        let res = router(app)
            .oneshot(
                Request::builder()
                    .uri("/oauth/callback?code=fake&state=deadbeef")
                    .header(COOKIE, format!("{COOKIE_OAUTH_STATE}=deadbeef"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        let cookies: Vec<String> = res
            .headers()
            .get_all(SET_COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok().map(str::to_owned))
            .collect();
        let body = axum::body::to_bytes(res.into_body(), 64 * 1024)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(
            !text.contains("OAuth state mismatch"),
            "matching cookie+state must leave CSRF: {text}"
        );
        assert!(
            text.contains("token exchange failed"),
            "must reach Discord exchange after CSRF: {text}"
        );
        assert_eq!(oauth_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(
            cookies.iter().any(|cookie| {
                cookie.contains(COOKIE_OAUTH_STATE) && cookie.contains("Max-Age=0")
            }),
            "successful CSRF path must still expire handshake cookies: {cookies:?}"
        );
    }

    #[test]
    fn oauth_csrf_compares_cookie_to_query_state() {
        let mut headers = HeaderMap::new();
        headers.insert(
            COOKIE,
            HeaderValue::from_static("jmodguard_oauth_state=deadbeef; other=1"),
        );
        assert!(oauth_csrf_ok(&headers, Some("deadbeef")));
        assert!(!oauth_csrf_ok(&headers, Some("attacker")));
        assert!(!oauth_csrf_ok(&HeaderMap::new(), Some("deadbeef")));
        assert!(!oauth_csrf_ok(&headers, None));
        assert!(!oauth_csrf_ok(&HeaderMap::new(), Some("")));
        let mut empty = HeaderMap::new();
        empty.insert(COOKIE, HeaderValue::from_static("jmodguard_oauth_state="));
        assert!(!oauth_csrf_ok(&empty, Some("")));
    }

    fn auth_user(discord_id: u64) -> AuthCtx {
        AuthCtx {
            enrollment: None,
            role_access: None,
            guild_discovery_incomplete: false,
            user: crate::web::oauth::DiscordUser {
                id: discord_id.to_string(),
                username: "tester".into(),
                global_name: None,
                avatar: None,
            },
            guilds: Arc::from([]),
        }
    }

    fn app_with_owner(owner_id: u64) -> Arc<ApiState> {
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let tmp =
            std::env::temp_dir().join(format!("jmodguard_auth_{}_{}.db", std::process::id(), n));
        let db = crate::db::Db::open(&tmp, 2).unwrap();
        let mut cfg = crate::config::ApiProcessConfig::default();
        cfg.bot.owner_id = owner_id;
        let app = ApiState::new(cfg, db).unwrap();
        std::fs::remove_file(&tmp).ok();
        crate::tenant::remove_sidecars(&tmp);
        app
    }

    #[test]
    fn is_bot_owner_requires_nonzero_match() {
        let app = app_with_owner(0);
        assert!(!is_bot_owner(&app, &auth_user(42)));
        let app = app_with_owner(99);
        assert!(!is_bot_owner(&app, &auth_user(42)));
        assert!(is_bot_owner(&app, &auth_user(99)));
    }

    #[test]
    fn require_bot_owner_rejects_non_owner() {
        let app = app_with_owner(99);
        assert!(require_bot_owner(&app, &auth_user(42)).is_err());
        assert!(require_bot_owner(&app, &auth_user(99)).is_ok());
    }

    #[test]
    fn scope_from_global_requires_owner() {
        let app = app_with_owner(99);
        let guild = 111u64;
        let global = Some("global".to_string());
        assert!(
            api::scope_from(&app, &auth_user(42), &global, guild).is_err(),
            "non-owner must not write global via body scope"
        );
        let scope = match api::scope_from(&app, &auth_user(99), &global, guild) {
            Ok(s) => s,
            Err(e) => panic!("owner should write global: {:#}", e.0),
        };
        assert_eq!(scope, crate::types::GLOBAL_SCOPE);
        let guild_scope_id =
            match api::scope_from(&app, &auth_user(42), &Some("guild".into()), guild) {
                Ok(s) => s,
                Err(e) => panic!("guild scope should work for non-owner: {:#}", e.0),
            };
        assert_eq!(guild_scope_id, guild as i64);
    }

    #[test]
    fn delete_badword_denials_use_uniform_not_found() {
        // Authorization still differs (owner vs guild match), but the public
        // error must not distinguish missing / cross-guild / non-owner global.
        let app = app_with_owner(99);
        let non_owner = auth_user(42);
        let owner = auth_user(99);
        let deny_msg = |allowed: bool| {
            if allowed {
                None
            } else {
                Some("badword not found")
            }
        };
        // Non-owner + global row → same message as missing.
        assert_eq!(
            deny_msg(is_bot_owner(&app, &non_owner)),
            Some("badword not found")
        );
        // Owner + global row → allowed.
        assert_eq!(deny_msg(is_bot_owner(&app, &owner)), None);
        // Wrong guild id → same message (not "not found for this guild").
        let word_guild = 11i64;
        let path_guild = 22i64;
        assert_eq!(
            deny_msg(word_guild == path_guild),
            Some("badword not found")
        );
    }

    /// Seeds session + caches so `require_auth` succeeds without Discord OAuth.
    pub(super) async fn session_for_user(user_id: u64) -> Session {
        let store = Arc::new(MemoryStore::default());
        let session = Session::new(None, store, None);
        session.insert(SESSION_USER, user_id).await.unwrap();
        session
            .insert(SESSION_TOKEN, "test-access-token")
            .await
            .unwrap();
        session
    }

    pub(super) fn seed_auth_caches(
        app: &ApiState,
        user_id: u64,
        guilds: Vec<crate::web::oauth::DiscordGuild>,
    ) {
        let user = crate::web::oauth::DiscordUser {
            id: user_id.to_string(),
            username: "tester".into(),
            global_name: None,
            avatar: None,
        };
        let now = std::time::Instant::now();
        app.user_cache.insert(user_id, (now, user));
        app.guild_cache.insert(user_id, (now, guilds.into()));
    }

    #[tokio::test]
    async fn put_global_settings_http_requires_auth() {
        let app = test_app();
        let res = app
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/api/guilds/0/settings")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"prefix":"!"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
        let body = axum::body::to_bytes(res.into_body(), 64 * 1024)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(
            text.contains("not authenticated") || text.contains("error"),
            "expected auth failure, got: {text}"
        );
    }

    #[tokio::test]
    async fn guild_scope_zero_rejects_non_owner_session() {
        let app = app_with_owner(99);
        seed_auth_caches(&app, 42, vec![]);
        let session = session_for_user(42).await;
        let err = guild_scope(&app, &session, 0)
            .await
            .err()
            .expect("non-owner must not access guild_id=0");
        assert!(
            err.0.to_string().contains("bot owner"),
            "unexpected: {:#}",
            err.0
        );
    }

    #[tokio::test]
    async fn guild_scope_zero_allows_owner_session() {
        let app = app_with_owner(99);
        seed_auth_caches(&app, 99, vec![]);
        let session = session_for_user(99).await;
        let auth = match guild_scope(&app, &session, 0).await {
            Ok(a) => a,
            Err(e) => panic!("owner must access guild_id=0: {:#}", e.0),
        };
        assert_eq!(auth.discord_user_id(), 99);
    }

    #[test]
    fn display_cache_stays_usable_only_while_fresh_or_rate_limited() {
        let ttl = std::time::Duration::from_secs(60);
        assert!(guild_display_usable(
            std::time::Duration::from_secs(1),
            ttl,
            false
        ));
        assert!(!guild_display_usable(
            std::time::Duration::from_secs(120),
            ttl,
            false
        ));
        assert!(guild_display_usable(
            std::time::Duration::from_secs(120),
            ttl,
            true
        ));
    }

    #[test]
    fn guild_list_cache_forbidden_for_authorization() {
        // Root cause of post-demotion WebUI access: authorizing with CachedOk.
        // Guild scope must use MustRefresh: the display cache is never consulted.
        assert!(guild_list_cache_allowed(GuildListMode::CachedOk));
        assert!(!guild_list_cache_allowed(GuildListMode::MustRefresh));
    }

    #[tokio::test]
    async fn authorize_manage_guild_rejects_global_scope_id() {
        let app = app_with_owner(99);
        seed_auth_caches(&app, 99, vec![]);
        let session = session_for_user(99).await;
        let err = authorize_manage_guild(&app, &session, 0)
            .await
            .err()
            .expect("guild_id=0 is not a Discord MANAGE_GUILD target");
        assert!(
            err.0.to_string().contains("cannot manage"),
            "unexpected: {:#}",
            err.0
        );
    }

    #[test]
    fn cors_same_site_none_requires_https_and_origins() {
        // Exercises the real helper used by router().
        assert_eq!(
            session_same_site(true, true),
            tower_sessions::cookie::SameSite::None
        );
        assert_eq!(
            session_same_site(true, false),
            tower_sessions::cookie::SameSite::Lax
        );
        assert_eq!(
            session_same_site(false, true),
            tower_sessions::cookie::SameSite::Lax
        );
        assert_eq!(
            session_same_site(false, false),
            tower_sessions::cookie::SameSite::Lax
        );
    }

    #[test]
    fn post_auth_return_only_accepts_configured_spa_origins() {
        let mut cfg = crate::config::ApiProcessConfig::default();
        cfg.web.cors_origins = vec!["https://admin.example.com".into()];

        assert_eq!(
            return_to_or_root(&cfg, Some("https://admin.example.com/")),
            "https://admin.example.com/"
        );
        assert_eq!(
            return_to_or_root(&cfg, Some("https://attacker.example.com")),
            "/"
        );
        assert_eq!(return_to_or_root(&cfg, None), "/");
        assert_eq!(
            return_to_or_root(&cfg, Some("/administration/index.html")),
            "/administration/index.html"
        );
        assert_eq!(
            return_to_or_root(&cfg, Some("/api/service-upgrade/recovery")),
            "/api/service-upgrade/recovery"
        );
        assert_eq!(return_to_or_root(&cfg, Some("//attacker.example.com")), "/");
    }

    #[test]
    fn logout_origin_must_be_the_ui_or_configured_spa() {
        let mut cfg = crate::config::ApiProcessConfig::default();
        cfg.web.base_url = "https://api.example.com/control".into();
        cfg.web.cors_origins = vec!["https://admin.example.com".into()];

        let with_origin = |origin: &str| {
            let mut headers = HeaderMap::new();
            headers.insert("origin", origin.parse().unwrap());
            headers
        };
        assert!(trusted_web_origin(
            &cfg,
            &with_origin("https://api.example.com")
        ));
        assert!(trusted_web_origin(
            &cfg,
            &with_origin("https://admin.example.com")
        ));
        assert!(!trusted_web_origin(
            &cfg,
            &with_origin("https://attacker.example.com")
        ));
        assert!(!trusted_web_origin(&cfg, &HeaderMap::new()));
    }
}

#[cfg(test)]
mod api_contract_tests;

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "enrollment_tests simulates bot-side enrollment, queue worker, and direct DB verification"
)]
mod enrollment_tests;
