//! Per-guild Discord role -> Web UI access level mappings. Only Manage Server
//! (or the guild owner) may read or change them. Settings can request the
//! separately authorized case-removal roles from the same snapshot.
use super::state::ApiState;
use super::{ApiError, ApiResult, authorize_manage_guild};
use crate::db::guild_data::{AccessLevel, AccessRole};
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tower_sessions::Session;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccessRoleWire {
    pub(super) role_id: String,
    pub(super) level: AccessLevel,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccessRolesBody {
    pub(super) roles: Vec<AccessRoleWire>,
    pub(super) revision: String,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
pub struct AccessRolesRead {
    #[serde(default)]
    pub(super) include_case_delete_roles: bool,
}

#[derive(Debug, Serialize)]
pub(super) struct AccessRolesResponse {
    pub(super) roles: Vec<AccessRoleWire>,
    pub(super) revision: String,
    pub(super) ttl_secs: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) case_delete_roles: Option<Vec<String>>,
}

#[derive(Debug, Serialize)]
pub(super) struct AccessRolesSaveResponse {
    pub(super) revision: String,
    pub(super) roles: Vec<AccessRoleWire>,
}

fn roles_wire(roles: Vec<AccessRole>) -> Vec<AccessRoleWire> {
    roles
        .into_iter()
        .map(|role| AccessRoleWire {
            role_id: role.role_id.to_string(),
            level: role.level,
        })
        .collect()
}

pub(super) async fn get_access_roles(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
    Path(guild_id): Path<u64>,
    Query(query): Query<AccessRolesRead>,
) -> ApiResult<Json<AccessRolesResponse>> {
    let auth = authorize_manage_guild(&app, &session, guild_id).await?;
    super::check_page_enrollment(&auth, guild_id, &headers)?;
    let enrollment = super::authorized_enrollment(&auth, guild_id)?;
    let (store, scope) = app.tenant.live(enrollment).await?;
    let settings = store.tenant_settings(scope).await?;
    let case_delete_roles = query.include_case_delete_roles.then(|| {
        let can_delete = super::cases::can_delete_cases(&auth, guild_id);
        super::cases::case_delete_roles_wire(settings.case_delete_roles, can_delete)
    });
    Ok(Json(AccessRolesResponse {
        roles: roles_wire(settings.access_roles),
        revision: settings.revision,
        ttl_secs: super::MEMBER_ROLES_TTL.as_secs(),
        case_delete_roles,
    }))
}

pub(super) async fn put_access_roles(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
    Path(guild_id): Path<u64>,
    Json(body): Json<AccessRolesBody>,
) -> ApiResult<Json<AccessRolesSaveResponse>> {
    let auth = authorize_manage_guild(&app, &session, guild_id).await?;
    super::check_page_enrollment(&auth, guild_id, &headers)?;
    let enrollment = super::authorized_enrollment(&auth, guild_id)?;
    if body.roles.len() > 32 {
        return Err(ApiError(anyhow::anyhow!(
            "at most 32 access roles are allowed"
        )));
    }
    let mut roles = Vec::new();
    for role in body.roles {
        let role_id = role
            .role_id
            .parse::<i64>()
            .ok()
            .filter(|id| *id > 0 && u64::try_from(*id).ok() != Some(guild_id))
            .ok_or_else(|| ApiError(anyhow::anyhow!("invalid role id")))?;
        roles.push(AccessRole {
            role_id,
            level: role.level,
        });
    }
    let scope = crate::db::ConfigurationScope::Guild(enrollment.clone()).to_wire();
    let actor = i64::try_from(auth.discord_user_id()).unwrap_or(0);
    let _ = app.tenant.live(enrollment).await?;
    let (unchanged, revision_body) = app
        .commit_json_actor(
            actor,
            crate::db::ControlOp::SetAccessRoles {
                scope,
                revision: body.revision,
                roles: roles.clone(),
            },
        )
        .await
        .map_err(ApiError::from)?;
    let revision: String = serde_json::from_value(revision_body).map_err(ApiError::from)?;
    let roles = roles_wire(roles);
    if !unchanged {
        tracing::info!(
            guild_id,
            actor,
            roles = %serde_json::json!(roles),
            "web ui access roles changed"
        );
    }
    Ok(Json(AccessRolesSaveResponse { revision, roles }))
}
