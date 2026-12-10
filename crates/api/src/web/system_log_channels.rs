//! Global system log routing. This API never inherits guild permissions.

use super::{ApiResult, server_admins};
use crate::db::{self, ControlOp, SystemLogDestinationRow};
use crate::web::state::ApiState;
use axum::Json;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tower_sessions::Session;

#[derive(Debug, Serialize)]
pub struct Destinations {
    pub(super) destinations: Vec<SystemLogDestinationRow>,
}

pub async fn list(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
) -> ApiResult<Json<Destinations>> {
    server_admins::enrollment_approver(&app, &session, &headers).await?;
    Ok(Json(Destinations {
        destinations: db::system_log_destinations(&app.db).await?,
    }))
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SaveDestination {
    pub(super) enrollment_id: String,
    // Required field. An explicit null revokes the destination.
    pub(super) channel_id: serde_json::Value,
}

pub(super) fn parse_channel_id(value: serde_json::Value) -> ApiResult<Option<i64>> {
    match value {
        serde_json::Value::Null => Ok(None),
        serde_json::Value::String(id) => {
            Ok(Some(server_admins::id(id.parse().map_err(|_| {
                anyhow::anyhow!("Invalid Discord channel ID.")
            })?)?))
        }
        _ => Err(anyhow::anyhow!("Invalid Discord channel ID.").into()),
    }
}

pub(super) async fn save(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
    Path(guild_id): Path<u64>,
    Json(body): Json<SaveDestination>,
) -> ApiResult<Json<server_admins::ChangedResponse>> {
    let actor = server_admins::enrollment_approver(&app, &session, &headers).await?;
    let guild_id = server_admins::id(guild_id)?;
    let enrollment = db::guild_enrollment(&app.db, guild_id)
        .await?
        .filter(|enrollment| enrollment.id == body.enrollment_id)
        .ok_or(db::EnrollmentChanged)?;
    let channel_id = parse_channel_id(body.channel_id)?;
    server_admins::commit(
        &app,
        actor,
        ControlOp::SetSystemLogDestination {
            enrollment,
            channel_id,
        },
    )
    .await
}
