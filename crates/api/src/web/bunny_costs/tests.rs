use super::super::{
    MemoryStore, SESSION_COOKIE_NAME, SESSION_TOKEN, SESSION_USER, Session, router_with_store,
    tests::seed_auth_caches,
};
use super::*;
use axum::{body::Body, http::Request};
use jmodguard::config::ApiProcessConfig;
use jmodguard::db::Db;
use serde_json::{Value, json};
use tower::ServiceExt as _;

#[tokio::test]
async fn bunny_startup_failure_is_reported_to_the_owner() {
    let path = std::env::temp_dir().join(format!("bunny_costs_{}.db", rand::random::<u64>()));
    let mut api_cfg = ApiProcessConfig::default();
    api_cfg.db.path = path.clone();
    api_cfg.bot.owner_id = 99;
    api_cfg.web.base_url = "https://api.example.test".into();
    let app = ApiState::new(api_cfg, Db::open(&path, 2).unwrap()).unwrap();
    let config = Config::load(|name| match name {
        "JMODGUARD_BUNNY_MC_STATS_KEY" => Some("placeholder-stats-key".into()),
        "JMODGUARD_BUNNY_MC_APP_ID" => Some("placeholder-app".into()),
        _ => None,
    });

    spawn_with_config(&app, config, "invalid-url");

    let store = MemoryStore::default();
    let session = Session::new(None, Arc::new(store.clone()), None);
    session.insert(SESSION_USER, 99u64).await.unwrap();
    session.insert(SESSION_TOKEN, "fixture").await.unwrap();
    session.save().await.unwrap();
    seed_auth_caches(&app, 99, vec![]);
    let cookie = format!("{SESSION_COOKIE_NAME}={}", session.id().unwrap());
    let request = Request::builder()
        .uri("/api/owner/resources?range=1h")
        .header("cookie", cookie)
        .header("origin", "https://api.example.test")
        .body(Body::empty())
        .unwrap();
    let response = router_with_store(Arc::clone(&app), store)
        .oneshot(request)
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["content-type"], "application/json");
    let bytes = axum::body::to_bytes(response.into_body(), 1_048_576)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        body["provider"],
        json!({"status": "unavailable", "reason": "collector_start_failed"})
    );
    drop(app);
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
    jmodguard::tenant::remove_sidecars(&path);
}
