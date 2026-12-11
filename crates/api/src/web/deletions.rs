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
    DeletionState, DeletionStep, ErasurePreview, UNCONFIRMED_RETENTION_MS, VerificationMethod,
};
use crate::db::{self, ConfigurationScope, CoreErasurePreview, GuildEnrollment};
use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tower_sessions::Session;

const DAY_MS: i64 = 86_400_000;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateBody {
    pub(super) subject_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerifyBody {
    pub(super) method: VerificationMethod,
}

/// The servers whose preview the owner saw; confirmation never reaches others.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OwnerConfirmBody {
    pub(super) guilds: Vec<String>,
    /// The account the previewed counts were for; only its rows are queued.
    pub(super) subject_id: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct DeletionRetention {
    pub unconfirmed_days: i64,
    pub completed_days: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct GuildDeletionListResponse {
    pub enrollment_id: String,
    pub requests: Vec<DeletionRequest>,
    pub retention: DeletionRetention,
}

#[derive(Debug, Clone, Serialize)]
pub struct DeletionRequestResponse {
    pub request: DeletionRequest,
}

#[derive(Debug, Clone, Serialize)]
pub struct DeletionStepResponse {
    pub request: Option<DeletionRequest>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DeletionPreviewResponse {
    pub subject_id: String,
    pub guild: ErasurePreview,
    pub core: CoreErasurePreview,
}

#[derive(Debug, Clone, Serialize)]
pub struct HostedGuildInfo {
    pub guild_id: String,
    pub joined_at_ms: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct OwnerGuildDeletionRequest {
    pub guild_id: String,
    pub request: DeletionRequest,
}

#[derive(Debug, Clone, Serialize)]
pub struct OwnerGroupedDeletionRequest {
    pub request_id: String,
    pub guilds: Vec<OwnerGuildDeletionRequest>,
    pub recovery_open: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct OwnerDeletionListResponse {
    pub requests: Vec<OwnerGroupedDeletionRequest>,
    pub hosted_guilds: Vec<HostedGuildInfo>,
    pub unavailable_guilds: Vec<String>,
    pub retention: DeletionRetention,
}

#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum OwnerGuildOutcome<T> {
    Ok {
        guild_id: String,
        ok: Box<T>,
    },
    Err {
        guild_id: String,
        error: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        code: Option<&'static str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
    },
}

impl<T> OwnerGuildOutcome<T> {
    fn guild_id(&self) -> &str {
        match self {
            Self::Ok { guild_id, .. } | Self::Err { guild_id, .. } => guild_id,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum OwnerCreateResponse {
    Created {
        request_id: String,
        guilds: Vec<OwnerGuildOutcome<DeletionRequest>>,
    },
    Unreadable {
        error: String,
        code: &'static str,
        request_id: String,
        written: bool,
        existing_guilds: Vec<String>,
        guilds: Vec<OwnerGuildOutcome<DeletionRequest>>,
    },
}

#[derive(Debug, Clone, Serialize)]
pub struct OwnerGuildsResponse<T> {
    pub request_id: String,
    pub guilds: Vec<OwnerGuildOutcome<T>>,
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis().max(1)
}

pub(super) fn retention() -> DeletionRetention {
    DeletionRetention {
        unconfirmed_days: UNCONFIRMED_RETENTION_MS / DAY_MS,
        completed_days: COMPLETED_RETENTION_MS / DAY_MS,
    }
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
    recorded_at: Option<i64>,
) -> ApiResult<DeletionRequest> {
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
                recorded_at,
            },
        )
        .await
        .map_err(writer_error)?;
    Ok(serde_json::from_value(body)?)
}

async fn step_in(
    app: &ApiState,
    enrollment: GuildEnrollment,
    origin: DeletionOrigin,
    id: &DeletionRequestId,
    step: DeletionStep,
    actor: i64,
    expect_subject: Option<i64>,
) -> ApiResult<Option<DeletionRequest>> {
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
    Ok(serde_json::from_value(body)?)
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
) -> ApiResult<DeletionPreviewResponse> {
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
    Ok(DeletionPreviewResponse {
        subject_id: subject.to_string(),
        guild,
        core,
    })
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
) -> ApiResult<Json<GuildDeletionListResponse>> {
    let auth = authorize_moderator(&app, &session, guild_id).await?;
    let enrollment = authorized_enrollment(&auth, guild_id)?;
    let (store, scope) = app.tenant.live(enrollment.clone()).await?;
    let requests = store
        .deletion_requests(scope, DeletionOrigin::Guild, now_ms())
        .await?;
    Ok(Json(GuildDeletionListResponse {
        enrollment_id: enrollment.id,
        requests,
        retention: retention(),
    }))
}

pub async fn get(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
    Path((guild_id, id)): Path<(u64, String)>,
) -> ApiResult<Json<DeletionRequestResponse>> {
    let (enrollment, _) = moderator(&app, &session, &headers, guild_id).await?;
    let request = read_request(
        &app,
        enrollment,
        DeletionOrigin::Guild,
        parse_request_id(id)?,
    )
    .await?
    .ok_or(DeletionError::NotFound)?;
    Ok(Json(DeletionRequestResponse { request }))
}

/// Record a request. The browser chooses the request ID so a retry after a lost
/// response returns the same record.
pub async fn create(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
    Path((guild_id, id)): Path<(u64, String)>,
    Json(body): Json<CreateBody>,
) -> ApiResult<Json<DeletionRequestResponse>> {
    let (enrollment, actor) = moderator(&app, &session, &headers, guild_id).await?;
    let id = parse_request_id(id)?;
    let subject = parse_subject(&body.subject_id)?;
    let request = create_in(
        &app,
        enrollment,
        DeletionOrigin::Guild,
        &id,
        subject,
        actor,
        None,
    )
    .await?;
    Ok(Json(DeletionRequestResponse { request }))
}

pub async fn verify(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
    Path((guild_id, id)): Path<(u64, String)>,
    Json(body): Json<VerifyBody>,
) -> ApiResult<Json<DeletionStepResponse>> {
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
) -> ApiResult<Json<DeletionStepResponse>> {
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
) -> ApiResult<Json<DeletionStepResponse>> {
    guild_step(&app, &session, &headers, guild_id, id, DeletionStep::Retry).await
}

pub async fn cancel(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
    Path((guild_id, id)): Path<(u64, String)>,
) -> ApiResult<Json<DeletionStepResponse>> {
    guild_step(&app, &session, &headers, guild_id, id, DeletionStep::Cancel).await
}

async fn guild_step(
    app: &Arc<ApiState>,
    session: &Session,
    headers: &HeaderMap,
    guild_id: u64,
    id: String,
    step: DeletionStep,
) -> ApiResult<Json<DeletionStepResponse>> {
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
    Ok(Json(DeletionStepResponse { request }))
}

pub async fn preview(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
    Path((guild_id, id)): Path<(u64, String)>,
) -> ApiResult<Json<DeletionPreviewResponse>> {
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

/// When the bot joined this server, in the unit request timestamps use.
fn joined_at_ms(enrollment: &GuildEnrollment) -> i64 {
    enrollment.joined_at_ns / 1_000_000
}

/// An operator request takes part only in the servers that hosted the bot when
/// it began. Every row of one request records that start as `created_at_ms`
/// (see `create_deletion_request_at`), so any readable row gives the same
/// cutoff. With no readable row the start is unknown and every server counts,
/// so an unreadable server that could hold the request is never ignored.
/// Recording, every owner step, preview and the dashboard (through
/// `owner_list`'s `joined_at_ms`) all apply this one rule.
fn takes_part(enrollment: &GuildEnrollment, recorded_at: Option<i64>) -> bool {
    recorded_at.is_none_or(|at| joined_at_ms(enrollment) <= at)
}

/// Owner creates, steps and previews run one at a time, so a request's rows
/// cannot change between the account check below and the writes that follow.
static OWNER_DELETIONS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// What the account check found for one operator request.
struct Checked {
    /// Servers taking part whose request could not be read. The caller must
    /// not act there, because an unchecked row could name another account.
    unchecked: std::collections::HashMap<i64, ApiError>,
    /// The account each checked server's request names.
    subjects: std::collections::HashMap<i64, i64>,
    /// When the request began, if any row of it could be read.
    recorded_at: Option<i64>,
}

/// Refuse to act on an operator request ID that names different accounts in
/// different servers, however that came about, so verification, preview and
/// confirmation never reach a mixed group.
async fn check_one_account(
    app: &ApiState,
    hosted: &[GuildEnrollment],
    id: &DeletionRequestId,
) -> ApiResult<Checked> {
    let mut seen = None;
    let mut unreadable = Vec::new();
    let mut subjects = std::collections::HashMap::new();
    let mut recorded_at: Option<i64> = None;
    for enrollment in hosted {
        match read_request(
            app,
            enrollment.clone(),
            DeletionOrigin::Operator,
            id.clone(),
        )
        .await
        {
            Ok(Some(request)) => {
                recorded_at = Some(
                    recorded_at.map_or(request.created_at_ms, |at| at.min(request.created_at_ms)),
                );
                if let Some(subject) = request.subject_id {
                    if seen.is_some_and(|seen| seen != subject) {
                        return Err(ApiError(DeletionError::Conflict.into()));
                    }
                    seen = Some(subject);
                    subjects.insert(enrollment.guild_id, subject);
                }
            }
            Ok(None) => {}
            Err(error) => unreadable.push((enrollment, error)),
        }
    }
    // A server that joined after the request began can never hold it.
    let unchecked = unreadable
        .into_iter()
        .filter(|(enrollment, _)| takes_part(enrollment, recorded_at))
        .map(|(enrollment, error)| (enrollment.guild_id, error))
        .collect();
    Ok(Checked {
        unchecked,
        subjects,
        recorded_at,
    })
}

/// The outcome for one hosted server. Errors name the step, never the requester.
fn per_guild<T>(enrollment: &GuildEnrollment, outcome: ApiResult<T>) -> OwnerGuildOutcome<T> {
    let guild_id = enrollment.guild_id.to_string();
    match outcome {
        Ok(value) => OwnerGuildOutcome::Ok {
            guild_id,
            ok: Box::new(value),
        },
        Err(error) => {
            let mut code = None;
            let mut request_id = None;
            if let Some(deletion) = error.0.downcast_ref::<DeletionError>() {
                code = Some(match deletion {
                    DeletionError::Invalid => "deletion_invalid",
                    DeletionError::NotFound => "deletion_not_found",
                    DeletionError::State => "deletion_state",
                    DeletionError::Conflict => "deletion_conflict",
                    DeletionError::Duplicate(_) => "deletion_duplicate",
                });
                if let DeletionError::Duplicate(existing) = deletion {
                    request_id = Some(existing.as_str().to_owned());
                }
            }
            // A server without a guild store holds no request; the coded error
            // lets the owner act in the servers that hold one.
            if matches!(
                error.0.downcast_ref::<crate::tenant::TenantError>(),
                Some(crate::tenant::TenantError::Unplaced)
            ) {
                code = Some("guild_store_unplaced");
            }
            OwnerGuildOutcome::Err {
                guild_id,
                error: format!("{:#}", error.0),
                code,
                request_id,
            }
        }
    }
}

/// Operator requests grouped by request ID across hosted servers.
pub async fn owner_list(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
) -> ApiResult<Json<OwnerDeletionListResponse>> {
    owner(&app, &session, &headers).await?;
    let now = now_ms();
    let mut grouped: std::collections::BTreeMap<String, Vec<OwnerGuildDeletionRequest>> =
        Default::default();
    let mut unavailable = Vec::new();
    let hosted = hosted(&app).await?;
    // When each server joined, so a request is not reported as missing from a
    // server that joined after it was recorded.
    let hosted_guilds = hosted
        .iter()
        .map(|e| HostedGuildInfo {
            guild_id: e.guild_id.to_string(),
            joined_at_ms: joined_at_ms(e),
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
                        .push(OwnerGuildDeletionRequest {
                            guild_id: enrollment.guild_id.to_string(),
                            request: row,
                        });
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
    let requests = grouped
        .into_iter()
        .map(|(request_id, guilds)| {
            // Whether recording the request again can still fill a server it
            // missed, decided by the server clock the store's write check uses.
            let unfinished = guilds
                .iter()
                .all(|guild| guild.request.state != DeletionState::Complete);
            let recorded_at = guilds.iter().map(|guild| guild.request.created_at_ms).min();
            let recovery_open = unfinished
                && recorded_at.is_some_and(|at| crate::db::guild_data::recovery_open(at, now));
            OwnerGroupedDeletionRequest {
                request_id,
                guilds,
                recovery_open,
            }
        })
        .collect();
    Ok(Json(OwnerDeletionListResponse {
        requests,
        hosted_guilds,
        unavailable_guilds: unavailable,
        retention: retention(),
    }))
}

/// Record one operator request in every hosted server.
pub async fn owner_create(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<CreateBody>,
) -> ApiResult<(StatusCode, Json<OwnerCreateResponse>)> {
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
    // Recording it again fills only the servers that take part (`takes_part`),
    // and every row is written with the request's one start time.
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
            Err(error) => {
                unreadable.push((
                    enrollment.guild_id,
                    per_guild::<DeletionRequest>(enrollment, Err(error)),
                ));
            }
        }
    }
    // A server that joined after the request began can never hold it, so its
    // outage does not block filling the servers that take part.
    let unreadable: Vec<OwnerGuildOutcome<DeletionRequest>> = unreadable
        .into_iter()
        .filter(|(guild, _)| {
            hosted
                .iter()
                .find(|enrollment| enrollment.guild_id == *guild)
                .is_some_and(|enrollment| takes_part(enrollment, recorded_at))
        })
        .map(|(_, failure)| failure)
        .collect();
    if !unreadable.is_empty() {
        // This attempt wrote nothing. The response names each unreadable
        // server, whose earlier writes are unknown, and each readable server
        // that already holds the request from an earlier attempt.
        let names: Vec<&str> = unreadable.iter().map(OwnerGuildOutcome::guild_id).collect();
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
            Json(OwnerCreateResponse::Unreadable {
                error,
                code: "deletion_unreadable",
                request_id: id.as_str().to_owned(),
                written: false,
                existing_guilds: existing_in,
                guilds: unreadable,
            }),
        ));
    }
    // One start time for the whole request: a fresh request starts now, after
    // every listed server joined, and rows added later keep the original start.
    let started = recorded_at.unwrap_or_else(now_ms);
    let mut results = Vec::new();
    for enrollment in hosted
        .into_iter()
        .filter(|enrollment| takes_part(enrollment, recorded_at))
    {
        let outcome = create_in(
            &app,
            enrollment.clone(),
            DeletionOrigin::Operator,
            &id,
            subject,
            actor,
            Some(started),
        )
        .await;
        results.push(per_guild(&enrollment, outcome));
    }
    Ok((
        StatusCode::OK,
        Json(OwnerCreateResponse::Created {
            request_id: id.as_str().to_owned(),
            guilds: results,
        }),
    ))
}

pub async fn owner_verify(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<VerifyBody>,
) -> ApiResult<Json<OwnerGuildsResponse<Option<DeletionRequest>>>> {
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
    Json(body): Json<OwnerConfirmBody>,
) -> ApiResult<Json<OwnerGuildsResponse<Option<DeletionRequest>>>> {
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
) -> ApiResult<Json<OwnerGuildsResponse<Option<DeletionRequest>>>> {
    owner_step(&app, &session, &headers, id, DeletionStep::Retry, None).await
}

pub async fn owner_cancel(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<Json<OwnerGuildsResponse<Option<DeletionRequest>>>> {
    owner_step(&app, &session, &headers, id, DeletionStep::Cancel, None).await
}

async fn owner_step(
    app: &Arc<ApiState>,
    session: &Session,
    headers: &HeaderMap,
    id: String,
    step: DeletionStep,
    scope: Option<OwnerConfirmBody>,
) -> ApiResult<Json<OwnerGuildsResponse<Option<DeletionRequest>>>> {
    let actor = owner(app, session, headers).await?;
    let id = parse_request_id(id)?;
    // Confirmation names the previewed servers, so a server that became ready
    // after the preview is never queued with counts the owner did not see.
    let only = match scope {
        None => None,
        Some(body) => {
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
    // Cancel reaches every server, so a mixed or partly unreadable request can
    // always be withdrawn; every other step acts only where the request takes
    // part and was checked.
    let checked = if matches!(step, DeletionStep::Cancel) {
        None
    } else {
        Some(check_one_account(app, &hosted, &id).await?)
    };
    let recorded_at = checked.as_ref().and_then(|checked| checked.recorded_at);
    let (mut unchecked, subjects) = checked
        .map(|checked| (checked.unchecked, checked.subjects))
        .unwrap_or_default();
    let mut results = Vec::new();
    // A selected server the bot left after the preview still gets an outcome.
    for guild in only.iter().flatten() {
        if !hosted
            .iter()
            .any(|enrollment| enrollment.guild_id == *guild)
        {
            results.push(OwnerGuildOutcome::Err {
                guild_id: guild.to_string(),
                error: "the bot no longer hosts this server".to_owned(),
                code: None,
                request_id: None,
            });
        }
    }
    for enrollment in hosted {
        let selected = only
            .as_ref()
            .is_none_or(|only| only.contains(&enrollment.guild_id));
        if !selected {
            continue;
        }
        // A server that joined after the request began holds no row of it.
        if !takes_part(&enrollment, recorded_at) {
            if only.is_some() {
                results.push(per_guild(
                    &enrollment,
                    Err(ApiError(DeletionError::NotFound.into())),
                ));
            }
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
    Ok(Json(OwnerGuildsResponse {
        request_id: id.as_str().to_owned(),
        guilds: results,
    }))
}

pub async fn owner_preview(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<Json<OwnerGuildsResponse<DeletionPreviewResponse>>> {
    owner(&app, &session, &headers).await?;
    let id = parse_request_id(id)?;
    let _serial = OWNER_DELETIONS.lock().await;
    let hosted = hosted(&app).await?;
    // A server whose request could not be checked is never previewed, even if
    // a later read succeeds; its error blocks confirmation. A server that
    // joined after the request began holds no row and is left out.
    let Checked {
        mut unchecked,
        recorded_at,
        ..
    } = check_one_account(&app, &hosted, &id).await?;
    let mut results = Vec::new();
    for enrollment in hosted {
        if !takes_part(&enrollment, recorded_at) {
            continue;
        }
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
    Ok(Json(OwnerGuildsResponse {
        request_id: id.as_str().to_owned(),
        guilds: results,
    }))
}
