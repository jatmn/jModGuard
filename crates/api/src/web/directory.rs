//! Server directory for the owner and system admins: every server the bot is
//! or was connected to and who added it. Departure is owner-only. Instance
//! authorization does not fetch Discord guilds, and directory rows never
//! authorize guild access.
use super::cases::DirectoryNameEntry;
use super::state::ApiState;
use super::{ApiError, GuildAccessError, server_admins, session_owner, trusted_web_origin};
use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use jmodguard::bot_actions::Action;
use jmodguard::db::{self, AccountName, ControlOp, GuildEnrollment};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use tower_sessions::Session;

/// Directory responses always list every active server; the bound applies only
/// to retained departed history, whose oldest rows drop first.
const DIRECTORY_LIMIT: i64 = 1000;
const ENROLLMENT_HEADER: &str = "x-jmodguard-enrollment";
/// How long an access list waits for saved names before it is sent without them.
const NAME_LOOKUP_DEADLINE: std::time::Duration = std::time::Duration::from_secs(2);

fn error(status: StatusCode, message: &str) -> (StatusCode, Json<Value>) {
    (status, Json(json!({"error": message})))
}

async fn owner(
    app: &Arc<ApiState>,
    session: &Session,
) -> Result<String, (StatusCode, Json<Value>)> {
    session_owner(app, session)
        .await
        .map(|auth| auth.user.id)
        .map_err(|failure| auth_error(failure, "bot owner required"))
}

fn auth_error(failure: ApiError, required: &str) -> (StatusCode, Json<Value>) {
    if failure.0.is::<super::SessionStoreUnavailable>() {
        error(StatusCode::SERVICE_UNAVAILABLE, "session store unavailable")
    } else if matches!(
        failure.0.downcast_ref::<GuildAccessError>(),
        Some(GuildAccessError::Unverified)
    ) {
        error(
            StatusCode::SERVICE_UNAVAILABLE,
            &GuildAccessError::Unverified.to_string(),
        )
    } else if failure.0.is::<super::AuthLost>() {
        (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error":"discord authorization failed", "code":"auth_lost"})),
        )
    } else if failure.0.is::<super::NotAuthenticated>() {
        error(StatusCode::UNAUTHORIZED, "sign in required")
    } else {
        error(StatusCode::FORBIDDEN, required)
    }
}

fn origin(app: &ApiState, headers: &HeaderMap) -> Result<(), (StatusCode, Json<Value>)> {
    if trusted_web_origin(&app.cfg, headers) {
        Ok(())
    } else {
        Err(error(StatusCode::FORBIDDEN, "untrusted request origin"))
    }
}

fn guild_id(raw: u64) -> Result<i64, (StatusCode, Json<Value>)> {
    i64::try_from(raw)
        .ok()
        .filter(|id| *id > 0)
        .ok_or_else(|| error(StatusCode::BAD_REQUEST, "invalid guild id"))
}

#[derive(Debug, Serialize)]
pub struct DirectoryOverviewResponse {
    pub servers: Vec<db::OwnerServerRow>,
}

/// Directory of every server the bot is or was connected to.
/// POST read: a cached GET must never retain a directory snapshot.
pub async fn overview(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
) -> Result<Json<DirectoryOverviewResponse>, (StatusCode, Json<Value>)> {
    server_admins::enrollment_approver(&app, &session, &headers)
        .await
        .map_err(|failure| auth_error(failure, "bot owner or system admin required"))?;
    let servers = db::owner_guild_directory(&app.db, DIRECTORY_LIMIT)
        .await
        .map_err(|failure| {
            tracing::warn!("server directory read failed: {failure:#}");
            error(StatusCode::SERVICE_UNAVAILABLE, "directory unavailable")
        })?;
    Ok(Json(DirectoryOverviewResponse { servers }))
}

/// The name Discord sent for this person's last dashboard sign-in since the API
/// started.
fn signed_in_name(app: &ApiState, id: i64) -> Option<AccountName> {
    let profile = app.user_cache.get(&u64::try_from(id).ok()?)?;
    let user = &profile.1;
    (!user.username.is_empty()).then(|| AccountName {
        username: user.username.clone(),
        display_name: user.global_name.clone().filter(|name| !name.is_empty()),
    })
}

/// Saves the sign-in name of someone on an access list, so the lists still show
/// it after a restart. Runs on its own task and only logs a failure: signing in
/// and access changes neither wait for it nor fail with it. It reads first, so
/// a sign-in by anyone else sends the bot nothing.
pub(super) fn save_account_name(app: &Arc<ApiState>, user_id: i64) {
    let app = Arc::clone(app);
    tokio::spawn(async move {
        let saved = async {
            // Overlapping saves can land in any order. The cache keeps the newest
            // profile, so read it for each save and check it again afterwards.
            let mut sent = None;
            while let Some(name) = signed_in_name(&app, user_id)
                && sent.as_ref() != Some(&name)
                && db::account_name_needs_save(&app.db, user_id, name.clone()).await?
            {
                let op = ControlOp::SaveAccountName {
                    user_id,
                    username: name.username.clone(),
                    display_name: name.display_name.clone(),
                };
                app.commit_json(op).await?;
                sent = Some(name);
            }
            anyhow::Ok(())
        };
        if let Err(error) = saved.await {
            tracing::warn!("account name was not saved: {error:#}");
        }
    });
}

fn name_entry(name: AccountName) -> DirectoryNameEntry {
    DirectoryNameEntry {
        display_name: name.display_name.unwrap_or_else(|| name.username.clone()),
        username: Some(name.username),
    }
}

/// The rows of one name source, or none if it fails or is too slow.
async fn names_before<T>(
    deadline: tokio::time::Instant,
    read: impl Future<Output = anyhow::Result<Vec<T>>>,
) -> Vec<T> {
    tokio::time::timeout_at(deadline, read)
        .await
        .unwrap_or_else(|elapsed| Err(elapsed.into()))
        .unwrap_or_else(|error| {
            tracing::warn!("saved account names are unavailable: {error:#}");
            Vec::new()
        })
}

/// Display names for the people in the owner and system admin access lists,
/// keyed by string ID: the profile from their last dashboard sign-in, else the
/// name saved from an earlier one, else the name this directory already shows
/// the same callers for who added the bot. Neither caller may open every
/// server's Members page, so names saved in a server's member directory are not
/// used. A person without a name, or a failed or slow read, is left out.
pub(super) async fn account_names(
    app: &ApiState,
    ids: impl IntoIterator<Item = i64>,
) -> BTreeMap<String, DirectoryNameEntry> {
    let mut names = BTreeMap::new();
    let mut unnamed = HashSet::new();
    for id in ids {
        match signed_in_name(app, id) {
            Some(name) => {
                names.insert(id.to_string(), name_entry(name));
            }
            None => {
                unnamed.insert(id.to_string());
            }
        }
    }
    if unnamed.is_empty() {
        return names;
    }
    // Both reads share the limit, so a slow one doesn't cost the other's names.
    let deadline = tokio::time::Instant::now() + NAME_LOOKUP_DEADLINE;
    let (saved, mut servers) = tokio::join!(
        names_before(deadline, db::saved_account_names(&app.db)),
        names_before(
            deadline,
            db::owner_guild_directory(&app.db, DIRECTORY_LIMIT)
        ),
    );
    for (id, name) in saved {
        let id = id.to_string();
        if unnamed.remove(&id) {
            names.insert(id, name_entry(name));
        }
    }
    // The newest name wins, even from a server the bot has since left.
    servers.sort_by_key(|server| Reverse(server.joined_at_ns));
    for server in servers {
        // The bot saves the ID as the name when Discord sent none.
        if let (Some(id), Some(display_name)) = (server.added_by, server.added_by_name)
            && display_name != id
            && unnamed.contains(&id)
        {
            names.entry(id).or_insert(DirectoryNameEntry {
                display_name,
                username: None,
            });
        }
    }
    names
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LeaveBody {
    pub(super) request_id: String,
}

fn enrollment_changed() -> (StatusCode, Json<Value>) {
    (
        StatusCode::CONFLICT,
        Json(json!({
            "error": "Server membership changed. Reload before making a new request.",
            "code": "action_enrollment_changed",
        })),
    )
}

/// Owner-only departure request. Like every guild-scoped mutation, it is bound
/// to the membership the owner reviewed: the `x-jmodguard-enrollment` token
/// from the directory row must equal the guild's current active enrollment, so
/// a rejoin since the directory loaded is refused instead of silently
/// targeting the new membership. Transactional admission then verifies that
/// enrollment, and the bot re-verifies it before dispatching the leave.
pub async fn leave(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
    Path(guild): Path<u64>,
    Json(body): Json<LeaveBody>,
) -> Result<(StatusCode, Json<db::BotAction>), (StatusCode, Json<Value>)> {
    let owner_id = owner(&app, &session).await?;
    origin(&app, &headers)?;
    let guild = guild_id(guild)?;
    let enrollment = read_active_enrollment(&app, guild).await?;
    if headers
        .get(ENROLLMENT_HEADER)
        .and_then(|value| value.to_str().ok())
        != Some(enrollment.id.as_str())
    {
        return Err(enrollment_changed());
    }
    let actor = owner_id
        .parse::<i64>()
        .ok()
        .filter(|id| *id > 0)
        .ok_or_else(|| error(StatusCode::FORBIDDEN, "bot owner required"))?;
    let (_, job_body) = app
        .commit_json_actor(actor, db::ControlOp::EnqueueBotAction {
            enrollment,
            actor,
            request: body.request_id.clone(),
            action: Action::LeaveGuild {},
            now: chrono::Utc::now().timestamp(),
            limits: app.cfg.actions.clone(),
        })
        .await
        .map_err(|failure| {
            if failure.is::<db::EnrollmentChanged>() {
                return enrollment_changed();
            }
            if let Some(key_error) = failure
                .downcast_ref::<jmodguard::bot_actions::RequestKeyError>()
            {
                let (status, code) = match key_error {
                    jmodguard::bot_actions::RequestKeyError::EnrollmentChanged => {
                        (StatusCode::CONFLICT, "action_enrollment_changed")
                    }
                    jmodguard::bot_actions::RequestKeyError::Expired => {
                        (StatusCode::GONE, "action_request_expired")
                    }
                    jmodguard::bot_actions::RequestKeyError::Invalid => {
                        (StatusCode::BAD_REQUEST, "action_request_invalid")
                    }
                };
                return (
                    status,
                    Json(json!({ "error": key_error.to_string(), "code": code })),
                );
            }
            tracing::warn!("owner leave admission failed: {failure:#}");
            error(
                StatusCode::SERVICE_UNAVAILABLE,
                "Could not queue action. Check pending actions and retry using the same request ID.",
            )
        })?;
    let job: db::BotAction = serde_json::from_value(job_body)
        .map_err(|_| error(StatusCode::SERVICE_UNAVAILABLE, "invalid queued action"))?;
    Ok((StatusCode::ACCEPTED, Json(job)))
}

/// Owner-only receipt read for a queued departure (POST so no shared cache
/// can retain a terminal state). The read binds to the guild's current active
/// enrollment like every other dashboard queue read; once the bot departs,
/// the receipt is no longer served and the directory shows the departure.
pub async fn receipt(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
    Path((guild, action_id)): Path<(u64, String)>,
) -> Result<Json<db::BotAction>, (StatusCode, Json<Value>)> {
    owner(&app, &session).await?;
    origin(&app, &headers)?;
    let guild = guild_id(guild)?;
    let enrollment = read_active_enrollment(&app, guild).await?;
    let job = db::enrolled_bot_action(&app.db, &enrollment, &action_id)
        .await
        .map_err(|failure| {
            tracing::warn!("owner receipt read failed: {failure:#}");
            error(StatusCode::SERVICE_UNAVAILABLE, "receipt unavailable")
        })?
        // The owner directory surfaces departures only; other queue rows stay
        // on their guild dashboards.
        .filter(|job| matches!(job.action, Action::LeaveGuild {}))
        .ok_or_else(|| error(StatusCode::NOT_FOUND, "action not found"))?;
    Ok(Json(job))
}

async fn read_active_enrollment(
    app: &Arc<ApiState>,
    guild: i64,
) -> Result<GuildEnrollment, (StatusCode, Json<Value>)> {
    match db::guild_enrollment(&app.db, guild).await {
        Ok(Some(enrollment)) => Ok(enrollment),
        Ok(None) => Err(error(
            StatusCode::CONFLICT,
            "The bot has no active enrollment in this server.",
        )),
        Err(failure) => {
            tracing::warn!(guild, "guild access verification unavailable: {failure:#}");
            Err(error(
                StatusCode::SERVICE_UNAVAILABLE,
                "Server access could not be verified. Try again shortly.",
            ))
        }
    }
}
