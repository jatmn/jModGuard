#![allow(dead_code)]

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use serde_json::{Value, json};

#[derive(Serialize)]
struct TypedPayload {
    ok: bool,
}

type Reply = Result<Json<Value>, StatusCode>;

async fn untyped_signature() -> Reply {
    todo!()
}

async fn untyped_list_signature() -> Json<Vec<Value>> {
    todo!()
}

async fn untyped_body() -> Response {
    Json(json!({ "ok": true })).into_response()
}

async fn untyped_success_status() -> Response {
    (StatusCode::OK, Json(json!({ "ok": true }))).into_response()
}

async fn typed() -> Json<TypedPayload> {
    Json(TypedPayload { ok: true })
}

async fn untyped_error_status() -> Response {
    (StatusCode::CONFLICT, Json(json!({ "error": "conflict" }))).into_response()
}

fn main() {}
