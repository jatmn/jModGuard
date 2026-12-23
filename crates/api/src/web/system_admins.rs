//! Owner controls for the two delegated enrollment approval powers.
use super::cases::DirectoryNameEntry;
use super::directory::account_names;
use super::server_admins::{ChangedResponse, commit, id, owner_manage_grants, revision};
use super::{ApiResult, GuildAccessError};
use crate::db::{self, ControlOp};
use crate::web::state::ApiState;
use axum::Json;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Arc;
use tower_sessions::Session;

pub(super) async fn has_access(app: &ApiState, actor: i64) -> ApiResult<bool> {
    db::has_system_admin_grant(&app.db, actor)
        .await
        .map_err(|error| {
            tracing::warn!("system admin access cannot be verified: {error:#}");
            GuildAccessError::Unverified.into()
        })
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GrantBody {
    pub(super) user_id: String,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RevokeBody {
    pub(super) grant_id: String,
}

#[derive(Debug, Serialize)]
pub(super) struct SystemAdminsListResponse {
    pub(super) admins: Vec<db::SystemAdminGrant>,
    pub(super) names: BTreeMap<String, DirectoryNameEntry>,
}

pub(super) async fn grants(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
) -> ApiResult<Json<SystemAdminsListResponse>> {
    owner_manage_grants(&app, &session, &headers).await?;
    let admins = db::list_system_admins(&app.db).await?;
    let names = account_names(&app, admins.iter().map(|admin| admin.user_id)).await;
    Ok(Json(SystemAdminsListResponse { admins, names }))
}

pub(super) async fn grant(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
    Json(body): Json<GrantBody>,
) -> ApiResult<Json<ChangedResponse>> {
    let actor = owner_manage_grants(&app, &session, &headers).await?;
    let user_id = id(body
        .user_id
        .parse()
        .map_err(|_| anyhow::anyhow!("Invalid Discord user ID."))?)?;
    if actor == user_id {
        return Err(anyhow::anyhow!("The instance owner already has approval access.").into());
    }
    commit(&app, actor, ControlOp::GrantSystemAdmin { user_id }).await
}

pub(super) async fn revoke(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
    Path(user_id): Path<u64>,
    Json(body): Json<RevokeBody>,
) -> ApiResult<Json<ChangedResponse>> {
    let actor = owner_manage_grants(&app, &session, &headers).await?;
    commit(
        &app,
        actor,
        ControlOp::RevokeSystemAdmin {
            user_id: id(user_id)?,
            grant_id: revision(body.grant_id)?,
        },
    )
    .await
}
