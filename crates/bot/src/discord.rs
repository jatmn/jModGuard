//! Shared Discord REST helpers.

mod guarded_delete;

#[cfg(test)]
pub(crate) use guarded_delete::with_delete_connect_hook;

use anyhow::{Context as _, Result, anyhow};
use parking_lot::Mutex;
use serenity::model::channel::Channel;
use serenity::model::id::ChannelId;
use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Ban Member with a seconds window, which Serenity's day-only helper cannot express.
/// Reuses its authentication, routing, rate limiter and error handling. No history reads.
pub(crate) async fn automod_ban(
    http: &serenity::http::Http,
    guild_id: serenity::model::id::GuildId,
    user_id: serenity::model::id::UserId,
    action: &crate::types::ActionDef,
    reason: &str,
    _attempt: crate::member_directory::BanAttemptToken,
) -> Result<(), Box<serenity::Error>> {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert("X-Audit-Log-Reason", audit_reason_header(reason));
    let request = serenity::http::Request::new(
        serenity::http::Route::GuildBan { guild_id, user_id },
        serenity::http::LightMethod::Put,
    )
    .headers(Some(headers))
    .body(Some(
        serde_json::json!({
            "delete_message_seconds": action.ban_delete_message_seconds()
        })
        .to_string()
        .into_bytes(),
    ));
    http.request(request).await.map(|_| ()).map_err(Box::new)
}

/// Ban Member with a day deletion window after [`crate::member_directory::begin_ban_attempt`].
pub(crate) async fn ban_with_reason(
    http: &serenity::http::Http,
    guild_id: serenity::model::id::GuildId,
    user_id: serenity::model::id::UserId,
    dmd: u8,
    reason: &str,
    _attempt: crate::member_directory::BanAttemptToken,
) -> Result<(), Box<serenity::Error>> {
    guild_id
        .ban_with_reason(http, user_id, dmd, reason)
        .await
        .map_err(Box::new)
}

fn audit_reason_header(reason: &str) -> reqwest::header::HeaderValue {
    // Match Serenity's audit reason encoding (percent-encoded UTF-8).
    let mut encoded = String::new();
    for byte in reason.bytes() {
        if byte.is_ascii_alphanumeric() {
            encoded.push(char::from(byte));
        } else {
            use std::fmt::Write;
            write!(encoded, "%{byte:02X}").expect("writing to a string");
        }
    }
    reqwest::header::HeaderValue::from_str(&encoded).expect("encoded audit reason is ASCII")
}

pub(crate) type OnGlobalRateLimitCallback = dyn Fn(crate::handlers::RateLimitWait) + Send + Sync;

#[cfg(test)]
pub(crate) fn ignore_global_rate_limit(_: crate::handlers::RateLimitWait) {}

#[cfg(test)]
pub(crate) fn member_sync_global_rate_limit_hook(
    app: std::sync::Arc<crate::state::BotState>,
) -> impl Fn(crate::handlers::RateLimitWait) + Send + Sync {
    move |wait| {
        crate::handlers::observe_member_sync_rate_limit_wait(&app, wait);
    }
}

/// Bounds every reconciliation REST attempt so one half-open Discord request
/// cannot stall durable work for every guild indefinitely.
pub const DISCORD_REST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

pub(crate) async fn before_dispatch_deadline<T>(
    deadline: tokio::time::Instant,
    work: impl Future<Output = T>,
) -> Option<T> {
    tokio::select! {
        biased;
        _ = tokio::time::sleep_until(deadline) => None,
        result = work => Some(result),
    }
}

pub(crate) enum DeleteDispatch {
    Unsent,
    Finished(serenity::Result<()>),
    Uncertain,
}

struct RouteQuota<'a> {
    bucket: Option<&'a tokio::sync::Mutex<serenity::http::Ratelimit>>,
    request: &'a serenity::http::Request<'static>,
    on_wait: &'a (dyn Fn(serenity::http::RatelimitInfo) + Send + Sync),
}

impl<'a> RouteQuota<'a> {
    async fn acquire(&self) -> Option<tokio::sync::MutexGuard<'a, serenity::http::Ratelimit>> {
        let mut held = self.bucket?.lock().await;
        // With a recorded reset and no slots left, Serenity can wait but
        // cannot debit a slot. Keep the lock until the request is sent.
        if held.remaining() == 0 && held.reset().is_some() {
            held.pre_hook(self.request, self.on_wait).await;
        }
        Some(held)
    }

    async fn charge(&self, held: Option<tokio::sync::MutexGuard<'a, serenity::http::Ratelimit>>) {
        // This branch of pre_hook runs synchronously. Exhausted buckets
        // have already waited in acquire and have no slot left to debit.
        if let Some(mut held) = held
            && (held.remaining() != 0 || held.reset().is_none())
        {
            held.pre_hook(self.request, self.on_wait).await;
        }
    }
}

/// Use Serenity's route buckets and validate admission at the first socket
/// write. Only an explicit rate-limit rejection may authorize another attempt.
pub(crate) async fn delete_before_dispatch_deadline<F: Future<Output = bool> + Send>(
    app: &Arc<crate::state::BotState>,
    http: &serenity::http::Http,
    route: serenity::http::Route<'static>,
    reason: &str,
    deadline: tokio::time::Instant,
    admit: impl Fn() -> bool + Sync,
    refresh: impl Fn() -> F + Sync,
) -> DeleteDispatch {
    use hyper1::header::{AUTHORIZATION, CONNECTION, HOST, USER_AGENT};
    use serenity::http::{LightMethod, RatelimitInfo, Request};

    let path = route.path();
    let url = http.proxy.as_ref().map_or_else(
        || path.to_string(),
        |proxy| path.replacen("https://discord.com", proxy.trim_end_matches('/'), 1),
    );
    let Ok(uri) = url.parse::<hyper1::Uri>() else {
        return DeleteDispatch::Unsent;
    };
    let (Some(host), Some(target)) = (uri.authority(), uri.path_and_query()) else {
        return DeleteDispatch::Unsent;
    };
    let rate_request = Request::new(route, LightMethod::Delete);
    let admit = || app.activation.may_record() && admit();
    let note_wait = |wait: crate::handlers::RateLimitWait| {
        note_rate_limit_wait_for_test();
        crate::resources::rate_limit_wait(
            &format!("{:?}", wait.method),
            &crate::handlers::redact_rate_limit_path(&wait.path),
            wait.global,
        );
        crate::handlers::observe_member_sync_rate_limit_wait(app, wait);
    };
    let on_wait = |wait: RatelimitInfo| {
        note_wait(crate::handlers::RateLimitWait {
            timeout: wait.timeout,
            method: wait.method,
            path: wait.path,
            global: wait.global,
        });
    };
    let bucket = http
        .ratelimiter
        .as_ref()
        .map(|ratelimiter| ratelimiter.routes());
    let bucket = if let Some(routes) = bucket {
        let key = route.ratelimiting_bucket();
        let Some(bucket) = before_dispatch_deadline(deadline, async {
            Arc::clone(routes.write().await.entry(key).or_default())
        })
        .await
        else {
            return DeleteDispatch::Unsent;
        };
        Some(bucket)
    } else {
        None
    };
    loop {
        let outbound = hyper1::Request::builder()
            .method(reqwest::Method::DELETE)
            .uri(target.as_str())
            .header(HOST, host.as_str())
            .header(CONNECTION, "close")
            .header(USER_AGENT, serenity::constants::USER_AGENT)
            .header(AUTHORIZATION, http.token())
            .header("X-Audit-Log-Reason", audit_reason_header(reason))
            .body(http_body_util::Empty::new());
        let Ok(outbound) = outbound else {
            return DeleteDispatch::Unsent;
        };
        let quota = RouteQuota {
            bucket: bucket.as_deref(),
            request: &rate_request,
            on_wait: &on_wait,
        };
        let receipt =
            match guarded_delete::send(&uri, outbound, deadline, &admit, &refresh, quota).await {
                Ok(receipt) => receipt,
                Err(guarded_delete::SendFailure::Unsent) => return DeleteDispatch::Unsent,
                Err(guarded_delete::SendFailure::Uncertain) => return DeleteDispatch::Uncertain,
            };

        if let Some(bucket) = &bucket {
            if receipt.headers.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
                let retry = if receipt.headers.headers().contains_key("x-ratelimit-global") {
                    if let Some(timeout) = discord_retry_after(&receipt.headers) {
                        note_wait(crate::handlers::RateLimitWait {
                            timeout,
                            method: LightMethod::Delete,
                            path: path.to_string(),
                            global: true,
                        });
                        before_dispatch_deadline(deadline, tokio::time::sleep(timeout))
                            .await
                            .is_some()
                    } else {
                        false
                    }
                } else {
                    matches!(
                        before_dispatch_deadline(deadline, async {
                            bucket
                                .lock()
                                .await
                                .post_hook(&receipt.headers, &rate_request, &on_wait, false)
                                .await
                        })
                        .await,
                        Some(Ok(true))
                    )
                };
                if retry {
                    continue;
                }
            } else {
                settle_delete_quota(
                    Arc::clone(bucket),
                    rate_request.clone(),
                    receipt.headers,
                    receipt.response_deadline,
                )
                .await;
            }
        }

        return DeleteDispatch::Finished(receipt.result);
    }
}

async fn settle_delete_quota(
    bucket: Arc<tokio::sync::Mutex<serenity::http::Ratelimit>>,
    request: serenity::http::Request<'static>,
    headers: reqwest::Response,
    deadline: tokio::time::Instant,
) {
    // Queue the quota update before the next admission can miss this receipt.
    // Keep that position even if the caller has to return the confirmed result
    // before bookkeeping can finish. Non-429 post_hook never waits on a reset.
    note_rate_limit_wait_for_test();
    let mut update = Box::pin(async move {
        let mut held = bucket.lock().await;
        let _ = held.post_hook(&headers, &request, &|_| {}, false).await;
    });
    if tokio::time::timeout_at(deadline, update.as_mut())
        .await
        .is_err()
    {
        tokio::spawn(update);
    }
}

fn discord_retry_after(response: &reqwest::Response) -> Option<Duration> {
    let seconds = response
        .headers()
        .get("retry-after")?
        .to_str()
        .ok()?
        .parse()
        .ok()?;
    Duration::try_from_secs_f64(seconds).ok()
}

/// Outcome of a Discord call raced against writer cutoff.
pub(crate) enum DiscordCall<T> {
    Finished(T),
    Cancelled,
}

/// Cancel the Discord future if cutoff wins. The waiter is registered inside
/// `until_cutoff` before the flag is observed, so a cutoff between the flag
/// read and the wait is not missed. Dropping `call` is the cancellation.
pub(crate) async fn race_discord_call<F>(
    activation: &crate::activation::Activation,
    call: F,
) -> DiscordCall<F::Output>
where
    F: std::future::Future,
{
    tokio::pin!(call);
    tokio::select! {
        biased;
        _ = activation.until_cutoff() => DiscordCall::Cancelled,
        value = &mut call => DiscordCall::Finished(value),
    }
}

#[cfg(test)]
tokio::task_local! {
    static ON_RATE_LIMIT_WAIT: std::sync::Arc<dyn Fn() + Send + Sync>;
}

#[cfg(test)]
pub(crate) async fn with_rate_limit_wait_hook<F, T>(
    hook: std::sync::Arc<dyn Fn() + Send + Sync>,
    future: F,
) -> T
where
    F: std::future::Future<Output = T>,
{
    ON_RATE_LIMIT_WAIT.scope(hook, future).await
}

fn note_rate_limit_wait_for_test() {
    #[cfg(test)]
    {
        let _ = ON_RATE_LIMIT_WAIT.try_with(|hook| hook());
    }
}

fn log_delivery_client() -> &'static reqwest::Client {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .pool_max_idle_per_host(4)
            .pool_idle_timeout(Duration::from_secs(60))
            .use_rustls_tls()
            .build()
            .expect("log delivery client")
    })
}

/// What is known about the most recent HTTP attempt. This lives with the
/// pending incident so cancellation can inspect it after dropping the send.
#[derive(Default, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LogDispatch {
    #[default]
    Pending,
    RateLimited(tokio::time::Instant),
    MayHaveSent,
    Rejected,
}

impl LogDispatch {
    pub(crate) fn observe_status(&mut self, status: u16) {
        match status {
            429 if !matches!(self, Self::RateLimited(_)) => *self = Self::Pending,
            400..=499 if status != 408 && status != 429 => *self = Self::Rejected,
            _ => {}
        }
    }
}

/// The journal fence follows the actual transport attempt, including retries
/// after 429. A replacement bot may recover only work definitely not dispatched.
pub(crate) struct LogAttempt<'a> {
    pub status: &'a mut LogDispatch,
    journal: Option<(&'a crate::db::Db, crate::db::CleanupJournalKey<'a>)>,
    system_destination: Option<(&'a crate::db::Db, &'a crate::db::SystemLogDestination)>,
    claim: Option<crate::db::CleanupDispatchClaim>,
    pub previous_part_sent: bool,
}

impl<'a> LogAttempt<'a> {
    pub fn new(
        status: &'a mut LogDispatch,
        journal: Option<(&'a crate::db::Db, crate::db::CleanupJournalKey<'a>)>,
    ) -> Self {
        Self {
            status,
            journal,
            system_destination: None,
            claim: None,
            previous_part_sent: false,
        }
    }

    pub fn system(
        status: &'a mut LogDispatch,
        db: &'a crate::db::Db,
        destination: &'a crate::db::SystemLogDestination,
    ) -> Self {
        Self {
            system_destination: Some((db, destination)),
            ..Self::new(status, None)
        }
    }

    pub async fn ensure_current_enrollment(&self) -> Result<()> {
        if let Some((db, key)) = self.journal {
            crate::db::ensure_cleanup_enrollment(
                db,
                key.guild_id,
                key.enrollment_id.map(str::to_owned),
            )
            .await?;
        }
        Ok(())
    }

    pub async fn before_send(&mut self) -> Result<bool> {
        if let Some((db, destination)) = self.system_destination
            && crate::db::approved_system_log_destination(db, destination.guild_id)
                .await?
                .as_ref()
                != Some(destination)
        {
            return Ok(false);
        }
        if let Some((db, key)) = self.journal {
            if key.messages.is_empty() {
                self.ensure_current_enrollment().await?;
            } else if self.previous_part_sent {
                self.claim
                    .as_ref()
                    .context("cleanup bulk send has no dispatch claim")?
                    .verify_armed()
                    .await?;
            } else {
                let claim = crate::db::CleanupDispatchClaim::reserve(db, key).await?;
                claim.arm_for_send().await?;
                self.claim = Some(claim);
            }
        }
        *self.status = LogDispatch::MayHaveSent;
        Ok(true)
    }

    pub async fn reset_journal_if_unsent(&mut self) -> Result<()> {
        if !self.previous_part_sent
            && *self.status != LogDispatch::MayHaveSent
            && let Some(claim) = self.claim.as_ref()
        {
            claim.release().await?;
            self.claim = None;
        }
        Ok(())
    }
}

/// Send one log message after the shared route rate-limit wait.
///
/// `still_current` runs again after every wait and before the HTTP request.
/// `Ok(false)` means the notice was dropped before that request was written.
pub(crate) async fn send_discord_log_after_rate_limit(
    http: &serenity::http::Http,
    channel: ChannelId,
    message: serenity::builder::CreateMessage,
    attachment: Option<serenity::builder::CreateAttachment>,
    still_current: &(dyn Fn() -> bool + Sync),
    on_global_rate_limit: &OnGlobalRateLimitCallback,
    mut attempt: Option<&mut LogAttempt<'_>>,
) -> Result<bool> {
    let ratelimiter = http.ratelimiter.as_ref();
    if ratelimiter.is_none() && attempt.is_none() && attachment.is_none() {
        if !still_current() {
            return Ok(false);
        }
        channel.send_message(http, message).await?;
        return Ok(true);
    }

    let message = match &attachment {
        Some(file) => message.add_file(file.clone()),
        None => message,
    };
    let payload =
        serde_json::to_string(&message).map_err(|_| anyhow!("discord log delivery failed"))?;
    let message_route = serenity::http::Route::ChannelMessages {
        channel_id: channel,
    };
    let request = serenity::http::Request::new(message_route, serenity::http::LightMethod::Post);
    let mut path = message_route.path().into_owned();
    if let Some(proxy) = http.proxy.as_deref() {
        path = path.replace("https://discord.com", proxy.trim_end_matches('/'));
    }
    let bucket_key = request.route_ref().ratelimiting_bucket();
    let on_wait = |_: serenity::http::RatelimitInfo| note_rate_limit_wait_for_test();
    let token = reqwest::header::HeaderValue::from_str(http.token())
        .map_err(|_| anyhow!("discord log delivery failed"))?;
    let client = log_delivery_client();

    if !still_current() {
        return Ok(false);
    }
    // This path bypasses Serenity's request span. Count the logical send once.
    jmodguard::resources::count("discord_rest", 1);
    loop {
        let bucket = if let Some(ratelimiter) = ratelimiter {
            let routes = ratelimiter.routes();
            let bucket = std::sync::Arc::clone(routes.write().await.entry(bucket_key).or_default());
            bucket.lock().await.pre_hook(&request, &on_wait).await;
            Some(bucket)
        } else {
            None
        };
        // Recheck after admission, before building and handing off the POST.
        if !still_current() {
            return Ok(false);
        }
        let post = client
            .post(&path)
            .header(reqwest::header::USER_AGENT, serenity::constants::USER_AGENT)
            .header(reqwest::header::AUTHORIZATION, &token);
        let post = match &attachment {
            Some(file) => post.multipart(
                reqwest::multipart::Form::new()
                    .text("payload_json", payload.clone())
                    .part(
                        "files[0]",
                        reqwest::multipart::Part::bytes(file.data.clone())
                            .file_name(file.filename.clone()),
                    ),
            ),
            None => post
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(payload.clone()),
        };
        let post = post
            .build()
            .map_err(|_| anyhow!("discord log delivery failed"))?;
        if let Some(attempt) = attempt.as_deref_mut()
            && !attempt.before_send().await?
        {
            return Ok(false);
        }
        let response = match client.execute(post).await {
            Ok(response) => response,
            Err(error) => {
                if error.is_connect()
                    && let Some(attempt) = attempt.as_deref_mut()
                {
                    *attempt.status = LogDispatch::Pending;
                    attempt.reset_journal_if_unsent().await?;
                }
                return Err(anyhow!("discord log delivery failed"));
            }
        };
        // A rejected 429 is settled before post_hook can wait for another attempt.
        let rate_limited = response.status() == reqwest::StatusCode::TOO_MANY_REQUESTS;
        let retry_after = rate_limited
            .then(|| discord_retry_after(&response))
            .flatten();
        if let Some(attempt) = attempt.as_deref_mut() {
            attempt.status.observe_status(response.status().as_u16());
            if let Some(until) =
                retry_after.and_then(|delay| tokio::time::Instant::now().checked_add(delay))
            {
                *attempt.status = LogDispatch::RateLimited(until);
            }
            if rate_limited || *attempt.status == LogDispatch::Rejected {
                attempt.reset_journal_if_unsent().await?;
            }
        }
        if ratelimiter.is_some()
            && rate_limited
            && response.headers().contains_key("x-ratelimit-global")
        {
            let Some(retry_after) = retry_after else {
                return Err(anyhow!(
                    "discord log delivery failed ({})",
                    response.status().as_u16()
                ));
            };
            on_global_rate_limit(crate::handlers::RateLimitWait {
                timeout: retry_after,
                method: serenity::http::LightMethod::Post,
                path: message_route.path().to_string(),
                global: true,
            });
            note_rate_limit_wait_for_test();
            tokio::time::sleep(retry_after).await;
            if !still_current() {
                return Ok(false);
            }
            continue;
        }
        if let Some(bucket) = bucket
            && bucket
                .lock()
                .await
                .post_hook(&response, &request, &on_wait, false)
                .await
                .map_err(|_| anyhow!("discord log delivery failed"))?
        {
            if !still_current() {
                return Ok(false);
            }
            continue;
        }
        if response.status().is_success() {
            return Ok(true);
        }
        let error = serenity::Error::Http(serenity::http::HttpError::UnsuccessfulRequest(
            serenity::http::ErrorResponse::from_response(response, reqwest::Method::POST).await,
        ));
        return Err(error.into());
    }
}

/// A non-4xx error so [`crate::cases::classify_discord`] reports [`crate::db::guild_data::CaseOutcome::Uncertain`].
pub(crate) fn cutoff_discord_error() -> serenity::Error {
    serenity::Error::Io(std::io::Error::new(
        std::io::ErrorKind::Interrupted,
        "cutoff",
    ))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryClass {
    Unauthorized,
    Permanent,
    Transient,
}

pub fn classify_retry(error: &serenity::Error) -> RetryClass {
    if let Some((status, code)) = http_error_response(error) {
        return classify_retry_response(status, code);
    }
    match classify_nickname_failure(error).0 {
        NicknameFailureClass::Transient => RetryClass::Transient,
        _ => RetryClass::Permanent,
    }
}

/// Provider fields for structured diagnostics, without parsing error text.
pub fn http_error_response(error: &serenity::Error) -> Option<(u16, isize)> {
    if let serenity::Error::Http(serenity::http::HttpError::UnsuccessfulRequest(response)) = error {
        Some((response.status_code.as_u16(), response.error.code))
    } else {
        None
    }
}

/// Only use at already-fatal process boundaries. Serenity maps gateway close
/// 4004 to InvalidAuthentication; HTTP 401 is the startup discovery equivalent.
pub fn fatal_auth_exit_code(error: &serenity::Error) -> Option<i32> {
    (classify_retry(error) == RetryClass::Unauthorized
        || matches!(
            error,
            serenity::Error::Gateway(serenity::gateway::GatewayError::InvalidAuthentication)
        ))
    .then_some(jmodguard::launcher_child::DISCORD_TOKEN_REJECTED_EXIT_CODE)
}

pub fn classify_retry_error(error: &anyhow::Error) -> RetryClass {
    error
        .downcast_ref::<serenity::Error>()
        .map_or(RetryClass::Transient, classify_retry)
}

pub(crate) fn classify_retry_response(status: u16, code: isize) -> RetryClass {
    match status {
        401 => RetryClass::Unauthorized,
        _ if code == 50001 => RetryClass::Permanent,
        408 | 429 | 500..=599 => RetryClass::Transient,
        _ => RetryClass::Permanent,
    }
}

/// How long a definite 403/404 (or similar permanent REST rejection) is remembered
/// before another attempt is allowed without a config or role change.
pub(crate) const REMEMBERED_REST_TARGET_TTL: Duration = Duration::from_secs(30 * 60);
const MAX_REMEMBERED_REST_TARGETS: usize = 4096;

/// A Discord REST destination that may be skipped after a permanent failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum DiscordRestTarget {
    GuildChannel {
        guild: u64,
        channel: u64,
    },
    AutomodDelete {
        guild: u64,
        channel: u64,
    },
    AutomodMember {
        guild: u64,
        user: u64,
        action: AutomodRestAction,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum AutomodRestAction {
    Delete,
    Timeout,
    Kick,
    Ban,
}

impl AutomodRestAction {
    pub(crate) fn from_action(action: &str) -> Option<Self> {
        match action {
            "delete" => Some(Self::Delete),
            "timeout" => Some(Self::Timeout),
            "kick" => Some(Self::Kick),
            "ban" => Some(Self::Ban),
            _ => None,
        }
    }
}

impl DiscordRestTarget {
    pub(crate) fn guild_id(self) -> u64 {
        match self {
            DiscordRestTarget::GuildChannel { guild, .. }
            | DiscordRestTarget::AutomodDelete { guild, .. }
            | DiscordRestTarget::AutomodMember { guild, .. } => guild,
        }
    }
}

/// Recovery invalidation captured before an outbound Discord call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RecoveryEpoch {
    global: u64,
    guild: u64,
    member: u64,
}

#[derive(Clone, Copy)]
struct RecoverySlot {
    generation: u64,
    touched: Instant,
}

#[derive(Default)]
struct RememberedDiscordState {
    expires: HashMap<DiscordRestTarget, Instant>,
    global_recovery: u64,
    // Unique guild recovery generations. Never reset on clear_all.
    guild_generation: u64,
    // Floor for a guild whose slot was reclaimed. Missing means that guild has
    // no floor of its own. Capped with the slot map; evicting an entry folds it
    // into `guild_generation_floor` so that guild cannot fall back to 0.
    guild_reclaimed_floor: HashMap<u64, u64>,
    // Fallback for a guild with no slot and no per-guild floor. Stays 0 until a
    // per-guild floor entry is evicted. Ordinary clears leave other guilds alone.
    guild_generation_floor: u64,
    guild_recovery: HashMap<u64, RecoverySlot>,
    member_moderation_recovery: HashMap<(u64, u64), RecoverySlot>,
}

/// Process-local memory of permanent Discord REST rejections (invalid-request budget).
pub(crate) struct RememberedDiscordTargets {
    state: Mutex<RememberedDiscordState>,
    /// Monotonic member generation assigned on role recovery; never reset.
    member_moderation_generation: AtomicU64,
    /// Lower bound for members without a slot; raised when slots expire or are evicted.
    member_moderation_generation_floor: AtomicU64,
}

impl Default for RememberedDiscordTargets {
    fn default() -> Self {
        Self {
            state: Mutex::new(RememberedDiscordState::default()),
            member_moderation_generation: AtomicU64::new(0),
            member_moderation_generation_floor: AtomicU64::new(0),
        }
    }
}

impl RememberedDiscordTargets {
    fn raise_member_generation_floor(&self, generation: u64) {
        self.member_moderation_generation_floor
            .fetch_max(generation, Ordering::SeqCst);
        self.member_moderation_generation_floor.fetch_max(
            self.member_moderation_generation.load(Ordering::SeqCst),
            Ordering::SeqCst,
        );
    }

    fn recovery_epoch_matches(
        &self,
        state: &RememberedDiscordState,
        target: DiscordRestTarget,
        epoch: RecoveryEpoch,
    ) -> bool {
        let guild = target.guild_id();
        if state.global_recovery != epoch.global
            || Self::guild_generation(state, guild) != epoch.guild
        {
            return false;
        }
        match target {
            DiscordRestTarget::AutomodMember {
                guild: g,
                user: u,
                action:
                    AutomodRestAction::Kick | AutomodRestAction::Ban | AutomodRestAction::Timeout,
            } => self.member_moderation_generation(state, g, u) == epoch.member,
            _ => true,
        }
    }

    fn guild_generation(state: &RememberedDiscordState, guild: u64) -> u64 {
        if let Some(slot) = state.guild_recovery.get(&guild) {
            return slot.generation;
        }
        state
            .guild_reclaimed_floor
            .get(&guild)
            .copied()
            .unwrap_or(state.guild_generation_floor)
    }

    fn member_moderation_generation(
        &self,
        state: &RememberedDiscordState,
        guild: u64,
        user: u64,
    ) -> u64 {
        state
            .member_moderation_recovery
            .get(&(guild, user))
            .map(|slot| slot.generation)
            .unwrap_or_else(|| {
                self.member_moderation_generation_floor
                    .load(Ordering::SeqCst)
            })
    }

    fn prune_recovery_metadata(&self, state: &mut RememberedDiscordState, now: Instant) {
        let expired_guilds: Vec<(u64, u64)> = state
            .guild_recovery
            .iter()
            .filter(|(_, slot)| slot.touched + REMEMBERED_REST_TARGET_TTL <= now)
            .map(|(guild, slot)| (*guild, slot.generation))
            .collect();
        for (guild, generation) in expired_guilds {
            state.guild_recovery.remove(&guild);
            Self::remember_reclaimed_guild_floor(state, guild, generation);
        }
        let expired_members: Vec<_> = state
            .member_moderation_recovery
            .iter()
            .filter(|(_, slot)| slot.touched + REMEMBERED_REST_TARGET_TTL <= now)
            .map(|(_, slot)| slot.generation)
            .collect();
        for generation in expired_members {
            self.raise_member_generation_floor(generation);
        }
        state
            .member_moderation_recovery
            .retain(|_, slot| slot.touched + REMEMBERED_REST_TARGET_TTL > now);
    }

    fn remember_reclaimed_guild_floor(
        state: &mut RememberedDiscordState,
        guild: u64,
        generation: u64,
    ) {
        if let Some(floor) = state.guild_reclaimed_floor.get_mut(&guild) {
            *floor = (*floor).max(generation);
            return;
        }
        if state.guild_reclaimed_floor.len() >= MAX_REMEMBERED_REST_TARGETS {
            let victim = state
                .guild_reclaimed_floor
                .iter()
                .min_by_key(|(_, floor)| *floor)
                .map(|(guild, _)| *guild);
            if let Some(victim) = victim
                && let Some(old) = state.guild_reclaimed_floor.remove(&victim)
            {
                state.guild_generation_floor = state.guild_generation_floor.max(old);
            }
        }
        state.guild_reclaimed_floor.insert(guild, generation);
    }

    fn evict_oldest_guild_slot(state: &mut RememberedDiscordState) {
        let key = state
            .guild_recovery
            .iter()
            .min_by_key(|(_, slot)| slot.touched)
            .map(|(key, _)| *key);
        if let Some(key) = key
            && let Some(slot) = state.guild_recovery.remove(&key)
        {
            Self::remember_reclaimed_guild_floor(state, key, slot.generation);
        }
    }

    fn evict_oldest_member_recovery_slot(&self, state: &mut RememberedDiscordState) {
        let key = state
            .member_moderation_recovery
            .iter()
            .min_by_key(|(_, slot)| slot.touched)
            .map(|(key, _)| *key);
        if let Some(key) = key
            && let Some(slot) = state.member_moderation_recovery.remove(&key)
        {
            self.raise_member_generation_floor(slot.generation);
        }
    }

    fn insert_guild_recovery_slot(
        state: &mut RememberedDiscordState,
        guild: u64,
        generation: u64,
        now: Instant,
    ) {
        state.guild_reclaimed_floor.remove(&guild);
        if state.guild_recovery.len() >= MAX_REMEMBERED_REST_TARGETS
            && !state.guild_recovery.contains_key(&guild)
        {
            Self::evict_oldest_guild_slot(state);
        }
        state.guild_recovery.insert(
            guild,
            RecoverySlot {
                generation,
                touched: now,
            },
        );
    }

    fn insert_member_recovery_slot(
        &self,
        state: &mut RememberedDiscordState,
        guild: u64,
        user: u64,
        generation: u64,
        now: Instant,
    ) {
        let key = (guild, user);
        if state.member_moderation_recovery.len() >= MAX_REMEMBERED_REST_TARGETS
            && !state.member_moderation_recovery.contains_key(&key)
        {
            self.evict_oldest_member_recovery_slot(state);
        }
        state.member_moderation_recovery.insert(
            key,
            RecoverySlot {
                generation,
                touched: now,
            },
        );
    }

    fn bump_guild_recovery(&self, state: &mut RememberedDiscordState, guild: u64, now: Instant) {
        self.prune_recovery_metadata(state, now);
        state.guild_generation += 1;
        let generation = state.guild_generation;
        Self::insert_guild_recovery_slot(state, guild, generation, now);
    }

    fn bump_member_moderation_recovery(
        &self,
        state: &mut RememberedDiscordState,
        guild: u64,
        user: u64,
        now: Instant,
    ) {
        self.prune_recovery_metadata(state, now);
        let next = self
            .member_moderation_generation
            .fetch_add(1, Ordering::SeqCst)
            + 1;
        self.raise_member_generation_floor(next);
        self.insert_member_recovery_slot(state, guild, user, next, now);
    }

    fn touch_member_moderation_slot(
        &self,
        state: &mut RememberedDiscordState,
        guild: u64,
        user: u64,
        now: Instant,
    ) {
        self.prune_recovery_metadata(state, now);
        let key = (guild, user);
        if let Some(slot) = state.member_moderation_recovery.get_mut(&key) {
            slot.touched = now;
            return;
        }
        let generation = self
            .member_moderation_generation_floor
            .load(Ordering::SeqCst);
        self.insert_member_recovery_slot(state, guild, user, generation, now);
    }

    pub(crate) fn prune_now(&self) {
        let now = Instant::now();
        let mut state = self.state.lock();
        self.prune_recovery_metadata(&mut state, now);
        state.expires.retain(|_, until| *until > now);
        if state.expires.capacity() > state.expires.len().saturating_mul(4).max(64) {
            state.expires.shrink_to_fit();
        }
        if state.guild_recovery.capacity() > state.guild_recovery.len().saturating_mul(4).max(64) {
            state.guild_recovery.shrink_to_fit();
        }
        if state.member_moderation_recovery.capacity()
            > state
                .member_moderation_recovery
                .len()
                .saturating_mul(4)
                .max(64)
        {
            state.member_moderation_recovery.shrink_to_fit();
        }
    }

    fn insert_permanent(
        &self,
        state: &mut RememberedDiscordState,
        target: DiscordRestTarget,
        now: Instant,
    ) {
        self.prune_recovery_metadata(state, now);
        state.expires.retain(|_, until| *until > now);
        if state.expires.len() >= MAX_REMEMBERED_REST_TARGETS
            && !state.expires.contains_key(&target)
            && let Some(oldest) = state
                .expires
                .iter()
                .min_by_key(|(_, until)| *until)
                .map(|(k, _)| *k)
        {
            state.expires.remove(&oldest);
        }
        state
            .expires
            .insert(target, now + REMEMBERED_REST_TARGET_TTL);
        if let DiscordRestTarget::AutomodMember {
            guild,
            user,
            action: AutomodRestAction::Kick | AutomodRestAction::Ban | AutomodRestAction::Timeout,
        } = target
        {
            self.touch_member_moderation_slot(state, guild, user, now);
        }
    }

    pub(crate) fn try_remember_permanent(
        &self,
        since: RecoveryEpoch,
        target: DiscordRestTarget,
        now: Instant,
    ) -> bool {
        let mut state = self.state.lock();
        if !self.recovery_epoch_matches(&state, target, since) {
            return false;
        }
        self.insert_permanent(&mut state, target, now);
        true
    }

    pub(crate) fn capture_recovery_epoch(&self, target: DiscordRestTarget) -> RecoveryEpoch {
        let guild = target.guild_id();
        let state = self.state.lock();
        let member = match target {
            DiscordRestTarget::AutomodMember {
                guild: g,
                user: u,
                action:
                    AutomodRestAction::Kick | AutomodRestAction::Ban | AutomodRestAction::Timeout,
            } => self.member_moderation_generation(&state, g, u),
            _ => 0,
        };
        RecoveryEpoch {
            global: state.global_recovery,
            guild: Self::guild_generation(&state, guild),
            member,
        }
    }

    pub(crate) fn blocked(&self, target: DiscordRestTarget, now: Instant) -> bool {
        let mut state = self.state.lock();
        self.prune_recovery_metadata(&mut state, now);
        state.expires.retain(|_, until| *until > now);
        state.expires.get(&target).is_some_and(|until| *until > now)
    }

    pub(crate) fn forget(&self, target: DiscordRestTarget) {
        self.state.lock().expires.remove(&target);
    }

    /// Role or permission changes can unblock kick, ban, or timeout for a member.
    pub(crate) fn clear_member_moderation_rejections(&self, guild: u64, user: u64) {
        let now = Instant::now();
        let mut state = self.state.lock();
        self.prune_recovery_metadata(&mut state, now);
        state.expires.retain(|target, _| {
            !matches!(
                target,
                DiscordRestTarget::AutomodMember {
                    guild: g,
                    user: u,
                    action: AutomodRestAction::Kick
                        | AutomodRestAction::Ban
                        | AutomodRestAction::Timeout,
                } if *g == guild && *u == user
            )
        });
        self.bump_member_moderation_recovery(&mut state, guild, user, now);
    }

    pub(crate) fn remember_rest_rejection(
        &self,
        since: RecoveryEpoch,
        error: &serenity::Error,
        target: DiscordRestTarget,
        now: Instant,
    ) {
        if should_remember_rest_rejection(error, target) {
            self.try_remember_permanent(since, target, now);
        }
    }

    pub(crate) fn observe_discord_error(
        &self,
        since: RecoveryEpoch,
        error: &serenity::Error,
        target: DiscordRestTarget,
        now: Instant,
    ) {
        self.remember_rest_rejection(since, error, target, now);
    }

    pub(crate) fn observe_anyhow_error(
        &self,
        since: RecoveryEpoch,
        error: &anyhow::Error,
        target: DiscordRestTarget,
        now: Instant,
    ) {
        let remember = if let Some(error) = error.downcast_ref::<serenity::Error>() {
            should_remember_rest_rejection(error, target)
        } else {
            classify_retry_error(error) == RetryClass::Permanent
                && matches!(target, DiscordRestTarget::AutomodMember { .. })
        };
        if remember {
            self.try_remember_permanent(since, target, now);
        }
    }

    pub(crate) fn clear_guild(&self, guild: u64) {
        let now = Instant::now();
        let mut state = self.state.lock();
        self.bump_guild_recovery(&mut state, guild, now);
        state
            .member_moderation_recovery
            .retain(|(g, _), _| *g != guild);
        state.expires.retain(|target, _| match target {
            DiscordRestTarget::GuildChannel { guild: g, .. } => *g != guild,
            DiscordRestTarget::AutomodDelete { guild: g, .. } => *g != guild,
            DiscordRestTarget::AutomodMember { guild: g, .. } => *g != guild,
        });
    }

    pub(crate) fn clear_all(&self) {
        let mut state = self.state.lock();
        state.global_recovery += 1;
        state.guild_recovery.clear();
        state.member_moderation_recovery.clear();
        state.expires.clear();
        // Guild generation and reclaimed floors stay. The global bump rejects
        // every epoch captured before this reset.
    }

    #[cfg(test)]
    fn recovery_metadata_counts(&self) -> (usize, usize) {
        let state = self.state.lock();
        (
            state.guild_recovery.len(),
            state.member_moderation_recovery.len(),
        )
    }

    #[cfg(test)]
    fn seed_guild_recovery_slot(&self, guild: u64, generation: u64, touched: Instant) {
        let mut state = self.state.lock();
        Self::insert_guild_recovery_slot(&mut state, guild, generation, touched);
    }

    #[cfg(test)]
    fn seed_member_recovery_slot(&self, guild: u64, user: u64, generation: u64, touched: Instant) {
        let mut state = self.state.lock();
        self.insert_member_recovery_slot(&mut state, guild, user, generation, touched);
    }

    #[cfg(test)]
    fn prune_recovery_metadata_for_test(&self, now: Instant) {
        let mut state = self.state.lock();
        self.prune_recovery_metadata(&mut state, now);
    }

    #[cfg(test)]
    fn member_moderation_generation_floor(&self) -> u64 {
        self.member_moderation_generation_floor
            .load(Ordering::SeqCst)
    }

    #[cfg(test)]
    fn member_recovery_slot_present(&self, guild: u64, user: u64) -> bool {
        self.state
            .lock()
            .member_moderation_recovery
            .contains_key(&(guild, user))
    }

    #[cfg(test)]
    pub(crate) fn remember_permanent_for_test(&self, target: DiscordRestTarget, now: Instant) {
        let mut state = self.state.lock();
        self.insert_permanent(&mut state, target, now);
    }

    #[cfg(test)]
    pub(crate) fn try_remember_permanent_with_recheck_after_gap(
        &self,
        since: RecoveryEpoch,
        target: DiscordRestTarget,
        now: Instant,
        during_gap: impl FnOnce(&Self),
    ) -> bool {
        {
            let state = self.state.lock();
            if !self.recovery_epoch_matches(&state, target, since) {
                return false;
            }
        }
        during_gap(self);
        let mut state = self.state.lock();
        if !self.recovery_epoch_matches(&state, target, since) {
            return false;
        }
        self.insert_permanent(&mut state, target, now);
        true
    }

    #[cfg(test)]
    pub(crate) fn insert_permanent_after_stale_epoch_check_for_test(
        &self,
        since: RecoveryEpoch,
        target: DiscordRestTarget,
        now: Instant,
        during_gap: impl FnOnce(&Self),
    ) {
        {
            let state = self.state.lock();
            if !self.recovery_epoch_matches(&state, target, since) {
                return;
            }
        }
        during_gap(self);
        let mut state = self.state.lock();
        self.insert_permanent(&mut state, target, now);
    }
}

fn destination_level_channel_failure(error: &serenity::Error) -> bool {
    if matches!(error, serenity::Error::Model(_)) {
        return false;
    }
    http_error_response(error).is_some_and(|(_, code)| matches!(code, 50001 | 50013 | 10003))
}

fn destination_level_automod_delete_failure(error: &serenity::Error) -> bool {
    http_error_response(error).is_some_and(|(_, code)| matches!(code, 50001 | 50013 | 10003))
}

/// Permanent errors that apply only to one message/member must not park unrelated work.
pub(crate) fn should_remember_rest_rejection(
    error: &serenity::Error,
    target: DiscordRestTarget,
) -> bool {
    if classify_retry(error) != RetryClass::Permanent {
        return false;
    }
    match target {
        DiscordRestTarget::GuildChannel { .. } => destination_level_channel_failure(error),
        DiscordRestTarget::AutomodDelete { .. } => destination_level_automod_delete_failure(error),
        DiscordRestTarget::AutomodMember { .. } => {
            let code = http_error_response(error)
                .map(|(_, code)| code)
                .unwrap_or(0);
            !matches!(code, 10007 | 10008 | 10026 | 10029 | 50035)
        }
    }
}

#[derive(Default, PartialEq, Eq)]
enum RetryAdmission {
    #[default]
    Open,
    Stopped,
}

#[derive(Default)]
enum RetryWait {
    #[default]
    Ready,
    Until(std::time::Instant),
}

/// Process-local REST retry deadline. Permanent errors wait for an explicit
/// reset; unauthorized errors must never be reset by registry/config changes.
#[derive(Default)]
pub struct RestRetry {
    failures: u32,
    wait: RetryWait,
    admission: RetryAdmission,
}

impl RestRetry {
    pub(crate) fn is_stopped(&self) -> bool {
        self.admission == RetryAdmission::Stopped
    }

    pub(crate) fn deadline(&self) -> Option<std::time::Instant> {
        match self.wait {
            RetryWait::Ready => None,
            RetryWait::Until(next) => Some(next),
        }
    }

    pub fn due(&self, now: std::time::Instant) -> bool {
        !self.is_stopped() && self.deadline().is_none_or(|next| now >= next)
    }

    #[cfg(test)]
    pub(crate) fn elapse_backoff_for_test(&mut self, elapsed: Duration) {
        let RetryWait::Until(deadline) = &mut self.wait else {
            panic!("expected a pending retry deadline");
        };
        *deadline -= elapsed;
    }

    pub fn fail(&mut self, class: RetryClass, now: std::time::Instant, base_secs: u64) {
        if class != RetryClass::Transient {
            self.admission = RetryAdmission::Stopped;
            return;
        }
        let base = base_secs
            .saturating_mul(1_u64 << self.failures.min(12))
            .min(3600);
        self.failures = self.failures.saturating_add(1);
        // Time-derived jitter avoids aligning all guild retries to the poll.
        let jitter = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .subsec_nanos() as u64
            % (base / 4 + 1);
        self.wait =
            RetryWait::Until(now + std::time::Duration::from_secs((base + jitter).min(3600)));
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NicknameFailureClass {
    Transient,
    Dormant,
    Terminal,
}

/// Classify a Discord nickname failure into the durable outbox lifecycle.
/// Transport failures, rate limits, and server failures may recover. A guild
/// the bot cannot currently see is dormant until `guild_create` reactivates
/// it. Other client rejections require operator action and are terminal.
pub fn classify_nickname_failure(error: &serenity::Error) -> (NicknameFailureClass, String) {
    if let serenity::Error::Http(serenity::http::HttpError::UnsuccessfulRequest(response)) = error {
        return classify_nickname_response(response.status_code.as_u16(), response.error.code);
    }
    if matches!(
        error,
        serenity::Error::Http(
            serenity::http::HttpError::Request(_)
                | serenity::http::HttpError::RateLimitI64F64
                | serenity::http::HttpError::RateLimitUtf8
        ) | serenity::Error::Io(_)
            | serenity::Error::Json(_)
            | serenity::Error::Decode(_, _)
    ) {
        return (
            NicknameFailureClass::Transient,
            "transport_or_decode".into(),
        );
    }
    (NicknameFailureClass::Terminal, "client_error".into())
}

fn classify_nickname_response(status: u16, discord_code: isize) -> (NicknameFailureClass, String) {
    let code = format!("discord_{discord_code}");
    if matches!(discord_code, 10004 | 50001) {
        return (NicknameFailureClass::Dormant, code);
    }
    if classify_retry_response(status, discord_code) == RetryClass::Transient {
        return (NicknameFailureClass::Transient, code);
    }
    (NicknameFailureClass::Terminal, code)
}

/// Ensures a configured log destination belongs to the guild whose events it
/// will receive. A channel snowflake alone is not a safe ownership boundary
/// when the bot is installed in multiple guilds.
pub async fn validate_log_channel_guild(
    http: impl AsRef<serenity::http::Http>,
    guild_id: u64,
    channel_id: ChannelId,
) -> Result<()> {
    let channel = http
        .as_ref()
        .get_channel(channel_id)
        .await
        .map_err(|e| anyhow!("failed to resolve log channel {channel_id}: {e}"))?;
    match channel {
        Channel::Guild(channel)
            if channel.guild_id.get() == guild_id && channel.is_text_based() =>
        {
            Ok(())
        }
        Channel::Guild(channel) if channel.guild_id.get() == guild_id => {
            anyhow::bail!("log channel {channel_id} cannot receive messages")
        }
        Channel::Guild(channel) => anyhow::bail!(
            "log channel {channel_id} belongs to guild {}, not {guild_id}",
            channel.guild_id
        ),
        Channel::Private(_) => anyhow::bail!("log channel {channel_id} is not a guild channel"),
        _ => anyhow::bail!("log channel {channel_id} is not a guild channel"),
    }
}

/// Verify the bot can post the embed that system log delivery produces.
pub(crate) async fn validate_system_log_channel(
    http: &serenity::http::Http,
    guild_id: serenity::model::id::GuildId,
    channel_id: ChannelId,
) -> Result<(), &'static str> {
    use serenity::model::{Permissions, Timestamp, channel::ChannelType};

    let channel = http
        .get_channel(channel_id)
        .await
        .map_err(|_| "Could not verify the Discord channel. Check that the bot can view it.")?;
    let Channel::Guild(channel) = channel else {
        return Err("Use a text or announcement channel in the selected server.");
    };
    if channel.guild_id != guild_id
        || channel.id != channel_id
        || !matches!(channel.kind, ChannelType::Text | ChannelType::News)
    {
        return Err("Use a text or announcement channel in the selected server.");
    }
    let (guild, member) = tokio::try_join!(http.get_guild(guild_id), async {
        let bot = http.get_current_user().await?;
        http.get_member(guild_id, bot.id).await
    })
    .map_err(|_| "Could not verify the bot's permissions in the selected channel.")?;
    let required =
        Permissions::VIEW_CHANNEL | Permissions::SEND_MESSAGES | Permissions::EMBED_LINKS;
    let timed_out = member
        .communication_disabled_until
        .is_some_and(|until| until > Timestamp::now());
    if member.pending
        || timed_out
        || !guild
            .user_permissions_in(&channel, &member)
            .contains(required)
    {
        return Err(
            "The bot needs View Channel, Send Messages, and Embed Links in the selected channel.",
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        AutomodRestAction, DiscordRestTarget, NicknameFailureClass, REMEMBERED_REST_TARGET_TTL,
        RememberedDiscordTargets, RetryClass, classify_nickname_failure,
        classify_nickname_response, classify_retry_response,
    };
    use serenity::builder::CreateMessage;
    use serenity::model::id::ChannelId;
    use std::sync::Arc;
    use std::time::Duration;

    async fn fixture_discord_http_error(status: u16, code: isize) -> serenity::Error {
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
                let body = format!(r#"{{"code":{code},"message":"fixture"}}"#);
                let response = format!(
                    "HTTP/1.1 {status} Error\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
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
        let err = ChannelId::new(1)
            .send_message(&http, CreateMessage::new().content("x"))
            .await
            .unwrap_err();
        server.abort();
        err
    }

    #[tokio::test(start_paused = true)]
    async fn forget_clears_remembered_target_before_ttl() {
        let cache = RememberedDiscordTargets::default();
        let now = tokio::time::Instant::now().into_std();
        let channel = DiscordRestTarget::GuildChannel {
            guild: 1,
            channel: 2,
        };
        cache.remember_permanent_for_test(channel, now);
        assert!(cache.blocked(channel, now));
        cache.forget(channel);
        assert!(!cache.blocked(channel, now));
    }

    #[tokio::test(start_paused = true)]
    async fn permanent_targets_block_until_ttl_and_transient_statuses_do_not() {
        let cache = RememberedDiscordTargets::default();
        let now = tokio::time::Instant::now().into_std();
        let channel = DiscordRestTarget::GuildChannel {
            guild: 10,
            channel: 20,
        };
        assert!(!cache.blocked(channel, now));
        cache.remember_permanent_for_test(channel, now);
        assert!(cache.blocked(channel, now));
        assert!(!cache.blocked(
            channel,
            now + REMEMBERED_REST_TARGET_TTL + Duration::from_secs(1)
        ));
        assert_eq!(classify_retry_response(403, 50013), RetryClass::Permanent);
        assert_eq!(classify_retry_response(404, 10003), RetryClass::Permanent);
        assert_eq!(classify_retry_response(429, 0), RetryClass::Transient);
        assert_eq!(classify_retry_response(503, 0), RetryClass::Transient);
        let delete = DiscordRestTarget::AutomodDelete {
            guild: 10,
            channel: 1,
        };
        assert!(!cache.blocked(delete, now));
    }

    #[tokio::test]
    async fn resource_specific_automod_errors_are_not_remembered() {
        use super::should_remember_rest_rejection;
        let missing = fixture_discord_http_error(404, 10008).await;
        let denied = fixture_discord_http_error(403, 50013).await;
        tokio::time::pause();
        let delete = DiscordRestTarget::AutomodDelete {
            guild: 10,
            channel: 1,
        };
        let other_channel = DiscordRestTarget::AutomodDelete {
            guild: 10,
            channel: 9,
        };
        let cache = RememberedDiscordTargets::default();
        let now = tokio::time::Instant::now().into_std();
        let epoch = cache.capture_recovery_epoch(delete);
        cache.remember_rest_rejection(epoch, &missing, delete, now);
        assert!(!cache.blocked(delete, now));
        assert!(!cache.blocked(other_channel, now));
        assert!(!should_remember_rest_rejection(&missing, delete));
        assert!(should_remember_rest_rejection(&denied, delete));
    }

    #[tokio::test]
    async fn automod_delete_permission_failure_blocks_the_whole_channel() {
        let denied = fixture_discord_http_error(403, 50013).await;
        tokio::time::pause();
        let cache = RememberedDiscordTargets::default();
        let now = tokio::time::Instant::now().into_std();
        let channel = DiscordRestTarget::AutomodDelete {
            guild: 10,
            channel: 20,
        };
        let other_channel = DiscordRestTarget::AutomodDelete {
            guild: 10,
            channel: 21,
        };
        let epoch = cache.capture_recovery_epoch(channel);
        cache.remember_rest_rejection(epoch, &denied, channel, now);
        assert!(cache.blocked(channel, now));
        assert!(!cache.blocked(other_channel, now));
    }

    #[tokio::test]
    async fn invalid_form_body_does_not_block_guild_channel() {
        use super::should_remember_rest_rejection;
        let invalid = fixture_discord_http_error(400, 50035).await;
        tokio::time::pause();
        let cache = RememberedDiscordTargets::default();
        let now = tokio::time::Instant::now().into_std();
        let target = DiscordRestTarget::GuildChannel {
            guild: 90,
            channel: 91,
        };
        assert!(!should_remember_rest_rejection(&invalid, target));
        let epoch = cache.capture_recovery_epoch(target);
        cache.remember_rest_rejection(epoch, &invalid, target, now);
        assert!(!cache.blocked(target, now));
    }

    #[tokio::test(start_paused = true)]
    async fn remembered_targets_clear_per_guild_and_on_config_reset() {
        let cache = RememberedDiscordTargets::default();
        let now = tokio::time::Instant::now().into_std();
        let a = DiscordRestTarget::GuildChannel {
            guild: 1,
            channel: 2,
        };
        let b = DiscordRestTarget::GuildChannel {
            guild: 3,
            channel: 4,
        };
        cache.remember_permanent_for_test(a, now);
        cache.remember_permanent_for_test(b, now);
        cache.clear_guild(1);
        assert!(!cache.blocked(a, now));
        assert!(cache.blocked(b, now));
        cache.clear_all();
        assert!(!cache.blocked(b, now));
    }

    #[tokio::test]
    async fn clear_guild_races_ahead_of_late_delivery_forget() {
        use super::should_remember_rest_rejection;
        let deny = fixture_discord_http_error(403, 50013).await;
        tokio::time::pause();
        let cache = RememberedDiscordTargets::default();
        let now = tokio::time::Instant::now().into_std();
        let target = DiscordRestTarget::GuildChannel {
            guild: 5,
            channel: 6,
        };
        assert!(should_remember_rest_rejection(&deny, target));
        let epoch = cache.capture_recovery_epoch(target);
        cache.remember_rest_rejection(epoch, &deny, target, now);
        assert!(cache.blocked(target, now));
        cache.clear_guild(5);
        assert!(!cache.blocked(target, now));
        cache.forget(target);
        assert!(!cache.blocked(target, now));
    }

    #[tokio::test]
    async fn recovery_clear_guild_during_in_flight_skips_remember() {
        let deny = fixture_discord_http_error(403, 50013).await;
        tokio::time::pause();
        let cache = RememberedDiscordTargets::default();
        let now = tokio::time::Instant::now().into_std();
        let target = DiscordRestTarget::GuildChannel {
            guild: 11,
            channel: 12,
        };
        let epoch = cache.capture_recovery_epoch(target);
        cache.clear_guild(11);
        cache.remember_rest_rejection(epoch, &deny, target, now);
        assert!(!cache.blocked(target, now));
    }

    #[tokio::test]
    async fn recovery_clear_all_during_in_flight_skips_remember() {
        let deny = fixture_discord_http_error(403, 50013).await;
        tokio::time::pause();
        let cache = RememberedDiscordTargets::default();
        let now = tokio::time::Instant::now().into_std();
        let target = DiscordRestTarget::GuildChannel {
            guild: 21,
            channel: 22,
        };
        let epoch = cache.capture_recovery_epoch(target);
        cache.clear_all();
        cache.remember_rest_rejection(epoch, &deny, target, now);
        assert!(!cache.blocked(target, now));
    }

    #[tokio::test]
    async fn late_member_rejection_after_role_recovery_does_not_remember() {
        let deny = fixture_discord_http_error(403, 50013).await;
        tokio::time::pause();
        let cache = RememberedDiscordTargets::default();
        let now = tokio::time::Instant::now().into_std();
        let target = DiscordRestTarget::AutomodMember {
            guild: 9,
            user: 8,
            action: AutomodRestAction::Kick,
        };
        let epoch = cache.capture_recovery_epoch(target);
        cache.clear_member_moderation_rejections(9, 8);
        cache.remember_rest_rejection(epoch, &deny, target, now);
        assert!(!cache.blocked(target, now));
    }

    #[tokio::test]
    async fn stale_in_flight_rejection_fails_after_role_clear_and_slot_eviction() {
        const CAP: usize = 4096;
        let deny = fixture_discord_http_error(403, 50013).await;
        tokio::time::pause();
        let cache = RememberedDiscordTargets::default();
        let now = tokio::time::Instant::now().into_std();
        let stale_touch = now - Duration::from_secs(3600);
        let victim = DiscordRestTarget::AutomodMember {
            guild: 5,
            user: 1,
            action: AutomodRestAction::Kick,
        };
        let epoch = cache.capture_recovery_epoch(victim);
        assert_eq!(epoch.member, 0);
        cache.clear_member_moderation_rejections(5, 1);
        cache.seed_member_recovery_slot(5, 1, 1, stale_touch);
        for user in 2..(CAP + 2) {
            cache.seed_member_recovery_slot(5, user as u64, 1, now);
        }
        assert!(!cache.member_recovery_slot_present(5, 1));
        assert!(cache.member_moderation_generation_floor() >= 1);
        cache.remember_rest_rejection(epoch, &deny, victim, now);
        assert!(!cache.blocked(victim, now));
    }

    #[tokio::test(start_paused = true)]
    async fn member_capacity_eviction_alone_raises_generation_floor() {
        let cache = RememberedDiscordTargets::default();
        let now = tokio::time::Instant::now().into_std();
        let victim = DiscordRestTarget::AutomodMember {
            guild: 3,
            user: 1,
            action: AutomodRestAction::Kick,
        };
        let epoch = cache.capture_recovery_epoch(victim);
        // Seed without a role clear: only eviction can raise the floor.
        cache.seed_member_recovery_slot(3, 1, 7, now - Duration::from_secs(1));
        for user in 2..=super::MAX_REMEMBERED_REST_TARGETS {
            cache.seed_member_recovery_slot(3, user as u64, 1, now);
        }
        assert_eq!(cache.member_moderation_generation_floor(), 0);
        cache.seed_member_recovery_slot(3, 5000, 1, now);
        assert!(!cache.member_recovery_slot_present(3, 1));
        assert_eq!(cache.member_moderation_generation_floor(), 7);
        assert!(!cache.try_remember_permanent(epoch, victim, now));
        assert!(!cache.blocked(victim, now));
        let fresh = cache.capture_recovery_epoch(victim);
        assert_ne!(fresh.member, epoch.member);
        assert!(cache.try_remember_permanent(fresh, victim, now));
        assert!(cache.blocked(victim, now));
    }

    #[tokio::test(start_paused = true)]
    async fn member_ttl_expiry_alone_raises_generation_floor() {
        let cache = RememberedDiscordTargets::default();
        let now = tokio::time::Instant::now().into_std();
        let victim = DiscordRestTarget::AutomodMember {
            guild: 3,
            user: 1,
            action: AutomodRestAction::Kick,
        };
        let epoch = cache.capture_recovery_epoch(victim);
        // Below capacity, with no role clear or insertion to raise the floor.
        cache.seed_member_recovery_slot(3, 1, 7, now - REMEMBERED_REST_TARGET_TTL);
        assert_eq!(cache.member_moderation_generation_floor(), 0);
        assert!(!cache.blocked(victim, now));
        assert!(!cache.member_recovery_slot_present(3, 1));
        assert_eq!(cache.member_moderation_generation_floor(), 7);
        assert!(!cache.try_remember_permanent(epoch, victim, now));
        assert!(!cache.blocked(victim, now));
        let fresh = cache.capture_recovery_epoch(victim);
        assert_ne!(fresh.member, epoch.member);
        assert!(cache.try_remember_permanent(fresh, victim, now));
        assert!(cache.blocked(victim, now));
    }

    #[tokio::test]
    async fn slotless_rejection_is_cached_after_unrelated_guild_expiry() {
        let deny = fixture_discord_http_error(403, 50013).await;
        tokio::time::pause();
        let cache = RememberedDiscordTargets::default();
        let now = tokio::time::Instant::now().into_std();
        let expired_at = now - REMEMBERED_REST_TARGET_TTL - Duration::from_secs(1);
        let bystander = DiscordRestTarget::GuildChannel {
            guild: 13,
            channel: 130,
        };
        let victim = DiscordRestTarget::GuildChannel {
            guild: 11,
            channel: 110,
        };
        let live = DiscordRestTarget::GuildChannel {
            guild: 14,
            channel: 140,
        };
        let pre_victim = cache.capture_recovery_epoch(victim);
        let bystander_epoch = cache.capture_recovery_epoch(bystander);
        assert_eq!(bystander_epoch.guild, 0);
        cache.seed_guild_recovery_slot(11, 6, expired_at);
        let victim_slot_epoch = cache.capture_recovery_epoch(victim);
        assert_eq!(victim_slot_epoch.guild, 6);
        cache.seed_guild_recovery_slot(14, 2, now);
        let live_epoch = cache.capture_recovery_epoch(live);
        assert_eq!(live_epoch.guild, 2);

        cache.prune_recovery_metadata_for_test(now);
        assert!(!cache.state.lock().guild_recovery.contains_key(&11));
        assert_eq!(
            cache.capture_recovery_epoch(bystander).guild,
            bystander_epoch.guild
        );
        cache.seed_guild_recovery_slot(12, 8, expired_at);
        cache.prune_recovery_metadata_for_test(now);
        assert_eq!(cache.state.lock().guild_generation_floor, 0);
        assert_eq!(
            cache.capture_recovery_epoch(bystander).guild,
            bystander_epoch.guild
        );

        cache.remember_rest_rejection(bystander_epoch, &deny, bystander, now);
        assert!(cache.blocked(bystander, now));
        cache.remember_rest_rejection(pre_victim, &deny, victim, now);
        assert!(!cache.blocked(victim, now));
        cache.remember_rest_rejection(victim_slot_epoch, &deny, victim, now);
        assert!(cache.blocked(victim, now));
        cache.remember_rest_rejection(live_epoch, &deny, live, now);
        assert!(cache.blocked(live, now));
    }

    #[tokio::test]
    async fn slotless_rejection_is_cached_after_unrelated_guild_eviction() {
        let deny = fixture_discord_http_error(403, 50013).await;
        tokio::time::pause();
        let cache = RememberedDiscordTargets::default();
        let now = tokio::time::Instant::now().into_std();
        let bystander = DiscordRestTarget::GuildChannel {
            guild: 10_003,
            channel: 1,
        };
        let first = DiscordRestTarget::GuildChannel {
            guild: 1,
            channel: 1,
        };
        let second = DiscordRestTarget::GuildChannel {
            guild: 2,
            channel: 2,
        };
        let pre_first = cache.capture_recovery_epoch(first);
        let bystander_epoch = cache.capture_recovery_epoch(bystander);
        cache.seed_guild_recovery_slot(1, 7, now - Duration::from_secs(120));
        cache.seed_guild_recovery_slot(2, 8, now - Duration::from_secs(60));
        for guild in 3..=super::MAX_REMEMBERED_REST_TARGETS {
            cache.seed_guild_recovery_slot(guild as u64, 1, now);
        }
        let first_slot_epoch = cache.capture_recovery_epoch(first);
        let second_slot_epoch = cache.capture_recovery_epoch(second);
        assert_eq!(first_slot_epoch.guild, 7);
        assert_eq!(second_slot_epoch.guild, 8);

        cache.seed_guild_recovery_slot(10_001, 1, now);
        assert!(!cache.state.lock().guild_recovery.contains_key(&1));
        assert_eq!(
            cache.capture_recovery_epoch(bystander).guild,
            bystander_epoch.guild
        );
        cache.seed_guild_recovery_slot(10_002, 1, now);
        assert!(!cache.state.lock().guild_recovery.contains_key(&2));
        assert_eq!(cache.state.lock().guild_generation_floor, 0);
        assert_eq!(
            cache.capture_recovery_epoch(bystander).guild,
            bystander_epoch.guild
        );

        cache.remember_rest_rejection(bystander_epoch, &deny, bystander, now);
        assert!(cache.blocked(bystander, now));
        cache.remember_rest_rejection(pre_first, &deny, first, now);
        assert!(!cache.blocked(first, now));
        cache.remember_rest_rejection(first_slot_epoch, &deny, first, now);
        assert!(cache.blocked(first, now));
        cache.remember_rest_rejection(second_slot_epoch, &deny, second, now);
        assert!(cache.blocked(second, now));
    }

    #[tokio::test(start_paused = true)]
    async fn recheck_after_unrelated_guild_expiry_keeps_slotless_epoch() {
        let cache = RememberedDiscordTargets::default();
        let now = tokio::time::Instant::now().into_std();
        let bystander = DiscordRestTarget::GuildChannel {
            guild: 23,
            channel: 24,
        };
        let victim = DiscordRestTarget::GuildChannel {
            guild: 21,
            channel: 22,
        };
        let pre_victim = cache.capture_recovery_epoch(victim);
        let epoch = cache.capture_recovery_epoch(bystander);
        cache.seed_guild_recovery_slot(
            21,
            4,
            now - REMEMBERED_REST_TARGET_TTL - Duration::from_secs(1),
        );
        let inserted =
            cache.try_remember_permanent_with_recheck_after_gap(epoch, bystander, now, |cache| {
                cache.prune_recovery_metadata_for_test(now);
            });
        assert!(inserted);
        assert!(cache.blocked(bystander, now));
        assert!(!cache.try_remember_permanent(pre_victim, victim, now));
        assert!(!cache.blocked(victim, now));
        assert_eq!(cache.state.lock().guild_generation_floor, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn recheck_after_unrelated_guild_eviction_keeps_slotless_epoch() {
        let cache = RememberedDiscordTargets::default();
        let now = tokio::time::Instant::now().into_std();
        let bystander = DiscordRestTarget::GuildChannel {
            guild: 10_003,
            channel: 3,
        };
        let victim = DiscordRestTarget::GuildChannel {
            guild: 1,
            channel: 1,
        };
        let pre_victim = cache.capture_recovery_epoch(victim);
        let epoch = cache.capture_recovery_epoch(bystander);
        cache.seed_guild_recovery_slot(1, 5, now - Duration::from_secs(60));
        for guild in 2..=super::MAX_REMEMBERED_REST_TARGETS {
            cache.seed_guild_recovery_slot(guild as u64, 1, now);
        }
        let inserted =
            cache.try_remember_permanent_with_recheck_after_gap(epoch, bystander, now, |cache| {
                cache.seed_guild_recovery_slot(10_001, 1, now);
            });
        assert!(inserted);
        assert!(cache.blocked(bystander, now));
        assert!(!cache.state.lock().guild_recovery.contains_key(&1));
        assert!(!cache.try_remember_permanent(pre_victim, victim, now));
        assert!(!cache.blocked(victim, now));
        assert_eq!(cache.state.lock().guild_generation_floor, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn clear_after_unrelated_expiry_still_rejects_slotless_epoch() {
        let cache = RememberedDiscordTargets::default();
        let now = tokio::time::Instant::now().into_std();
        let bystander = DiscordRestTarget::GuildChannel {
            guild: 31,
            channel: 32,
        };
        let epoch = cache.capture_recovery_epoch(bystander);
        cache.seed_guild_recovery_slot(
            30,
            3,
            now - REMEMBERED_REST_TARGET_TTL - Duration::from_secs(1),
        );
        cache.prune_recovery_metadata_for_test(now);
        cache.clear_guild(31);
        assert!(!cache.try_remember_permanent(epoch, bystander, now));
        assert!(!cache.blocked(bystander, now));
    }

    #[tokio::test(start_paused = true)]
    async fn recheck_after_own_guild_expiry_keeps_slot_epoch() {
        let cache = RememberedDiscordTargets::default();
        let now = tokio::time::Instant::now().into_std();
        let target = DiscordRestTarget::GuildChannel {
            guild: 41,
            channel: 42,
        };
        cache.seed_guild_recovery_slot(
            41,
            9,
            now - REMEMBERED_REST_TARGET_TTL - Duration::from_secs(1),
        );
        let epoch = cache.capture_recovery_epoch(target);
        assert_eq!(epoch.guild, 9);
        let inserted =
            cache.try_remember_permanent_with_recheck_after_gap(epoch, target, now, |cache| {
                cache.prune_recovery_metadata_for_test(now);
            });
        assert!(inserted);
        assert!(cache.blocked(target, now));
        assert_eq!(cache.state.lock().guild_reclaimed_floor.get(&41), Some(&9));
    }

    #[tokio::test(start_paused = true)]
    async fn recheck_after_own_guild_eviction_keeps_slot_epoch() {
        let cache = RememberedDiscordTargets::default();
        let now = tokio::time::Instant::now().into_std();
        let target = DiscordRestTarget::GuildChannel {
            guild: 1,
            channel: 1,
        };
        cache.seed_guild_recovery_slot(1, 9, now - Duration::from_secs(60));
        for guild in 2..=super::MAX_REMEMBERED_REST_TARGETS {
            cache.seed_guild_recovery_slot(guild as u64, 1, now);
        }
        let epoch = cache.capture_recovery_epoch(target);
        assert_eq!(epoch.guild, 9);
        let inserted =
            cache.try_remember_permanent_with_recheck_after_gap(epoch, target, now, |cache| {
                cache.seed_guild_recovery_slot(10_001, 1, now);
            });
        assert!(inserted);
        assert!(cache.blocked(target, now));
        assert!(!cache.state.lock().guild_recovery.contains_key(&1));
        assert_eq!(cache.state.lock().guild_reclaimed_floor.get(&1), Some(&9));
    }

    #[tokio::test(start_paused = true)]
    async fn reclaimed_guild_floors_stay_bounded_and_reject_stale_epochs() {
        let cache = RememberedDiscordTargets::default();
        let now = tokio::time::Instant::now().into_std();
        let expired_at = now - REMEMBERED_REST_TARGET_TTL - Duration::from_secs(1);
        let sample = DiscordRestTarget::GuildChannel {
            guild: 1,
            channel: 1,
        };
        let stale = cache.capture_recovery_epoch(sample);
        assert_eq!(stale.guild, 0);
        let guilds = super::MAX_REMEMBERED_REST_TARGETS * 2 + 1;
        for guild in 1..=guilds {
            cache.seed_guild_recovery_slot(guild as u64, guild as u64, expired_at);
        }
        cache.prune_recovery_metadata_for_test(now);
        {
            let state = cache.state.lock();
            assert!(state.guild_recovery.is_empty());
            assert!(state.guild_reclaimed_floor.len() <= super::MAX_REMEMBERED_REST_TARGETS);
            assert!(state.guild_generation_floor >= 1);
        }
        for guild in 1..=guilds {
            let target = DiscordRestTarget::GuildChannel {
                guild: guild as u64,
                channel: 1,
            };
            assert!(
                !cache.try_remember_permanent(stale, target, now),
                "stale epoch cached for guild {guild}"
            );
        }
        let fresh_target = DiscordRestTarget::GuildChannel {
            guild: 9_000_000,
            channel: 1,
        };
        let fresh = cache.capture_recovery_epoch(fresh_target);
        assert!(fresh.guild >= 1);
        assert!(cache.try_remember_permanent(fresh, fresh_target, now));
        assert!(cache.blocked(fresh_target, now));
    }

    #[tokio::test]
    async fn guild_slot_reclamation_does_not_restore_stale_rejections() {
        let deny = fixture_discord_http_error(403, 50013).await;
        tokio::time::pause();
        for expire in [false, true] {
            let cache = RememberedDiscordTargets::default();
            let target = DiscordRestTarget::GuildChannel {
                guild: 1,
                channel: 2,
            };
            let original = cache.capture_recovery_epoch(target);
            cache.clear_guild(1);
            let stale = cache.capture_recovery_epoch(target);
            cache.clear_guild(1);
            let now = tokio::time::Instant::now().into_std();
            if expire {
                // Expire the timestamp recorded by the guild clear.
                let touched = cache.state.lock().guild_recovery[&1].touched;
                cache.prune_recovery_metadata_for_test(touched + REMEMBERED_REST_TARGET_TTL);
                assert_eq!(cache.recovery_metadata_counts().0, 0);
            } else {
                for guild in 2..=(super::MAX_REMEMBERED_REST_TARGETS + 1) {
                    cache.clear_guild(guild as u64);
                }
                assert_eq!(
                    cache.recovery_metadata_counts().0,
                    super::MAX_REMEMBERED_REST_TARGETS
                );
            }
            assert!(!cache.state.lock().guild_recovery.contains_key(&1));
            cache.remember_rest_rejection(original, &deny, target, now);
            assert!(!cache.blocked(target, now), "missing slot, expiry={expire}");
            cache.clear_guild(1);
            cache.remember_rest_rejection(stale, &deny, target, now);
            assert!(!cache.blocked(target, now), "rebuilt slot, expiry={expire}");
            let fresh = cache.capture_recovery_epoch(target);
            assert!(fresh.guild > stale.guild);
            cache.remember_rest_rejection(fresh, &deny, target, now);
            assert!(
                cache.blocked(target, now),
                "fresh rejection, expiry={expire}"
            );
        }
    }

    #[tokio::test]
    async fn evicted_member_recovery_slot_does_not_restore_stale_generation() {
        const CAP: usize = 4096;
        let deny = fixture_discord_http_error(403, 50013).await;
        tokio::time::pause();
        let cache = RememberedDiscordTargets::default();
        let now = tokio::time::Instant::now().into_std();
        let stale = now - Duration::from_secs(3600);
        let victim = DiscordRestTarget::AutomodMember {
            guild: 3,
            user: 1,
            action: AutomodRestAction::Kick,
        };
        cache.seed_member_recovery_slot(3, 1, 4, stale);
        let epoch = cache.capture_recovery_epoch(victim);
        assert_eq!(epoch.member, 4);
        for user in 2..(CAP + 2) {
            cache.seed_member_recovery_slot(3, user as u64, 1, now);
        }
        assert!(!cache.member_recovery_slot_present(3, 1));
        cache.clear_member_moderation_rejections(3, 1);
        cache.remember_rest_rejection(epoch, &deny, victim, now);
        assert!(!cache.blocked(victim, now));
    }

    #[tokio::test]
    async fn recovery_metadata_maps_are_bounded_at_capacity() {
        const CAP: usize = 4096;
        let deny = fixture_discord_http_error(403, 50013).await;
        tokio::time::pause();
        let cache = RememberedDiscordTargets::default();
        let now = tokio::time::Instant::now().into_std();
        for guild in 0..(CAP + 64) {
            cache.clear_guild(guild as u64);
        }
        let (guilds, _) = cache.recovery_metadata_counts();
        assert!(guilds <= CAP);
        for user in 0..(CAP + 64) {
            let member = DiscordRestTarget::AutomodMember {
                guild: 2,
                user: user as u64,
                action: AutomodRestAction::Ban,
            };
            let epoch = cache.capture_recovery_epoch(member);
            cache.remember_rest_rejection(epoch, &deny, member, now);
        }
        let (_, members) = cache.recovery_metadata_counts();
        assert!(members <= CAP);
    }

    #[tokio::test(start_paused = true)]
    async fn recovery_metadata_pruned_after_ttl() {
        let cache = RememberedDiscordTargets::default();
        let now = tokio::time::Instant::now().into_std();
        let touched = now - REMEMBERED_REST_TARGET_TTL - Duration::from_secs(1);
        cache.seed_guild_recovery_slot(7, 3, touched);
        cache.seed_member_recovery_slot(8, 9, 2, touched);
        cache.prune_recovery_metadata_for_test(now);
        assert_eq!(cache.recovery_metadata_counts(), (0, 0));
    }

    #[test]
    fn many_distinct_member_role_clears_keep_recovery_maps_bounded() {
        const CAP: usize = 4096;
        let cache = RememberedDiscordTargets::default();
        for user in 0..10_000u64 {
            cache.clear_member_moderation_rejections(1, user);
        }
        let (guilds, members) = cache.recovery_metadata_counts();
        assert_eq!(guilds, 0);
        assert_eq!(members, CAP);
    }

    #[test]
    fn clear_all_resets_guild_recovery_metadata() {
        let cache = RememberedDiscordTargets::default();
        cache.clear_guild(99);
        assert_eq!(cache.recovery_metadata_counts().0, 1);
        cache.clear_all();
        assert_eq!(cache.recovery_metadata_counts(), (0, 0));
        let target = DiscordRestTarget::GuildChannel {
            guild: 99,
            channel: 1,
        };
        assert_eq!(cache.capture_recovery_epoch(target).guild, 0);
    }

    #[tokio::test]
    async fn recovery_unchanged_epoch_still_remembers_permanent_failure() {
        let deny = fixture_discord_http_error(403, 50013).await;
        tokio::time::pause();
        let cache = RememberedDiscordTargets::default();
        let now = tokio::time::Instant::now().into_std();
        let target = DiscordRestTarget::GuildChannel {
            guild: 31,
            channel: 32,
        };
        let epoch = cache.capture_recovery_epoch(target);
        cache.remember_rest_rejection(epoch, &deny, target, now);
        assert!(cache.blocked(target, now));
    }

    #[tokio::test]
    async fn recovery_clear_one_guild_does_not_invalidate_another_guild_epoch() {
        let deny = fixture_discord_http_error(403, 50013).await;
        tokio::time::pause();
        let cache = RememberedDiscordTargets::default();
        let now = tokio::time::Instant::now().into_std();
        let guild_a = DiscordRestTarget::GuildChannel {
            guild: 41,
            channel: 1,
        };
        let guild_b = DiscordRestTarget::GuildChannel {
            guild: 42,
            channel: 2,
        };
        let epoch_b = cache.capture_recovery_epoch(guild_b);
        cache.clear_guild(41);
        cache.remember_rest_rejection(epoch_b, &deny, guild_b, now);
        assert!(!cache.blocked(guild_a, now));
        assert!(cache.blocked(guild_b, now));
    }

    #[tokio::test]
    async fn recovery_double_clear_guild_still_skips_stale_epoch() {
        let deny = fixture_discord_http_error(403, 50013).await;
        tokio::time::pause();
        let cache = RememberedDiscordTargets::default();
        let now = tokio::time::Instant::now().into_std();
        let target = DiscordRestTarget::GuildChannel {
            guild: 51,
            channel: 52,
        };
        let epoch = cache.capture_recovery_epoch(target);
        cache.clear_guild(51);
        cache.clear_guild(51);
        cache.remember_rest_rejection(epoch, &deny, target, now);
        assert!(!cache.blocked(target, now));
    }

    #[tokio::test(start_paused = true)]
    async fn atomic_try_remember_holds_lock_between_epoch_check_and_insert() {
        let cache = RememberedDiscordTargets::default();
        let now = tokio::time::Instant::now().into_std();
        let target = DiscordRestTarget::GuildChannel {
            guild: 61,
            channel: 62,
        };
        let epoch = cache.capture_recovery_epoch(target);
        assert!(cache.try_remember_permanent(epoch, target, now));
        assert!(cache.blocked(target, now));
    }

    #[tokio::test(start_paused = true)]
    async fn clear_between_epoch_check_and_insert_does_not_remember_with_atomic_path() {
        let cache = RememberedDiscordTargets::default();
        let now = tokio::time::Instant::now().into_std();
        let target = DiscordRestTarget::GuildChannel {
            guild: 71,
            channel: 72,
        };
        let epoch = cache.capture_recovery_epoch(target);
        let inserted =
            cache.try_remember_permanent_with_recheck_after_gap(epoch, target, now, |cache| {
                cache.clear_guild(71)
            });
        assert!(!inserted);
        assert!(!cache.blocked(target, now));
    }

    #[tokio::test(start_paused = true)]
    async fn clear_between_epoch_check_and_insert_would_remember_without_recheck() {
        let cache = RememberedDiscordTargets::default();
        let now = tokio::time::Instant::now().into_std();
        let target = DiscordRestTarget::GuildChannel {
            guild: 81,
            channel: 82,
        };
        let epoch = cache.capture_recovery_epoch(target);
        cache.insert_permanent_after_stale_epoch_check_for_test(epoch, target, now, |cache| {
            cache.clear_guild(81)
        });
        assert!(cache.blocked(target, now));
    }

    #[tokio::test(start_paused = true)]
    async fn transient_deadlines_grow_with_jitter_and_stop_at_one_hour() {
        let mut retry = super::RestRetry::default();
        let now = tokio::time::Instant::now().into_std();
        let mut previous = 0;
        for _ in 0..16 {
            retry.fail(super::RetryClass::Transient, now, 30);
            let wait = retry.deadline().unwrap().duration_since(now).as_secs();
            assert!((30..=3600).contains(&wait));
            assert!(wait >= previous);
            previous = wait;
            assert!(!retry.due(now + std::time::Duration::from_secs(5)));
            assert!(retry.due(now + std::time::Duration::from_secs(3601)));
        }
        assert_eq!(previous, 3600);
        retry.fail(super::RetryClass::Unauthorized, now, 30);
        assert!(!retry.due(now + std::time::Duration::from_secs(7200)));
    }

    #[test]
    fn nickname_failure_lifecycle_classification() {
        assert_eq!(
            classify_nickname_response(404, 10004).0,
            NicknameFailureClass::Dormant
        );
        assert_eq!(
            classify_nickname_response(403, 50001).0,
            NicknameFailureClass::Dormant
        );
        assert_eq!(
            classify_nickname_response(403, 50013).0,
            NicknameFailureClass::Terminal
        );
        assert_eq!(
            classify_nickname_response(404, 10007).0,
            NicknameFailureClass::Terminal
        );
        assert_eq!(
            classify_nickname_response(401, 0).0,
            NicknameFailureClass::Terminal
        );
        assert_eq!(
            classify_nickname_response(400, 50035).0,
            NicknameFailureClass::Terminal
        );
        assert_eq!(
            classify_nickname_response(408, 0).0,
            NicknameFailureClass::Transient
        );
        assert_eq!(
            classify_nickname_response(429, 0).0,
            NicknameFailureClass::Transient
        );
        assert_eq!(
            classify_nickname_response(503, 0).0,
            NicknameFailureClass::Transient
        );
        assert_eq!(
            classify_nickname_failure(&serenity::Error::Http(
                serenity::http::HttpError::RateLimitUtf8,
            ))
            .0,
            NicknameFailureClass::Transient
        );
        let json_error = serde_json::from_str::<serde_json::Value>("{").unwrap_err();
        assert_eq!(
            classify_nickname_failure(&serenity::Error::Json(json_error)).0,
            NicknameFailureClass::Transient
        );
    }
}
