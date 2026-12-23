//! Instance-owner grants and the approved server enrollment flow.
use super::cases::DirectoryNameEntry;
use super::directory::{account_names, save_account_name};
use super::{
    ApiResult, AuthLost, NotAuthenticated, SessionStoreUnavailable, preview, require_auth,
    require_auth_for_guilds, session_owner, session_user_id, system_admins, trusted_web_origin,
};
use crate::db::{self, ControlOp};
use crate::web::state::ApiState;
use axum::Json;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Arc;
use tower_sessions::Session;

#[derive(Debug)]
pub(super) struct Forbidden;

impl std::fmt::Display for Forbidden {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("You do not have permission to perform this action.")
    }
}

impl std::error::Error for Forbidden {}

fn check_origin(app: &ApiState, headers: &HeaderMap) -> ApiResult<()> {
    if trusted_web_origin(&app.cfg, headers) && preview::current().is_none() {
        Ok(())
    } else {
        Err(Forbidden.into())
    }
}

pub(super) async fn owner_manage_grants(
    app: &ApiState,
    session: &Session,
    headers: &HeaderMap,
) -> ApiResult<i64> {
    check_origin(app, headers)?;
    let auth = session_owner(app, session).await.map_err(|error| {
        if error.0.is::<NotAuthenticated>()
            || error.0.is::<AuthLost>()
            || error.0.is::<SessionStoreUnavailable>()
        {
            error
        } else {
            Forbidden.into()
        }
    })?;
    id(auth.discord_user_id())
}

pub(super) async fn enrollment_approver(
    app: &ApiState,
    session: &Session,
    headers: &HeaderMap,
) -> ApiResult<i64> {
    check_origin(app, headers)?;
    let user_id = session_user_id(app, session).await?;
    let actor = id(user_id)?;
    if user_id == app.cfg.bot.owner_id || system_admins::has_access(app, actor).await? {
        Ok(actor)
    } else {
        Err(Forbidden.into())
    }
}

pub(super) fn id(raw: u64) -> ApiResult<i64> {
    i64::try_from(raw)
        .ok()
        .filter(|id| *id > 0)
        .ok_or_else(|| anyhow::anyhow!("Invalid Discord ID.").into())
}

pub(super) fn revision(raw: String) -> ApiResult<String> {
    if raw.len() == 32
        && raw
            .bytes()
            .all(|value| value.is_ascii_digit() || (b'a'..=b'f').contains(&value))
    {
        Ok(raw)
    } else {
        Err(anyhow::anyhow!("Invalid grant or request ID.").into())
    }
}

#[derive(Debug, Serialize)]
pub(super) struct ChangedResponse {
    pub(super) changed: bool,
}

#[derive(Debug, Serialize)]
pub(super) struct InstallUrlResponse {
    pub(super) install_url: String,
}

pub(super) async fn commit(
    app: &Arc<ApiState>,
    actor: i64,
    op: ControlOp,
) -> ApiResult<Json<ChangedResponse>> {
    // These put the person on an access list, which can then keep their name.
    let listed = match &op {
        ControlOp::GrantSystemAdmin { user_id }
        | ControlOp::GrantServerAdmin { user_id }
        | ControlOp::ApplyForServerEnrollment { user_id, .. } => Some(*user_id),
        _ => None,
    };
    let (unchanged, _) = app.commit_json_actor(actor, op).await?;
    if let Some(user_id) = listed {
        save_account_name(app, user_id);
    }
    Ok(Json(ChangedResponse {
        changed: !unchanged,
    }))
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GrantBody {
    pub(super) user_id: String,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GrantRevision {
    pub(super) grant_id: String,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequestRevision {
    pub(super) request_id: String,
}

#[derive(Debug, Serialize)]
pub(super) struct ServerAdminsListResponse {
    pub(super) admins: Vec<db::ManagedServerAdmin>,
    pub(super) names: BTreeMap<String, DirectoryNameEntry>,
}

#[derive(Serialize)]
pub struct EnrollmentReviewResponse {
    #[serde(flatten)]
    pub(super) queue: db::ServerEnrollmentReviewQueue,
    pub(super) names: BTreeMap<String, DirectoryNameEntry>,
}

pub(super) async fn grants(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
) -> ApiResult<Json<ServerAdminsListResponse>> {
    owner_manage_grants(&app, &session, &headers).await?;
    let admins = db::list_server_admins(&app.db).await?;
    let names = account_names(&app, admins.iter().map(|admin| admin.grant.user_id)).await;
    Ok(Json(ServerAdminsListResponse { admins, names }))
}

pub(super) async fn grant(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
    Json(body): Json<GrantBody>,
) -> ApiResult<Json<ChangedResponse>> {
    let actor = enrollment_approver(&app, &session, &headers).await?;
    let user_id = id(body
        .user_id
        .parse()
        .map_err(|_| anyhow::anyhow!("Invalid Discord user ID."))?)?;
    if u64::try_from(user_id) == Ok(app.cfg.bot.owner_id) {
        return Err(anyhow::anyhow!("The instance owner already has enrollment access.").into());
    }
    commit(&app, actor, ControlOp::GrantServerAdmin { user_id }).await
}

pub(super) async fn revoke(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
    Path(user_id): Path<u64>,
    Json(body): Json<GrantRevision>,
) -> ApiResult<Json<ChangedResponse>> {
    let actor = owner_manage_grants(&app, &session, &headers).await?;
    commit(
        &app,
        actor,
        ControlOp::RevokeServerAdmin {
            user_id: id(user_id)?,
            grant_id: revision(body.grant_id)?,
        },
    )
    .await
}

pub async fn pending(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
) -> ApiResult<Json<EnrollmentReviewResponse>> {
    enrollment_approver(&app, &session, &headers).await?;
    let queue = db::server_enrollment_review_queue(&app.db).await?;
    let admins = queue.admin_requests.iter().map(|request| request.user_id);
    let servers = queue.requests.iter().map(|request| request.user_id);
    let names = account_names(&app, admins.chain(servers)).await;
    Ok(Json(EnrollmentReviewResponse { queue, names }))
}

pub(super) async fn approve(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
    Path(guild_id): Path<u64>,
    Json(body): Json<RequestRevision>,
) -> ApiResult<Json<ChangedResponse>> {
    let actor = enrollment_approver(&app, &session, &headers).await?;
    commit(
        &app,
        actor,
        ControlOp::ApproveServerEnrollment {
            guild_id: id(guild_id)?,
            request_id: revision(body.request_id)?,
        },
    )
    .await
}

pub(super) async fn deny(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
    Path(guild_id): Path<u64>,
    Json(body): Json<RequestRevision>,
) -> ApiResult<Json<ChangedResponse>> {
    let actor = enrollment_approver(&app, &session, &headers).await?;
    commit(
        &app,
        actor,
        ControlOp::DenyServerEnrollment {
            guild_id: id(guild_id)?,
            request_id: revision(body.request_id)?,
        },
    )
    .await
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdminReview {
    Approve,
    Deny,
}

pub(super) async fn review_admin_request(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
    Path((user, decision)): Path<(u64, AdminReview)>,
    Json(body): Json<RequestRevision>,
) -> ApiResult<Json<ChangedResponse>> {
    let actor = enrollment_approver(&app, &session, &headers).await?;
    let user_id = id(user)?;
    let request_id = revision(body.request_id)?;
    let op = match decision {
        AdminReview::Approve => ControlOp::ApproveServerAdminRequest {
            user_id,
            request_id,
        },
        AdminReview::Deny => ControlOp::DenyServerAdminRequest {
            user_id,
            request_id,
        },
    };
    commit(&app, actor, op).await
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum ManagedGuildRole {
    Owner,
    Administrator,
    ManageServer,
}

#[derive(Debug, Serialize)]
pub(super) struct AdminRequestSummaryWire {
    pub(super) denied: bool,
}

#[derive(Debug, Serialize)]
pub(super) struct EnrollmentCandidateWire {
    pub(super) id: String,
    pub(super) name: String,
}

#[derive(Debug, Serialize)]
pub(super) struct ManagedServerWire {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) icon: Option<String>,
    pub(super) status: db::ManagedServerStatus,
    pub(super) role: ManagedGuildRole,
    pub(super) member_count: Option<i64>,
    pub(super) can_request: bool,
    pub(super) removal: Option<db::ServerEnrollmentRemoval>,
}

#[derive(Debug, Serialize)]
pub(super) struct EnrollmentsResponse {
    pub(super) grant: Option<db::ServerAdminGrant>,
    pub(super) admin_request: Option<AdminRequestSummaryWire>,
    pub(super) requests: Vec<db::ServerEnrollmentRequest>,
    pub(super) unavailable_reservations: usize,
    pub(super) guilds: Vec<EnrollmentCandidateWire>,
    pub(super) managed_servers: Vec<ManagedServerWire>,
}

fn managed_guild_role(guild: &super::oauth::DiscordGuild) -> ManagedGuildRole {
    if guild.owner {
        ManagedGuildRole::Owner
    } else if guild.administrator_permission() {
        ManagedGuildRole::Administrator
    } else {
        ManagedGuildRole::ManageServer
    }
}

pub(super) async fn enrollments(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
) -> ApiResult<Json<EnrollmentsResponse>> {
    check_origin(&app, &headers)?;
    let display = require_auth(&app, &session).await?;
    let candidates: Vec<u64> = display
        .guilds
        .iter()
        .filter_map(|guild| guild.id.parse().ok())
        .collect();
    let auth = require_auth_for_guilds(&app, &session, &candidates).await?;
    let user = id(auth.discord_user_id())?;
    let db::ServerEnrollmentProfile {
        grant,
        admin_request,
        mut requests,
        denied_requests,
    } = db::server_enrollment_profile(&app.db, user).await?;
    let managed = auth.manageable_guilds();
    let managed_by_id: std::collections::HashMap<i64, _> = managed
        .iter()
        .filter_map(|guild| {
            guild
                .id
                .parse()
                .ok()
                .filter(|id| *id > 0)
                .map(|id| (id, *guild))
        })
        .collect();
    let total_reservations = requests.len();
    requests.retain(|request| managed_by_id.contains_key(&request.guild_id));
    let unavailable_reservations = total_reservations - requests.len();
    requests.extend(
        denied_requests
            .into_iter()
            .filter_map(|(guild_id, request_id)| {
                let guild = managed_by_id.get(&guild_id)?;
                Some(db::ServerEnrollmentRequest {
                    guild_id,
                    user_id: user,
                    request_id,
                    guild_name: guild.name.clone(),
                    status: db::ServerEnrollmentStatus::Denied,
                    needs_install: false,
                    needs_admin_approval: false,
                })
            }),
    );
    let access =
        db::dashboard_profile_access(&app.db, user, managed_by_id.keys().copied().collect())
            .await?;
    let removal_supported = access
        .managed_enrollments
        .values()
        .any(|entry| entry.removal.is_some())
        && app.server_enrollment_removal_supported().await;
    let mut guilds = Vec::new();
    let mut managed_servers = Vec::new();
    for guild in managed {
        let Some(enrollment) = guild
            .id
            .parse::<i64>()
            .ok()
            .and_then(|id| access.managed_enrollments.get(&id))
        else {
            continue;
        };
        if enrollment.is_candidate {
            guilds.push(EnrollmentCandidateWire {
                id: guild.id.clone(),
                name: guild.name.clone(),
            });
        }
        managed_servers.push(ManagedServerWire {
            id: guild.id.clone(),
            name: guild.name.clone(),
            icon: guild.icon.clone(),
            status: enrollment.status,
            role: managed_guild_role(guild),
            member_count: enrollment.member_count,
            can_request: enrollment.can_request,
            removal: enrollment
                .removal
                .as_ref()
                .filter(|_| removal_supported)
                .cloned(),
        });
    }
    Ok(Json(EnrollmentsResponse {
        grant,
        admin_request: admin_request.map(|request| AdminRequestSummaryWire {
            denied: request.denied,
        }),
        requests,
        unavailable_reservations,
        guilds,
        managed_servers,
    }))
}

async fn guild_actor(
    app: &Arc<ApiState>,
    session: &Session,
    headers: &HeaderMap,
    guild: u64,
) -> ApiResult<(i64, String)> {
    check_origin(app, headers)?;
    let auth = require_auth_for_guilds(app, session, &[guild]).await?;
    let guild = guild.to_string();
    let selected = auth
        .manageable_guilds()
        .into_iter()
        .find(|candidate| candidate.id == guild)
        .ok_or(Forbidden)?;
    Ok((id(auth.discord_user_id())?, selected.name.clone()))
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnrollmentSubmission {
    pub(super) grant_id: Option<String>,
}

pub(super) async fn request(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
    Path(guild_id): Path<u64>,
    Json(body): Json<EnrollmentSubmission>,
) -> ApiResult<Json<ChangedResponse>> {
    let (user_id, guild_name) = guild_actor(&app, &session, &headers, guild_id).await?;
    let guild_id = id(guild_id)?;
    let op = match body.grant_id {
        Some(grant_id) => ControlOp::RequestServerEnrollment {
            user_id,
            guild_id,
            grant_id: revision(grant_id)?,
            guild_name,
        },
        None => ControlOp::ApplyForServerEnrollment {
            user_id,
            guild_id,
            guild_name,
        },
    };
    commit(&app, user_id, op).await
}

pub(super) async fn install(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
    Path(guild_id): Path<u64>,
    Json(body): Json<RequestRevision>,
) -> ApiResult<Json<InstallUrlResponse>> {
    let (user, _) = guild_actor(&app, &session, &headers, guild_id).await?;
    let guild_id = id(guild_id)?;
    db::verify_server_install_request(&app.db, guild_id, user, revision(body.request_id)?).await?;
    let install_url = super::oauth::guild_install_url(&app.cfg.web.oauth_client_id)
        .ok_or_else(|| anyhow::anyhow!("Discord application client ID is not configured."))?;
    let install_url = format!("{install_url}&guild_id={guild_id}&disable_guild_select=true");
    Ok(Json(InstallUrlResponse { install_url }))
}

pub(super) async fn finish(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
    Path(guild_id): Path<u64>,
    Json(body): Json<RequestRevision>,
) -> ApiResult<Json<ChangedResponse>> {
    let (user_id, _) = guild_actor(&app, &session, &headers, guild_id).await?;
    commit(
        &app,
        user_id,
        ControlOp::FinishServerEnrollment {
            user_id,
            guild_id: id(guild_id)?,
            request_id: revision(body.request_id)?,
        },
    )
    .await
}

#[derive(Debug)]
pub(super) struct RemovalUnavailable;

impl std::fmt::Display for RemovalUnavailable {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Server enrollment removal is temporarily unavailable.")
    }
}

impl std::error::Error for RemovalUnavailable {}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoveEnrollmentBody {
    pub(super) enrollment_id: String,
    pub(super) request_id: Option<String>,
}

pub(super) async fn remove(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
    Path(guild_id): Path<u64>,
    Json(body): Json<RemoveEnrollmentBody>,
) -> ApiResult<Json<ChangedResponse>> {
    let (user_id, _) = guild_actor(&app, &session, &headers, guild_id).await?;
    if !app.server_enrollment_removal_supported().await {
        return Err(RemovalUnavailable.into());
    }
    commit(
        &app,
        user_id,
        ControlOp::RemoveServerEnrollment {
            user_id,
            guild_id: id(guild_id)?,
            enrollment_id: revision(body.enrollment_id)?,
            request_id: body.request_id.map(revision).transpose()?,
        },
    )
    .await
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetLimitBody {
    pub(super) grant_id: String,
    pub(super) server_limit: u32,
}

pub(super) async fn set_limit(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
    Path(user_id): Path<u64>,
    Json(body): Json<SetLimitBody>,
) -> ApiResult<Json<ChangedResponse>> {
    let actor = owner_manage_grants(&app, &session, &headers).await?;
    commit(
        &app,
        actor,
        ControlOp::SetServerAdminLimit {
            user_id: id(user_id)?,
            grant_id: revision(body.grant_id)?,
            server_limit: body.server_limit,
        },
    )
    .await
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RevokeGuildBody {
    pub(super) grant_id: String,
    pub(super) request_id: String,
}

pub(super) async fn revoke_guild(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
    Path((user_id, guild_id)): Path<(u64, u64)>,
    Json(body): Json<RevokeGuildBody>,
) -> ApiResult<Json<ChangedResponse>> {
    let actor = owner_manage_grants(&app, &session, &headers).await?;
    commit(
        &app,
        actor,
        ControlOp::RevokeServerAdminGuild {
            user_id: id(user_id)?,
            grant_id: revision(body.grant_id)?,
            guild_id: id(guild_id)?,
            request_id: revision(body.request_id)?,
        },
    )
    .await
}
