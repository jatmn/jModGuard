//! Deletion requests. Moderators handle requests for their own server; the bot
//! owner handles a private request across every hosted server. The bot performs
//! every write and the erasure itself; see `docs/DELETION-REQUESTS.md`.
use super::state::ApiState;
use super::{
    ApiError, ApiResult, AuthCtx, authorize_moderator, authorized_enrollment,
    check_page_enrollment, session_owner, trusted_web_origin,
};
use crate::db::guild_data::{
    COMPLETED_RETENTION_MS, DeletionError, DeletionOrigin, DeletionRequest, DeletionRequestId,
    DeletionState, DeletionStep, UNCONFIRMED_RETENTION_MS, VerificationMethod,
};
use crate::db::{self, ConfigurationScope, GuildEnrollment};
use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;
use tower_sessions::Session;

const DAY_MS: i64 = 86_400_000;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateBody {
    subject_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerifyBody {
    method: VerificationMethod,
}

/// The servers whose preview the owner saw; confirmation never reaches others.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OwnerConfirmBody {
    guilds: Vec<String>,
    /// The account the previewed counts were for; only its rows are queued.
    subject_id: String,
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis().max(1)
}

fn retention() -> Value {
    json!({
        "unconfirmed_days": UNCONFIRMED_RETENTION_MS / DAY_MS,
        "completed_days": COMPLETED_RETENTION_MS / DAY_MS,
    })
}

fn parse_subject(raw: &str) -> ApiResult<i64> {
    let raw = raw.trim();
    raw.parse::<i64>()
        .ok()
        .filter(|id| *id > 0 && raw.bytes().all(|b| b.is_ascii_digit()))
        .ok_or_else(|| {
            ApiError(anyhow::anyhow!(
                "enter the requester's numeric Discord user ID"
            ))
        })
}

fn parse_request_id(raw: String) -> ApiResult<DeletionRequestId> {
    DeletionRequestId::try_from(raw).map_err(|_| ApiError(DeletionError::Invalid.into()))
}

fn actor_of(auth: &AuthCtx) -> ApiResult<i64> {
    i64::try_from(auth.discord_user_id())
        .ok()
        .filter(|id| *id > 0)
        .ok_or_else(|| ApiError(anyhow::Error::new(super::NotAuthenticated)))
}

/// A moderator of this server, bound to the membership the page loaded.
async fn moderator(
    app: &Arc<ApiState>,
    session: &Session,
    headers: &HeaderMap,
    guild_id: u64,
) -> ApiResult<(GuildEnrollment, i64)> {
    let auth = authorize_moderator(app, session, guild_id).await?;
    check_page_enrollment(&auth, guild_id, headers)?;
    let enrollment = authorized_enrollment(&auth, guild_id)?;
    Ok((enrollment, actor_of(&auth)?))
}

/// Deletion errors keep their type across the control link; see `control::failure_reply`.
fn writer_error(error: anyhow::Error) -> ApiError {
    match error
        .chain()
        .find_map(|cause| cause.downcast_ref::<DeletionError>())
    {
        Some(DeletionError::Duplicate(id)) => ApiError(DeletionError::Duplicate(id.clone()).into()),
        Some(DeletionError::Invalid) => ApiError(DeletionError::Invalid.into()),
        Some(DeletionError::NotFound) => ApiError(DeletionError::NotFound.into()),
        Some(DeletionError::State) => ApiError(DeletionError::State.into()),
        Some(DeletionError::Conflict) => ApiError(DeletionError::Conflict.into()),
        None => ApiError(error),
    }
}

async fn create_in(
    app: &ApiState,
    enrollment: GuildEnrollment,
    origin: DeletionOrigin,
    id: &DeletionRequestId,
    subject: i64,
    actor: i64,
) -> ApiResult<Value> {
    let (_, body) = app
        .commit_json_actor(
            actor,
            db::ControlOp::CreateDeletionRequest {
                scope: ConfigurationScope::Guild(enrollment).to_wire(),
                origin,
                request_id: id.as_str().to_owned(),
                subject_id: subject,
                actor_id: actor,
                now: now_ms(),
            },
        )
        .await
        .map_err(writer_error)?;
    Ok(body)
}

async fn step_in(
    app: &ApiState,
    enrollment: GuildEnrollment,
    origin: DeletionOrigin,
    id: &DeletionRequestId,
    step: DeletionStep,
    actor: i64,
    expect_subject: Option<i64>,
) -> ApiResult<Value> {
    let (_, body) = app
        .commit_json_actor(
            actor,
            db::ControlOp::StepDeletionRequest {
                scope: ConfigurationScope::Guild(enrollment).to_wire(),
                origin,
                request_id: id.as_str().to_owned(),
                step,
                actor_id: actor,
                now: now_ms(),
                expect_subject,
            },
        )
        .await
        .map_err(writer_error)?;
    Ok(body)
}

async fn read_request(
    app: &ApiState,
    enrollment: GuildEnrollment,
    origin: DeletionOrigin,
    id: DeletionRequestId,
) -> ApiResult<Option<DeletionRequest>> {
    let (store, scope) = app.tenant.live(enrollment).await?;
    Ok(store.deletion_request(scope, origin, id, now_ms()).await?)
}

/// What erasure would change in one server. Only a verified request reveals this,
/// so an entered ID alone never discloses whether the account has data.
async fn preview_in(
    app: &ApiState,
    enrollment: GuildEnrollment,
    origin: DeletionOrigin,
    id: DeletionRequestId,
) -> ApiResult<Value> {
    let request = read_request(app, enrollment.clone(), origin, id)
        .await?
        .ok_or(DeletionError::NotFound)?;
    let subject = match (request.state, request.subject_id) {
        (DeletionState::Verifying, _) | (DeletionState::Complete, _) | (_, None) => {
            return Err(ApiError(DeletionError::State.into()));
        }
        (_, Some(subject)) => subject,
    };
    let (store, scope) = app.tenant.live(enrollment.clone()).await?;
    let guild = store.deletion_preview(scope, subject).await?;
    let core = db::user_erasure_core_preview(&app.db, enrollment, subject).await?;
    Ok(json!({ "subject_id": subject.to_string(), "guild": guild, "core": core }))
}

// ---------------------------------------------------------------------------
// Server moderators
// ---------------------------------------------------------------------------

/// This server's requests, newest first. POST read so no cache retains it.
/// Like the configuration read, it returns the membership token that the page's
/// later reads and writes must present; a moderator without dashboard access
/// has no other way to load it.
pub async fn list(
    State(app): State<Arc<ApiState>>,
    session: Session,
    Path(guild_id): Path<u64>,
) -> ApiResult<Json<Value>> {
    let auth = authorize_moderator(&app, &session, guild_id).await?;
    let enrollment = authorized_enrollment(&auth, guild_id)?;
    let (store, scope) = app.tenant.live(enrollment.clone()).await?;
    let requests = store
        .deletion_requests(scope, DeletionOrigin::Guild, now_ms())
        .await?;
    Ok(Json(json!({
        "enrollment_id": enrollment.id,
        "requests": requests,
        "retention": retention(),
    })))
}

pub async fn get(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
    Path((guild_id, id)): Path<(u64, String)>,
) -> ApiResult<Json<Value>> {
    let (enrollment, _) = moderator(&app, &session, &headers, guild_id).await?;
    let request = read_request(
        &app,
        enrollment,
        DeletionOrigin::Guild,
        parse_request_id(id)?,
    )
    .await?
    .ok_or(DeletionError::NotFound)?;
    Ok(Json(json!({ "request": request })))
}

/// Record a request. The browser chooses the request ID so a retry after a lost
/// response returns the same record.
pub async fn create(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
    Path((guild_id, id)): Path<(u64, String)>,
    Json(body): Json<CreateBody>,
) -> ApiResult<Json<Value>> {
    let (enrollment, actor) = moderator(&app, &session, &headers, guild_id).await?;
    let id = parse_request_id(id)?;
    let subject = parse_subject(&body.subject_id)?;
    let request = create_in(&app, enrollment, DeletionOrigin::Guild, &id, subject, actor).await?;
    Ok(Json(json!({ "request": request })))
}

pub async fn verify(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
    Path((guild_id, id)): Path<(u64, String)>,
    Json(body): Json<VerifyBody>,
) -> ApiResult<Json<Value>> {
    guild_step(
        &app,
        &session,
        &headers,
        guild_id,
        id,
        DeletionStep::Verify(body.method),
    )
    .await
}

pub async fn confirm(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
    Path((guild_id, id)): Path<(u64, String)>,
) -> ApiResult<Json<Value>> {
    guild_step(
        &app,
        &session,
        &headers,
        guild_id,
        id,
        DeletionStep::Confirm,
    )
    .await
}

pub async fn retry(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
    Path((guild_id, id)): Path<(u64, String)>,
) -> ApiResult<Json<Value>> {
    guild_step(&app, &session, &headers, guild_id, id, DeletionStep::Retry).await
}

pub async fn cancel(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
    Path((guild_id, id)): Path<(u64, String)>,
) -> ApiResult<Json<Value>> {
    guild_step(&app, &session, &headers, guild_id, id, DeletionStep::Cancel).await
}

async fn guild_step(
    app: &Arc<ApiState>,
    session: &Session,
    headers: &HeaderMap,
    guild_id: u64,
    id: String,
    step: DeletionStep,
) -> ApiResult<Json<Value>> {
    let (enrollment, actor) = moderator(app, session, headers, guild_id).await?;
    let id = parse_request_id(id)?;
    let request = step_in(
        app,
        enrollment,
        DeletionOrigin::Guild,
        &id,
        step,
        actor,
        None,
    )
    .await?;
    Ok(Json(json!({ "request": request })))
}

pub async fn preview(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
    Path((guild_id, id)): Path<(u64, String)>,
) -> ApiResult<Json<Value>> {
    let (enrollment, _) = moderator(&app, &session, &headers, guild_id).await?;
    Ok(Json(
        preview_in(
            &app,
            enrollment,
            DeletionOrigin::Guild,
            parse_request_id(id)?,
        )
        .await?,
    ))
}

// ---------------------------------------------------------------------------
// Bot owner: one private request across every hosted server
// ---------------------------------------------------------------------------

/// Owner routes deny like the other owner-only families: 403, without guild data.
#[derive(Debug)]
pub enum OwnerRequired {
    Owner,
    Origin,
}
impl std::fmt::Display for OwnerRequired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Owner => "bot owner required",
            Self::Origin => "untrusted request origin",
        })
    }
}
impl std::error::Error for OwnerRequired {}

async fn owner(app: &Arc<ApiState>, session: &Session, headers: &HeaderMap) -> ApiResult<i64> {
    let auth = match session_owner(app, session).await {
        Ok(auth) => auth,
        Err(failure)
            if failure.0.is::<super::SessionStoreUnavailable>()
                || failure.0.is::<super::AuthLost>()
                || failure.0.is::<super::NotAuthenticated>() =>
        {
            return Err(failure);
        }
        Err(_) => return Err(ApiError(OwnerRequired::Owner.into())),
    };
    if !trusted_web_origin(&app.cfg, headers) {
        return Err(ApiError(OwnerRequired::Origin.into()));
    }
    actor_of(&auth)
}

async fn hosted(app: &ApiState) -> ApiResult<Vec<GuildEnrollment>> {
    Ok(db::list_active_guild_enrollments(&app.db).await?)
}

/// Owner creates, steps and previews run one at a time, so a request's rows
/// cannot change between the account check below and the writes that follow.
/// When the bot joined this server, in the unit request timestamps use. The
/// owner list and owner create both decide request participation with it.
fn joined_at_ms(enrollment: &GuildEnrollment) -> i64 {
    enrollment.joined_at_ns / 1_000_000
}

static OWNER_DELETIONS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Refuse to act on an operator request ID that names different accounts in
/// different servers, however that came about, so verification, preview and
/// confirmation never reach a mixed group. Returns the servers whose request
/// could not be read; the caller must not act there, because an unchecked row
/// could name another account. Also returns the account each checked server's
/// request names.
async fn check_one_account(
    app: &ApiState,
    hosted: &[GuildEnrollment],
    id: &DeletionRequestId,
) -> ApiResult<(
    std::collections::HashMap<i64, ApiError>,
    std::collections::HashMap<i64, i64>,
)> {
    let mut seen = None;
    let mut unchecked = std::collections::HashMap::new();
    let mut subjects = std::collections::HashMap::new();
    for enrollment in hosted {
        match read_request(
            app,
            enrollment.clone(),
            DeletionOrigin::Operator,
            id.clone(),
        )
        .await
        {
            Ok(Some(DeletionRequest {
                subject_id: Some(subject),
                ..
            })) => {
                if seen.is_some_and(|seen| seen != subject) {
                    return Err(ApiError(DeletionError::Conflict.into()));
                }
                seen = Some(subject);
                subjects.insert(enrollment.guild_id, subject);
            }
            Ok(_) => {}
            Err(error) => {
                unchecked.insert(enrollment.guild_id, error);
            }
        }
    }
    Ok((unchecked, subjects))
}

/// The outcome for one hosted server. Errors name the step, never the requester.
fn per_guild(enrollment: &GuildEnrollment, outcome: ApiResult<Value>) -> Value {
    let guild_id = enrollment.guild_id.to_string();
    match outcome {
        Ok(value) => json!({ "guild_id": guild_id, "ok": value }),
        Err(error) => {
            let mut body = json!({ "guild_id": guild_id, "error": format!("{:#}", error.0) });
            if let Some(deletion) = error.0.downcast_ref::<DeletionError>() {
                body["code"] = json!(match deletion {
                    DeletionError::Invalid => "deletion_invalid",
                    DeletionError::NotFound => "deletion_not_found",
                    DeletionError::State => "deletion_state",
                    DeletionError::Conflict => "deletion_conflict",
                    DeletionError::Duplicate(_) => "deletion_duplicate",
                });
                if let DeletionError::Duplicate(existing) = deletion {
                    body["request_id"] = json!(existing.as_str());
                }
            }
            // A server without a guild store holds no request; the coded error
            // lets the owner act in the servers that hold one.
            if matches!(
                error.0.downcast_ref::<crate::tenant::TenantError>(),
                Some(crate::tenant::TenantError::Unplaced)
            ) {
                body["code"] = json!("guild_store_unplaced");
            }
            body
        }
    }
}

/// Operator requests grouped by request ID across hosted servers.
pub async fn owner_list(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    owner(&app, &session, &headers).await?;
    let now = now_ms();
    let mut grouped: std::collections::BTreeMap<String, Vec<Value>> = Default::default();
    let mut unavailable = Vec::new();
    let hosted = hosted(&app).await?;
    // When each server joined, so a request is not reported as missing from a
    // server that joined after it was recorded.
    let hosted_guilds: Vec<Value> = hosted
        .iter()
        .map(|e| {
            json!({
                "guild_id": e.guild_id.to_string(),
                "joined_at_ms": joined_at_ms(e),
            })
        })
        .collect();
    for enrollment in hosted {
        let rows = match app.tenant.live(enrollment.clone()).await {
            Ok((store, scope)) => {
                store
                    .deletion_requests(scope, DeletionOrigin::Operator, now)
                    .await
            }
            Err(error) => Err(error),
        };
        match rows {
            Ok(rows) => {
                for row in rows {
                    grouped
                        .entry(row.request_id.as_str().to_owned())
                        .or_default()
                        .push(
                            json!({ "guild_id": enrollment.guild_id.to_string(), "request": row }),
                        );
                }
            }
            Err(error) => {
                tracing::warn!(
                    guild_id = enrollment.guild_id,
                    "operator deletion requests unavailable: {error:#}"
                );
                unavailable.push(enrollment.guild_id.to_string());
            }
        }
    }
    let requests: Vec<Value> = grouped
        .into_iter()
        .map(|(id, guilds)| json!({ "request_id": id, "guilds": guilds }))
        .collect();
    Ok(Json(json!({
        "requests": requests,
        "hosted_guilds": hosted_guilds,
        "unavailable_guilds": unavailable,
        "retention": retention(),
    })))
}

/// Record one operator request in every hosted server.
pub async fn owner_create(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<CreateBody>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let actor = owner(&app, &session, &headers).await?;
    let id = parse_request_id(id)?;
    let subject = parse_subject(&body.subject_id)?;
    // Owner creates run one at a time, so two creates for the same request ID
    // cannot both pass the check below before either writes.
    let _serial = OWNER_DELETIONS.lock().await;
    let hosted = hosted(&app).await?;
    // One request ID names one account everywhere. Read every server before
    // writing; an unreadable server could hold the ID for another account, so
    // nothing is written until all can be read. A server not yet assigned a
    // store holds no requests, so it never blocks; its own create reports it.
    // A completed row no longer holds the Discord ID, so its request ID is
    // closed: retrying with the same account fills servers an unfinished create
    // missed, and a server missed by a request that has finished somewhere needs
    // a new request.
    //
    // A request covers the servers that hosted the bot when it was first
    // recorded. Recording it again fills only those servers, never one that
    // joined later, so the dashboard can tell which servers take part from the
    // request's first `created_at_ms` and each server's join time, even when a
    // server cannot be read. `owner_list` reports the same join times.
    let mut unreadable = Vec::new();
    let mut existing_in = Vec::new();
    let mut recorded_at: Option<i64> = None;
    for enrollment in &hosted {
        match read_request(
            &app,
            enrollment.clone(),
            DeletionOrigin::Operator,
            id.clone(),
        )
        .await
        {
            Ok(Some(existing))
                if existing.state == DeletionState::Complete
                    || existing.subject_id != Some(subject) =>
            {
                return Err(ApiError(DeletionError::Conflict.into()));
            }
            Ok(Some(existing)) => {
                existing_in.push(enrollment.guild_id.to_string());
                recorded_at = Some(
                    recorded_at.map_or(existing.created_at_ms, |at| at.min(existing.created_at_ms)),
                );
            }
            Ok(None) => {}
            Err(error)
                if matches!(
                    error.0.downcast_ref::<crate::tenant::TenantError>(),
                    Some(crate::tenant::TenantError::Unplaced)
                ) => {}
            Err(error) => unreadable.push((enrollment.guild_id, per_guild(enrollment, Err(error)))),
        }
    }
    let takes_part =
        |enrollment: &GuildEnrollment| recorded_at.is_none_or(|at| joined_at_ms(enrollment) <= at);
    // A server that joined after the request was recorded can never hold it,
    // so its outage does not block filling the servers that take part.
    let unreadable: Vec<Value> = unreadable
        .into_iter()
        .filter(|(guild, _)| {
            hosted
                .iter()
                .find(|enrollment| enrollment.guild_id == *guild)
                .is_some_and(&takes_part)
        })
        .map(|(_, failure)| failure)
        .collect();
    if !unreadable.is_empty() {
        // This attempt wrote nothing. The response names each unreadable
        // server, whose earlier writes are unknown, and each readable server
        // that already holds the request from an earlier attempt.
        let names: Vec<&str> = unreadable
            .iter()
            .filter_map(|guild| guild["guild_id"].as_str())
            .collect();
        let error = if existing_in.is_empty() {
            format!(
                "this attempt recorded nothing; these servers could not be read, so whether they already hold the request is unknown: {}",
                names.join(", ")
            )
        } else {
            format!(
                "this attempt recorded nothing; the request already exists in servers {}, and these servers could not be read, so whether they hold it is unknown: {}",
                existing_in.join(", "),
                names.join(", ")
            )
        };
        return Ok((
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "error": error,
                "code": "deletion_unreadable",
                "request_id": id.as_str(),
                "written": false,
                "existing_guilds": existing_in,
                "guilds": unreadable,
            })),
        ));
    }
    let mut results = Vec::new();
    for enrollment in hosted
        .into_iter()
        .filter(|enrollment| takes_part(enrollment))
    {
        let outcome = create_in(
            &app,
            enrollment.clone(),
            DeletionOrigin::Operator,
            &id,
            subject,
            actor,
        )
        .await;
        results.push(per_guild(&enrollment, outcome));
    }
    Ok((
        StatusCode::OK,
        Json(json!({ "request_id": id.as_str(), "guilds": results })),
    ))
}

pub async fn owner_verify(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<VerifyBody>,
) -> ApiResult<Json<Value>> {
    owner_step(
        &app,
        &session,
        &headers,
        id,
        DeletionStep::Verify(body.method),
        None,
    )
    .await
}

pub async fn owner_confirm(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> ApiResult<Json<Value>> {
    owner_step(
        &app,
        &session,
        &headers,
        id,
        DeletionStep::Confirm,
        Some(body),
    )
    .await
}

pub async fn owner_retry(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    owner_step(&app, &session, &headers, id, DeletionStep::Retry, None).await
}

pub async fn owner_cancel(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    owner_step(&app, &session, &headers, id, DeletionStep::Cancel, None).await
}

async fn owner_step(
    app: &Arc<ApiState>,
    session: &Session,
    headers: &HeaderMap,
    id: String,
    step: DeletionStep,
    scope: Option<axum::body::Bytes>,
) -> ApiResult<Json<Value>> {
    let actor = owner(app, session, headers).await?;
    let id = parse_request_id(id)?;
    // Confirmation names the previewed servers, so a server that became ready
    // after the preview is never queued with counts the owner did not see.
    let only = match scope {
        None => None,
        Some(body) => {
            let body: OwnerConfirmBody = serde_json::from_slice(&body)
                .map_err(|_| ApiError(DeletionError::Invalid.into()))?;
            let guilds = body
                .guilds
                .iter()
                .map(|guild| guild.parse::<i64>().ok().filter(|guild| *guild > 0))
                .collect::<Option<Vec<i64>>>()
                .filter(|guilds| !guilds.is_empty())
                .ok_or(ApiError(DeletionError::Invalid.into()))?;
            let subject = parse_subject(&body.subject_id)?;
            Some((guilds, subject))
        }
    };
    let approved = only.as_ref().map(|(_, subject)| *subject);
    let only = only.map(|(guilds, _)| guilds);
    let _serial = OWNER_DELETIONS.lock().await;
    let hosted = hosted(app).await?;
    let (mut unchecked, subjects) = if matches!(step, DeletionStep::Cancel) {
        Default::default()
    } else {
        check_one_account(app, &hosted, &id).await?
    };
    let mut results = Vec::new();
    // A selected server the bot left after the preview still gets an outcome.
    for guild in only.iter().flatten() {
        if !hosted
            .iter()
            .any(|enrollment| enrollment.guild_id == *guild)
        {
            results.push(json!({
                "guild_id": guild.to_string(),
                "error": "the bot no longer hosts this server",
            }));
        }
    }
    for enrollment in hosted {
        if only
            .as_ref()
            .is_some_and(|only| !only.contains(&enrollment.guild_id))
        {
            continue;
        }
        // A server whose request could not be checked is not acted on.
        if let Some(error) = unchecked.remove(&enrollment.guild_id) {
            results.push(per_guild(&enrollment, Err(error)));
            continue;
        }
        // Confirmation queues only rows for the account whose counts were shown.
        // A checked row without an account (finished, or absent) can never be
        // queued; its own step reports its state, so a retried confirmation
        // after completion is not called a conflict.
        if let Some(approved) = approved
            && subjects
                .get(&enrollment.guild_id)
                .is_some_and(|subject| *subject != approved)
        {
            results.push(per_guild(
                &enrollment,
                Err(ApiError(DeletionError::Conflict.into())),
            ));
            continue;
        }
        let outcome = step_in(
            app,
            enrollment.clone(),
            DeletionOrigin::Operator,
            &id,
            step,
            actor,
            approved,
        )
        .await;
        results.push(per_guild(&enrollment, outcome));
    }
    Ok(Json(
        json!({ "request_id": id.as_str(), "guilds": results }),
    ))
}

pub async fn owner_preview(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    owner(&app, &session, &headers).await?;
    let id = parse_request_id(id)?;
    let _serial = OWNER_DELETIONS.lock().await;
    let hosted = hosted(&app).await?;
    // A server whose request could not be checked is never previewed, even if
    // a later read succeeds; its error blocks confirmation.
    let (mut unchecked, _) = check_one_account(&app, &hosted, &id).await?;
    let mut results = Vec::new();
    for enrollment in hosted {
        if let Some(error) = unchecked.remove(&enrollment.guild_id) {
            results.push(per_guild(&enrollment, Err(error)));
            continue;
        }
        let outcome = preview_in(
            &app,
            enrollment.clone(),
            DeletionOrigin::Operator,
            id.clone(),
        )
        .await;
        results.push(per_guild(&enrollment, outcome));
    }
    Ok(Json(
        json!({ "request_id": id.as_str(), "guilds": results }),
    ))
}
