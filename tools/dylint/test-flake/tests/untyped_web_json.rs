#![allow(dead_code)]

use std::collections::{BTreeMap, HashMap};

use axum::Json as AxumJson;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use serde_json::{Map, Value as DynVal, json};

#[derive(Serialize)]
struct TypedPayload {
    ok: bool,
}

#[derive(Serialize)]
struct LocalNewtype<T>(T);

#[derive(Serialize)]
struct RawWrapper(serde_json::Value);

struct ApiError(String);
struct BackupErrorResponse(Box<Response>);
struct FakeError;
struct StatusHolderError(StatusCode);
struct Greeting;

fn status_for_request() -> StatusCode {
    StatusCode::OK
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status = StatusCode::CONFLICT;
        (status, axum::Json(json!({ "error": "conflict" }))).into_response()
    }
}

impl IntoResponse for Greeting {
    fn into_response(self) -> Response {
        (status_for_request(), axum::Json(json!({ "ok": true }))).into_response()
    }
}

impl IntoResponse for BackupErrorResponse {
    fn into_response(self) -> Response {
        *self.0
    }
}

impl FakeError {
    fn sneaky_inherent(status: StatusCode) -> Response {
        (status, axum::Json(json!({ "ok": true }))).into_response()
    }
}

impl IntoResponse for StatusHolderError {
    fn into_response(self) -> Response {
        (self.0, axum::Json(json!({ "ok": true }))).into_response()
    }
}

const OK_STATUS_CONST: StatusCode = StatusCode::OK;
const CONFLICT_STATUS_CONST: StatusCode = StatusCode::CONFLICT;

type ApiResult<T> = Result<T, ApiError>;
type LocalReply = ApiResult<axum::Json<serde_json::Value>>;
type SneakyReply<E> = Result<axum::Json<serde_json::Value>, E>;
type JsonResult<T> = ApiResult<axum::Json<T>>;

mod shared {
    use super::ApiResult;
    pub type ImportedReply = ApiResult<axum::Json<serde_json::Value>>;
}

fn wrap_generic_json<T>(payload: T) -> axum::Json<T> {
    axum::Json(payload)
}

fn respond_generic_json<T: Serialize>(payload: T) -> Response {
    axum::Json(payload).into_response()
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

async fn err_bare_json_untyped() -> Result<axum::Json<TypedPayload>, axum::Json<serde_json::Value>>
{
    todo!()
}

async fn async_tuple_untyped() -> (StatusCode, axum::Json<serde_json::Value>) {
    (StatusCode::OK, axum::Json(json!({ "ok": true })))
}

fn bare_json_untyped() -> axum::Json<serde_json::Value> {
    axum::Json(json!({ "ok": true }))
}

fn sync_tuple_taking_value(
    status: StatusCode,
    payload: serde_json::Value,
) -> (StatusCode, axum::Json<serde_json::Value>) {
    (status, axum::Json(payload))
}

async fn untyped_map() -> ApiResult<axum::Json<Map<String, serde_json::Value>>> {
    todo!()
}

async fn untyped_hashmap() -> ApiResult<axum::Json<HashMap<String, serde_json::Value>>> {
    todo!()
}

async fn untyped_btreemap() -> ApiResult<axum::Json<BTreeMap<String, serde_json::Value>>> {
    todo!()
}

async fn untyped_vec() -> ApiResult<axum::Json<Vec<serde_json::Value>>> {
    todo!()
}

async fn untyped_local_newtype() -> ApiResult<axum::Json<LocalNewtype<serde_json::Value>>> {
    todo!()
}

async fn untyped_raw_wrapper() -> ApiResult<axum::Json<RawWrapper>> {
    todo!()
}

type DeeplyNestedValue =
    Option<Vec<Box<Option<Vec<Box<Option<Vec<Box<Option<serde_json::Value>>>>>>>>>>;

async fn deeply_nested_untyped() -> ApiResult<axum::Json<DeeplyNestedValue>> {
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

async fn body_response_existing_json(existing: axum::Json<serde_json::Value>) -> Response {
    existing.into_response()
}

async fn body_response_existing_ufcs(existing: axum::Json<serde_json::Value>) -> Response {
    IntoResponse::into_response(existing)
}

async fn body_response_existing_ok_tuple(existing: axum::Json<serde_json::Value>) -> Response {
    (StatusCode::OK, existing).into_response()
}

async fn body_response_ok_status() -> Response {
    let payload: serde_json::Value = json!({ "ok": true });
    (StatusCode::OK, axum::Json(payload)).into_response()
}

async fn body_response_ok_const() -> Response {
    (OK_STATUS_CONST, axum::Json(json!({ "ok": true }))).into_response()
}

async fn body_response_ok_let() -> Response {
    let ok_status = StatusCode::OK;
    (ok_status, axum::Json(json!({ "ok": true }))).into_response()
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

async fn body_via_generic_json_helper() -> Response {
    wrap_generic_json(json!({ "ok": true })).into_response()
}

async fn body_via_generic_response_helper() -> Response {
    respond_generic_json(json!({ "ok": true }))
}

fn sync_error_helper_with_ok_status() -> (StatusCode, axum::Json<serde_json::Value>) {
    (StatusCode::OK, axum::Json(json!({ "ok": true })))
}

async fn direct_err_dynamic_status(
    status: StatusCode,
) -> Result<axum::Json<TypedPayload>, (StatusCode, axum::Json<serde_json::Value>)> {
    Err((status, axum::Json(json!({ "error": "maybe 2xx" }))))
}

async fn call_error_helper_with_ok(
    dynamic_status: StatusCode,
) -> Result<axum::Json<TypedPayload>, (StatusCode, axum::Json<serde_json::Value>)> {
    if dynamic_status.is_success() {
        return Err(error_helper(StatusCode::OK, "not an error"));
    }
    Err(error_helper(dynamic_status, "unproven status"))
}

async fn call_error_helper_ok_into_response() -> Response {
    error_helper(StatusCode::OK, "not an error").into_response()
}

async fn map_ok_closure_dynamic_status(
    input: Result<(), ()>,
    status: StatusCode,
) -> Result<Response, ()> {
    input.map(|()| (status, axum::Json(json!({ "ok": true }))).into_response())
}

fn closure_handler_untyped() {
    let _handler = || async { axum::Json(json!({ "ok": true })) };
}

// --- Negative cases (NONE of these may be flagged) ---

async fn typed_handler() -> ApiResult<axum::Json<TypedPayload>> {
    Ok(axum::Json(TypedPayload { ok: true }))
}

async fn typed_generic_handler() -> JsonResult<TypedPayload> {
    Ok(axum::Json(TypedPayload { ok: true }))
}

async fn typed_via_generic_helpers() -> Response {
    let _ = wrap_generic_json(TypedPayload { ok: true });
    respond_generic_json(TypedPayload { ok: true })
}

async fn typed_with_untyped_error_side(
    flag: bool,
    maybe: Option<TypedPayload>,
) -> Result<axum::Json<TypedPayload>, (StatusCode, axum::Json<serde_json::Value>)> {
    let payload = maybe.ok_or_else(|| error_helper(StatusCode::NOT_FOUND, "missing"))?;
    let _ = Err::<(), ()>(()).map_err(|()| {
        let (status, code) = if flag {
            (StatusCode::CONFLICT, "conflict")
        } else {
            (StatusCode::GONE, "gone")
        };
        (status, axum::Json(json!({ "error": code })))
    });
    if !flag {
        return Err((
            StatusCode::BAD_REQUEST,
            axum::Json(json!({ "error": "bad" })),
        ));
    }
    Ok(axum::Json(payload))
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
    let _ = error_helper(StatusCode::NOT_FOUND, "missing").into_response();
    (
        StatusCode::CONFLICT,
        axum::Json(json!({ "error": "conflict" })),
    )
        .into_response()
}

async fn response_with_const_and_local_4xx_error() -> Response {
    let local_err = StatusCode::FORBIDDEN;
    let _ = (
        CONFLICT_STATUS_CONST,
        axum::Json(json!({ "error": "const" })),
    )
        .into_response();
    let _ = backup_json_error(StatusCode::BAD_REQUEST, "bad");
    (local_err, axum::Json(json!({ "error": "local" }))).into_response()
}

async fn result_response_with_5xx_error() -> ApiResult<Response> {
    Ok((
        StatusCode::SERVICE_UNAVAILABLE,
        axum::Json(json!({ "error": "maintenance" })),
    )
        .into_response())
}

fn main() {}
