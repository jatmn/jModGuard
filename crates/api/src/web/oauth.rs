//! Discord OAuth client and dashboard identity models.
use anyhow::{Context as _, Result};
use jmodguard_updater::http_client_builder;
use std::collections::HashMap;
use std::num::NonZeroU64;
use std::time::{Duration, Instant};

use super::ObservedGuilds;

// The minimum bot permissions from docs/SETUP.md. Operators can grant
// additional Discord permissions for optional features after installation.
const GUILD_INSTALL_PERMISSIONS: u64 = (1 << 1) // Kick Members
    | (1 << 2) // Ban Members
    | (1 << 7) // View Audit Log
    | (1 << 10) // View Channels
    | (1 << 11) // Send Messages
    | (1 << 13) // Manage Messages
    | (1 << 16) // Read Message History
    | (1 << 27) // Manage Nicknames
    | (1 << 40); // Moderate Members

pub(super) fn guild_install_url(client_id: &str) -> Option<String> {
    let client_id = client_id.trim().parse::<NonZeroU64>().ok()?;
    Some(format!(
        "https://discord.com/oauth2/authorize?client_id={client_id}&scope=bot%20applications.commands&integration_type=0&permissions={GUILD_INSTALL_PERMISSIONS}"
    ))
}

pub struct OAuthClient {
    pub client_id: String,
    pub client_secret: String,
    pub redirect_uri: String,
    http: reqwest::Client,
    /// Route cooldown map. Shared so a dropped request can still store the body wait.
    pub(crate) guild_list: std::sync::Arc<std::sync::Mutex<GuildListGate>>,
    /// One in-flight `/users/@me/guilds` lookup per user. Waiters receive the leader's result.
    guild_flights: std::sync::Arc<std::sync::Mutex<HashMap<String, GuildFlightSender>>>,
    /// Core database used to keep Retry-After across process restarts. Empty in tests
    /// that do not open a database.
    retry_db: std::sync::Mutex<Option<crate::db::Db>>,
    writer: std::sync::Mutex<Option<jmodguard::control::WriterLink>>,
    #[cfg(test)]
    pub guilds_endpoint: Option<String>,
    #[cfg(test)]
    pub token_endpoint: Option<String>,
    #[cfg(test)]
    pub me_endpoint: Option<String>,
    /// Base for `{base}/{guild_id}/member` in tests.
    #[cfg(test)]
    pub member_endpoint: Option<String>,
}

type GuildFlightSender = tokio::sync::watch::Sender<GuildFlightUpdate>;

#[cfg(test)]
pub(super) const TEST_RECEIVED_MS: i64 = 1_700_000_000_000;

pub(crate) struct GuildListGate {
    /// Route key → earliest instant another request for that route may start.
    cooldowns: HashMap<String, RouteCooldown>,
    /// Durable unix-millis deadlines. `Instant` values do not survive a restart.
    deadlines_ms: HashMap<String, i64>,
    generation: u64,
    #[cfg(test)]
    fixed_time: Option<(Instant, i64)>,
}

/// A cooldown that cannot be added to `Instant` stays until this process exits,
/// so a later guild-list call cannot start early.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Cooldown {
    Until(Instant),
    RestOfProcess,
    /// Discord already returned 429. Stay blocked until its body is applied.
    AwaitingBody,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RouteCooldown {
    BucketReset(Cooldown),
    Explicit429(Cooldown),
}

impl RouteCooldown {
    fn deadline(self) -> Cooldown {
        match self {
            Self::BucketReset(deadline) | Self::Explicit429(deadline) => deadline,
        }
    }
}

struct RetryDeadlineSnapshot {
    generation: u64,
    deadlines: std::collections::BTreeMap<String, i64>,
}

enum DeadlinePersistence {
    Recorded,
    WaitingForWriter,
}

impl GuildListGate {
    pub(crate) fn new() -> Self {
        Self {
            cooldowns: HashMap::new(),
            deadlines_ms: HashMap::new(),
            generation: 0,
            #[cfg(test)]
            fixed_time: None,
        }
    }

    fn now(&self) -> Instant {
        #[cfg(test)]
        if let Some((now, _)) = self.fixed_time {
            return now;
        }
        Instant::now()
    }

    fn now_ms(&self) -> i64 {
        #[cfg(test)]
        if let Some((_, now_ms)) = self.fixed_time {
            return now_ms;
        }
        chrono::Utc::now().timestamp_millis()
    }

    fn await_body(&mut self, user_key: &str) {
        self.cooldowns
            .entry(user_key.to_owned())
            .or_insert(RouteCooldown::Explicit429(Cooldown::AwaitingBody));
    }

    fn remaining(&mut self, token: &str) -> Option<Duration> {
        let now = self.now();
        self.cooldowns
            .retain(|_, cooldown| match cooldown.deadline() {
                Cooldown::RestOfProcess | Cooldown::AwaitingBody => true,
                Cooldown::Until(until) => until > now,
            });
        match self.cooldowns.get(token)?.deadline() {
            Cooldown::RestOfProcess => Some(Duration::MAX),
            Cooldown::AwaitingBody => Some(Duration::from_secs(1)),
            Cooldown::Until(until) => Some(until.saturating_duration_since(now)),
        }
    }

    fn record_429(
        &mut self,
        route_key: &str,
        global: bool,
        received: Instant,
        received_ms: i64,
        retry_after: Option<Duration>,
    ) -> bool {
        let key = if global {
            if self.cooldowns.get(route_key)
                == Some(&RouteCooldown::Explicit429(Cooldown::AwaitingBody))
            {
                self.cooldowns.remove(route_key);
            }
            "global"
        } else {
            route_key
        };
        // An explicit 429 supersedes a bucket hint. Other 429 bodies can finish
        // out of order, so compare their receipt-anchored deadlines.
        let wait = retry_after.unwrap_or(Duration::from_secs(1));
        let next = cooldown_deadline(received, wait);
        if let Some(RouteCooldown::Explicit429(previous)) = self.cooldowns.get(key) {
            match (*previous, next) {
                (Cooldown::RestOfProcess, _) => return false,
                (Cooldown::Until(existing), Cooldown::Until(until)) if until <= existing => {
                    return false;
                }
                _ => {}
            }
        }
        self.cooldowns
            .insert(key.to_owned(), RouteCooldown::Explicit429(next));
        if !super::discord_retry::durable_key(key) {
            return false;
        }
        let Some(deadline_ms) = retry_after
            .and_then(|wait| i64::try_from(wait.as_millis()).ok())
            .and_then(|wait_ms| received_ms.checked_add(wait_ms))
        else {
            // A missing or unrepresentable wait adds no durable deadline.
            return false;
        };
        // The wall clock can move between receipts. Keep the durable floor as
        // well as the monotonic floor.
        if self
            .deadlines_ms
            .get(key)
            .is_some_and(|&existing| deadline_ms <= existing)
        {
            return false;
        }
        self.deadlines_ms.insert(key.to_owned(), deadline_ms);
        self.generation = self.generation.saturating_add(1);
        true
    }

    fn durable_snapshot(&mut self) -> RetryDeadlineSnapshot {
        let now = self.now_ms();
        self.deadlines_ms
            .retain(|key, millis| *millis > now && super::discord_retry::durable_key(key));
        while self.deadlines_ms.len() > 64 {
            let Some(soonest) = self
                .deadlines_ms
                .iter()
                .min_by_key(|(_, millis)| *millis)
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            self.deadlines_ms.remove(&soonest);
        }
        RetryDeadlineSnapshot {
            generation: self.generation,
            deadlines: self
                .deadlines_ms
                .iter()
                .map(|(key, millis)| (key.clone(), *millis))
                .collect(),
        }
    }
}

pub(crate) fn cooldown_deadline(now: Instant, retry_after: Duration) -> Cooldown {
    match now.checked_add(retry_after) {
        Some(until) => Cooldown::Until(until),
        None => Cooldown::RestOfProcess,
    }
}

/// Upstream guild-list failure. Only `Unauthorized` justifies an OAuth refresh.
#[derive(Debug)]
pub enum GuildListError {
    /// `fresh` is the Discord 429 itself. A later call inside that window is not.
    RateLimited {
        retry_after: Duration,
        fresh: bool,
    },
    Unauthorized,
    Failed(anyhow::Error),
}

#[derive(Debug)]
pub(super) struct DiscordUnauthorized;

impl std::fmt::Display for DiscordUnauthorized {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("discord authorization failed")
    }
}

impl std::error::Error for DiscordUnauthorized {}

/// Browser-facing temporary failure. Not an authentication or client error.
#[derive(Debug)]
pub struct DiscordRateLimit {
    pub retry_after: Duration,
}

impl std::fmt::Display for DiscordRateLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let seconds = retry_after_header_secs(self.retry_after);
        write!(
            f,
            "Discord is temporarily rate limiting requests. Try again in about {seconds}s."
        )
    }
}

impl std::error::Error for DiscordRateLimit {}

/// A temporary token-server failure with an explicit wait, without a 429 response.
#[derive(Debug)]
pub(super) struct DiscordRetryAfter {
    pub retry_after: Duration,
}

impl std::fmt::Display for DiscordRetryAfter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("oauth token request temporarily unavailable")
    }
}

impl std::error::Error for DiscordRetryAfter {}

/// Seconds advertised to the browser. Missing or zero Discord values still
/// impose a one-second floor so callers do not hammer immediately. The HTTP
/// handler returns immediately; this number is not a sleep.
/// Counts one Discord REST request at dispatch, in total and by route, so
/// Bot Resources can show which OAuth routes the API spends.
fn count_request(route: &'static str) {
    jmodguard::resources::count("discord_rest", 1);
    jmodguard::resources::count_labelled("discord_rest_routes", route, 1);
}

pub(crate) fn retry_after_header_secs(retry_after: Duration) -> u64 {
    retry_after
        .as_secs()
        .saturating_add(u64::from(retry_after.subsec_nanos() > 0))
        .max(1)
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct TokenResponse {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_in: u64,
    pub scope: Option<String>,
}

impl std::fmt::Debug for TokenResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenResponse")
            .field("access_token", &"<redacted>")
            .field("refresh_token", &"<redacted>")
            .field("expires_in", &self.expires_in)
            .field("scope", &self.scope)
            .finish()
    }
}

/// Why the signed-in user's guild roles could not be read.
#[derive(Debug)]
pub enum MemberRolesError {
    /// The session token lacks `guilds.members.read`; signing in again grants it.
    MissingScope,
    RateLimited {
        retry_after: Duration,
    },
    Failed(anyhow::Error),
}

// Only protocol error codes are safe diagnostics. Even an `error` field is
// untrusted provider text and may echo credentials; never print descriptions.
fn token_error_code(bytes: &[u8]) -> &'static str {
    let parsed = serde_json::from_slice::<serde_json::Value>(bytes).ok();
    match parsed
        .as_ref()
        .and_then(|v| v.get("error"))
        .and_then(|v| v.as_str())
    {
        Some("invalid_request") => "invalid_request",
        Some("invalid_client") => "invalid_client",
        Some("invalid_grant") => "invalid_grant",
        Some("unauthorized_client") => "unauthorized_client",
        Some("unsupported_grant_type") => "unsupported_grant_type",
        Some("invalid_scope") => "invalid_scope",
        Some("server_error") => "server_error",
        Some("temporarily_unavailable") => "temporarily_unavailable",
        _ => "unknown_error",
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct DiscordUser {
    pub id: String,
    pub username: String,
    pub global_name: Option<String>,
    pub avatar: Option<String>,
}

impl DiscordUser {
    pub fn avatar_url(&self) -> String {
        match &self.avatar {
            Some(a) if a.starts_with("a_") => format!(
                "https://cdn.discordapp.com/avatars/{}/{}.gif?size=128",
                self.id, a
            ),
            Some(a) => format!(
                "https://cdn.discordapp.com/avatars/{}/{}.png?size=128",
                self.id, a
            ),
            None => {
                let default = (self.id.parse::<u64>().unwrap_or(0) >> 22) % 6;
                format!("https://cdn.discordapp.com/embed/avatars/{default}.png")
            }
        }
    }
}

/// Discord returns `permissions` as an integer in `/users/@me/guilds`
/// (despite documenting it as a string), so accept both.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
pub enum PermissionsField {
    Number(u64),
    String(String),
}

impl PermissionsField {
    pub fn as_u64(&self) -> u64 {
        match self {
            PermissionsField::Number(n) => *n,
            PermissionsField::String(s) => s.parse().unwrap_or(0),
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct DiscordGuild {
    pub id: String,
    pub name: String,
    pub icon: Option<String>,
    pub owner: bool,
    pub permissions: Option<PermissionsField>,
}

impl DiscordGuild {
    pub fn manage_permission(&self) -> bool {
        const MANAGE_GUILD: u64 = 1 << 5;
        if self.owner {
            return true;
        }
        self.permissions
            .as_ref()
            .map(|p| p.as_u64() & MANAGE_GUILD != 0)
            .unwrap_or(false)
    }

    pub fn administrator_permission(&self) -> bool {
        const ADMINISTRATOR: u64 = 1 << 3;
        self.owner
            || self
                .permissions
                .as_ref()
                .map(|p| p.as_u64() & ADMINISTRATOR != 0)
                .unwrap_or(false)
    }

    /// Server owner, Administrator, or any Discord moderation permission:
    /// Kick, Ban, Manage Server, Manage Messages or Timeout Members.
    pub fn moderation_permission(&self) -> bool {
        const ADMINISTRATOR: u64 = 1 << 3;
        self.owner
            || self
                .permissions
                .as_ref()
                .map(|p| p.as_u64() & (ADMINISTRATOR | crate::db::MODERATOR_BITS) != 0)
                .unwrap_or(false)
    }

    /// WebUI configuration rights do not imply authority to remove bans.
    pub fn ban_members_permission(&self) -> bool {
        const ADMINISTRATOR: u64 = 1 << 3;
        const BAN_MEMBERS: u64 = 1 << 2;
        self.owner
            || self
                .permissions
                .as_ref()
                .map(|p| p.as_u64() & (ADMINISTRATOR | BAN_MEMBERS) != 0)
                .unwrap_or(false)
    }
}

impl OAuthClient {
    pub fn authorize_url(&self, state: &str) -> String {
        let redirect = percent_encoding::utf8_percent_encode(
            &self.redirect_uri,
            percent_encoding::NON_ALPHANUMERIC,
        );
        format!(
            "https://discord.com/oauth2/authorize?response_type=code&client_id={}&redirect_uri={}&scope={}&state={}",
            self.client_id, redirect, "identify%20guilds%20guilds.members.read", state
        )
    }

    pub async fn exchange_code(&self, code: &str) -> Result<TokenResponse> {
        let key = format!("t:login:{:016x}", token_fingerprint(code));
        self.token_request("authorization_code", code, &key).await
    }

    pub async fn refresh(&self, user_id: u64, refresh_token: &str) -> Result<TokenResponse> {
        self.token_request("refresh_token", refresh_token, &format!("t:{user_id}"))
            .await
    }

    pub(super) fn refresh_remaining(&self, user_id: u64) -> Option<Duration> {
        self.route_remaining(&format!("t:{user_id}"))
    }

    async fn token_request(
        &self,
        grant_type: &str,
        value: &str,
        key: &str,
    ) -> Result<TokenResponse> {
        if let Some(retry_after) = self.route_remaining(key) {
            return Err(DiscordRateLimit { retry_after }.into());
        }
        let url = "https://discord.com/api/oauth2/token";
        #[cfg(test)]
        let url = self.token_endpoint.as_deref().unwrap_or(url);
        count_request("/oauth2/token");
        let resp = self
            .http
            .post(url)
            .form(&[
                ("client_id", self.client_id.as_str()),
                ("client_secret", self.client_secret.as_str()),
                ("grant_type", grant_type),
                ("redirect_uri", self.redirect_uri.as_str()),
                (
                    if grant_type == "authorization_code" {
                        "code"
                    } else {
                        "refresh_token"
                    },
                    value,
                ),
            ])
            .send()
            .await
            .context("oauth token request failed")?;
        let status = resp.status();
        let headers = resp.headers().clone();
        let refused = status.is_client_error() && status.as_u16() != 429;
        let server_retry_after = if status.is_server_error() {
            header_retry_after(&headers).map(|header| discord_retry_after(Some(header), b"{}"))
        } else {
            None
        };
        let bytes = match self.read_response_body(key, "/oauth2/token", resp).await {
            Ok(bytes) => bytes,
            Err(error) if error.downcast_ref::<DiscordRateLimit>().is_some() => return Err(error),
            Err(error) => {
                // A refusal stays permanent even with an unreadable body;
                // transport/server failures keep credentials and any header wait.
                if refused {
                    return Err(DiscordUnauthorized.into());
                }
                if let Some(retry_after) = server_retry_after {
                    return Err(DiscordRetryAfter { retry_after }.into());
                }
                return Err(error.context("oauth token response body failed"));
            }
        };
        self.note_bucket_reset(key, &headers);
        if refused {
            return Err(DiscordUnauthorized.into());
        }
        if let Some(retry_after) = server_retry_after {
            return Err(DiscordRetryAfter { retry_after }.into());
        }
        if !status.is_success() {
            anyhow::bail!("discord oauth error {status}: {}", token_error_code(&bytes));
        }
        serde_json::from_slice(&bytes).context("invalid oauth token response")
    }

    pub async fn me(&self, user_id: u64, access_token: &str) -> Result<DiscordUser> {
        let key = if user_id == 0 {
            format!("m:login:{:016x}", token_fingerprint(access_token))
        } else {
            format!("m:{user_id}")
        };
        if let Some(retry_after) = self.route_remaining(&key) {
            return Err(DiscordRateLimit { retry_after }.into());
        }
        let url = "https://discord.com/api/users/@me";
        #[cfg(test)]
        let url = self.me_endpoint.as_deref().unwrap_or(url);
        count_request("/users/@me");
        let resp = self
            .http
            .get(url)
            .bearer_auth(access_token)
            .send()
            .await
            .context("discord me request failed")?;
        let status = resp.status();
        let headers = resp.headers().clone();
        if matches!(status.as_u16(), 401 | 403) {
            return Err(DiscordUnauthorized.into());
        }
        let bytes = match self.read_response_body(&key, "/users/@me", resp).await {
            Ok(bytes) => bytes,
            Err(error) if error.downcast_ref::<DiscordRateLimit>().is_some() => return Err(error),
            Err(error) => return Err(error.context("discord me response body failed")),
        };
        self.note_bucket_reset(&key, &headers);
        if !status.is_success() {
            anyhow::bail!("discord me request failed with {status}");
        }
        serde_json::from_slice(&bytes).context("invalid discord user response")
    }

    /// The signed-in user's current role IDs in one guild, read with their own
    /// OAuth token (`guilds.members.read`). Never retires the session: a token
    /// without that scope only loses role-based access.
    pub async fn member_roles(
        &self,
        user_id: u64,
        guild_id: u64,
        access_token: &str,
    ) -> std::result::Result<Vec<u64>, MemberRolesError> {
        let key = format!("r:{user_id}:{guild_id}");
        if let Some(retry_after) = self.route_remaining(&key) {
            return Err(MemberRolesError::RateLimited { retry_after });
        }
        let base = "https://discord.com/api/users/@me/guilds";
        #[cfg(test)]
        let base = self.member_endpoint.as_deref().unwrap_or(base);
        count_request("/users/@me/guilds/{id}/member");
        let resp = self
            .http
            .get(format!("{base}/{guild_id}/member"))
            .bearer_auth(access_token)
            .send()
            .await
            .map_err(|error| {
                MemberRolesError::Failed(anyhow::anyhow!("discord member request failed: {error}"))
            })?;
        let status = resp.status();
        let headers = resp.headers().clone();
        if matches!(status.as_u16(), 401 | 403) {
            return Err(MemberRolesError::MissingScope);
        }
        if status.as_u16() == 404 {
            return Ok(Vec::new());
        }
        let bytes = match self
            .read_response_body(&key, "/users/@me/guilds/{id}/member", resp)
            .await
        {
            Ok(bytes) => bytes,
            Err(error) => {
                return Err(match error.downcast_ref::<DiscordRateLimit>() {
                    Some(limit) => MemberRolesError::RateLimited {
                        retry_after: limit.retry_after,
                    },
                    None => MemberRolesError::Failed(
                        error.context("discord member response body failed"),
                    ),
                });
            }
        };
        self.note_bucket_reset(&key, &headers);
        if !status.is_success() {
            return Err(MemberRolesError::Failed(anyhow::anyhow!(
                "discord member request failed with {status}"
            )));
        }
        #[derive(serde::Deserialize)]
        struct Member {
            roles: Vec<String>,
        }
        let member: Member = serde_json::from_slice(&bytes).map_err(|error| {
            MemberRolesError::Failed(anyhow::anyhow!("invalid discord member response: {error}"))
        })?;
        member
            .roles
            .iter()
            .map(|role| role.parse::<u64>())
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|_| {
                MemberRolesError::Failed(anyhow::anyhow!("invalid discord member role id"))
            })
    }

    #[cfg(test)]
    pub async fn my_guilds(
        &self,
        user_id: u64,
        access_token: &str,
    ) -> std::result::Result<super::GuildList, GuildListError> {
        self.my_guilds_at(user_id, access_token, 0)
            .await
            .map(|(_, guilds)| guilds)
    }

    /// The user's guild list. `access_epoch` is the gateway access epoch the
    /// caller read before this call: only lookups that read the same epoch
    /// share one request, so no caller keeps a result that started before a
    /// change its own epoch already includes.
    pub(super) async fn my_guilds_at(
        &self,
        user_id: u64,
        access_token: &str,
        access_epoch: i64,
    ) -> std::result::Result<ObservedGuilds, GuildListError> {
        let user_key = format!("g:{user_id}");
        if let Some(retry_after) = self.route_remaining(&user_key) {
            return Err(GuildListError::RateLimited {
                retry_after,
                fresh: false,
            });
        }
        // Only identical user/token lookups share a result. Cooldowns remain
        // per user, so rotating a token cannot bypass the Discord budget.
        let flight_key = format!("{user_key}:{access_epoch}:{access_token}");
        match self.begin_flight(&flight_key) {
            FlightJoin::Follow(receiver) => self.wait_for_flight(receiver).await,
            FlightJoin::Lead(mut guard) => {
                if let Some(retry_after) = self.route_remaining(&user_key) {
                    let error = GuildListError::RateLimited {
                        retry_after,
                        fresh: false,
                    };
                    guard.finish(&error_outcome(&error));
                    return Err(error);
                }
                // Followers may wake much later than this completed lookup.
                // Share the payload and its observation time together.
                let result = self
                    .fetch_guild_pages(&user_key, access_token)
                    .await
                    .map(|guilds| (Instant::now(), guilds.into()));
                guard.finish(&shared_outcome(&result));
                result
            }
        }
    }

    async fn fetch_guild_pages(
        &self,
        user_key: &str,
        access_token: &str,
    ) -> std::result::Result<Vec<DiscordGuild>, GuildListError> {
        // Discord paginates at 200 guilds; a single GET silently drops every
        // server past the first page and denies WebUI manage access for them.
        const PAGE_LIMIT: usize = 200;
        let endpoint = "https://discord.com/api/users/@me/guilds";
        #[cfg(test)]
        let endpoint = self.guilds_endpoint.as_deref().unwrap_or(endpoint);
        let mut all = Vec::new();
        let mut after: Option<String> = None;
        loop {
            // A full page can record remaining 0. The next page has to wait
            // for that reset instead of spending the exhausted bucket.
            if let Some(retry_after) = self.route_remaining(user_key) {
                return Err(GuildListError::RateLimited {
                    retry_after,
                    fresh: false,
                });
            }
            let mut url = format!("{endpoint}?limit={PAGE_LIMIT}");
            if let Some(ref cursor) = after {
                url.push_str("&after=");
                url.push_str(cursor);
            }
            count_request("/users/@me/guilds");
            let resp = match self.http.get(&url).bearer_auth(access_token).send().await {
                Ok(resp) => resp,
                Err(error) => {
                    return Err(GuildListError::Failed(anyhow::anyhow!(
                        "discord guilds request failed: {error}"
                    )));
                }
            };
            let status = resp.status();
            let headers = resp.headers().clone();
            if matches!(status.as_u16(), 401 | 403) {
                return Err(GuildListError::Unauthorized);
            }
            if !status.is_success() && status != reqwest::StatusCode::TOO_MANY_REQUESTS {
                return Err(GuildListError::Failed(anyhow::anyhow!(
                    "discord guilds request failed with {status}"
                )));
            }
            let bytes = match self
                .read_response_body(user_key, "/users/@me/guilds", resp)
                .await
            {
                Ok(bytes) => bytes,
                Err(error) => {
                    return Err(match error.downcast_ref::<DiscordRateLimit>() {
                        Some(limit) => GuildListError::RateLimited {
                            retry_after: limit.retry_after,
                            fresh: true,
                        },
                        None => {
                            GuildListError::Failed(error.context("invalid discord guilds response"))
                        }
                    });
                }
            };
            self.note_bucket_reset(user_key, &headers);
            let page: Vec<DiscordGuild> = match serde_json::from_slice(&bytes) {
                Ok(page) => page,
                Err(error) => {
                    return Err(GuildListError::Failed(anyhow::anyhow!(
                        "invalid discord guilds response: {error}"
                    )));
                }
            };
            match next_guilds_after_cursor(&page, PAGE_LIMIT) {
                Some(next) => {
                    all.extend(page);
                    after = Some(next);
                }
                None => {
                    all.extend(page);
                    break;
                }
            }
        }
        Ok(all)
    }

    pub(super) fn route_remaining(&self, key: &str) -> Option<Duration> {
        let mut gate = self
            .guild_list
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let global = gate.remaining("global");
        let route = if key == "global" {
            None
        } else {
            gate.remaining(key)
        };
        match (global, route) {
            (Some(global), Some(route)) => Some(global.max(route)),
            (Some(wait), None) | (None, Some(wait)) => Some(wait),
            (None, None) => None,
        }
    }

    /// True when this user's guild list, or the process-wide Discord limit, is still closed.
    pub(crate) fn guild_route_limited(&self, user_id: u64) -> bool {
        self.route_remaining(&format!("g:{user_id}")).is_some()
    }

    pub(super) fn guild_refresh_now(&self) -> Instant {
        #[cfg(test)]
        {
            self.guild_list
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .now()
        }
        #[cfg(not(test))]
        Instant::now()
    }

    fn hold_for_body(&self, user_key: &str) -> (Instant, i64) {
        let mut gate = self
            .guild_list
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        gate.await_body(user_key);
        (gate.now(), gate.now_ms())
    }

    #[cfg(test)]
    pub(super) fn set_test_time(&self, now: Instant, now_ms: i64) {
        self.guild_list.lock().unwrap().fixed_time = Some((now, now_ms));
    }

    #[cfg(test)]
    pub(super) fn freeze_test_time(&self) -> Instant {
        let origin = Instant::now();
        self.set_test_time(origin, TEST_RECEIVED_MS);
        origin
    }

    #[cfg(test)]
    async fn wait_for_429_headers(&self, key: &str, budget: Duration) {
        tokio::time::timeout(budget, async {
            loop {
                let waiting = self.guild_list.lock().unwrap().cooldowns.get(key)
                    == Some(&RouteCooldown::Explicit429(Cooldown::AwaitingBody));
                if waiting {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("429 headers should reach the gate before its body");
    }

    fn begin_flight(&self, user_key: &str) -> FlightJoin {
        let mut flights = self
            .guild_flights
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(sender) = flights.get(user_key) {
            return FlightJoin::Follow(sender.subscribe());
        }
        let (sender, _) = tokio::sync::watch::channel(GuildFlightUpdate::Pending);
        flights.insert(user_key.to_owned(), sender.clone());
        FlightJoin::Lead(FlightGuard {
            key: user_key.to_owned(),
            sender,
            flights: std::sync::Arc::clone(&self.guild_flights),
            progress: FlightProgress::Running,
        })
    }

    async fn wait_for_flight(
        &self,
        mut receiver: tokio::sync::watch::Receiver<GuildFlightUpdate>,
    ) -> std::result::Result<ObservedGuilds, GuildListError> {
        loop {
            if let GuildFlightUpdate::Settled(outcome) = receiver.borrow().clone() {
                return outcome_to_result(&outcome);
            }
            if receiver.changed().await.is_err() {
                return Err(GuildListError::Failed(anyhow::anyhow!(
                    "guild list lookup ended before a result"
                )));
            }
        }
    }

    /// Capture real 429s, including responses whose bodies cannot be read.
    async fn read_response_body(
        &self,
        key: &str,
        route: &'static str,
        response: reqwest::Response,
    ) -> Result<Vec<u8>> {
        let status = response.status();
        if status != reqwest::StatusCode::TOO_MANY_REQUESTS {
            return Ok(response.bytes().await?.to_vec());
        }
        jmodguard::resources::count(
            if route == "/oauth2/token" {
                "oauth_429"
            } else {
                "discord_429"
            },
            1,
        );
        jmodguard::resources::count_labelled("discord_429_routes", route, 1);
        let (received, received_ms) = self.hold_for_body(key);
        let headers = response.headers().clone();
        let key = key.to_owned();
        let gate = std::sync::Arc::clone(&self.guild_list);
        let db = self
            .retry_db
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let writer = self
            .writer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        // Finish recording and logging the response even if its browser
        // request is dropped (including the member discovery time budget).
        use tracing::instrument::WithSubscriber as _;
        let retry_after = tokio::spawn(
            async move {
                let body = response
                    .json::<serde_json::Value>()
                    .await
                    .unwrap_or_default();
                let body_retry_after = body.get("retry_after").and_then(serde_json::Value::as_f64);
                let body_global = body.get("global").and_then(serde_json::Value::as_bool);
                let retry_header = header_retry_after(&headers);
                let reset_after = rate_limit_header(&headers, "x-ratelimit-reset-after");
                let global = limit_scope_is_global(&headers) || body_global.unwrap_or(false);
                // Discord's body can be more precise than the rounded header.
                // A bucket reset can describe a different window (for example,
                // when the 429 is global or shared).
                let retry_after = body_retry_after
                    .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
                    .or_else(|| retry_header.and_then(parse_retry_seconds))
                    .map(|seconds| retry_duration(seconds).unwrap_or(Duration::MAX));
                tracing::warn!(
                    route_key = route,
                    status = status.as_u16(),
                    retry_after = ?retry_header,
                    body_retry_after = ?body_retry_after,
                    rate_limit_bucket = ?rate_limit_header(&headers, "x-ratelimit-bucket"),
                    rate_limit_scope = ?rate_limit_header(&headers, "x-ratelimit-scope"),
                    rate_limit_global = ?rate_limit_header(&headers, "x-ratelimit-global"),
                    body_global = ?body_global,
                    global,
                    rate_limit_reset_after = ?reset_after,
                    "Discord rate limited webui authentication"
                );
                let durable = gate
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .record_429(&key, global, received, received_ms, retry_after);
                if durable && let Some(db) = db {
                    Self::persist_deadlines(&gate, db, writer).await;
                }
                let now = gate
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .now();
                retry_after
                    .unwrap_or(Duration::from_secs(1))
                    .saturating_sub(now.saturating_duration_since(received))
            }
            .with_current_subscriber(),
        )
        .await
        .context("discord rate limit observation failed")?;
        Err(DiscordRateLimit { retry_after }.into())
    }

    fn note_bucket_reset(&self, key: &str, headers: &reqwest::header::HeaderMap) {
        let Some(retry_after) = bucket_reset_after(headers) else {
            return;
        };
        let mut gate = self
            .guild_list
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // A depleted bucket can pace this process. Only explicit 429 waits
        // become durable or supersede a cooldown already in effect.
        if gate.remaining(key).is_none() {
            let until = cooldown_deadline(gate.now(), retry_after);
            gate.cooldowns
                .insert(key.to_owned(), RouteCooldown::BucketReset(until));
        }
    }

    pub(crate) fn restore_deadlines(&self, deadlines: std::collections::BTreeMap<String, i64>) {
        let mut gate = self
            .guild_list
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let now_ms = gate.now_ms();
        let now = gate.now();
        for (key, millis) in deadlines {
            if millis <= now_ms || millis == i64::MAX || !super::discord_retry::durable_key(&key) {
                continue;
            }
            let retry_after =
                Duration::from_millis(u64::try_from(millis - now_ms).unwrap_or(u64::MAX));
            gate.cooldowns.insert(
                key.clone(),
                RouteCooldown::Explicit429(cooldown_deadline(now, retry_after)),
            );
            gate.deadlines_ms.insert(key, millis);
        }
    }

    pub(crate) fn attach_writer(&self, link: jmodguard::control::WriterLink) {
        *self
            .writer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(link);
    }

    pub(crate) fn attach_retry_store(&self, db: crate::db::Db) {
        *self
            .retry_db
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(db);
    }

    async fn persist_deadlines(
        gate: &std::sync::Mutex<GuildListGate>,
        db: crate::db::Db,
        writer: Option<jmodguard::control::WriterLink>,
    ) {
        // The API pool bounds the write when the local database is busy.
        for _ in 0..4 {
            let snapshot = gate
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .durable_snapshot();
            let Ok(json) = serde_json::to_string(&snapshot.deadlines) else {
                return;
            };
            if json.len() > 8192 {
                tracing::warn!("discord retry deadline record is too large to store");
                return;
            }
            let stored = if db.is_read_only() {
                let Some(link) = &writer else {
                    tracing::warn!("discord retry deadline is waiting for the bot writer");
                    return;
                };
                link.submit(crate::db::ControlOp::StoreRetryDeadlines { json }, 0)
                    .await
                    .map(|reply| {
                        if matches!(
                            reply,
                            crate::db::ControlReply::Saved { .. }
                                | crate::db::ControlReply::Unchanged { .. }
                        ) {
                            DeadlinePersistence::Recorded
                        } else {
                            DeadlinePersistence::WaitingForWriter
                        }
                    })
            } else {
                super::discord_retry::store_deadlines(&db, json)
                    .await
                    .map(|_| DeadlinePersistence::Recorded)
            };
            match stored {
                Err(error) => {
                    tracing::warn!("failed to persist discord retry deadline: {error:#}");
                    return;
                }
                Ok(DeadlinePersistence::WaitingForWriter) => {
                    tracing::warn!("discord retry deadline is waiting for the bot writer");
                    return;
                }
                Ok(DeadlinePersistence::Recorded) => {}
            }
            let current = gate
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .generation;
            if current == snapshot.generation {
                return;
            }
        }
    }
}

#[derive(Clone)]
enum GuildFlightUpdate {
    Pending,
    Settled(std::sync::Arc<SharedGuildOutcome>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FlightProgress {
    Running,
    Finished,
}

enum FlightJoin {
    Lead(FlightGuard),
    Follow(tokio::sync::watch::Receiver<GuildFlightUpdate>),
}

struct FlightGuard {
    key: String,
    sender: GuildFlightSender,
    flights: std::sync::Arc<std::sync::Mutex<HashMap<String, GuildFlightSender>>>,
    progress: FlightProgress,
}

impl FlightGuard {
    fn finish(&mut self, outcome: &SharedGuildOutcome) {
        let _ = self
            .sender
            .send(GuildFlightUpdate::Settled(std::sync::Arc::new(
                outcome.clone(),
            )));
        self.progress = FlightProgress::Finished;
    }
}

impl Drop for FlightGuard {
    fn drop(&mut self) {
        if self.progress == FlightProgress::Running {
            let _ = self
                .sender
                .send(GuildFlightUpdate::Settled(std::sync::Arc::new(
                    SharedGuildOutcome::Failed("guild list lookup ended before a result".into()),
                )));
        }
        let mut flights = self
            .flights
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        flights.remove(&self.key);
    }
}

#[derive(Clone)]
enum SharedGuildOutcome {
    Ok(ObservedGuilds),
    Limited { retry_after: Duration, fresh: bool },
    Unauthorized,
    Failed(String),
}

fn shared_outcome(
    result: &std::result::Result<ObservedGuilds, GuildListError>,
) -> SharedGuildOutcome {
    match result {
        Ok(guilds) => SharedGuildOutcome::Ok(guilds.clone()),
        Err(error) => error_outcome(error),
    }
}

fn error_outcome(error: &GuildListError) -> SharedGuildOutcome {
    match error {
        GuildListError::RateLimited { retry_after, fresh } => SharedGuildOutcome::Limited {
            retry_after: *retry_after,
            fresh: *fresh,
        },
        GuildListError::Unauthorized => SharedGuildOutcome::Unauthorized,
        GuildListError::Failed(error) => SharedGuildOutcome::Failed(format!("{error:#}")),
    }
}

fn outcome_to_result(
    outcome: &SharedGuildOutcome,
) -> std::result::Result<ObservedGuilds, GuildListError> {
    match outcome {
        SharedGuildOutcome::Ok(guilds) => Ok(guilds.clone()),
        SharedGuildOutcome::Limited { retry_after, fresh } => Err(GuildListError::RateLimited {
            retry_after: *retry_after,
            fresh: *fresh,
        }),
        SharedGuildOutcome::Unauthorized => Err(GuildListError::Unauthorized),
        SharedGuildOutcome::Failed(message) => {
            Err(GuildListError::Failed(anyhow::anyhow!(message.clone())))
        }
    }
}

fn header_retry_after(headers: &reqwest::header::HeaderMap) -> Option<&str> {
    headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
}

fn limit_scope_is_global(headers: &reqwest::header::HeaderMap) -> bool {
    headers
        .get("x-ratelimit-scope")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.eq_ignore_ascii_case("global"))
        || headers
            .get("x-ratelimit-global")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value == "true" || value == "1")
}

fn rate_limit_header<'a>(headers: &'a reqwest::header::HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

fn bucket_reset_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    if rate_limit_header(headers, "x-ratelimit-remaining")?
        .trim()
        .parse::<u64>()
        .ok()?
        != 0
    {
        return None;
    }
    retry_duration(parse_retry_seconds(rate_limit_header(
        headers,
        "x-ratelimit-reset-after",
    )?)?)
}

fn retry_duration(seconds: f64) -> Option<Duration> {
    let duration = Duration::try_from_secs_f64(seconds).ok()?;
    // The same wait must fit both the monotonic clock and the durable UTC deadline.
    let wait_ms = i64::try_from(duration.as_millis()).ok()?;
    chrono::Utc::now().timestamp_millis().checked_add(wait_ms)?;
    Instant::now().checked_add(duration)?;
    Some(duration)
}

fn token_fingerprint(token: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    token.hash(&mut hasher);
    hasher.finish()
}

/// Parse the legacy wait used for token-server availability errors.
/// Prefer the longer of the two when both are present. Missing, zero, or
/// unparseable values still wait one second. The parsed wait is kept; only
/// adding it to the process clock can saturate, and that stays blocked.
pub(crate) fn discord_retry_after(header: Option<&str>, body: &[u8]) -> Duration {
    let from_header = header.and_then(parse_retry_seconds);
    let from_body = serde_json::from_slice::<serde_json::Value>(body)
        .ok()
        .and_then(|value| value.get("retry_after").and_then(|v| v.as_f64()))
        .filter(|seconds| seconds.is_finite() && *seconds >= 0.0);
    let seconds = match (from_header, from_body) {
        (Some(header), Some(body)) => header.max(body),
        (Some(header), None) => header,
        (None, Some(body)) => body,
        (None, None) => 1.0,
    };
    let millis = (seconds * 1000.0).ceil().max(1000.0);
    if !millis.is_finite() || millis >= u64::MAX as f64 {
        return Duration::MAX;
    }
    Duration::from_millis(millis as u64)
}

fn parse_retry_seconds(header: &str) -> Option<f64> {
    let seconds: f64 = header.trim().parse().ok()?;
    if seconds.is_finite() && seconds >= 0.0 {
        Some(seconds)
    } else {
        None
    }
}

/// Cursor for the next Discord `/users/@me/guilds` page, or `None` when the
/// current page is the last (`len < page_limit`, including empty).
///
/// Extracted so pagination termination is unit-tested without HTTP.
pub(crate) fn next_guilds_after_cursor(page: &[DiscordGuild], page_limit: usize) -> Option<String> {
    if page.len() < page_limit {
        None
    } else {
        page.last().map(|g| g.id.clone())
    }
}

impl OAuthClient {
    #[cfg(test)]
    pub(super) fn set_http_client_for_test(&mut self, http: reqwest::Client) {
        self.http = http;
    }

    pub(super) fn prune_cooldowns(&self) {
        let mut gate = self
            .guild_list
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let now = gate.now();
        gate.cooldowns
            .retain(|_, cooldown| match cooldown.deadline() {
                Cooldown::RestOfProcess | Cooldown::AwaitingBody => true,
                Cooldown::Until(until) => until > now,
            });
        if gate.cooldowns.capacity() > gate.cooldowns.len().saturating_mul(4).max(32) {
            gate.cooldowns.shrink_to_fit();
        }
        let now_ms = gate.now_ms();
        gate.deadlines_ms.retain(|_, millis| *millis > now_ms);
        if gate.deadlines_ms.capacity() > gate.deadlines_ms.len().saturating_mul(4).max(32) {
            gate.deadlines_ms.shrink_to_fit();
        }
    }

    pub fn from_config(cfg: &crate::config::ApiProcessConfig) -> Result<Self> {
        let http = http_client_builder()
            .user_agent("jModGuard (Discord dashboard)")
            .timeout(Duration::from_secs(15))
            .pool_max_idle_per_host(4)
            .pool_idle_timeout(Duration::from_secs(60))
            .build()
            .context("failed to build OAuth HTTP client")?;
        Ok(Self {
            client_id: cfg.web.oauth_client_id.clone(),
            client_secret: cfg.web.oauth_client_secret.clone(),
            redirect_uri: format!("{}/oauth/callback", cfg.web.base_url.trim_end_matches('/')),
            http,
            guild_list: std::sync::Arc::new(std::sync::Mutex::new(
                super::oauth::GuildListGate::new(),
            )),
            guild_flights: std::sync::Arc::new(std::sync::Mutex::new(
                std::collections::HashMap::new(),
            )),
            retry_db: std::sync::Mutex::new(None),
            writer: std::sync::Mutex::new(None),
            #[cfg(test)]
            guilds_endpoint: None,
            #[cfg(test)]
            token_endpoint: None,
            #[cfg(test)]
            me_endpoint: None,
            #[cfg(test)]
            member_endpoint: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guild_page_cursor_stops_on_short_page() {
        fn g(id: &str) -> DiscordGuild {
            DiscordGuild {
                id: id.into(),
                name: "n".into(),
                icon: None,
                owner: false,
                permissions: None,
            }
        }
        let full: Vec<_> = (0..200).map(|i| g(&i.to_string())).collect();
        assert_eq!(next_guilds_after_cursor(&full, 200).as_deref(), Some("199"));
        let short = vec![g("200"), g("201")];
        assert_eq!(next_guilds_after_cursor(&short, 200), None);
        assert_eq!(next_guilds_after_cursor(&[], 200), None);

        // Simulate two-page merge the way my_guilds does.
        let mut all = Vec::new();
        let mut after = next_guilds_after_cursor(&full, 200);
        all.extend(full);
        assert_eq!(after.as_deref(), Some("199"));
        let page2 = vec![g("200")];
        after = next_guilds_after_cursor(&page2, 200);
        all.extend(page2);
        assert!(after.is_none());
        assert_eq!(all.len(), 201);
        assert_eq!(all.last().unwrap().id, "200");
    }

    #[tokio::test(start_paused = true)]
    async fn discord_retry_after_honors_header_and_json_seconds() {
        // Eighth-seconds are exactly representable on the wire. Compute the
        // expected wait in integer milliseconds independently of the parser.
        let waits = [
            None,
            Some(0u32),
            Some(4),
            Some(8),
            Some(16),
            Some(36),
            Some(960),
            Some(720_000),
        ];
        for header in waits {
            for body in waits {
                let header_value = header.map(|n| (f64::from(n) / 8.0).to_string());
                let body_value =
                    serde_json::json!({"retry_after": body.map(|n| f64::from(n) / 8.0)});
                let expected_ms = header.into_iter().chain(body).max().unwrap_or(0).max(8) * 125;
                assert_eq!(
                    discord_retry_after(
                        header_value.as_deref(),
                        &serde_json::to_vec(&body_value).unwrap()
                    ),
                    Duration::from_millis(u64::from(expected_ms))
                );
            }
        }
        assert_eq!(discord_retry_after(None, b"{}"), Duration::from_secs(1));
        for invalid in ["-1", "NaN", "inf", "-inf"] {
            assert_eq!(
                discord_retry_after(Some(invalid), b"{}"),
                Duration::from_secs(1)
            );
        }
        for huge in [u64::MAX.to_string(), f64::MAX.to_string()] {
            assert_eq!(discord_retry_after(Some(&huge), b"{}"), Duration::MAX);
        }
        assert_eq!(
            discord_retry_after(None, br#"{"retry_after":1e308}"#),
            Duration::MAX
        );
        assert_eq!(
            discord_retry_after(None, br#"{"retry_after":-1}"#),
            Duration::from_secs(1)
        );
        assert_eq!(
            discord_retry_after(None, br#"{"retry_after":NaN}"#),
            Duration::from_secs(1)
        );
        assert_eq!(
            discord_retry_after(None, br#"{"retry_after":1e400}"#),
            Duration::from_secs(1)
        );
        let origin = tokio::time::Instant::now().into_std();
        assert!(matches!(
            cooldown_deadline(origin, Duration::MAX),
            Cooldown::RestOfProcess
        ));
        assert!(matches!(
            cooldown_deadline(origin, Duration::from_secs(90_000)),
            Cooldown::Until(_)
        ));
        assert_eq!(
            retry_after_header_secs(discord_retry_after(Some("4.2"), b"{}")),
            5
        );
    }

    #[tokio::test]
    async fn slow_guild_lookup_does_not_block_another_token() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let entered = std::sync::Arc::new(tokio::sync::Notify::new());
        let entered_handler = std::sync::Arc::clone(&entered);
        // The slow lookup stays at Discord until the fast one has finished.
        let (release_slow, slow_released) = tokio::sync::watch::channel(false);
        tokio::spawn(async move {
            let app = axum::Router::new().route(
                "/guilds",
                axum::routing::get(|headers: axum::http::HeaderMap| async move {
                    let slow = headers
                        .get("authorization")
                        .and_then(|value| value.to_str().ok())
                        .is_some_and(|value| value.ends_with("slow"));
                    if slow {
                        entered_handler.notify_one();
                        let mut released = slow_released.clone();
                        released.wait_for(|released| *released).await.unwrap();
                    }
                    axum::Json(serde_json::json!([{
                        "id": "1",
                        "name": "n",
                        "icon": null,
                        "owner": false,
                        "permissions": 32
                    }]))
                }),
            );
            axum::serve(listener, app).await.unwrap();
        });
        let client = std::sync::Arc::new(OAuthClient {
            client_id: String::new(),
            client_secret: String::new(),
            redirect_uri: String::new(),
            http: http_client_builder().build().unwrap(),
            guild_list: std::sync::Arc::new(std::sync::Mutex::new(GuildListGate::new())),
            guild_flights: std::sync::Arc::new(std::sync::Mutex::new(HashMap::new())),
            retry_db: std::sync::Mutex::new(None),
            writer: std::sync::Mutex::new(None),
            guilds_endpoint: Some(format!("http://{address}/guilds")),
            token_endpoint: None,
            me_endpoint: None,
            member_endpoint: None,
        });
        let slow_client = std::sync::Arc::clone(&client);
        let slow = tokio::spawn(async move { slow_client.my_guilds(1, "slow").await });
        tokio::time::timeout(Duration::from_secs(2), entered.notified())
            .await
            .expect("slow lookup did not reach Discord");
        tokio::time::timeout(Duration::from_millis(250), client.my_guilds(2, "fast"))
            .await
            .expect("fast lookup must not wait for the slow one")
            .unwrap();
        assert!(!slow.is_finished());
        release_slow.send(true).unwrap();
        slow.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn refreshed_token_for_the_same_user_does_not_bypass_cooldown() {
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let seen = std::sync::Arc::clone(&calls);
        tokio::spawn(async move {
            let app = axum::Router::new().route(
                "/guilds",
                axum::routing::get(move || {
                    let seen = std::sync::Arc::clone(&seen);
                    async move {
                        seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        (
                            axum::http::StatusCode::TOO_MANY_REQUESTS,
                            [("retry-after", "30")],
                            axum::Json(serde_json::json!({"retry_after": 30})),
                        )
                    }
                }),
            );
            axum::serve(listener, app).await.unwrap();
        });
        let client = OAuthClient {
            client_id: String::new(),
            client_secret: String::new(),
            redirect_uri: String::new(),
            http: http_client_builder().build().unwrap(),
            guild_list: std::sync::Arc::new(std::sync::Mutex::new(GuildListGate::new())),
            guild_flights: std::sync::Arc::new(std::sync::Mutex::new(HashMap::new())),
            retry_db: std::sync::Mutex::new(None),
            writer: std::sync::Mutex::new(None),
            guilds_endpoint: Some(format!("http://{address}/guilds")),
            token_endpoint: None,
            me_endpoint: None,
            member_endpoint: None,
        };
        let first = client.my_guilds(7, "old-token").await.unwrap_err();
        assert!(matches!(first, GuildListError::RateLimited { .. }));
        let second = client.my_guilds(7, "refreshed-token").await.unwrap_err();
        assert!(matches!(
            second,
            GuildListError::RateLimited { fresh: false, .. }
        ));
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        let other = client.my_guilds(8, "other-user").await.unwrap_err();
        assert!(matches!(other, GuildListError::RateLimited { .. }));
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn delayed_rate_limit_body_blocks_the_user_until_it_arrives() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let seen = std::sync::Arc::clone(&calls);
        // The body stays unsent until the test has checked the second lookup.
        let (release_body, body_released) = tokio::sync::watch::channel(false);
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let seen = std::sync::Arc::clone(&seen);
                let mut body_released = body_released.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let _ = socket.read(&mut buf).await;
                    seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    socket
                        .write_all(
                            b"HTTP/1.1 429 Too Many Requests\r\nretry-after: 1\r\ncontent-length: 18\r\nconnection: close\r\n\r\n",
                        )
                        .await
                        .unwrap();
                    let _ = body_released.wait_for(|released| *released).await;
                    let _ = socket.write_all(br#"{"retry_after":30}"#).await;
                });
            }
        });
        let client = std::sync::Arc::new(OAuthClient {
            client_id: String::new(),
            client_secret: String::new(),
            redirect_uri: String::new(),
            http: http_client_builder()
                .timeout(Duration::from_secs(10))
                .build()
                .unwrap(),
            guild_list: std::sync::Arc::new(std::sync::Mutex::new(GuildListGate::new())),
            guild_flights: std::sync::Arc::new(std::sync::Mutex::new(HashMap::new())),
            retry_db: std::sync::Mutex::new(None),
            writer: std::sync::Mutex::new(None),
            guilds_endpoint: Some(format!("http://{address}/guilds")),
            token_endpoint: None,
            me_endpoint: None,
            member_endpoint: None,
        });
        let received = client.freeze_test_time();
        let first_client = std::sync::Arc::clone(&client);
        let first = tokio::spawn(async move { first_client.my_guilds(9, "first").await });
        client
            .wait_for_429_headers("g:9", Duration::from_secs(2))
            .await;
        // Cross the header's one-second retry boundary while the body is still held.
        client.set_test_time(received + Duration::from_secs(2), TEST_RECEIVED_MS + 2_000);
        let second = client.my_guilds(9, "second").await.unwrap_err();
        assert!(matches!(second, GuildListError::RateLimited { .. }));
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(!first.is_finished());
        release_body.send(true).unwrap();
        assert!(matches!(
            first.await.unwrap(),
            Err(GuildListError::RateLimited { retry_after, fresh: true })
                if retry_after == Duration::from_secs(28)
        ));
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn token_debug_redacts_access_and_refresh() {
        let token = TokenResponse {
            access_token: "PRIVATE_ACCESS".into(),
            refresh_token: Some("PRIVATE_REFRESH".into()),
            expires_in: 3600,
            scope: Some("identify".into()),
        };
        let shown = format!("{token:?}");
        assert!(!shown.contains("PRIVATE_"));
        assert!(shown.contains("3600"));
        assert!(shown.contains("identify"));
    }

    #[tokio::test]
    async fn token_exchange_errors_do_not_echo_provider_body() {
        for (status, body, expected) in [
            (
                500,
                r#"{"error":"server_error","error_description":"PRIVATE_RESPONSE","access_token":"PRIVATE_TOKEN"}"#,
                "server_error",
            ),
            (500, r#"{"error":"PRIVATE_RESPONSE"}"#, "unknown_error"),
            (502, "<html>PRIVATE_RESPONSE</html>", "unknown_error"),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let app = axum::Router::new().route(
                    "/token",
                    axum::routing::post(move || async move {
                        (axum::http::StatusCode::from_u16(status).unwrap(), body)
                    }),
                );
                axum::serve(listener, app).await.unwrap();
            });
            let client = test_oauth(
                http_client_builder().build().unwrap(),
                None,
                Some(format!("http://{address}/token")),
                None,
            );
            let result = client.exchange_code("PRIVATE_CODE").await;
            server.abort();
            let _ = server.await;
            let error = result.unwrap_err();
            let diagnostic = format!("{error:#} {error:?}");
            assert!(diagnostic.contains(&status.to_string()));
            assert!(diagnostic.contains(expected));
            assert!(!diagnostic.contains("PRIVATE_"));
        }
    }

    fn test_oauth(
        http: reqwest::Client,
        guilds_endpoint: Option<String>,
        token_endpoint: Option<String>,
        me_endpoint: Option<String>,
    ) -> OAuthClient {
        OAuthClient {
            client_id: String::new(),
            client_secret: String::new(),
            redirect_uri: String::new(),
            http,
            guild_list: std::sync::Arc::new(std::sync::Mutex::new(GuildListGate::new())),
            guild_flights: std::sync::Arc::new(std::sync::Mutex::new(HashMap::new())),
            retry_db: std::sync::Mutex::new(None),
            writer: std::sync::Mutex::new(None),
            guilds_endpoint,
            token_endpoint,
            me_endpoint,
            member_endpoint: None,
        }
    }

    #[tokio::test]
    async fn concurrent_guild_lookups_share_one_success() {
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let seen = std::sync::Arc::clone(&calls);
        let entered = std::sync::Arc::new(tokio::sync::Notify::new());
        let entered_handler = std::sync::Arc::clone(&entered);
        // The leader's request stays at Discord until the follower has joined.
        let (release_lookup, lookup_released) = tokio::sync::watch::channel(false);
        tokio::spawn(async move {
            let app = axum::Router::new().route(
                "/guilds",
                axum::routing::get(move || {
                    let seen = std::sync::Arc::clone(&seen);
                    let entered = std::sync::Arc::clone(&entered_handler);
                    let mut released = lookup_released.clone();
                    async move {
                        seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        entered.notify_one();
                        let _ = released.wait_for(|released| *released).await;
                        axum::Json(serde_json::json!([{
                            "id": "1",
                            "name": "n",
                            "icon": null,
                            "owner": false,
                            "permissions": 32
                        }]))
                    }
                }),
            );
            axum::serve(listener, app).await.unwrap();
        });
        let client = std::sync::Arc::new(test_oauth(
            http_client_builder().build().unwrap(),
            Some(format!("http://{address}/guilds")),
            None,
            None,
        ));
        let left = std::sync::Arc::clone(&client);
        let first = tokio::spawn(async move { left.my_guilds(3, "one").await });
        tokio::time::timeout(Duration::from_secs(2), entered.notified())
            .await
            .expect("first lookup did not reach Discord");
        // One poll runs the follower up to its wait on the leader's flight.
        let mut second = std::pin::pin!(client.my_guilds(3, "one"));
        std::future::poll_fn(|cx| {
            assert!(
                second.as_mut().poll(cx).is_pending(),
                "the second lookup must wait for the first"
            );
            std::task::Poll::Ready(())
        })
        .await;
        release_lookup.send(true).unwrap();
        assert_eq!(first.await.unwrap().unwrap().len(), 1);
        assert_eq!(second.await.unwrap().len(), 1);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn identity_rate_limit_is_not_fetched_again() {
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let seen = std::sync::Arc::clone(&calls);
        tokio::spawn(async move {
            let app = axum::Router::new().route(
                "/me",
                axum::routing::get(move || {
                    let seen = std::sync::Arc::clone(&seen);
                    async move {
                        seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        (
                            axum::http::StatusCode::TOO_MANY_REQUESTS,
                            [("retry-after", "8")],
                            axum::Json(serde_json::json!({"retry_after": 8})),
                        )
                    }
                }),
            );
            axum::serve(listener, app).await.unwrap();
        });
        let client = test_oauth(
            http_client_builder().build().unwrap(),
            None,
            None,
            Some(format!("http://{address}/me")),
        );
        let first = client.me(4, "token").await.unwrap_err();
        assert!(first.downcast_ref::<DiscordRateLimit>().is_some());
        let second = client.me(4, "token").await.unwrap_err();
        assert!(second.downcast_ref::<DiscordRateLimit>().is_some());
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn token_rate_limit_is_not_exchanged_again() {
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let seen = std::sync::Arc::clone(&calls);
        tokio::spawn(async move {
            let app = axum::Router::new().route(
                "/token",
                axum::routing::post(move || {
                    let seen = std::sync::Arc::clone(&seen);
                    async move {
                        seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        (
                            axum::http::StatusCode::TOO_MANY_REQUESTS,
                            [("retry-after", "6")],
                            axum::Json(serde_json::json!({"retry_after": 6})),
                        )
                    }
                }),
            );
            axum::serve(listener, app).await.unwrap();
        });
        let client = test_oauth(
            http_client_builder().build().unwrap(),
            None,
            Some(format!("http://{address}/token")),
            None,
        );
        assert!(
            client
                .refresh(4, "one")
                .await
                .unwrap_err()
                .downcast_ref::<DiscordRateLimit>()
                .is_some()
        );
        assert!(
            client
                .refresh(4, "two")
                .await
                .unwrap_err()
                .downcast_ref::<DiscordRateLimit>()
                .is_some()
        );
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(
            client
                .refresh(5, "other-user")
                .await
                .unwrap_err()
                .is::<DiscordRateLimit>()
        );
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    fn guild_page(count: usize, first_id: u64) -> Vec<serde_json::Value> {
        (0..count)
            .map(|offset| {
                serde_json::json!({
                    "id": (first_id + offset as u64).to_string(),
                    "name": "n",
                    "icon": null,
                    "owner": false,
                    "permissions": 32
                })
            })
            .collect()
    }

    #[tokio::test]
    async fn spent_guild_bucket_does_not_request_the_next_page() {
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let seen = std::sync::Arc::clone(&calls);
        tokio::spawn(async move {
            let app = axum::Router::new().route(
                "/guilds",
                axum::routing::get(move || {
                    let seen = std::sync::Arc::clone(&seen);
                    async move {
                        let call = seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        if call == 0 {
                            (
                                [
                                    ("x-ratelimit-remaining", "0"),
                                    ("x-ratelimit-reset-after", "5"),
                                ],
                                axum::Json(guild_page(200, 1)),
                            )
                        } else {
                            (
                                [
                                    ("x-ratelimit-remaining", "1"),
                                    ("x-ratelimit-reset-after", "1"),
                                ],
                                axum::Json(guild_page(1, 201)),
                            )
                        }
                    }
                }),
            );
            axum::serve(listener, app).await.unwrap();
        });
        let client = test_oauth(
            http_client_builder().build().unwrap(),
            Some(format!("http://{address}/guilds")),
            None,
            None,
        );
        let error = client.my_guilds(11, "token").await.unwrap_err();
        assert!(
            matches!(error, GuildListError::RateLimited { fresh: false, .. }),
            "{error:?}"
        );
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn open_guild_bucket_still_fetches_the_next_page() {
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let seen = std::sync::Arc::clone(&calls);
        tokio::spawn(async move {
            let app = axum::Router::new().route(
                "/guilds",
                axum::routing::get(move || {
                    let seen = std::sync::Arc::clone(&seen);
                    async move {
                        let call = seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        if call == 0 {
                            (
                                [("x-ratelimit-remaining", "1")],
                                axum::Json(guild_page(200, 1)),
                            )
                        } else {
                            (
                                [("x-ratelimit-remaining", "1")],
                                axum::Json(guild_page(1, 201)),
                            )
                        }
                    }
                }),
            );
            axum::serve(listener, app).await.unwrap();
        });
        let client = test_oauth(
            http_client_builder().build().unwrap(),
            Some(format!("http://{address}/guilds")),
            None,
            None,
        );
        let guilds = client.my_guilds(12, "token").await.unwrap();
        assert_eq!(guilds.len(), 201);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn late_short_global_429_preserves_the_longer_deadline() {
        use crate::web::discord_retry::load_deadlines;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let path = std::env::temp_dir().join(format!(
            "discord_overlapping_429s_{:032x}.db",
            rand::random::<u128>()
        ));
        let db = crate::db::Db::open(&path, 2).unwrap();
        let loopback = (std::net::Ipv4Addr::LOCALHOST, 0);
        let guilds = tokio::net::TcpListener::bind(loopback).await.unwrap();
        let me = tokio::net::TcpListener::bind(loopback).await.unwrap();
        let client = std::sync::Arc::new(test_oauth(
            http_client_builder()
                .timeout(Duration::from_secs(5))
                .build()
                .unwrap(),
            Some(format!("http://{}/guilds", guilds.local_addr().unwrap())),
            None,
            Some(format!("http://{}/me", me.local_addr().unwrap())),
        ));
        client.attach_retry_store(db.clone());
        let origin = client.freeze_test_time();

        let (release_body, body_released) = tokio::sync::oneshot::channel();
        let guilds_server = tokio::spawn(async move {
            let (mut socket, _) = guilds.accept().await.unwrap();
            let mut request = [0; 2048];
            assert_ne!(socket.read(&mut request).await.unwrap(), 0);
            let body = br#"{"global":true,"retry_after":2}"#;
            let headers = format!(
                "HTTP/1.1 429 Too Many Requests\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            socket.write_all(headers.as_bytes()).await.unwrap();
            body_released.await.unwrap();
            socket.write_all(body).await.unwrap();
        });
        tokio::spawn(async move {
            let app = axum::Router::new().route(
                "/me",
                axum::routing::get(|| async {
                    (
                        axum::http::StatusCode::TOO_MANY_REQUESTS,
                        axum::Json(serde_json::json!({"global": true, "retry_after": 10})),
                    )
                }),
            );
            axum::serve(me, app).await.unwrap();
        });

        let guilds_client = std::sync::Arc::clone(&client);
        let short = tokio::spawn(async move { guilds_client.my_guilds(42, "token").await });
        client
            .wait_for_429_headers("g:42", Duration::from_secs(5))
            .await;
        client.set_test_time(origin + Duration::from_secs(1), TEST_RECEIVED_MS + 1_000);

        let long = client.me(42, "token").await.unwrap_err();
        let long_wait = long.downcast_ref::<DiscordRateLimit>().unwrap().retry_after;
        assert!(long_wait > Duration::from_secs(5));
        let long_deadline = load_deadlines(&db).unwrap()["global"];

        release_body.send(()).unwrap();
        assert!(matches!(
            short.await.unwrap(),
            Err(GuildListError::RateLimited { retry_after, fresh: true })
                if retry_after <= Duration::from_secs(2)
        ));
        guilds_server.await.unwrap();
        let remaining = client.route_remaining("global").unwrap();
        let reloaded = load_deadlines(&db).unwrap();
        let reloaded_deadline = reloaded["global"];
        let restarted = test_oauth(http_client_builder().build().unwrap(), None, None, None);
        restarted.set_test_time(origin + Duration::from_secs(1), TEST_RECEIVED_MS + 1_000);
        restarted.restore_deadlines(reloaded);
        let restored_wait = restarted.route_remaining("global").unwrap();

        drop(client);
        drop(db);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
        assert!(
            remaining > Duration::from_secs(5)
                && restored_wait > Duration::from_secs(5)
                && reloaded_deadline == long_deadline,
            "short 429 replaced the long deadline: in memory {remaining:?}, reloaded {restored_wait:?}, persisted {reloaded_deadline} vs {long_deadline}"
        );
    }

    #[test]
    fn scoped_explicit_429_replaces_bucket_hint_and_only_extends_another_429() {
        let client = test_oauth(http_client_builder().build().unwrap(), None, None, None);
        let received = client.freeze_test_time();
        let key = "g:42";
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("x-ratelimit-remaining", "0".parse().unwrap());
        headers.insert("x-ratelimit-reset-after", "30".parse().unwrap());
        client.note_bucket_reset(key, &headers);
        assert!(client.route_remaining(key).unwrap() > Duration::from_secs(20));

        let received_ms = TEST_RECEIVED_MS;
        let short = Duration::from_secs(2);
        let long = Duration::from_secs(10);
        let mut gate = client.guild_list.lock().unwrap();
        assert!(gate.deadlines_ms.is_empty());
        assert!(gate.record_429(key, false, received, received_ms, Some(short)));
        assert!(gate.remaining(key).unwrap() <= short);
        assert_eq!(gate.deadlines_ms[key], received_ms + 2_000);
        assert!(gate.record_429(key, false, received, received_ms, Some(long)));
        assert!(!gate.record_429(key, false, received, received_ms, Some(short)));
        assert!(gate.remaining(key).unwrap() > short);
        assert_eq!(gate.deadlines_ms[key], received_ms + 10_000);
        assert_eq!(gate.remaining("g:43"), None);
    }

    async fn truncated_429(path: &str) -> (std::sync::Arc<std::sync::atomic::AtomicUsize>, String) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let seen = std::sync::Arc::clone(&calls);
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let seen = std::sync::Arc::clone(&seen);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let _ = socket.read(&mut buf).await;
                    seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let _ = socket
                        .write_all(
                            b"HTTP/1.1 429 Too Many Requests\r\nretry-after: 30\r\ncontent-length: 20\r\nconnection: close\r\n\r\n",
                        )
                        .await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        (calls, format!("http://{address}{path}"))
    }

    #[tokio::test]
    async fn identity_rate_limit_without_a_body_is_not_fetched_again() {
        let (calls, endpoint) = truncated_429("/me").await;
        let client = test_oauth(
            http_client_builder().build().unwrap(),
            None,
            None,
            Some(endpoint),
        );
        assert!(
            client
                .me(4, "token")
                .await
                .unwrap_err()
                .downcast_ref::<DiscordRateLimit>()
                .is_some()
        );
        assert!(
            client
                .me(4, "token")
                .await
                .unwrap_err()
                .downcast_ref::<DiscordRateLimit>()
                .is_some()
        );
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn token_rate_limit_without_a_body_is_not_exchanged_again() {
        let (calls, endpoint) = truncated_429("/token").await;
        let client = test_oauth(
            http_client_builder().build().unwrap(),
            None,
            Some(endpoint),
            None,
        );
        assert!(
            client
                .refresh(4, "one")
                .await
                .unwrap_err()
                .downcast_ref::<DiscordRateLimit>()
                .is_some()
        );
        assert!(
            client
                .refresh(4, "two")
                .await
                .unwrap_err()
                .downcast_ref::<DiscordRateLimit>()
                .is_some()
        );
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn rejected_profile_headers_do_not_require_a_readable_body() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for status in [401, 403] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = [0; 4096];
                assert!(socket.read(&mut request).await.unwrap() > 0);
                // Deliberately truncate the advertised body after sending the status.
                socket.write_all(format!("HTTP/1.1 {status} Refused\r\ncontent-length: 20\r\nconnection: close\r\n\r\n").as_bytes()).await.unwrap();
            });
            let client = test_oauth(
                http_client_builder().build().unwrap(),
                None,
                None,
                Some(format!("http://{address}/me")),
            );
            let error = client.me(42, "fixture-token").await.unwrap_err();
            assert!(error.is::<DiscordUnauthorized>(), "{error:#}");
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn global_guild_limit_blocks_identity_lookup() {
        let guild_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let me_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let guild_seen = std::sync::Arc::clone(&guild_calls);
        let me_seen = std::sync::Arc::clone(&me_calls);
        tokio::spawn(async move {
            let app = axum::Router::new()
                .route(
                    "/guilds",
                    axum::routing::get(move || {
                        let guild_seen = std::sync::Arc::clone(&guild_seen);
                        async move {
                            guild_seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            (
                                axum::http::StatusCode::TOO_MANY_REQUESTS,
                                [("retry-after", "20"), ("x-ratelimit-scope", "global")],
                                axum::Json(serde_json::json!({"global": true, "retry_after": 20})),
                            )
                        }
                    }),
                )
                .route(
                    "/me",
                    axum::routing::get(move || {
                        let me_seen = std::sync::Arc::clone(&me_seen);
                        async move {
                            me_seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            axum::Json(serde_json::json!({
                                "id": "4",
                                "username": "n",
                                "global_name": null,
                                "avatar": null
                            }))
                        }
                    }),
                );
            axum::serve(listener, app).await.unwrap();
        });
        let client = test_oauth(
            http_client_builder().build().unwrap(),
            Some(format!("http://{address}/guilds")),
            None,
            Some(format!("http://{address}/me")),
        );
        let limited = client.my_guilds(4, "token").await.unwrap_err();
        assert!(matches!(
            limited,
            GuildListError::RateLimited { fresh: true, .. }
        ));
        assert!(
            client
                .me(4, "token")
                .await
                .unwrap_err()
                .downcast_ref::<DiscordRateLimit>()
                .is_some()
        );
        assert_eq!(guild_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(me_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[test]
    fn guild_permissions_accepts_integer_and_string() {
        // Discord actually returns an integer here (docs say string).
        let g: DiscordGuild = serde_json::from_str(
            r#"{"id":"1","name":"x","icon":null,"owner":false,"permissions":32}"#,
        )
        .unwrap();
        assert!(g.manage_permission(), "MANAGE_GUILD (32) set");
        let g: DiscordGuild = serde_json::from_str(
            r#"{"id":"1","name":"x","icon":null,"owner":false,"permissions":"32"}"#,
        )
        .unwrap();
        assert!(g.manage_permission(), "string form works too");
        let g: DiscordGuild = serde_json::from_str(
            r#"{"id":"1","name":"x","icon":null,"owner":false,"permissions":1}"#,
        )
        .unwrap();
        assert!(!g.manage_permission(), "no MANAGE_GUILD");
        let owner: DiscordGuild = serde_json::from_str(
            r#"{"id":"1","name":"x","icon":null,"owner":true,"permissions":0}"#,
        )
        .unwrap();
        assert!(owner.manage_permission(), "owner bypass");
        assert!(owner.administrator_permission());
        let admin: DiscordGuild = serde_json::from_str(
            r#"{"id":"1","name":"x","icon":null,"owner":false,"permissions":8}"#,
        )
        .unwrap();
        assert!(admin.administrator_permission());
        let manage_only: DiscordGuild = serde_json::from_str(
            r#"{"id":"1","name":"x","icon":null,"owner":false,"permissions":32}"#,
        )
        .unwrap();
        assert!(manage_only.manage_permission());
        assert!(!manage_only.administrator_permission());
    }

    #[test]
    fn ban_permission_is_not_implied_by_manage_guild() {
        let manage_only: DiscordGuild = serde_json::from_str(
            r#"{"id":"1","name":"x","icon":null,"owner":false,"permissions":32}"#,
        )
        .unwrap();
        assert!(manage_only.manage_permission());
        assert!(!manage_only.ban_members_permission());

        let ban: DiscordGuild = serde_json::from_str(
            r#"{"id":"1","name":"x","icon":null,"owner":false,"permissions":4}"#,
        )
        .unwrap();
        assert!(ban.ban_members_permission());
    }
}
