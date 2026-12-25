use super::super::tests::{seed_auth_caches, session_for_user};
use super::*;
use axum::body::Body;
use axum::http::HeaderValue;
use axum::http::header::ORIGIN;
use jmodguard::db::Db;
use tower::ServiceExt;
use tower_sessions::Session;

struct Fixture {
    app: Arc<ApiState>,
    path: std::path::PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", self.path.display()));
        }
        jmodguard::tenant::remove_sidecars(&self.path);
    }
}

fn fixture() -> Fixture {
    fixture_with_estimate(HostingEstimateConfig::default())
}

fn fixture_with_estimate(estimate: HostingEstimateConfig) -> Fixture {
    open_fixture(fixture_path(), estimate)
}

fn fixture_path() -> std::path::PathBuf {
    std::env::temp_dir().join(format!(
        "jmodguard_api_resources_{:032x}.db",
        rand::random::<u128>()
    ))
}

fn open_fixture(path: std::path::PathBuf, estimate: HostingEstimateConfig) -> Fixture {
    let db = Db::open(&path, 2).unwrap();
    let mut cfg = jmodguard::config::ApiProcessConfig::default();
    cfg.bot.owner_id = 99;
    cfg.db.path = path.clone();
    cfg.web.hosting_estimate = estimate;
    Fixture {
        app: ApiState::new(cfg, db).unwrap(),
        path,
    }
}

pub(in crate::web) async fn signed_in(app: &ApiState, user_id: u64) -> Session {
    let session = session_for_user(user_id).await;
    seed_auth_caches(app, user_id, vec![]);
    session
}

pub(in crate::web) fn origin(app: &ApiState) -> HeaderMap {
    let mut headers = HeaderMap::new();
    let origin = reqwest::Url::parse(&app.cfg.web.base_url)
        .unwrap()
        .origin()
        .ascii_serialization();
    headers.insert(ORIGIN, HeaderValue::from_str(&origin).unwrap());
    headers
}

fn range(raw: &str) -> Query<ResourcesQuery> {
    Query(ResourcesQuery {
        range: Some(raw.into()),
    })
}

async fn response_json(response: Response) -> Value {
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-type"], "application/json");
    let bytes = axum::body::to_bytes(response.into_body(), 1_048_576)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

pub(in crate::web) async fn owner_response_at(app: &Arc<ApiState>, now: DateTime<Utc>) -> Value {
    let owner = signed_in(app, app.cfg.bot.owner_id).await;
    response_json(
        overview_with_clock(app, owner, origin(app), range("1h").0, || now)
            .await
            .unwrap(),
    )
    .await
}

#[tokio::test]
async fn resources_are_owner_only_and_reject_unknown_ranges() {
    let f = fixture();
    let headers = origin(&f.app);
    let anonymous = Session::new(None, Arc::new(MemoryStore::default()), None);
    let denied = |result: Reply| result.unwrap_err().0;
    assert_eq!(
        denied(
            overview(
                State(f.app.clone()),
                anonymous,
                headers.clone(),
                range("24h")
            )
            .await
        ),
        StatusCode::UNAUTHORIZED
    );
    let nonowner = signed_in(&f.app, 42).await;
    assert_eq!(
        denied(
            overview(
                State(f.app.clone()),
                nonowner,
                headers.clone(),
                range("24h")
            )
            .await
        ),
        StatusCode::FORBIDDEN
    );
    let owner = signed_in(&f.app, 99).await;
    assert_eq!(
        denied(overview(State(f.app.clone()), owner, headers.clone(), range("90d")).await),
        StatusCode::BAD_REQUEST
    );
    let owner = signed_in(&f.app, 99).await;
    let value = response_json(
        overview(State(f.app.clone()), owner, headers, range("1h"))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(value["range"], "1h");
    assert_eq!(value["history_status"], "available");
    assert_eq!(
        value["processes"]["bot"]["current"]["availability"],
        "unavailable"
    );
    assert_eq!(
        value["processes"]["api"]["history"]["points"]
            .as_array()
            .unwrap()
            .len(),
        60
    );

    // The route is mounted for GET and POST behind the same owner check.
    let router = super::super::router(f.app.clone());
    for method in ["GET", "POST"] {
        let response = router
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method(method)
                    .uri("/api/owner/resources?range=24h")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{method}");
    }
}

#[tokio::test]
async fn owner_response_never_contains_bunny_credentials_or_resource_ids() {
    let f = fixture();
    let key = "placeholder-api-only-key";
    let id = "Placeholder-Mixed-App";
    f.app.bunny_costs.configure_for_test(|name| match name {
        "JMODGUARD_BUNNY_MC_STATS_KEY" => Some(key.into()),
        "JMODGUARD_BUNNY_MC_APP_ID" => Some(id.into()),
        _ => None,
    });
    let owner = signed_in(&f.app, 99).await;
    let body = response_json(
        overview(State(f.app.clone()), owner, origin(&f.app), range("1h"))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(body["provider"]["status"], "configured");
    assert_eq!(
        body["provider"]["magic_containers"]["configured_resources"],
        1
    );
    assert_eq!(body["provider"]["storage"]["configured_resources"], 0);
    assert_eq!(body["provider"]["cdn"]["status"], "unavailable");
    assert!(!body.to_string().contains(key));
    assert!(!body.to_string().contains(id));
}
