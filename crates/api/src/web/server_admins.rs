//! Instance-owner grants and the approved server enrollment flow.
use super::{
    ApiResult, AuthLost, NotAuthenticated, SessionStoreUnavailable, preview, require_auth,
    require_auth_for_guilds, session_owner, session_user_id, system_admins, trusted_web_origin,
};
use crate::db::{self, ControlOp};
use crate::web::state::ApiState;
use axum::Json;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;
use tower_sessions::Session;

#[derive(Debug)]
pub(super) struct Forbidden;

impl std::fmt::Display for Forbidden {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Permission to manage server enrollment is required.")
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

pub(super) async fn commit(app: &ApiState, actor: i64, op: ControlOp) -> ApiResult<Json<Value>> {
    let (unchanged, _) = app.commit_json_actor(actor, op).await?;
    Ok(Json(json!({"changed": !unchanged})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GrantBody {
    user_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GrantRevision {
    grant_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequestRevision {
    request_id: String,
}

pub async fn grants(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    owner_manage_grants(&app, &session, &headers).await?;
    Ok(Json(
        json!({"admins": db::list_server_admins(&app.db).await?}),
    ))
}

pub async fn grant(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
    Json(body): Json<GrantBody>,
) -> ApiResult<Json<Value>> {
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

pub async fn revoke(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
    Path(user_id): Path<u64>,
    Json(body): Json<GrantRevision>,
) -> ApiResult<Json<Value>> {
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
) -> ApiResult<Json<Value>> {
    enrollment_approver(&app, &session, &headers).await?;
    Ok(Json(
        json!({"requests": db::pending_server_enrollments(&app.db).await?}),
    ))
}

pub async fn approve(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
    Path(guild_id): Path<u64>,
    Json(body): Json<RequestRevision>,
) -> ApiResult<Json<Value>> {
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

pub async fn enrollments(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    check_origin(&app, &headers)?;
    let auth = require_auth(&app, &session).await?;
    let user = id(auth.discord_user_id())?;
    let (grant, requests) = db::server_admin_enrollments(&app.db, user).await?;
    let managed = auth.manageable_guilds();
    let available = db::server_enrollment_candidates(
        &app.db,
        user,
        managed
            .iter()
            .filter_map(|guild| guild.id.parse::<i64>().ok().filter(|id| *id > 0))
            .collect(),
    )
    .await?;
    let guilds = managed
        .into_iter()
        .filter(|guild| {
            guild
                .id
                .parse::<i64>()
                .is_ok_and(|id| available.contains(&id))
        })
        .map(|guild| json!({"id": guild.id, "name": guild.name}))
        .collect::<Vec<_>>();
    Ok(Json(
        json!({"grant": grant, "requests": requests, "guilds": guilds}),
    ))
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

pub async fn request(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
    Path(guild_id): Path<u64>,
    Json(body): Json<GrantRevision>,
) -> ApiResult<Json<Value>> {
    let (user_id, guild_name) = guild_actor(&app, &session, &headers, guild_id).await?;
    commit(
        &app,
        user_id,
        ControlOp::RequestServerEnrollment {
            user_id,
            guild_id: id(guild_id)?,
            grant_id: revision(body.grant_id)?,
            guild_name,
        },
    )
    .await
}

pub async fn install(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
    Path(guild_id): Path<u64>,
    Json(body): Json<RequestRevision>,
) -> ApiResult<Json<Value>> {
    let (user, _) = guild_actor(&app, &session, &headers, guild_id).await?;
    let guild_id = id(guild_id)?;
    db::verify_server_install_request(&app.db, guild_id, user, revision(body.request_id)?).await?;
    let install_url = super::oauth::guild_install_url(&app.cfg.web.oauth_client_id)
        .ok_or_else(|| anyhow::anyhow!("Discord application client ID is not configured."))?;
    let install_url = format!("{install_url}&guild_id={guild_id}&disable_guild_select=true");
    Ok(Json(json!({"install_url": install_url})))
}

pub async fn finish(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
    Path(guild_id): Path<u64>,
    Json(body): Json<RequestRevision>,
) -> ApiResult<Json<Value>> {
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetLimitBody {
    grant_id: String,
    server_limit: u32,
}

pub(super) async fn set_limit(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
    Path(user_id): Path<u64>,
    Json(body): Json<SetLimitBody>,
) -> ApiResult<Json<Value>> {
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RevokeGuildBody {
    grant_id: String,
    request_id: String,
}

pub(super) async fn revoke_guild(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
    Path((user_id, guild_id)): Path<(u64, u64)>,
    Json(body): Json<RevokeGuildBody>,
) -> ApiResult<Json<Value>> {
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
