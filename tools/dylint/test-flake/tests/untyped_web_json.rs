#![allow(dead_code)]

use axum::Json as AxumJson;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use serde_json::{Map, Value as DynVal, json};

#[derive(Serialize)]
struct TypedPayload {
    ok: bool,
}

struct ApiError;
struct BackupErrorResponse(Box<Response>);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status = StatusCode::CONFLICT;
        (status, axum::Json(json!({ "error": "conflict" }))).into_response()
    }
}

type ApiResult<T> = Result<T, ApiError>;
type LocalReply = ApiResult<axum::Json<serde_json::Value>>;
type SneakyReply<E> = Result<axum::Json<serde_json::Value>, E>;
type JsonResult<T> = ApiResult<axum::Json<T>>;

mod shared {
    use super::ApiResult;
    pub type ImportedReply = ApiResult<axum::Json<serde_json::Value>>;
}

// --- Positive cases (every one MUST be flagged) ---

async fn direct_untyped() -> ApiResult<axum::Json<serde_json::Value>> {
    Ok(axum::Json(json!({ "ok": true })))
}

async fn aliased_untyped() -> ApiResult<AxumJson<DynVal>> {
    todo!()
}

async fn via_reply_alias() -> LocalReply {
    todo!()
}

async fn via_generic_untyped_alias() -> SneakyReply<ApiError> {
    todo!()
}

async fn via_generic_json_wrapper() -> JsonResult<serde_json::Value> {
    todo!()
}

async fn via_imported_alias() -> shared::ImportedReply {
    todo!()
}

async fn ok_tuple_untyped() -> ApiResult<(StatusCode, axum::Json<serde_json::Value>)> {
    todo!()
}

async fn async_tuple_untyped() -> (StatusCode, axum::Json<serde_json::Value>) {
    (StatusCode::OK, axum::Json(json!({ "ok": true })))
}

fn bare_json_untyped() -> axum::Json<serde_json::Value> {
    axum::Json(json!({ "ok": true }))
}

async fn untyped_map() -> ApiResult<axum::Json<Map<String, serde_json::Value>>> {
    todo!()
}

async fn untyped_vec() -> ApiResult<axum::Json<Vec<serde_json::Value>>> {
    todo!()
}

async fn hidden_into_response_untyped() -> impl IntoResponse {
    axum::Json(json!({ "ok": true }))
}

async fn body_response_struct_lit() -> Response {
    axum::Json {
        0: json!({ "ok": true }),
    }
    .into_response()
}

async fn body_response_bare_json() -> Response {
    axum::Json(json!({ "ok": true })).into_response()
}

async fn body_response_ok_status() -> Response {
    let payload: serde_json::Value = json!({ "ok": true });
    (StatusCode::OK, axum::Json(payload)).into_response()
}

async fn body_response_dynamic_status_in_handler(status: StatusCode) -> Response {
    (status, axum::Json(json!({ "ok": true }))).into_response()
}

async fn body_response_json_from() -> Response {
    axum::Json::from(json!({ "ok": true })).into_response()
}

async fn body_response_into() -> Response {
    let body: axum::Json<serde_json::Value> = json!({ "ok": true }).into();
    body.into_response()
}

async fn body_response_map_ctor(value: Option<serde_json::Value>) -> Response {
    value
        .map(axum::Json)
        .map(IntoResponse::into_response)
        .unwrap_or_else(|| StatusCode::NO_CONTENT.into_response())
}

fn sync_error_helper_with_ok_status() -> (StatusCode, axum::Json<serde_json::Value>) {
    (StatusCode::OK, axum::Json(json!({ "ok": true })))
}

async fn map_ok_closure_dynamic_status(
    input: Result<(), ()>,
    status: StatusCode,
) -> Result<Response, ()> {
    input.map(|()| (status, axum::Json(json!({ "ok": true }))).into_response())
}

// --- Negative cases (NONE of these may be flagged) ---

async fn typed_handler() -> ApiResult<axum::Json<TypedPayload>> {
    Ok(axum::Json(TypedPayload { ok: true }))
}

async fn typed_generic_handler() -> JsonResult<TypedPayload> {
    Ok(axum::Json(TypedPayload { ok: true }))
}

async fn typed_with_untyped_error_side(
    status: StatusCode,
) -> Result<axum::Json<TypedPayload>, (StatusCode, axum::Json<serde_json::Value>)> {
    if status.is_client_error() {
        return Err((status, axum::Json(json!({ "error": "bad" }))));
    }
    let _ = Err::<(), ()>(()).map_err(|()| (status, axum::Json(json!({ "error": "mapped" }))));
    Ok(axum::Json(TypedPayload { ok: true }))
}

fn error_helper(status: StatusCode, msg: &str) -> (StatusCode, axum::Json<serde_json::Value>) {
    (status, axum::Json(json!({ "error": msg })))
}

fn backup_json_error(status: StatusCode, msg: &str) -> BackupErrorResponse {
    BackupErrorResponse(Box::new(
        (status, axum::Json(json!({ "error": msg }))).into_response(),
    ))
}

async fn response_with_4xx_error() -> Response {
    (
        StatusCode::CONFLICT,
        axum::Json(json!({ "error": "conflict" })),
    )
        .into_response()
}

async fn result_response_with_5xx_error() -> ApiResult<Response> {
    Ok((
        StatusCode::SERVICE_UNAVAILABLE,
        axum::Json(json!({ "error": "maintenance" })),
    )
        .into_response())
}

fn main() {}
