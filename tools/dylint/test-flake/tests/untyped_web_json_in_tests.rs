#![allow(dead_code)]

use axum::Json;
use serde_json::{Value, json};

async fn mock_test_server_handler() -> Json<Value> {
    Json(json!({ "token": "fixture-only" }))
}

#[test]
fn untyped_json_is_allowed_in_test_harnesses() {
    let _ = mock_test_server_handler;
}
