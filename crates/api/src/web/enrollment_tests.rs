//! Authenticated HTTP regressions with local OAuth responses and real SQLite.
use super::*;
use crate::db;
use axum::body::Body;
use axum::http::Request;
use jmodguard_updater::http_client_builder;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tower::ServiceExt;

#[path = "../../../bot/test_support/command_context.rs"]
mod command_context;

struct DiscordStub {
    guilds: parking_lot::Mutex<Vec<oauth::DiscordGuild>>,
    guild_responses:
        parking_lot::Mutex<std::collections::HashMap<&'static str, Arc<GuildResponseGate>>>,
    failed: AtomicBool,
    calls: AtomicUsize,
    token_calls: AtomicUsize,
    refresh_failed: AtomicBool,
    refresh_rate_limited: AtomicBool,
    refresh_server_failed: AtomicBool,
    refresh_server_retry_after: parking_lot::Mutex<Option<String>>,
    still_unauthorized: AtomicBool,
    me_unauthorized: AtomicBool,
    me_rate_limited: AtomicBool,
    spent_budget: AtomicBool,
    rate_limited: AtomicBool,
    /// Discord marked the 429 as the shared global limit, which also closes `oauth.me`.
    global_scope: AtomicBool,
    me_calls: AtomicUsize,
    retry_after: parking_lot::Mutex<String>,
    body_retry_after: parking_lot::Mutex<Option<f64>>,
    /// First page is a full 200-guild page; the following page is HTTP 429.
    limit_on_next_page: AtomicBool,
    /// `fixture-token` is rejected until `/token` issues `refreshed-token`.
    unauthorized_until_refresh: AtomicBool,
    retire_during_lookup: parking_lot::Mutex<Option<db::Db>>,
    replace_destination_during_lookup: parking_lot::Mutex<Option<db::Db>>,
    /// `/users/@me/guilds/{id}/member` role IDs; a missing guild is HTTP 404.
    member_roles: parking_lot::Mutex<std::collections::HashMap<u64, Vec<String>>>,
    member_unauthorized: AtomicBool,
    member_failed: AtomicBool,
    member_rate_limited: AtomicBool,
    member_delay: std::sync::atomic::AtomicU64,
    member_calls: AtomicUsize,
}

#[derive(Default)]
struct GuildResponseGate {
    captured: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

impl DiscordStub {
    fn rate_limit_response(&self) -> Response {
        let global = self.global_scope.load(Ordering::SeqCst);
        let mut headers = HeaderMap::new();
        let retry_after = self.retry_after.lock().clone();
        if !retry_after.is_empty() {
            headers.insert(
                axum::http::header::RETRY_AFTER,
                retry_after.parse().unwrap(),
            );
        }
        headers.insert(
            "x-ratelimit-scope",
            HeaderValue::from_static(if global { "global" } else { "user" }),
        );
        if global {
            headers.insert("x-ratelimit-global", HeaderValue::from_static("true"));
        }
        headers.insert("x-ratelimit-remaining", HeaderValue::from_static("0"));
        headers.insert("x-ratelimit-reset-after", HeaderValue::from_static("945"));
        headers.insert(
            "x-ratelimit-bucket",
            HeaderValue::from_static("fixture-bucket"),
        );
        let body = serde_json::json!({
            "global": global,
            "retry_after": *self.body_retry_after.lock(),
            "message": "PRIVATE_DISCORD_RESPONSE",
        });
        (StatusCode::TOO_MANY_REQUESTS, headers, Json(body)).into_response()
    }
}
#[derive(Clone, Copy)]
enum TokenTransport {
    Normal,
    Closed,
    Timeout,
}

struct Fixture {
    app: Arc<ApiState>,
    router: Router,
    cookie: String,
    store: MemoryStore,
    token_server: Option<tokio::task::JoinHandle<()>>,
    discord: Arc<DiscordStub>,
    server: tokio::task::JoinHandle<()>,
    path: std::path::PathBuf,
}
fn managed_guild(id: u64) -> oauth::DiscordGuild {
    oauth::DiscordGuild {
        id: id.to_string(),
        name: "fixture".into(),
        icon: None,
        owner: false,
        permissions: Some(oauth::PermissionsField::Number((1 << 5) | (1 << 2))),
    }
}
impl Fixture {
    async fn new(operator: bool) -> Self {
        Self::with_oauth_client_id(operator, "42").await
    }
    async fn with_oauth_client_id(operator: bool, oauth_client_id: &str) -> Self {
        Self::with_token_transport(operator, oauth_client_id, TokenTransport::Normal).await
    }
    async fn with_token_transport(
        operator: bool,
        oauth_client_id: &str,
        token_transport: TokenTransport,
    ) -> Self {
        let mut cfg = crate::config::ApiProcessConfig::default();
        cfg.bot.owner_id = if operator { 42 } else { 99 };
        cfg.web.oauth_client_id = oauth_client_id.into();
        Self::with_api_config(cfg, token_transport).await
    }
    async fn with_api_config(
        cfg: crate::config::ApiProcessConfig,
        token_transport: TokenTransport,
    ) -> Self {
        let discord = Arc::new(DiscordStub {
            guilds: parking_lot::Mutex::new(vec![managed_guild(10), managed_guild(20)]),
            guild_responses: parking_lot::Mutex::new(std::collections::HashMap::new()),
            failed: AtomicBool::new(false),
            calls: AtomicUsize::new(0),
            token_calls: AtomicUsize::new(0),
            refresh_failed: AtomicBool::new(false),
            refresh_rate_limited: AtomicBool::new(false),
            refresh_server_failed: AtomicBool::new(false),
            refresh_server_retry_after: parking_lot::Mutex::new(None),
            still_unauthorized: AtomicBool::new(false),
            me_unauthorized: AtomicBool::new(false),
            me_rate_limited: AtomicBool::new(false),
            spent_budget: AtomicBool::new(false),
            rate_limited: AtomicBool::new(false),
            global_scope: AtomicBool::new(false),
            me_calls: AtomicUsize::new(0),
            retry_after: parking_lot::Mutex::new("2".into()),
            body_retry_after: parking_lot::Mutex::new(None),
            limit_on_next_page: AtomicBool::new(false),
            unauthorized_until_refresh: AtomicBool::new(false),
            retire_during_lookup: parking_lot::Mutex::new(None),
            replace_destination_during_lookup: parking_lot::Mutex::new(None),
            member_roles: parking_lot::Mutex::new(std::collections::HashMap::new()),
            member_unauthorized: AtomicBool::new(false),
            member_failed: AtomicBool::new(false),
            member_rate_limited: AtomicBool::new(false),
            member_delay: std::sync::atomic::AtomicU64::new(0),
            member_calls: AtomicUsize::new(0),
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let handler = Arc::clone(&discord);
        let token_handler = Arc::clone(&discord);
        let me_handler = Arc::clone(&discord);
        let member_handler = Arc::clone(&discord);
        let routes = Router::new()
            .route(
                "/members/{guild}/member",
                get(move |axum::extract::Path(guild): axum::extract::Path<u64>| {
                    let handler = Arc::clone(&member_handler);
                    async move {
                        handler.member_calls.fetch_add(1, Ordering::SeqCst);
                        tokio::time::sleep(std::time::Duration::from_millis(handler.member_delay.load(Ordering::SeqCst))).await;
                        if handler.member_rate_limited.load(Ordering::SeqCst) {
                            return handler.rate_limit_response();
                        }
                        if handler.member_failed.load(Ordering::SeqCst) {
                            return StatusCode::SERVICE_UNAVAILABLE.into_response();
                        }
                        if handler.member_unauthorized.load(Ordering::SeqCst) {
                            return StatusCode::UNAUTHORIZED.into_response();
                        }
                        match handler.member_roles.lock().get(&guild) {
                            Some(roles) => Json(serde_json::json!({ "roles": roles })).into_response(),
                            None => StatusCode::NOT_FOUND.into_response(),
                        }
                    }
                }),
            )
            .route(
                "/token",
                axum::routing::post(move || {
                    let handler = Arc::clone(&token_handler);
                    async move {
                        handler.token_calls.fetch_add(1, Ordering::SeqCst);
                        if handler.refresh_rate_limited.load(Ordering::SeqCst) {
                            let mut headers = HeaderMap::new();
                            let retry_after = handler.retry_after.lock().clone();
                            if !retry_after.is_empty() {
                                headers.insert(axum::http::header::RETRY_AFTER, retry_after.parse().unwrap());
                            }
                            let mut body = serde_json::json!({"error": "rate limited"});
                            if let Some(seconds) = *handler.body_retry_after.lock() {
                                body["retry_after"] = serde_json::json!(seconds);
                            }
                            return (StatusCode::TOO_MANY_REQUESTS, headers, Json(body)).into_response();
                        }
                        if handler.refresh_server_failed.load(Ordering::SeqCst) {
                            let mut headers = HeaderMap::new();
                            if let Some(wait) = handler.refresh_server_retry_after.lock().as_ref() {
                                headers.insert(axum::http::header::RETRY_AFTER, wait.parse().unwrap());
                            }
                            if handler.spent_budget.load(Ordering::SeqCst) {
                                headers.insert("x-ratelimit-remaining", HeaderValue::from_static("0"));
                                headers.insert("x-ratelimit-reset-after", HeaderValue::from_static("30"));
                            }
                            return (StatusCode::SERVICE_UNAVAILABLE, headers).into_response();
                        }
                        if handler.refresh_failed.load(Ordering::SeqCst) {
                            return (StatusCode::BAD_REQUEST, Json(serde_json::json!({"error": "invalid_grant"}))).into_response();
                        }
                        Json(serde_json::json!({
                            "access_token": "refreshed-token",
                            "refresh_token": "refreshed-refresh",
                            "expires_in": 3600,
                        })).into_response()
                    }
                }),
            )
            .route(
                "/me",
                get(move |headers: HeaderMap| {
                    let handler = Arc::clone(&me_handler);
                    async move {
                        handler.me_calls.fetch_add(1, Ordering::SeqCst);
                        if handler.me_unauthorized.load(Ordering::SeqCst) {
                            return StatusCode::FORBIDDEN.into_response();
                        }
                        if handler.me_rate_limited.load(Ordering::SeqCst) {
                            return handler.rate_limit_response();
                        }
                        let id = if headers.get("authorization").and_then(|value| value.to_str().ok())
                            == Some("Bearer other-user-token")
                        {
                            "99"
                        } else {
                            "42"
                        };
                        Json(serde_json::json!({
                            "id": id,
                            "username": "live-profile",
                            "global_name": null,
                            "avatar": null
                        })).into_response()
                    }
                }),
            )
            .route(
            "/guilds",
            get(move |headers: HeaderMap, Query(query): Query<std::collections::HashMap<String, String>>| {
                let handler = Arc::clone(&handler);
                async move {
                    let bearer = headers
                        .get("authorization")
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or("");
                    if handler.unauthorized_until_refresh.load(Ordering::SeqCst)
                        && bearer != "Bearer refreshed-token"
                        || handler.still_unauthorized.load(Ordering::SeqCst)
                    {
                        handler.calls.fetch_add(1, Ordering::SeqCst);
                        return (
                            StatusCode::UNAUTHORIZED,
                            axum::http::HeaderMap::new(),
                            Json(serde_json::json!({"error": "invalid token"})),
                        )
                            .into_response();
                    }
                    assert!(
                        matches!(bearer, "Bearer fixture-token" | "Bearer refreshed-token" | "Bearer other-user-token"),
                        "{bearer}"
                    );
                    let call = handler.calls.fetch_add(1, Ordering::SeqCst);
                    if call == 0 {
                        let db = handler
                            .replace_destination_during_lookup
                            .lock()
                            .take();
                        if let Some(db) = db {
                            db::enroll_test_dashboard_guild(&db, 20, 101).await.unwrap();
                        }
                    }
                    let retire = handler.retire_during_lookup.lock().take();
                    if let Some(db) = retire {
                        db::retire_guild_enrollment(&db, 10, 100).await.unwrap();
                    }
                    if handler.failed.load(Ordering::SeqCst) {
                        return (
                            StatusCode::SERVICE_UNAVAILABLE,
                            axum::http::HeaderMap::new(),
                            Json(serde_json::json!({"error":"offline"})),
                        )
                            .into_response();
                    }
                    if handler.limit_on_next_page.load(Ordering::SeqCst) && query.contains_key("after")
                        || handler.rate_limited.load(Ordering::SeqCst)
                    {
                        return handler.rate_limit_response();
                    }
                    let guilds = if handler.limit_on_next_page.load(Ordering::SeqCst) {
                        (0..200).map(managed_guild).collect::<Vec<_>>()
                    } else if query.contains_key("after") {
                        Vec::new()
                    } else {
                        handler.guilds.lock().clone()
                    };
                    let gate = handler.guild_responses.lock().remove(bearer);
                    if let Some(gate) = gate {
                        gate.captured.notify_one();
                        gate.release.notified().await;
                    }
                    let mut headers = HeaderMap::new();
                    if handler.spent_budget.load(Ordering::SeqCst) {
                        headers.insert("x-ratelimit-remaining", HeaderValue::from_static("0"));
                        headers.insert("x-ratelimit-reset-after", HeaderValue::from_static("30"));
                    }
                    (
                        StatusCode::OK,
                        headers,
                        Json(serde_json::json!(guilds)),
                    )
                        .into_response()
                }
            }),
        );
        let server = tokio::spawn(async move {
            axum::serve(listener, routes).await.unwrap();
        });
        let (token_endpoint, token_server) = if !matches!(token_transport, TokenTransport::Normal) {
            let listener = tokio::net::TcpListener::bind((address.ip(), 0))
                .await
                .unwrap();
            let endpoint = format!("http://{}/token", listener.local_addr().unwrap());
            let handler = Arc::clone(&discord);
            let server = tokio::spawn(async move {
                let mut connections = Vec::new();
                loop {
                    let (connection, _) = listener.accept().await.unwrap();
                    handler.token_calls.fetch_add(1, Ordering::SeqCst);
                    if matches!(token_transport, TokenTransport::Timeout) {
                        connections.push(connection);
                    } else {
                        drop(connection);
                    }
                }
            });
            (endpoint, Some(server))
        } else {
            (format!("http://{address}/token"), None)
        };
        let path = std::env::temp_dir().join(format!(
            "jmodguard_api_enrollment_{:032x}.db",
            rand::random::<u128>()
        ));
        let db = db::Db::open(&path, 2).unwrap();
        let mut app = ApiState::new(cfg, db).unwrap();
        Arc::get_mut(&mut Arc::get_mut(&mut app).unwrap().oauth)
            .unwrap()
            .guilds_endpoint = Some(format!("http://{address}/guilds"));
        Arc::get_mut(&mut Arc::get_mut(&mut app).unwrap().oauth)
            .unwrap()
            .token_endpoint = Some(token_endpoint);
        Arc::get_mut(&mut Arc::get_mut(&mut app).unwrap().oauth)
            .unwrap()
            .me_endpoint = Some(format!("http://{address}/me"));
        Arc::get_mut(&mut Arc::get_mut(&mut app).unwrap().oauth)
            .unwrap()
            .member_endpoint = Some(format!("http://{address}/members"));
        if matches!(token_transport, TokenTransport::Timeout) {
            let http = http_client_builder()
                .timeout(std::time::Duration::from_secs(1))
                .build()
                .unwrap();
            Arc::get_mut(&mut Arc::get_mut(&mut app).unwrap().oauth)
                .unwrap()
                .set_http_client_for_test(http);
        }
        tests::seed_auth_caches(&app, 42, vec![managed_guild(10), managed_guild(20)]);
        let store = MemoryStore::default();
        let session = Session::new(None, Arc::new(store.clone()), None);
        session.insert(SESSION_USER, 42u64).await.unwrap();
        session
            .insert(SESSION_TOKEN, "fixture-token")
            .await
            .unwrap();
        session
            .insert(SESSION_REFRESH, "fixture-refresh")
            .await
            .unwrap();
        session.save().await.unwrap();
        let cookie = format!("{SESSION_COOKIE_NAME}={}", session.id().unwrap());
        let router = router_with_store(Arc::clone(&app), store.clone());
        Self {
            app,
            router,
            cookie,
            store,
            token_server,
            discord,
            server,
            path,
        }
    }
    async fn attach_save_writer(&mut self) -> Arc<jmodguard_bot::state::BotState> {
        self.attach_save_writer_with(Default::default()).await
    }
    async fn attach_save_writer_with(
        &mut self,
        hooks: jmodguard_bot::control_server::ListenerTestHooks,
    ) -> Arc<jmodguard_bot::state::BotState> {
        let mut cfg = crate::config::BotProcessConfig::default();
        cfg.db.path = self.path.clone();
        cfg.bot.owner_id = 42;
        cfg.bot.control_bind = "127.0.0.1:0".into();
        cfg.bot.control_secret = crate::config::ControlSecret::new("x".repeat(32));
        let bot = jmodguard_bot::state::BotState::new(cfg, self.app.db.clone()).unwrap();
        bot.install_control_actor_lookup(|actor, _| {
            (actor == 42).then_some(db::CachedGuildActor {
                guild_owner_id: 42,
                permissions: 1 << 5,
            })
        });
        bot.activation.mark_lock_held(true);
        assert!(
            db::claim_active_bot(
                &bot.db,
                bot.activation.instance(),
                jmodguard::control::now_ms(),
                Arc::new(AtomicBool::new(false)),
            )
            .await
            .unwrap()
        );
        let target = jmodguard_bot::control_server::spawn_with_test_hooks(Arc::clone(&bot), hooks)
            .unwrap()
            .unwrap();
        self.use_writer_link(target);
        bot
    }
    async fn send_request(
        &self,
        request: Request<Body>,
        check_uncacheable: bool,
        max_bytes: usize,
    ) -> (StatusCode, Value) {
        let response = self.router.clone().oneshot(request).await.unwrap();
        if check_uncacheable {
            super::assert_uncacheable_headers(response.headers());
        }
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), max_bytes)
            .await
            .unwrap();
        let body = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
        (status, body)
    }
    fn origin(&self) -> String {
        reqwest::Url::parse(&self.app.cfg.web.base_url)
            .unwrap()
            .origin()
            .ascii_serialization()
    }
    async fn enrolled(operator: bool, guilds: &[i64]) -> Self {
        let f = Self::new(operator).await;
        for &guild in guilds {
            f.enroll(guild).await;
        }
        f
    }
    async fn activated(operator: bool, guilds: &[i64]) -> Self {
        let f = Self::new(operator).await;
        f.activate_all(guilds).await;
        f
    }
    async fn activate_all(&self, guilds: &[i64]) {
        for &guild in guilds {
            self.enroll_and_activate(guild).await;
        }
    }
    async fn enrollment(&self, guild: i64) -> db::GuildEnrollment {
        db::guild_enrollment(&self.app.db, guild)
            .await
            .unwrap()
            .unwrap()
    }
    async fn live(
        &self,
        guild: i64,
    ) -> (
        db::guild_data::GuildDataStore,
        db::guild_data::GuildDataScope,
    ) {
        self.app
            .tenant
            .live(self.enrollment(guild).await)
            .await
            .unwrap()
    }
    fn session_id(&self) -> tower_sessions::session::Id {
        self.cookie.split_once('=').unwrap().1.parse().unwrap()
    }
    async fn session_cookie(
        &self,
        user_id: u64,
        token: Option<&str>,
        refresh: Option<&str>,
    ) -> String {
        let session = Session::new(None, Arc::new(self.store.clone()), None);
        session.insert(SESSION_USER, user_id).await.unwrap();
        if let Some(token) = token {
            session.insert(SESSION_TOKEN, token).await.unwrap();
        }
        if let Some(refresh) = refresh {
            session.insert(SESSION_REFRESH, refresh).await.unwrap();
        }
        session.save().await.unwrap();
        format!("{SESSION_COOKIE_NAME}={}", session.id().unwrap())
    }
    fn set_guilds(&self, guilds: Vec<oauth::DiscordGuild>) {
        *self.discord.guilds.lock() = guilds.clone();
        tests::seed_auth_caches(&self.app, 42, guilds);
    }
    fn set_guild_perms(&self, guilds: &[i64], permissions: u64) {
        let list = guilds
            .iter()
            .map(|&id| oauth::DiscordGuild {
                permissions: Some(oauth::PermissionsField::Number(permissions)),
                ..managed_guild(id as u64)
            })
            .collect();
        self.set_guilds(list);
    }
    async fn exec_guild_sql(&self, sql: &str, params: impl libsql::params::IntoParams) {
        let mut guild_path = self.path.as_os_str().to_owned();
        guild_path.push(".guild.db");
        let guild_db = libsql::Builder::new_local(std::path::PathBuf::from(guild_path))
            .build()
            .await
            .unwrap();
        guild_db
            .connect()
            .unwrap()
            .execute(sql, params)
            .await
            .unwrap();
    }
    async fn place_unreadable_store(&self, guild: i64) {
        use crate::db::guild_stores::{
            StoreId, StorePolicy, assign_initial_placement, register_store,
        };
        let store = StoreId::new();
        register_store(&self.app.db, store.clone(), StorePolicy::Shared)
            .await
            .unwrap();
        assign_initial_placement(&self.app.db, guild, store)
            .await
            .unwrap();
    }
    fn calls(&self) -> usize {
        self.discord.calls.load(Ordering::SeqCst)
    }
    fn token_calls(&self) -> usize {
        self.discord.token_calls.load(Ordering::SeqCst)
    }
    fn me_calls(&self) -> usize {
        self.discord.me_calls.load(Ordering::SeqCst)
    }
    fn member_calls(&self) -> usize {
        self.discord.member_calls.load(Ordering::SeqCst)
    }
    async fn resolve_guild_token(&self, path: &str) -> Option<String> {
        let guild = path
            .split('/')
            .nth(3)
            .and_then(|v| v.parse::<i64>().ok())
            .unwrap_or(0);
        if guild > 0 {
            db::guild_enrollment(&self.app.db, guild)
                .await
                .ok()
                .flatten()
                .map(|e| e.id)
        } else {
            None
        }
    }
    async fn request_save(
        &self,
        method: &str,
        path: &str,
        body: &Value,
        save: (&str, bool),
        enrollment: &str,
    ) -> (StatusCode, Value) {
        let req = Request::builder()
            .method(method)
            .uri(path)
            .header("cookie", &self.cookie)
            .header("content-type", "application/json")
            .header("x-jmodguard-enrollment", enrollment)
            .header("x-jmodguard-save", save.0)
            .header("x-jmodguard-save-lookup", if save.1 { "1" } else { "0" })
            .body(Body::from(body.to_string()))
            .unwrap();
        self.send_request(req, false, 4096).await
    }
    async fn save_ok(
        &self,
        method: &str,
        path: &str,
        body: &Value,
        save: (&str, bool),
        enrollment: &str,
    ) -> Value {
        let (status, reply) = self
            .request_save(method, path, body, save, enrollment)
            .await;
        assert_eq!(status, StatusCode::OK, "{method} {path}: {reply}");
        reply
    }
    fn use_writer_link(&mut self, target: std::net::SocketAddr) {
        let mut cfg = (*self.app.cfg).clone();
        cfg.db.path = self.path.clone();
        cfg.bot.control_target = target.to_string();
        cfg.bot.control_secret = crate::config::ControlSecret::new("x".repeat(32));
        let db = db::Db::open_with(cfg.db_open_options()).unwrap();
        assert!(db.is_read_only());
        let mut app = ApiState::new(cfg, db).unwrap();
        let oauth = Arc::get_mut(&mut Arc::get_mut(&mut app).unwrap().oauth).unwrap();
        oauth.guilds_endpoint = self.app.oauth.guilds_endpoint.clone();
        oauth.token_endpoint = self.app.oauth.token_endpoint.clone();
        oauth.me_endpoint = self.app.oauth.me_endpoint.clone();
        oauth.member_endpoint = self.app.oauth.member_endpoint.clone();
        tests::seed_auth_caches(&app, 42, vec![managed_guild(10), managed_guild(20)]);
        self.router = router_with_store(Arc::clone(&app), self.store.clone());
        self.app = app;
    }
    async fn request(&self, method: &str, path: &str, body: &str) -> (StatusCode, Value) {
        let token = self.resolve_guild_token(path).await;
        let mut value: Value = serde_json::from_str(body).unwrap_or(Value::Null);
        if path.ends_with("/copy") {
            let source = value["from_guild_id"].as_i64().unwrap_or(0);
            value["from_enrollment_id"] = json!(
                db::guild_enrollment(&self.app.db, source)
                    .await
                    .ok()
                    .flatten()
                    .map(|e| e.id)
            );
        }
        let owned = if value.is_null() {
            body.to_owned()
        } else {
            value.to_string()
        };
        self.request_token(method, path, &owned, token.as_deref())
            .await
    }
    async fn req_is(&self, method: &str, path: &str, body: &str, expected: u16) -> Value {
        let (status, value) = self.request(method, path, body).await;
        assert_eq!(status.as_u16(), expected, "{method} {path}: {value}");
        value
    }
    async fn req_err(
        &self,
        method: &str,
        path: &str,
        body: &str,
        expected: u16,
        code: &str,
    ) -> Value {
        let value = self.req_is(method, path, body, expected).await;
        assert_eq!(value["code"], code, "{method} {path}: {value}");
        value
    }
    async fn get_ok(&self, path: &str) -> Value {
        self.req_is("GET", path, "", 200).await
    }
    async fn get_is(&self, path: &str, expected: u16) -> Value {
        self.req_is("GET", path, "", expected).await
    }
    async fn post_ok(&self, path: &str, body: &str) -> Value {
        self.req_is("POST", path, body, 200).await
    }
    async fn post_is(&self, path: &str, body: &str, expected: u16) -> Value {
        self.req_is("POST", path, body, expected).await
    }
    async fn put_ok(&self, path: &str, body: &str) -> Value {
        self.req_is("PUT", path, body, 200).await
    }
    async fn del_ok(&self, path: &str, body: &str) -> Value {
        self.req_is("DELETE", path, body, 200).await
    }
    async fn json_is(&self, method: &str, path: &str, body: &Value, expected: u16) -> Value {
        self.req_is(method, path, &body.to_string(), expected).await
    }
    async fn json_ok(&self, method: &str, path: &str, body: &Value) -> Value {
        self.req_is(method, path, &body.to_string(), 200).await
    }
    async fn json_err(
        &self,
        method: &str,
        path: &str,
        body: &Value,
        expected: u16,
        code: &str,
    ) -> Value {
        self.req_err(method, path, &body.to_string(), expected, code)
            .await
    }
    async fn me_ok(&self) -> Value {
        self.post_ok("/api/me", "").await
    }
    async fn request_preview(
        &self,
        method: &str,
        path: &str,
        body: &str,
        preview: &str,
    ) -> (StatusCode, Value) {
        let token = self.resolve_guild_token(path).await;
        let req = Request::builder()
            .method(method)
            .uri(path)
            .header("cookie", &self.cookie)
            .header("content-type", "application/json")
            .header("x-jmodguard-enrollment", token.as_deref().unwrap_or(""))
            .header("x-jmodguard-preview", preview)
            .body(Body::from(body.to_owned()))
            .unwrap();
        self.send_request(req, false, 512 * 1024).await
    }
    async fn preview_ok(&self, method: &str, path: &str, body: &str, preview: &str) -> Value {
        let (status, value) = self.request_preview(method, path, body, preview).await;
        assert_eq!(status, StatusCode::OK, "{method} {path}: {value}");
        value
    }
    async fn preview_err(
        &self,
        method: &str,
        path: &str,
        body: &str,
        preview: &str,
        expected: u16,
        code: &str,
    ) -> Value {
        let (status, value) = self.request_preview(method, path, body, preview).await;
        assert_eq!(status.as_u16(), expected, "{method} {path}: {value}");
        assert_eq!(value["code"], code, "{method} {path}: {value}");
        value
    }
    async fn request_token(
        &self,
        method: &str,
        path: &str,
        body: &str,
        token: Option<&str>,
    ) -> (StatusCode, Value) {
        let req = Request::builder()
            .method(method)
            .uri(path)
            .header("cookie", &self.cookie)
            .header("content-type", "application/json")
            .header("x-jmodguard-enrollment", token.unwrap_or(""))
            .body(Body::from(body.to_owned()))
            .unwrap();
        self.send_request(req, true, 512 * 1024).await
    }
    async fn token_is(
        &self,
        method: &str,
        path: &str,
        body: &str,
        token: Option<&str>,
        expected: u16,
    ) -> Value {
        let (status, value) = self.request_token(method, path, body, token).await;
        assert_eq!(status.as_u16(), expected, "{method} {path}: {value}");
        value
    }
    async fn token_err(
        &self,
        method: &str,
        path: &str,
        body: &str,
        token: Option<&str>,
        expected: u16,
        code: &str,
    ) -> Value {
        let value = self.token_is(method, path, body, token, expected).await;
        assert_eq!(value["code"], code, "{method} {path}: {value}");
        value
    }
    async fn owner_for(
        &self,
        cookie: &str,
        method: &str,
        path: &str,
        body: &str,
        enrollment: Option<&str>,
    ) -> (StatusCode, Value) {
        let mut req = Request::builder()
            .method(method)
            .uri(path)
            .header("cookie", cookie)
            .header("content-type", "application/json")
            .header("origin", self.origin());
        if let Some(enrollment) = enrollment {
            req = req.header("x-jmodguard-enrollment", enrollment);
        }
        self.send_request(
            req.body(Body::from(body.to_owned())).unwrap(),
            false,
            512 * 1024,
        )
        .await
    }
    async fn owner_as_is(
        &self,
        cookie: &str,
        method: &str,
        path: &str,
        body: &str,
        expected: u16,
    ) -> Value {
        let (status, value) = self.owner_for(cookie, method, path, body, None).await;
        assert_eq!(status.as_u16(), expected, "{method} {path}: {value}");
        value
    }
    async fn owner_as_ok(&self, cookie: &str, method: &str, path: &str, body: &str) -> Value {
        self.owner_as_is(cookie, method, path, body, 200).await
    }
    async fn as_post_ok(&self, cookie: &str, path: &str, body: &str) -> Value {
        self.owner_as_is(cookie, "POST", path, body, 200).await
    }
    async fn as_post_is(&self, cookie: &str, path: &str, body: &str, expected: u16) -> Value {
        self.owner_as_is(cookie, "POST", path, body, expected).await
    }
    async fn owner_is(&self, method: &str, path: &str, body: &str, expected: u16) -> Value {
        self.owner_as_is(&self.cookie, method, path, body, expected)
            .await
    }
    async fn owner_ok(&self, method: &str, path: &str, body: &str) -> Value {
        self.owner_is(method, path, body, 200).await
    }
    async fn owner_post(&self, path: &str, body: &str) -> Value {
        self.owner_is("POST", path, body, 200).await
    }
    async fn owner_post_is(&self, path: &str, body: &str, expected: u16) -> Value {
        self.owner_is("POST", path, body, expected).await
    }
    async fn owner_err(
        &self,
        method: &str,
        path: &str,
        body: &str,
        expected: u16,
        code: &str,
    ) -> Value {
        let value = self.owner_is(method, path, body, expected).await;
        assert_eq!(value["code"], code, "{method} {path}: {value}");
        value
    }
    async fn enroll(&self, guild: i64) {
        db::enroll_test_dashboard_guild(&self.app.db, guild, 100)
            .await
            .unwrap();
    }
    async fn activate(&self, guild: i64) -> db::GuildEnrollment {
        let enrollment = self.enrollment(guild).await;
        self.app
            .tenant
            .activate(enrollment.clone())
            .await
            .unwrap()
            .unwrap();
        enrollment
    }
    async fn enroll_and_activate(&self, guild: i64) -> db::GuildEnrollment {
        self.enroll(guild).await;
        self.activate(guild).await
    }
    async fn retire(&self, guild: i64, joined_at_ns: i64) {
        db::retire_guild_enrollment(&self.app.db, guild, joined_at_ns)
            .await
            .unwrap();
    }
    async fn prefix(&self, guild: i64) -> String {
        db::get_settings(&self.app.db, guild).await.unwrap().prefix
    }
    async fn exec_batch(&self, sql: impl Into<String>) {
        let sql = sql.into();
        self.app
            .db
            .with_conn(move |conn| conn.execute_batch_bounded(&sql, 64 * 1024 * 1024))
            .await
            .unwrap();
    }
}

fn set_flag(flag: &AtomicBool, value: bool) {
    flag.store(value, Ordering::SeqCst);
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
        if let Some(server) = &self.token_server {
            server.abort();
        }
        crate::tenant::remove_sidecars(&self.path);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", self.path.display()));
        }
    }
}

struct TestDiscordActions {
    bot_user_id: Option<i64>,
    bans: parking_lot::Mutex<Vec<(i64, i64, u8, String)>>,
}

impl TestDiscordActions {
    fn allowed(bot_user_id: Option<i64>) -> Self {
        Self {
            bot_user_id,
            bans: Default::default(),
        }
    }
}

#[async_trait::async_trait]
impl jmodguard_bot::action_worker::DiscordActions for TestDiscordActions {
    fn bot_user_id(&self) -> Option<i64> {
        self.bot_user_id
    }
    async fn membership_matches(&self, _: &db::BotAction) -> anyhow::Result<bool> {
        Ok(true)
    }
    async fn authorized(&self, _: &db::BotAction) -> anyhow::Result<bool> {
        Ok(true)
    }
    async fn valid_log_channel(&self, _: i64, _: i64) -> anyhow::Result<bool> {
        Ok(true)
    }
    async fn unban(&self, _: i64, _: i64, _: &str) -> jmodguard_bot::action_worker::Outcome {
        panic!("not an unban")
    }
    async fn ban_refusal(&self, _: &db::BotAction, _: i64) -> anyhow::Result<Option<&'static str>> {
        Ok(None)
    }
    async fn ban(
        &self,
        guild: i64,
        user: i64,
        days: u8,
        reason: &str,
    ) -> jmodguard_bot::action_worker::Outcome {
        self.bans
            .lock()
            .push((guild, user, days, reason.to_owned()));
        jmodguard_bot::action_worker::Outcome {
            state: "succeeded",
            code: "banned",
        }
    }
}

fn probe_statements(probe: &db::StartupProbe, prefix: &str) -> u64 {
    probe
        .primary_labels()
        .iter()
        .filter(|label| label.starts_with(prefix))
        .map(|label| probe.primary_statements(label))
        .sum()
}

fn test_case_data(
    entry_id: i64,
    action: db::guild_data::CaseAction,
    outcome: db::guild_data::CaseOutcome,
    subject_id: i64,
    actor_id: Option<i64>,
    occurred_at_ms: i64,
    reason: Option<&str>,
) -> db::guild_data::CaseData {
    db::guild_data::CaseData {
        redacted: Default::default(),
        ban_attempt_tag: None,
        source: db::guild_data::CaseSource::DiscordAudit { entry_id },
        action,
        outcome,
        subject_id,
        actor_id,
        occurred_at_ms,
        reason: reason.map(str::to_owned),
        evidence: db::guild_data::CaseEvidence::Unavailable,
    }
}

async fn record_case_seq(
    store: &db::guild_data::GuildDataStore,
    scope: &db::guild_data::GuildDataScope,
    id: i64,
    action: db::guild_data::CaseAction,
    outcome: db::guild_data::CaseOutcome,
    (subject_id, actor_id): (i64, Option<i64>),
    (occurred_at_ms, reason): (i64, Option<&str>),
) -> db::guild_data::CaseId {
    let case_id = db::guild_data::CaseId::try_from(format!("{id:032x}")).unwrap();
    store
        .record_case(
            scope.clone(),
            case_id.clone(),
            test_case_data(
                id,
                action,
                outcome,
                subject_id,
                actor_id,
                occurred_at_ms,
                reason,
            ),
            crate::tenant::case_limits(),
        )
        .await
        .unwrap();
    case_id
}

async fn seed_operator_deletion(f: &Fixture, guild: i64, id: &str, subject: i64, now: i64) {
    let (store, scope) = f.live(guild).await;
    store
        .create_deletion_request(
            scope,
            db::guild_data::DeletionOrigin::Operator,
            db::guild_data::DeletionRequestId::try_from(id.to_owned()).unwrap(),
            subject,
            1,
            now,
        )
        .await
        .unwrap();
}

async fn observe_test_member(
    store: &db::guild_data::GuildDataStore,
    scope: &db::guild_data::GuildDataScope,
    user_id: i64,
    (username, global_name, nickname): (Option<&str>, Option<&str>, Option<&str>),
    (joined_at_ms, observed_at_ms): (i64, i64),
) {
    store
        .observe_member(
            scope.clone(),
            db::guild_data::MemberObservation {
                user_id,
                username: Some(username.map(str::to_owned)),
                global_name: Some(global_name.map(str::to_owned)),
                nickname: Some(nickname.map(str::to_owned)),
                joined_at_ms: Some(joined_at_ms),
                observed_at_ms,
                is_join: true,
            },
        )
        .await
        .unwrap();
}

fn access_role(role_id: i64, level: db::guild_data::AccessLevel) -> db::guild_data::AccessRole {
    db::guild_data::AccessRole { role_id, level }
}

async fn open_control_op(
    listener: &tokio::net::TcpListener,
    nonces: &parking_lot::Mutex<jmodguard::control::NonceWindow>,
) -> (tokio::net::TcpStream, db::ControlOp, i64, String) {
    use tokio::io::AsyncReadExt;
    let (mut stream, _) = listener.accept().await.unwrap();
    let length = stream.read_u32().await.unwrap();
    let mut frame = vec![0; length as usize];
    stream.read_exact(&mut frame).await.unwrap();
    let (op, actor, _, id) = jmodguard::control::open_frame(&[b'x'; 32], &frame, nonces).unwrap();
    (stream, op, actor, id)
}

async fn write_control_reply(stream: &mut tokio::net::TcpStream, reply: &impl serde::Serialize) {
    use tokio::io::AsyncWriteExt;
    let bytes = serde_json::to_vec(reply).unwrap();
    stream.write_u32(bytes.len() as u32).await.unwrap();
    stream.write_all(&bytes).await.unwrap();
}

async fn seed_delegated_enrollment(
    db: &db::Db,
    user_id: i64,
    guild_id: i64,
    guild_name: &str,
    approve_at: Option<i64>,
    finish: bool,
) -> (String, String) {
    db::grant_server_admin(db, user_id).await.unwrap();
    let (grant, _) = db::server_admin_enrollments(db, user_id).await.unwrap();
    db::request_server_enrollment(
        db,
        user_id,
        grant.grant_id.clone(),
        guild_id,
        guild_name.into(),
    )
    .await
    .unwrap();
    let (_, requests) = db::server_admin_enrollments(db, user_id).await.unwrap();
    let request_id = requests
        .iter()
        .find(|r| r.guild_id == guild_id)
        .unwrap()
        .request_id
        .clone();
    if let Some(at) = approve_at {
        db::approve_server_enrollment(db, guild_id, request_id.clone(), at)
            .await
            .unwrap();
    }
    if finish {
        db::finish_server_enrollment(db, guild_id, user_id, request_id.clone())
            .await
            .unwrap();
    }
    (grant.grant_id, request_id)
}

#[tokio::test]
async fn retired_and_unregistered_guild_routes_deny_even_installation_owner() {
    for operator in [false, true] {
        let f = Fixture::new(operator).await;
        // Verify denial while placed-guild payload awaits asynchronous erasure.
        f.enroll_and_activate(10).await;
        db::patch_settings(&f.app.db, 10, Some(Some("private".into())), None, None)
            .await
            .unwrap();
        f.retire(10, 100).await;
        for guild in [10, 20] {
            for suffix in [
                "config",
                "rules/anything",
                "badwords",
                "commands",
                "commands/anything",
                "templates",
                "templates/message_edit",
                "logchannels",
                "logchannels/message_edit",
                "events",
                "bans",
                "stats",
                "cases",
                "case-delete-roles",
            ] {
                let body = f
                    .req_err(
                        "GET",
                        &format!("/api/guilds/{guild}/{suffix}"),
                        "",
                        409,
                        "guild_enrollment_inactive",
                    )
                    .await;
                assert!(!body.to_string().contains("private"));
            }
            for suffix in ["config", "case-delete-roles"] {
                f.req_err(
                    "POST",
                    &format!("/api/guilds/{guild}/{suffix}"),
                    "",
                    409,
                    "guild_enrollment_inactive",
                )
                .await;
            }
        }
        for (method, suffix, body) in [
            (
                "PUT",
                "settings",
                r#"{"prefix":"changed","bot_name":"changed"}"#,
            ),
            ("DELETE", "badwords/1", ""),
            ("DELETE", "commands/anything", r#"{}"#),
            ("DELETE", "rules/anything", r#"{}"#),
            ("DELETE", "templates/message_edit", r#"{}"#),
            (
                "PUT",
                "logfilters/message_edit",
                r#"{"users":["123"],"channels":[]}"#,
            ),
            (
                "DELETE",
                "logchannels/message_edit",
                r#"{"request_id":"1000_clear"}"#,
            ),
            ("POST", "testregex", r#"{"pattern":"a","sample":"a"}"#),
            ("POST", "testbadwords", r#"{"sample":"a"}"#),
            ("POST", "badwords", r#"{"words":"a,b"}"#),
            (
                "POST",
                "unban",
                r#"{"request_id":"1000_unban","user_id":"99"}"#,
            ),
            ("DELETE", "cases/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", ""),
            (
                "PUT",
                "case-delete-roles",
                r#"{"roles":[],"revision":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}"#,
            ),
        ] {
            f.req_err(
                method,
                &format!("/api/guilds/10/{suffix}"),
                body,
                409,
                "guild_enrollment_inactive",
            )
            .await;
        }
        assert_eq!(f.prefix(10).await, "private");
        assert!(
            db::nickname_reconcile_status(&f.app.db, 10)
                .await
                .unwrap()
                .is_none()
        );
    }
}

#[tokio::test]
async fn current_enrollment_allows_access_but_live_permission_revocation_wins_over_cache() {
    let f = Fixture::enrolled(false, &[10]).await;
    f.put_ok("/api/guilds/10/settings", r#"{"prefix":"current"}"#)
        .await;
    f.get_ok("/api/guilds/10/config").await;
    expire_auth_cache(&f.app, GUILD_AUTH_CACHE_TTL).await;
    f.discord.guilds.lock().clear();
    let body = f
        .req_is(
            "PUT",
            "/api/guilds/10/settings",
            r#"{"prefix":"revoked"}"#,
            400,
        )
        .await;
    assert!(body["error"].as_str().unwrap().contains("cannot manage"));
    assert_eq!(f.prefix(10).await, "current");
    assert_eq!(f.calls(), 2);
}

#[tokio::test]
async fn copy_enforces_enrollments_source_permission_and_destination_fencing() {
    // Both enrollments are required, even when copying into global config.
    let f = Fixture::enrolled(true, &[10, 20]).await;
    db::patch_settings(&f.app.db, 10, Some(Some("source".into())), None, None)
        .await
        .unwrap();
    f.post_ok(
        "/api/guilds/20/copy",
        r#"{"from_guild_id":10,"sections":["settings"]}"#,
    )
    .await;
    f.retire(10, 100).await;
    for (dest, from) in [(0, 10), (20, 10), (10, 20)] {
        f.post_is(
            &format!("/api/guilds/{dest}/copy"),
            &format!(r#"{{"from_guild_id":{from},"sections":["settings"]}}"#),
            409,
        )
        .await;
    }
    assert_ne!(f.prefix(0).await, "source");

    // Manage permission on source is required for both guild and global destinations.
    let f = Fixture::enrolled(true, &[10, 20]).await;
    for (guild, prefix) in [(0, "global"), (10, "source"), (20, "destination")] {
        db::patch_settings(&f.app.db, guild, Some(Some(prefix.into())), None, None)
            .await
            .unwrap();
    }
    expire_auth_cache(&f.app, GUILD_AUTH_CACHE_TTL).await;
    *f.discord.guilds.lock() = vec![member_guild(10), managed_guild(20)];
    for (destination, prefix) in [(20, "destination"), (0, "global")] {
        let body = f
            .post_is(
                &format!("/api/guilds/{destination}/copy"),
                r#"{"from_guild_id":10,"sections":["settings"]}"#,
                400,
            )
            .await;
        assert_eq!(body["error"], "you cannot manage the source server");
        assert_eq!(f.prefix(destination).await, prefix);
    }

    // Destination replacement during authorization fences the copy write.
    let f = Fixture::enrolled(true, &[10, 20]).await;
    db::patch_settings(&f.app.db, 10, Some(Some("source".into())), None, None)
        .await
        .unwrap();
    *f.discord.replace_destination_during_lookup.lock() = Some(f.app.db.clone());
    f.req_err(
        "POST",
        "/api/guilds/20/copy",
        r#"{"from_guild_id":10,"sections":["settings"]}"#,
        409,
        "guild_enrollment_changed",
    )
    .await;
    assert_ne!(f.prefix(20).await, "source");
}

#[tokio::test]
async fn unavailable_membership_database_fails_closed_without_leaking_details() {
    let f = Fixture::enrolled(true, &[10]).await;
    let rename = |sql: &'static str| {
        let db = f.app.db.clone();
        async move {
            db.with_conn(move |c| c.execute_batch_bounded(sql, 64 * 1024 * 1024))
                .await
                .unwrap()
        }
    };
    rename("ALTER TABLE guild_enrollments RENAME TO private_fixture_table").await;
    let body = f
        .req_err(
            "GET",
            "/api/guilds/10/config",
            "",
            503,
            "guild_access_unverified",
        )
        .await;
    assert!(!body.to_string().contains("table"));
    f.get_ok("/api/guilds/0/config").await;
    rename("ALTER TABLE private_fixture_table RENAME TO guild_enrollments").await;
    f.get_ok("/api/guilds/10/config").await;
}

#[tokio::test]
async fn discord_failure_never_uses_cached_authority_or_retires_membership() {
    let f = Fixture::enrolled(false, &[10]).await;
    set_flag(&f.discord.failed, true);
    let (status, _) = f.request("GET", "/api/guilds/10/config", "").await;
    assert!(!status.is_success() && status != StatusCode::TOO_MANY_REQUESTS);
    assert!(
        !f.request("GET", "/api/guilds/10/config", "")
            .await
            .0
            .is_success()
    );
    assert_eq!(
        f.calls(),
        2,
        "failed fetch must not populate the authorization cache"
    );
    assert_eq!(f.token_calls(), 0);
    assert!(db::guild_enrollment(&f.app.db, 10).await.unwrap().is_some());
}

#[tokio::test]
async fn guild_list_rate_limit_is_temporary_coalesced_and_enforced_across_pages() {
    let f = Fixture::enrolled(false, &[10]).await;
    set_flag(&f.discord.rate_limited, true);
    *f.discord.body_retry_after.lock() = Some(4.5);
    let response = f
        .router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/guilds/10/cases/case-1")
                .header("cookie", &f.cookie)
                .header("content-type", "application/json")
                .header("x-jmodguard-enrollment", f.enrollment(10).await.id)
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        response
            .headers()
            .get(axum::http::header::RETRY_AFTER)
            .unwrap(),
        "5"
    );
    let body: Value = serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(body["code"], "discord_rate_limited");
    assert_eq!(body["retry_after"], 5);
    assert!(!body["error"].as_str().unwrap().contains("400"));
    assert_eq!((f.calls(), f.token_calls()), (1, 0));
    f.post_is("/api/guilds/10/cases/case-1", "{}", 429).await;
    assert_eq!(
        (f.calls(), f.token_calls()),
        (1, 0),
        "cooldown must not resend guild-list"
    );
    assert!(db::guild_enrollment(&f.app.db, 10).await.unwrap().is_some());

    // Rate limit on a later page does not authorize.
    let f = Fixture::enrolled(false, &[10]).await;
    set_flag(&f.discord.limit_on_next_page, true);
    f.req_err(
        "POST",
        "/api/guilds/10/cases/case-1",
        "{}",
        429,
        "discord_rate_limited",
    )
    .await;
    assert_eq!((f.calls(), f.token_calls()), (2, 0));
    f.post_is("/api/guilds/10/cases/case-1", "{}", 429).await;
    assert_eq!(f.calls(), 2);

    // Concurrent guild checks share one rate-limited request.
    let f = Fixture::enrolled(false, &[10]).await;
    set_flag(&f.discord.rate_limited, true);
    let ((left, _), (right, _)) = tokio::join!(
        f.request("POST", "/api/guilds/10/cases/case-1", "{}"),
        f.request("GET", "/api/guilds/10/config", "")
    );
    assert_eq!(
        (left, right),
        (StatusCode::TOO_MANY_REQUESTS, StatusCode::TOO_MANY_REQUESTS)
    );
    assert_eq!((f.calls(), f.token_calls()), (1, 0));
}

#[tokio::test]
async fn display_handles_rate_limited_and_cold_profile_cache_states() {
    // Cached guild list is kept while Discord is rate-limited.
    let f = Fixture::new(false).await;
    set_flag(&f.discord.rate_limited, true);
    assert!(!f.me_ok().await["guilds"].as_array().unwrap().is_empty());
    assert_eq!(f.calls(), 0);

    // Global rate limit blocking profile refresh still serves cached guilds.
    let f = Fixture::new(false).await;
    *f.discord.retry_after.lock() = "120".into();
    set_flag(&f.discord.rate_limited, true);
    set_flag(&f.discord.global_scope, true);
    age_user_cache(&f.app, 42);
    age_guild_cache(&f.app, 42);
    let body = f.me_ok().await;
    assert!(!body["guilds"].as_array().unwrap().is_empty());
    assert_eq!(body["user"]["id"], "42");
    assert_eq!(body["guilds"][0]["id"], "10");
    assert_eq!((f.calls(), f.me_calls()), (1, 0));

    // Cold user refreshes live when Discord is not rate-limited.
    let f = Fixture::new(false).await;
    age_user_cache(&f.app, 42);
    let body = f.me_ok().await;
    assert!(!body["guilds"].as_array().unwrap().is_empty());
    assert_eq!(body["user"]["username"], "live-profile");
    assert_eq!(body["role_discovery_incomplete"], false);
    assert_eq!((f.calls(), f.me_calls()), (0, 1));
}

fn profile_older_than_user_ttl() -> std::time::Instant {
    std::time::Instant::now()
        .checked_sub(
            USER_CACHE_TTL.max(GUILD_DISPLAY_CACHE_TTL) + std::time::Duration::from_secs(60),
        )
        .expect("profile cache must be older than the user and display ttl")
}

fn age_user_cache(app: &ApiState, user_id: u64) {
    app.user_cache
        .set_observed_at_for_test(&user_id, profile_older_than_user_ttl());
}

fn age_guild_cache(app: &ApiState, user_id: u64) {
    app.guild_cache
        .set_observed_at_for_test(&user_id, profile_older_than_user_ttl());
}

#[tokio::test]
async fn display_cache_churn_keeps_hot_users_and_evicts_cold_payloads() {
    let f = Fixture::new(false).await;
    const VISITORS: u64 = 4096;
    const FIRST_VISITOR: u64 = 1000;
    let mut hot_visits = 0;
    let observed_at = f.app.user_cache.get(&42).unwrap().0;
    for offset in 0..VISITORS {
        let user_id = FIRST_VISITOR + offset;
        let visit_at = observed_at + std::time::Duration::from_nanos(offset + 1);
        let user = DiscordUser {
            id: user_id.to_string(),
            username: "synthetic-user".into(),
            global_name: Some("Synthetic Display Name".into()),
            avatar: Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into()),
        };
        let list_len = [1, 4, 24, 200][offset as usize % 4];
        let guilds = (0..list_len)
            .map(|index| DiscordGuild {
                id: (100_000_000_000_000_000u64 + index).to_string(),
                name: "A synthetic guild with a descriptive name".into(),
                icon: Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into()),
                owner: false,
                permissions: Some(oauth::PermissionsField::String("36".into())),
            })
            .collect::<Vec<_>>();
        f.app.user_cache.insert(user_id, (visit_at, user));
        f.app.guild_cache.insert(user_id, (visit_at, guilds.into()));
        if offset.is_multiple_of(32) {
            let (status, me) = f.request("POST", "/api/me", "").await;
            assert_eq!(status, StatusCode::OK, "{me}");
            assert_eq!(me["user"]["username"], "tester");
            assert_eq!(me["guilds"][0]["id"], "10");
            hot_visits += 1;
        }
    }
    let guild_calls = f.discord.calls.load(Ordering::SeqCst);
    let profile_calls = f.discord.me_calls.load(Ordering::SeqCst);
    let (profiles, profile_bytes) = f.app.user_cache.usage();
    let (lists, guild_bytes) = f.app.guild_cache.usage();
    eprintln!(
        "Display churn: {profiles} profiles ({profile_bytes} payload bytes), {lists} guild lists ({guild_bytes} payload bytes), {hot_visits} hot hits, {profile_calls} profile calls, {guild_calls} guild calls"
    );
    assert_eq!((hot_visits, profile_calls, guild_calls), (128, 0, 0));
    assert!(
        f.app.user_cache.get(&FIRST_VISITOR).is_none(),
        "cold profile retained"
    );
    assert!(
        f.app.guild_cache.get(&FIRST_VISITOR).is_none(),
        "cold guild list retained"
    );

    f.enroll(10).await;
    assert_eq!(
        f.request("GET", "/api/guilds/10/config", "").await.0,
        StatusCode::OK
    );
    let session = refresh_state(&f).await;
    let last_guild_observation = session.lock().await.guilds.as_ref().unwrap().observed_at;
    let user = f.app.user_cache.get(&42).unwrap().1.clone();

    // Churn without returning to the once-hot user. Eviction must leave the
    // token-bound snapshot available when a request still owns the session.
    for offset in VISITORS..2 * VISITORS {
        let visitor = FIRST_VISITOR + offset;
        let visit_at = observed_at + std::time::Duration::from_nanos(offset + 1);
        f.app.user_cache.insert(visitor, (visit_at, user.clone()));
        f.app.guild_cache.insert(visitor, (visit_at, Arc::from([])));
    }
    assert!(f.app.user_cache.get(&42).is_none());
    assert!(f.app.guild_cache.get(&42).is_none());
    assert_eq!(
        session.lock().await.guilds.as_ref().unwrap().observed_at,
        last_guild_observation
    );

    *f.discord.retry_after.lock() = "120".into();
    set_flag(&f.discord.rate_limited, true);
    set_flag(&f.discord.global_scope, true);
    assert!(matches!(
        f.app.oauth.my_guilds(42, "fixture-token").await,
        Err(oauth::GuildListError::RateLimited { fresh: true, .. })
    ));
    let (status, me) = f.request("POST", "/api/me", "").await;
    assert_eq!(status, StatusCode::OK, "{me}");
    assert_eq!(me["user"]["id"], "42");
    assert_eq!(me["user"]["username"], "");
    assert_eq!(me["guilds"][0]["id"], "10");
    assert_eq!(me["role_discovery_incomplete"], false);
    assert!(
        f.app.user_cache.get(&42).is_none(),
        "fallback must not renew data"
    );
    assert!(
        f.app.guild_cache.get(&42).is_none(),
        "fallback must not renew data"
    );
    assert_eq!(f.discord.calls.load(Ordering::SeqCst), 2);
    assert_eq!(f.discord.me_calls.load(Ordering::SeqCst), 0);

    let (authorized_status, _) = f.request("GET", "/api/guilds/10/config", "").await;
    assert!(f.app.guild_cache.get(&42).is_none());
    let recovered_at = observed_at + std::time::Duration::from_nanos(2 * VISITORS + 1);
    f.app.user_cache.insert(42, (recovered_at, user));
    let (display_status, me) = f.request("POST", "/api/me", "").await;
    assert_eq!(me["guilds"][0]["id"], "10");
    assert_eq!(
        (
            authorized_status,
            display_status,
            me["role_discovery_incomplete"].as_bool()
        ),
        (StatusCode::OK, StatusCode::OK, Some(false)),
        "settings access and the current server list survive eviction during cooldown"
    );

    // Keep a last-good display list and invalidate the permission snapshot.
    // Display residency must never satisfy a marked authorization check.
    tests::seed_auth_caches(&f.app, 42, vec![managed_guild(10)]);
    db::record_access_marks(&f.app.db, vec![], vec![(10, 42)])
        .await
        .unwrap();
    assert_eq!(
        f.request("GET", "/api/guilds/10/config", "").await.0,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(f.discord.calls.load(Ordering::SeqCst), 2);
    assert!(session.lock().await.guilds.is_none());
}

#[tokio::test]
async fn display_keeps_cached_guilds_when_the_user_cache_is_cold_during_a_global_cooldown() {
    let f = Fixture::new(false).await;
    *f.discord.retry_after.lock() = "120".into();
    set_flag(&f.discord.rate_limited, true);
    set_flag(&f.discord.global_scope, true);
    assert!(matches!(
        f.app
            .oauth
            .my_guilds(42, "fixture-token")
            .await
            .unwrap_err(),
        oauth::GuildListError::RateLimited { fresh: true, .. }
    ));
    age_user_cache(&f.app, 42);
    assert!(
        f.app
            .guild_cache
            .get(&42)
            .expect("warm guild list")
            .0
            .elapsed()
            < GUILD_DISPLAY_CACHE_TTL
    );

    let guild_calls = f.calls();
    let body = f.me_ok().await;
    assert!(!body["guilds"].as_array().unwrap().is_empty());
    assert_eq!(body["user"]["id"], "42");
    assert_eq!(body["user"]["username"], "tester");
    assert_eq!(body["role_discovery_incomplete"], false);
    assert_eq!((f.calls(), f.me_calls()), (guild_calls, 0));

    f.app.user_cache.remove(&42);
    let body = f.me_ok().await;
    assert!(!body["guilds"].as_array().unwrap().is_empty());
    assert_eq!(body["user"]["id"], "42");
    assert_eq!(body["user"]["username"], "");
    assert_eq!((f.calls(), f.me_calls()), (guild_calls, 0));
}

#[tokio::test]
async fn stale_display_discovery_stays_incomplete_until_cooldown_expires() {
    let f = Fixture::new(false).await;
    let received = f.app.oauth.freeze_test_time();
    age_guild_cache(&f.app, 42);
    *f.discord.retry_after.lock() = "120".into();
    set_flag(&f.discord.rate_limited, true);

    for attempt in 1..=2 {
        let me = f.me_ok().await;
        assert_eq!(me["guilds"][0]["id"], "10");
        assert_eq!(me["role_discovery_incomplete"], true, "attempt {attempt}");
        assert_eq!(
            me["discovery_failures"],
            json!([{"check": "server_list", "guild_id": null, "guild_name": null,
                "reason": "rate_limited", "retry_after": 120}])
        );
        assert_eq!(f.calls(), 1);
    }

    // Cross the original cooldown boundary so the next request must evict it.
    set_flag(&f.discord.rate_limited, false);
    *f.discord.guilds.lock() = vec![managed_guild(20)];
    f.app.oauth.set_test_time(
        received + std::time::Duration::from_secs(120),
        oauth::TEST_RECEIVED_MS + 120_000,
    );
    let me = f.me_ok().await;
    assert_eq!(me["role_discovery_incomplete"], false);
    assert_eq!(me["guilds"][0]["id"], "20");
    assert_eq!(f.calls(), 2);
}

#[tokio::test]
async fn guild_list_cooldown_survives_a_new_api_process() {
    let f = Fixture::enrolled(false, &[10]).await;
    let received = f.app.oauth.freeze_test_time();
    f.app.guild_cache.clear();
    *f.discord.retry_after.lock() = "120".into();
    set_flag(&f.discord.rate_limited, true);
    f.post_is("/api/guilds/10/cases/case-1", "{}", 429).await;
    assert_eq!((f.calls(), f.token_calls()), (1, 0));
    assert!(db::guild_enrollment(&f.app.db, 10).await.unwrap().is_some());

    let deadlines = super::discord_retry::load_deadlines(&f.app.db).unwrap();
    assert_eq!(
        deadlines.get("g:42"),
        Some(&(oauth::TEST_RECEIVED_MS + 120_000))
    );

    let new_api = |db, elapsed: u64| {
        let mut oauth = oauth::OAuthClient::from_config(&f.app.cfg).unwrap();
        oauth.guilds_endpoint = f.app.oauth.guilds_endpoint.clone();
        oauth.set_test_time(
            received + std::time::Duration::from_millis(elapsed),
            oauth::TEST_RECEIVED_MS + i64::try_from(elapsed).unwrap(),
        );
        ApiState::with_oauth((*f.app.cfg).clone(), db, oauth).unwrap()
    };
    let restarted = new_api(db::Db::open(&f.path, 2).unwrap(), 60_000);
    for (user, expect_fresh, expected_calls) in [(42, false, 1), (99, true, 2)] {
        let err = restarted
            .oauth
            .my_guilds(user, "fixture-token")
            .await
            .unwrap_err();
        assert!(
            matches!(err, oauth::GuildListError::RateLimited { fresh, .. } if fresh == expect_fresh)
        );
        assert_eq!(f.calls(), expected_calls);
    }

    let other_path = std::env::temp_dir().join(format!(
        "jmodguard_api_enrollment_{:032x}.db",
        rand::random::<u128>()
    ));
    let other_state = new_api(db::Db::open(&other_path, 2).unwrap(), 60_000);
    assert!(matches!(
        other_state
            .oauth
            .my_guilds(42, "fixture-token")
            .await
            .unwrap_err(),
        oauth::GuildListError::RateLimited { fresh: true, .. }
    ));
    assert_eq!(f.calls(), 3);
    crate::tenant::remove_sidecars(&other_path);
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", other_path.display()));
    }

    let expired_state = new_api(db::Db::open(&f.path, 2).unwrap(), 120_000);
    assert!(matches!(
        expired_state
            .oauth
            .my_guilds(42, "fixture-token")
            .await
            .unwrap_err(),
        oauth::GuildListError::RateLimited { fresh: true, .. }
    ));
    assert_eq!(f.calls(), 4);
}

#[tokio::test]
async fn owner_administration_does_not_fetch_guilds_while_rate_limited() {
    let f = Fixture::new(true).await;
    f.app.guild_cache.clear();
    f.app.user_cache.clear();
    set_flag(&f.discord.rate_limited, true);
    let mismatch = db::BootMismatchRecord {
        component: "api".into(),
        running: String::new(),
        expected: db::BootMismatchExpected {
            release_id: "retained-release".into(),
            source_sha: "a".repeat(40),
        },
        reason: "image signature rejected".into(),
    };
    db::record_boot_mismatch(&f.app.db, mismatch.clone())
        .await
        .unwrap();
    let (status, body) = f.request("POST", "/api/updates", "").await;
    assert_eq!(
        body["boot_mismatches"]["api"],
        serde_json::to_value(mismatch).unwrap()
    );
    assert!(
        !matches!(
            status,
            StatusCode::TOO_MANY_REQUESTS | StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
        ),
        "{status} {body}"
    );
    assert_eq!(f.calls(), 0);

    let blocked = Fixture::new(false).await;
    blocked.app.guild_cache.clear();
    blocked.app.user_cache.clear();
    set_flag(&blocked.discord.rate_limited, true);
    blocked.post_is("/api/updates", "", 403).await;
    assert_eq!(blocked.calls(), 0);
}

#[tokio::test]
async fn expired_guild_token_refreshes_once_enforces_revocation_and_skips_server_errors() {
    let f = Fixture::enrolled(false, &[10]).await;
    set_flag(&f.discord.unauthorized_until_refresh, true);
    f.get_ok("/api/guilds/10/config").await;
    assert_eq!((f.token_calls(), f.calls()), (1, 2));

    expire_auth_cache(&f.app, GUILD_AUTH_CACHE_TTL).await;
    set_flag(&f.discord.failed, true);
    set_flag(&f.discord.unauthorized_until_refresh, false);
    assert!(
        !f.request("GET", "/api/guilds/10/config", "")
            .await
            .0
            .is_success()
    );
    assert_eq!(f.token_calls(), 1);

    // Revoked permission stays denied after token refresh.
    let f = Fixture::enrolled(false, &[10]).await;
    set_flag(&f.discord.unauthorized_until_refresh, true);
    expire_auth_cache(&f.app, GUILD_AUTH_CACHE_TTL).await;
    f.discord.guilds.lock().clear();
    assert!(
        !f.request("PUT", "/api/guilds/10/settings", r#"{"prefix":"nope"}"#)
            .await
            .0
            .is_success()
    );
    assert_ne!(f.prefix(10).await, "nope");
    assert_eq!(f.token_calls(), 1);
}

#[tokio::test]
async fn retirement_during_discord_authorization_blocks_the_settings_write() {
    let f = Fixture::enrolled(false, &[10]).await;
    *f.discord.retire_during_lookup.lock() = Some(f.app.db.clone());
    f.req_is(
        "PUT",
        "/api/guilds/10/settings",
        r#"{"prefix":"too late"}"#,
        409,
    )
    .await;
    assert_ne!(f.prefix(10).await, "too late");
}

#[tokio::test]
async fn out_of_range_guild_ids_cannot_wrap_into_database_scopes() {
    let f = Fixture::new(true).await;
    f.discord.guilds.lock().push(managed_guild(u64::MAX));
    let body = f
        .req_is(
            "PUT",
            &format!("/api/guilds/{}/settings", u64::MAX),
            r#"{"prefix":"overflow"}"#,
            400,
        )
        .await;
    assert_eq!(body["error"], "invalid guild id");
    assert_ne!(f.prefix(-1).await, "overflow");
}

async fn assert_global_log_channels_refused(f: &Fixture, refusal: &str) {
    for (guild, scope) in [(10, "global"), (0, "guild")] {
        let path = format!("/api/guilds/{guild}/logchannels/message_edit");
        let clear = json!({"scope":scope,"request_id":action_key("log")});
        let mut set = clear.clone();
        set["channel_id"] = json!("123");
        for (method, body) in [("PUT", &set), ("DELETE", &clear)] {
            let error = f.json_is(method, &path, body, 400).await["error"].to_string();
            assert!(error.contains(refusal), "{method} {path}: {error}");
        }
    }
    for guild in [0, 10] {
        let queued = db::recent_bot_actions(&f.app.db, guild).await.unwrap();
        let stored = db::list_log_channels(&f.app.db, guild).await.unwrap();
        assert!(queued.is_empty() && stored.is_empty(), "{refusal}: {guild}");
    }
}

#[tokio::test]
async fn configuration_crud_routes_use_scoped_writes_for_current_guild_and_global() {
    let f = Fixture::enrolled(true, &[10]).await;
    // Log channels have no global mapping, so the bot owner is refused as well.
    assert_global_log_channels_refused(&f, "log channels must be configured per guild").await;
    let rule = crate::defaults::default_rules().remove(0);
    let command = crate::defaults::custom_command_fixture("fixture");
    for (guild, scope) in [(10, "guild"), (10, "global"), (0, "global")] {
        let base = format!("/api/guilds/{guild}");
        let rule_path = format!("{base}/rules/{}", crate::types::RULE_IDS[0]);
        for (method, path, body) in [
            ("PUT", rule_path.clone(), json!({"scope":scope,"data":rule})),
            (
                "POST",
                format!("{base}/commands"),
                json!({"scope":scope,"data":command}),
            ),
            (
                "PUT",
                format!("{base}/commands/fixture"),
                json!({"scope":scope,"data":command}),
            ),
            (
                "PUT",
                format!("{base}/templates/message_edit"),
                json!({"scope":scope,"template":"fixture"}),
            ),
        ] {
            f.json_ok(method, &path, &body).await;
        }
        let id = f
            .json_ok(
                "POST",
                &format!("{base}/badwords"),
                &json!({"scope":scope,"pattern":"fixture"}),
            )
            .await["id"]
            .as_i64()
            .unwrap();
        let scope_json = json!({"scope":scope});
        for path in [
            rule_path,
            format!("{base}/commands/fixture"),
            format!("{base}/templates/message_edit"),
            format!("{base}/badwords/{id}"),
        ] {
            f.json_ok("DELETE", &path, &scope_json).await;
        }
    }
}

#[tokio::test]
async fn guild_manager_cannot_mutate_global_configuration_or_probe_foreign_badwords() {
    let f = Fixture::enrolled(false, &[10, 20]).await;
    let global = db::add_badword(&f.app.db, 0, "global", None).await.unwrap();
    let other = db::add_badword(&f.app.db, 20, "other", None).await.unwrap();
    for id in [global, other, i64::MAX] {
        let body = f
            .req_is("DELETE", &format!("/api/guilds/10/badwords/{id}"), "", 400)
            .await;
        assert_eq!(body["error"], "badword not found");
    }
    db::upsert_template(&f.app.db, 0, "message_edit", "stored")
        .await
        .unwrap();
    // Body scope and path guild 0 are refused by different checks.
    for (guild, scope) in [(10, "global"), (0, "guild")] {
        let path = format!("/api/guilds/{guild}/templates/message_edit");
        let body = json!({"scope":scope,"template":"rejected"});
        for method in ["PUT", "DELETE"] {
            let error = f.json_is(method, &path, &body, 400).await["error"].to_string();
            assert!(error.contains("requires the configured bot owner"));
            let kept = db::get_template_row(&f.app.db, 0, "message_edit").await;
            assert_eq!(kept.unwrap().as_deref(), Some("stored"), "{method} {path}");
        }
    }
    db::patch_settings(&f.app.db, 0, Some(Some("?".into())), None, None)
        .await
        .unwrap();
    let (path, body) = ("/api/guilds/0/settings", json!({"prefix":"$"}));
    let error = f.json_is("PUT", path, &body, 400).await["error"].to_string();
    assert!(error.contains("requires the configured bot owner"));
    let kept = db::get_settings(&f.app.db, 0).await.unwrap();
    assert_eq!(kept.prefix, "?");
    assert_global_log_channels_refused(&f, "requires the configured bot owner").await;
    let stored = crate::defaults::default_rules().remove(0);
    db::upsert_rule(&f.app.db, 0, "velocity", &stored)
        .await
        .unwrap();
    let version = db::get_config_version(&f.app.db).await.unwrap();
    let mut changed = stored.clone();
    changed.enabled = !changed.enabled;
    let command = crate::defaults::custom_command_fixture("created");
    for (guild, scope) in [(10, "global"), (0, "guild")] {
        let toggle = json!({"scope":scope,"enabled":false});
        let rule = json!({"scope":scope,"data":changed});
        let command = json!({"scope":scope,"data":command});
        for (method, suffix, body) in [
            ("PUT", "rules/velocity", &rule),
            ("DELETE", "rules/velocity", &rule),
            ("POST", "commands", &command),
            ("PUT", "commands/created", &command),
            ("PUT", "commands/created", &toggle),
            ("DELETE", "commands/created", &toggle),
        ] {
            let path = format!("/api/guilds/{guild}/{suffix}");
            let error = f.json_is(method, &path, body, 400).await["error"].to_string();
            assert!(error.contains("requires the configured bot owner"));
        }
    }
    let kept = db::get_rule(&f.app.db, 0, "velocity").await.unwrap();
    assert_eq!(kept.as_ref(), Some(&stored));
    assert_eq!(db::get_config_version(&f.app.db).await.unwrap(), version);
    assert!(
        db::get_badword_primary(&f.app.db, global)
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        db::get_badword_primary(&f.app.db, other)
            .await
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn configuration_edits_reject_missing_and_replaced_page_memberships() {
    let f = Fixture::enrolled(true, &[10]).await;
    let loaded = f.get_ok("/api/guilds/10/config").await;
    let old = loaded["enrollment_id"].as_str().unwrap();
    db::enroll_test_dashboard_guild(&f.app.db, 10, 101)
        .await
        .unwrap();
    let rule = crate::defaults::default_rules().remove(0);
    let command = crate::defaults::custom_command_fixture("fixture");
    let version = db::get_config_version(&f.app.db).await.unwrap();
    for scope in ["guild", "global"] {
        let scope_body = json!({"scope":scope}).to_string();
        for (method, suffix, body) in [
            ("PUT", "settings", r#"{"prefix":"stale"}"#.to_owned()),
            (
                "PUT",
                "rules/flood",
                json!({"scope":scope,"data":rule}).to_string(),
            ),
            ("DELETE", "rules/flood", scope_body.clone()),
            (
                "POST",
                "badwords",
                json!({"scope":scope,"pattern":"stale"}).to_string(),
            ),
            (
                "POST",
                "badwords",
                json!({"scope":scope,"words":"stale, other"}).to_string(),
            ),
            ("POST", "testbadwords", r#"{"sample":"a"}"#.to_owned()),
            ("DELETE", "badwords/1", String::new()),
            (
                "POST",
                "commands",
                json!({"scope":scope,"data":command}).to_string(),
            ),
            (
                "PUT",
                "commands/fixture",
                json!({"scope":scope,"data":command}).to_string(),
            ),
            ("DELETE", "commands/fixture", scope_body.clone()),
            (
                "PUT",
                "templates/message_edit",
                json!({"scope":scope,"template":"stale"}).to_string(),
            ),
            ("DELETE", "templates/message_edit", scope_body),
            (
                "POST",
                "copy",
                r#"{"from_guild_id":"20","sections":["settings"]}"#.to_owned(),
            ),
        ] {
            for token in [None, Some(old)] {
                f.token_err(
                    method,
                    &format!("/api/guilds/10/{suffix}"),
                    &body,
                    token,
                    409,
                    "guild_enrollment_changed",
                )
                .await;
            }
        }
    }
    assert_eq!(db::get_config_version(&f.app.db).await.unwrap(), version);
    let fresh = f.get_ok("/api/guilds/10/config").await;
    assert_ne!(fresh["enrollment_id"], loaded["enrollment_id"]);
    let token = fresh["enrollment_id"].as_str();
    let body = f
        .token_is(
            "PUT",
            "/api/guilds/10/settings",
            r#"{"prefix":"fresh"}"#,
            token,
            200,
        )
        .await;
    assert_eq!(body["config_patch"]["kind"], "settings");
    assert_eq!(body["config_patch"]["scope"], "guild");
    assert_eq!(body["config_patch"]["settings"]["prefix"], "fresh");
    assert_eq!(body["config_patch"]["prefix_present"], true);
    assert_eq!(body["config_patch"]["prefix"], "fresh");
    assert_eq!(f.prefix(10).await, "fresh");
    let body = f
        .token_is(
            "PUT",
            "/api/guilds/10/settings",
            r#"{"bot_name":"Fresh Guard"}"#,
            token,
            200,
        )
        .await;
    assert_eq!(body["config_patch"]["bot_name_present"], true);
    assert_eq!(
        body["config_patch"]["nickname_reconcile"]["state"],
        "pending"
    );
    assert_eq!(
        body["config_patch"]["nickname_reconcile"]["attempt_count"],
        0
    );
    assert!(body["config_patch"]["nickname_reconcile"]["last_error"].is_null());
    let rule = crate::defaults::default_rules().remove(0);
    let body = f
        .token_is(
            "PUT",
            "/api/guilds/10/rules/mention_spam",
            &json!({"scope":"guild","data":rule.clone()}).to_string(),
            token,
            200,
        )
        .await;
    assert_eq!(body["config_patch"]["kind"], "rule");
    assert_eq!(body["config_patch"]["id"], "mention_spam");
    assert_eq!(body["config_patch"]["scope"], "guild");
    assert_eq!(body["config_patch"]["value"], json!(rule));
}

#[tokio::test]
async fn copy_preserves_the_source_selected_by_the_browser() {
    let f = Fixture::enrolled(true, &[10, 20]).await;
    let source = f.get_ok("/api/guilds/10/config").await;
    let dest = f.get_ok("/api/guilds/20/config").await;
    db::enroll_test_dashboard_guild(&f.app.db, 10, 101)
        .await
        .unwrap();
    let version = db::get_config_version(&f.app.db).await.unwrap();
    for guild in [0, 20] {
        for token in [Value::Null, source["enrollment_id"].clone()] {
            let body =
                json!({"from_guild_id":"10", "from_enrollment_id":token, "sections":["settings"]});
            f.token_err(
                "POST",
                &format!("/api/guilds/{guild}/copy"),
                &body.to_string(),
                dest["enrollment_id"].as_str(),
                409,
                "guild_enrollment_changed",
            )
            .await;
        }
    }
    assert_eq!(db::get_config_version(&f.app.db).await.unwrap(), version);
    let source = f.get_ok("/api/guilds/10/config").await;
    let body = json!({"from_guild_id":"10", "from_enrollment_id":source["enrollment_id"], "sections":["settings"]});
    f.token_is(
        "POST",
        "/api/guilds/20/copy",
        &body.to_string(),
        dest["enrollment_id"].as_str(),
        200,
    )
    .await;
}

#[tokio::test]
async fn configuration_snapshot_checks_its_captured_membership() {
    let f = Fixture::enrolled(false, &[10]).await;
    let old = f.enrollment(10).await;
    db::enroll_test_dashboard_guild(&f.app.db, 10, 101)
        .await
        .unwrap();
    let result =
        db::load_enrolled_web_config_snapshot(&f.app.db, db::ConfigurationScope::Guild(old)).await;
    assert!(result.err().unwrap().is::<db::EnrollmentChanged>());
    let current = f.enrollment(10).await;
    db::load_enrolled_web_config_snapshot(&f.app.db, db::ConfigurationScope::Guild(current))
        .await
        .unwrap();
}

const MEMBER_FIXTURE_MS: i64 = 1_700_000_000_000;

fn action_key(label: &str) -> String {
    format!("{}_{}", chrono::Utc::now().timestamp(), label)
}

#[tokio::test]
async fn member_sync_controls_require_an_existing_job_and_missing_job_receipt_fails() {
    let f = Fixture::activated(false, &[10]).await;
    let (store, scope) = f.live(10).await;
    let path = "/api/guilds/10/member-sync/actions";
    f.json_err(
        "POST",
        path,
        &json!({"request_id":action_key("unadmitted"),"operation":"pause"}),
        409,
        "member_sync_missing_job",
    )
    .await;
    assert_eq!(
        f.get_ok("/api/guilds/10/actions")
            .await
            .as_array()
            .unwrap()
            .len(),
        0
    );

    let seeded = store
        .initialize_member_directory(scope.clone(), 42, MEMBER_FIXTURE_MS)
        .await
        .unwrap();
    assert!(seeded.run_id.is_some());
    let queued = f
        .json_is(
            "POST",
            path,
            &json!({"request_id":action_key("queued"),"operation":"pause"}),
            202,
        )
        .await;
    assert_eq!(queued["state"], "pending");

    f.exec_guild_sql("DELETE FROM guild_member_sync WHERE guild_id=10", ())
        .await;
    jmodguard_bot::action_worker::drain_with_tenant(
        &f.app.db,
        &f.app.tenant,
        &TestDiscordActions::allowed(Some(42)),
        &jmodguard_bot::action_worker::WorkerLimits::default(),
    )
    .await
    .unwrap();
    let actions = f.get_ok("/api/guilds/10/actions").await;
    assert_eq!(actions[0]["id"], queued["id"]);
    assert_eq!(actions[0]["state"], "failed");
    assert_eq!(actions[0]["outcome"], "member_sync_missing_job");

    f.json_err(
        "POST",
        path,
        &json!({"request_id":action_key("missing"),"operation":"retry"}),
        409,
        "member_sync_missing_job",
    )
    .await;
    let still_missing = store
        .initialize_member_directory(scope, 42, MEMBER_FIXTURE_MS)
        .await
        .unwrap();
    assert!(still_missing.run_id.is_none());
    assert_eq!(still_missing.status, "needs_attention");
}

#[tokio::test]
async fn member_sync_controls_reject_invalid_operations_before_queueing() {
    let f = Fixture::activated(false, &[10]).await;
    let (store, scope) = f.live(10).await;
    store
        .initialize_member_directory(scope, 42, MEMBER_FIXTURE_MS)
        .await
        .unwrap();
    let path = "/api/guilds/10/member-sync/actions";
    f.json_err(
        "POST",
        path,
        &json!({"request_id": action_key("reconcile-early"), "operation": "reconcile"}),
        409,
        "member_sync_invalid_operation",
    )
    .await;

    f.exec_guild_sql(
        "UPDATE guild_member_sync SET status='needs_attention',status_reason='permission_denied',request_after_ms=? WHERE guild_id=10",
        libsql::params![i64::MAX],
    )
    .await;
    f.json_err(
        "POST",
        path,
        &json!({"request_id": action_key("resume-needs-attention"), "operation": "resume"}),
        409,
        "member_sync_invalid_operation",
    )
    .await;
    let queued = f
        .json_is(
            "POST",
            path,
            &json!({"request_id": action_key("retry-needs-attention"), "operation": "retry"}),
            202,
        )
        .await;
    assert_eq!(queued["state"], "pending");
}

#[tokio::test]
async fn member_sync_retry_admits_audit_pagination_stall_after_initial_complete() {
    let f = Fixture::new(false).await;
    let enrollment = f.enroll_and_activate(10).await;
    let (store, scope) = f.app.tenant.live(enrollment.clone()).await.unwrap();
    store
        .initialize_member_directory(scope, 42, MEMBER_FIXTURE_MS)
        .await
        .unwrap();
    let completed_at = MEMBER_FIXTURE_MS;
    f.exec_guild_sql(
        "UPDATE guild_member_seed SET initial_completed_at_ms=?1 WHERE guild_id=10",
        libsql::params![completed_at],
    )
    .await;
    f.exec_guild_sql(
        "UPDATE guild_member_sync SET phase='complete',status='complete',completed_at_ms=?1,last_success_at_ms=?1 WHERE guild_id=10",
        libsql::params![completed_at],
    )
    .await;
    f.exec_guild_sql(
        "INSERT INTO guild_member_audit_recovery(guild_id,enrollment_id,bot_id,run_id,started_at_ms,status,status_reason,generation,processed)
         VALUES(10,?1,42,'audit-run',?2,'needs_attention','pagination_stalled',0,0)
         ON CONFLICT(guild_id) DO UPDATE SET status='needs_attention',status_reason='pagination_stalled',lease_owner=NULL,lease_until_ms=NULL",
        libsql::params![enrollment.id.as_str(), completed_at],
    )
    .await;

    let path = "/api/guilds/10/member-sync/actions";
    let queued = f
        .json_is(
            "POST",
            path,
            &json!({"request_id": action_key("retry-audit-stall"), "operation": "retry"}),
            202,
        )
        .await;
    assert_eq!(queued["state"], "pending");

    f.exec_guild_sql(
        "UPDATE guild_member_audit_recovery SET status='complete',status_reason=NULL WHERE guild_id=10",
        (),
    )
    .await;
    f.json_err(
        "POST",
        path,
        &json!({"request_id": action_key("retry-complete-no-stall"), "operation": "retry"}),
        409,
        "member_sync_invalid_operation",
    )
    .await;
}

#[tokio::test]
async fn member_sync_status_uses_saved_bot_identity_and_tracks_current_progress() {
    let probe = Arc::new(db::StartupProbe::default());
    let _probe = db::enter_startup_probe(Some(Arc::clone(&probe)));
    let f = Fixture::with_oauth_client_id(false, "999999999999999990").await;
    let enrollment = f.enroll_and_activate(10).await;
    let (store, scope) = f.app.tenant.live(enrollment).await.unwrap();
    let poll = async |expected_status: &str, coverage: &str| {
        let body = f.get_ok("/api/guilds/10/member-sync").await;
        assert_eq!(body["status"], expected_status, "{body}");
        assert_eq!(body["coverage"], coverage, "{body}");
        let as_of = body["as_of"].as_i64().unwrap();
        let explicit = store
            .member_sync_status(scope.clone(), 42, as_of)
            .await
            .unwrap();
        assert_eq!(body, serde_json::to_value(explicit).unwrap());
        body
    };
    let uninitialized = poll("queued", "not_started").await;
    assert!(uninitialized["run_id"].is_null());
    let now = uninitialized["as_of"].as_i64().unwrap();
    store
        .initialize_member_directory(scope.clone(), 42, now)
        .await
        .unwrap();
    let queued = poll("queued", "importing").await;
    assert!(queued["run_id"].as_str().is_some(), "{queued}");

    let before_poll = probe_statements(&probe, "guild db/guild_data/member_directory:");
    let body = f.get_ok("/api/guilds/10/member-sync").await;
    assert_eq!(body["run_id"], queued["run_id"]);
    // One snapshot (BEGIN and finish), three scope checks, and four status reads.
    assert_eq!(
        probe_statements(&probe, "guild db/guild_data/member_directory:") - before_poll,
        9
    );

    store
        .claim_member_sync(scope.clone(), 42, "dashboard-test".into(), now, 90_000)
        .await
        .unwrap()
        .expect("seeded import is due");
    let running = poll("running", "importing").await;
    let paused = store
        .member_sync_action(
            scope.clone(),
            42,
            db::guild_data::MemberSyncAction::Pause,
            "status-test-pause".into(),
            now,
        )
        .await
        .unwrap();
    let after_action = poll("paused", "importing").await;
    assert_eq!(after_action["progress_revision"], paused.progress_revision);
    assert_ne!(
        after_action["progress_revision"],
        running["progress_revision"]
    );

    f.exec_guild_sql(
        "UPDATE guild_member_seed SET initial_completed_at_ms=?1 WHERE guild_id=10",
        libsql::params![now],
    )
    .await;
    f.exec_guild_sql(
        "UPDATE guild_member_sync SET phase='complete',status='complete' WHERE guild_id=10",
        (),
    )
    .await;
    let complete = poll("complete", "complete").await;
    assert_eq!(complete["initial_completed_at"], now);

    f.exec_guild_sql("DELETE FROM guild_member_sync WHERE guild_id=10", ())
        .await;
    let unavailable = poll("needs_attention", "complete").await;
    assert!(unavailable["run_id"].is_null());
}

#[tokio::test]
async fn queued_log_change_is_applied_only_by_worker_and_receipt_is_replayable() {
    let f = Fixture::enrolled(false, &[10]).await;
    let allowed = TestDiscordActions::allowed(None);
    let limits = jmodguard_bot::action_worker::WorkerLimits::default();
    let path = "/api/guilds/10/logchannels/message_edit";
    let body = json!({"request_id":action_key("set"),"channel_id":"123"}).to_string();
    let queued = f.req_is("PUT", path, &body, 202).await;
    assert_eq!(queued["state"], "pending");
    assert!(queued.get("claim").is_none());
    assert!(
        db::list_log_channels(&f.app.db, 10)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(f.request("PUT", path, &body).await.1["id"], queued["id"]);
    jmodguard_bot::action_worker::drain_with_tenant(&f.app.db, &f.app.tenant, &allowed, &limits)
        .await
        .unwrap();
    let history = f.get_ok("/api/guilds/10/actions").await;
    assert_eq!(history[0]["state"], "succeeded");
    assert_eq!(f.post_ok("/api/guilds/10/actions", "").await, history);
    assert_eq!(f.post_ok(path, "").await["guild_override"], "123");
    assert_eq!(
        db::list_log_channels(&f.app.db, 10).await.unwrap(),
        vec![("message_edit".into(), 123)]
    );
    let (_, replay) = f.request("PUT", path, &body).await;
    assert_eq!(replay["id"], queued["id"]);
    assert_eq!(replay["state"], "succeeded");

    let clear = json!({"request_id":action_key("clear")}).to_string();
    let queued = f.req_is("DELETE", path, &clear, 202).await;
    assert_eq!(queued["state"], "pending");
    assert_eq!(db::list_log_channels(&f.app.db, 10).await.unwrap().len(), 1);
    jmodguard_bot::action_worker::drain_with_tenant(&f.app.db, &f.app.tenant, &allowed, &limits)
        .await
        .unwrap();
    assert!(
        db::list_log_channels(&f.app.db, 10)
            .await
            .unwrap()
            .is_empty()
    );
    let (_, replay) = f.request("DELETE", path, &clear).await;
    assert_eq!(replay["id"], queued["id"]);
    assert_eq!(replay["state"], "succeeded");
}

#[tokio::test]
async fn actions_require_page_membership_and_reject_rebinding_saved_requests() {
    let f = Fixture::enrolled(true, &[10]).await;
    let config = f.get_ok("/api/guilds/10/config").await;
    let old = config["enrollment_id"].as_str();
    let body = json!({"request_id":action_key("unban"),"user_id":"99"}).to_string();
    let (_, queued) = f.request("POST", "/api/guilds/10/unban", &body).await;
    db::enroll_test_dashboard_guild(&f.app.db, 10, 101)
        .await
        .unwrap();
    for token in [None, old] {
        for (method, path, body) in [
            ("POST", "/api/guilds/10/unban".to_owned(), body.clone()),
            (
                "PUT",
                "/api/guilds/10/logchannels/message_edit".into(),
                json!({"request_id":action_key("log"),"channel_id":"123"}).to_string(),
            ),
            (
                "DELETE",
                "/api/guilds/10/logchannels/message_edit".into(),
                json!({"request_id":action_key("clear")}).to_string(),
            ),
            ("GET", "/api/guilds/10/actions".into(), String::new()),
            (
                "DELETE",
                format!("/api/guilds/10/actions/{}", queued["id"].as_str().unwrap()),
                String::new(),
            ),
        ] {
            f.token_is(method, &path, &body, token, 409).await;
        }
    }
    f.req_err(
        "POST",
        "/api/guilds/10/unban",
        &body,
        409,
        "action_enrollment_changed",
    )
    .await;
    assert!(
        db::recent_bot_actions(&f.app.db, 10)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn read_only_api_lists_and_cancels_bot_actions_through_writer() {
    let mut f = Fixture::enrolled(false, &[10]).await;
    let body = json!({"request_id":action_key("readonly-list"),"user_id":"99"});
    let queued = f.json_is("POST", "/api/guilds/10/unban", &body, 202).await;
    let bot = f.attach_save_writer().await;
    let writer_target: std::net::SocketAddr = f.app.cfg.bot.control_target.parse().unwrap();
    // Point the read-only API at an unreachable control port so listing proves
    // it stays a direct database read without contacting the writer.
    f.use_writer_link("127.0.0.1:1".parse().unwrap());
    assert!(f.app.db.is_read_only());
    for method in ["GET", "POST"] {
        let history = f.req_is(method, "/api/guilds/10/actions", "", 200u16).await;
        assert_eq!(history.as_array().unwrap().len(), 1);
        assert_eq!(history[0]["id"], queued["id"]);
        assert_eq!(history[0]["state"], "pending");
    }
    let id = queued["id"].as_str().unwrap();
    let enrollment = f.enrollment(10).await;
    assert_eq!(
        db::enrolled_bot_action(&f.app.db, &enrollment, id)
            .await
            .unwrap()
            .unwrap()
            .id,
        id
    );
    f.use_writer_link(writer_target);
    assert!(f.app.db.is_read_only());
    let cancelled = f.del_ok(&format!("/api/guilds/10/actions/{id}"), "").await;
    assert_eq!(cancelled["ok"], true);
    assert_eq!(
        db::bot_action(&bot.db, 10, id)
            .await
            .unwrap()
            .unwrap()
            .state,
        "cancelled"
    );
}

#[tokio::test]
async fn action_visibility_cancellation_and_admission_follow_current_action_permissions() {
    let f = Fixture::enrolled(true, &[10, 20]).await;
    let unban = f
        .json_is(
            "POST",
            "/api/guilds/10/unban",
            &json!({"request_id":action_key("ban"),"user_id":"99"}),
            202,
        )
        .await;
    let log = f
        .json_is(
            "PUT",
            "/api/guilds/10/logchannels/message_edit",
            &json!({"request_id":action_key("log"),"channel_id":"123"}),
            202,
        )
        .await;
    let set_perm = |perm: u64| {
        let mut g = managed_guild(10);
        g.permissions = Some(oauth::PermissionsField::Number(perm));
        *f.discord.guilds.lock() = vec![g];
    };
    expire_auth_cache(&f.app, GUILD_AUTH_CACHE_TTL).await;
    set_perm(1 << 5);
    let history = f.get_ok("/api/guilds/10/actions").await;
    assert_eq!(history.as_array().unwrap().len(), 1);
    assert_eq!(history[0]["id"], log["id"]);
    let unban_path = format!("/api/guilds/10/actions/{}", unban["id"].as_str().unwrap());
    let log_path = format!("/api/guilds/10/actions/{}", log["id"].as_str().unwrap());
    f.req_is("DELETE", &unban_path, "", 400).await;
    f.json_is(
        "POST",
        "/api/guilds/10/unban",
        &json!({"request_id":action_key("denied"),"user_id":"100"}),
        400,
    )
    .await;
    f.del_ok(&log_path, "").await;

    expire_auth_cache(&f.app, GUILD_AUTH_CACHE_TTL).await;
    set_perm(1 << 2);
    let history = f.get_ok("/api/guilds/10/actions").await;
    assert_eq!(history.as_array().unwrap().len(), 1);
    assert_eq!(history[0]["id"], unban["id"]);
    for (method, path) in [
        ("DELETE", log_path.as_str()),
        ("GET", "/api/guilds/20/actions"),
        ("GET", "/api/guilds/0/actions"),
    ] {
        f.req_is(method, path, "", 400).await;
    }
    expire_auth_cache(&f.app, GUILD_AUTH_CACHE_TTL).await;
    f.discord.guilds.lock().clear();
    f.get_is("/api/guilds/10/actions", 400).await;
}

#[tokio::test]
async fn ban_and_reason_edit_routes_require_ban_members_and_page_membership() {
    let f = Fixture::enrolled(false, &[10]).await;
    let enrollment = f.enrollment(10).await;
    db::record_enrolled_ban(&f.app.db, Some(enrollment), 7, Some(8), "Spamming")
        .await
        .unwrap();
    let listed = f.post_ok("/api/guilds/10/bans", "").await;
    let ban_id = listed["bans"][0]["id"].as_i64().unwrap();
    assert_eq!(listed["bans"][0]["user_id"], "7");
    assert!(listed["names"].is_object(), "{listed}");
    let reason_path = format!("/api/guilds/10/bans/{ban_id}/reason");
    let ban = |label: &str, days: u8| {
        json!({
            "request_id": action_key(label), "user_id": "99", "reason": "raid account",
            "delete_message_days": days, "duration_minutes": 30
        })
        .to_string()
    };
    let edit = r#"{"reason":"Raid account"}"#;

    // Manage Server alone may neither ban nor edit a ban's reason.
    expire_auth_cache(&f.app, GUILD_AUTH_CACHE_TTL).await;
    *f.discord.guilds.lock() = vec![oauth::DiscordGuild {
        permissions: Some(oauth::PermissionsField::Number(1 << 5)),
        ..managed_guild(10)
    }];
    let denied = f
        .post_is("/api/guilds/10/ban", &ban("denied", 1), 400)
        .await;
    assert!(denied.to_string().contains("BAN_MEMBERS"), "{denied}");
    f.req_is("PUT", &reason_path, edit, 400).await;
    assert!(
        db::recent_bot_actions(&f.app.db, 10)
            .await
            .unwrap()
            .is_empty()
    );

    expire_auth_cache(&f.app, GUILD_AUTH_CACHE_TTL).await;
    *f.discord.guilds.lock() = vec![oauth::DiscordGuild {
        permissions: Some(oauth::PermissionsField::Number(1 << 2)),
        ..managed_guild(10)
    }];
    for (method, path, body) in [
        ("POST", "/api/guilds/10/ban".to_owned(), ban("no-page", 1)),
        ("PUT", reason_path.clone(), edit.to_owned()),
    ] {
        f.token_is(method, &path, &body, None, 409).await;
    }
    f.post_is("/api/guilds/10/ban", &ban("eight", 8), 400).await;
    let queued = f
        .post_is("/api/guilds/10/ban", &ban("queued", 1), 202)
        .await;
    assert_eq!(queued["state"], "pending");
    assert_eq!(
        queued["action"],
        json!({
            "kind":"ban","user_id":"99","reason":"raid account",
            "delete_message_days":1,"duration_minutes":30
        })
    );
    assert_eq!(
        f.post_ok("/api/guilds/10/actions", "").await[0]["id"],
        queued["id"]
    );
    f.post_is("/api/guilds/10/ban", &ban("twice", 0), 400).await;

    assert_eq!(
        f.put_ok(&reason_path, edit).await,
        json!({"changed":true,"reason":"Raid account"})
    );
    assert_eq!(f.put_ok(&reason_path, edit).await["changed"], false);
    f.req_is("PUT", &reason_path, r#"{"reason":"   "}"#, 400)
        .await;
    expire_auth_cache(&f.app, GUILD_AUTH_CACHE_TTL).await;
    *f.discord.guilds.lock() = vec![managed_guild(10)];
    let listed = f.post_ok("/api/guilds/10/bans", "").await;
    let row = &listed["bans"][0];
    assert_eq!(row["reason"], "Spamming", "the original stays visible");
    assert_eq!(row["edited_reason"], "Raid account");
    assert_eq!(row["reason_edited_by"], "42");
    let missing = f
        .req_is("PUT", "/api/guilds/10/bans/999/reason", edit, 400)
        .await;
    assert!(missing.to_string().contains("ban not found"), "{missing}");
}

#[tokio::test]
async fn ban_list_filters_and_orders_use_the_same_cursor_page() {
    let f = Fixture::enrolled(false, &[10, 20]).await;
    let scope = f.enrollment(10).await;
    let (a, b, c, d, e) = (9_007_199_254_740_999, 100, 200, 300, 999);
    for (user, name, display, actor, actor_name, reason, at) in [
        (
            a,
            Some("zed"),
            Some("alpha"),
            Some(9),
            Some("Zulu"),
            "invite %",
            "2026-01-04T00:00:00Z",
        ),
        (
            b,
            Some("bravo"),
            None,
            Some(8),
            Some("Alpha"),
            "other",
            "2026-01-02T00:00:00Z",
        ),
        (
            c,
            Some("cider-invite"),
            Some("Alpha"),
            Some(8),
            Some("Alpha"),
            "invite",
            "2026-01-03T20:00:00-04:00",
        ),
        (d, None, None, None, None, "", "2026-01-03T00:00:00Z"),
        (
            e,
            Some("Delta"),
            None,
            Some(5),
            None,
            "Other",
            "2026-01-01T00:00:00Z",
        ),
    ] {
        db::record_enrolled_ban_with_identity(
            &f.app.db,
            Some(scope.clone()),
            db::EnrolledBanInput {
                user_id: user,
                user_name: name,
                user_display_name: display,
                moderator_id: actor,
                moderator_name: actor_name,
                reason,
                occurred_at: Some(at),
            },
        )
        .await
        .unwrap();
    }
    let other = f.enrollment(20).await;
    db::record_enrolled_ban(&f.app.db, Some(other), a, Some(7), "invite")
        .await
        .unwrap();
    for user in [b, e] {
        db::mark_unbanned(&f.app.db, 10, user).await.unwrap();
    }
    let initial = ban_page(&f, "").await;
    let row_id = initial["bans"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["user_id"].as_str().and_then(|id| id.parse().ok()) == Some(d))
        .unwrap()["id"]
        .as_i64()
        .unwrap();
    let edited_path = format!("/api/guilds/10/bans/{row_id}/reason");
    f.put_ok(&edited_path, r#"{"reason":"zeta invite"}"#).await;

    let default = ban_page(&f, "").await;
    assert_eq!(ban_user_ids(&default), [c, a, d, b, e]);
    assert_eq!(default["total"], 5);
    assert_eq!(
        default["moderators"],
        json!([
            {"id": "5", "name": null}, {"id": "8", "name": "Alpha"}, {"id": "9", "name": "Zulu"},
        ])
    );

    for (sort, ascending) in [
        ("subject", [d, a, c, b, e]),
        ("id", [b, c, d, e, a]),
        ("status", [b, e, a, c, d]),
        ("actor", [d, e, b, c, a]),
        ("reason", [c, a, b, e, d]),
        ("date", [e, b, d, a, c]),
    ] {
        for dir in ["asc", "desc"] {
            let mut expected = ascending;
            if dir == "desc" {
                expected.reverse();
            }
            let query = format!("limit=1&sort={sort}&dir={dir}");
            assert_eq!(walk_ban_pages(&f, &query, 5).await, expected, "{query}");
        }
    }

    for (query, expected) in [
        ("subject=ALPHA", vec![c, a]),
        ("subject=cider", vec![c]),
        ("subject=9007199254740999", vec![a]),
        ("actor=8", vec![c, b]),
        ("reason=invite", vec![c, a, d]),
        ("reason=%25", vec![a]),
        ("status=active", vec![c, a, d]),
        ("status=unbanned", vec![b, e]),
        ("from=2026-01-04&to=2026-01-04", vec![c, a]),
        ("q=ZULU", vec![a]),
        ("q=cider", vec![c]),
        ("q=ALPHA", vec![c, a, b]),
        ("q=9007199254740999", vec![a]),
        ("q=zeta", vec![d]),
        ("q=%25", vec![a]),
        (
            "subject=alpha&actor=8&reason=invite&status=active&q=cider&from=2026-01-04&to=2026-01-04",
            vec![c],
        ),
        ("q=%27%20OR%201%3D1", vec![]),
        ("status=unbanned&reason=invite", vec![]),
    ] {
        let page = ban_page(&f, query).await;
        assert_eq!(ban_user_ids(&page), expected, "{query}");
        assert_eq!(page["total"], expected.len(), "{query}");
        assert!(page["next_cursor"].is_null(), "{query}");
        assert_eq!(page["moderators"], default["moderators"], "{query}");
    }
    assert_eq!(
        walk_ban_pages(&f, "q=invite&limit=1&sort=reason&dir=asc", 3).await,
        [c, a, d]
    );

    let filters = "sort=reason&dir=asc&limit=1&subject=alpha&status=active&reason=invite&q=invite&from=2026-01-03&to=2026-01-04";
    let first = ban_page(&f, filters).await;
    assert_eq!(ban_user_ids(&first), [c]);
    let cursor = ban_page_cursor(&first);
    for (changed, error) in [
        (
            filters.replace("status=active", "status=unbanned"),
            "list cursor does not match the guild or filters",
        ),
        (
            filters.replace("subject=alpha", "subject=bravo"),
            "list cursor does not match the guild or filters",
        ),
        (
            format!("{filters}&actor=8"),
            "list cursor does not match the guild or filters",
        ),
        (
            filters.replace("reason=invite", "reason=other"),
            "list cursor does not match the guild or filters",
        ),
        (
            filters.replace("q=invite", "q=other"),
            "list cursor does not match the guild or filters",
        ),
        (
            filters.replace("from=2026-01-03", "from=2026-01-04"),
            "list cursor does not match the guild or filters",
        ),
        (
            filters.replace("to=2026-01-04", "to=2026-01-05"),
            "list cursor does not match the guild or filters",
        ),
        (
            filters.replace("sort=reason", "sort=actor"),
            "invalid list cursor",
        ),
        (
            filters.replace("dir=asc", "dir=desc"),
            "invalid list cursor",
        ),
    ] {
        let body = f
            .post_is(
                &format!("/api/guilds/10/bans?{changed}&after={cursor}"),
                "",
                400,
            )
            .await;
        assert_eq!(body, json!({"error": error}), "{changed}");
    }

    let next = ban_page(&f, &format!("{filters}&after={cursor}")).await;
    assert_eq!(ban_user_ids(&next), [a]);
    assert!(next["next_cursor"].is_null());

    let normalized = "sort=reason&dir=asc&limit=2&subject=+ALPHA+&outcome=active&reason=INVITE&q=+INVITE+&from=2026-01-03&to=2026-01-04&skip_metadata=true";
    let next = ban_page(&f, &format!("{normalized}&after={cursor}")).await;
    assert_eq!(ban_user_ids(&next), [a]);
    assert!(next["total"].is_null() && next["next_cursor"].is_null());

    for query in [
        "sort=elsewhere".into(),
        "actor=%2B8".into(),
        "subject=9223372036854775808".into(),
        "from=2026-02-30".into(),
        format!("q={}", "x".repeat(201)),
        format!("reason={}", "x".repeat(201)),
    ] {
        f.post_is(&format!("/api/guilds/10/bans?{query}"), "", 400)
            .await;
    }

    // The maximum-length edit still participates in reason ordering.
    f.json_ok("PUT", &edited_path, &json!({"reason": "🪐".repeat(512)}))
        .await;
    assert_eq!(
        walk_ban_pages(&f, "limit=1&sort=reason&dir=desc", 5).await,
        [d, e, b, a, c]
    );
}

#[tokio::test]
async fn ban_list_pages_through_long_stored_text_keys() {
    let f = Fixture::enrolled(false, &[10]).await;
    let scope = f.enrollment(10).await;
    let prefix = format!("m{}", "🪐".repeat(900));
    let first_long = format!("{prefix}a");
    let last_long = format!("{prefix}b");
    for (user, text) in [
        (1, "a"),
        (2, last_long.as_str()),
        (3, first_long.as_str()),
        (4, first_long.as_str()),
        (5, "z"),
    ] {
        db::record_enrolled_ban_if_absent(
            &f.app.db,
            Some(scope.clone()),
            db::EnrolledBanInput {
                user_id: user,
                user_name: Some("username"),
                user_display_name: Some(text),
                moderator_id: Some(8),
                moderator_name: Some(text),
                reason: text,
                occurred_at: None,
            },
            db::BanRecord::Fresh,
            None,
        )
        .await
        .unwrap()
        .unwrap();
    }

    for sort in ["reason", "subject", "actor"] {
        for (dir, expected) in [("asc", [1, 3, 4, 2, 5]), ("desc", [5, 2, 4, 3, 1])] {
            let query = format!("limit=1&sort={sort}&dir={dir}");
            assert_eq!(walk_ban_pages(&f, &query, 5).await, expected, "{query}");
        }
    }
}

#[tokio::test]
async fn ban_list_rejects_foreign_edited_and_missing_text_anchors() {
    let f = Fixture::enrolled(false, &[10, 20]).await;
    for (guild, user, reason) in [(10, 1, "a"), (10, 2, "b"), (20, 3, "z")] {
        db::record_enrolled_ban(
            &f.app.db,
            Some(f.enrollment(guild).await),
            user,
            Some(8),
            reason,
        )
        .await
        .unwrap();
    }
    let query = "limit=1&sort=reason&dir=asc";
    let first = ban_page(&f, query).await;
    assert_eq!(ban_user_ids(&first), [1]);
    let anchor_id = first["bans"][0]["id"].as_i64().unwrap();
    let after = format!("{query}&after={}", ban_page_cursor(&first));
    for sort in ["reason", "id"] {
        let q = format!("limit=1&sort={sort}&dir=asc");
        let cursor = ban_page_cursor(&ban_page(&f, &q).await).to_owned();
        let body = f
            .post_is(&format!("/api/guilds/20/bans?{q}&after={cursor}"), "", 400)
            .await;
        assert_eq!(
            body["error"],
            "list cursor does not match the guild or filters"
        );
    }

    f.put_ok(
        &format!("/api/guilds/10/bans/{anchor_id}/reason"),
        r#"{"reason":"c"}"#,
    )
    .await;
    let body = f
        .post_is(&format!("/api/guilds/10/bans?{after}"), "", 400)
        .await;
    assert_eq!(body["error"], "invalid list cursor");
    assert_eq!(walk_ban_pages(&f, query, 2).await, [2, 1]);

    let first = ban_page(&f, query).await;
    let anchor_id = first["bans"][0]["id"].as_i64().unwrap();
    f.app
        .db
        .with_conn(move |conn| {
            let deleted = db::SqlExecutor::execute_reclaim_bounded(
                conn,
                "DELETE FROM bans WHERE guild_id = 10 AND id = ?1",
                db::params![anchor_id],
                16 * 1024 * 1024,
            )?;
            assert_eq!(deleted, 1);
            Ok(())
        })
        .await
        .unwrap();
    let after = format!("{query}&after={}", ban_page_cursor(&first));
    let body = f
        .post_is(&format!("/api/guilds/10/bans?{after}"), "", 400)
        .await;
    assert_eq!(body["error"], "invalid list cursor");
    assert_eq!(walk_ban_pages(&f, query, 1).await, [1]);
}

async fn ban_page(f: &Fixture, query: &str) -> Value {
    f.post_ok(&format!("/api/guilds/10/bans?{query}"), "").await
}

fn ban_user_ids(page: &Value) -> Vec<i64> {
    page["bans"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["user_id"].as_str().unwrap().parse().unwrap())
        .collect()
}

fn ban_page_cursor(page: &Value) -> &str {
    page["next_cursor"].as_str().unwrap()
}

async fn walk_ban_pages(f: &Fixture, query: &str, total: usize) -> Vec<i64> {
    let mut ids = Vec::new();
    let mut page = ban_page(f, query).await;
    for index in 0..total {
        assert_eq!(page["total"], total);
        let user_ids = ban_user_ids(&page);
        assert_eq!(user_ids.len(), 1, "{query}: {page}");
        ids.extend(user_ids);
        if index + 1 == total {
            assert!(page["next_cursor"].is_null(), "{query}: {page}");
        } else {
            page = ban_page(f, &format!("{query}&after={}", ban_page_cursor(&page))).await;
        }
    }
    ids
}

#[tokio::test]
async fn queued_ban_handoff_lists_the_ban_after_the_bot_confirms_it() {
    let f = Fixture::enrolled(false, &[10]).await;
    let queued = f
        .json_is(
            "POST",
            "/api/guilds/10/ban",
            &json!({"request_id":action_key("handoff"),"user_id":"99"}),
            202,
        )
        .await;
    assert!(
        f.post_ok("/api/guilds/10/bans", "").await["bans"]
            .as_array()
            .unwrap()
            .is_empty(),
        "queued is not banned"
    );
    let discord = TestDiscordActions::allowed(None);
    jmodguard_bot::action_worker::drain_with_tenant(
        &f.app.db,
        &f.app.tenant,
        &discord,
        &jmodguard_bot::action_worker::WorkerLimits::default(),
    )
    .await
    .unwrap();
    assert_eq!(
        *discord.bans.lock(),
        vec![(10, 99, 0, "banned via WebUI".to_owned())]
    );
    let history = f.post_ok("/api/guilds/10/actions", "").await;
    assert_eq!(history[0]["id"], queued["id"]);
    assert_eq!(history[0]["state"], "succeeded");
    assert_eq!(history[0]["outcome"], "banned");
    let listed = f.post_ok("/api/guilds/10/bans", "").await;
    let row = &listed["bans"][0];
    assert_eq!(row["user_id"], "99");
    assert_eq!(row["active"], true);
    assert_eq!(row["moderator_id"], "42");
    assert_eq!(row["reason"], "banned via WebUI");
}

#[tokio::test]
async fn claimed_work_and_stuck_log_channels_can_be_cancelled_for_recovery() {
    let f = Fixture::enrolled(true, &[10]).await;
    let unban = f
        .json_is(
            "POST",
            "/api/guilds/10/unban",
            &json!({"request_id":action_key("claimed"),"user_id":"99"}),
            202,
        )
        .await;
    let claimed = db::claim_bot_action(&f.app.db, unban["created_at"].as_i64().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(claimed.id, unban["id"].as_str().unwrap());
    f.del_ok(&format!("/api/guilds/10/actions/{}", claimed.id), "")
        .await;
    let again = f
        .json_is(
            "POST",
            "/api/guilds/10/unban",
            &json!({"request_id":action_key("claimed-retry"),"user_id":"99"}),
            202,
        )
        .await;
    assert_eq!(again["state"], "pending");
    f.del_ok(
        &format!("/api/guilds/10/actions/{}", again["id"].as_str().unwrap()),
        "",
    )
    .await;

    let log = f
        .json_is(
            "PUT",
            "/api/guilds/10/logchannels/message_edit",
            &json!({"request_id":action_key("log-run"),"channel_id":"123"}),
            202,
        )
        .await;
    let running = db::claim_bot_action(&f.app.db, log["created_at"].as_i64().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(running.id, log["id"].as_str().unwrap());
    assert!(
        db::begin_bot_action(&f.app.db, &running, running.created_at)
            .await
            .unwrap()
    );
    f.del_ok(&format!("/api/guilds/10/actions/{}", running.id), "")
        .await;
    let newer = f
        .json_is(
            "PUT",
            "/api/guilds/10/logchannels/message_edit",
            &json!({"request_id":action_key("log-retry"),"channel_id":"124"}),
            202,
        )
        .await;
    assert_eq!(newer["state"], "pending");
    assert_ne!(newer["id"], log["id"]);
    f.del_ok(
        &format!("/api/guilds/10/actions/{}", newer["id"].as_str().unwrap()),
        "",
    )
    .await;

    let running_unban_job = f
        .json_is(
            "POST",
            "/api/guilds/10/unban",
            &json!({"request_id":action_key("running-unban"),"user_id":"99"}),
            202,
        )
        .await;
    let running_unban =
        db::claim_bot_action(&f.app.db, running_unban_job["created_at"].as_i64().unwrap())
            .await
            .unwrap()
            .unwrap();
    assert_eq!(running_unban.id, running_unban_job["id"].as_str().unwrap());
    assert!(
        db::begin_bot_action(&f.app.db, &running_unban, running_unban.created_at)
            .await
            .unwrap()
    );
    let body = f
        .req_is(
            "DELETE",
            &format!("/api/guilds/10/actions/{}", running_unban.id),
            "",
            400,
        )
        .await;
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("only unstarted work can be cancelled"),
        "{body}"
    );
}

#[tokio::test]
async fn action_requests_require_ids_reject_forged_authority_and_report_expiry() {
    let f = Fixture::enrolled(false, &[10]).await;
    for (method, path, body) in [
        ("POST", "/api/guilds/10/unban", json!({"user_id":"99"})),
        (
            "PUT",
            "/api/guilds/10/logchannels/message_edit",
            json!({"channel_id":"123"}),
        ),
        (
            "DELETE",
            "/api/guilds/10/logchannels/message_edit",
            json!({}),
        ),
        (
            "POST",
            "/api/guilds/10/unban",
            json!({"request_id":action_key("forged"),"user_id":"99","actor_id":"123"}),
        ),
    ] {
        f.json_is(method, path, &body, 422).await;
    }
    for (key, status, code) in [
        ("invalid", StatusCode::BAD_REQUEST, "action_request_invalid"),
        ("1_old", StatusCode::GONE, "action_request_expired"),
    ] {
        f.json_err(
            "POST",
            "/api/guilds/10/unban",
            &json!({"request_id":key,"user_id":"99"}),
            status.as_u16(),
            code,
        )
        .await;
    }
    assert!(
        db::recent_bot_actions(&f.app.db, 10)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn action_key_errors_survive_the_bot_control_link() {
    let mut f = Fixture::enrolled(true, &[10]).await;
    let bot = f.attach_save_writer().await;
    for (key, status, code) in [
        ("1_old", StatusCode::GONE, "action_request_expired"),
        ("invalid", StatusCode::BAD_REQUEST, "action_request_invalid"),
    ] {
        f.json_err(
            "POST",
            "/api/guilds/10/unban",
            &json!({"request_id":key,"user_id":"99"}),
            status.as_u16(),
            code,
        )
        .await;
    }
    assert!(
        db::recent_bot_actions(&bot.db, 10)
            .await
            .unwrap()
            .is_empty()
    );
}

// A previous bot commits the write but returns no canonical rule body.
#[tokio::test(flavor = "multi_thread")]
async fn rule_save_legacy_ack_omits_patch() {
    for (rule_id, raw) in [
        (
            "invite",
            json!({"name":"Invite fixture", "description":"Operator guidance", "enabled":true}),
        ),
        (
            "custom:01234567",
            json!({
                "name":"Custom fixture", "description":"Operator guidance", "enabled":true,
                "params":{"kind":"pattern", "pattern":"fixture"},
                "actions":[{"at":1, "action":"warn"}],
            }),
        ),
    ] {
        let rule: crate::types::RuleDef = serde_json::from_value(raw).unwrap();
        let rule = serde_json::to_value(rule).unwrap();
        let mut f = Fixture::enrolled(true, &[10]).await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        f.use_writer_link(listener.local_addr().unwrap());
        let expected_id = rule_id.to_owned();
        let expected_rule = rule.clone();
        let peer = tokio::spawn(async move {
            let nonces = parking_lot::Mutex::new(jmodguard::control::NonceWindow::new());
            let (mut stream, op, _, _) = open_control_op(&listener, &nonces).await;
            let db::ControlOp::UpsertRule { id, rule, .. } = op else {
                panic!("expected UpsertRule, got {op:?}");
            };
            assert_eq!(id, expected_id);
            assert_eq!(serde_json::to_value(rule).unwrap(), expected_rule);
            write_control_reply(&mut stream, &db::ControlReply::Saved { body: Value::Null }).await;
        });
        let body = f
            .json_ok(
                "PUT",
                &format!("/api/guilds/10/rules/{rule_id}"),
                &json!({"scope":"guild", "data":rule}),
            )
            .await;
        assert_eq!(body["ok"], true, "{body}");
        assert!(
            body.get("config_patch").is_none(),
            "legacy acknowledgement must trigger an authoritative reload: {body}"
        );
        peer.await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn onboarding_trap_bot_and_dashboard_saves_compare_the_same_base() {
    use db::SqlExecutor;
    use jmodguard_bot::commands::{Args, CmdEnv, behaviors};
    use serenity::all::{
        ChannelId, Guild, GuildId, Member, PartialGuild, Permissions, Role, RoleId, UserId,
    };

    let guild_id = GuildId::new(10);
    let actor = UserId::new(7);
    let mut guild = Guild::default();
    guild.id = guild_id;
    guild.owner_id = UserId::new(1);
    let mut everyone = Role::default();
    everyone.id = RoleId::new(guild_id.get());
    guild.roles.insert(everyone.id, everyone);
    let mut manager = Role::default();
    manager.id = RoleId::new(30);
    manager.permissions = Permissions::MANAGE_GUILD;
    let mut member = Member::default();
    member.guild_id = guild_id;
    member.user.id = actor;
    member.roles.push(manager.id);
    guild.roles.insert(manager.id, manager);

    let gate = Arc::new(GuildResponseGate::default());
    let route = {
        let gate = Arc::clone(&gate);
        let guild = Arc::new(PartialGuild::from(guild));
        Router::new().route(
            "/api/v10/guilds/10",
            get(move || {
                let gate = Arc::clone(&gate);
                let guild = Arc::clone(&guild);
                async move {
                    gate.captured.notify_one();
                    gate.release.notified().await;
                    Json(guild.as_ref().clone())
                }
            }),
        )
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, route).await.unwrap() });
    let http = serenity::http::HttpBuilder::new("fixture")
        .proxy(format!("http://{address}"))
        .ratelimiter_disabled(true)
        .build();
    let ctx =
        command_context::fixture_context(Arc::new(http), Arc::new(serenity::cache::Cache::new()))
            .await;
    let command = jmodguard::defaults::default_commands()
        .into_iter()
        .find(|c| matches!(c.behavior, crate::types::Behavior::Rule { .. }))
        .unwrap();
    let id = jmodguard::onboarding_trap::RULE_ID;
    let args = format!("{id} dryrun off");
    let path = format!("/api/guilds/10/rules/{id}");
    let role = (1_u64 << 60) + 3;
    let conflict = "The onboarding trap changed. Reload the rule and try again.";

    for dashboard_first in [true, false] {
        let mut f = Fixture::enrolled(true, &[10]).await;
        let bot = f.attach_save_writer().await;
        let mut rule = db::get_rule(&bot.db, 0, id).await.unwrap().unwrap();
        rule.enabled = true;
        rule.params["role_id"] = json!(role);
        rule.params["remove_role_ids"] = json!(["22"]);
        let legacy = serde_json::to_string(&rule).unwrap();
        bot.db
            .with_conn(move |conn| {
                conn.execute_bounded(
                    "INSERT INTO rules(guild_id,rule_id,data) VALUES(10,?1,?2)",
                    db::params![id, legacy],
                    65536,
                )?;
                Ok(())
            })
            .await
            .unwrap();

        let response = f.get_ok(&path).await;
        let before: crate::types::RuleDef =
            serde_json::from_value(response["effective"].clone()).unwrap();
        assert_eq!(
            before.params["role_id"].as_str(),
            Some(role.to_string().as_str())
        );
        let config = f.post_ok("/api/guilds/10/config", "").await;
        let listed = config["rules"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["rule_id"] == id)
            .unwrap();
        assert_eq!(
            listed["effective"]["params"]["role_id"],
            before.params["role_id"]
        );
        assert_eq!(
            bot.configs
                .get(&bot.db, guild_id.get())
                .await
                .unwrap()
                .rules[id],
            before
        );

        let mut dashboard = before.clone();
        dashboard.params["join_window_minutes"] = json!(15);
        dashboard.params["role_id"] = json!(role);
        let payload = json!({"scope":"guild","data":dashboard,"expected":before});
        dashboard.params["role_id"] = before.params["role_id"].clone();
        let env = CmdEnv {
            app: &bot,
            ctx: &ctx,
            cmd: &command,
            guild_id,
            channel_id: ChannelId::new(2),
            actor,
            actor_member: member.clone(),
            args: Args::new(&args),
            dm: false,
            source_message: None,
        };
        let command_save = behaviors::run(&env);
        tokio::pin!(command_save);
        let original_version = db::get_config_version(&bot.db).await.unwrap();
        tokio::select! {
            result = &mut command_save => {
                panic!("command did not wait for its guild permission check: {:?}", result.err());
            }
            captured = tokio::time::timeout(std::time::Duration::from_secs(10), gate.captured.notified()) => {
                captured.expect("command checks guild permissions");
            }
        }

        let expected = if dashboard_first {
            let reply = f.json_ok("PUT", &path, &payload).await;
            assert_eq!(reply["config_patch"]["value"], json!(dashboard));
            assert_eq!(
                db::get_config_version(&bot.db).await.unwrap(),
                original_version + 1
            );
            gate.release.notify_one();
            let error = command_save.await.err().expect("stale command is rejected");
            assert_eq!(error.to_string(), conflict);
            dashboard
        } else {
            gate.release.notify_one();
            command_save.await.unwrap();
            assert_eq!(
                db::get_config_version(&bot.db).await.unwrap(),
                original_version + 1
            );
            let reply = f.json_is("PUT", &path, &payload, 400).await;
            assert_eq!(reply["error"], conflict);
            let mut command_rule = before;
            command_rule.dry_run = false;
            command_rule
        };

        let saved = db::get_rule(&bot.db, 10, id).await.unwrap().unwrap();
        assert_eq!(saved, expected);
        assert_eq!(
            db::get_config_version(&bot.db).await.unwrap(),
            original_version + 1
        );

        let mut replacement = saved.clone();
        replacement.params["join_window_minutes"] = json!(12);
        replacement.params["role_id"] = json!(role);
        let payload = json!({"scope":"guild","data":replacement,"expected":saved});
        let reply = f.json_ok("PUT", &path, &payload).await;
        replacement.params["role_id"] = saved.params["role_id"].clone();
        assert_eq!(reply["config_patch"]["value"], json!(replacement));
        assert_eq!(
            db::get_rule(&bot.db, 10, id).await.unwrap(),
            Some(replacement)
        );
    }

    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
}

#[tokio::test(flavor = "multi_thread")]
async fn onboarding_role_removal_manage_server_can_enable_and_change_roles() {
    let mut f = Fixture::enrolled(true, &[10]).await;
    let bot = f.attach_save_writer().await;
    let id = jmodguard::onboarding_trap::RULE_ID;
    let path = format!("/api/guilds/10/rules/{id}");
    let mut current = db::get_rule(&bot.db, 0, id).await.unwrap().unwrap();

    for roles in [json!(["22"]), json!(["24", "23"])] {
        let mut next = current.clone();
        next.enabled = true;
        next.dry_run = false;
        next.params["role_id"] = json!("20");
        next.params["remove_role_ids"] = roles;
        // The trap acts in no channel, so one in both lists can't block its save.
        next.whitelist_channels = vec![70];
        next.include_channels = vec![70];
        let saved = f
            .json_ok(
                "PUT",
                &path,
                &json!({"scope":"guild","expected":current,"data":next}),
            )
            .await;
        assert_eq!(
            saved["config_patch"]["value"],
            serde_json::to_value(&next).unwrap()
        );
        assert_eq!(
            db::get_rule(&bot.db, 10, id).await.unwrap(),
            Some(next.clone())
        );
        current = next;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn onboarding_role_removal_delegated_settings_cannot_change_or_activate_policy() {
    use db::guild_data::AccessLevel;
    use serde_json::json;

    let mut f = Fixture::enrolled(true, &[10, 20]).await;
    f.activate(10).await;
    set_access_roles(&f, 10, vec![access_role(555, AccessLevel::Settings)]).await;
    let bot = f.attach_save_writer().await;
    demote_to_member(&f).await;
    f.discord.member_roles.lock().insert(10, vec!["555".into()]);

    let id = jmodguard::onboarding_trap::RULE_ID;
    let path = format!("/api/guilds/10/rules/{id}");
    let mut empty = db::get_rule(&bot.db, 0, id).await.unwrap().unwrap();
    empty.params["role_id"] = json!("20");
    let mut staged = empty.clone();
    staged.params["remove_role_ids"] = json!(["22", "23"]);
    let mut disabled_live = staged.clone();
    disabled_live.dry_run = false;
    let mut preview = staged.clone();
    preview.enabled = true;
    let mut live = preview.clone();
    live.dry_run = false;
    live.whitelist_users = vec![50];

    for (label, current, mut next) in [
        ("add roles", &empty, staged.clone()),
        ("reorder roles", &staged, staged.clone()),
        ("enable", &disabled_live, live.clone()),
        ("leave dry-run", &preview, live.clone()),
        ("change live trigger", &live, live.clone()),
        ("change live window", &live, live.clone()),
        ("change live exemptions", &live, live.clone()),
        ("clear roles", &live, live.clone()),
        ("forge expected", &empty, staged.clone()),
    ] {
        db::upsert_rule(&bot.db, 10, id, current).await.unwrap();
        let version = db::get_config_version(&bot.db).await.unwrap();
        match label {
            "reorder roles" => next.params["remove_role_ids"] = json!(["23", "22"]),
            "change live trigger" => next.params["role_id"] = json!("21"),
            "change live window" => next.params["join_window_minutes"] = json!(0),
            "change live exemptions" => next.whitelist_users.clear(),
            "clear roles" => next.params["remove_role_ids"] = json!([]),
            _ => {}
        }
        if matches!(label, "enable" | "leave dry-run") {
            next.whitelist_users.clear();
        }
        let expected = if label == "forge expected" {
            &next
        } else {
            current
        };
        f.json_err(
            "PUT",
            &path,
            &json!({"scope":"guild","expected":expected,"data":next}),
            403,
            "guild_access_denied",
        )
        .await;
        assert_eq!(
            db::get_config_version(&bot.db).await.unwrap(),
            version,
            "{label}"
        );
        assert_eq!(
            db::get_rule(&bot.db, 10, id).await.unwrap().as_ref(),
            Some(current),
            "{label}"
        );
    }

    db::upsert_rule(&bot.db, 10, id, &live).await.unwrap();
    let version = db::get_config_version(&bot.db).await.unwrap();
    for (method, path, payload, expected) in [
        ("DELETE", path.as_str(), json!({}), StatusCode::BAD_REQUEST),
        (
            "POST",
            "/api/guilds/10/copy",
            json!({"from_guild_id":"20","sections":["all"]}),
            StatusCode::BAD_REQUEST,
        ),
        (
            "PUT",
            "/api/guilds/10/settings",
            json!({"prefix":"?","rules":[live]}),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ] {
        f.json_is(method, path, &payload, expected.as_u16()).await;
        assert_eq!(db::get_config_version(&bot.db).await.unwrap(), version);
        assert_eq!(
            db::get_rule(&bot.db, 10, id).await.unwrap(),
            Some(live.clone())
        );
    }

    let mut safe = live.clone();
    safe.params["cleanup_window_minutes"] = json!(12);
    f.json_ok(
        "PUT",
        &path,
        &json!({"scope":"guild","expected":live,"data":safe}),
    )
    .await;
    assert_eq!(db::get_rule(&bot.db, 10, id).await.unwrap(), Some(safe));
}

#[tokio::test(flavor = "multi_thread")]
async fn invite_description_save_patch_uses_canonical_rule() {
    use db::SqlExecutor;
    const OLD: &str =
        "Discord invite links (whitelisted servers can be configured in params.allowlist_guilds).";
    for (guild, scope, clear) in [
        (0, "global", false),
        (10, "guild", false),
        (10, "global", false),
        (10, "global", true),
    ] {
        let mut f = Fixture::enrolled(true, &[10]).await;
        let mut old = db::get_rule(&f.app.db, 0, "invite").await.unwrap().unwrap();
        old.description = OLD.into();
        let old_json = serde_json::to_string(&old).unwrap();
        f.app
            .db
            .with_conn(move |conn| {
                conn.execute_bounded(
                    "DELETE FROM meta WHERE key = 'invite_description_v1'",
                    (),
                    1024,
                )?;
                conn.execute_bounded(
                    "UPDATE rules SET data = ?1 WHERE rule_id = 'invite'",
                    db::params![old_json],
                    64 * 1024,
                )?;
                Ok(())
            })
            .await
            .unwrap();
        drop(db::Db::open(&f.path, 2).unwrap());
        let bot = f.attach_save_writer().await;
        let target = if scope == "global" { 0 } else { 10 };
        let mut rule = db::get_rule(&bot.db, 0, "invite").await.unwrap().unwrap();
        let current = rule.description.clone();
        let path = format!("/api/guilds/{guild}/rules/invite");
        db::upsert_rule(&bot.db, target, "invite", &rule)
            .await
            .unwrap();
        // A channel in both lists is refused in either scope and nothing is stored,
        // even as Off when only the server's own rule already has it.
        let mut conflicting = rule.clone();
        conflicting.enabled = false;
        conflicting.whitelist_channels = vec![70, 71];
        conflicting.include_channels = vec![71];
        if guild != target {
            let own = db::upsert_rule(&bot.db, guild, "invite", &conflicting);
            own.await.unwrap();
        }
        let body = json!({"scope": scope, "data": conflicting, "clear_guild_override": clear});
        let error = f.json_is("PUT", &path, &body, 400).await["error"].to_string();
        assert!(error.contains("(under Scope): 71."), "{error}");
        let stored = db::get_rule(&bot.db, target, "invite").await.unwrap();
        assert_eq!(stored.as_ref(), Some(&rule));
        for (submitted, expected) in [
            (OLD, current.as_str()),
            ("Custom API guidance", "Custom API guidance"),
            (OLD, "Custom API guidance"),
        ] {
            rule.description = submitted.into();
            rule.enabled = false;
            let body = f
                .json_ok(
                    "PUT",
                    &path,
                    &json!({"scope": scope, "data": rule, "clear_guild_override": clear}),
                )
                .await;
            let mut expected_rule = rule.clone();
            expected_rule.description = expected.into();
            assert_eq!(
                body["config_patch"]["value"],
                json!(expected_rule),
                "{guild}/{scope}/{clear}"
            );
            assert_eq!(body["config_patch"]["scope"], scope);
            assert_eq!(body["config_patch"]["cleared_guild_override"], clear);
            let stored = db::get_rule(&bot.db, target, "invite")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(json!(stored), body["config_patch"]["value"]);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn velocity_promotion_applies_an_explicit_limit_replacement() {
    use db::SqlExecutor;

    let mut f = Fixture::enrolled(true, &[10]).await;
    let bot = f.attach_save_writer().await;
    let mut rule = db::get_rule(&bot.db, 0, "velocity").await.unwrap().unwrap();
    rule.params["max_messages"] = json!(1.0);
    let stored_source = serde_json::to_string(&rule).unwrap();
    bot.db
        .with_conn(move |conn| {
            conn.execute_bounded(
                "INSERT INTO rules (guild_id, rule_id, data) VALUES (10, 'velocity', ?1)",
                db::params![stored_source],
                64 * 1024,
            )?;
            Ok(())
        })
        .await
        .unwrap();

    let path = "/api/guilds/10/rules/velocity";
    let replacement = |r: &crate::types::RuleDef| {
        json!({
            "scope": "global", "data": r, "clear_guild_override": true, "replace_velocity_limit": true,
        })
    };
    f.json_is("PUT", path, &replacement(&rule), 400).await;
    assert!(
        db::get_rule(&bot.db, 10, "velocity")
            .await
            .unwrap()
            .is_some()
    );

    rule.params["max_messages"] = json!(1);
    let body = f.json_ok("PUT", path, &replacement(&rule)).await;
    let global = db::get_rule(&bot.db, 0, "velocity").await.unwrap().unwrap();
    assert_eq!(global.params["max_messages"], json!(1));
    assert_eq!(jmodguard::types::velocity_max_messages(&global.params), 1);
    assert_eq!(body["config_patch"]["value"]["params"], global.params);
    assert!(
        db::get_rule(&bot.db, 10, "velocity")
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn recovered_global_rule_save_cannot_clear_a_newer_override() {
    let mut f = Fixture::enrolled(true, &[10]).await;
    let enrollment = f.enrollment(10).await;
    let bot = f.attach_save_writer().await;
    let rule: crate::types::RuleDef =
        serde_json::from_value(json!({"name":"original", "description":"", "enabled":false}))
            .unwrap();
    db::upsert_rule(&bot.db, 10, "mention_spam", &rule)
        .await
        .unwrap();
    let path = "/api/guilds/10/rules/mention_spam";
    let id = "b".repeat(64);
    let body = json!({"scope":"global", "data":rule, "clear_guild_override":true});
    let saved = f
        .save_ok("PUT", path, &body, (&id, false), &enrollment.id)
        .await;
    assert!(
        db::get_rule(&bot.db, 10, "mention_spam")
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        db::get_rule(&bot.db, 0, "mention_spam")
            .await
            .unwrap()
            .unwrap()
            .name,
        "original"
    );
    let mut newer = rule.clone();
    newer.name = "newer override".into();
    newer.enabled = true;
    db::upsert_rule(&bot.db, 10, "mention_spam", &newer)
        .await
        .unwrap();
    assert_eq!(
        f.save_ok("PUT", path, &body, (&id, true), &enrollment.id)
            .await,
        saved
    );
    assert_eq!(
        db::get_rule(&bot.db, 10, "mention_spam")
            .await
            .unwrap()
            .unwrap()
            .name,
        "newer override"
    );
    let legacy = json!({"scope":"global", "data":rule});
    f.save_ok(
        "PUT",
        path,
        &legacy,
        (&"c".repeat(64), false),
        &enrollment.id,
    )
    .await;
    assert_eq!(
        db::get_rule(&bot.db, 10, "mention_spam")
            .await
            .unwrap()
            .unwrap()
            .name,
        "newer override"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn expired_save_receipt_permits_a_fresh_explicit_attempt() {
    let mut f = Fixture::enrolled(true, &[10]).await;
    let enrollment = f.enrollment(10).await;
    const BEFORE_EXPIRY_MS: i64 = 1_700_000_000_000;
    let writer_clock = Arc::new(std::sync::atomic::AtomicI64::new(BEFORE_EXPIRY_MS));
    let (completion, completed) = tokio::sync::oneshot::channel();
    let bot = f
        .attach_save_writer_with(jmodguard_bot::control_server::ListenerTestHooks {
            completion: Some(completion),
            wall_time_ms: Some(Arc::clone(&writer_clock)),
            ..Default::default()
        })
        .await;
    let hold = bot.activation.hold_rule();
    let id = "d".repeat(64);
    let body = json!({"scope":"guild", "pattern":"after-expiry"});
    let path = "/api/guilds/10/badwords";
    assert_eq!(
        f.request_save("POST", path, &body, (&id, false), &enrollment.id)
            .await
            .0,
        StatusCode::ACCEPTED
    );
    writer_clock.store(i64::MAX, Ordering::SeqCst);
    drop(hold);
    tokio::time::timeout(std::time::Duration::from_secs(10), completed)
        .await
        .expect("the held save did not finish after release")
        .expect("the writer dropped its completion signal");
    writer_clock.store(BEFORE_EXPIRY_MS, Ordering::SeqCst);
    let (status, rejection) = f
        .request_save("POST", path, &body, (&id, true), &enrollment.id)
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{rejection}");
    assert_eq!(rejection["code"], "save_expired");
    assert!(db::list_badwords(&bot.db, 10).await.unwrap().is_empty());
    assert_eq!(
        f.request_save("POST", path, &body, (&id, true), &enrollment.id)
            .await
            .1,
        rejection
    );
    f.save_ok(
        "POST",
        path,
        &body,
        (&"e".repeat(64), false),
        &enrollment.id,
    )
    .await;
    assert_eq!(db::list_badwords(&bot.db, 10).await.unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn delayed_save_is_pending_then_retrievable_without_another_insert() {
    let mut f = Fixture::enrolled(true, &[10]).await;
    let enrollment = f.enrollment(10).await;
    let bot = f.attach_save_writer().await;
    let id = "a".repeat(64);
    let path = "/api/guilds/10/badwords";
    let body = json!({"scope":"guild","pattern":"retry-once"});
    let hold = bot.activation.hold_rule();
    let pending = tokio::time::timeout(
        std::time::Duration::from_secs(8),
        f.request_save("POST", path, &body, (&id, false), &enrollment.id),
    )
    .await;
    drop(hold);
    let (status, pending) =
        pending.expect("accepted save must return pending before moderation completes");
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(pending["code"], "save_pending");
    let saved = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let (status, reply) = f
                .request_save("POST", path, &body, (&id, true), &enrollment.id)
                .await;
            if status != StatusCode::ACCEPTED {
                assert_eq!(status, StatusCode::OK, "{reply}");
                break reply;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("released save must reach a terminal receipt");
    assert_eq!(
        f.save_ok("POST", path, &body, (&id, true), &enrollment.id)
            .await,
        saved
    );
    let diff = json!({"scope":"guild","pattern":"different-payload"});
    assert_eq!(
        f.request_save("POST", path, &diff, (&id, true), &enrollment.id)
            .await
            .0,
        StatusCode::CONFLICT
    );
    let words = db::list_badwords(&bot.db, 10).await.unwrap();
    assert_eq!(words.len(), 1);
    assert_eq!(words[0].pattern, "retry-once");
}

#[tokio::test(flavor = "multi_thread")]
async fn action_errors_from_legacy_or_future_control_peers_stay_generic() {
    let mut f = Fixture::enrolled(true, &[10]).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    f.use_writer_link(listener.local_addr().unwrap());
    let peer = tokio::spawn(async move {
        let nonces = parking_lot::Mutex::new(jmodguard::control::NonceWindow::new());
        for code in [None, Some("future_action_error")] {
            let (mut stream, op, _, _) = open_control_op(&listener, &nonces).await;
            assert!(matches!(op, db::ControlOp::EnqueueBotAction { .. }));
            let mut reply = json!({
                "status":"failed",
                "message":"Server membership changed. Reload before making a new request.",
            });
            if let Some(code) = code {
                reply["code"] = code.into();
            }
            write_control_reply(&mut stream, &reply).await;
        }
    });
    for _ in 0..2 {
        let body = f
            .json_is(
                "POST",
                "/api/guilds/10/unban",
                &json!({"request_id":action_key("compat"),"user_id":"99"}),
                400,
            )
            .await;
        assert!(body.get("code").is_none(), "{body}");
        assert_eq!(
            body["error"],
            "Could not queue action. Check pending actions and retry using the same request ID."
        );
    }
    peer.await.unwrap();
}

#[tokio::test]
async fn moderation_pages_require_loaded_membership_and_current_permissions() {
    let f = Fixture::enrolled(true, &[10]).await;
    let old = f.enrollment(10).await;
    db::insert_event(
        &f.app.db,
        10,
        "member_ban",
        Some(123),
        None,
        &json!({"reason":"fixture"}),
    )
    .await
    .unwrap();
    db::record_ban(&f.app.db, 10, 123, None, "fixture")
        .await
        .unwrap();
    // Out-of-range user IDs are rejected before querying.
    let bad_user = f
        .get_is("/api/guilds/10/events?user=18446744073709551615", 400)
        .await;
    assert_eq!(bad_user["error"], "invalid user id");
    for path in [
        "events?user=123&limit=1",
        "events?user=123&limit=1&sort=date",
        "bans?limit=1",
        "stats",
    ] {
        let path = format!("/api/guilds/10/{path}");
        f.token_err("GET", &path, "", None, 409, "guild_enrollment_changed")
            .await;
        f.token_is("GET", &path, "", Some(&old.id), 200).await;
    }
    db::enroll_test_dashboard_guild(&f.app.db, 10, 101)
        .await
        .unwrap();
    for route in ["events", "bans", "stats"] {
        let path = format!("/api/guilds/10/{route}");
        f.token_err(
            "GET",
            &path,
            "",
            Some(&old.id),
            409,
            "guild_enrollment_changed",
        )
        .await;
        f.get_ok(&path).await;
        f.get_is(&format!("/api/guilds/0/{route}"), 400).await;
    }
    expire_auth_cache(&f.app, GUILD_AUTH_CACHE_TTL).await;
    f.discord.guilds.lock().clear();
    for route in ["events", "bans", "stats"] {
        f.get_is(&format!("/api/guilds/10/{route}"), 400).await;
    }
}

#[tokio::test]
async fn audit_log_event_pages_sort_seek_and_preserve_filters() {
    let f = Fixture::enrolled(false, &[10]).await;
    f.exec_batch(
        "INSERT INTO events (id, guild_id, event_type, user_id, actor_id, created_at) VALUES
                    (11, 10, 'member_kick', 20, NULL, '2026-01-02T00:00:00Z'),
                    (12, 10, 'member_ban', 3, 9, '2026-01-01T16:00:00-08:00'),
                    (13, 10, 'member_ban', 3, 10, '2026-01-01T23:59:00Z'),
                    (14, 10, 'member_kick', NULL, 9, '2026-01-01T00:00:00Z'),
                    (15, 10, 'member_ban', 20, NULL, '2026-01-02T00:00:00.100Z'),
                    (16, 20, 'member_ban', 3, 9, '2026-01-02T10:00:00Z');",
    )
    .await;
    let route = "/api/guilds/10/events";
    let ids = |page: &Value| {
        page["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["id"].as_i64().unwrap())
            .collect::<Vec<_>>()
    };

    let page = f.post_ok(&format!("{route}?limit=5&dir=desc"), "").await;
    assert_eq!(ids(&page), [15, 12, 11, 13, 14]);
    assert!(page["next_cursor"].is_null());

    for (sort, ascending) in [
        ("date", [14, 13, 11, 12, 15]),
        ("event", [12, 13, 15, 11, 14]),
        ("user", [14, 12, 13, 11, 15]),
        ("actor", [11, 15, 12, 14, 13]),
    ] {
        for dir in ["asc", "desc"] {
            let mut expected = ascending;
            if dir == "desc" {
                expected.reverse();
            }
            let mut after = String::new();
            for id in expected {
                let page = f
                    .post_ok(&format!("{route}?sort={sort}&dir={dir}&limit=1{after}"), "")
                    .await;
                assert_eq!(ids(&page), [id], "{sort} {dir}");
                after = page["next_cursor"]
                    .as_str()
                    .map(|c| format!("&after={c}"))
                    .unwrap_or_default();
                assert_eq!(after.is_empty(), id == expected[4], "{sort} {dir}");
            }
        }
    }

    let filter = "event=member_ban&user=3&sort=event&dir=asc";
    let first = f.post_ok(&format!("{route}?{filter}&limit=1"), "").await;
    assert_eq!(ids(&first), [12]);
    assert_eq!(first["events"][0]["user_id"], "3");
    let cursor = first["next_cursor"].as_str().unwrap();
    let next = f
        .post_ok(&format!("{route}?{filter}&after={cursor}&limit=50"), "")
        .await;
    assert_eq!(ids(&next), [13]);
    assert!(next["next_cursor"].is_null());
    for query in [
        "event=member_kick&user=3&sort=event&dir=asc",
        "event=member_ban&user=20&sort=event&dir=asc",
        "event=member_ban&user=3&sort=actor&dir=asc",
        "event=member_ban&user=3&sort=event&dir=desc",
    ] {
        let body = f
            .post_is(&format!("{route}?{query}&after={cursor}"), "", 400)
            .await;
        assert!(body["error"].as_str().unwrap().contains("list cursor"));
    }
    for query in ["sort=details", "dir=sideways", "after=invalid"] {
        f.post_is(&format!("{route}?{query}"), "", 400).await;
    }

    let long_id = db::insert_event(&f.app.db, 10, &"z".repeat(4096), None, None, &Value::Null)
        .await
        .unwrap();
    let page = f.post_ok(&format!("{route}?sort=event&limit=1"), "").await;
    assert_eq!(ids(&page), [long_id]);
    let long_cursor = page["next_cursor"].as_str().unwrap();
    assert_eq!(
        ids(&f
            .post_ok(
                &format!("{route}?sort=event&limit=1&after={long_cursor}"),
                ""
            )
            .await),
        [14]
    );

    db::enroll_test_dashboard_guild(&f.app.db, 10, 101)
        .await
        .unwrap();
    let body = f
        .post_is(&format!("{route}?{filter}&after={cursor}"), "", 400)
        .await;
    assert!(body["error"].as_str().unwrap().contains("list cursor"));
}

#[tokio::test]
async fn audit_log_event_page_size_clamps_and_keeps_legacy_array_reads() {
    let f = Fixture::enrolled(false, &[10]).await;
    f.exec_batch(
        "WITH RECURSIVE sequence(n) AS (
                    VALUES (1) UNION ALL SELECT n + 1 FROM sequence WHERE n < 251
                )
                INSERT INTO events (id, guild_id, event_type, created_at)
                SELECT n, 10, 'member_ban', '2026-01-01T00:00:00Z' FROM sequence",
    )
    .await;
    let legacy = f.get_ok("/api/guilds/10/events?limit=1000").await;
    assert_eq!(legacy.as_array().unwrap().len(), 200);
    assert_eq!(legacy[0]["id"], 251);
    for (limit, expected) in [(0, 1), (1000, 250)] {
        let route = "/api/guilds/10/events?sort=date";
        let page = f.get_ok(&format!("{route}&limit={limit}")).await;
        let rows = page["events"].as_array().unwrap();
        assert_eq!(rows.len(), expected);
        assert_eq!(rows[0]["id"], 251);
        let cursor = page["next_cursor"].as_str().unwrap();
        let next = f
            .get_ok(&format!("{route}&after={cursor}&limit={limit}"))
            .await;
        assert_eq!(next["events"][0]["id"], 251 - expected);
        assert_eq!(next["next_cursor"].is_null(), limit == 1000);
    }
}

#[tokio::test]
async fn audit_log_event_search_combines_filters_and_matches_reasons_and_names() {
    let f = Fixture::activated(false, &[10]).await;
    let (store, scope) = f.live(10).await;
    store
        .initialize_member_directory(scope.clone(), 42, 1_000)
        .await
        .unwrap();
    for (user_id, username, nickname) in [(20, "spammer", Some("Spammy")), (9, "kit.mod", None)] {
        observe_test_member(
            &store,
            &scope,
            user_id,
            (Some(username), None, nickname),
            (900, 1_500),
        )
        .await;
    }
    f.exec_batch(
        r#"INSERT INTO events (id, guild_id, event_type, user_id, actor_id, data, created_at) VALUES
                    (21, 10, 'member_ban', 20, 9, '{"reason":"Posted phishing","source":"bot","audit_after_ms":5}', '2026-01-02T00:00:00Z'),
                    (22, 10, 'member_kick', 20, NULL, '{"reason":"spam"}', '2026-01-03T00:00:00Z'),
                    (23, 10, 'member_ban', 30, 9, '{"reason":"raid"}', '2026-01-03T12:00:00Z'),
                    (24, 10, 'automod', 30, NULL, 'not json', '2026-01-04T00:00:00Z'),
                    (25, 10, 'member_unban', 30, 31, '{"source":"phishing"}', '2026-01-05T00:00:00Z'),
                    (26, 20, 'member_ban', 20, 9, '{"reason":"Posted phishing"}', '2026-01-02T00:00:00Z'),
                    (27, 10, 'system', NULL, NULL, '{"reason":"Élan"}', '2026-01-06T00:00:00Z'),
                    (28, 10, 'system', NULL, NULL, '{"reason":"Éclair"}', '2026-01-07T00:00:00Z');"#,
    )
    .await;
    let ids = |page: &Value| {
        page["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["id"].as_i64().unwrap())
            .collect::<Vec<_>>()
    };

    for (query, expected) in [
        ("q=phishing", vec![21]),
        ("q=PHISH", vec![21]),
        ("q=spammy", vec![22, 21]),
        ("q=kit.mod", vec![23, 21]),
        ("q=member_kick", vec![22]),
        ("q=31", vec![25]),
        ("subject=spammer", vec![22, 21]),
        ("subject=20", vec![22, 21]),
        ("user=20&sort=date", vec![22, 21]),
        ("actor=kit", vec![23, 21]),
        ("actor=9", vec![23, 21]),
        ("subject=nobody", vec![]),
        ("from=2026-01-03&to=2026-01-04", vec![24, 23, 22]),
        (
            "event=member_ban&subject=spammer&actor=9&q=phish&from=2026-01-02&to=2026-01-02",
            vec![21],
        ),
        ("event=member_ban&subject=spammer&q=raid", vec![]),
    ] {
        assert_eq!(
            ids(&f
                .post_ok(&format!("/api/guilds/10/events?{query}"), "")
                .await),
            expected,
            "{query}"
        );
    }

    let page = f.post_ok("/api/guilds/10/events?subject=spammer", "").await;
    assert_eq!(page["names"]["20"]["display_name"], "Spammy");
    assert_eq!(page["names"]["9"]["username"], "kit.mod");

    let filter = "q=9&from=2026-01-02";
    let first = f
        .post_ok(
            &format!("/api/guilds/10/events?{filter}&sort=user&dir=asc&limit=1"),
            "",
        )
        .await;
    assert_eq!(ids(&first), [21]);
    let cursor = first["next_cursor"].as_str().unwrap();
    let next = f
        .post_ok(
            &format!("/api/guilds/10/events?{filter}&sort=user&dir=asc&after={cursor}"),
            "",
        )
        .await;
    assert_eq!(ids(&next), [23]);
    assert!(next["next_cursor"].is_null());
    for changed in [
        "q=8&from=2026-01-02&sort=user&dir=asc",
        "q=9&from=2026-01-03&sort=user&dir=asc",
        "q=9&from=2026-01-02&actor=9&sort=user&dir=asc",
        "q=9&from=2026-01-02&sort=date&dir=asc",
    ] {
        let body = f
            .post_is(
                &format!("/api/guilds/10/events?{changed}&after={cursor}"),
                "",
                400,
            )
            .await;
        assert!(body["error"].as_str().unwrap().contains("list cursor"));
    }

    let first = f
        .post_ok("/api/guilds/10/events?q=%C3%89&limit=1", "")
        .await;
    assert_eq!(ids(&first), [28]);
    let cursor = first["next_cursor"].as_str().unwrap();
    assert_eq!(
        ids(&f
            .post_ok(
                &format!("/api/guilds/10/events?q=%C3%89&after={cursor}"),
                ""
            )
            .await),
        [27]
    );
    let body = f
        .post_is(
            &format!("/api/guilds/10/events?q=%C3%A9&after={cursor}"),
            "",
            400,
        )
        .await;
    assert!(body["error"].as_str().unwrap().contains("list cursor"));

    for query in [
        "user=20&subject=20",
        "actor=0",
        "from=2026-01-05&to=2026-01-04",
        "from=2026-1-05",
    ] {
        f.post_is(&format!("/api/guilds/10/events?{query}"), "", 400)
            .await;
    }
}

fn configuration_read_routes() -> Vec<String> {
    vec![
        format!("rules/{}", crate::types::RULE_IDS[0]),
        "badwords".into(),
        "commands".into(),
        "commands/fixture".into(),
        "templates".into(),
        "templates/fixture".into(),
        "logchannels".into(),
        "logchannels/fixture".into(),
    ]
}

#[tokio::test]
async fn individual_configuration_reads_enforce_membership_permission_and_owner_global_scope() {
    let f = Fixture::enrolled(true, &[10]).await;
    let original = f.enrollment(10).await;
    for suffix in configuration_read_routes() {
        let path = format!("/api/guilds/10/{suffix}");
        f.token_err("GET", &path, "", None, 409, "guild_enrollment_changed")
            .await;
        f.token_is("GET", &path, "", Some(&original.id), 200).await;
    }
    db::enroll_test_dashboard_guild(&f.app.db, 10, 101)
        .await
        .unwrap();
    for suffix in configuration_read_routes() {
        let path = format!("/api/guilds/10/{suffix}");
        f.token_err(
            "GET",
            &path,
            "",
            Some(&original.id),
            409,
            "guild_enrollment_changed",
        )
        .await;
        f.get_ok(&path).await;
    }
    expire_auth_cache(&f.app, GUILD_AUTH_CACHE_TTL).await;
    f.discord.guilds.lock().clear();
    for suffix in configuration_read_routes() {
        f.get_is(&format!("/api/guilds/10/{suffix}"), 400).await;
        f.token_is("GET", &format!("/api/guilds/0/{suffix}"), "", None, 200)
            .await;
    }

    // Non-owner guild manager cannot read global context.
    let manager = Fixture::enrolled(false, &[10]).await;
    for suffix in configuration_read_routes() {
        manager
            .get_is(&format!("/api/guilds/0/{suffix}"), 400)
            .await;
        manager.get_ok(&format!("/api/guilds/10/{suffix}")).await;
    }
}

#[tokio::test]
async fn builtin_command_reads_apply_the_server_override_within_its_floor() {
    use jmodguard::db::SqlExecutor;

    let f = Fixture::enrolled(false, &[10]).await;
    let shipped_commands = crate::defaults::default_commands();
    let shipped = shipped_commands
        .iter()
        .find(|c| c.name == "ban")
        .expect("ban")
        .clone();
    let shipped_voice = shipped_commands
        .iter()
        .find(|c| c.name == "voice")
        .expect("voice")
        .clone();
    let mut stored = shipped.clone();
    stored.enabled = false;
    stored.permission = "owner".into();
    stored.roles = vec![555];
    stored.channels = vec![777];
    stored.description = "legacy dashboard row".into();
    stored.aliases = vec!["legacy-alias".into()];
    stored.builtin_override = true;
    let mut stored_voice = shipped_voice.clone();
    stored_voice.enabled = false;
    stored_voice.description = "legacy voice row".into();
    stored_voice.behavior = crate::types::Behavior::Say;
    stored_voice.builtin_override = true;
    let stored_json = serde_json::to_string(&stored).unwrap();
    let voice_json = serde_json::to_string(&stored_voice).unwrap();
    f.app
        .db
        .with_conn(move |conn| {
            conn.execute_bounded(
                "INSERT INTO commands(guild_id,name,data) VALUES (10,'ban',?1),(10,'voice',?2)",
                jmodguard::db::params![stored_json, voice_json],
                64 * 1024 * 1024,
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let check_ban = |effective: &Value| {
        assert_eq!(effective["description"], "legacy dashboard row");
        assert_eq!(effective["aliases"], json!(["legacy-alias"]));
        assert_eq!(effective["enabled"], false);
        assert_eq!(effective["permission"], "owner");
        assert_eq!(effective["roles"], json!(["555"]));
        assert_eq!(effective["channels"], json!(["777"]));
        assert_eq!(effective["behavior"]["kind"], "ban");
    };
    let check_voice = |effective: &Value| {
        assert_eq!(effective["description"], "legacy voice row");
        assert_eq!(
            effective["behavior"]["kind"], "voice",
            "the shipped behavior kind stays"
        );
        assert_eq!(effective["enabled"], false);
        assert_eq!(effective["permission"], shipped_voice.permission.as_str());
    };
    let body = f.get_ok("/api/guilds/10/commands/ban").await;
    check_ban(&body["effective"]);
    assert_eq!(
        body["guild_override"]["description"],
        "legacy dashboard row"
    );
    for method in ["GET", "POST"] {
        let bundle = f.req_is(method, "/api/guilds/10/config", "", 200u16).await;
        let commands = bundle["commands"].as_array().expect("commands");
        let ban = commands
            .iter()
            .find(|r| r["name"] == "ban")
            .expect("bundle ban");
        check_ban(&ban["effective"]);
        assert_eq!(ban["guild_override"]["description"], "legacy dashboard row");
        assert_eq!(
            (ban["builtin"].clone(), ban["min_permission"].clone()),
            (json!(true), json!("mod"))
        );
        let voice = commands
            .iter()
            .find(|r| r["name"] == "voice")
            .expect("bundle voice");
        check_voice(&voice["effective"]);
        assert_eq!(voice["guild_override"]["description"], "legacy voice row");
    }
    let listed = f.get_ok("/api/guilds/10/commands").await;
    let listed_ban = listed["commands"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["name"] == "ban")
        .unwrap();
    check_ban(&listed_ban["effective"]);
    check_voice(&f.get_ok("/api/guilds/10/commands/voice").await["effective"]);
    assert_eq!(
        listed["guild"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r[0] == "ban")
            .unwrap()[1]["description"],
        "legacy dashboard row"
    );

    let mut widened = shipped.clone();
    widened.permission = "everyone".into();
    let mut zero_role = shipped.clone();
    zero_role.roles = vec![0];
    for (invalid, needle) in [
        (widened, "needs at least `mod` permission"),
        (zero_role, "cannot be restricted to role ID 0"),
    ] {
        let (status, body) = f
            .request(
                "PUT",
                "/api/guilds/10/commands/ban",
                &json!({"scope":"guild","data":invalid}).to_string(),
            )
            .await;
        assert_ne!(status, StatusCode::OK, "{body}");
        assert!(body.to_string().contains(needle), "{body}");
    }
    let body = f.get_ok("/api/guilds/10/commands/ban").await;
    assert_eq!(
        body["guild_override"]["description"],
        "legacy dashboard row"
    );
    assert_eq!(
        body["guild_override"]["roles"],
        serde_json::to_value(&stored).unwrap()["roles"]
    );

    let mut edited = shipped.clone();
    edited.description = "server ban".into();
    f.json_ok(
        "PUT",
        "/api/guilds/10/commands/ban",
        &json!({"scope":"guild","data":edited}),
    )
    .await;
    assert_eq!(
        f.get_ok("/api/guilds/10/commands/ban").await["effective"]["description"],
        "server ban"
    );
    f.del_ok("/api/guilds/10/commands/ban", r#"{"scope":"guild"}"#)
        .await;
    let body = f.get_ok("/api/guilds/10/commands/ban").await;
    assert_eq!(body["effective"]["description"], shipped.description);
    assert_eq!(body["effective"]["permission"], shipped.permission.as_str());
}

#[tokio::test]
async fn command_saves_carry_no_patch_because_aliases_resolve_across_commands() {
    let f = Fixture::enrolled(false, &[10]).await;
    let mut ban = crate::defaults::default_commands()
        .into_iter()
        .find(|c| c.name == "ban")
        .unwrap();
    ban.aliases.push("hammer".into());
    assert_eq!(
        f.json_ok(
            "PUT",
            "/api/guilds/10/commands/ban",
            &json!({"scope":"guild","data":ban})
        )
        .await,
        json!({"ok": true})
    );
    let mut greet = crate::defaults::custom_command_fixture("greet");
    greet.aliases = vec!["hammer".into()];
    assert_eq!(
        f.json_ok(
            "POST",
            "/api/guilds/10/commands",
            &json!({"scope":"guild","data":greet})
        )
        .await,
        json!({"ok": true, "name": "greet"})
    );
    let mut warn = crate::defaults::default_commands()
        .into_iter()
        .find(|c| c.name == "warn")
        .unwrap();
    warn.aliases = vec!["hammer".into()];
    f.json_ok(
        "PUT",
        "/api/guilds/10/commands/warn",
        &json!({"scope":"guild","data":warn}),
    )
    .await;
    let bundle = f.post_ok("/api/guilds/10/config", "").await;
    let row = |name: &str| {
        bundle["commands"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["name"] == name)
            .cloned()
            .expect(name)
    };
    assert_eq!(row("greet")["guild_override"]["aliases"], json!(["hammer"]));
    assert_eq!(row("greet")["effective"]["aliases"], json!([]));
    assert_eq!(
        row("ban")["effective"]["aliases"],
        json!(["yeet", "b", "hammer"])
    );
    for name in ["ban", "warn", "greet"] {
        assert_eq!(
            f.get_ok(&format!("/api/guilds/10/commands/{name}")).await["effective"],
            row(name)["effective"],
            "{name}"
        );
    }
    let hammer = crate::defaults::custom_command_fixture("hammer");
    f.json_ok(
        "POST",
        "/api/guilds/10/commands",
        &json!({"scope":"guild","data":hammer}),
    )
    .await;
    let detail = f.get_ok("/api/guilds/10/commands/ban").await;
    assert_eq!(detail["effective"]["aliases"], json!(["yeet", "b"]));
    assert_eq!(
        detail["guild_override"]["aliases"],
        json!(["yeet", "b", "hammer"]),
        "raw saved aliases stay available for editing"
    );
}

#[tokio::test]
async fn enabled_only_command_updates_preserve_saved_fields_and_scope() {
    let f = Fixture::enrolled(true, &[10]).await;
    let mut custom = crate::defaults::custom_command_fixture("greet");
    custom.aliases = vec!["hello".into()];
    custom.roles = vec![3];
    custom.grant_roles = vec![5];
    custom.channels = vec![4];
    custom.cooldown_secs = 7;
    custom.response = "A saved reply".into();
    let mut builtin = crate::defaults::effective_builtin_command("ban", None).unwrap();
    builtin.description = "A server description".into();
    builtin.aliases.push("hammer".into());
    builtin.grant_roles = vec![6];
    let mut global = custom.clone();
    global.grant_roles.clear();
    global.description = "A global description".into();
    let global_only = crate::defaults::custom_command_fixture("global-only");
    for (guild, cmd) in [
        (10, &custom),
        (10, &builtin),
        (0, &global),
        (0, &global_only),
    ] {
        db::upsert_command(&f.app.db, guild, &cmd.name, cmd)
            .await
            .unwrap();
    }
    for (name, scope, layer) in [
        ("greet", "guild", "guild_override"),
        ("ban", "guild", "guild_override"),
        ("global-only", "global", "global"),
        // The bot owner's global switch leaves this server's own version alone.
        ("greet", "global", "global"),
    ] {
        let path = format!("/api/guilds/10/commands/{name}");
        let mut expected = f.get_ok(&path).await;
        let previous = expected[layer]["enabled"].as_bool().unwrap();
        assert_eq!(
            f.json_ok("PUT", &path, &json!({"scope": scope, "enabled": !previous}))
                .await,
            json!({"ok": true})
        );
        expected[layer]["enabled"] = (!previous).into();
        if scope == "guild" || expected["guild_override"].is_null() {
            expected["effective"]["enabled"] = (!previous).into();
        }
        assert_eq!(f.get_ok(&path).await, expected, "{name} {scope}");
    }
    assert_eq!(
        f.get_ok("/api/guilds/10/commands/ban").await["effective"]["grant_roles"],
        json!(["6"])
    );
}

#[tokio::test]
async fn system_admin_status_commands_are_listed_but_guild_admins_cannot_configure_them() {
    use jmodguard::db::SqlExecutor;

    let f = Fixture::enrolled(false, &[10]).await;
    let mut legacy = crate::defaults::custom_command_fixture("old-report");
    legacy.behavior = crate::types::Behavior::Stats;
    let data = serde_json::to_string(&legacy).unwrap();
    f.app
        .db
        .with_conn(move |conn| {
            conn.execute_bounded(
                "INSERT INTO commands(guild_id,name,data) VALUES (10,'old-report',?1)",
                jmodguard::db::params![data],
                64 * 1024 * 1024,
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let before = db::get_slash_registry_version(&f.app.db).await.unwrap();
    let listed = f.get_ok("/api/guilds/10/commands").await;
    let commands = listed["commands"].as_array().unwrap();
    let stats = commands.iter().find(|r| r["name"] == "stats").unwrap();
    assert_eq!(stats["system_admin_only"], true);
    assert_eq!(stats["effective"]["aliases"], json!(["status"]));
    assert!(
        commands
            .iter()
            .any(|r| r["name"] == "help" && r["system_admin_only"] == false)
    );
    assert!(
        commands
            .iter()
            .any(|r| r["name"] == "old-report" && r["system_admin_only"] == true)
    );

    let mut changed = stats["effective"].clone();
    changed["aliases"] = json!(["renamed"]);
    for (method, path, body) in [
        ("PUT", "/api/guilds/10/commands/stats", r#"{"scope":"guild","enabled":false}"#.to_owned()),
        ("PUT", "/api/guilds/10/commands/status", r#"{"scope":"guild","enabled":false}"#.to_owned()),
        ("PUT", "/api/guilds/10/commands/stats", json!({"scope": "guild", "data": changed}).to_string()),
        ("DELETE", "/api/guilds/10/commands/stats", r#"{"scope":"guild"}"#.to_owned()),
        ("PUT", "/api/guilds/10/commands/old-report", r#"{"scope":"guild","enabled":false}"#.to_owned()),
        (
            "PUT",
            "/api/guilds/10/commands/old-report",
            json!({"scope": "guild", "data": crate::defaults::custom_command_fixture("old-report")}).to_string(),
        ),
        ("DELETE", "/api/guilds/10/commands/old-report", r#"{"scope":"guild"}"#.to_owned()),
    ] {
        let response = f.req_is(method, path, &body, 400).await;
        assert!(
            response.to_string().contains("system admin commands cannot be configured here"),
            "{response}"
        );
    }
    assert!(
        db::get_command_row(&f.app.db, 10, "stats")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        db::get_command_row(&f.app.db, 10, "old-report")
            .await
            .unwrap()
            .unwrap()
            .behavior
            .is_system_admin_only()
    );
    assert_eq!(
        db::get_slash_registry_version(&f.app.db).await.unwrap(),
        before
    );
}

#[tokio::test]
async fn enabled_only_builtin_command_override_supports_fallback_and_updates_registry_and_audit() {
    use jmodguard::db::SqlExecutor;

    let f = Fixture::enrolled(false, &[10]).await;
    let path = "/api/guilds/10/commands/ban";
    let before = f.get_ok(path).await;
    assert_eq!(before["guild_override"], Value::Null);
    assert_eq!(before["effective"]["enabled"], true);
    let versions = db::get_version_state(&f.app.db).await.unwrap();
    let toggle = r#"{"scope":"guild","enabled":false}"#;
    f.put_ok(path, toggle).await;

    let stored: String = f
        .app
        .db
        .with_conn(|conn| {
            conn.query_row(
                "SELECT data FROM commands WHERE guild_id = 10 AND name = 'ban'",
                (),
                |row| Ok(row.get(0)?),
            )
        })
        .await
        .unwrap();
    let mut expected = before["effective"].clone();
    expected["enabled"] = false.into();
    expected["builtin_override"] = true.into();
    let decoded: crate::types::CommandDef =
        serde_json::from_str(&stored).expect("first toggle stores an older-readable command");
    assert_eq!(serde_json::to_value(decoded).unwrap(), expected);
    let bundle = f.post_ok("/api/guilds/10/config", "").await;
    let row = bundle["commands"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["name"] == "ban")
        .unwrap();
    assert_eq!(row["effective"], expected);
    let (version, revision, registry) = db::load_slash_commands_with_version_primary(&f.app.db, 10)
        .await
        .unwrap();
    assert!(!registry["ban"].enabled);
    assert!(version > versions.slash);
    assert_ne!(revision, versions.slash_revision);
    assert!(db::get_version_state(&f.app.db).await.unwrap().config > versions.config);

    // A repeated state is a no-op for the configuration, registration and audit.
    f.put_ok(path, toggle).await;
    assert_eq!(
        db::get_version_state(&f.app.db).await.unwrap().slash,
        version
    );
    let body = f
        .post_ok("/api/guilds/10/events?event=command_enabled", "")
        .await;
    let events = body.as_array().unwrap();
    assert_eq!(events.len(), 1, "{body}");
    assert_eq!(events[0]["actor_id"], "42");
    assert_eq!(
        serde_json::from_str::<Value>(events[0]["data"].as_str().unwrap()).unwrap(),
        json!({"command": "ban", "scope": "guild", "previous_enabled": true, "enabled": false})
    );

    f.put_ok(path, r#"{"scope":"guild","enabled":true}"#).await;
    let detail = f.get_ok(path).await;
    expected["enabled"] = true.into();
    assert_eq!(detail["effective"], expected);
    assert_eq!(detail["guild_override"], expected);

    // Compact enabled-only legacy override stays readable.
    let compact = Fixture::enrolled(false, &[10]).await;
    let mut compact_expected = crate::defaults::effective_builtin_command("ban", None).unwrap();
    compact_expected.enabled = false;
    compact_expected.builtin_override = true;
    compact
        .app
        .db
        .with_conn(|conn| {
            conn.execute_bounded(
                "INSERT INTO commands(guild_id,name,data) VALUES (10,'ban',?1)",
                jmodguard::db::params![r#"{"enabled":false}"#],
                64 * 1024 * 1024,
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let detail = compact.get_ok(path).await;
    let compact_expected = serde_json::to_value(compact_expected).unwrap();
    assert_eq!(detail["effective"], compact_expected);
    assert_eq!(detail["guild_override"], compact_expected);

    // Enabled-only command updates require MANAGE_GUILD.
    let unprivileged = Fixture::enrolled(false, &[10]).await;
    unprivileged.set_guild_perms(&[10], 1 << 2);
    let denied = unprivileged.req_is("PUT", path, toggle, 400).await;
    assert_eq!(
        denied["error"],
        "you cannot manage this server (needs MANAGE_GUILD permission)"
    );
    assert!(
        db::get_command_row(&unprivileged.app.db, 10, "ban")
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn manage_server_saves_granted_roles_for_one_server_only() {
    let f = Fixture::enrolled(true, &[10]).await;
    let mut ban = crate::defaults::effective_builtin_command("ban", None).unwrap();
    ban.grant_roles = vec![9007199254740993];
    let mut greet = crate::defaults::custom_command_fixture("greet");
    greet.grant_roles = vec![555];
    for (method, path, data) in [
        ("PUT", "/api/guilds/10/commands/ban", &ban),
        ("POST", "/api/guilds/10/commands", &greet),
    ] {
        f.json_ok(method, path, &json!({"scope": "guild", "data": data}))
            .await;
    }
    assert_eq!(
        f.get_ok("/api/guilds/10/commands/ban").await["guild_override"]["grant_roles"],
        json!(["9007199254740993"])
    );
    assert_eq!(
        db::get_command_row(&f.app.db, 10, "greet")
            .await
            .unwrap()
            .map(|c| c.grant_roles),
        Some(vec![555])
    );
    let global = json!({"scope": "global", "data": greet});
    for path in [
        "/api/guilds/10/commands/greet",
        "/api/guilds/0/commands/greet",
    ] {
        let reply = f.json_is("PUT", path, &global, 400).await;
        assert_eq!(
            reply["error"],
            "granted roles can only be set for one server"
        );
    }
    assert!(
        db::get_command_row(&f.app.db, 0, "greet")
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn builtin_case_variant_overrides_restore_and_reset_through_http() {
    use jmodguard::db::SqlExecutor;
    let f = Fixture::enrolled(false, &[10]).await;
    let mut ban = crate::defaults::default_commands()
        .into_iter()
        .find(|c| c.name == "ban")
        .unwrap();
    ban.enabled = false;
    ban.permission = "owner".into();
    db::upsert_command(&f.app.db, 10, "Ban", &ban)
        .await
        .unwrap();
    assert_eq!(
        f.get_ok("/api/guilds/10/commands/ban").await["effective"]["enabled"],
        false
    );
    f.del_ok("/api/guilds/10/commands/ban", r#"{"scope":"guild"}"#)
        .await;
    assert!(db::list_commands(&f.app.db, 10).await.unwrap().is_empty());

    ban.builtin_override = true;
    let raw = serde_json::to_string(&ban).unwrap();
    let unmarked = serde_json::to_string(
        &crate::defaults::default_commands()
            .into_iter()
            .find(|c| c.name == "ban")
            .unwrap(),
    )
    .unwrap();
    f.app
        .db
        .with_conn(move |conn| {
            conn.execute_bounded(
                "INSERT INTO commands(guild_id,name,data) VALUES (10,'Ban',?1),(10,'ban',?2)",
                db::params![raw, unmarked],
                64 * 1024 * 1024,
            )?;
            Ok(())
        })
        .await
        .unwrap();
    assert!(
        db::get_command_row(&f.app.db, 10, "Ban")
            .await
            .unwrap()
            .unwrap()
            .builtin_override
    );
    for path in [
        "/api/guilds/10/commands/ban",
        "/api/guilds/10/config",
        "/api/guilds/10/commands",
    ] {
        let value = f.get_ok(path).await;
        let row = if path.ends_with("/ban") {
            &value
        } else {
            value["commands"]
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["name"] == "ban")
                .unwrap()
        };
        assert_eq!(row["effective"]["enabled"], false, "{path}");
        assert_eq!(row["effective"]["permission"], "owner", "{path}");
        assert_eq!(row["guild_override"]["builtin_override"], true, "{path}");
    }
    f.del_ok("/api/guilds/10/commands/ban", r#"{"scope":"guild"}"#)
        .await;
    assert!(db::list_commands(&f.app.db, 10).await.unwrap().is_empty());
    let detail = f.get_ok("/api/guilds/10/commands/ban").await;
    assert_eq!(detail["effective"]["enabled"], true);
    assert!(detail["guild_override"].is_null());
}

#[tokio::test]
async fn individual_configuration_reads_preserve_inheritance_and_log_channel_wire_shapes() {
    let f = Fixture::enrolled(false, &[10]).await;
    for (guild, label) in [(0, "global"), (10, "guild"), (20, "foreign")] {
        db::upsert_template(&f.app.db, guild, "fixture", label)
            .await
            .unwrap();
        let mut command = crate::defaults::custom_command_fixture("fixture");
        command.description = label.into();
        db::upsert_command(&f.app.db, guild, "fixture", &command)
            .await
            .unwrap();
        db::upsert_log_channel(&f.app.db, guild, "fixture", 9_007_199_254_740_993 + guild)
            .await
            .unwrap();
        db::add_badword(&f.app.db, guild, label, None)
            .await
            .unwrap();
    }
    assert_eq!(
        f.get_ok("/api/guilds/10/templates/fixture").await,
        json!({"effective":"guild","guild_override":"guild","global":"global"})
    );
    let command = f.get_ok("/api/guilds/10/commands/FIXTURE").await;
    assert_eq!(command["effective"]["description"], "guild");
    assert_eq!(command["global"]["description"], "global");
    db::delete_template(&f.app.db, 10, "fixture").await.unwrap();
    let inherited = f.get_ok("/api/guilds/10/templates/fixture").await;
    assert_eq!(inherited["effective"], "global");
    assert!(inherited["guild_override"].is_null());
    assert_eq!(
        f.get_ok("/api/guilds/10/logchannels").await,
        json!({"guild":[{"event":"fixture","channel_id":"9007199254741003"}],"global":[]})
    );
    assert_eq!(
        f.get_ok("/api/guilds/10/logchannels/fixture").await,
        json!({"effective":"9007199254741003","guild_override":"9007199254741003","global":null})
    );
    assert_eq!(
        f.get_ok("/api/guilds/10/logchannels/absent").await,
        json!({"effective":null,"guild_override":null,"global":null})
    );
    let words = f.get_ok("/api/guilds/10/badwords").await;
    let patterns: Vec<_> = words
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["pattern"].as_str().unwrap())
        .collect();
    assert!(
        patterns.contains(&"guild")
            && patterns.contains(&"global")
            && !patterns.contains(&"foreign")
    );
}

#[tokio::test]
async fn per_event_log_ignores_are_saved_in_the_authorized_guild_bundle() {
    let f = Fixture::enrolled(false, &[10]).await;
    let path = "/api/guilds/10/logfilters/message_edit";
    let saved = f
        .json_ok(
            "PUT",
            path,
            &json!({"users":[" 000123 ","9007199254740993"],"channels":["000456"]}),
        )
        .await;
    assert_eq!(
        saved["ignore"],
        json!({"users":["123","9007199254740993"],"channels":["456"]})
    );
    let bundle = f.post_ok("/api/guilds/10/config", "").await;
    let edit = bundle["log_channels"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["event"] == "message_edit")
        .unwrap();
    assert_eq!(edit["ignore"], saved["ignore"]);
    for invalid in [
        json!({"users":["OtherBot"],"channels":[]}),
        json!({"users":["0"],"channels":[]}),
        json!({"users":[],"channels":["staff"]}),
        json!({"users":[],"channels":["18446744073709551616"]}),
    ] {
        f.json_is("PUT", path, &invalid, 400).await;
    }
    f.put_ok(path, r#"{"users":[],"channels":[]}"#).await;
    let bundle = f.post_ok("/api/guilds/10/config", "").await;
    let edit = bundle["log_channels"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["event"] == "message_edit")
        .unwrap();
    assert_eq!(edit["ignore"], json!({"users":[],"channels":[]}));
}

#[tokio::test]
async fn cases_are_isolated_and_deletion_requires_administrator() {
    use crate::db::guild_data::{
        CaseAction, CaseData, CaseEvidence, CaseId, CaseOutcome, CaseSource,
    };
    let f = Fixture::activated(false, &[10, 20]).await;
    let left = f.enrollment(10).await;
    let tag = jmodguard::ban_reason::BanAttemptTag::new();
    f.app
        .tenant
        .record_selected_case(
            left,
            CaseData {
                redacted: Default::default(),
                ban_attempt_tag: Some(tag.clone()),
                source: CaseSource::Application {
                    operation_id: CaseId::new(),
                },
                action: CaseAction::Ban,
                outcome: CaseOutcome::Succeeded,
                subject_id: 1,
                actor_id: None,
                occurred_at_ms: 1,
                reason: Some("secret".into()),
                evidence: CaseEvidence::Unavailable,
            },
        )
        .await
        .unwrap();
    let body = f.get_ok("/api/guilds/10/cases").await;
    let ids = body["cases"].as_array().unwrap();
    assert_eq!(ids.len(), 1);
    assert_eq!(body["can_delete"], false);
    let other = f.get_ok("/api/guilds/20/cases").await;
    assert!(other["cases"].as_array().unwrap().is_empty());
    let id = ids[0].as_str().unwrap();
    assert_eq!(
        body["summaries"][id],
        json!({
            "action": "ban", "outcome": "succeeded", "subject_id": "1", "actor_id": null,
            "source_kind": "application", "occurred_at_ms": 1
        })
    );
    assert!(!body.to_string().contains(tag.as_str()) && !body.to_string().contains("secret"));
    assert_eq!(other["summaries"], json!({}));
    assert_eq!(
        f.post_ok("/api/guilds/10/cases", "").await["summaries"],
        body["summaries"]
    );
    let detail = f.get_ok(&format!("/api/guilds/10/cases/{id}")).await;
    assert_eq!(detail["case"]["reason"], "secret");
    assert!(detail["case"].get("ban_attempt_tag").is_none());
    assert!(!detail.to_string().contains(tag.as_str()));

    let note_url = format!("/api/guilds/10/cases/{id}/history");
    let note = json!({"entry_id":"a".repeat(32),"text":"one intent"}).to_string();
    f.post_ok(&note_url, &note).await;
    f.post_ok(&note_url, &note).await;
    assert_eq!(
        f.get_ok(&note_url).await["history"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    f.json_is(
        "POST",
        &note_url,
        &json!({"entry_id":"a".repeat(32),"text":"changed"}),
        400,
    )
    .await;

    let leaked = f.get_is(&format!("/api/guilds/20/cases/{id}"), 400).await;
    assert!(!leaked.to_string().contains("secret"));
    f.req_is("DELETE", &format!("/api/guilds/10/cases/{id}"), "", 400)
        .await;
}

async fn kick_case_fixture() -> (Fixture, db::GuildEnrollment, String) {
    use crate::db::guild_data::{
        CaseAction, CaseData, CaseEvidence, CaseId, CaseOutcome, CaseSource,
    };
    let f = Fixture::new(false).await;
    let enrollment = f.enroll_and_activate(10).await;
    f.app
        .tenant
        .record_selected_case(
            enrollment.clone(),
            CaseData {
                redacted: Default::default(),
                ban_attempt_tag: None,
                source: CaseSource::Application {
                    operation_id: CaseId::new(),
                },
                action: CaseAction::Kick,
                outcome: CaseOutcome::Succeeded,
                subject_id: 2,
                actor_id: None,
                occurred_at_ms: 1,
                reason: Some("private-reason".into()),
                evidence: CaseEvidence::Unavailable,
            },
        )
        .await
        .unwrap();
    let id = f.get_ok("/api/guilds/10/cases").await["cases"][0]
        .as_str()
        .unwrap()
        .to_owned();
    (f, enrollment, id)
}

#[tokio::test]
async fn administrator_can_delete_cases_and_offline_stores_fail_closed() {
    let (f, _, id) = kick_case_fixture().await;
    expire_auth_cache(&f.app, GUILD_AUTH_CACHE_TTL).await;
    f.discord.guilds.lock()[0].owner = true;
    f.app.guild_cache.clear();
    let deleted = f.del_ok(&format!("/api/guilds/10/cases/{id}"), "").await;
    assert_eq!(
        (
            deleted["removed"].as_bool(),
            deleted["cleanup_pending"].as_bool(),
            deleted["discord_action_reversed"].as_bool()
        ),
        (Some(true), Some(false), Some(false))
    );
    let missing = f.get_is(&format!("/api/guilds/10/cases/{id}"), 400).await;
    assert!(!missing.to_string().contains("private-reason"));

    let ghost = Fixture::enrolled(false, &[10]).await;
    ghost.place_unreadable_store(10).await;
    let offline = ghost
        .req_err(
            "GET",
            "/api/guilds/10/cases",
            "",
            503,
            "guild_store_offline",
        )
        .await;
    assert!(!offline.to_string().contains("private-reason"));

    let stats = ghost.get_ok("/api/guilds/10/stats").await;
    assert_eq!(
        (&stats["events"], &stats["warns"], &stats["bans"]),
        (&json!(0), &json!(0), &json!(0))
    );
    assert!(
        stats.get("cases").is_none(),
        "offline tenant stats omit case count: {stats}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn case_delete_reports_cleanup_pending_when_object_cleanup_fails() {
    use crate::db::SqlExecutor;
    use crate::db::guild_data::{CaseId, EvidenceCapture, EvidenceOrigin, EvidenceRequest};
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

    let (f, enrollment, id) = kick_case_fixture().await;
    let case = CaseId::try_from(id.clone()).unwrap();
    let (store, scope) = f.app.tenant.live(enrollment.clone()).await.unwrap();
    let storage = CaseId::try_from(db::evidence_storage_id(&f.app.db, "").await.unwrap()).unwrap();
    let evidence_id = CaseId::new();
    store
        .reserve_case_evidence(
            scope.clone(),
            case.clone(),
            evidence_id.clone(),
            EvidenceRequest {
                storage_id: storage,
                bytes: 3,
                origin: EvidenceOrigin {
                    channel_id: 11,
                    message_id: 12,
                    attachment_id: 13,
                },
            },
            crate::tenant::evidence_limits(),
        )
        .await
        .unwrap();
    store
        .settle_evidence_capture(
            scope,
            case.clone(),
            evidence_id.clone(),
            EvidenceCapture::Stored {
                bytes: 3,
                sha256: "a".repeat(64),
            },
        )
        .await
        .unwrap();

    let mut root = f.path.as_os_str().to_owned();
    root.push(".evidence");
    let object = std::path::PathBuf::from(root)
        .join("evidence")
        .join("10")
        .join(&enrollment.id)
        .join(case.as_str())
        .join(format!("{}.data", evidence_id.as_str()));
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(object.parent().unwrap())
        .unwrap();
    std::fs::write(&object, b"bad").unwrap();
    std::fs::set_permissions(&object, std::fs::Permissions::from_mode(0o644)).unwrap();

    expire_auth_cache(&f.app, GUILD_AUTH_CACHE_TTL).await;
    f.discord.guilds.lock()[0].owner = true;
    f.app.guild_cache.clear();
    let deleted = f.del_ok(&format!("/api/guilds/10/cases/{id}"), "").await;
    assert_eq!(
        (
            deleted["removed"].as_bool(),
            deleted["cleanup_pending"].as_bool(),
            deleted["discord_action_reversed"].as_bool()
        ),
        (Some(true), Some(true), Some(false))
    );
    assert!(
        f.get_ok("/api/guilds/10/cases").await["cases"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let intents: i64 = f
        .app
        .db
        .with_conn(|c| {
            c.query_row(
                "SELECT COUNT(*) FROM backup_cleanup_intents WHERE kind='case'",
                (),
                |r| Ok(r.get(0)?),
            )
        })
        .await
        .unwrap();
    assert_eq!(intents, 0);
}

#[tokio::test]
async fn case_delete_and_retry_ignore_retired_backup_queue() {
    use crate::db::SqlExecutor;
    use crate::db::guild_data::*;
    let f = Fixture::activated(false, &[10]).await;
    let e = f.enrollment(10).await;
    f.app
        .tenant
        .record_selected_case(
            e,
            CaseData {
                redacted: Default::default(),
                ban_attempt_tag: None,
                source: CaseSource::Application {
                    operation_id: CaseId::new(),
                },
                action: CaseAction::Warning,
                outcome: CaseOutcome::Succeeded,
                subject_id: 1,
                actor_id: None,
                occurred_at_ms: 1,
                reason: None,
                evidence: CaseEvidence::Unavailable,
            },
        )
        .await
        .unwrap();
    let listed = f.get_ok("/api/guilds/10/cases").await;
    let id = listed["cases"][0].as_str().unwrap();
    let url = format!("/api/guilds/10/cases/{id}");
    assert_ne!(
        f.request("GET", "/api/guilds/10/cases?removed=true", "")
            .await
            .0,
        StatusCode::OK
    );
    expire_auth_cache(&f.app, GUILD_AUTH_CACHE_TTL).await;
    f.discord.guilds.lock()[0].owner = true;
    f.app.guild_cache.clear();
    f.exec_batch("CREATE TRIGGER review_fail BEFORE INSERT ON backup_cleanup_intents BEGIN SELECT RAISE(ABORT,'injected'); END").await;
    let count_intents = || async {
        f.app
            .db
            .with_conn(|c| {
                c.query_row::<i64, _, _>("SELECT count(*) FROM backup_cleanup_intents", (), |r| {
                    Ok(r.get(0)?)
                })
            })
            .await
            .unwrap()
    };
    let first = f.del_ok(&url, "").await;
    let second = f.del_ok(&url, "").await;
    assert_eq!(
        (
            first["removed"].as_bool(),
            first["cleanup_pending"].as_bool()
        ),
        (Some(true), Some(false))
    );
    assert_eq!(
        (
            second["removed"].as_bool(),
            second["cleanup_pending"].as_bool()
        ),
        (Some(false), Some(false))
    );
    assert_eq!(count_intents().await, 0);
    let removed = f.get_ok("/api/guilds/10/cases?removed=true").await;
    assert_eq!(removed["cases"][0], id);
    assert_eq!(removed["summaries"], json!({}));
    assert!(
        f.get_ok("/api/guilds/10/cases").await["cases"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    f.request("DELETE", &url, "").await;
    assert_eq!(count_intents().await, 0);
    f.request(
        "DELETE",
        &format!("/api/guilds/10/cases/{}", "f".repeat(32)),
        "",
    )
    .await;
    assert_eq!(count_intents().await, 0);
}

#[tokio::test]
async fn owner_preview_cannot_write_and_does_not_inherit_owner_authority() {
    let f = Fixture::enrolled(true, &[10]).await;
    let launched = f
        .post_ok(
            "/api/preview",
            r#"{"guild_id":"10","profile":"administrator"}"#,
        )
        .await;
    let token = launched["token"].as_str().expect("preview token");
    let me = f.preview_ok("GET", "/api/me", "", token).await;
    assert_eq!(me["is_bot_owner"], false);
    assert_eq!(me["preview"]["guild_id"], "10");
    let badword = db::add_badword(&f.app.db, 10, "preview", None)
        .await
        .unwrap();
    for (method, path, body) in [
        (
            "PUT",
            "/api/guilds/10/settings".to_owned(),
            r#"{"prefix":"preview"}"#,
        ),
        ("DELETE", format!("/api/guilds/10/badwords/{badword}"), ""),
        (
            "POST",
            "/api/guilds/10/cases/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/history".into(),
            r#"{"entry_id":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","text":"no"}"#,
        ),
        ("POST", "/api/database-usage".into(), ""),
        ("POST", "/api/database-usage/core".into(), ""),
    ] {
        f.preview_err(method, &path, body, token, 403, "preview_read_only")
            .await;
    }
    assert!(
        db::get_badword_primary(&f.app.db, badword)
            .await
            .unwrap()
            .is_some()
    );
    f.preview_ok("POST", "/api/me", "", token).await;
    for path in ["/api/guilds/10/cases", "/api/guilds/10/analytics"] {
        let (status, read) = f.request_preview("POST", path, "", token).await;
        assert_ne!(status, StatusCode::FORBIDDEN, "{path}: {read}");
        assert_ne!(read["code"].as_str(), Some("preview_read_only"), "{path}");
    }
    assert_eq!(
        f.request_preview("PUT", "/api/guilds/0/settings", r#"{"prefix":"!"}"#, token)
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    f.put_ok("/api/guilds/10/settings", r#"{"prefix":"owner"}"#)
        .await;
    f.preview_ok("GET", "/api/guilds/10/config", "", token)
        .await;
}

#[tokio::test]
async fn preview_profiles_apply_distinct_permission_views() {
    for (profile, access) in [
        ("administrator", Some("manage")),
        ("settings", Some("settings")),
        ("moderator", Some("dashboard")),
        ("member", None),
    ] {
        let f = Fixture::activated(true, &[10]).await;
        let launched = f
            .post_ok(
                "/api/preview",
                &format!(r#"{{"guild_id":"10","profile":"{profile}"}}"#),
            )
            .await;
        let token = launched["token"].as_str().expect("preview token");

        let me = f.preview_ok("GET", "/api/me", "", token).await;
        assert_eq!(me["preview"]["profile"], profile);
        assert_eq!(me["is_bot_owner"], false, "{profile}: {me}");
        if let Some(access) = access {
            assert_eq!(me["guilds"][0]["access"], access, "{profile}: {me}");
            assert_eq!(
                me["guilds"][0]["manage"],
                access == "manage",
                "{profile}: {me}"
            );
        } else {
            assert_eq!(me["guilds"], json!([]), "{profile}: {me}");
        }

        let (status, cases) = f
            .request_preview("GET", "/api/guilds/10/cases", "", token)
            .await;
        if access.is_some() {
            assert_eq!(status, StatusCode::OK, "{profile}: {cases}");
            assert_eq!(
                cases["can_delete"],
                profile == "administrator",
                "{profile}: {cases}"
            );
        } else {
            assert_eq!(status, StatusCode::BAD_REQUEST, "{profile}: {cases}");
            assert_eq!(cases["code"], "guild_access_denied", "{cases}");
        }
        for (route, expected) in [
            ("config", access.is_some()),
            ("stats", access.is_some()),
            ("analytics", access.is_some()),
            ("bans", access.is_some()),
            ("members", access.is_some()),
            ("actions", access.is_some()),
            ("events", access.is_some()),
            (
                "server-names",
                matches!(access, Some("manage" | "settings")),
            ),
            ("access-roles", access == Some("manage")),
            (
                "access-roles?include_case_delete_roles=true",
                access == Some("manage"),
            ),
        ] {
            let path = format!("/api/guilds/10/{route}");
            let (status, body) = f.request_preview("POST", &path, "", token).await;
            assert_eq!(
                status.is_success(),
                expected,
                "{profile} {path}: {status} {body}"
            );
            if !expected {
                if route == "actions" {
                    assert_eq!(body["error"], "actions not available", "{profile}: {body}");
                } else {
                    assert_eq!(
                        body["code"], "guild_access_denied",
                        "{profile} {path}: {body}"
                    );
                }
            }
        }
        assert_eq!(
            f.request_preview("POST", "/api/updates", "", token).await.0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(f.member_calls(), 0);
    }
}

#[tokio::test]
async fn preview_launch_requires_owner_and_expired_preview_is_removed() {
    let f = Fixture::new(true).await;
    let cached_at = f.app.user_cache.get(&42).unwrap().0;
    let token = "expired-preview".to_string();
    f.app.preview.insert(
        token.clone(),
        preview::PreviewGrant {
            token: token.clone(),
            actor_id: 42,
            guild_id: 10,
            profile: preview::PreviewProfile::Member,
            expires: cached_at,
        },
    );
    f.preview_err("GET", "/api/me", "", &token, 410, "preview_expired")
        .await;
    assert!(!f.app.preview.contains_key(&token));

    let non_owner = Fixture::new(false).await;
    let body = non_owner
        .req_is(
            "POST",
            "/api/preview",
            r#"{"guild_id":"10","profile":"administrator"}"#,
            400,
        )
        .await;
    assert!(body["error"].as_str().unwrap_or("").contains("bot owner"));
}

// Age the production snapshot without sleeping or altering its success payload.
async fn expire_auth_cache(app: &ApiState, age: std::time::Duration) {
    let entries: Vec<_> = app
        .auth_sessions
        .iter()
        .map(|e| Arc::clone(e.value()))
        .collect();
    for entry in entries {
        if let Some(snapshot) = &mut entry.lock().await.guilds {
            snapshot.age_from = std::time::Instant::now().checked_sub(age).unwrap();
        }
    }
}

#[tokio::test]
async fn session_guild_requests_reuse_coalesce_and_refetch_after_expiry() {
    let f = Fixture::enrolled(false, &[10]).await;
    let (a, b, c) = tokio::join!(
        f.get_ok("/api/guilds/10/config"),
        f.get_ok("/api/guilds/10/config"),
        f.get_ok("/api/guilds/10/config"),
    );
    let _ = (a, b, c);
    assert_eq!(f.calls(), 1);
    f.get_ok("/api/guilds/10/config").await;
    assert_eq!(f.calls(), 1);
    expire_auth_cache(&f.app, GUILD_AUTH_CACHE_TTL).await;
    f.get_ok("/api/guilds/10/config").await;
    assert_eq!(f.calls(), 2);
}

#[tokio::test]
async fn warm_authorization_shares_guilds_without_leaking_preview_permissions() {
    let f = Fixture::enrolled(true, &[10]).await;
    *f.discord.guilds.lock() = (1..=200)
        .map(|id| oauth::DiscordGuild {
            name: format!("synthetic guild {id}"),
            icon: Some(format!("icon-{id}")),
            permissions: Some(oauth::PermissionsField::String("32".into())),
            ..managed_guild(id)
        })
        .collect();
    let session = Session::new(Some(f.session_id()), Arc::new(f.store.clone()), None);
    let authorize = || async {
        require_auth_for_guilds(&f.app, &session, &[10])
            .await
            .unwrap_or_else(|error| panic!("{:#}", error.0))
    };
    let first = authorize().await;
    assert_eq!(first.guilds.len(), 200);
    let observed_at = f.app.guild_cache.get(&42).unwrap().0;
    let warm = authorize().await;
    assert!(warm.can_manage(10));
    assert!(std::ptr::eq(first.guilds.as_ptr(), warm.guilds.as_ptr()));

    let grant = f
        .post_ok("/api/preview", r#"{"guild_id":"10","profile":"settings"}"#)
        .await;
    let preview = f
        .preview_ok("POST", "/api/me", "", grant["token"].as_str().unwrap())
        .await;
    let shown = preview["guilds"].as_array().unwrap();
    assert_eq!(shown.len(), 1);
    assert_eq!(
        (&shown[0]["id"], &shown[0]["manage"], &shown[0]["access"]),
        (&json!("10"), &json!(false), &json!("settings"))
    );

    let normal = authorize().await;
    assert!(normal.can_manage(10) && normal.can_manage(20));
    assert!(std::ptr::eq(first.guilds.as_ptr(), normal.guilds.as_ptr()));
    let display = f.app.guild_cache.get(&42).unwrap();
    assert_eq!(display.0, observed_at);
    assert!(std::ptr::eq(first.guilds.as_ptr(), display.1.as_ptr()));
    assert_eq!(f.calls(), 2, "only initial pages");
}

/// Waits until no session has a background guild refresh running.
async fn background_refreshes_finished(app: &ApiState) {
    let finished = async {
        loop {
            let sessions: Vec<_> = app
                .auth_sessions
                .iter()
                .map(|e| Arc::clone(e.value()))
                .collect();
            let mut running = false;
            for session in sessions {
                running |= session.lock().await.refreshing;
            }
            if !running {
                return;
            }
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(10), finished)
        .await
        .expect("background guild refresh finished");
}

/// Snapshot age that is past every user's background refresh point but
/// still inside the authorization TTL.
fn revalidating_age() -> std::time::Duration {
    let age = GUILD_REFRESH_AFTER + std::time::Duration::from_millis(GUILD_REFRESH_JITTER_MS);
    assert!(age < GUILD_AUTH_CACHE_TTL);
    age
}

#[tokio::test]
async fn warm_authorization_leaves_the_profile_due_for_background_refresh() {
    let f = Fixture::enrolled(false, &[10]).await;
    f.get_ok("/api/guilds/10/config").await;
    let due_at = f.app.user_cache.get(&42).unwrap().0 - revalidating_age();
    f.app.user_cache.set_observed_at_for_test(&42, due_at);
    for _ in 0..3 {
        f.get_ok("/api/guilds/10/config").await;
    }
    assert_eq!((f.calls(), f.me_calls()), (1, 0));

    expire_auth_cache(&f.app, revalidating_age()).await;
    f.get_ok("/api/guilds/10/config").await;
    background_refreshes_finished(&f.app).await;
    assert_eq!((f.calls(), f.me_calls()), (2, 1));
    let profile = f.app.user_cache.get(&42).unwrap();
    assert!(profile.0 > due_at && profile.1.username == "live-profile");
}

#[tokio::test]
async fn guild_reads_reuse_the_snapshot_for_minutes_and_refresh_it_in_the_background() {
    let f = Fixture::enrolled(false, &[10]).await;
    for path in [
        "/api/guilds/10/config",
        "/api/guilds/10/stats",
        "/api/guilds/10/config",
        "/api/guilds/10/stats",
    ] {
        f.post_ok(path, "").await;
    }
    assert_eq!(
        f.calls(),
        1,
        "page loads within the interval reuse one guild list"
    );
    let me_calls = f.me_calls();

    expire_auth_cache(&f.app, revalidating_age()).await;
    f.discord.guilds.lock().clear();
    let refresh = Arc::new(GuildResponseGate::default());
    f.discord
        .guild_responses
        .lock()
        .insert("Bearer fixture-token", Arc::clone(&refresh));
    let _ = tokio::join!(
        f.get_ok("/api/guilds/10/config"),
        f.post_ok("/api/guilds/10/stats", ""),
        f.get_ok("/api/guilds/10/config"),
        async {
            tokio::time::timeout(
                std::time::Duration::from_secs(10),
                refresh.captured.notified(),
            )
            .await
            .expect("background refresh requested the replacement guild list");
        },
    );
    assert_eq!(f.calls(), 2);
    refresh.release.notify_one();
    background_refreshes_finished(&f.app).await;
    assert_eq!((f.calls(), f.me_calls()), (2, me_calls));

    assert!(
        !f.request("GET", "/api/guilds/10/config", "")
            .await
            .0
            .is_success()
    );
    assert_eq!(f.calls(), 2);
}

#[tokio::test]
async fn failed_background_refresh_paces_sequential_warm_reads() {
    use std::time::Duration;

    let f = Fixture::enrolled(false, &[10]).await;
    f.get_ok("/api/guilds/10/config").await;
    expire_auth_cache(&f.app, revalidating_age()).await;
    let received = f.app.oauth.freeze_test_time();
    set_flag(&f.discord.failed, true);

    for (elapsed, expected_calls) in [(0, 2), (9, 2), (10, 3), (19, 3)] {
        f.app.oauth.set_test_time(
            received + Duration::from_secs(elapsed),
            oauth::TEST_RECEIVED_MS + i64::try_from(elapsed).unwrap() * 1_000,
        );
        for _ in 0..3 {
            f.get_ok("/api/guilds/10/config").await;
            background_refreshes_finished(&f.app).await;
            assert_eq!(
                f.calls(),
                expected_calls,
                "guild-list attempts after {elapsed}s"
            );
        }
    }

    expire_auth_cache(&f.app, GUILD_AUTH_CACHE_TTL).await;
    assert!(
        !f.request("GET", "/api/guilds/10/config", "")
            .await
            .0
            .is_success()
    );
    assert_eq!((f.calls(), f.token_calls()), (4, 0));
    set_flag(&f.discord.failed, false);
    f.get_ok("/api/guilds/10/config").await;
    assert_eq!(f.calls(), 5);
}

#[tokio::test]
async fn rate_limited_background_refresh_serves_the_snapshot_until_the_cooldown_ends() {
    use std::time::Duration;

    let probe = Arc::new(db::StartupProbe::default());
    let _scope = db::enter_startup_probe(Some(Arc::clone(&probe)));
    let f = Fixture::enrolled(false, &[10]).await;
    f.get_ok("/api/guilds/10/config").await;
    let access_paths: Vec<_> = probe
        .primary_labels()
        .into_iter()
        .filter(|label| label.starts_with("db/access_marks:"))
        .collect();
    let [epoch_path] = access_paths.as_slice() else {
        panic!("expected one access epoch path: {access_paths:?}");
    };
    let one_epoch_read = probe.primary_statements(epoch_path);
    assert!(one_epoch_read > 0);

    expire_auth_cache(&f.app, revalidating_age()).await;
    let received = f.app.oauth.freeze_test_time();
    *f.discord.retry_after.lock() = "120".into();
    set_flag(&f.discord.rate_limited, true);
    f.get_ok("/api/guilds/10/config").await;
    background_refreshes_finished(&f.app).await;
    assert_eq!(
        (f.calls(), probe.primary_statements(epoch_path)),
        (2, 2 * one_epoch_read)
    );

    for _ in 0..3 {
        f.get_ok("/api/guilds/10/config").await;
        background_refreshes_finished(&f.app).await;
        assert_eq!(
            (f.calls(), probe.primary_statements(epoch_path)),
            (2, 2 * one_epoch_read)
        );
    }

    set_flag(&f.discord.rate_limited, false);
    f.app.oauth.set_test_time(
        received + Duration::from_secs(120),
        oauth::TEST_RECEIVED_MS + 120_000,
    );
    f.get_ok("/api/guilds/10/config").await;
    background_refreshes_finished(&f.app).await;
    assert_eq!(
        (f.calls(), probe.primary_statements(epoch_path)),
        (3, 3 * one_epoch_read)
    );
}

#[tokio::test]
async fn gateway_access_marks_invalidate_only_matching_snapshots() {
    let f = Fixture::enrolled(false, &[10, 20]).await;
    f.get_ok("/api/guilds/10/config").await;
    assert_eq!(f.calls(), 1);

    // Another member's change, or this user's change in another guild.
    db::record_access_marks(&f.app.db, vec![], vec![(10, 99), (20, 42)])
        .await
        .unwrap();
    f.get_ok("/api/guilds/10/config").await;
    assert_eq!(f.calls(), 1);

    // This user's roles changed in guild 10: Discord is asked at once.
    f.discord.guilds.lock().clear();
    db::record_access_marks(&f.app.db, vec![], vec![(10, 42)])
        .await
        .unwrap();
    assert!(
        !f.request("PUT", "/api/guilds/10/settings", r#"{"prefix":"nope"}"#)
            .await
            .0
            .is_success()
    );
    assert_ne!(f.prefix(10).await, "nope");
    assert_eq!(f.calls(), 2);

    // A guild-wide change (roles or owner) does the same for every member.
    *f.discord.guilds.lock() = vec![managed_guild(10), managed_guild(20)];
    db::record_access_marks(&f.app.db, vec![10], vec![])
        .await
        .unwrap();
    f.get_ok("/api/guilds/10/config").await;
    f.get_ok("/api/guilds/10/config").await;
    assert_eq!(
        f.calls(),
        3,
        "a mark invalidates once; the refreshed snapshot postdates it"
    );
}

#[tokio::test]
async fn bounded_auth_snapshot_handles_discord_and_local_rate_limits() {
    for budget in [false, true] {
        let f = Fixture::enrolled(false, &[10]).await;
        set_flag(&f.discord.spent_budget, budget);
        f.get_ok("/api/guilds/10/config").await;
        expire_auth_cache(&f.app, GUILD_AUTH_CACHE_TTL).await;
        set_flag(&f.discord.rate_limited, true);
        f.get_ok("/api/guilds/10/config").await;
        assert_eq!(f.calls(), if budget { 1 } else { 2 });
        expire_auth_cache(&f.app, GUILD_AUTH_MAX_STALE).await;
        f.req_err(
            "GET",
            "/api/guilds/10/config",
            "",
            429,
            "discord_rate_limited",
        )
        .await;
        for entry in f
            .app
            .auth_sessions
            .iter()
            .map(|e| Arc::clone(e.value()))
            .collect::<Vec<_>>()
        {
            entry.lock().await.guilds = None;
        }
        f.get_is("/api/guilds/10/config", 429).await;
    }
}

#[tokio::test]
async fn concurrent_rejected_tokens_refresh_once_or_die_without_more_discord_calls() {
    for failure in ["refresh", "guild", "profile", "none"] {
        let f = Fixture::enrolled(false, &[10]).await;
        set_flag(&f.discord.unauthorized_until_refresh, true);
        f.discord
            .refresh_failed
            .store(failure == "refresh", Ordering::SeqCst);
        f.discord
            .still_unauthorized
            .store(failure == "guild", Ordering::SeqCst);
        f.discord
            .me_unauthorized
            .store(failure == "profile", Ordering::SeqCst);
        if failure == "profile" {
            set_flag(&f.discord.unauthorized_until_refresh, false);
            f.app.user_cache.clear();
        }
        let (a, b, c) = tokio::join!(
            f.request("GET", "/api/guilds/10/config", ""),
            f.request("GET", "/api/guilds/10/config", ""),
            f.request("GET", "/api/guilds/10/config", "")
        );
        for (status, body) in [a, b, c] {
            if failure == "none" {
                assert_eq!(status, StatusCode::OK, "{body}");
            } else {
                assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
                if body["error"] != "not authenticated" {
                    assert_eq!(body["code"], "auth_lost");
                }
            }
        }
        assert_eq!(f.token_calls(), 1, "{failure}");
        let (calls, me_calls) = (f.calls(), f.me_calls());
        let (status, body) = f.request("GET", "/api/guilds/10/config", "").await;
        if failure != "none" {
            assert!(!status.is_success(), "{body}");
        }
        assert_eq!(
            (f.calls(), f.me_calls(), f.token_calls()),
            (calls, me_calls, 1)
        );
    }
}

#[tokio::test]
async fn copy_uses_one_permission_snapshot() {
    let copy_body = r#"{"from_guild_id":10,"sections":["settings"]}"#;
    for revoked in [10, 20] {
        let probe = Arc::new(db::StartupProbe::default());
        let _probe = db::enter_startup_probe(Some(Arc::clone(&probe)));
        let f = Fixture::enrolled(false, &[10, 20]).await;
        f.post_ok("/api/guilds/20/copy", copy_body).await;
        assert_eq!(f.calls(), 1);

        db::record_access_marks(&f.app.db, vec![], vec![(10, 99), (20, 99)])
            .await
            .unwrap();
        let before = probe_statements(&probe, "db/access_marks:");
        f.post_ok("/api/guilds/20/copy", copy_body).await;
        assert_eq!(f.calls(), 1);
        assert_eq!(
            probe_statements(&probe, "db/access_marks:") - before,
            3,
            "one access-mark snapshot (begin, select, end)"
        );

        *f.discord.guilds.lock() = [10, 20]
            .into_iter()
            .filter(|g| *g != revoked)
            .map(managed_guild)
            .collect();
        if revoked == 10 {
            db::record_access_marks(&f.app.db, vec![], vec![(10, 42)])
                .await
                .unwrap();
        } else {
            db::record_access_marks(&f.app.db, vec![20], vec![])
                .await
                .unwrap();
        }
        f.post_is("/api/guilds/20/copy", copy_body, 400).await;
        assert_eq!(f.calls(), 2);
    }
}

#[tokio::test]
async fn display_cache_keeps_independent_profile_and_guild_updates_during_cooldowns() {
    // Live profile is saved while guilds are cooling down.
    let f = Fixture::new(false).await;
    set_flag(&f.discord.rate_limited, true);
    let _ = f.app.oauth.my_guilds(42, "fixture-token").await;
    f.app.user_cache.clear();
    for _ in 0..3 {
        f.me_ok().await;
    }
    assert_eq!(f.me_calls(), 1);

    // New guilds are published during profile cooldown.
    let f = Fixture::enrolled(false, &[10, 20]).await;
    tests::seed_auth_caches(&f.app, 42, vec![managed_guild(10)]);
    age_user_cache(&f.app, 42);
    *f.discord.retry_after.lock() = "120".into();
    set_flag(&f.discord.me_rate_limited, true);

    f.get_ok("/api/guilds/10/config").await;
    assert_eq!((f.calls(), f.me_calls()), (1, 1));

    let me = f.me_ok().await;
    assert_eq!(me["guilds"][1]["id"], "20", "new guild observation lost");
    assert_eq!(me["role_discovery_incomplete"], false);
    assert_eq!((f.calls(), f.me_calls()), (1, 1));
}

#[tokio::test]
async fn authorization_snapshots_are_not_shared_between_sessions_or_tokens() {
    let f = Fixture::new(false).await;
    let first = tests::session_for_user(42).await;
    first.insert(SESSION_TOKEN, "fixture-token").await.unwrap();
    let second = tests::session_for_user(42).await;
    second
        .insert(SESSION_TOKEN, "refreshed-token")
        .await
        .unwrap();
    require_auth_fresh(&f.app, &first)
        .await
        .unwrap_or_else(|e| panic!("{:#}", e.0));
    f.discord.guilds.lock().clear();
    assert!(
        require_auth_fresh(&f.app, &second)
            .await
            .unwrap_or_else(|e| panic!("{:#}", e.0))
            .guilds
            .is_empty()
    );
    assert!(
        !require_auth_fresh(&f.app, &first)
            .await
            .unwrap_or_else(|e| panic!("{:#}", e.0))
            .guilds
            .is_empty()
    );
    assert!(f.app.guild_cache.get(&42).unwrap().1.is_empty());
    assert_eq!(f.calls(), 2);
}

#[tokio::test]
async fn background_guild_observation_supersedes_overlapping_foreground_response() {
    let f = Fixture::enrolled(false, &[10, 20]).await;
    f.get_ok("/api/guilds/10/config").await;
    expire_auth_cache(&f.app, revalidating_age()).await;

    let foreground = Arc::new(GuildResponseGate::default());
    f.discord
        .guild_responses
        .lock()
        .insert("Bearer refreshed-token", Arc::clone(&foreground));
    let old_request = {
        let app = Arc::clone(&f.app);
        tokio::spawn(async move {
            let session = tests::session_for_user(42).await;
            session
                .insert(SESSION_TOKEN, "refreshed-token")
                .await
                .unwrap();
            require_auth_fresh(&app, &session)
                .await
                .unwrap_or_else(|e| panic!("{:#}", e.0))
        })
    };
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        foreground.captured.notified(),
    )
    .await
    .expect("foreground captures the old list");

    *f.discord.guilds.lock() = vec![managed_guild(20)];
    let background = Arc::new(GuildResponseGate::default());
    f.discord
        .guild_responses
        .lock()
        .insert("Bearer fixture-token", Arc::clone(&background));
    f.get_ok("/api/guilds/10/config").await;
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        background.captured.notified(),
    )
    .await
    .expect("background captures the new list");

    foreground.release.notify_one();
    assert!(old_request.await.unwrap().can_manage(10));
    let foreground_observed_at = f.app.guild_cache.get(&42).unwrap().0;
    background.release.notify_one();
    background_refreshes_finished(&f.app).await;

    let observed_at = f.app.guild_cache.get(&42).unwrap().0;
    let session = refresh_state(&f).await;
    let snapshot = session.lock().await.guilds.clone().unwrap();
    assert!(snapshot.age_from <= foreground_observed_at);
    assert!(observed_at > foreground_observed_at && observed_at == snapshot.observed_at);

    let me = f.me_ok().await;
    let guilds = me["guilds"].as_array().unwrap();
    assert_eq!(guilds.len(), 1, "{me}");
    assert_eq!(guilds[0]["id"], "20");
    assert_eq!(f.calls(), 3);
}

#[tokio::test]
async fn delayed_guild_follower_keeps_the_original_observation() {
    let f = Fixture::enrolled(false, &[10, 20]).await;
    let gate = Arc::new(GuildResponseGate::default());
    f.discord
        .guild_responses
        .lock()
        .insert("Bearer fixture-token", Arc::clone(&gate));
    let mut leader = std::pin::pin!(f.app.oauth.my_guilds_at(42, "fixture-token", 0));
    tokio::select! {
        result = &mut leader => panic!("leader must remain in flight: {result:?}"),
        captured = tokio::time::timeout(std::time::Duration::from_secs(10), gate.captured.notified()) => {
            captured.expect("leader captures the old guild list");
        }
    }

    let mut follower = std::pin::pin!(f.app.oauth.my_guilds_at(42, "fixture-token", 0));
    tokio::select! {
        biased;
        result = &mut follower => panic!("follower must wait for the leader: {result:?}"),
        () = std::future::ready(()) => {}
    }
    gate.release.notify_one();
    let (leader_observed_at, leader_guilds) = leader.await.unwrap();
    *f.discord.guilds.lock() = vec![managed_guild(20)];
    let session = tests::session_for_user(42).await;
    session
        .insert(SESSION_TOKEN, "refreshed-token")
        .await
        .unwrap();
    let newer = require_auth_fresh(&f.app, &session)
        .await
        .unwrap_or_else(|e| panic!("{:#}", e.0));
    assert!(!newer.can_manage(10));

    let (observed_at, guilds) = follower.await.unwrap();
    let shares_payload = Arc::ptr_eq(&leader_guilds, &guilds);
    f.app
        .guild_cache
        .insert(42, (observed_at, Arc::clone(&guilds)));
    let me = f.me_ok().await;
    let shown = me["guilds"].as_array().unwrap();
    assert_eq!(shown.len(), 1, "{me}");
    assert_eq!(shown[0]["id"], "20");

    f.app.guild_cache.remove(&42);
    f.app.guild_cache.insert(42, (observed_at, guilds));
    assert!(f.app.guild_cache.get(&42).is_none());
    assert_eq!(observed_at, leader_observed_at);
    assert!(shares_payload);
    assert_eq!(f.calls(), 2);
}

#[tokio::test]
async fn recovery_routes_require_an_authenticated_owner() {
    let routes = [
        ("GET", "/api/service-upgrade", ""),
        (
            "POST",
            "/api/service-upgrade/check",
            r#"{"channel":"stable"}"#,
        ),
        (
            "POST",
            "/api/service-upgrade",
            r#"{"bot_digest":"","api_digest":"","confirmed":true}"#,
        ),
        ("POST", "/api/service-upgrade/cancel", r#"{"id":"missing"}"#),
    ];
    let mut f = Fixture::new(false).await;
    for authenticated in [true, false] {
        if !authenticated {
            f.cookie.clear();
        }
        let (expected_status, expected_message) = if authenticated {
            (
                StatusCode::FORBIDDEN,
                "only the configured owner can manage upgrades",
            )
        } else {
            (
                StatusCode::UNAUTHORIZED,
                "sign in to manage service upgrades",
            )
        };
        for (method, route, input) in routes {
            let body = f
                .req_is(method, route, input, expected_status.as_u16())
                .await;
            assert_eq!(body, json!({"error": expected_message}));
        }
    }
    assert_eq!((f.calls(), f.token_calls(), f.me_calls()), (0, 0, 0));
    let f = Fixture::new(true).await;
    let cached_at = f.app.user_cache.get(&42).unwrap().0;
    let token = "synthetic-preview";
    f.app.preview.insert(
        token.into(),
        preview::PreviewGrant {
            token: token.into(),
            actor_id: 42,
            guild_id: 10,
            profile: preview::PreviewProfile::Administrator,
            expires: cached_at + std::time::Duration::from_secs(60),
        },
    );
    for (method, route, input) in routes {
        let (status, body) = f.request_preview(method, route, input, token).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {route}: {body}");
        let expected = if method == "GET" {
            json!({"error":"only the configured owner can manage upgrades"})
        } else {
            json!({"error":"preview is read-only", "code":"preview_read_only"})
        };
        assert_eq!(body, expected);
    }
    assert_eq!((f.calls(), f.token_calls(), f.me_calls()), (0, 0, 0));
}

#[tokio::test]
async fn owner_routes_reject_a_discord_administrator() {
    let f = Fixture::enrolled(false, &[10]).await;
    f.set_guild_perms(&[10], (1 << 3) | (1 << 5));
    let me = f.me_ok().await;
    assert_eq!(me["guilds"][0]["access"], "manage", "{me}");
    assert_eq!(me["guilds"][0]["can_ban_members"], true, "{me}");
    assert_eq!(me["guilds"][0]["can_delete_cases"], true, "{me}");
    assert_eq!(me["is_bot_owner"], false, "{me}");

    let routes = [
        ("POST", "/api/owner-servers", ""),
        (
            "POST",
            "/api/owner-servers/{guild_id}/leave",
            r#"{"request_id":"fixture"}"#,
        ),
        (
            "POST",
            "/api/owner-servers/{guild_id}/actions/{action_id}",
            "",
        ),
        ("GET", "/api/owner/resources", ""),
        ("POST", "/api/owner/resources", ""),
        ("POST", "/api/owner/deletions", ""),
        (
            "PUT",
            "/api/owner/deletions/{request_id}",
            r#"{"subject_id":"4242"}"#,
        ),
        ("DELETE", "/api/owner/deletions/{request_id}", ""),
        ("POST", "/api/owner/deletions/{request_id}/preview", ""),
        (
            "POST",
            "/api/owner/deletions/{request_id}/verify",
            r#"{"method":"discord_dm"}"#,
        ),
        (
            "POST",
            "/api/owner/deletions/{request_id}/confirm",
            r#"{"guilds":["10"],"subject_id":"4242"}"#,
        ),
        ("POST", "/api/owner/deletions/{request_id}/retry", ""),
        ("POST", "/api/owner/backups", ""),
        ("POST", "/api/owner/backups/export", "{}"),
        ("POST", "/api/owner/backups/{id}/download", ""),
        ("POST", "/api/owner/backups/jobs/{id}", ""),
        ("POST", "/api/owner/backups/restore/preview", ""),
        (
            "POST",
            "/api/owner/backups/restore/unlock",
            r#"{"preview_id":"fixture","password":"test"}"#,
        ),
        (
            "POST",
            "/api/owner/backups/restore/apply",
            r#"{"preview_id":"fixture","confirmation":"RESTORE 00000000"}"#,
        ),
        (
            "POST",
            "/api/owner/backups/restore/cancel",
            r#"{"preview_id":"fixture"}"#,
        ),
        ("POST", "/api/database-usage", ""),
        ("POST", "/api/database-usage/{id}", ""),
        ("POST", "/api/platform/analytics", ""),
        ("POST", "/api/platform/analytics/members", ""),
        ("GET", "/api/updates", ""),
        ("POST", "/api/updates", ""),
        ("POST", "/api/updates/check", r#"{"component":"api"}"#),
        (
            "POST",
            "/api/updates/install",
            r#"{"component":"api","digest":"fixture"}"#,
        ),
        (
            "POST",
            "/api/updates/policy",
            r#"{"component":"api","channel":"stable","cadence":"off"}"#,
        ),
        ("POST", "/api/updates/alert-channel", r#"{"channel_id":""}"#),
        ("GET", "/api/service-upgrade", ""),
        (
            "POST",
            "/api/service-upgrade",
            r#"{"bot_digest":"","api_digest":"","confirmed":true}"#,
        ),
        (
            "POST",
            "/api/service-upgrade/check",
            r#"{"channel":"stable"}"#,
        ),
        ("POST", "/api/service-upgrade/cancel", r#"{"id":"fixture"}"#),
        (
            "POST",
            "/api/preview",
            r#"{"guild_id":"10","profile":"administrator"}"#,
        ),
        ("POST", "/api/guilds/0/config", ""),
        ("PUT", "/api/guilds/0/settings", r#"{"prefix":"!"}"#),
    ];
    for (method, route, input) in routes {
        let (expected, message) = match route {
            "/api/owner-servers" => (StatusCode::FORBIDDEN, "bot owner or system admin required"),
            "/api/preview" => (
                StatusCode::BAD_REQUEST,
                "preview requires the configured bot owner",
            ),
            r if r.starts_with("/api/guilds/0/") => (
                StatusCode::BAD_REQUEST,
                "global config requires the configured bot owner (bot.owner_id)",
            ),
            r if r.starts_with("/api/service-upgrade") => (
                StatusCode::FORBIDDEN,
                "only the configured owner can manage upgrades",
            ),
            _ => (StatusCode::FORBIDDEN, "bot owner required"),
        };
        let path = route
            .replace("{guild_id}", "10")
            .replace("{action_id}", "fixture")
            .replace("{request_id}", &"a".repeat(32))
            .replace("{id}", "fixture");
        let body = f.req_is(method, &path, input, expected.as_u16()).await;
        assert_eq!(body["error"], message, "{method} {path}: {body}");
    }

    let owner_prefixes = [
        "/api/owner",
        "/api/database-usage",
        "/api/platform/",
        "/api/updates",
        "/api/service-upgrade",
        "/api/preview",
    ];
    let registered: std::collections::BTreeSet<_> = registered_routes(&f.app)
        .into_iter()
        .filter(|path| {
            owner_prefixes.iter().any(|p| path.starts_with(p))
                && *path != "/api/service-upgrade/recovery"
        })
        .collect();
    let tested: std::collections::BTreeSet<_> = routes
        .into_iter()
        .map(|(_, route, _)| route)
        .filter(|route| !route.starts_with("/api/guilds/0/"))
        .collect();
    assert_eq!(registered, tested);
}

#[tokio::test]
async fn owner_routes_preserve_auth_loss_for_an_already_loaded_session() {
    let f = Fixture::new(true).await;
    let store = Arc::new(MemoryStore::default());
    let session = Session::new(None, store.clone(), None);
    store_login_session(&session, 42, "fixture-token", Some("fixture-refresh"))
        .await
        .unwrap();
    session.save().await.unwrap();
    let stale = Session::new(session.id(), store.clone(), None);
    let stale_updates = Session::new(session.id(), store, None);
    assert_eq!(stale.get::<u64>(SESSION_USER).await.unwrap(), Some(42));
    assert_eq!(
        stale_updates.get::<u64>(SESSION_USER).await.unwrap(),
        Some(42)
    );
    set_flag(&f.discord.unauthorized_until_refresh, true);
    set_flag(&f.discord.refresh_failed, true);
    assert_eq!(
        require_auth_fresh(&f.app, &session)
            .await
            .err()
            .unwrap()
            .into_response()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let usage = usage::overview(axum::extract::State(f.app.clone()), stale, HeaderMap::new())
        .await
        .unwrap_err();
    let updates = updates::status(axum::extract::State(f.app.clone()), stale_updates)
        .await
        .unwrap_err();
    for (status, body) in [usage, updates] {
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body.0["code"], "auth_lost");
    }
    assert_eq!((f.calls(), f.token_calls()), (1, 1));
}

#[tokio::test]
async fn waiting_session_saves_the_new_access_and_rotated_refresh_tokens() {
    let f = Fixture::new(false).await;
    let store = Arc::new(MemoryStore::default());
    let first = Session::new(None, store.clone(), None);
    store_login_session(&first, 42, "fixture-token", Some("fixture-refresh"))
        .await
        .unwrap();
    first.save().await.unwrap();
    let waiting = Session::new(first.id(), store.clone(), None);
    assert_eq!(
        waiting
            .get::<String>(SESSION_REFRESH)
            .await
            .unwrap()
            .as_deref(),
        Some("fixture-refresh")
    );
    set_flag(&f.discord.unauthorized_until_refresh, true);
    require_auth_fresh(&f.app, &first)
        .await
        .unwrap_or_else(|e| panic!("{:#}", e.0));
    require_auth_fresh(&f.app, &waiting)
        .await
        .unwrap_or_else(|e| panic!("{:#}", e.0));
    waiting.save().await.unwrap();
    let reloaded = Session::new(first.id(), store, None);
    assert_eq!(
        reloaded
            .get::<String>(SESSION_TOKEN)
            .await
            .unwrap()
            .as_deref(),
        Some("refreshed-token")
    );
    assert_eq!(
        reloaded
            .get::<String>(SESSION_REFRESH)
            .await
            .unwrap()
            .as_deref(),
        Some("refreshed-refresh")
    );
    assert_eq!((f.token_calls(), f.calls()), (1, 2));
}

#[tokio::test]
async fn temporary_refresh_rate_limit_keeps_session_and_allows_later_authorization() {
    let f = Fixture::enrolled(false, &[10]).await;
    set_flag(&f.discord.unauthorized_until_refresh, true);
    set_flag(&f.discord.refresh_rate_limited, true);
    f.req_err(
        "GET",
        "/api/guilds/10/config",
        "",
        429,
        "discord_rate_limited",
    )
    .await;
    assert_eq!(f.token_calls(), 1);
    assert_refresh_session_kept(&f).await;
    assert_refresh_wait(&f, std::time::Duration::from_secs(2)).await;
    clear_oauth_budget(&f);
    let (a, b, c) = tokio::join!(
        f.request("GET", "/api/guilds/10/config", ""),
        f.request("GET", "/api/guilds/10/config", ""),
        f.request("GET", "/api/guilds/10/config", "")
    );
    for (status, body) in [a, b, c] {
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
        assert_eq!(body["code"], "discord_rate_limited");
    }
    assert_eq!(f.token_calls(), 1);
    set_flag(&f.discord.refresh_rate_limited, false);
    expire_refresh_hold(&f).await;
    let _ = tokio::join!(
        f.get_ok("/api/guilds/10/config"),
        f.get_ok("/api/guilds/10/config"),
        f.get_ok("/api/guilds/10/config"),
    );
    assert_eq!(f.token_calls(), 2);
    let state = refresh_state(&f).await;
    let state = state.lock().await;
    assert!(state.refresh_hold.is_none() && state.refresh_backoff.is_zero());
}

async fn refresh_state(f: &Fixture) -> Arc<tokio::sync::Mutex<SessionAuth>> {
    let id = f.cookie.split_once('=').unwrap().1.parse().unwrap();
    Arc::clone(f.app.auth_sessions.get(&id).unwrap().value())
}

async fn assert_refresh_session_kept(f: &Fixture) {
    let id = f.cookie.split_once('=').unwrap().1.parse().unwrap();
    let session = Session::new(Some(id), Arc::new(f.store.clone()), None);
    assert!(session.get::<u64>(SESSION_USER).await.unwrap().is_some());
    assert_eq!(
        session
            .get::<String>(SESSION_TOKEN)
            .await
            .unwrap()
            .as_deref(),
        Some("fixture-token")
    );
    assert_eq!(
        session
            .get::<String>(SESSION_REFRESH)
            .await
            .unwrap()
            .as_deref(),
        Some("fixture-refresh")
    );
    let state = refresh_state(f).await;
    let state = state.lock().await;
    assert!(!state.lifecycle.is_retired());
    assert_eq!(state.token.as_deref(), Some("fixture-token"));
    assert_eq!(state.refresh.as_deref(), Some("fixture-refresh"));
}

async fn assert_refresh_wait(f: &Fixture, expected: std::time::Duration) {
    let state = refresh_state(f).await;
    let state = state.lock().await;
    let remaining = state.refresh_wait().unwrap().0;
    assert!(
        remaining <= expected && remaining > expected - std::time::Duration::from_secs(1),
        "{remaining:?}"
    );
}

fn clear_oauth_budget(f: &Fixture) {
    *f.app.oauth.guild_list.lock() = oauth::GuildListGate::new();
}

// Like expire_auth_cache, move only the production deadline; no real sleeps.
async fn expire_refresh_hold(f: &Fixture) {
    let state = refresh_state(f).await;
    let mut state = state.lock().await;
    let hold = state.refresh_hold.unwrap();
    state.refresh_hold = Some(RefreshHold {
        deadline: oauth::Cooldown::Until(
            std::time::Instant::now() - std::time::Duration::from_secs(1),
        ),
        ..hold
    });
}

#[tokio::test]
async fn temporary_refresh_body_retry_after_and_local_budget_keep_sessions() {
    for local_budget in [false, true] {
        let f = Fixture::enrolled(false, &[10]).await;
        set_flag(&f.discord.unauthorized_until_refresh, true);
        set_flag(&f.discord.refresh_rate_limited, true);
        *f.discord.retry_after.lock() = String::new();
        *f.discord.body_retry_after.lock() = Some(30.0);
        if local_budget {
            // Another session spent the same user's token budget before this request.
            assert!(
                f.app
                    .oauth
                    .refresh(42, "fixture-refresh")
                    .await
                    .unwrap_err()
                    .is::<oauth::DiscordRateLimit>()
            );
        }
        f.req_err(
            "GET",
            "/api/guilds/10/config",
            "",
            429,
            "discord_rate_limited",
        )
        .await;
        assert_eq!(f.token_calls(), 1);
        assert_refresh_session_kept(&f).await;
        assert_refresh_wait(&f, std::time::Duration::from_secs(30)).await;
        clear_oauth_budget(&f);
        f.get_is("/api/guilds/10/config", 429).await;
        assert_eq!(f.token_calls(), 1);
        set_flag(&f.discord.refresh_rate_limited, false);
        expire_refresh_hold(&f).await;
        f.get_ok("/api/guilds/10/config").await;
        assert_eq!(f.token_calls(), 2);
    }
}

#[tokio::test]
async fn temporary_refresh_server_failures_back_off_and_reset_after_success() {
    let f = Fixture::enrolled(false, &[10]).await;
    set_flag(&f.discord.unauthorized_until_refresh, true);
    set_flag(&f.discord.refresh_server_failed, true);
    for (attempt, seconds) in [5, 10, 20, 40, 60, 60].into_iter().enumerate() {
        if attempt != 0 {
            expire_refresh_hold(&f).await;
        }
        let body = f.get_is("/api/guilds/10/config", 400).await;
        assert_ne!(body["code"], "auth_lost");
        assert_refresh_session_kept(&f).await;
        assert_refresh_wait(&f, std::time::Duration::from_secs(seconds)).await;
        let calls = f.token_calls();
        assert_eq!(calls, attempt + 1);
        f.get_is("/api/guilds/10/config", 400).await;
        assert_eq!(f.token_calls(), calls);
    }
    set_flag(&f.discord.refresh_server_failed, false);
    expire_refresh_hold(&f).await;
    f.get_ok("/api/guilds/10/config").await;
    let state = refresh_state(&f).await;
    assert!(state.lock().await.refresh_hold.is_none());
    assert!(state.lock().await.refresh_backoff.is_zero());
    // A fresh consecutive-failure sequence starts at the minimum again.
    expire_auth_cache(&f.app, GUILD_AUTH_CACHE_TTL).await;
    set_flag(&f.discord.still_unauthorized, true);
    set_flag(&f.discord.refresh_server_failed, true);
    f.get_is("/api/guilds/10/config", 400).await;
    assert_refresh_wait(&f, std::time::Duration::from_secs(5)).await;
}

#[tokio::test]
async fn temporary_refresh_transport_failures_keep_session_and_release_lock() {
    for transport in [TokenTransport::Closed, TokenTransport::Timeout] {
        let f = Fixture::with_token_transport(false, "42", transport).await;
        f.enroll(10).await;
        set_flag(&f.discord.unauthorized_until_refresh, true);
        let body = f.get_is("/api/guilds/10/config", 400).await;
        assert_ne!(body["code"], "auth_lost");
        assert_refresh_session_kept(&f).await;
        assert_refresh_wait(&f, std::time::Duration::from_secs(5)).await;
        let calls = f.token_calls();
        assert!(calls > 0);
        f.get_is("/api/guilds/10/config", 400).await;
        assert_eq!(f.token_calls(), calls);
    }
}

#[tokio::test]
async fn temporary_refresh_hold_never_extends_permission_snapshot_or_copy_authority() {
    let f = Fixture::enrolled(false, &[10, 20]).await;
    f.get_ok("/api/guilds/10/config").await;
    expire_auth_cache(&f.app, GUILD_AUTH_CACHE_TTL).await;
    set_flag(&f.discord.unauthorized_until_refresh, true);
    set_flag(&f.discord.refresh_rate_limited, true);
    *f.discord.retry_after.lock() = "30".into();
    f.get_is("/api/guilds/10/config", 429).await;
    f.get_ok("/api/guilds/10/config").await;
    expire_auth_cache(&f.app, GUILD_AUTH_MAX_STALE).await;
    f.discord.guilds.lock().clear();
    f.me_ok().await;
    for (method, path, request) in [
        ("GET", "/api/guilds/10/config", ""),
        (
            "POST",
            "/api/guilds/20/copy",
            r#"{"from_guild_id":10,"sections":["settings"]}"#,
        ),
    ] {
        f.req_err(method, path, request, 429, "discord_rate_limited")
            .await;
    }
    assert_eq!(f.token_calls(), 1);
    clear_oauth_budget(&f);
    expire_refresh_hold(&f).await;
    set_flag(&f.discord.refresh_rate_limited, false);
    let body = f.get_is("/api/guilds/10/config", 400).await;
    assert_eq!(
        body["error"],
        "you cannot manage this server (needs MANAGE_GUILD permission)"
    );
    assert_eq!(f.token_calls(), 2);
}

#[tokio::test]
async fn refresh_invalid_grant_drops_session_and_next_request_calls_no_discord() {
    let f = Fixture::enrolled(false, &[10]).await;
    set_flag(&f.discord.unauthorized_until_refresh, true);
    set_flag(&f.discord.refresh_failed, true);
    f.req_err("GET", "/api/guilds/10/config", "", 401, "auth_lost")
        .await;
    let (calls, me_calls) = (f.calls(), f.me_calls());
    assert!(
        !f.request("GET", "/api/guilds/10/config", "")
            .await
            .0
            .is_success()
    );
    assert_eq!(
        (f.token_calls(), f.calls(), f.me_calls()),
        (1, calls, me_calls)
    );
    let state = refresh_state(&f).await;
    let state = state.lock().await;
    assert!(state.lifecycle.is_retired() && state.token.is_none() && state.refresh.is_none());
    let session = Session::new(Some(f.session_id()), Arc::new(f.store.clone()), None);
    assert!(session.get::<u64>(SESSION_USER).await.unwrap().is_none());
}

#[tokio::test]
async fn temporary_refresh_server_retry_after_overrides_default_backoff() {
    let f = Fixture::enrolled(false, &[10]).await;
    set_flag(&f.discord.unauthorized_until_refresh, true);
    set_flag(&f.discord.refresh_server_failed, true);
    *f.discord.refresh_server_retry_after.lock() = Some("30".into());
    set_flag(&f.discord.spent_budget, true);
    f.get_is("/api/guilds/10/config", 400).await;
    assert_refresh_wait(&f, std::time::Duration::from_secs(30)).await;
    assert_refresh_session_kept(&f).await;
    // Other sessions for the same user still obey the token endpoint's budget.
    assert!(
        f.app
            .oauth
            .refresh(42, "fixture-refresh")
            .await
            .unwrap_err()
            .is::<oauth::DiscordRateLimit>()
    );
    f.get_is("/api/guilds/10/config", 400).await;
    assert_eq!(f.token_calls(), 1);
}

async fn logout_session(f: &Fixture, session: Session) {
    let mut headers = HeaderMap::new();
    headers.insert(axum::http::header::ORIGIN, f.origin().parse().unwrap());
    let response = logout(
        session,
        axum::extract::State(Arc::clone(&f.app)),
        headers,
        Query(ReturnToQuery { return_to: None }),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
}

async fn callback_login(f: &Fixture, session: Session) {
    let mut headers = HeaderMap::new();
    headers.insert(
        COOKIE,
        format!("{COOKIE_OAUTH_STATE}=fixture").parse().unwrap(),
    );
    let response = callback_response(
        session,
        &f.app.cfg,
        &f.app.oauth,
        Some(&f.app),
        headers,
        CallbackQuery {
            code: Some("fixture".into()),
            state: Some("fixture".into()),
            _error: None,
        },
    )
    .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
}

#[tokio::test]
async fn coordinator_authenticate_sign_out_cycles_release_entries() {
    let f = Fixture::new(false).await;
    for _ in 0..20 {
        let session = Session::new(None, Arc::new(f.store.clone()), None);
        store_login_session(&session, 42, "fixture-token", Some("fixture-refresh"))
            .await
            .unwrap();
        require_auth_fresh(&f.app, &session).await.ok().unwrap();
        assert_eq!(f.app.auth_sessions.len(), 1);
        let entry = Arc::clone(
            f.app
                .auth_sessions
                .get(&session.id().unwrap())
                .unwrap()
                .value(),
        );
        {
            let mut auth = entry.lock().await;
            assert!(auth.token.is_some() && auth.refresh.is_some() && auth.guilds.is_some());
            auth.hold_refresh(&anyhow::anyhow!("temporary failure"));
        }
        logout_session(&f, session).await;
        assert!(
            f.app.auth_sessions.is_empty(),
            "sign-out retained a coordinator"
        );
        assert_coordinator_payload_released(&entry).await;
    }
}

// Move lifecycle timestamps like the existing snapshot/refresh deadline helpers.
fn allow_coordinator_sweep(app: &ApiState) {
    *app.auth_sessions_swept_at.lock() = None;
}

async fn assert_coordinator_payload_released(entry: &tokio::sync::Mutex<SessionAuth>) {
    let auth = entry.lock().await;
    assert!(auth.lifecycle.is_retired());
    assert!(auth.token.is_none());
    assert!(auth.refresh.is_none());
    assert!(auth.guilds.is_none());
    assert!(auth.refresh_hold.is_none());
    assert!(auth.refresh_backoff.is_zero());
}

#[tokio::test]
async fn coordinator_oauth_rotation_retires_old_entry_and_payload() {
    let f = Fixture::new(false).await;
    let old_id = f.session_id();
    let session = Session::new(Some(old_id), Arc::new(f.store.clone()), None);
    require_auth_fresh(&f.app, &session).await.ok().unwrap();
    let old_entry = refresh_state(&f).await;
    let waiting = Session::new(Some(old_id), Arc::new(f.store.clone()), None);
    assert_eq!(waiting.get::<u64>(SESSION_USER).await.unwrap(), Some(42));
    callback_login(&f, session.clone()).await;
    assert_ne!(session.id(), Some(old_id));
    assert!(!f.app.auth_sessions.contains_key(&old_id));
    assert_coordinator_payload_released(&old_entry).await;
    assert!(f.app.retired_auth_sessions.contains_key(&old_id));
    let calls = f.calls();
    assert!(require_auth_fresh(&f.app, &waiting).await.is_err());
    assert!(!f.app.auth_sessions.contains_key(&old_id));
    assert_eq!(f.calls(), calls);
    let old_session = Session::new(Some(old_id), Arc::new(f.store.clone()), None);
    assert!(
        old_session
            .get::<u64>(SESSION_USER)
            .await
            .unwrap()
            .is_none()
    );
    session.save().await.unwrap();
    require_auth_fresh(&f.app, &session).await.ok().unwrap();
    assert!(f.app.auth_sessions.contains_key(&session.id().unwrap()));
}

#[tokio::test]
async fn coordinator_sweep_bounds_idle_entries_without_splitting_active_owner() {
    let f = Fixture::new(false).await;
    let id = f.session_id();
    let session = Session::new(Some(id), Arc::new(f.store.clone()), None);
    require_auth_fresh(&f.app, &session).await.ok().unwrap();
    let entry = refresh_state(&f).await;
    let mut refreshing = entry.lock().await;
    let sweep_at = refreshing.last_used.unwrap();
    refreshing.last_used = Some(sweep_at.checked_sub(AUTH_SESSION_IDLE_TTL).unwrap());
    // Refresh holds this exact mutex across token recovery. A sweep must not
    // replace its owner, even when its recorded activity has expired.
    allow_coordinator_sweep(&f.app);
    f.app.sweep_auth_sessions(sweep_at);
    assert!(f.app.auth_sessions.contains_key(&id));
    drop(refreshing);
    // A loaded request queued on this Arc must also retain the same owner.
    allow_coordinator_sweep(&f.app);
    f.app.sweep_auth_sessions(sweep_at);
    assert!(Arc::ptr_eq(
        f.app.auth_sessions.get(&id).unwrap().value(),
        &entry
    ));
    let old_owner = Arc::downgrade(&entry);
    drop(entry);
    // The preceding sweep is rate-limited, even though the entry is now idle.
    f.app.sweep_auth_sessions(sweep_at);
    assert!(f.app.auth_sessions.contains_key(&id));
    allow_coordinator_sweep(&f.app);
    // Exercise the production sweep trigger, then recreate from the live store.
    require_auth_fresh(&f.app, &session).await.ok().unwrap();
    assert!(
        old_owner.upgrade().is_none(),
        "idle coordinator was retained"
    );
    let replacement = refresh_state(&f).await;
    assert!(replacement.lock().await.last_used.unwrap() >= sweep_at);
    drop(replacement);
    // An abandoned record is bounded by coordinator inactivity, regardless of
    // whether MemoryStore has already removed it.
    let entry = refresh_state(&f).await;
    let last_used = entry.lock().await.last_used.unwrap();
    drop(entry);
    session.delete().await.unwrap();
    allow_coordinator_sweep(&f.app);
    f.app.sweep_auth_sessions(last_used + AUTH_SESSION_IDLE_TTL);
    assert!(f.app.auth_sessions.is_empty());
}

#[tokio::test]
async fn coordinator_sweep_keeps_fresh_dead_marker_until_named_ttl() {
    let f = Fixture::new(false).await;
    let id = f.session_id();
    let stale_session = Session::new(Some(id), Arc::new(f.store.clone()), None);
    // Load before the permanent refusal deletes the store record.
    assert!(
        stale_session
            .get::<u64>(SESSION_USER)
            .await
            .unwrap()
            .is_some()
    );
    set_flag(&f.discord.unauthorized_until_refresh, true);
    set_flag(&f.discord.refresh_failed, true);
    let session = Session::new(Some(id), Arc::new(f.store.clone()), None);
    assert!(
        require_auth_fresh(&f.app, &session)
            .await
            .err()
            .unwrap()
            .0
            .is::<AuthLost>()
    );
    let entry = refresh_state(&f).await;
    assert_coordinator_payload_released(&entry).await;
    drop(entry);
    allow_coordinator_sweep(&f.app);
    let SessionLifecycle::Retired { since } = refresh_state(&f).await.lock().await.lifecycle else {
        panic!("permanent refusal must retire the coordinator");
    };
    f.app
        .sweep_auth_sessions(since + AUTH_SESSION_DEAD_TTL - std::time::Duration::from_secs(1));
    assert!(f.app.auth_sessions.contains_key(&id));
    let calls = f.token_calls();
    assert!(
        require_auth_fresh(&f.app, &stale_session)
            .await
            .err()
            .unwrap()
            .0
            .is::<AuthLost>()
    );
    assert_eq!(f.token_calls(), calls);
    allow_coordinator_sweep(&f.app);
    f.app.sweep_auth_sessions(since + AUTH_SESSION_DEAD_TTL);
    assert!(f.app.auth_sessions.is_empty());
    assert!(f.app.retired_auth_sessions.contains_key(&id));
    // Tombstone retirement metadata is independent of the 30-second payload marker.
    // Advance the sweep time instead of subtracting days from Instant::now():
    // a host with short uptime may not represent those past instants.
    let retired_at = *f.app.retired_auth_sessions.get(&id).unwrap();
    let expires_at = retired_at + AUTH_SESSION_TOMBSTONE_TTL;
    allow_coordinator_sweep(&f.app);
    f.app
        .sweep_auth_sessions(expires_at - std::time::Duration::from_secs(1));
    assert!(f.app.retired_auth_sessions.contains_key(&id));
    // Rate limiting applies to the tombstone sweep too.
    f.app.sweep_auth_sessions(expires_at);
    assert!(f.app.retired_auth_sessions.contains_key(&id));
    allow_coordinator_sweep(&f.app);
    f.app.sweep_auth_sessions(expires_at);
    assert!(!f.app.retired_auth_sessions.contains_key(&id));
}

#[tokio::test]
async fn refresh_server_waits_are_capped_without_overflow() {
    for (rate_limited, header, body) in [
        (false, "3600".to_owned(), None),
        (false, u64::MAX.to_string(), None),
        (false, f64::MAX.to_string(), None),
        (true, "3600".to_owned(), None),
        (true, u64::MAX.to_string(), None),
        (true, String::new(), Some(f64::MAX)),
    ] {
        let f = Fixture::new(false).await;
        f.app.guild_cache.clear();
        set_flag(&f.discord.unauthorized_until_refresh, true);
        if rate_limited {
            set_flag(&f.discord.refresh_rate_limited, true);
            *f.discord.retry_after.lock() = header;
            *f.discord.body_retry_after.lock() = body;
        } else {
            set_flag(&f.discord.refresh_server_failed, true);
            *f.discord.refresh_server_retry_after.lock() = Some(header);
        }
        let expected = if rate_limited {
            StatusCode::TOO_MANY_REQUESTS
        } else {
            StatusCode::BAD_REQUEST
        };
        f.post_is("/api/me", "", expected.as_u16()).await;
        assert_refresh_session_kept(&f).await;
        assert_refresh_wait(&f, REFRESH_RETRY_MAX).await;
        let state = refresh_state(&f).await;
        assert!(matches!(
            state.lock().await.refresh_hold.unwrap().deadline,
            oauth::Cooldown::Until(_)
        ));
        // Shared cooldowns outlive the session hold without retrying rejected
        // credentials or introducing a process-lifetime session hold.
        if rate_limited {
            expire_refresh_hold(&f).await;
            let (guild_calls, profile_calls) = (f.calls(), f.me_calls());
            for (method, path) in [("POST", "/api/me"), ("GET", "/api/guilds/10/config")] {
                f.req_err(method, path, "", 429, "discord_rate_limited")
                    .await;
                assert_eq!(
                    (f.calls(), f.me_calls(), f.token_calls()),
                    (guild_calls, profile_calls, 1)
                );
            }
            assert_refresh_session_kept(&f).await;
            // Clearing the shared gate permits recovery without another session hold.
            clear_oauth_budget(&f);
            set_flag(&f.discord.refresh_rate_limited, false);
            f.me_ok().await;
            assert_eq!(f.token_calls(), 2);
        }
    }
}

#[tokio::test]
async fn refresh_hold_resets_when_existing_access_token_authorizes_again() {
    let f = Fixture::new(false).await;
    f.app.guild_cache.clear();
    set_flag(&f.discord.unauthorized_until_refresh, true);
    set_flag(&f.discord.refresh_server_failed, true);
    for seconds in [5, 10] {
        f.post_is("/api/me", "", 400).await;
        assert_refresh_wait(&f, std::time::Duration::from_secs(seconds)).await;
        expire_refresh_hold(&f).await;
    }
    set_flag(&f.discord.unauthorized_until_refresh, false);
    f.me_ok().await;
    assert_eq!(f.token_calls(), 2);
    let state = refresh_state(&f).await;
    assert!(state.lock().await.refresh_hold.is_none());
    assert!(state.lock().await.refresh_backoff.is_zero());
    assert_eq!(state.lock().await.token.as_deref(), Some("fixture-token"));
    drop(state);
    expire_auth_cache(&f.app, GUILD_AUTH_CACHE_TTL).await;
    f.app.guild_cache.clear();
    set_flag(&f.discord.unauthorized_until_refresh, true);
    f.post_is("/api/me", "", 400).await;
    assert_refresh_wait(&f, REFRESH_RETRY_MIN).await;
    assert_eq!(f.token_calls(), 3);
}

#[tokio::test]
async fn retired_hydrated_handle_cannot_recreate_coordinator() {
    let f = Fixture::new(true).await;
    let id = f.session_id();
    let waiting = Session::new(Some(id), Arc::new(f.store.clone()), None);
    assert_eq!(waiting.get::<u64>(SESSION_USER).await.unwrap(), Some(42));
    assert!(f.app.auth_sessions.is_empty());
    logout_session(&f, Session::new(Some(id), Arc::new(f.store.clone()), None)).await;
    let calls = f.calls();
    assert!(
        require_auth_fresh(&f.app, &waiting).await.is_err(),
        "retired hydrated handle authorized again"
    );
    assert!(
        f.app.auth_sessions.is_empty(),
        "retired ID recreated a coordinator"
    );
    assert_eq!(f.calls(), calls);
    assert!(session_owner(&f.app, &waiting).await.is_err());
    assert!(waiting.is_empty().await);
    let fresh = Session::new(Some(id), Arc::new(f.store.clone()), None);
    callback_login(&f, fresh.clone()).await;
    assert_ne!(fresh.id(), Some(id));
    fresh.save().await.unwrap();
    require_auth_fresh(&f.app, &fresh).await.ok().unwrap();
    session_owner(&f.app, &fresh).await.ok().unwrap();
    assert!(f.app.retired_auth_sessions.contains_key(&id));
    assert!(
        !f.app
            .retired_auth_sessions
            .contains_key(&fresh.id().unwrap())
    );
}

#[tokio::test]
async fn retired_delayed_response_save_cannot_restore_authority() {
    for definitive_refusal in [false, true] {
        let f = Fixture::enrolled(true, &[10]).await;
        let id = f.session_id();
        let hydrated = Arc::new(tokio::sync::Notify::new());
        let authenticate = Arc::new(tokio::sync::Notify::new());
        let authorized = Arc::new(tokio::sync::Notify::new());
        let finish = Arc::new(tokio::sync::Notify::new());
        let delayed = Router::new()
            .route(
                "/delayed",
                get({
                    let app = Arc::clone(&f.app);
                    let hydrated = Arc::clone(&hydrated);
                    let authenticate = Arc::clone(&authenticate);
                    let authorized = Arc::clone(&authorized);
                    let finish = Arc::clone(&finish);
                    move |session: Session| {
                        let (app, hydrated, authenticate, authorized, finish) = (
                            Arc::clone(&app),
                            Arc::clone(&hydrated),
                            Arc::clone(&authenticate),
                            Arc::clone(&authorized),
                            Arc::clone(&finish),
                        );
                        async move {
                            assert_eq!(session.get::<u64>(SESSION_USER).await.unwrap(), Some(42));
                            hydrated.notify_one();
                            authenticate.notified().await;
                            require_auth_fresh(&app, &session).await.ok().unwrap();
                            // The leader's rotated credentials modified this old snapshot.
                            assert!(session.is_modified());
                            authorized.notify_one();
                            finish.notified().await;
                            StatusCode::OK
                        }
                    }
                }),
            )
            .layer(
                SessionManagerLayer::new(f.store.clone())
                    .with_name(SESSION_COOKIE_NAME)
                    .with_secure(false)
                    .with_expiry(Expiry::OnInactivity(CookieDuration::seconds(
                        SESSION_INACTIVITY_SECS,
                    ))),
            );
        let request = Request::builder()
            .uri("/delayed")
            .header(COOKIE, &f.cookie)
            .body(Body::empty())
            .unwrap();
        let response = tokio::spawn(delayed.oneshot(request));
        hydrated.notified().await;
        set_flag(&f.discord.unauthorized_until_refresh, true);
        let leader = Session::new(Some(id), Arc::new(f.store.clone()), None);
        require_auth_fresh(&f.app, &leader).await.ok().unwrap();
        authenticate.notify_one();
        authorized.notified().await;
        if definitive_refusal {
            expire_auth_cache(&f.app, GUILD_AUTH_CACHE_TTL).await;
            set_flag(&f.discord.still_unauthorized, true);
            set_flag(&f.discord.refresh_failed, true);
            f.get_is("/api/guilds/10/config", 401).await;
            let SessionLifecycle::Retired { since } =
                refresh_state(&f).await.lock().await.lifecycle
            else {
                panic!("permanent refusal must retire the coordinator");
            };
            allow_coordinator_sweep(&f.app);
            f.app.sweep_auth_sessions(since + AUTH_SESSION_DEAD_TTL);
        } else {
            logout_session(&f, leader).await;
        }
        assert!(f.app.auth_sessions.is_empty());
        use tower_sessions::SessionStore as _;
        assert!(f.store.load(&id).await.unwrap().is_none());
        finish.notify_one();
        assert_eq!(response.await.unwrap().unwrap().status(), StatusCode::OK);
        // Real response middleware has now saved the modified, nonempty record.
        assert!(f.store.load(&id).await.unwrap().is_some());
        let owner = Session::new(Some(id), Arc::new(f.store.clone()), None);
        assert_eq!(owner.get::<u64>(SESSION_USER).await.unwrap(), Some(42));
        let calls = (f.calls(), f.token_calls(), f.me_calls());
        f.req_err("GET", "/api/guilds/10/config", "", 401, "auth_lost")
            .await;
        assert!(f.store.load(&id).await.unwrap().is_none());
        // The independently hydrated owner handle must also reject and clear.
        assert!(
            session_owner(&f.app, &owner)
                .await
                .err()
                .unwrap()
                .0
                .is::<AuthLost>()
        );
        assert!(owner.is_empty().await);
        assert!(f.app.auth_sessions.is_empty());
        assert_eq!((f.calls(), f.token_calls(), f.me_calls()), calls);
    }
}

// Hold a modified response so the real session middleware writes its old row
// after a different request has deleted or rotated that row.
async fn delayed_session_save(
    f: &Fixture,
) -> (Arc<tokio::sync::Notify>, tokio::task::JoinHandle<()>) {
    let hydrated = Arc::new(tokio::sync::Notify::new());
    let finish = Arc::new(tokio::sync::Notify::new());
    let delayed = Router::new()
        .route(
            "/delayed",
            get({
                let hydrated = Arc::clone(&hydrated);
                let finish = Arc::clone(&finish);
                move |session: Session| {
                    let hydrated = Arc::clone(&hydrated);
                    let finish = Arc::clone(&finish);
                    async move {
                        assert!(session.get::<u64>(SESSION_USER).await.unwrap().is_some());
                        session.insert("delayed_response", true).await.unwrap();
                        hydrated.notify_one();
                        finish.notified().await;
                        StatusCode::OK
                    }
                }
            }),
        )
        .layer(
            SessionManagerLayer::new(f.store.clone())
                .with_name(SESSION_COOKIE_NAME)
                .with_secure(false)
                .with_expiry(Expiry::OnInactivity(CookieDuration::seconds(
                    SESSION_INACTIVITY_SECS,
                ))),
        );
    let request = Request::builder()
        .uri("/delayed")
        .header(COOKIE, &f.cookie)
        .body(Body::empty())
        .unwrap();
    let response = tokio::spawn(async move {
        assert_eq!(
            delayed.oneshot(request).await.unwrap().status(),
            StatusCode::OK
        );
    });
    hydrated.notified().await;
    (finish, response)
}

async fn oauth_callback_request(f: &Fixture, cookie: &str) -> Response {
    f.router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/oauth/callback?code=fixture&state=fixture")
                .header(COOKIE, format!("{cookie}; {COOKIE_OAUTH_STATE}=fixture"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn login_and_callback_cookies_follow_the_public_cookie_policy() {
    for (base_url, origins, secure, same_site) in [
        ("http://localhost:8080", &[][..], None, SameSite::Lax),
        (
            "http://localhost:8080",
            &["http://localhost:5173"][..],
            None,
            SameSite::Lax,
        ),
        (
            "https://bot.example.com",
            &[][..],
            Some(true),
            SameSite::Lax,
        ),
        (
            "https://bot.example.com",
            &["https://admin.example.com"][..],
            Some(true),
            SameSite::None,
        ),
        (
            "https://bot.example.com",
            &["*"][..],
            Some(true),
            SameSite::Lax,
        ),
    ] {
        let mut cfg = crate::config::ApiProcessConfig::default();
        cfg.web.oauth_client_id = "42".into();
        cfg.web.base_url = base_url.into();
        cfg.web.cors_origins = origins.iter().map(|origin| (*origin).into()).collect();
        let f = Fixture::with_api_config(cfg, TokenTransport::Normal).await;
        let login = f
            .router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/login")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let callback = oauth_callback_request(&f, "").await;
        for (response, names) in [
            (&login, &[COOKIE_OAUTH_STATE, COOKIE_OAUTH_RETURN_TO][..]),
            (&callback, &[SESSION_COOKIE_NAME][..]),
        ] {
            assert_eq!(response.status(), StatusCode::SEE_OTHER);
            for name in names {
                let cookie = response
                    .headers()
                    .get_all(SET_COOKIE)
                    .iter()
                    .map(|header| Cookie::parse(header.to_str().unwrap()).unwrap())
                    .find(|cookie| cookie.name() == *name)
                    .unwrap_or_else(|| panic!("missing {name} cookie for {base_url}, {origins:?}"));
                assert_eq!(cookie.secure(), secure, "{name}: {base_url}, {origins:?}");
                assert_eq!(
                    cookie.same_site(),
                    Some(same_site),
                    "{name}: {base_url}, {origins:?}"
                );
                assert_eq!(
                    cookie.http_only(),
                    Some(true),
                    "{name}: {base_url}, {origins:?}"
                );
            }
        }
    }
}

async fn login_without_cached_discord_data(f: &mut Fixture) {
    f.app.user_cache.clear();
    f.app.guild_cache.clear();
    let callback = oauth_callback_request(f, "").await;
    assert_eq!(callback.status(), StatusCode::SEE_OTHER);
    f.cookie = callback
        .headers()
        .get_all(SET_COOKIE)
        .iter()
        .map(|header| header.to_str().unwrap())
        .find_map(|cookie| cookie.strip_prefix(SESSION_COOKIE_NAME))
        .map(|value| format!("{SESSION_COOKIE_NAME}{}", value.split(';').next().unwrap()))
        .expect("callback sets the session cookie");
}

#[tokio::test]
async fn fresh_login_reuses_callback_snapshot_for_me_and_config_until_expiry() {
    let mut f = Fixture::enrolled(false, &[10]).await;
    login_without_cached_discord_data(&mut f).await;
    assert_eq!(f.calls(), 1);
    let me = f.me_ok().await;
    assert_eq!(me["user"]["username"], "live-profile");
    assert_eq!(me["guilds"][0]["id"], "10");
    assert_eq!(me["role_discovery_incomplete"], false);
    assert_eq!((f.calls(), f.me_calls()), (1, 1));
    f.post_ok("/api/guilds/10/config", "").await;
    assert_eq!(
        f.calls(),
        1,
        "callback and first config read must share one guild lookup"
    );

    expire_auth_cache(&f.app, GUILD_AUTH_CACHE_TTL).await;
    f.post_ok("/api/guilds/10/config", "").await;
    assert_eq!(f.calls(), 2);
}

#[tokio::test]
async fn fresh_login_config_reuses_callback_snapshot_when_bucket_is_exhausted() {
    let mut f = Fixture::enrolled(false, &[10]).await;
    set_flag(&f.discord.spent_budget, true);
    login_without_cached_discord_data(&mut f).await;
    let observed_at = f.app.guild_cache.get(&42).unwrap().0;

    let me = f.me_ok().await;
    assert_eq!(me["guilds"][0]["id"], "10");
    f.post_ok("/api/guilds/10/config", "").await;
    assert_eq!(me["role_discovery_incomplete"], false);
    assert_eq!(f.calls(), 1);

    let state = refresh_state(&f).await;
    {
        let state = state.lock().await;
        assert_eq!(state.token.as_deref(), Some("refreshed-token"));
        assert_eq!(state.guilds.as_ref().unwrap().observed_at, observed_at);
    }

    let login_cookie = f.cookie.clone();
    for token in ["fixture-token", "refreshed-token"] {
        f.cookie = f.session_cookie(42, Some(token), None).await;
        assert_eq!(f.me_ok().await["guilds"][0]["id"], "10");
        f.req_err(
            "POST",
            "/api/guilds/10/config",
            "",
            429,
            "discord_rate_limited",
        )
        .await;
    }

    f.cookie = login_cookie;
    expire_auth_cache(&f.app, GUILD_AUTH_CACHE_TTL).await;
    f.post_ok("/api/guilds/10/config", "").await;
    expire_auth_cache(&f.app, GUILD_AUTH_MAX_STALE).await;
    f.req_err(
        "POST",
        "/api/guilds/10/config",
        "",
        429,
        "discord_rate_limited",
    )
    .await;
    assert_eq!(f.calls(), 1);
}

#[derive(Clone, Default)]
struct DiscordRateLimitLog(Arc<parking_lot::Mutex<Vec<String>>>);

impl tracing::Subscriber for DiscordRateLimitLog {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        if event
            .fields()
            .any(|field| matches!(field.name(), "route_key" | "check"))
        {
            self.0.lock().push(format!("{event:?}"));
        }
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

#[tokio::test]
async fn fresh_login_during_discord_429_has_identity_and_retries_discovery() {
    use tracing::instrument::WithSubscriber as _;

    // A parallel test can register the shared warning callsite on an unscoped
    // thread and cache Interest::never. Run the capture in its own test process.
    const CAPTURE_CHILD: &str = "JMODGUARD_DISCORD_429_CAPTURE_CHILD";
    if std::env::var_os(CAPTURE_CHILD).is_none() {
        let (_, module) = module_path!().split_once("::").unwrap();
        let test =
            format!("{module}::fresh_login_during_discord_429_has_identity_and_retries_discovery");
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &test])
            .env(CAPTURE_CHILD, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed;"),
            "{test}: {}\n{stdout}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    let mut f = Fixture::new(false).await;
    f.enroll(10).await;
    *f.discord.retry_after.lock() = "120".into();
    *f.discord.body_retry_after.lock() = Some(119.25);
    set_flag(&f.discord.rate_limited, true);

    let logs = DiscordRateLimitLog::default();
    f.app.oauth.freeze_test_time();
    let ((status, me), (again, _)) = async {
        login_without_cached_discord_data(&mut f).await;
        let first = f.request("POST", "/api/me", "").await;
        let second = f.request("POST", "/api/me", "").await;
        (first, second)
    }
    .with_subscriber(logs.clone())
    .await;
    assert_eq!(status, StatusCode::OK, "{me}");
    assert_eq!(again, StatusCode::OK);
    assert_eq!(me["user"]["username"], "live-profile");
    assert_eq!(me["guilds"], json!([]));
    assert_eq!(me["role_discovery_incomplete"], true);
    assert!(f.app.guild_cache.is_empty());
    assert_eq!(f.discord.calls.load(Ordering::SeqCst), 1);
    assert_eq!(f.discord.me_calls.load(Ordering::SeqCst), 1);
    let records = logs.0.lock().clone();
    // The second `/api/me` repeats the same unfinished check quietly.
    assert_eq!(records.len(), 2, "{records:?}");
    for field in ["user_id: 42", "check: ServerList", "reason: RateLimited"] {
        assert!(records[1].contains(field), "missing {field}: {records:?}");
    }
    let event = &records[0];
    for field in [
        r#"route_key: "/users/@me/guilds""#,
        "status: 429",
        r#"retry_after: Some("120")"#,
        "body_retry_after: Some(119.25)",
        r#"rate_limit_bucket: Some("fixture-bucket")"#,
        r#"rate_limit_scope: Some("user")"#,
        "rate_limit_global: None",
        "body_global: Some(false)",
        "global: false",
        r#"rate_limit_reset_after: Some("945")"#,
    ] {
        assert!(event.contains(field), "missing {field}: {event}");
    }
    for secret in [
        "PRIVATE_DISCORD_RESPONSE",
        "refreshed-token",
        "refreshed-refresh",
    ] {
        assert!(!event.contains(secret), "{event}");
    }

    let deadlines = super::discord_retry::load_deadlines(&f.app.db).unwrap();
    assert_eq!(deadlines.len(), 1, "{deadlines:?}");
    assert_eq!(deadlines["g:42"], oauth::TEST_RECEIVED_MS + 119_250);
    f.get_is("/api/guilds/10/config", 429).await;

    set_flag(&f.discord.rate_limited, false);
    clear_oauth_budget(&f);
    let me = f.me_ok().await;
    assert_eq!(me["role_discovery_incomplete"], false);
    assert_eq!(me["guilds"][0]["id"], "10");
    assert_eq!(f.calls(), 2);
}

#[tokio::test]
async fn restarted_api_preserves_scoped_discord_wait_and_displays_new_sessions() {
    for global in [false, true] {
        let mut f = Fixture::new(false).await;
        *f.discord.retry_after.lock() = "120".into();
        set_flag(&f.discord.rate_limited, true);
        set_flag(&f.discord.global_scope, global);
        login_without_cached_discord_data(&mut f).await;
        let deadlines = super::discord_retry::load_deadlines(&f.app.db).unwrap();
        let expected = if global { "global" } else { "g:42" };
        assert_eq!(
            deadlines.keys().map(String::as_str).collect::<Vec<_>>(),
            [expected]
        );

        let db = db::Db::open(&f.path, 2).unwrap();
        let mut restarted = ApiState::new((*f.app.cfg).clone(), db).unwrap();
        let oauth = Arc::get_mut(&mut Arc::get_mut(&mut restarted).unwrap().oauth).unwrap();
        oauth.guilds_endpoint = f.app.oauth.guilds_endpoint.clone();
        oauth.me_endpoint = f.app.oauth.me_endpoint.clone();
        assert!(restarted.guild_cache.is_empty());
        assert!(restarted.user_cache.is_empty());
        // Sessions are in-memory. Use a new test store with authenticated
        // records to exercise the first display read after state restoration.
        f.store = MemoryStore::default();
        f.router = router_with_store(Arc::clone(&restarted), f.store.clone());
        f.app = restarted;
        set_flag(&f.discord.rate_limited, false);
        for (id, token) in [(42u64, "refreshed-token"), (99, "other-user-token")] {
            f.cookie = f.session_cookie(id, Some(token), None).await;
            let me = f.me_ok().await;
            let limited = id == 42 || global;
            assert_eq!(me["role_discovery_incomplete"], limited);
            assert_eq!(me["guilds"].as_array().unwrap().is_empty(), limited);
            assert_eq!(me["user"]["id"], id.to_string());
        }
        assert_eq!(f.calls(), if global { 1 } else { 2 });
        assert_eq!(f.me_calls(), if global { 1 } else { 3 });
    }
}

#[tokio::test]
async fn review_blocker_recovery_rejects_late_save() {
    use tower_sessions::SessionStore as _;
    for definitive_refusal in [false, true] {
        for (method, route, body) in [
            ("GET", "/api/service-upgrade", ""),
            (
                "POST",
                "/api/service-upgrade/check",
                r#"{"channel":"invalid"}"#,
            ),
            (
                "POST",
                "/api/service-upgrade",
                r#"{"bot_digest":"","api_digest":"","confirmed":false}"#,
            ),
            ("POST", "/api/service-upgrade/cancel", r#"{"id":""}"#),
        ] {
            let f = Fixture::new(true).await;
            let id = f.session_id();
            let (finish, response) = delayed_session_save(&f).await;
            if definitive_refusal {
                f.app.guild_cache.clear();
                set_flag(&f.discord.still_unauthorized, true);
                set_flag(&f.discord.refresh_failed, true);
                f.req_err("POST", "/api/me", "", 401, "auth_lost").await;
                let SessionLifecycle::Retired { since } =
                    refresh_state(&f).await.lock().await.lifecycle
                else {
                    panic!("permanent refusal must retire the coordinator");
                };
                allow_coordinator_sweep(&f.app);
                f.app.sweep_auth_sessions(since + AUTH_SESSION_DEAD_TTL);
            } else {
                f.owner_post("/logout", "").await;
            }
            assert!(f.store.load(&id).await.unwrap().is_none());
            assert!(f.app.auth_sessions.is_empty());
            finish.notify_one();
            response.await.unwrap();
            assert!(f.store.load(&id).await.unwrap().is_some());
            let calls = (f.calls(), f.token_calls(), f.me_calls());
            f.owner_err(method, route, body, 401, "auth_lost").await;
            assert!(f.store.load(&id).await.unwrap().is_none());
            assert!(f.app.auth_sessions.is_empty());
            assert_eq!(calls, (f.calls(), f.token_calls(), f.me_calls()));
        }
    }
}

#[tokio::test]
async fn review_blocker_oauth_rotation_rejects_late_save() {
    use tower_sessions::SessionStore as _;
    let f = Fixture::new(true).await;
    let id = f.session_id();
    let (finish, response) = delayed_session_save(&f).await;
    let callback = oauth_callback_request(&f, &f.cookie).await;
    assert_eq!(callback.status(), StatusCode::SEE_OTHER);
    let new_cookie = callback
        .headers()
        .get_all("set-cookie")
        .iter()
        .filter_map(|header| header.to_str().ok())
        .find(|cookie| cookie.starts_with(SESSION_COOKIE_NAME))
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    assert_ne!(new_cookie, f.cookie);
    assert!(f.app.retired_auth_sessions.contains_key(&id));
    assert!(f.store.load(&id).await.unwrap().is_none());
    finish.notify_one();
    response.await.unwrap();
    assert!(f.store.load(&id).await.unwrap().is_some());
    let calls = f.calls();
    f.req_err("POST", "/api/me", "", 401, "auth_lost").await;
    assert!(f.store.load(&id).await.unwrap().is_none());
    let new_id = new_cookie.split_once('=').unwrap().1.parse().unwrap();
    assert!(!f.app.auth_sessions.contains_key(&id));
    assert_eq!(f.app.auth_sessions.len(), 1);
    assert!(f.app.auth_sessions.contains_key(&new_id));
    assert_eq!(f.calls(), calls);
    let current = Session::new(Some(new_id), Arc::new(f.store.clone()), None);
    require_auth_fresh(&f.app, &current).await.ok().unwrap();
}

#[tokio::test]
async fn review_blocker_logout_and_oauth_rotation_ignore_unknown_cookies() {
    use tower_sessions::SessionStore as _;
    let mut f = Fixture::new(true).await;
    let real_cookie = f.cookie.clone();
    let real_id = f.session_id();
    for _ in 0..8 {
        let id = tower_sessions::session::Id::default();
        assert!(f.store.load(&id).await.unwrap().is_none());
        f.cookie = format!("{SESSION_COOKIE_NAME}={id}");
        f.owner_post("/logout", "").await;
        assert!(
            f.app.retired_auth_sessions.is_empty(),
            "unknown cookie allocated a tombstone"
        );
    }
    // A persisted identity without a coordinator must still be fenced.
    f.cookie = real_cookie;
    assert!(f.app.auth_sessions.is_empty());
    f.owner_post("/logout", "").await;
    assert!(f.app.retired_auth_sessions.contains_key(&real_id));
    assert!(f.store.load(&real_id).await.unwrap().is_none());
    // A coordinator also proves ownership if its store row has disappeared.
    let g = Fixture::new(true).await;
    let id = g.session_id();
    let session = Session::new(Some(id), Arc::new(g.store.clone()), None);
    require_auth_fresh(&g.app, &session).await.ok().unwrap();
    g.store.delete(&id).await.unwrap();
    g.owner_post("/logout", "").await;
    assert!(g.app.retired_auth_sessions.contains_key(&id));
    assert!(g.app.auth_sessions.is_empty());
    // Unknown OAuth rotation cookies also must not allocate tombstones.
    let h = Fixture::new(true).await;
    for _ in 0..2 {
        let id = tower_sessions::session::Id::default();
        let response = oauth_callback_request(&h, &format!("{SESSION_COOKIE_NAME}={id}")).await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert!(
            h.app.retired_auth_sessions.is_empty(),
            "unknown OAuth cookie allocated a tombstone"
        );
        assert!(
            response
                .headers()
                .get_all("set-cookie")
                .iter()
                .any(|header| header.to_str().unwrap().starts_with(SESSION_COOKIE_NAME))
        );
    }
}

#[tokio::test]
async fn tombstone_margin_rejects_unseen_late_save_past_inactivity() {
    use tower_sessions::SessionStore as _;
    // Both owner-only recovery and Discord-backed authentication must fail.
    for route in ["/api/service-upgrade", "/api/me"] {
        let f = Fixture::new(true).await;
        let id = f.session_id();
        let (finish, response) = delayed_session_save(&f).await;
        f.owner_post("/logout", "").await;
        assert!(f.store.load(&id).await.unwrap().is_none());
        let retirement = tower_sessions::cookie::time::OffsetDateTime::now_utc();
        finish.notify_one();
        response.await.unwrap();
        let mut revived = f.store.load(&id).await.unwrap().unwrap();
        assert!(
            revived.expiry_date >= retirement + CookieDuration::seconds(SESSION_INACTIVITY_SECS)
        );
        // Sweep seven days + one second after retirement without subtracting
        // days from the host clock. Model the matching store lifetime with 119
        // seconds left from a response saved two minutes after retirement.
        // No request observes the restored row before the production sweep.
        let retired_at = *f.app.retired_auth_sessions.get(&id).unwrap();
        let after_inactivity =
            retired_at + AUTH_SESSION_IDLE_TTL + std::time::Duration::from_secs(1);
        revived.expiry_date =
            tower_sessions::cookie::time::OffsetDateTime::now_utc() + CookieDuration::seconds(119);
        f.store.save(&revived).await.unwrap();
        allow_coordinator_sweep(&f.app);
        f.app.sweep_auth_sessions(after_inactivity);
        let calls = (
            f.discord.calls.load(Ordering::SeqCst),
            f.discord.token_calls.load(Ordering::SeqCst),
            f.discord.me_calls.load(Ordering::SeqCst),
        );
        let (status, body) = f.request("GET", route, "").await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "late-saved identity became authoritative: {body}"
        );
        assert_eq!(body["code"], "auth_lost");
        assert!(f.store.load(&id).await.unwrap().is_none());
        assert!(f.app.auth_sessions.is_empty());
        assert_eq!(
            calls,
            (
                f.discord.calls.load(Ordering::SeqCst),
                f.discord.token_calls.load(Ordering::SeqCst),
                f.discord.me_calls.load(Ordering::SeqCst)
            )
        );

        // After eight days and the row's own expiry, cleanup leaves an unknown
        // ID. MemoryStore itself filters expired records on load.
        revived.expiry_date =
            tower_sessions::cookie::time::OffsetDateTime::now_utc() - CookieDuration::seconds(1);
        f.store.save(&revived).await.unwrap();
        allow_coordinator_sweep(&f.app);
        f.app.sweep_auth_sessions(
            retired_at + AUTH_SESSION_TOMBSTONE_TTL + std::time::Duration::from_secs(1),
        );
        assert!(!f.app.retired_auth_sessions.contains_key(&id));
        assert!(f.store.load(&id).await.unwrap().is_none());
        let (status, body) = f.request("GET", "/api/service-upgrade", "").await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["error"], "sign in to manage service upgrades");
        let unknown = Session::new(Some(id), Arc::new(f.store.clone()), None);
        let failure = session_owner(&f.app, &unknown).await.err().unwrap();
        assert_eq!(failure.0.to_string(), "not authenticated");
        assert!(body.get("code").is_none());
        assert!(f.app.auth_sessions.is_empty());
        assert_eq!(
            calls,
            (
                f.discord.calls.load(Ordering::SeqCst),
                f.discord.token_calls.load(Ordering::SeqCst),
                f.discord.me_calls.load(Ordering::SeqCst)
            )
        );
    }
}

#[tokio::test]
async fn known_bad_image_routes_require_current_page_and_live_permission() {
    let f = Fixture::enrolled(false, &[10]).await;
    let hash = "ab".repeat(32);
    let body = json!({"hash": hash, "note": null}).to_string();
    let old = f.enrollment(10).await;
    assert_ne!(
        f.request_token("POST", "/api/guilds/10/known-bad-images", &body, None)
            .await
            .0,
        StatusCode::OK
    );
    f.retire(10, 100).await;
    db::enroll_test_dashboard_guild(&f.app.db, 10, 101)
        .await
        .unwrap();
    let (status, error) = f
        .request_token(
            "POST",
            "/api/guilds/10/known-bad-images",
            &body,
            Some(&old.id),
        )
        .await;
    assert_ne!(status, StatusCode::OK);
    assert_eq!(error["code"], "guild_enrollment_changed");
    assert!(
        db::load_config_parts(&f.app.db, 10)
            .await
            .unwrap()
            .known_bad_images
            .is_empty()
    );
    assert_ne!(
        f.request("POST", "/api/guilds/0/known-bad-images", &body)
            .await
            .0,
        StatusCode::OK
    );
    expire_auth_cache(&f.app, GUILD_AUTH_CACHE_TTL).await;
    f.discord.guilds.lock().clear();
    for (method, path, payload) in [
        (
            "POST",
            "/api/guilds/10/known-bad-images".to_owned(),
            body.as_str(),
        ),
        (
            "DELETE",
            format!("/api/guilds/10/known-bad-images/{hash}"),
            "",
        ),
    ] {
        assert_ne!(f.request(method, &path, payload).await.0, StatusCode::OK);
    }
}

#[tokio::test]
async fn known_bad_image_http_omits_stale_patch_after_writer_recovers_a_lost_reply() {
    use parking_lot::Mutex;
    use tokio::net::TcpListener;

    for captured_save in [true, false] {
        let mut f = Fixture::enrolled(false, &[10]).await;
        let writer = f.app.db.clone();
        let enrollment = f.enrollment(10).await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        f.use_writer_link(listener.local_addr().unwrap());
        let peer = tokio::spawn(async move {
            let nonces = Mutex::new(jmodguard::control::NonceWindow::new());
            let (first, op, actor, id) = open_control_op(&listener, &nonces).await;
            assert_eq!(actor, 42);
            let db::ControlOp::AddKnownBadImage { scope, hash, .. } = &op else {
                panic!("expected the original image add, got {op:?}");
            };
            let remove = db::ControlOp::RemoveKnownBadImage {
                scope: scope.clone(),
                hash: hash.clone(),
            };
            let reply = db::apply_control(&writer, None, op, None).await.unwrap();
            assert!(matches!(&reply, db::ControlReply::Saved { body }
                if body["changed"] == true && body["config_patch"]["kind"] == "known_bad_images"));
            // Another moderator's write lands while the original reply is lost.
            let removed = db::apply_control(&writer, None, remove, None)
                .await
                .unwrap();
            assert!(matches!(removed, db::ControlReply::Saved { .. }));
            drop(first);
            let (mut lookup, op, actor, lookup_id) = open_control_op(&listener, &nonces).await;
            assert_eq!(actor, 42);
            assert!(matches!(op, db::ControlOp::LookupResult));
            assert_eq!(lookup_id, id);
            write_control_reply(&mut lookup, &reply).await;
        });

        let path = "/api/guilds/10/known-bad-images";
        let image = json!({"hash": "ab".repeat(32)});
        let saved = if captured_save {
            f.save_ok(
                "POST",
                path,
                &image,
                (&"1".repeat(64), false),
                &enrollment.id,
            )
            .await
        } else {
            f.json_ok("POST", path, &image).await
        };
        peer.await.unwrap();
        let current = f.post_ok("/api/guilds/10/config", "").await;
        assert!(current["known_bad_images"].as_array().unwrap().is_empty());
        assert_eq!(saved, json!({"ok": true, "changed": true}));
    }
}

#[tokio::test]
async fn known_bad_image_http_add_list_remove_accepts_only_safe_metadata() {
    let f = Fixture::enrolled(false, &[10]).await;
    let hash = "ab".repeat(32);
    let before = f.post_ok("/api/guilds/10/config", "").await;
    let saved = f
        .json_ok(
            "POST",
            "/api/guilds/10/known-bad-images",
            &json!({"hash": hash.to_uppercase(), "note": "confirmed spam"}),
        )
        .await;
    assert_eq!(saved["changed"], true);
    let config = f.post_ok("/api/guilds/10/config", "").await;
    let rows = config["known_bad_images"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["hash"], hash);
    assert_eq!(rows[0]["actor"], "unknown");
    assert_eq!(rows[0]["added_via"], "webui");
    assert_eq!(rows[0].as_object().unwrap().len(), 5);
    assert_eq!(
        saved["config_patch"],
        json!({
            "kind": "known_bad_images", "operation": "add", "value": rows[0],
            "previous_revision": before["config_revision"], "revision": config["config_revision"]
        })
    );
    assert_ne!(before["config_revision"], config["config_revision"]);
    for invalid in [
        json!({"hash": "unknown"}),
        json!({"note": "missing digest"}),
        json!({"hash": hash, "payload": "unsupported"}),
    ] {
        assert_ne!(
            f.request(
                "POST",
                "/api/guilds/10/known-bad-images",
                &invalid.to_string()
            )
            .await
            .0,
            StatusCode::OK
        );
    }
    let saved = f
        .json_ok(
            "POST",
            "/api/guilds/10/known-bad-images",
            &json!({"hash": hash.to_uppercase(), "note": "a different note"}),
        )
        .await;
    assert_eq!(saved["changed"], false);
    assert_eq!(saved["config_patch"]["value"], rows[0]);
    assert_eq!(
        saved["config_patch"]["previous_revision"],
        config["config_revision"]
    );
    assert_eq!(saved["config_patch"]["revision"], config["config_revision"]);

    let removed = f
        .del_ok(
            &format!("/api/guilds/10/known-bad-images/{}", hash.to_uppercase()),
            "",
        )
        .await;
    let after = f.post_ok("/api/guilds/10/config", "").await;
    assert!(after["known_bad_images"].as_array().unwrap().is_empty());
    assert_eq!(
        removed["config_patch"],
        json!({
            "kind": "known_bad_images", "operation": "delete", "value": hash,
            "previous_revision": config["config_revision"], "revision": after["config_revision"]
        })
    );
}

#[tokio::test]
async fn known_bad_image_delete_rate_limit_leaves_row_intact() {
    let f = Fixture::enrolled(false, &[10]).await;
    let hash = "ab".repeat(32);
    f.json_ok(
        "POST",
        "/api/guilds/10/known-bad-images",
        &json!({"hash": hash, "note": null}),
    )
    .await;
    expire_auth_cache(&f.app, GUILD_AUTH_MAX_STALE).await;
    set_flag(&f.discord.rate_limited, true);
    f.req_err(
        "DELETE",
        &format!("/api/guilds/10/known-bad-images/{hash}"),
        "",
        429,
        "discord_rate_limited",
    )
    .await;
    assert_eq!(
        db::load_config_parts(&f.app.db, 10)
            .await
            .unwrap()
            .known_bad_images
            .len(),
        1
    );
}

#[tokio::test]
async fn case_list_summary_pages_preserve_cursor_and_private_fields() {
    use crate::db::guild_data::{CaseAction, CaseId, CaseOutcome};
    let f = Fixture::activated(false, &[10]).await;
    let (store, scope) = f.live(10).await;
    let mut expected = Vec::new();
    for n in 1..=51 {
        let id = record_case_seq(
            &store,
            &scope,
            n,
            CaseAction::Ban,
            CaseOutcome::Succeeded,
            (i64::MAX, Some(42)),
            (n, Some("private reason")),
        )
        .await;
        expected.push(id.as_str().to_owned());
    }
    expected.reverse();
    let list_url = "/api/guilds/10/cases?sort=date&dir=desc";
    let first = f.post_ok(&format!("{list_url}&limit=50"), "").await;
    assert_eq!(first["cases"], json!(expected[..50]));
    assert_eq!(first["summaries"].as_object().unwrap().len(), 50);
    for (n, id) in expected[..50].iter().enumerate() {
        assert_eq!(
            first["summaries"][id],
            json!({
                "action": "ban", "outcome": "succeeded", "subject_id": i64::MAX.to_string(),
                "actor_id": "42", "source_kind": "discord_audit", "occurred_at_ms": 51 - n
            })
        );
    }
    for limit in [0, 1, 100, u32::MAX] {
        let page = f
            .post_ok(&format!("{list_url}&limit={limit}&removed=false"), "")
            .await;
        let count = if limit <= 1 { 1 } else { 51 };
        assert_eq!(page["cases"], json!(expected[..count]));
        assert_eq!(page["summaries"].as_object().unwrap().len(), count);
    }
    store
        .remove_case(
            scope.clone(),
            CaseId::try_from(expected[49].clone()).unwrap(),
        )
        .await
        .unwrap();
    for (id, occurred_at_ms) in [(52, 100), (53, 1)] {
        record_case_seq(
            &store,
            &scope,
            id,
            CaseAction::Ban,
            CaseOutcome::Succeeded,
            (i64::MAX, Some(42)),
            (occurred_at_ms, None),
        )
        .await;
    }
    let cursor = first["next_cursor"].as_str().unwrap();
    let next = f
        .post_ok(&format!("{list_url}&after={cursor}&limit=50"), "")
        .await;
    assert_eq!(next["cases"], json!([format!("{:032x}", 53), expected[50]]));
    assert!(next["next_cursor"].is_null());
}

#[tokio::test]
async fn case_history_pages_use_one_history_snapshot() {
    use crate::db::guild_data::{
        CaseAction, CaseHistoryBody, CaseHistoryData, CaseId, CaseOutcome,
    };

    let probe = Arc::new(db::StartupProbe::default());
    let _guard = db::enter_startup_probe(Some(probe.clone()));
    let f = Fixture::activated(false, &[10]).await;
    let (store, scope) = f.live(10).await;
    let case = CaseId::new();
    store
        .record_case(
            scope.clone(),
            case.clone(),
            test_case_data(
                1,
                CaseAction::Ban,
                CaseOutcome::Succeeded,
                42,
                None,
                1,
                None,
            ),
            crate::tenant::case_limits(),
        )
        .await
        .unwrap();

    let mut expected = Vec::new();
    for sequence in 1..=33 {
        let stamp = 34 - sequence;
        let id = CaseId::try_from(format!("{stamp:032x}")).unwrap();
        // Anonymous entries isolate history reads from the optional actor name lookup.
        let data = CaseHistoryData {
            actor_id: None,
            recorded_at_ms: stamp,
            actor_removed: false,
            body: CaseHistoryBody::Note {
                text: format!("Note {sequence}"),
            },
        };
        store
            .append_case_history(
                scope.clone(),
                case.clone(),
                id.clone(),
                data.clone(),
                crate::tenant::history_limits(),
            )
            .await
            .unwrap();
        expected.push(json!({
            "id": id.as_str(),
            "sequence": sequence.to_string(),
            "entry": data,
        }));
    }

    let url = format!("/api/guilds/10/cases/{}/history", case.as_str());
    let mut transactions = Vec::new();
    for (query, page) in [
        ("?after=33", &expected[..0]),
        ("?after=1&limit=1", &expected[1..2]),
        ("", &expected[..32]),
    ] {
        let before = probe.transactions();
        let response = f.get_ok(&format!("{url}{query}")).await;
        transactions.push(probe.transactions() - before);
        assert_eq!(response, json!({ "history": page, "names": {} }));
    }
    assert!(transactions[0] > 0);
    assert_eq!(transactions, [transactions[0]; 3]);

    assert!(store.remove_case(scope, case).await.unwrap());
    assert_eq!(f.get_ok(&url).await, json!({ "history": [], "names": {} }));
}

#[tokio::test]
async fn case_evidence_metadata_uses_one_select_for_each_live_list() {
    use crate::db::guild_data::{
        CaseAction, CaseId, CaseOutcome, EvidenceCapture, EvidenceLimits, EvidenceOrigin,
        EvidenceRequest,
    };

    let probe = Arc::new(db::StartupProbe::default());
    let _guard = db::enter_startup_probe(Some(probe.clone()));
    let f = Fixture::activated(false, &[10]).await;
    let enrollment = f.enrollment(10).await;
    let (store, scope) = f.live(10).await;
    let case = CaseId::new();
    store
        .record_case(
            scope.clone(),
            case.clone(),
            test_case_data(
                1,
                CaseAction::Ban,
                CaseOutcome::Succeeded,
                42,
                None,
                1,
                None,
            ),
            crate::tenant::case_limits(),
        )
        .await
        .unwrap();

    let limits = EvidenceLimits {
        max_items_per_case: 10,
        ..crate::tenant::evidence_limits()
    };
    let storage_id = CaseId::new();
    let url = format!("/api/guilds/10/cases/{}/evidence", case.as_str());
    let statement_count = || probe_statements(&probe, "guild db/guild_data/case_evidence:");
    let mut ids = (1..=10_u64).rev();
    let mut expected = Vec::new();
    let mut list_costs = Vec::new();
    for (additions, expected_count) in [(2, 0), (1, 1), (7, 8)] {
        for n in ids.by_ref().take(additions) {
            let id = CaseId::try_from(format!("{n:032x}")).unwrap();
            let bytes = n;
            let snowflake = 9_007_199_254_740_993_i64 + n as i64;
            let origin = EvidenceOrigin {
                channel_id: snowflake,
                message_id: snowflake + 20,
                attachment_id: snowflake + 40,
            };
            let sha256 = format!("{n:064x}");
            if n < 9 {
                // Insert order is descending, while the API lists ascending evidence IDs.
                expected.insert(
                    0,
                    json!({
                        "id": id.as_str(),
                        "bytes": bytes,
                        "sha256": sha256,
                        "channel_id": origin.channel_id.to_string(),
                        "message_id": origin.message_id.to_string(),
                        "attachment_id": origin.attachment_id.to_string(),
                    }),
                );
            }
            store
                .reserve_case_evidence(
                    scope.clone(),
                    case.clone(),
                    id.clone(),
                    EvidenceRequest {
                        storage_id: storage_id.clone(),
                        bytes,
                        origin,
                    },
                    limits,
                )
                .await
                .unwrap();
            let capture = match n {
                10 => continue,
                9 => EvidenceCapture::Discarded,
                _ => EvidenceCapture::Stored { bytes, sha256 },
            };
            store
                .settle_evidence_capture(scope.clone(), case.clone(), id, capture)
                .await
                .unwrap();
        }
        assert_eq!(expected.len(), expected_count);
        let before = statement_count();
        let body = f.post_ok(&url, "").await;
        list_costs.push(statement_count() - before);
        assert_eq!(body, json!({ "evidence": expected }));
    }
    let first = store
        .case_evidence_index(
            scope.clone(),
            case.clone(),
            EvidenceLimits {
                max_page_size: 1,
                ..limits
            },
        )
        .await
        .unwrap();
    assert_eq!(first.len(), 1);
    assert_eq!(
        first[0].job.id.as_str(),
        expected[0]["id"].as_str().unwrap()
    );

    assert!(store.remove_case(scope, case).await.unwrap());
    let before = statement_count();
    let body = f.post_ok(&url, "").await;
    let removed_cost = statement_count() - before;
    assert_eq!(body, json!({ "evidence": [] }));

    f.retire(10, 100).await;
    let replacement = db::enroll_test_dashboard_guild(&f.app.db, 10, 101)
        .await
        .unwrap();
    assert_ne!(replacement.id, enrollment.id);
    let before = statement_count();
    f.token_is("POST", &url, "", Some(&enrollment.id), 409)
        .await;
    assert_eq!(statement_count() - before, 0);

    // A removed parent runs the same snapshot and scope checks without the index SELECT.
    assert!(
        removed_cost > 0,
        "the probe observes the case evidence snapshot"
    );
    let evidence_selects: Vec<_> = list_costs.iter().map(|cost| cost - removed_cost).collect();
    assert_eq!(
        evidence_selects,
        [1, 1, 1],
        "one list SELECT for 0, 1 and 8 rows"
    );
}

#[tokio::test]
async fn case_reads_filter_the_list_and_name_known_members() {
    use crate::db::guild_data::{
        CaseAction, CaseData, CaseEvidence, CaseHistoryBody, CaseHistoryData, CaseId, CaseOutcome,
        TextEvidence,
    };
    let f = Fixture::activated(false, &[10]).await;
    let (store, scope) = f.live(10).await;
    store
        .initialize_member_directory(scope.clone(), 42, 1_000)
        .await
        .unwrap();
    // Snowflakes above 2^53 must reach the browser as exact strings.
    let subject = 9_007_199_254_740_993_i64;
    let moderator = 9_007_199_254_740_995_i64;
    let author = 9_007_199_254_740_997_i64;
    for (user_id, username, nickname) in [
        (subject, "spammer", Some("Spammy")),
        // An empty nickname falls back to the next stored name.
        (moderator, "kit.mod", Some("")),
        (author, "witness", None),
    ] {
        observe_test_member(
            &store,
            &scope,
            user_id,
            (Some(username), None, nickname),
            (900, 1_500),
        )
        .await;
    }
    let case = |n: i64, action: CaseAction, outcome: CaseOutcome, actor: Option<i64>| CaseData {
        evidence: CaseEvidence::Text(vec![TextEvidence {
            channel_id: 5,
            message_id: 6,
            author_id: author,
            occurred_at_ms: n,
            text: "excerpt".into(),
        }]),
        ..test_case_data(n, action, outcome, subject, actor, n, None)
    };
    let ban = CaseId::try_from(format!("{:032x}", 1)).unwrap();
    let kick = CaseId::try_from(format!("{:032x}", 2)).unwrap();
    let failed = CaseId::try_from(format!("{:032x}", 3)).unwrap();
    for (id, data) in [
        (
            &ban,
            case(1, CaseAction::Ban, CaseOutcome::Succeeded, Some(moderator)),
        ),
        (
            &kick,
            case(2, CaseAction::Kick, CaseOutcome::Succeeded, None),
        ),
        (
            &failed,
            case(3, CaseAction::Ban, CaseOutcome::Failed, Some(moderator)),
        ),
    ] {
        store
            .record_case(
                scope.clone(),
                id.clone(),
                data,
                crate::tenant::case_limits(),
            )
            .await
            .unwrap();
    }
    let list = |query: String| {
        let f = &f;
        async move {
            f.request("POST", &format!("/api/guilds/10/cases?{query}"), "")
                .await
        }
    };
    let all = f.post_ok("/api/guilds/10/cases?", "").await;
    assert_eq!(
        all["names"],
        json!({
            subject.to_string(): {"display_name": "Spammy", "username": "spammer"},
            moderator.to_string(): {"display_name": "kit.mod", "username": "kit.mod"},
        }),
        "subjects and moderators on the page only"
    );
    for (query, expected) in [
        ("action=ban".to_owned(), vec![&failed, &ban]),
        ("outcome=failed".to_owned(), vec![&failed]),
        ("action=ban&outcome=succeeded".to_owned(), vec![&ban]),
        (format!("subject={subject}"), vec![&failed, &kick, &ban]),
        (format!("actor={moderator}"), vec![&failed, &ban]),
        (format!("actor={author}"), vec![]),
        (
            format!("action=ban&actor={moderator}&limit=1"),
            vec![&failed],
        ),
        ("subject=&actor=".to_owned(), vec![&failed, &kick, &ban]),
    ] {
        let page = f
            .post_ok(
                &format!("/api/guilds/10/cases?{query}&sort=date&dir=desc"),
                "",
            )
            .await;
        let expected: Vec<&str> = expected.iter().map(|id| id.as_str()).collect();
        assert_eq!(page["cases"], json!(expected), "{query}");
    }
    for bad in [
        "action=purge",
        "outcome=maybe",
        "subject=abc",
        "actor=0",
        "removed=true&action=ban",
    ] {
        let (status, body) = list(bad.to_owned()).await;
        assert_ne!(status, StatusCode::OK, "{bad}: {body}");
    }
    let detail = f
        .post_ok(&format!("/api/guilds/10/cases/{}", ban.as_str()), "")
        .await;
    assert_eq!(
        detail["names"],
        json!({
            subject.to_string(): {"display_name": "Spammy", "username": "spammer"},
            moderator.to_string(): {"display_name": "kit.mod", "username": "kit.mod"},
            author.to_string(): {"display_name": "witness", "username": "witness"},
        }),
        "subject, moderator and evidence authors"
    );
    let note_url = format!("/api/guilds/10/cases/{}/history", kick.as_str());
    f.json_ok(
        "POST",
        &note_url,
        &json!({"entry_id": "b".repeat(32), "text": "checked"}),
    )
    .await;
    store
        .append_case_history(
            scope,
            kick,
            CaseId::new(),
            CaseHistoryData {
                actor_id: Some(moderator),
                recorded_at_ms: 1,
                actor_removed: false,
                body: CaseHistoryBody::Note {
                    text: "Confirmed".into(),
                },
            },
            crate::tenant::history_limits(),
        )
        .await
        .unwrap();
    let history = f.get_ok(&note_url).await;
    assert_eq!(history["history"].as_array().unwrap().len(), 2);
    assert_eq!(
        history["names"],
        json!({
            moderator.to_string(): { "display_name": "kit.mod", "username": "kit.mod" },
        }),
        "only the history actor with a known name is returned"
    );
}

#[tokio::test]
async fn bans_and_audit_log_open_the_directory_store_only_for_people_to_name() {
    let probe = Arc::new(db::StartupProbe::default());
    let _probe = db::enter_startup_probe(Some(Arc::clone(&probe)));
    let f = Fixture::activated(false, &[10]).await;
    let enrollment = f.enrollment(10).await;
    let (store, scope) = f.live(10).await;
    store
        .initialize_member_directory(scope.clone(), 42, 1_000)
        .await
        .unwrap();
    observe_test_member(&store, &scope, 7, (Some("seven"), None, None), (900, 1_500)).await;
    f.exec_batch(
        r#"INSERT INTO events (id, guild_id, event_type, user_id, actor_id, data, created_at) VALUES
                    (31, 10, 'system', NULL, NULL, '{}', '2026-01-02T00:00:00Z'),
                    (32, 10, 'member_ban', 7, NULL, '{}', '2026-01-03T00:00:00Z');"#,
    )
    .await;

    // No person to name: the core read still runs, but enrichment never
    // opens the directory store. A numeric subject needs no name search.
    for (path, rows, expected_rows) in [
        ("/api/guilds/10/bans", "bans", 0),
        ("/api/guilds/10/events?sort=date&subject=777", "events", 0),
        ("/api/guilds/10/events?sort=date&event=system", "events", 1),
    ] {
        let before = probe_statements(&probe, "guild ");
        let page = f.post_ok(path, "").await;
        assert_eq!(
            page[rows].as_array().unwrap().len(),
            expected_rows,
            "{path}"
        );
        assert_eq!(page["names"], json!({}), "{path}");
        assert_eq!(
            probe_statements(&probe, "guild ") - before,
            0,
            "{path} must not open the directory store for names"
        );
    }

    // People on the page: the live membership check and directory read still run.
    db::record_enrolled_ban(&f.app.db, Some(enrollment), 7, None, "spam")
        .await
        .unwrap();
    for (path, rows) in [
        ("/api/guilds/10/bans", "bans"),
        ("/api/guilds/10/events?sort=date&subject=7", "events"),
    ] {
        let membership = probe_statements(&probe, "guild db/guild_data/tenant_logs:");
        let directory = probe_statements(&probe, "guild db/guild_data/member_directory:");
        let page = f.post_ok(path, "").await;
        assert_eq!(page[rows].as_array().unwrap().len(), 1, "{path}");
        assert_eq!(
            page["names"],
            json!({"7": {"display_name": "seven", "username": "seven"}}),
            "{path}"
        );
        assert!(
            probe_statements(&probe, "guild db/guild_data/tenant_logs:") > membership,
            "{path} must check live membership"
        );
        assert!(
            probe_statements(&probe, "guild db/guild_data/member_directory:") > directory,
            "{path} must read directory names"
        );
    }
}

#[tokio::test]
async fn moderation_pages_name_people_from_empty_missing_and_mixed_directory_rows() {
    use crate::db::guild_data::{CaseAction, CaseOutcome};
    const NAMED: i64 = 101;
    const NO_NICK: i64 = 102;
    const USERNAME_ONLY: i64 = 103;
    const NO_USERNAME: i64 = 104;
    const NAMELESS: i64 = 105;
    const MISSING: i64 = 106;
    // Snowflakes above 2^53 must reach the browser as exact strings.
    const BIG: i64 = 9_007_199_254_740_993;
    let f = Fixture::activated(false, &[10]).await;
    let enrollment = f.enrollment(10).await;
    let (store, scope) = f.live(10).await;
    store
        .initialize_member_directory(scope.clone(), 42, 1_000)
        .await
        .unwrap();
    let rows = [
        (NAMED, Some(NO_NICK)),
        (USERNAME_ONLY, Some(NO_USERNAME)),
        (NAMELESS, Some(MISSING)),
        (BIG, None),
    ];
    for (n, (subject, actor)) in (1..).zip(rows) {
        record_case_seq(
            &store,
            &scope,
            n,
            CaseAction::Ban,
            CaseOutcome::Succeeded,
            (subject, actor),
            (n, None),
        )
        .await;
        db::record_enrolled_ban(&f.app.db, Some(enrollment.clone()), subject, actor, "spam")
            .await
            .unwrap();
        let actor = actor.map_or("NULL".to_owned(), |id| id.to_string());
        f.exec_batch(&format!(
                        "INSERT INTO events (id, guild_id, event_type, user_id, actor_id, data, created_at)
                         VALUES ({n}, 10, 'member_ban', {subject}, {actor}, '{{}}', '2026-01-02T00:00:00Z');"
                    )).await;
    }
    let pages = [
        "/api/guilds/10/cases",
        "/api/guilds/10/bans",
        // Without list controls the Audit Log keeps its legacy bare array.
        "/api/guilds/10/events?sort=date",
    ];
    // Pages without rows name nobody, and an empty directory names nobody on populated pages.
    for path in [
        "/api/guilds/10/cases?action=unban",
        "/api/guilds/10/bans?subject=nobody",
        "/api/guilds/10/events?subject=nobody",
    ]
    .into_iter()
    .chain(pages)
    {
        assert_eq!(f.post_ok(path, "").await["names"], json!({}), "{path}");
    }
    for (user_id, username, global_name, nickname) in [
        (NAMED, Some("named"), Some("Global"), Some("Nick")),
        (NO_NICK, Some("no.nick"), Some("Global Two"), Some("")),
        (USERNAME_ONLY, Some("only.user"), Some(""), None),
        (NO_USERNAME, Some(""), None, Some("Nick Four")),
        (NAMELESS, Some(""), Some(""), Some("")),
        (BIG, Some("big"), None, None),
    ] {
        observe_test_member(
            &store,
            &scope,
            user_id,
            (username, global_name, nickname),
            (900, 1_500),
        )
        .await;
    }
    // Nickname, then global name, then username; blank names are skipped,
    // a blank username is null, and nameless or unknown people are left out.
    let expected = json!({
        NAMED.to_string(): {"display_name": "Nick", "username": "named"},
        NO_NICK.to_string(): {"display_name": "Global Two", "username": "no.nick"},
        USERNAME_ONLY.to_string(): {"display_name": "only.user", "username": "only.user"},
        NO_USERNAME.to_string(): {"display_name": "Nick Four", "username": null},
        BIG.to_string(): {"display_name": "big", "username": "big"},
    });
    for path in pages {
        assert_eq!(f.post_ok(path, "").await["names"], expected, "{path}");
    }
}

#[tokio::test]
async fn members_sort_and_filter_before_paging() {
    const PATH: &str = "/api/guilds/10/members";
    const DAY: i64 = 1_767_312_000_000; // 2026-01-02 UTC
    const NEXT_DAY: i64 = DAY + 86_400_000;
    let f = Fixture::activated(false, &[10, 20]).await;
    let (store, scope) = f.live(10).await;
    store
        .initialize_member_directory(scope.clone(), 42, NEXT_DAY)
        .await
        .unwrap();
    for (id, username, global_name, nickname, joined_at_ms) in [
        (11, "aardvark", None, Some("Zulu"), NEXT_DAY),
        (12, "zebra", Some("Alpha"), Some(""), NEXT_DAY),
        (15, "alpha", Some(""), Some(""), DAY),
        (16, "alphabet", None, None, NEXT_DAY),
    ] {
        observe_test_member(
            &store,
            &scope,
            id,
            (Some(username), global_name, nickname),
            (joined_at_ms, NEXT_DAY + 1),
        )
        .await;
    }
    for id in [13, 14] {
        store
            .observe_ban(scope.clone(), id, NEXT_DAY)
            .await
            .unwrap();
    }
    store
        .observe_unban(scope.clone(), 14, NEXT_DAY + 1)
        .await
        .unwrap();

    let ids = |body: &Value| {
        body["members"]
            .as_array()
            .unwrap()
            .iter()
            .map(|member| member["user_id"].as_str().unwrap().parse::<i64>().unwrap())
            .collect::<Vec<_>>()
    };
    let default = f.get_ok(PATH).await;
    assert_eq!(ids(&default), [16, 12, 11, 15]);
    assert_eq!(default["members"][1]["display_name"], "Alpha");
    assert_eq!(default["members"][3]["display_name"], "alpha");

    for (sort, ascending) in [
        ("name", [13, 14, 12, 15, 16, 11]),
        ("user_id", [11, 12, 13, 14, 15, 16]),
        ("joined", [13, 14, 15, 11, 12, 16]),
        ("status", [11, 12, 15, 16, 13, 14]),
    ] {
        for dir in ["asc", "desc"] {
            let mut actual = Vec::new();
            let mut after = String::new();
            for page in 1..=ascending.len() {
                let path = format!("{PATH}?status=all&sort={sort}&dir={dir}&limit=1{after}");
                let body = f.post_ok(&path, "").await;
                let members = ids(&body);
                assert_eq!(members.len(), 1, "{sort} {dir} page {page}");
                actual.extend(members);
                if page == ascending.len() {
                    assert!(body["next_cursor"].is_null(), "{path}: {body}");
                } else {
                    after = format!("&after={}", body["next_cursor"].as_str().unwrap());
                }
            }
            let mut expected = ascending;
            if dir == "desc" {
                expected.reverse();
            }
            assert_eq!(actual, expected, "{sort} {dir}");
        }
    }

    let filters = "sort=name&dir=desc&status=current&q=+ALP+&from=2026-01-03&to=2026-01-03&limit=1&include_total=true";
    let first = f.post_ok(&format!("{PATH}?{filters}"), "").await;
    assert_eq!(ids(&first), [16]);
    assert_eq!(first["total"], 2);
    let after = first["next_cursor"].as_str().unwrap();
    let second = f
        .post_ok(&format!("{PATH}?{filters}&after={after}"), "")
        .await;
    assert_eq!(ids(&second), [12]);
    assert_eq!(second["total"], 2);
    assert!(second["next_cursor"].is_null());

    let equivalent = "sort=name&dir=desc&q=alp&joined_from=2026-01-03&joined_to=2026-01-03&limit=2";
    let second = f
        .get_ok(&format!("{PATH}?{equivalent}&after={after}"))
        .await;
    assert_eq!(ids(&second), [12]);
    assert!(second["total"].is_null());

    for (path, filters) in [
        (PATH, "status=all&q=alp&from=2026-01-03&to=2026-01-03"),
        (PATH, "q=zebra&from=2026-01-03&to=2026-01-03"),
        (PATH, "q=alp&from=2026-01-02&to=2026-01-03"),
        (PATH, "q=alp&from=2026-01-03&to=2026-01-04"),
        (
            "/api/guilds/20/members",
            "q=alp&from=2026-01-03&to=2026-01-03",
        ),
    ] {
        let uri = format!("{path}?sort=name&dir=desc&{filters}&after={after}");
        let body = f.get_is(&uri, 400).await;
        assert_eq!(
            body["error"], "list cursor does not match the guild or filters",
            "{uri}"
        );
    }

    let body = f.get_is(&format!("{PATH}?status=unknown"), 400).await;
    assert!(
        body["error"]
            .as_str()
            .is_some_and(|error| error.contains("status")),
        "{body}"
    );
    for (query, expected) in [
        ("sort=name&dir=desc&status=previously_banned", vec![14]),
        (
            "sort=joined_oldest&joined_from=2026-01-03&joined_to=2026-01-03",
            vec![11, 12, 16],
        ),
        ("sort=joined_newest", vec![16, 12, 11, 15]),
        ("sort=joined", vec![16, 12, 11, 15]),
        ("sort=name", vec![12, 15, 16, 11]),
        ("sort=user_id", vec![11, 12, 15, 16]),
        ("sort=status&status=all", vec![11, 12, 15, 16, 13, 14]),
        ("sort=user_id&dir=desc&q=%3C%40%2111%3E", vec![11]),
    ] {
        let body = f.get_ok(&format!("{PATH}?{query}")).await;
        assert_eq!(ids(&body), expected, "{query}");
    }
    for query in [
        "sort=missing".to_owned(),
        "dir=sideways".to_owned(),
        "after=broken".to_owned(),
        "sort=joined_newest&after=1767398400000:12".to_owned(),
        format!("sort=name&dir=asc&after={after}"),
        format!("sort=joined&dir=desc&after={after}"),
    ] {
        f.post_is(&format!("{PATH}?{query}"), "", 400).await;
    }
}

// The Ban user dialog's member picker sends exactly this read (#664).
#[tokio::test]
async fn member_picker_search_matches_current_member_names_ignoring_case() {
    let f = Fixture::activated(false, &[10]).await;
    let (store, scope) = f.live(10).await;
    store
        .initialize_member_directory(scope.clone(), 42, 1_000)
        .await
        .unwrap();
    for (id, username, global_name, nickname) in [
        (11, "jatmn", None, None),
        (12, "someone", Some("Jatmn Global"), None),
        (13, "other", None, Some("JATMN nick")),
        (14, "unrelated", Some("Nobody"), None),
    ] {
        observe_test_member(
            &store,
            &scope,
            id,
            (Some(username), global_name, nickname),
            (1_000 + id, 2_000),
        )
        .await;
    }
    // Banned and not in the server: not offered as a current member.
    store.observe_ban(scope.clone(), 15, 2_000).await.unwrap();

    let search = |q: &str| format!("/api/guilds/10/members?q={q}&limit=8&status=current");
    let ids = |body: &Value| {
        let mut ids = body["members"]
            .as_array()
            .unwrap()
            .iter()
            .map(|member| member["user_id"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        ids.sort();
        ids
    };
    for q in ["jatmn", "JaTmN", "jat"] {
        assert_eq!(
            ids(&f.post_ok(&search(q), "").await),
            ["11", "12", "13"],
            "{q}"
        );
    }
    let body = f.post_ok(&search("jatmn%20nick"), "").await;
    assert_eq!(ids(&body), ["13"]);
    assert_eq!(body["members"][0]["display_name"], "JATMN nick");
    assert_eq!(ids(&f.post_ok(&search("nobody"), "").await), ["14"]);
    assert_eq!(
        ids(&f.post_ok(&search("15"), "").await),
        Vec::<String>::new()
    );
}

#[tokio::test]
async fn case_list_orders_and_filters_are_applied_before_paging() {
    use crate::db::guild_data::{CaseAction as Action, CaseOutcome as Outcome};
    let f = Fixture::activated(false, &[10]).await;
    let (store, scope) = f.live(10).await;
    const DAY: i64 = 1_767_312_000_000; // 2026-01-02 UTC
    const NEXT_DAY: i64 = DAY + 86_400_000;
    for (id, time, action, subject, actor, outcome, reason) in [
        (
            1,
            NEXT_DAY,
            Action::Ban,
            10,
            Some(10),
            Outcome::Failed,
            "reviewXY",
        ),
        (
            2,
            DAY + 5,
            Action::Warning,
            2,
            None,
            Outcome::Succeeded,
            "Review%_ first",
        ),
        (
            3,
            DAY + 5,
            Action::Kick,
            2,
            Some(2),
            Outcome::Failed,
            "Review%_ failed",
        ),
        (
            4,
            NEXT_DAY,
            Action::Kick,
            10,
            Some(2),
            Outcome::Succeeded,
            "Review%_ following day",
        ),
        (
            5,
            DAY,
            Action::Ban,
            2,
            None,
            Outcome::Succeeded,
            "REVIEW%_ at midnight",
        ),
        (
            6,
            DAY + 6,
            Action::Timeout,
            3,
            Some(10),
            Outcome::Attempted,
            "ReviewXX",
        ),
    ] {
        record_case_seq(
            &store,
            &scope,
            id,
            action,
            outcome,
            (subject, actor),
            (time, Some(reason)),
        )
        .await;
    }

    let expect_ids = |ids: &[i64]| {
        json!(
            ids.iter()
                .map(|id| format!("{id:032x}"))
                .collect::<Vec<_>>()
        )
    };

    // Legacy clients start without sort or a cursor and page by the last visible ID.
    let expected = [1, 2, 3, 4, 5, 6];
    let page_size = 2;
    let mut seen = Vec::new();
    let mut after = String::new();
    for _ in 0..=expected.len().div_ceil(page_size) {
        let page = f
            .post_ok(
                &format!("/api/guilds/10/cases?limit={page_size}{after}"),
                "",
            )
            .await;
        let ids = page["cases"].as_array().unwrap();
        seen.extend_from_slice(ids);
        if ids.len() < page_size {
            break;
        }
        after = format!("&after={}", ids.last().unwrap().as_str().unwrap());
    }
    assert_eq!(json!(seen), expect_ids(&expected));

    for (sort, ascending) in [
        ("date", [5, 2, 3, 6, 1, 4]),
        ("case", [1, 2, 3, 4, 5, 6]),
        ("action", [1, 5, 3, 4, 6, 2]),
        ("subject", [2, 3, 5, 6, 1, 4]),
        ("actor", [2, 5, 3, 4, 1, 6]),
        ("outcome", [6, 1, 3, 2, 4, 5]),
    ] {
        for dir in ["asc", "desc"] {
            let mut expected = ascending;
            if dir == "desc" {
                expected.reverse();
            }
            let mut after = String::new();
            for (index, ids) in expected.chunks(2).enumerate() {
                let page = f
                    .post_ok(
                        &format!("/api/guilds/10/cases?sort={sort}&dir={dir}&limit=2{after}"),
                        "",
                    )
                    .await;
                assert_eq!(page["cases"], expect_ids(ids), "{sort} {dir} page {index}");
                if index == 2 {
                    assert!(
                        page["next_cursor"].is_null(),
                        "exact-sized final page must end"
                    );
                } else {
                    after = format!("&after={}", page["next_cursor"].as_str().unwrap());
                }
            }
        }
    }

    let filters = "sort=action&dir=desc&subject=2&status=succeeded&q=review%25_&from=2026-01-02&to=2026-01-02&limit=1&include_total=true";
    let filtered = f
        .post_ok(&format!("/api/guilds/10/cases?{filters}"), "")
        .await;
    assert_eq!(filtered["cases"], expect_ids(&[2]));
    assert_eq!(filtered["total"], 2);
    let cursor = filtered["next_cursor"].as_str().unwrap();
    let next = f
        .post_ok(
            &format!("/api/guilds/10/cases?{filters}&after={cursor}"),
            "",
        )
        .await;
    assert_eq!(next["cases"], expect_ids(&[5]));
    assert_eq!(next["total"], 2);
    assert!(next["next_cursor"].is_null());

    let normalized = "sort=action&dir=desc&subject=02&outcome=succeeded&q=+REVIEW%25_+&from=2026-01-02&to=2026-01-02&limit=2";
    let next = f
        .post_ok(
            &format!("/api/guilds/10/cases?{normalized}&after={cursor}"),
            "",
        )
        .await;
    assert_eq!(next["cases"], expect_ids(&[5]));
    assert!(cursor.len() <= 4096);
    for changed in [
        filters.replace("subject=2", "subject=3"),
        filters.replace("status=succeeded", "status=failed"),
        filters.replace("q=review%25_", "q=review"),
        filters.replace("from=2026-01-02", "from=2026-01-01"),
        filters.replace("to=2026-01-02", "to=2026-01-03"),
        format!("{filters}&action=ban"),
        format!("{filters}&actor=10"),
    ] {
        let body = f
            .post_is(
                &format!("/api/guilds/10/cases?{changed}&after={cursor}"),
                "",
                400,
            )
            .await;
        assert_eq!(
            body["error"],
            "list cursor does not match the guild or filters"
        );
    }
    f.enroll_and_activate(20).await;
    let body = f
        .get_is(
            &format!("/api/guilds/20/cases?{filters}&after={cursor}"),
            400,
        )
        .await;
    assert_eq!(
        body["error"],
        "list cursor does not match the guild or filters"
    );

    // The old client sent the last visible ID and expected an ascending ID seek.
    let legacy = f
        .post_ok(
            &format!("/api/guilds/10/cases?after={:032x}&limit=1", 2),
            "",
        )
        .await;
    assert_eq!(legacy["cases"], expect_ids(&[3]));
    let legacy_cursor = legacy["next_cursor"].as_str().unwrap();
    assert_ne!(legacy_cursor, format!("{:032x}", 3));
    let next = f
        .post_ok(
            &format!("/api/guilds/10/cases?after={legacy_cursor}&limit=3"),
            "",
        )
        .await;
    assert_eq!(next["cases"], expect_ids(&[4, 5, 6]));
    assert!(next["next_cursor"].is_null());
    f.post_is(
        &format!("/api/guilds/10/cases?sort=date&dir=desc&after={legacy_cursor}"),
        "",
        400,
    )
    .await;

    assert_eq!(
        f.post_ok("/api/guilds/10/cases?q=review%25_&sort=case&dir=asc", "")
            .await["cases"],
        expect_ids(&[2, 3, 4, 5])
    );
    assert_eq!(
        f.post_ok("/api/guilds/10/cases?from=2026-01-02&to=2026-01-02", "")
            .await["cases"],
        expect_ids(&[2, 3, 5, 6])
    );
    for query in [
        "sort=reason".into(),
        "dir=sideways".into(),
        "after=broken".into(),
        "after=".into(),
        "from=2026-01-03&to=2026-01-02".into(),
        "removed=true&sort=date".into(),
        "removed=true&q=reason".into(),
        format!("sort=date&dir=desc&after={:032x}", 3),
        format!("sort=action&dir=asc&after={cursor}"),
        format!("sort=date&dir=desc&after={cursor}"),
    ] {
        f.post_is(&format!("/api/guilds/10/cases?{query}"), "", 400)
            .await;
    }
}

#[tokio::test]
async fn dashboard_lists_bound_each_page_and_follow_cursors_through_all_matches() {
    use db::guild_data::{CaseAction, CaseOutcome};

    const ROWS: i64 = 1_037;
    const CAP: usize = 250;
    let f = Fixture::activated(false, &[10]).await;
    let (store, scope) = f.live(10).await;
    for id in 1..=ROWS {
        record_case_seq(
            &store,
            &scope,
            id,
            CaseAction::Ban,
            CaseOutcome::Succeeded,
            (id, None),
            (10, Some("fixture")),
        )
        .await;
        observe_test_member(&store, &scope, id, (Some("fixture"), None, None), (10, 20)).await;
        db::record_ban(&f.app.db, 10, id, None, "fixture")
            .await
            .unwrap();
    }

    for (list, sort) in [("cases", "date"), ("bans", "id"), ("members", "joined")] {
        let route = format!("/api/guilds/10/{list}?sort={sort}&dir=asc&q=fixture");
        let metadata = if list == "bans" {
            ""
        } else {
            "&include_total=true"
        };
        let expected = (1..=ROWS)
            .map(|id| {
                if list == "cases" {
                    format!("{id:032x}")
                } else {
                    id.to_string()
                }
            })
            .collect::<Vec<_>>();
        let ids = |body: &Value| {
            body[list]
                .as_array()
                .unwrap()
                .iter()
                .map(|row| {
                    row.as_str()
                        .or_else(|| row["user_id"].as_str())
                        .unwrap()
                        .to_owned()
                })
                .collect::<Vec<_>>()
        };
        for limit in [50, 100, CAP, 500, 1_000, 5_000] {
            let page = f
                .post_ok(&format!("{route}&limit={limit}{metadata}"), "")
                .await;
            assert_eq!(page["total"], ROWS, "{list}");
            assert_eq!(ids(&page), expected[..limit.min(CAP)], "{list}");
            assert!(page["next_cursor"].is_string(), "{list}");
        }
        let mut cursor = String::new();
        for (index, batch) in expected.chunks(CAP).enumerate() {
            let options = if index == 0 {
                metadata
            } else if list == "bans" {
                "&skip_metadata=true"
            } else {
                ""
            };
            let page = f
                .post_ok(&format!("{route}&limit={CAP}{options}{cursor}"), "")
                .await;
            assert_eq!(ids(&page), batch, "{list} batch {index}");
            if index == 0 {
                assert_eq!(page["total"], ROWS, "{list}");
            } else {
                assert!(page["total"].is_null(), "{list}");
            }
            if batch.len() == CAP {
                cursor = format!("&after={}", page["next_cursor"].as_str().unwrap());
            } else {
                assert!(page["next_cursor"].is_null(), "{list}");
            }
        }
    }
}

#[tokio::test]
async fn removed_case_list_checks_for_a_row_past_the_maximum_page() {
    use crate::db::guild_data::{CaseAction, CaseOutcome};
    let f = Fixture::activated(false, &[10]).await;
    let mut admin = managed_guild(10);
    admin.owner = true;
    f.set_guilds(vec![admin]);
    let (store, scope) = f.live(10).await;
    let max = crate::tenant::case_limits().max_page_size;
    let mut ids = Vec::new();
    for n in 1..=max + 1 {
        let id = record_case_seq(
            &store,
            &scope,
            i64::from(n),
            CaseAction::Ban,
            CaseOutcome::Succeeded,
            (42, Some(42)),
            (i64::from(n), None),
        )
        .await;
        assert!(store.remove_case(scope.clone(), id.clone()).await.unwrap());
        ids.push(id.as_str().to_owned());
    }
    let first = f
        .post_ok(
            &format!("/api/guilds/10/cases?removed=true&limit={max}"),
            "",
        )
        .await;
    assert_eq!(first["cases"], json!(ids[..max as usize]));
    let cursor = first["next_cursor"].as_str().unwrap();
    assert_eq!(cursor, ids[max as usize - 1]);
    let last = f
        .post_ok(
            &format!("/api/guilds/10/cases?removed=true&limit=1&after={cursor}"),
            "",
        )
        .await;
    assert_eq!(last["cases"], json!(ids[max as usize..]));
    assert!(
        last["next_cursor"].is_null(),
        "a full final page ends the list"
    );
}

#[tokio::test]
async fn case_list_deadline_includes_waiting_for_a_local_connection() {
    use std::future::poll_fn;
    use std::task::Poll;
    use std::time::Duration;
    use tokio::time;

    let f = Fixture::new(false).await;
    let enrollment = f.enroll_and_activate(10).await;
    let (entered, mut received) = tokio::sync::mpsc::unbounded_channel();
    let mut releases = Vec::new();
    let mut blockers = Vec::new();
    // Exhaust the actual local pool. Local checkout has no independent timeout.
    for _ in 0..2 {
        let db = f.app.db.clone();
        let entered = entered.clone();
        let (release, wait) = std::sync::mpsc::channel::<()>();
        releases.push(release);
        blockers.push(tokio::spawn(async move {
            db.with_conn(move |_| {
                entered.send(()).unwrap();
                let _ = wait.recv();
                Ok(())
            })
            .await
            .unwrap();
        }));
    }
    received.recv().await.unwrap();
    received.recv().await.unwrap();
    time::pause();
    let budget = Duration::from_secs(20);
    let deadline = time::Instant::now() + budget;
    let result = {
        let mut request = std::pin::pin!(f.request_token(
            "POST",
            "/api/guilds/10/cases?limit=50&removed=false",
            "",
            Some(&enrollment.id),
        ));
        // Poll into the pool wait so the handler has registered its timer.
        poll_fn(|cx| {
            assert!(request.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        // The blocking pool holders prevent Tokio from auto-advancing.
        time::advance(budget + Duration::from_millis(1)).await;
        // Wait for the timer driver to process the deadline we advanced past.
        time::sleep_until(deadline).await;
        poll_fn(|cx| Poll::Ready(request.as_mut().poll(cx))).await
    };
    time::resume();
    drop(releases);
    for blocker in blockers {
        blocker.await.unwrap();
    }
    let Poll::Ready((status, body)) = result else {
        panic!("Cases handler exceeded its request budget");
    };
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("Cases request timed out"),
        "{body}"
    );
    // The cancelled pool waiter must neither consume a slot nor leave more work.
    let (status, body) = f.request("POST", "/api/guilds/10/cases", "").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["cases"], json!([]));
}

#[tokio::test(flavor = "multi_thread")]
async fn badword_setup_saves_atomically_and_tests_saved_and_draft_lists() {
    let mut f = Fixture::enrolled(true, &[10]).await;
    let enrollment = f.enrollment(10).await;
    let bot = f.attach_save_writer().await;
    db::add_badword(&bot.db, 0, r"^LEGACY$", None)
        .await
        .unwrap();
    let body = json!({"scope":"guild", "words":"scam, pump and dump\nc++, scam"});
    let save = "e".repeat(64);
    let reply = f
        .save_ok(
            "POST",
            "/api/guilds/10/badwords",
            &body,
            (&save, false),
            &enrollment.id,
        )
        .await;
    assert_eq!(
        reply,
        f.save_ok(
            "POST",
            "/api/guilds/10/badwords",
            &body,
            (&save, true),
            &enrollment.id
        )
        .await
    );
    let listed = f.get_ok("/api/guilds/10/badwords").await;
    let rows = listed.as_array().unwrap();
    assert_eq!(rows.len(), 4);
    assert!(rows.iter().any(|row| row["word"] == "pump and dump"));
    assert!(
        rows.iter()
            .any(|row| row["pattern"] == "^LEGACY$" && row["word"].is_null())
    );
    f.save_ok(
        "POST",
        "/api/guilds/10/badwords",
        &body,
        (&"f".repeat(64), false),
        &enrollment.id,
    )
    .await;
    for (sample, matched) in [
        ("5c@m", true),
        ("a s c a m here", true),
        ("pump  and dump", true),
        ("scammer", false),
        ("LEGACY", true),
        ("legacy", false),
    ] {
        let tested = f
            .json_ok(
                "POST",
                "/api/guilds/10/testbadwords",
                &json!({"sample": sample}),
            )
            .await;
        assert_eq!(tested["matched"], matched, "{sample}");
    }
    for body in [
        r#"{"sample":"d r a f t","words":"draft"}"#,
        r#"{"sample":"ADVANCED","pattern":"^ADVANCED$"}"#,
    ] {
        assert_eq!(
            f.post_ok("/api/guilds/10/testbadwords", body).await["matched"],
            true
        );
    }
    for words in [" ".to_owned(), format!("good,{}", "x".repeat(201))] {
        assert_eq!(
            f.request_save(
                "POST",
                "/api/guilds/10/badwords",
                &json!({"words": words}),
                (&"a".repeat(64), false),
                &enrollment.id,
            )
            .await
            .0,
            StatusCode::BAD_REQUEST
        );
    }
    assert_eq!(db::list_badwords(&bot.db, 10).await.unwrap().len(), 4);
    for input in [
        json!({"sample":"x".repeat(4097)}),
        json!({"sample":"x", "pattern":"x".repeat(513)}),
        json!({"sample":"x", "words":"x", "pattern":"x"}),
    ] {
        f.json_is("POST", "/api/guilds/10/testbadwords", &input, 400)
            .await;
    }
    bot.db
        .with_conn(|conn| {
            db::SqlExecutor::execute_bounded(
                conn,
                "INSERT INTO badwords(guild_id, pattern) VALUES (10, '[')",
                (),
                64 * 1024 * 1024,
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let tested = f
        .post_ok("/api/guilds/10/testbadwords", r#"{"sample":"safe"}"#)
        .await;
    assert_eq!(tested["matched"], false);
    assert_eq!(tested["invalid_patterns"], 1);
    f.token_is(
        "POST",
        "/api/guilds/10/testbadwords",
        r#"{"sample":"scam"}"#,
        Some("stale"),
        409,
    )
    .await;
    f.post_ok("/api/guilds/0/testbadwords", r#"{"sample":"LEGACY"}"#)
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn maximal_badword_batch_http_ack_is_compact_and_recovers_saved_ids() {
    let mut f = Fixture::enrolled(true, &[10]).await;
    let enrollment = f.enrollment(10).await;
    let bot = f.attach_save_writer().await;
    let words = (0..32)
        .map(|index| format!("entry{index}"))
        .collect::<Vec<_>>()
        .join("\n");
    let body = json!({"words": words, "note": "n".repeat(16 * 1024)});
    let save = "d".repeat(64);
    let reply = f
        .save_ok(
            "POST",
            "/api/guilds/10/badwords",
            &body,
            (&save, false),
            &enrollment.id,
        )
        .await;
    let rows = db::list_badwords(&bot.db, 10).await.unwrap();
    let ids: Vec<_> = rows.iter().map(|row| row.id).collect();
    assert_eq!(ids.len(), 32);
    assert_eq!(
        reply,
        json!({
            "ok": true,
            "config_patch": {"kind": "badword", "operation": "add_many", "ids": ids}
        })
    );
    for lookup in [true, false] {
        assert_eq!(
            f.save_ok(
                "POST",
                "/api/guilds/10/badwords",
                &body,
                (&save, lookup),
                &enrollment.id
            )
            .await,
            reply
        );
    }
    // A fresh paste reuses the rows and their original notes, while the HTTP
    // acknowledgement stays compact even when the new request has no note.
    assert_eq!(
        f.save_ok(
            "POST",
            "/api/guilds/10/badwords",
            &json!({"words": words}),
            (&"c".repeat(64), false),
            &enrollment.id,
        )
        .await,
        reply
    );
    for row in db::list_badwords(&bot.db, 10).await.unwrap() {
        assert_eq!(row.note.as_deref(), body["note"].as_str());
    }
}

#[tokio::test]
async fn known_spam_http_validates_lists_and_removes_with_captured_scopes() {
    let f = Fixture::enrolled(true, &[10]).await;
    for body in [
        r#"{"kind":"sample","value":" "}"#,
        r#"{"kind":"url","value":"*"}"#,
        r#"{"kind":"url","value":"example.*/*"}"#,
        r#"{"kind":"sample","value":"sample","unexpected":true}"#,
    ] {
        assert!(
            f.request("POST", "/api/guilds/10/known-spam", body)
                .await
                .0
                .is_client_error()
        );
    }
    for (kind, value, note) in [
        ("sample", "a".repeat(4097), None),
        ("url", format!("example.com/{}", "a".repeat(512)), None),
        ("sample", "sample".into(), Some("n".repeat(513))),
        ("sample", "sample".into(), Some("bad\nnote".into())),
    ] {
        f.json_is(
            "POST",
            "/api/guilds/10/known-spam",
            &json!({"kind": kind, "value": value, "note": note}),
            400,
        )
        .await;
    }
    for (scope, kind, value, note) in [
        (
            "guild",
            "sample",
            "Full Stack AI developer pitch",
            Some("owner note"),
        ),
        ("global", "url", "tinyurl.com/*", None),
    ] {
        let before = f.post_ok("/api/guilds/10/config", "").await;
        let input_value = if kind == "url" {
            "HTTPS://TinyURL.COM/*"
        } else {
            value
        };
        let input = json!({"scope": scope, "kind": kind, "value": input_value, "note": note});
        let saved = f.json_ok("POST", "/api/guilds/10/known-spam", &input).await;
        let id = saved["id"].as_i64().unwrap();
        f.json_is("POST", "/api/guilds/10/known-spam", &input, 400)
            .await;
        let cfg = f.post_ok("/api/guilds/10/config", "").await;
        let rows = cfg["known_spam"].as_array().unwrap();
        let wire_id = id.to_string();
        let row = rows
            .iter()
            .find(|r| r["id"].as_str() == Some(wire_id.as_str()))
            .unwrap();
        assert_eq!(row["value"], value);
        assert_eq!(row["note"], json!(note));
        assert_eq!(row["guild_id"], if scope == "global" { "0" } else { "10" });
        assert_eq!(
            saved["config_patch"],
            json!({
                "kind": "known_spam", "operation": "add", "value": row,
                "previous_revision": before["config_revision"], "revision": cfg["config_revision"]
            })
        );
        let body = f
            .del_ok(&format!("/api/guilds/10/known-spam/{id}"), "")
            .await;
        let after = f.post_ok("/api/guilds/10/config", "").await;
        assert_eq!(
            body["config_patch"],
            json!({
                "kind": "known_spam", "operation": "delete", "value": wire_id,
                "previous_revision": cfg["config_revision"], "revision": after["config_revision"]
            })
        );
        assert!(after["known_spam"].as_array().unwrap().is_empty());
    }
    assert!(
        f.request_token(
            "POST",
            "/api/guilds/10/known-spam",
            r#"{"kind":"sample","value":"stale"}"#,
            Some("old-membership"),
        )
        .await
        .0
        .is_client_error()
    );
}

#[tokio::test]
async fn known_spam_http_global_and_foreign_rows_are_owner_scoped() {
    let f = Fixture::enrolled(false, &[10, 20]).await;
    let global_write = db::ConfigurationWriteScope::new(
        db::ConfigurationScope::Global,
        db::ConfigurationScope::Global,
    )
    .unwrap();
    let global = db::add_enrolled_known_spam(&f.app.db, global_write, "url", "tinyurl.com/*", None)
        .await
        .unwrap();
    let other = db::ConfigurationScope::Guild(f.enrollment(20).await);
    let other = db::ConfigurationWriteScope::new(other.clone(), other).unwrap();
    let foreign = db::add_enrolled_known_spam(&f.app.db, other, "sample", "foreign sample", None)
        .await
        .unwrap();
    for id in [global, foreign, i64::MAX] {
        let body = f
            .req_is(
                "DELETE",
                &format!("/api/guilds/10/known-spam/{id}"),
                "",
                400,
            )
            .await;
        assert_eq!(body["error"], "known spam entry not found");
    }
    assert!(
        f.request(
            "POST",
            "/api/guilds/10/known-spam",
            r#"{"scope":"global","kind":"sample","value":"global sample"}"#,
        )
        .await
        .0
        .is_client_error()
    );
}

// --- Owner server directory routes -----------------------------------------

async fn enrollment_approver_cookie(f: &Fixture) -> String {
    f.session_cookie(99, Some("other-user-token"), None).await
}

#[tokio::test]
async fn managed_server_statuses_use_current_discord_permissions_and_hide_other_requests() {
    let probe = Arc::new(db::StartupProbe::default());
    let _probe = db::enter_startup_probe(Some(Arc::clone(&probe)));
    let f = Fixture::new(false).await;
    let app = &f.app;
    let mut legacy = managed_guild(10);
    legacy.icon = Some("saved-icon".into());
    let mut guilds = vec![
        legacy,
        managed_guild(20),
        managed_guild(30),
        managed_guild(40),
        managed_guild(50),
        member_guild(60),
    ];
    guilds.extend((61..255).map(member_guild));
    f.set_guilds(guilds);
    f.enroll(10).await;
    db::enroll_guild(&app.db, 40, 100).await.unwrap();
    let foreign_membership = db::enroll_guild(&app.db, 50, 100).await.unwrap().unwrap();
    let (_, foreign_request) =
        seed_delegated_enrollment(&app.db, 55, 50, "Foreign guild", None, false).await;

    let intake = "/api/server-enrollments";
    f.owner_post("/api/server-enrollments/20/request", "{}")
        .await;
    let before = probe_statements(&probe, "db/access_marks:");
    let profile = f.owner_post(intake, "").await;
    assert_eq!(
        probe_statements(&probe, "db/access_marks:") - before,
        3,
        "one primary snapshot for 200 guilds"
    );
    assert_eq!(
        profile["guilds"],
        json!([
            {"id":"20", "name":"fixture"}, {"id":"30", "name":"fixture"},
            {"id":"40", "name":"fixture"}
        ]),
        "keep the older WebUI candidate contract"
    );
    let rows: Vec<_> = profile["managed_servers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| (g["id"].as_str().unwrap(), g["status"].as_str().unwrap()))
        .collect();
    assert_eq!(
        rows,
        [
            ("10", "set_up"),
            ("20", "pending"),
            ("30", "bot_not_invited"),
            ("40", "not_enrolled"),
            ("50", "pending"),
        ]
    );
    assert_eq!(profile["managed_servers"][0]["icon"], "saved-icon");
    assert_eq!(profile["managed_servers"][4]["can_request"], false);
    assert_eq!(profile["requests"].as_array().unwrap().len(), 1);
    assert!(!profile.to_string().contains(&foreign_request));

    let me = f.me_ok().await;
    assert_eq!(me["enrollment_statuses"]["10"], "set_up");
    assert_eq!(me["enrollment_statuses"]["20"], "pending");
    assert_eq!(me["enrollment_guilds"][0]["id"], "40");
    assert_eq!(me["enrollment_guilds"][0]["enrolled"], false);

    db::approve_server_enrollment(&app.db, 50, foreign_request.clone(), 101)
        .await
        .unwrap();
    db::finish_server_enrollment(&app.db, 50, 55, foreign_request.clone())
        .await
        .unwrap();
    let profile = f.owner_post(intake, "").await;
    let foreign = &profile["managed_servers"][4];
    assert_eq!(foreign["status"], "set_up");
    assert_eq!(foreign["removal"], Value::Null);
    let forged = json!({
        "enrollment_id": foreign_membership.id,
        "request_id": foreign_request,
    })
    .to_string();
    f.owner_is("DELETE", "/api/server-enrollments/50", &forged, 409)
        .await;

    // A grant-only mark for a guild previously below Manage Server must
    // invalidate the populated snapshot, even without any mark for 10.
    *f.discord.guilds.lock() = vec![member_guild(10), managed_guild(60)];
    db::record_access_marks(&app.db, vec![], vec![(60, 42)])
        .await
        .unwrap();
    let profile = f.owner_post(intake, "").await;
    assert_eq!(profile["managed_servers"].as_array().unwrap().len(), 1);
    assert_eq!(profile["managed_servers"][0]["id"], "60");
    assert_eq!(profile["unavailable_reservations"], 1);
    assert_eq!(profile["requests"], json!([]));
}

#[tokio::test]
async fn server_enrollments_include_discord_role_and_active_member_count() {
    let f = Fixture::new(false).await;
    let app = &f.app;
    let guild = |id: u64, name: &str, icon: Option<&str>, owner, perms| oauth::DiscordGuild {
        id: id.to_string(),
        name: name.into(),
        icon: icon.map(str::to_owned),
        owner,
        permissions: Some(oauth::PermissionsField::Number(perms)),
    };
    f.set_guilds(vec![
        guild(10, "Owner guild", Some("owner-icon"), true, 0),
        guild(20, "Admin guild", None, false, (1 << 3) | (1 << 5)),
        guild(30, "Manage guild", None, false, 1 << 5),
        guild(40, "Departed guild", None, false, 1 << 5),
        guild(50, "Rejoined guild", None, false, 1 << 5),
    ]);

    // Active enrolled guild with recorded join info -> member_count present.
    f.enroll(10).await;
    db::record_guild_join_info(
        &app.db,
        10,
        "Owner guild",
        Some("owner-icon"),
        Some(142),
        5_000,
    )
    .await
    .unwrap();
    // Active guild without join info -> member_count is null.
    db::enroll_guild(&app.db, 20, 100).await.unwrap();
    // Departed/inactive guild with stale join info -> member_count is null.
    db::record_guild_join_info(&app.db, 40, "Departed guild", None, Some(99), 5_000)
        .await
        .unwrap();
    // Rejoined active guild whose stored join info predates the current join -> member_count is null.
    db::record_guild_join_info(&app.db, 50, "Rejoined guild", None, Some(77), 500)
        .await
        .unwrap();
    db::enroll_guild(&app.db, 50, 1_000).await.unwrap();

    let profile = f.owner_post("/api/server-enrollments", "").await;
    let rows = profile["managed_servers"].as_array().unwrap();
    let actual: Vec<_> = rows
        .iter()
        .map(|r| {
            (
                r["id"].as_str().unwrap(),
                r["role"].as_str().unwrap(),
                r["member_count"].as_i64(),
            )
        })
        .collect();
    assert_eq!(
        actual,
        [
            ("10", "owner", Some(142)),
            ("20", "administrator", None),
            ("30", "manage_server", None),
            ("40", "manage_server", None),
            ("50", "manage_server", None),
        ]
    );
}

#[tokio::test]
async fn managed_server_removal_is_hidden_until_the_writer_supports_it() {
    let mut f = Fixture::enrolled(false, &[10]).await;
    let db = f.app.db.clone();
    let membership = f.enrollment(10).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    f.use_writer_link(listener.local_addr().unwrap());
    let peer = tokio::spawn(async move {
        let nonces = parking_lot::Mutex::new(jmodguard::control::NonceWindow::new());
        for probe in [true, true, false] {
            let (mut stream, op, actor, _) = open_control_op(&listener, &nonces).await;
            let response = if probe {
                assert!(matches!(op, db::ControlOp::ServerEnrollmentRemovalSupport));
                // The old writer rejects an unknown typed op during frame decoding.
                json!({"status":"failed", "message":"write failed"})
            } else {
                assert!(matches!(
                    op,
                    db::ControlOp::ApplyForServerEnrollment { guild_id: 20, .. }
                ));
                serde_json::to_value(
                    db::apply_control_as(&db, None, op, None, actor)
                        .await
                        .unwrap(),
                )
                .unwrap()
            };
            write_control_reply(&mut stream, &response).await;
        }
    });
    let profile = f.owner_post("/api/server-enrollments", "").await;
    assert_eq!(profile["managed_servers"][0]["status"], "set_up");
    assert!(profile["managed_servers"][0]["removal"].is_null());
    assert_eq!(profile["managed_servers"][1]["can_request"], true);
    f.owner_is(
        "DELETE",
        "/api/server-enrollments/10",
        &json!({"enrollment_id": membership.id}).to_string(),
        503,
    )
    .await;
    f.owner_post("/api/server-enrollments/20/request", "{}")
        .await;
    let pending = db::server_enrollment_profile(&f.app.db, 42).await.unwrap();
    assert_eq!(pending.requests[0].guild_id, 20);
    tokio::time::timeout(std::time::Duration::from_secs(2), peer)
        .await
        .unwrap()
        .unwrap();
    f.post_ok("/api/guilds/10/config", "").await;
}

#[tokio::test]
async fn managed_server_removal_preserves_data_and_fences_stale_requests() {
    for delegated in [false, true] {
        let mut f = Fixture::new(false).await;
        let db = &f.app.db;
        let grant_body = if delegated {
            db::enroll_guild(db, 10, 100).await.unwrap();
            let (grant_id, _) =
                seed_delegated_enrollment(db, 42, 10, "Fixture", Some(101), true).await;
            Some(json!({"grant_id": grant_id}).to_string())
        } else {
            f.enroll(10).await;
            None
        };
        let membership = f.enrollment(10).await;
        f.post_ok("/api/guilds/10/config", "").await;
        f.put_ok("/api/guilds/10/settings", r#"{"prefix":"?"}"#)
            .await;
        let bot = f.attach_save_writer().await;
        let db = &bot.db;
        let profile = f.owner_post("/api/server-enrollments", "").await;
        let removal = profile["managed_servers"][0]["removal"].to_string();
        assert_eq!(
            profile["managed_servers"][0]["removal"]["enrollment_id"],
            membership.id
        );
        assert_eq!(
            profile["managed_servers"][0]["removal"]["request_id"].is_string(),
            delegated
        );
        f.req_is("DELETE", "/api/server-enrollments/10", &removal, 403)
            .await;
        *f.discord.guilds.lock() = vec![member_guild(10), managed_guild(20)];
        db::record_access_marks(db, vec![], vec![(10, 42)])
            .await
            .unwrap();
        f.owner_is("DELETE", "/api/server-enrollments/10", &removal, 403)
            .await;
        assert!(
            db::query_events(db, 10, Some("server_enrollment_removed"), None, 10)
                .await
                .unwrap()
                .is_empty()
        );

        *f.discord.guilds.lock() = vec![managed_guild(10), managed_guild(20)];
        db::record_access_marks(db, vec![], vec![(10, 42)])
            .await
            .unwrap();
        db::enqueue_bot_action(
            db,
            10,
            42,
            "1000_remove-enrollment",
            jmodguard::bot_actions::Action::Unban {
                user_id: 55,
                reason: "Fixture".into(),
            },
            1_000,
            jmodguard::bot_actions::Limits::default(),
        )
        .await
        .unwrap();
        let claim = db::claim_bot_action(db, 1_000).await.unwrap().unwrap();
        assert!(db::begin_bot_action(db, &claim, 1_000).await.unwrap());
        assert_eq!(
            db::dashboard_bot_action_dispatch(db, &claim, 99)
                .await
                .unwrap(),
            db::BotActionDispatch::Ready
        );
        let body = f
            .owner_ok("DELETE", "/api/server-enrollments/10", &removal)
            .await;
        assert_eq!(
            db::dashboard_bot_action_dispatch(db, &claim, 99)
                .await
                .unwrap(),
            db::BotActionDispatch::PermissionRevoked
        );
        if !delegated {
            assert_eq!(
                db::dashboard_bot_action_dispatch(db, &claim, 42)
                    .await
                    .unwrap(),
                db::BotActionDispatch::Ready,
                "a grandfathered removal cannot revoke the instance owner's authority"
            );
        }
        assert_eq!(body["changed"], true);
        f.owner_is("DELETE", "/api/server-enrollments/10", &removal, 409)
            .await;
        f.req_err(
            "POST",
            "/api/guilds/10/config",
            "",
            403,
            "server_admin_access_denied",
        )
        .await;
        assert_eq!(
            db::guild_enrollment(db, 10).await.unwrap(),
            Some(membership.clone())
        );
        assert_eq!(db::get_settings(db, 10).await.unwrap().prefix, "?");
        let entries = db::query_events(db, 10, Some("server_enrollment_removed"), None, 10)
            .await
            .unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].actor_id, Some(42));

        let profile = f.owner_post("/api/server-enrollments", "").await;
        assert_eq!(profile["managed_servers"][0]["status"], "not_enrolled");
        assert_eq!(profile["managed_servers"][0]["can_request"], true);
        assert!(profile["managed_servers"][0]["removal"].is_null());
        if let Some(grant_body) = grant_body {
            let old = &serde_json::from_str::<Value>(&removal).unwrap()["request_id"];
            f.owner_post_is(
                "/api/server-enrollments/10/finish",
                &json!({"request_id": old}).to_string(),
                409,
            )
            .await;
            // Removal frees the grant's single slot and does not authorize
            // stale controls when a fresh approval binds the same membership.
            f.owner_post("/api/server-enrollments/10/request", &grant_body)
                .await;
            let (_, requests) = db::server_admin_enrollments(db, 42).await.unwrap();
            let request = &requests[0].request_id;
            assert_ne!(old, request);
            db::approve_server_enrollment(db, 10, request.clone(), 102)
                .await
                .unwrap();
            f.owner_post(
                "/api/server-enrollments/10/finish",
                &json!({"request_id": request}).to_string(),
            )
            .await;
        } else {
            seed_delegated_enrollment(db, 42, 10, "Fixture", Some(103), true).await;
            assert_eq!(
                db::dashboard_bot_action_dispatch(db, &claim, 99)
                    .await
                    .unwrap(),
                db::BotActionDispatch::PermissionRevoked,
                "new delegated approval cannot revive a claim from the removed grandfathered enrollment"
            );
            db::retire_guild_enrollment(db, 10, membership.joined_at_ns)
                .await
                .unwrap();
            db::enroll_test_dashboard_guild(db, 10, membership.joined_at_ns + 1)
                .await
                .unwrap();
        }
        f.owner_is("DELETE", "/api/server-enrollments/10", &removal, 409)
            .await;
        f.post_ok("/api/guilds/10/config", "").await;
    }
}

#[tokio::test]
async fn server_enrollment_application_requires_admin_review_before_guild_approval() {
    let f = Fixture::new(false).await;
    let owner = enrollment_approver_cookie(&f).await;
    let queue = "/api/server-enrollments/pending";
    let intake = "/api/server-enrollments";

    let me = f.me_ok().await;
    assert_eq!(me["can_request_server_enrollment"], true);
    assert_eq!(me["guilds"][0]["enrolled"], false);
    let profile = f.owner_post(intake, "").await;
    assert!(profile["grant"].is_null() && profile["admin_request"].is_null());
    assert_eq!(profile["requests"], json!([]));
    assert_eq!(profile["guilds"][0]["id"], "10");
    f.owner_post_is(queue, "", 403).await;
    let empty = f.as_post_ok(&owner, queue, "").await;
    assert_eq!(
        empty,
        json!({"admin_requests":[], "requests":[], "names":{}})
    );

    f.owner_post_is("/api/server-enrollments/30/request", "{}", 403)
        .await;
    f.post_is("/api/server-enrollments/10/request", "{}", 403)
        .await;
    assert_eq!(f.as_post_ok(&owner, queue, "").await, empty);
    assert!(
        db::query_events(&f.app.db, 10, None, None, 25)
            .await
            .unwrap()
            .is_empty()
    );

    assert_eq!(
        f.owner_post("/api/server-enrollments/10/request", "{}")
            .await["changed"],
        true
    );
    assert_eq!(
        f.owner_post("/api/server-enrollments/10/request", "{}")
            .await["changed"],
        false
    );
    f.owner_err(
        "POST",
        "/api/server-enrollments/20/request",
        "{}",
        409,
        "server_admin_limit",
    )
    .await;
    let profile = f.owner_post(intake, "").await;
    assert!(profile["grant"].is_null());
    assert_eq!(profile["admin_request"]["denied"], false);
    assert_eq!(profile["requests"][0]["status"], "pending");
    let pending = f.as_post_ok(&owner, queue, "").await;
    assert_eq!(pending["admin_requests"].as_array().unwrap().len(), 1);
    assert_eq!(pending["requests"].as_array().unwrap().len(), 1);
    assert_eq!(pending["admin_requests"][0]["user_id"], "42");
    assert_eq!(pending["requests"][0]["guild_id"], "10");
    assert_eq!(pending["requests"][0]["needs_admin_approval"], true);
    account_name_saved(&f.app, 42, "tester").await;

    let application = json!({"request_id": pending["admin_requests"][0]["request_id"]}).to_string();
    let guild = json!({"request_id": pending["requests"][0]["request_id"]}).to_string();
    let premature = f
        .as_post_is(&owner, "/api/server-enrollments/10/approve", &guild, 409)
        .await;
    assert_eq!(premature["code"], "server_admin_approval_required");
    f.owner_post_is("/api/server-admin-requests/42/approve", &application, 403)
        .await;

    assert_eq!(
        f.as_post_ok(
            &owner,
            "/api/server-admin-requests/42/approve",
            &application
        )
        .await["changed"],
        true
    );
    let saved = db::saved_account_names(&f.app.db).await.unwrap();
    assert_eq!(saved.len(), 1, "the approved request leaves its name");
    let profile = f.owner_post(intake, "").await;
    assert!(profile["admin_request"].is_null());
    assert_eq!(
        profile["grant"]["grant_id"],
        pending["admin_requests"][0]["request_id"]
    );
    assert_eq!(profile["requests"][0]["needs_admin_approval"], false);
    assert_eq!(profile["requests"][0]["status"], "pending");

    let membership = db::enroll_guild(&f.app.db, 10, 100).await.unwrap().unwrap();
    assert_eq!(
        f.as_post_ok(&owner, "/api/server-enrollments/10/approve", &guild)
            .await["changed"],
        true
    );
    f.owner_post("/api/server-enrollments/10/finish", &guild)
        .await;
    assert_eq!(f.me_ok().await["guilds"][0]["enrolled"], true);

    for (kind, actor) in [
        ("server_admin_requested", "42"),
        ("server_enrollment_requested", "42"),
        ("server_admin_approved", "99"),
        ("server_enrollment_approved", "99"),
    ] {
        let (status, events) = f
            .owner_for(
                &f.cookie,
                "POST",
                &format!("/api/guilds/10/events?event={kind}"),
                "",
                Some(&membership.id),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{events}");
        assert_eq!(events.as_array().unwrap().len(), 1, "{events}");
        assert_eq!(events[0]["event_type"], kind);
        assert_eq!(events[0]["actor_id"], actor);
        assert_eq!(events[0]["user_id"], "42");
    }
    let (status, events) = f
        .owner_for(
            &f.cookie,
            "POST",
            "/api/guilds/20/events",
            "",
            Some(&membership.id),
        )
        .await;
    assert!(
        !status.is_success(),
        "cross-guild read was admitted: {events}"
    );
}

#[tokio::test]
async fn server_enrollment_application_reports_unavailable_reservations_without_guild_details() {
    let f = Fixture::new(false).await;
    f.owner_post("/api/server-enrollments/10/request", "{}")
        .await;

    expire_auth_cache(&f.app, GUILD_AUTH_CACHE_TTL).await;
    f.set_guilds(vec![member_guild(10), managed_guild(20)]);
    let profile = f.owner_post("/api/server-enrollments", "").await;
    assert_eq!(profile["unavailable_reservations"], 1);
    assert_eq!(profile["admin_request"], json!({"denied": false}));
    assert_eq!(profile["requests"], json!([]));
    assert_eq!(profile["guilds"].as_array().unwrap().len(), 1);
    assert_eq!(profile["guilds"][0]["id"], "20");
    f.owner_err(
        "POST",
        "/api/server-enrollments/20/request",
        "{}",
        409,
        "server_admin_limit",
    )
    .await;
}

#[tokio::test]
async fn server_enrollment_application_denial_releases_only_the_reviewed_reservation() {
    let f = Fixture::new(false).await;
    let owner = enrollment_approver_cookie(&f).await;

    f.owner_post("/api/server-enrollments/10/request", "{}")
        .await;
    let pending = f
        .as_post_ok(&owner, "/api/server-enrollments/pending", "")
        .await;
    let application = json!({"request_id": pending["admin_requests"][0]["request_id"]}).to_string();
    let guild = json!({"request_id": pending["requests"][0]["request_id"]}).to_string();
    account_name_saved(&f.app, 42, "tester").await;
    assert_eq!(
        f.as_post_ok(&owner, "/api/server-admin-requests/42/deny", &application)
            .await["changed"],
        true
    );
    assert_eq!(db::saved_account_names(&f.app.db).await.unwrap(), []);
    assert_eq!(
        f.as_post_ok(&owner, "/api/server-admin-requests/42/deny", &application)
            .await["changed"],
        false
    );
    f.as_post_is(
        &owner,
        "/api/server-admin-requests/42/approve",
        &application,
        409,
    )
    .await;
    f.as_post_is(&owner, "/api/server-enrollments/10/approve", &guild, 409)
        .await;
    let profile = f.owner_post("/api/server-enrollments", "").await;
    assert!(profile["grant"].is_null());
    assert_eq!(profile["admin_request"]["denied"], true);
    assert_eq!(profile["requests"][0]["status"], "denied");
    seed_delegated_enrollment(&f.app.db, 55, 10, "Server 10", None, false).await;
    let prior = f.owner_post("/api/server-enrollments", "").await;
    assert_eq!(prior["requests"][0]["status"], "denied");
    assert_eq!(
        prior["requests"][0]["request_id"],
        pending["requests"][0]["request_id"]
    );
    f.owner_post("/api/server-enrollments/20/request", "{}")
        .await;
    let replacement = f.owner_post("/api/server-enrollments", "").await;
    assert_eq!(replacement["admin_request"]["denied"], false);
    assert_ne!(
        replacement["admin_request"]["request_id"],
        pending["admin_requests"][0]["request_id"]
    );
    f.as_post_is(
        &owner,
        "/api/server-admin-requests/42/approve",
        &application,
        409,
    )
    .await;
}

#[tokio::test]
async fn server_enrollment_application_limits_successful_new_requests_for_preadded_admins() {
    let f = Fixture::new(false).await;
    let owner = enrollment_approver_cookie(&f).await;
    db::grant_server_admin(&f.app.db, 42).await.unwrap();
    let (grant, _) = db::server_admin_enrollments(&f.app.db, 42).await.unwrap();
    let body = json!({"grant_id": grant.grant_id}).to_string();
    for _ in 0..5 {
        assert_eq!(
            f.owner_post("/api/server-enrollments/10/request", &body)
                .await["changed"],
            true
        );
        let pending = f
            .as_post_ok(&owner, "/api/server-enrollments/pending", "")
            .await;
        assert_eq!(pending["admin_requests"], json!([]));
        assert_eq!(pending["requests"][0]["needs_admin_approval"], false);
        let guild = json!({"request_id": pending["requests"][0]["request_id"]}).to_string();
        f.as_post_ok(&owner, "/api/server-enrollments/10/deny", &guild)
            .await;
    }
    f.owner_err(
        "POST",
        "/api/server-enrollments/20/request",
        &body,
        429,
        "server_enrollment_rate_limited",
    )
    .await;
    assert_eq!(
        f.as_post_ok(&owner, "/api/server-enrollments/pending", "")
            .await,
        json!({"admin_requests":[], "requests":[], "names":{}})
    );
    assert!(
        db::query_events(&f.app.db, 20, None, None, 25)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn server_admin_enrollment_is_reviewed_and_revocable_on_the_dashboard_routes() {
    let f = Fixture::enrolled(false, &[20]).await;
    let owner = enrollment_approver_cookie(&f).await;

    f.owner_post_is("/api/server-admins/grant", r#"{"user_id":"42"}"#, 403)
        .await;
    f.post_is("/api/server-admins/grant", r#"{"user_id":"42"}"#, 403)
        .await;
    assert_eq!(
        f.as_post_ok(&owner, "/api/server-admins/grant", r#"{"user_id":"42"}"#)
            .await["changed"],
        true
    );

    let delegate = f.owner_post("/api/server-enrollments", "").await;
    let grant_id = delegate["grant"]["grant_id"].as_str().unwrap();
    assert_eq!(delegate["guilds"][0]["id"], "10");
    assert_eq!(delegate["guilds"].as_array().unwrap().len(), 1);
    assert_eq!(delegate["managed_servers"][1]["status"], "set_up");
    assert_eq!(delegate["managed_servers"][1]["can_request"], false);
    let grant_body = json!({"grant_id": grant_id}).to_string();
    f.owner_err(
        "POST",
        "/api/server-enrollments/20/request",
        &grant_body,
        409,
        "server_admin_guild_in_use",
    )
    .await;
    f.owner_post_is("/api/server-enrollments/30/request", &grant_body, 403)
        .await;
    f.owner_post("/api/server-enrollments/10/request", &grant_body)
        .await;
    let pending = f
        .as_post_ok(&owner, "/api/server-enrollments/pending", "")
        .await;
    assert_eq!(pending["requests"][0]["user_id"], "42");
    let review_body = json!({"request_id": pending["requests"][0]["request_id"]}).to_string();

    f.owner_post_is("/api/server-enrollments/10/install", &review_body, 409)
        .await;
    for path in ["10/approve", "30/install", "30/finish"] {
        let path = format!("/api/server-enrollments/{path}");
        f.owner_post_is(&path, &review_body, 403).await;
    }
    f.as_post_ok(&owner, "/api/server-enrollments/10/approve", &review_body)
        .await;
    let install = f
        .owner_post("/api/server-enrollments/10/install", &review_body)
        .await;
    let url = reqwest::Url::parse(install["install_url"].as_str().unwrap()).unwrap();
    assert_eq!(url.origin().ascii_serialization(), "https://discord.com");
    assert!(url.query_pairs().any(|(k, v)| k == "guild_id" && v == "10"));
    assert!(
        url.query_pairs()
            .any(|(k, v)| k == "disable_guild_select" && v == "true")
    );

    f.owner_err(
        "POST",
        "/api/server-enrollments/10/finish",
        &review_body,
        409,
        "server_admin_awaiting_membership",
    )
    .await;
    // The Gateway can report an earlier join after the approval transaction.
    let joined = 100;
    db::enroll_guild(&f.app.db, 10, joined).await.unwrap();
    f.post_is("/api/guilds/10/config", "", 403).await;
    f.owner_post("/api/server-enrollments/10/finish", &review_body)
        .await;
    assert!(f.post_ok("/api/guilds/10/config", "").await["enrollment_id"].is_string());
    f.put_ok("/api/guilds/10/settings", r#"{"prefix":"?"}"#)
        .await;

    f.owner_as_ok(&owner, "DELETE", "/api/server-admins/42", &grant_body)
        .await;
    f.req_err(
        "POST",
        "/api/guilds/10/config",
        "",
        403,
        "server_admin_access_denied",
    )
    .await;
    f.req_is("PUT", "/api/guilds/10/settings", r#"{"prefix":"$"}"#, 403)
        .await;
    assert_eq!(f.prefix(10).await, "?");
    f.post_ok("/api/guilds/20/config", "").await;
    let me = f.me_ok().await;
    assert_eq!(me["can_enroll_server"], false);
    assert_eq!(me["guilds"][0]["id"], "20");
    assert_eq!(me["guilds"].as_array().unwrap().len(), 1);

    f.as_post_ok(&owner, "/api/server-admins/grant", r#"{"user_id":"42"}"#)
        .await;
    f.owner_as_is(&owner, "DELETE", "/api/server-admins/42", &grant_body, 409)
        .await;
    let delegate = f.owner_post("/api/server-enrollments", "").await;
    assert_eq!(
        delegate["guilds"][0]["id"], "10",
        "a fenced server can be re-requested"
    );
    let new_grant = json!({"grant_id": delegate["grant"]["grant_id"]}).to_string();
    f.owner_post("/api/server-enrollments/10/request", &new_grant)
        .await;
    f.as_post_is(
        &owner,
        "/api/server-enrollments/10/approve",
        &review_body,
        409,
    )
    .await;
    let pending = f
        .as_post_ok(&owner, "/api/server-enrollments/pending", "")
        .await;
    let new_review = json!({"request_id": pending["requests"][0]["request_id"]}).to_string();
    f.as_post_ok(&owner, "/api/server-enrollments/10/approve", &new_review)
        .await;
    f.owner_post("/api/server-enrollments/10/finish", &new_review)
        .await;

    f.retire(10, joined).await;
    db::enroll_guild(&f.app.db, 10, joined + 1).await.unwrap();
    f.owner_post_is("/api/server-enrollments/10/finish", &new_review, 409)
        .await;
    f.post_is("/api/guilds/10/config", "", 403).await;
}

#[tokio::test]
async fn server_admin_enrollment_approves_direct_joins_without_reinstalling() {
    let f = Fixture::new(false).await;
    let observed = db::enroll_guild(&f.app.db, 10, 100).await.unwrap().unwrap();
    f.post_is("/api/guilds/10/config", "", 403).await;
    f.owner_err(
        "POST",
        "/api/guilds/10/deletions",
        "",
        403,
        "server_admin_access_denied",
    )
    .await;
    let me = f.me_ok().await;
    assert_eq!(me["needs_server_approval"], true);
    assert!(
        !me["guilds"]
            .as_array()
            .unwrap()
            .iter()
            .any(|g| g["id"] == "10")
    );

    db::grant_server_admin(&f.app.db, 42).await.unwrap();
    let available = f.owner_post("/api/server-enrollments", "").await;
    assert!(
        available["guilds"]
            .as_array()
            .unwrap()
            .iter()
            .any(|g| g["id"] == "10")
    );
    let grant = json!({"grant_id": available["grant"]["grant_id"]}).to_string();
    f.owner_post("/api/server-enrollments/10/request", &grant)
        .await;
    f.owner_err(
        "POST",
        "/api/server-enrollments/20/request",
        &grant,
        409,
        "server_admin_limit",
    )
    .await;

    let request_id = db::pending_server_enrollments(&f.app.db).await.unwrap()[0]
        .request_id
        .clone();
    db::approve_server_enrollment(&f.app.db, 10, request_id.clone(), 200)
        .await
        .unwrap();
    let approved = f.owner_post("/api/server-enrollments", "").await;
    assert_eq!(approved["requests"][0]["status"], "approved");
    assert_eq!(approved["requests"][0]["needs_install"], false);

    f.retire(10, observed.joined_at_ns).await;
    let replacement = db::enroll_guild(&f.app.db, 10, 101).await.unwrap().unwrap();
    let review = json!({"request_id": request_id}).to_string();
    f.owner_err(
        "POST",
        "/api/server-enrollments/10/finish",
        &review,
        409,
        "server_admin_changed",
    )
    .await;
    assert_eq!(
        f.owner_post("/api/server-enrollments", "").await["requests"][0]["status"],
        "ended"
    );
    assert_eq!(
        db::list_server_admins(&f.app.db).await.unwrap()[0].guilds[0].status,
        db::ServerEnrollmentStatus::Ended
    );
    assert_eq!(
        f.owner_post("/api/server-enrollments/10/request", &grant)
            .await["changed"],
        true,
        "replace the existing reservation despite the one-server cap"
    );

    let requests = db::pending_server_enrollments(&f.app.db).await.unwrap();
    assert_eq!(requests.len(), 1);
    assert_ne!(requests[0].request_id, request_id);
    let request_id = requests[0].request_id.clone();
    db::approve_server_enrollment(&f.app.db, 10, request_id.clone(), 201)
        .await
        .unwrap();
    assert_eq!(
        f.owner_post("/api/server-enrollments", "").await["requests"][0]["needs_install"],
        false
    );
    let review = json!({"request_id": request_id}).to_string();
    f.owner_post("/api/server-enrollments/10/finish", &review)
        .await;
    assert_eq!(
        f.post_ok("/api/guilds/10/config", "").await["enrollment_id"],
        replacement.id
    );
}

#[tokio::test]
async fn server_admin_enrollment_quota_serializes_competing_requests() {
    let f = Fixture::new(false).await;
    db::enroll_guild(&f.app.db, 10, 100).await.unwrap();
    db::grant_server_admin(&f.app.db, 42).await.unwrap();
    let (grant, _) = db::server_admin_enrollments(&f.app.db, 42).await.unwrap();
    let (a, b) = tokio::join!(
        db::request_server_enrollment(&f.app.db, 42, grant.grant_id.clone(), 10, "First".into()),
        db::request_server_enrollment(&f.app.db, 42, grant.grant_id, 20, "Second".into())
    );
    let (success, refused) = if a.is_ok() { (a, b) } else { (b, a) };
    assert!(success.unwrap());
    assert_eq!(
        refused.unwrap_err().downcast_ref::<db::ServerAdminError>(),
        Some(&db::ServerAdminError::Limit)
    );
    assert_eq!(
        db::server_admin_enrollments(&f.app.db, 42)
            .await
            .unwrap()
            .1
            .len(),
        1
    );
}

#[tokio::test]
async fn profile_offers_guild_install_to_owner_but_not_an_ungranted_user() {
    let client_id = "123456789012345678";
    let install_url = "https://discord.com/oauth2/authorize?client_id=123456789012345678&scope=bot%20applications.commands&integration_type=0&permissions=1099645922438";
    for (owner, expected) in [(true, Some(install_url)), (false, None)] {
        let f = Fixture::with_oauth_client_id(owner, client_id).await;
        let profile = f.me_ok().await;
        assert_eq!(profile["is_bot_owner"], owner);
        assert_eq!(profile["install_url"], json!(expected));
    }
}

#[tokio::test]
async fn owner_admin_management_updates_admission_and_revokes_the_reviewed_assignment() {
    let mut f = Fixture::new(true).await;
    let actor = 3_333_333_333_333_333_i64;
    db::grant_server_admin(&f.app.db, actor + 1).await.unwrap();
    let (revision, request_id) =
        seed_delegated_enrollment(&f.app.db, actor, 55, "Requested name", Some(99), false).await;
    db::enroll_guild(&f.app.db, 55, 100).await.unwrap();
    db::finish_server_enrollment(&f.app.db, 55, actor, request_id.clone())
        .await
        .unwrap();
    db::record_guild_join_info(&f.app.db, 55, "Observed server", None, None, 100)
        .await
        .unwrap();
    // The newer name comes from a server the bot has since left.
    db::enroll_guild(&f.app.db, 57, 200).await.unwrap();
    db::record_guild_join_info(&f.app.db, 57, "Left server", None, None, 200)
        .await
        .unwrap();
    for (guild, joined, name) in [(55, 100, "Old name"), (57, 200, "Ada")] {
        db::record_guild_adder(&f.app.db, guild, joined, &actor.to_string(), name)
            .await
            .unwrap();
    }
    f.retire(57, 200).await;

    // This server joined directly after migration, without enrollment approval.
    db::enroll_guild(&f.app.db, 56, 100).await.unwrap();
    assert_eq!(
        db::dashboard_guild_enrollment(&f.app.db, 56)
            .await
            .unwrap()
            .unwrap()
            .1,
        db::GuildDashboardAccess::Restricted
    );

    // Exercise the read-only API with the actual signed bot writer. Guild
    // enrollment fixtures are local database observations, without Discord.
    let bot = f.attach_save_writer().await;
    let actor_path = format!("/api/server-admins/{actor}");
    let revoke_path = format!("{actor_path}/servers/55");
    let directory = f.owner_post("/api/server-admins", "").await;
    let rows = directory["admins"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["user_id"], actor.to_string());
    assert_eq!(rows[0]["grant_id"], revision.as_str());
    assert_eq!(rows[0]["guilds"][0]["guild_id"], "55");
    assert_eq!(rows[0]["guilds"][0]["guild_name"], "Observed server");
    assert_eq!(rows[0]["guilds"][0]["status"], "active");
    assert_eq!(rows[1]["guilds"], json!([]));
    // The second admin has no saved name and stays in the list without one.
    assert_eq!(
        directory["names"],
        json!({actor.to_string(): {"display_name": "Ada", "username": null}})
    );
    // The bot saves the name of someone who has signed in, and the API still
    // prefers it once its own copy is gone.
    tests::seed_auth_caches(&f.app, actor as u64, Vec::new());
    let grant = json!({"user_id": actor.to_string()}).to_string();
    f.owner_ok("POST", "/api/server-admins/grant", &grant).await;
    account_name_saved(&f.app, actor, "tester").await;
    f.app.user_cache.clear();

    let limit = |n| json!({ "grant_id": revision, "server_limit": n }).to_string();
    f.owner_ok("PUT", &actor_path, &limit(0)).await;
    let limited = db::request_server_enrollment(
        &bot.db,
        actor,
        revision.clone(),
        56,
        "Direct install".into(),
    )
    .await
    .unwrap_err();
    assert_eq!(
        limited.downcast_ref::<db::ServerAdminError>(),
        Some(&db::ServerAdminError::Limit)
    );
    assert!(
        db::dashboard_guild_enrollment(&f.app.db, 55)
            .await
            .unwrap()
            .unwrap()
            .1
            .permits(actor as u64),
        "a zero cap keeps current access"
    );

    f.owner_ok("PUT", &actor_path, &limit(2)).await;

    // A directly installed server and an uninstalled server compete for the
    // one free slot through the same production admission transaction.
    let (left, right) = tokio::join!(
        db::request_server_enrollment(
            &bot.db,
            actor,
            revision.clone(),
            56,
            "Direct install".into()
        ),
        db::request_server_enrollment(&bot.db, actor, revision.clone(), 57, "New install".into()),
    );
    let (accepted, refused, free) = match (left, right) {
        (Ok(true), Err(error)) => (56, error, 57),
        (Err(error), Ok(true)) => (57, error, 56),
        applications => panic!("expected one available slot: {applications:?}"),
    };
    assert_eq!(
        refused.downcast_ref::<db::ServerAdminError>(),
        Some(&db::ServerAdminError::Limit)
    );

    f.owner_ok("PUT", &actor_path, &limit(1)).await;
    let directory = f.owner_post("/api/server-admins", "").await;
    assert_eq!(
        directory["names"],
        json!({actor.to_string(): {"display_name": "tester", "username": "tester"}})
    );
    let guilds = directory["admins"][0]["guilds"].as_array().unwrap();
    assert_eq!(
        guilds.len(),
        2,
        "lowering the limit keeps existing assignments"
    );
    assert_eq!(guilds[1]["status"], "pending");
    let admitted = guilds[1]["request_id"].as_str().unwrap();
    assert!(
        db::approve_server_enrollment(&bot.db, accepted, admitted.to_owned(), 101)
            .await
            .unwrap(),
        "an existing reservation can be approved above the lowered limit"
    );

    let action = db::enqueue_bot_action(
        &bot.db,
        55,
        actor,
        "1000_scoped-revoke",
        jmodguard::bot_actions::Action::Unban {
            user_id: 99,
            reason: "Test queued action".into(),
        },
        1_000,
        jmodguard::bot_actions::Limits::default(),
    )
    .await
    .unwrap();
    let claim = db::claim_bot_action(&bot.db, 1_000).await.unwrap().unwrap();
    assert_eq!(claim.id, action.id);
    assert!(db::begin_bot_action(&bot.db, &claim, 1_000).await.unwrap());
    let revoke_body = |req: &str| json!({ "grant_id": revision, "request_id": req }).to_string();
    f.owner_is("DELETE", &revoke_path, &revoke_body(&"0".repeat(32)), 409)
        .await;
    assert_eq!(
        db::bot_action_dispatch(&bot.db, &claim).await.unwrap(),
        db::BotActionDispatch::Ready
    );
    assert!(
        db::dashboard_guild_enrollment(&f.app.db, 55)
            .await
            .unwrap()
            .unwrap()
            .1
            .permits(actor as u64)
    );

    f.owner_ok("DELETE", &revoke_path, &revoke_body(&request_id))
        .await;
    let (membership, access) = db::dashboard_guild_enrollment(&f.app.db, 55)
        .await
        .unwrap()
        .unwrap();
    assert!(!access.permits(actor as u64));
    assert_eq!(access, db::GuildDashboardAccess::Restricted);

    f.owner_ok("PUT", &actor_path, &limit(2)).await;
    // Revocation frees the slot. The last allowed request after removal
    // can deliberately restore access to the same live membership.
    assert!(
        db::request_server_enrollment(&bot.db, actor, revision.clone(), 55, "Restored".into())
            .await
            .unwrap()
    );
    let (_, second_requests) = db::server_admin_enrollments(&f.app.db, actor)
        .await
        .unwrap();
    let restored_id = second_requests
        .iter()
        .find(|r| r.guild_id == 55)
        .unwrap()
        .request_id
        .clone();
    assert_ne!(restored_id, request_id);
    f.owner_is("DELETE", &revoke_path, &revoke_body(&request_id), 409)
        .await;
    db::approve_server_enrollment(&bot.db, 55, restored_id.clone(), 101)
        .await
        .unwrap();
    db::finish_server_enrollment(&bot.db, 55, actor, restored_id)
        .await
        .unwrap();
    let (restored, access) = db::dashboard_guild_enrollment(&f.app.db, 55)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(restored.id, membership.id);
    assert!(access.permits(actor as u64));
    assert_eq!(
        db::bot_action_dispatch(&bot.db, &claim).await.unwrap(),
        db::BotActionDispatch::PermissionRevoked
    );
    assert_eq!(second_requests.len(), 2);
    assert!(second_requests.iter().any(|r| r.guild_id == accepted));
    assert!(!second_requests.iter().any(|r| r.guild_id == free));

    let revoke = json!({"grant_id": revision}).to_string();
    f.owner_ok("DELETE", &actor_path, &revoke).await;
    assert_eq!(db::saved_account_names(&bot.db).await.unwrap(), []);
}

#[tokio::test]
async fn server_admin_management_denies_non_owner_mutations() {
    let f = Fixture::new(false).await;
    db::grant_server_admin(&f.app.db, 78).await.unwrap();
    let revision = db::server_admin_enrollments(&f.app.db, 78)
        .await
        .unwrap()
        .0
        .grant_id;
    for (method, path, body) in [
        (
            "PUT",
            "/api/server-admins/78",
            json!({"grant_id": revision, "server_limit": 7}),
        ),
        (
            "DELETE",
            "/api/server-admins/78/servers/55",
            json!({"grant_id": revision, "request_id": "2".repeat(32)}),
        ),
    ] {
        f.owner_is(method, path, &body.to_string(), 403).await;
    }
    assert_eq!(
        db::server_admin_enrollments(&f.app.db, 78)
            .await
            .unwrap()
            .0
            .server_limit,
        1
    );
}

#[tokio::test]
async fn owner_directory_serves_string_snowflakes_for_every_server() {
    let f = Fixture::enrolled(true, &[55, 56]).await;
    db::record_guild_join_info(&f.app.db, 55, "Alpha", Some("icon1"), Some(42), 5_000)
        .await
        .unwrap();
    db::record_guild_adder(&f.app.db, 55, 100, "77", "Ada")
        .await
        .unwrap();
    f.retire(56, 1_000).await;

    let body = f.owner_post("/api/owner-servers", "").await;
    let servers = body["servers"].as_array().unwrap();
    assert_eq!(servers.len(), 2);
    let active = servers.iter().find(|row| row["active"] == true).unwrap();
    let enrollment = f.enrollment(55).await;
    assert_eq!(active["guild_id"], "55");
    assert_eq!(active["name"], "Alpha");
    assert_eq!(active["icon_hash"], "icon1");
    assert_eq!(active["added_by"], "77");
    assert_eq!(active["added_by_name"], "Ada");
    assert_eq!(active["member_count"], 42);
    assert_eq!(active["enrollment_id"], enrollment.id.as_str());
    assert_eq!(active["joined_at_ns"], "100");
    let departed = servers.iter().find(|row| row["active"] == false).unwrap();
    assert_eq!(departed["guild_id"], "56");
    assert_eq!(departed["name"], Value::Null);

    f.enroll(57).await;
    let refreshed = f.owner_post("/api/owner-servers", "").await;
    let servers = refreshed["servers"].as_array().unwrap();
    assert_eq!(servers.len(), 3);
    assert!(
        servers
            .iter()
            .any(|r| r["guild_id"] == "57" && r["active"] == true)
    );
}

#[tokio::test]
async fn owner_directory_and_leave_reject_non_owner_sessions() {
    let f = Fixture::enrolled(false, &[55]).await;
    for (path, body, expected_error) in [
        (
            "/api/owner-servers",
            "",
            "bot owner or system admin required",
        ),
        (
            "/api/owner-servers/55/leave",
            r#"{"request_id":"1700000000_x"}"#,
            "bot owner required",
        ),
        (
            "/api/owner-servers/55/actions/anything",
            "",
            "bot owner required",
        ),
    ] {
        let reply = f.owner_post_is(path, body, 403).await;
        assert_eq!(reply["error"], expected_error, "{path}: {reply}");
    }
}

#[tokio::test]
async fn system_admin_can_add_a_bot_server_without_a_server_admin_grant() {
    let f = Fixture::with_oauth_client_id(false, "123456789012345678").await;
    let owner = f.session_cookie(99, None, None).await;
    let grant = r#"{"user_id":"42"}"#;

    f.as_post_ok(&owner, "/api/system-admins/grant", grant)
        .await;
    let me = f.owner_post("/api/me", "").await;
    assert_eq!(me["is_bot_owner"], false);
    assert_eq!(me["is_system_admin"], true);
    assert_eq!(
        me["can_enroll_server"], false,
        "no scoped server admin grant"
    );
    assert_eq!(
        me["install_url"].as_str(),
        oauth::guild_install_url("123456789012345678").as_deref()
    );

    assert_eq!(
        f.owner_post("/api/owner-servers", "").await,
        json!({"servers": []})
    );
    f.post_is("/api/owner-servers", "", 403).await;
    db::enroll_guild(&f.app.db, 10, 100).await.unwrap();
    let directory = f.owner_post("/api/owner-servers", "").await;
    assert_eq!(directory["servers"][0]["guild_id"], "10");
    assert_eq!(directory["servers"][0]["active"], true);
    f.req_err(
        "POST",
        "/api/guilds/10/config",
        "",
        403,
        "server_admin_access_denied",
    )
    .await;
    f.owner_post_is(
        "/api/owner-servers/10/leave",
        r#"{"request_id":"fixture"}"#,
        403,
    )
    .await;

    let admins = f.as_post_ok(&owner, "/api/system-admins", "").await;
    let revoke = json!({"grant_id": admins["admins"][0]["grant_id"]}).to_string();
    f.owner_as_ok(&owner, "DELETE", "/api/system-admins/42", &revoke)
        .await;
    f.as_post_ok(&owner, "/api/server-admins/grant", grant)
        .await;

    let me = f.owner_post("/api/me", "").await;
    assert_eq!(me["is_system_admin"], false);
    assert_eq!(
        me["can_enroll_server"], true,
        "only the scoped grant remains"
    );
    assert!(me["install_url"].is_null());
    f.owner_post_is("/api/owner-servers", "", 403).await;
}

#[tokio::test]
async fn owner_leave_admits_only_the_owner_against_an_active_enrollment() {
    let f = Fixture::enrolled(true, &[55]).await;
    let token = f.enrollment(55).await.id;

    // Owner against an unknown guild: the enrollment gate fires first.
    let (status, body) = f
        .owner_for(
            &f.cookie,
            "POST",
            "/api/owner-servers/56/leave",
            &format!(r#"{{"request_id":"{}"}}"#, action_key("b")),
            Some(&token),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        body["error"],
        "The bot has no active enrollment in this server."
    );

    // Owner against the enrolled guild: admitted and bound to the actor.
    let leave_request = action_key("c");
    let leave_body = format!(r#"{{"request_id":"{leave_request}"}}"#);
    let (status, job) = f
        .owner_for(
            &f.cookie,
            "POST",
            "/api/owner-servers/55/leave",
            &leave_body,
            Some(&token),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{job}");
    assert_eq!(job["state"], "pending");
    assert_eq!(job["actor_id"], "42");
    assert_eq!(job["action"]["kind"], "leave_guild");
    assert_eq!(job["guild_id"], "55");
    let action_id = job["id"].as_str().unwrap().to_owned();

    // A retry with the same request id is idempotent, not a duplicate.
    let (status, retry) = f
        .owner_for(
            &f.cookie,
            "POST",
            "/api/owner-servers/55/leave",
            &leave_body,
            Some(&token),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{retry}");
    assert_eq!(retry["id"], job["id"]);

    // The owner reads the queued receipt through the enrollment-bound read.
    let found = f
        .owner_post(&format!("/api/owner-servers/55/actions/{action_id}"), "")
        .await;
    assert_eq!(found["id"], job["id"]);

    // The directory receipt surface serves departures only: an admin's unban
    // receipt is not readable through it even with its exact id.
    let unban_key = action_key("unban-row");
    let unban_at = unban_key.split_once('_').unwrap().0.parse().unwrap();
    let unban = db::enqueue_bot_action(
        &f.app.db,
        55,
        42,
        &unban_key,
        jmodguard::bot_actions::Action::Unban {
            user_id: 500,
            reason: "dashboard unban".into(),
        },
        unban_at,
        f.app.cfg.actions.clone(),
    )
    .await
    .unwrap();
    f.owner_is(
        "POST",
        &format!("/api/owner-servers/55/actions/{}", unban.id),
        "",
        404,
    )
    .await;

    // Another guild cannot read the row through its own path.
    f.enroll(56).await;
    f.owner_post_is(
        &format!("/api/owner-servers/56/actions/{action_id}"),
        "",
        404,
    )
    .await;

    // A malformed request key never reaches the queue.
    let (status, invalid) = f
        .owner_for(
            &f.cookie,
            "POST",
            "/api/owner-servers/55/leave",
            r#"{"request_id":"bogus"}"#,
            Some(&token),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{invalid}");
    assert_eq!(invalid["code"], "action_request_invalid");
}

#[tokio::test]
async fn owner_leave_is_bound_to_the_membership_the_directory_showed() {
    let f = Fixture::enrolled(true, &[55]).await;
    let shown = f.enrollment(55).await.id;
    let body = format!(r#"{{"request_id":"{}"}}"#, action_key("stale"));
    let path = "/api/owner-servers/55/leave";

    // No membership token: refused before binding to whichever enrollment is active.
    let (status, refused) = f.owner_for(&f.cookie, "POST", path, &body, None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["code"], "action_enrollment_changed");

    // The owner loaded membership A; the bot then left and rejoined as B.
    f.retire(55, 100).await;
    db::enroll_test_dashboard_guild(&f.app.db, 55, 200)
        .await
        .unwrap();
    let current = f.enrollment(55).await;
    assert_ne!(current.id, shown);
    let (status, stale) = f
        .owner_for(&f.cookie, "POST", path, &body, Some(&shown))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{stale}");
    assert_eq!(stale["code"], "action_enrollment_changed");
    assert!(
        db::claim_bot_action(&f.app.db, 0).await.unwrap().is_none(),
        "a stale intent never queues a departure for the new membership"
    );

    // After a refresh the owner's deliberate request for B is admitted.
    let (status, admitted) = f
        .owner_for(&f.cookie, "POST", path, &body, Some(&current.id))
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{admitted}");
}

#[tokio::test]
async fn platform_member_totals_distinguish_empty_unavailable_and_incomplete_fleets() {
    let f = Fixture::new(true).await;
    let members_path = "/api/platform/analytics/members";
    let empty = f.owner_post(members_path, "").await;
    assert_eq!(empty["status"], "complete", "{empty}");
    assert_eq!(empty["servers"], 0);
    assert_eq!(empty["current"], 0);
    assert_eq!(empty["snapshot_guild_ids"], json!([]));

    f.enroll(10).await;
    let unavailable = f.owner_post(members_path, "").await;
    assert_eq!(unavailable["status"], "unavailable", "{unavailable}");
    assert_eq!(unavailable["guilds_unavailable"], 1);
    assert_eq!(unavailable["snapshot_guild_ids"], json!(["10"]));

    let enrollment = f.activate(10).await;
    let not_started = f.owner_post(members_path, "").await;
    assert_eq!(not_started["status"], "partial", "{not_started}");
    assert_eq!(not_started["guilds_counted"], 1);
    assert_eq!(not_started["guilds_unavailable"], 0);
    assert_eq!(not_started["guilds_incomplete"], 1);
    assert_eq!(not_started["by_guild"]["10"]["current"], 0);
    assert_eq!(not_started["by_guild"]["10"]["coverage"], "not_started");

    assert_eq!(
        f.post_ok("/api/guilds/10/analytics", "").await["members"]["coverage"],
        "not_started"
    );

    let (store, scope) = f.app.tenant.live(enrollment).await.unwrap();
    // Keep the queued fixture below the stall age regardless of when the test runs.
    store
        .initialize_member_directory(scope, 42, i64::MAX)
        .await
        .unwrap();
    let importing = f.owner_post(members_path, "").await;
    assert_eq!(importing["by_guild"]["10"]["coverage"], "importing");
}

struct PlatformDirectoryHold {
    reached: tokio::sync::oneshot::Sender<()>,
    resume: tokio::sync::oneshot::Receiver<()>,
}

thread_local! {
    static PLATFORM_DIRECTORY_HOLD: std::cell::RefCell<Option<PlatformDirectoryHold>> =
        const { std::cell::RefCell::new(None) };
}

pub(super) async fn before_platform_directory_totals() {
    if let Some(hold) = PLATFORM_DIRECTORY_HOLD.with_borrow_mut(Option::take) {
        hold.reached.send(()).unwrap();
        hold.resume.await.unwrap();
    }
}

#[tokio::test]
async fn platform_history_skips_tenant_reads_while_member_totals_are_pending() {
    let sql = Arc::new(db::StartupProbe::default());
    let _probe = db::enter_startup_probe(Some(Arc::clone(&sql)));
    let f = Fixture::activated(true, &[10]).await;

    let (reached, started) = tokio::sync::oneshot::channel();
    let (release, resume) = tokio::sync::oneshot::channel();
    PLATFORM_DIRECTORY_HOLD.with_borrow_mut(|slot| {
        *slot = Some(PlatformDirectoryHold { reached, resume });
    });
    let before_members = probe_statements(&sql, "guild ");
    let mut members = Box::pin(f.owner_for(
        &f.cookie,
        "POST",
        "/api/platform/analytics/members",
        "",
        None,
    ));
    tokio::select! {
        result = &mut members => panic!("the directory query should wait: {result:?}"),
        started = tokio::time::timeout(std::time::Duration::from_secs(5), started) => {
            started.expect("the request did not reach the guild store").unwrap();
        }
    }
    let pending_members = probe_statements(&sql, "guild ");
    assert!(
        pending_members > before_members,
        "the member request reached the real store"
    );
    for days in [30, 7, 90] {
        let path = format!("/api/platform/analytics?days={days}&include_members=false");
        let history =
            tokio::time::timeout(std::time::Duration::from_secs(5), f.owner_post(&path, ""))
                .await
                .expect("history should return before the member request finishes");
        assert_eq!(history["series"].as_array().unwrap().len(), days);
        assert!(history.get("members").is_none());
        assert_eq!(
            probe_statements(&sql, "guild "),
            pending_members,
            "range {days}"
        );
    }

    release.send(()).unwrap();
    let (status, mut totals) = members.await;
    assert_eq!(status, StatusCode::OK, "{totals}");
    assert_eq!(totals["status"], "partial");
    assert_eq!(
        totals.as_object_mut().unwrap().remove("snapshot_guild_ids"),
        Some(json!(["10"]))
    );
    assert!(
        probe_statements(&sql, "guild ") > pending_members,
        "the released store query was observed"
    );

    let legacy = f.owner_post("/api/platform/analytics?days=7", "").await;
    assert_eq!(legacy["series"].as_array().unwrap().len(), 7);
    assert_eq!(legacy["members"], totals);
}

#[tokio::test]
async fn platform_analytics_accepts_only_dashboard_ranges() {
    let f = Fixture::enrolled(true, &[10]).await;
    for days in [7, 30, 90] {
        let body = f
            .owner_post(&format!("/api/platform/analytics?days={days}"), "")
            .await;
        assert_eq!(body["window_days"], days);
        assert_eq!(body["series"].as_array().unwrap().len() as i64, days);
        assert_eq!(body["guilds"][0]["guild_id"], "10", "{body}");
        assert_eq!(body["guilds"][0]["active"], true);
        assert!(body["previous"].is_object(), "{body}");
    }
    let body = f.owner_post("/api/platform/analytics", "").await;
    assert_eq!(body["window_days"], 30, "the default range is 30 days");
    let body = f
        .owner_post_is("/api/platform/analytics?days=14", "", 400)
        .await;
    assert_eq!(body["error"], "analytics range must be 7, 30 or 90 days");

    let other = Fixture::new(false).await;
    for path in [
        "/api/platform/analytics?days=7",
        "/api/platform/analytics?days=7&include_members=false",
    ] {
        other.owner_post_is(path, "", 403).await;
    }
}

fn member_guild(id: u64) -> oauth::DiscordGuild {
    oauth::DiscordGuild {
        permissions: Some(oauth::PermissionsField::Number(0)),
        ..managed_guild(id)
    }
}

/// Become a plain member (no Manage Server) of both fixture guilds.
async fn demote_to_member(f: &Fixture) {
    expire_auth_cache(&f.app, GUILD_AUTH_CACHE_TTL).await;
    f.set_guilds(vec![member_guild(10), member_guild(20)]);
}

async fn expire_member_roles(app: &ApiState) {
    let slots: Vec<_> = app.member_roles.lock().values().map(Arc::clone).collect();
    for slot in slots {
        if let Some((at, ..)) = &mut *slot.lock().await {
            *at = std::time::Instant::now()
                .checked_sub(MEMBER_ROLES_TTL)
                .unwrap();
        }
    }
}

async fn set_access_roles(f: &Fixture, guild: i64, roles: Vec<db::guild_data::AccessRole>) {
    let (store, scope) = f.live(guild).await;
    let revision = store.tenant_settings(scope.clone()).await.unwrap().revision;
    store
        .set_access_roles(scope, &revision, roles)
        .await
        .unwrap();
}

#[tokio::test]
async fn dashboard_role_cannot_use_settings_routes() {
    use db::guild_data::AccessLevel;
    use serde_json::json;

    let f = Fixture::new(false).await;
    let enrollment = f.enroll_and_activate(10).await;

    let badword = f
        .json_ok(
            "POST",
            "/api/guilds/10/badwords",
            &json!({"pattern":"saved"}),
        )
        .await;
    let spam = f
        .json_ok(
            "POST",
            "/api/guilds/10/known-spam",
            &json!({"kind":"sample","value":"a saved spam sample"}),
        )
        .await;
    let saved_hash = "a".repeat(64);
    f.json_ok(
        "POST",
        "/api/guilds/10/known-bad-images",
        &json!({"hash":saved_hash}),
    )
    .await;
    let action = f
        .json_is(
            "PUT",
            "/api/guilds/10/logchannels/message_edit",
            &json!({"channel_id":"55","request_id":action_key("cancel")}),
            202,
        )
        .await;

    demote_to_member(&f).await;
    f.discord.member_roles.lock().insert(10, vec!["555".into()]);
    set_access_roles(&f, 10, vec![access_role(555, AccessLevel::Dashboard)]).await;

    let badword_path = format!("badwords/{}", badword["id"]);
    let spam_path = format!("known-spam/{}", spam["id"]);
    let image_path = format!("known-bad-images/{saved_hash}");
    let action_path = format!("actions/{}", action["id"].as_str().unwrap());
    let rules = jmodguard::defaults::default_rules();
    let rule = rules.iter().find(|r| r.name == "Message velocity").unwrap();
    let routes = [
        ("PUT", "settings", json!({"prefix":"?"}), StatusCode::OK),
        (
            "PUT",
            "rules/velocity",
            json!({"data":rule}),
            StatusCode::OK,
        ),
        ("DELETE", "rules/velocity", json!({}), StatusCode::OK),
        ("POST", "badwords", json!({"pattern":"new"}), StatusCode::OK),
        ("DELETE", &badword_path, json!(null), StatusCode::OK),
        (
            "PUT",
            "templates/message_edit",
            json!({"template":"fixture"}),
            StatusCode::OK,
        ),
        (
            "DELETE",
            "templates/message_edit",
            json!({}),
            StatusCode::OK,
        ),
        (
            "PUT",
            "logfilters/message_edit",
            json!({"users":["55"],"channels":[]}),
            StatusCode::OK,
        ),
        (
            "PUT",
            "logchannels/member_leave",
            json!({"channel_id":"56","request_id":action_key("set")}),
            StatusCode::ACCEPTED,
        ),
        (
            "DELETE",
            "logchannels/member_join",
            json!({"request_id":action_key("clear")}),
            StatusCode::ACCEPTED,
        ),
        (
            "POST",
            "known-bad-images",
            json!({"hash":"b".repeat(64)}),
            StatusCode::OK,
        ),
        ("DELETE", &image_path, json!(null), StatusCode::OK),
        (
            "POST",
            "known-spam",
            json!({"kind":"sample","value":"a new spam sample"}),
            StatusCode::OK,
        ),
        ("DELETE", &spam_path, json!(null), StatusCode::OK),
        (
            "POST",
            "testbadwords",
            json!({"sample":"saved"}),
            StatusCode::OK,
        ),
        (
            "POST",
            "testregex",
            json!({"pattern":"saved","sample":"saved"}),
            StatusCode::OK,
        ),
        ("POST", "server-names", json!(null), StatusCode::OK),
        ("DELETE", &action_path, json!(null), StatusCode::OK),
    ];

    let version = db::get_config_version(&f.app.db).await.unwrap();
    let jobs = || async {
        json!(
            db::recent_enrolled_bot_actions(&f.app.db, &enrollment)
                .await
                .unwrap()
        )
    };
    let before_jobs = jobs().await;
    for (method, path, body, _) in &routes {
        let full = format!("/api/guilds/10/{path}");
        let raw = if body.is_null() {
            String::new()
        } else {
            body.to_string()
        };
        if *path == action_path {
            let reply = f.req_is(method, &full, &raw, 400).await;
            assert_eq!(reply["error"], "action not available");
        } else {
            f.req_err(method, &full, &raw, 403, "guild_access_denied")
                .await;
        }
        assert_eq!(
            db::get_config_version(&f.app.db).await.unwrap(),
            version,
            "{method} {path}"
        );
        assert_eq!(jobs().await, before_jobs, "{method} {path}");
    }

    set_access_roles(&f, 10, vec![access_role(555, AccessLevel::Settings)]).await;
    for (method, path, body, expected) in routes {
        let full = format!("/api/guilds/10/{path}");
        let raw = if body.is_null() {
            String::new()
        } else {
            body.to_string()
        };
        f.req_is(method, &full, &raw, expected.as_u16()).await;
    }
    assert_eq!(f.prefix(10).await, "?");
    assert_ne!(jobs().await, before_jobs);
}

#[tokio::test]
async fn role_mapped_moderator_reaches_only_that_guild_at_its_level() {
    use db::guild_data::AccessLevel;
    let f = Fixture::activated(false, &[10, 20]).await;

    // A Manage Server admin maps a role through the API.
    let loaded = f.post_ok("/api/guilds/10/access-roles", "").await;
    assert_eq!(loaded["roles"], json!([]));
    f.json_ok(
        "PUT",
        "/api/guilds/10/access-roles",
        &json!({
            "roles": [{"role_id": "555", "level": "dashboard"}],
            "revision": loaded["revision"],
        }),
    )
    .await;
    let loaded = f.get_ok("/api/guilds/10/access-roles").await;
    assert_eq!(
        loaded["roles"],
        json!([{"role_id": "555", "level": "dashboard"}])
    );

    // The same account without Manage Server, holding role 555 in both guilds.
    demote_to_member(&f).await;
    f.discord
        .member_roles
        .lock()
        .extend([(10, vec!["555".to_owned()]), (20, vec!["555".to_owned()])]);
    let me = f.me_ok().await;
    assert_eq!(
        me["guilds"],
        json!([{
            "id": "10", "name": "fixture", "icon": null, "manage": false, "access": "dashboard",
            "can_ban_members": false, "can_delete_cases": false, "can_handle_deletions": false,
            "enrolled": true
        }])
    );
    assert_eq!(me["role_scope_missing"], false);

    for path in [
        "/api/guilds/10/config",
        "/api/guilds/10/stats",
        "/api/guilds/10/analytics",
        "/api/guilds/10/cases",
        "/api/guilds/10/members",
        "/api/guilds/10/events",
        "/api/guilds/10/actions",
    ] {
        f.post_ok(path, "").await;
    }
    assert_eq!(
        f.post_ok("/api/guilds/10/members/names", r#"{"user_ids":["123"]}"#)
            .await,
        json!({})
    );
    f.req_err(
        "POST",
        "/api/guilds/20/members/names",
        r#"{"user_ids":["123"]}"#,
        400,
        "guild_access_denied",
    )
    .await;

    // A hidden control is not enough: the API refuses the edit itself.
    f.req_err(
        "PUT",
        "/api/guilds/10/settings",
        r#"{"prefix":"?"}"#,
        403,
        "guild_access_denied",
    )
    .await;
    // Picker names serve the rule editors, which need the settings level.
    f.req_err(
        "POST",
        "/api/guilds/10/server-names",
        "",
        403,
        "guild_access_denied",
    )
    .await;
    // Another guild, owner-only routes and Manage Server routes stay closed.
    let not_manager = "you cannot manage this server (needs MANAGE_GUILD permission)";
    let not_owner = "global config requires the configured bot owner (bot.owner_id)";
    for (method, path, body, error) in [
        ("POST", "/api/guilds/20/stats", "", not_manager),
        ("POST", "/api/guilds/0/config", "", not_owner),
        ("POST", "/api/guilds/10/access-roles", "", not_manager),
        (
            "POST",
            "/api/guilds/10/copy",
            r#"{"from_guild_id":20,"sections":["all"]}"#,
            not_manager,
        ),
        (
            "POST",
            "/api/guilds/10/member-sync/actions",
            r#"{"request_id":"0123456789abcdef0123456789abcdef","operation":"reconcile"}"#,
            not_manager,
        ),
    ] {
        let body = f.req_is(method, path, body, 400).await;
        assert_eq!(body["error"], error, "{path}");
        if path == "/api/guilds/20/stats" {
            assert_eq!(body["code"], "guild_access_denied");
        }
    }
    let (status, body) = f.request("POST", "/api/updates", "").await;
    assert!(
        matches!(
            status,
            StatusCode::FORBIDDEN | StatusCode::UNAUTHORIZED | StatusCode::BAD_REQUEST
        ) && body.to_string().contains("owner"),
        "{status} {body}"
    );

    // Settings level may edit configuration, still not Manage Server work.
    set_access_roles(&f, 10, vec![access_role(555, AccessLevel::Settings)]).await;
    f.put_ok("/api/guilds/10/settings", r#"{"prefix":"?"}"#)
        .await;
    f.post_ok(
        "/api/guilds/10/badwords",
        r#"{"scope":"guild","pattern":"settings-role"}"#,
    )
    .await;
    // Global targets through a guild path stay owner-only.
    let body = f
        .req_is(
            "POST",
            "/api/guilds/10/badwords",
            r#"{"scope":"global","pattern":"settings-role-global"}"#,
            400,
        )
        .await;
    assert_eq!(body["error"], not_owner);
    let roles = json!({"roles": [], "revision": "0".repeat(32)}).to_string();
    let grant = json!({"scope": "guild", "data": {
        "name": "grant",
        "permission": "everyone",
        "behavior": {"kind": "plan", "params": {"steps": [{"type": "add_role", "role_id": "777"}]}},
    }})
    .to_string();
    let mut ban = crate::defaults::effective_builtin_command("ban", None).unwrap();
    ban.grant_roles = vec![555];
    let grant_ban = json!({"scope": "guild", "data": ban}).to_string();
    let note = json!({"entry_id": "a".repeat(32), "text": "note"}).to_string();
    for (method, path, body) in [
        ("PUT", "/api/guilds/10/access-roles", roles.as_str()),
        ("POST", "/api/guilds/10/commands", grant.as_str()),
        ("PUT", "/api/guilds/10/commands/ban", grant_ban.as_str()),
        (
            "DELETE",
            "/api/guilds/10/commands/ban",
            r#"{"scope":"guild"}"#,
        ),
        ("POST", "/api/guilds/10/cases/abc/history", note.as_str()),
        ("DELETE", "/api/guilds/10/cases/abc", ""),
        ("PUT", "/api/guilds/10/case-delete-roles", roles.as_str()),
    ] {
        let reply = f.req_is(method, path, body, 400).await;
        assert_eq!(reply["error"], not_manager, "{path}");
    }

    // Roles are reused for the TTL, then a removed role loses access.
    let calls = f.member_calls();
    f.discord.member_roles.lock().insert(10, Vec::new());
    f.post_ok("/api/guilds/10/stats", "").await;
    assert_eq!(f.member_calls(), calls);
    expire_member_roles(&f.app).await;
    f.post_is("/api/guilds/10/stats", "", 400).await;
    assert_eq!(f.member_calls(), calls + 1);

    // A gateway role change for this member reads the roles again at once.
    f.discord.member_roles.lock().insert(10, vec!["555".into()]);
    expire_member_roles(&f.app).await;
    f.post_ok("/api/guilds/10/stats", "").await;
    assert_eq!(f.member_calls(), calls + 2);
    f.discord.member_roles.lock().insert(10, Vec::new());
    db::record_access_marks(&f.app.db, vec![], vec![(10, 42)])
        .await
        .unwrap();
    f.post_is("/api/guilds/10/stats", "", 400).await;
    assert_eq!(f.member_calls(), calls + 3);
}

#[tokio::test]
async fn role_access_fails_closed_without_the_member_scope() {
    use db::guild_data::AccessLevel;
    let f = Fixture::activated(false, &[10]).await;
    set_access_roles(&f, 10, vec![access_role(555, AccessLevel::Settings)]).await;
    demote_to_member(&f).await;
    f.discord
        .member_roles
        .lock()
        .insert(10, vec!["555".to_owned()]);
    set_flag(&f.discord.member_unauthorized, true);
    f.req_err(
        "POST",
        "/api/guilds/10/stats",
        "",
        403,
        "member_scope_missing",
    )
    .await;
    let me = f.me_ok().await;
    assert_eq!(me["guilds"], json!([]));
    assert_eq!(me["role_scope_missing"], true);
    // The session itself stays signed in.
    f.me_ok().await;
}

#[tokio::test]
async fn ban_members_moderator_with_a_settings_role_sees_its_log_channel_work() {
    use db::guild_data::AccessLevel;
    for can_ban in [false, true] {
        let f = Fixture::activated(false, &[10]).await;
        set_access_roles(&f, 10, vec![access_role(555, AccessLevel::Settings)]).await;
        expire_auth_cache(&f.app, GUILD_AUTH_CACHE_TTL).await;
        f.set_guild_perms(&[10], if can_ban { 1 << 2 } else { 0 });
        f.discord
            .member_roles
            .lock()
            .insert(10, vec!["555".to_owned()]);
        let log = f
            .json_is(
                "PUT",
                "/api/guilds/10/logchannels/message_edit",
                &json!({"request_id": action_key("log"), "channel_id": "123"}),
                202,
            )
            .await;
        let history = f.post_ok("/api/guilds/10/actions", "").await;
        assert_eq!(history.as_array().unwrap().len(), 1);
        assert_eq!(history[0]["id"], log["id"]);
        let path = format!("/api/guilds/10/actions/{}", log["id"].as_str().unwrap());
        if can_ban {
            // Ban Members alone must neither disclose nor cancel log-channel work.
            set_access_roles(&f, 10, Vec::new()).await;
            assert_eq!(f.post_ok("/api/guilds/10/actions", "").await, json!([]));
            assert!(f.request("DELETE", &path, "").await.0.is_client_error());
            set_access_roles(&f, 10, vec![access_role(555, AccessLevel::Settings)]).await;
        }
        f.del_ok(&path, "").await;
    }
}

async fn dashboard_role_fixture() -> Fixture {
    let f = Fixture::activated(false, &[10]).await;
    set_access_roles(
        &f,
        10,
        vec![access_role(555, db::guild_data::AccessLevel::Dashboard)],
    )
    .await;
    f
}

#[tokio::test]
async fn role_cache_stays_bounded_with_live_entries() {
    let f = dashboard_role_fixture().await;
    demote_to_member(&f).await;
    f.discord.member_roles.lock().insert(10, vec!["555".into()]);
    let cached_at = f.app.user_cache.get(&42).unwrap().0;
    for i in 0..MEMBER_ROLES_MAX_ENTRIES {
        f.app.member_roles.lock().insert(
            (1000 + i as u64, 10),
            Arc::new(tokio::sync::Mutex::new(Some((cached_at, vec![555], 0)))),
        );
    }
    f.post_ok("/api/guilds/10/stats", "").await;
    assert!(f.app.member_roles.lock().len() <= MEMBER_ROLES_MAX_ENTRIES);
}

#[tokio::test]
async fn role_discovery_reports_failure_and_recovers_without_signing_out() {
    let f = dashboard_role_fixture().await;
    // Joined, but without a guild store yet: no role can be mapped there.
    f.enroll(20).await;
    demote_to_member(&f).await;
    f.discord.member_roles.lock().insert(10, vec!["555".into()]);
    set_flag(&f.discord.member_failed, true);
    let failure = |reason: &str| {
        json!([{"check": "role_access", "guild_id": "10", "guild_name": "fixture",
            "reason": reason, "retry_after": null}])
    };
    let me = f.me_ok().await;
    assert_eq!(me["role_discovery_incomplete"], true);
    assert_eq!(me["discovery_failures"], failure("discord_unavailable"));
    assert_eq!(me["guilds"], json!([]));
    set_flag(&f.discord.member_failed, false);
    let me = f.me_ok().await;
    assert_eq!(me["role_discovery_incomplete"], false);
    assert_eq!(me["discovery_failures"], json!([]));
    assert_eq!(me["guilds"][0]["id"], "10");
    f.exec_guild_sql("ALTER TABLE guild_tenant_settings RENAME TO unreadable", ())
        .await;
    let me = f.me_ok().await;
    assert_eq!(me["discovery_failures"], failure("database_unavailable"));
}

#[tokio::test]
async fn role_discovery_retries_member_429_after_cooldown_and_keeps_manage_access_visible() {
    let mut f = dashboard_role_fixture().await;
    *f.discord.guilds.lock() = vec![member_guild(10), managed_guild(20)];
    f.discord.member_roles.lock().insert(10, vec!["555".into()]);
    *f.discord.retry_after.lock() = "120".into();
    set_flag(&f.discord.member_rate_limited, true);
    f.app.oauth.freeze_test_time();

    login_without_cached_discord_data(&mut f).await;
    for _ in 0..2 {
        let me = f.me_ok().await;
        assert_eq!(me["role_discovery_incomplete"], true);
        assert_eq!(me["discovery_failures"][0]["reason"], "rate_limited");
        assert_eq!(me["discovery_failures"][0]["retry_after"], 120);
        assert_eq!(me["guilds"].as_array().unwrap().len(), 1);
        assert_eq!(me["guilds"][0]["id"], "20");
    }
    assert_eq!(f.calls(), 1);
    assert_eq!(f.member_calls(), 1);
    let deadlines = super::discord_retry::load_deadlines(&f.app.db).unwrap();
    assert_eq!(
        deadlines.keys().map(String::as_str).collect::<Vec<_>>(),
        ["r:42:10"]
    );
    f.post_is("/api/guilds/10/stats", "", 429).await;

    clear_oauth_budget(&f);
    set_flag(&f.discord.member_rate_limited, false);
    let me = f.me_ok().await;
    assert_eq!(me["role_discovery_incomplete"], false);
    assert_eq!(me["guilds"][0]["id"], "10");
    assert_eq!(me["guilds"][0]["access"], "dashboard");
    assert_eq!(f.member_calls(), 2);
}

#[tokio::test]
async fn role_discovery_has_one_total_deadline() {
    use db::guild_data::AccessLevel;
    let f = Fixture::activated(false, &[10, 11, 12, 13, 14, 15]).await;
    for guild in 10..15 {
        set_access_roles(&f, guild, vec![access_role(555, AccessLevel::Dashboard)]).await;
    }
    // Kick Members alone opens Deletions in a server whose own check never started.
    let mut guilds: Vec<_> = (10..16).map(member_guild).collect();
    guilds[5].permissions = Some(oauth::PermissionsField::Number(1 << 1));
    f.set_guilds(guilds);
    f.discord.member_delay.store(15_000, Ordering::SeqCst);
    let me = tokio::time::timeout(std::time::Duration::from_secs(7), f.me_ok())
        .await
        .expect("discovery must not wait for each OAuth request timeout");
    assert_eq!(me["role_discovery_incomplete"], true);
    let failures = me["discovery_failures"].as_array().unwrap();
    assert_eq!(failures.len(), 6);
    assert!(failures.iter().all(|f| f["reason"] == "timed_out"), "{me}");
    let listed = &me["guilds"].as_array().unwrap()[..];
    assert!(matches!(listed, [guild] if guild["id"] == "15"), "{me}");
}

#[tokio::test]
async fn access_role_limit_rejects_oversized_requests_without_changing_mappings() {
    let f = Fixture::activated(false, &[10]).await;
    let loaded = f.post_ok("/api/guilds/10/access-roles", "").await;
    let roles: Vec<_> = (100..133)
        .map(|id| json!({"role_id":id.to_string(), "level":"dashboard"}))
        .collect();
    f.json_is(
        "PUT",
        "/api/guilds/10/access-roles",
        &json!({"roles":roles,"revision":loaded["revision"]}),
        400,
    )
    .await;
    assert_eq!(f.post_ok("/api/guilds/10/access-roles", "").await, loaded);
    let saved = f
        .json_ok(
            "PUT",
            "/api/guilds/10/access-roles",
            &json!({"roles":&roles[..32],"revision":loaded["revision"]}),
        )
        .await;
    assert_eq!(saved["roles"].as_array().unwrap().len(), 32);
}

#[tokio::test]
async fn case_removal_role_ids_require_administrator_or_server_owner() {
    use db::guild_data::AccessLevel;
    let probe = Arc::new(db::StartupProbe::default());
    let _probe = db::enter_startup_probe(Some(Arc::clone(&probe)));
    let f = Fixture::activated(false, &[10]).await;
    let (store, scope) = f.live(10).await;
    let revision = store.tenant_settings(scope.clone()).await.unwrap().revision;
    store
        .set_case_delete_roles(scope, &revision, vec![777])
        .await
        .unwrap();
    set_access_roles(&f, 10, vec![access_role(555, AccessLevel::Settings)]).await;
    f.discord.member_roles.lock().insert(10, vec!["555".into()]);
    for kind in [
        "administrator",
        "administrator_manager",
        "owner",
        "manage",
        "settings",
        "dashboard",
    ] {
        if kind == "dashboard" {
            set_access_roles(&f, 10, vec![access_role(555, AccessLevel::Dashboard)]).await;
        }
        let mut guild = member_guild(10);
        guild.owner = kind == "owner";
        guild.permissions = Some(oauth::PermissionsField::Number(match kind {
            "administrator" => 1 << 3,
            "administrator_manager" => (1 << 3) | (1 << 5),
            "manage" => 1 << 5,
            _ => 0,
        }));
        expire_auth_cache(&f.app, GUILD_AUTH_CACHE_TTL).await;
        f.set_guilds(vec![guild]);
        let privileged = matches!(kind, "administrator" | "administrator_manager" | "owner");
        let expected_case_roles = if privileged {
            json!(["777"])
        } else {
            json!([])
        };
        let mut case_revision = Value::Null;
        for method in ["GET", "POST"] {
            let body = f
                .req_is(method, "/api/guilds/10/case-delete-roles", "", 200u16)
                .await;
            assert_eq!(body["can_delete"], privileged);
            assert_eq!(body["roles"], expected_case_roles, "{kind}");
            case_revision = body["revision"].clone();
        }

        let combined_path = "/api/guilds/10/access-roles?include_case_delete_roles=true";
        let before = probe_statements(&probe, "guild db/guild_data/tenant_settings:");
        let (status, combined) = f.request("POST", combined_path, "").await;
        let combined_statements =
            probe_statements(&probe, "guild db/guild_data/tenant_settings:") - before;
        if matches!(kind, "administrator_manager" | "owner" | "manage") {
            assert_eq!(status, StatusCode::OK, "{kind}: {combined}");
            assert_eq!(combined["case_delete_roles"], expected_case_roles, "{kind}");
            assert_eq!(combined["revision"], case_revision);
            let before = probe_statements(&probe, "guild db/guild_data/tenant_settings:");
            let legacy = f.post_ok("/api/guilds/10/access-roles", "").await;
            assert!(legacy.get("case_delete_roles").is_none());
            assert_eq!(combined["roles"], legacy["roles"]);
            assert_eq!(
                combined["roles"],
                json!([{"role_id":"555","level":"settings"}])
            );
            assert_eq!(combined["ttl_secs"], legacy["ttl_secs"]);
            assert_eq!(combined["revision"], legacy["revision"]);
            assert!(combined_statements > 0);
            assert_eq!(
                combined_statements,
                probe_statements(&probe, "guild db/guild_data/tenant_settings:") - before
            );
            f.token_err(
                "POST",
                combined_path,
                "",
                Some("earlier-membership"),
                409,
                "guild_enrollment_changed",
            )
            .await;
        } else {
            assert_eq!(status, StatusCode::BAD_REQUEST, "{kind}: {combined}");
            assert_eq!(combined["code"], "guild_access_denied");
            assert_eq!(combined_statements, 0);
        }
    }
}

#[tokio::test]
async fn member_names_read_one_bounded_batch_from_the_loaded_guild() {
    use serde_json::json;

    let f = Fixture::activated(false, &[10, 20]).await;
    let named = 9_007_199_254_740_993_i64;
    let nameless = named + 1;
    let other_guild_only = named + 2;
    for (guild, rows) in [
        (10, [(named, "Local nickname"), (nameless, "")]),
        (
            20,
            [
                (named, "Different nickname"),
                (other_guild_only, "Other member"),
            ],
        ),
    ] {
        let (store, scope) = f.live(guild).await;
        store
            .initialize_member_directory(scope.clone(), 42, 1_000)
            .await
            .unwrap();
        for (user_id, nickname) in rows {
            observe_test_member(
                &store,
                &scope,
                user_id,
                (Some(""), Some(""), Some(nickname)),
                (900, 1_500),
            )
            .await;
        }
    }

    let path = "/api/guilds/10/members/names";
    let before = f.member_calls();
    let mut ids = vec![
        named.to_string(),
        nameless.to_string(),
        named.to_string(),
        other_guild_only.to_string(),
        "0".into(),
        u64::MAX.to_string(),
    ];
    ids.extend((100..119).map(|id| id.to_string()));
    let request = json!({"user_ids": ids}).to_string();
    let names = f.post_ok(path, &request).await;
    assert_eq!(
        names,
        json!({
            named.to_string(): "Local nickname",
            nameless.to_string(): nameless.to_string(),
        })
    );
    let detail = f
        .post_ok(&format!("/api/guilds/10/members/{nameless}"), "")
        .await;
    assert_eq!(names[nameless.to_string()], detail["display_name"]);
    assert_eq!(
        f.post_ok("/api/guilds/20/members/names", &request).await,
        json!({
            named.to_string(): "Different nickname",
            other_guild_only.to_string(): "Other member",
        })
    );
    assert_eq!(f.member_calls(), before);

    let empty_bodies = [
        r#"{"user_ids":[]}"#,
        r#"{"user_ids":["0","18446744073709551615"]}"#,
    ];
    for body in empty_bodies {
        assert_eq!(f.post_ok(path, body).await, json!({}));
    }
    let oversized = json!({"user_ids": vec![named.to_string(); 26]});
    f.json_is("POST", path, &oversized, 400).await;

    let wrong_guild = f.enrollment(20).await;
    for token in [None, Some(wrong_guild.id.as_str())] {
        for body in [request.as_str()].into_iter().chain(empty_bodies) {
            f.token_err("POST", path, body, token, 409, "guild_enrollment_changed")
                .await;
        }
    }
}

#[tokio::test]
async fn server_names_serve_the_bot_snapshot_with_string_ids_and_no_discord_call() {
    let f = Fixture::activated(true, &[10]).await;
    assert_eq!(
        f.post_ok("/api/guilds/10/server-names", "").await,
        json!({
            "roles": [],
            "channels": [],
            "media_preset_channel_kinds": ["text", "announcement", "voice", "stage"],
        })
    );

    let (store, scope) = f.live(10).await;
    let names = db::guild_data::ServerNames {
        roles: vec![db::guild_data::ServerRoleName {
            id: "9007199254740993".into(),
            name: "Moderators".into(),
            color: 0x3498db,
            position: 3,
            managed: false,
        }],
        channels: vec![db::guild_data::ServerChannelName {
            id: "9007199254740995".into(),
            name: "general".into(),
            kind: "text".into(),
            parent_id: None,
            position: 0,
        }],
        observed_at_ms: None,
        onboarding_trap: Some(db::guild_data::OnboardingTrapSetup {
            bot_can_kick: Some(false),
            roles_at_or_above_bot: vec!["9007199254740993".into()],
            roles_with_grants: vec!["9007199254740993".into()],
            roles_with_member_grants: vec!["9007199254740993".into()],
        }),
    };
    assert!(
        store
            .replace_server_names(scope, names, 1_700)
            .await
            .unwrap()
    );
    let discord_calls = f.member_calls() + f.me_calls() + f.token_calls();
    for method in ["GET", "POST"] {
        assert_eq!(
            f.req_is(method, "/api/guilds/10/server-names", "", 200u16)
                .await,
            json!({
                "roles": [{"id": "9007199254740993", "name": "Moderators", "color": 3447003, "position": 3, "managed": false}],
                "channels": [{"id": "9007199254740995", "name": "general", "kind": "text", "parent_id": null, "position": 0}],
                "observed_at_ms": 1700,
                "onboarding_trap": {
                    "bot_can_kick": false,
                    "roles_at_or_above_bot": ["9007199254740993"],
                    "roles_with_grants": ["9007199254740993"],
                    "roles_with_member_grants": ["9007199254740993"],
                },
                "media_preset_channel_kinds": ["text", "announcement", "voice", "stage"],
            })
        );
    }
    assert_eq!(
        f.member_calls() + f.me_calls() + f.token_calls(),
        discord_calls
    );
}

#[tokio::test]
async fn media_preset_saves_with_deleted_channels_and_validates_remaining_types() {
    let mut f = Fixture::enrolled(true, &[10]).await;
    let bot = f.attach_save_writer().await;
    let enrollment = db::guild_enrollment(&bot.db, 10).await.unwrap().unwrap();
    bot.tenant
        .activate(enrollment.clone())
        .await
        .unwrap()
        .unwrap();
    let (store, scope) = bot.tenant.live(enrollment).await.unwrap();
    let id = "custom:01234567";
    let path = format!("/api/guilds/10/rules/{id}");
    let mut rule: crate::types::RuleDef = serde_json::from_value(json!({
        "name": "No links or media",
        "description": "Block links in selected channels.",
        "enabled": true,
        "dry_run": false,
        "params": { "kind": "channel_content", "preset": "no_links_or_media", "links": true },
        "actions": [{ "at": 1, "action": "delete" }],
        "include_channels": ["70", "71"],
        "whitelist_channels": ["72"],
        "whitelist_roles": ["7"]
    }))
    .unwrap();
    db::upsert_rule(&bot.db, 10, id, &rule).await.unwrap();
    let save = |rule: &crate::types::RuleDef| json!({ "scope": "guild", "data": rule });

    // Off can't add a channel to both lists, but it stops a rule stored that way.
    rule.enabled = false;
    rule.whitelist_channels.push(71);
    f.json_is("PUT", &path, &save(&rule), 400).await;
    let mut stored = db::get_rule(&bot.db, 10, id).await.unwrap().unwrap();
    assert!(stored.enabled, "the refused save stored nothing");
    stored.whitelist_channels.push(71);
    db::upsert_rule(&bot.db, 10, id, &stored).await.unwrap();
    let error = f.json_is("PUT", &path, &save(&stored), 400).await["error"].to_string();
    assert!(error.contains("(under Scope): 71."), "{error}");
    f.json_ok("PUT", &path, &save(&rule)).await;
    rule.whitelist_channels.pop();

    // No snapshot has arrived yet. Saving an existing selection as off still works.
    let body = f.json_ok("PUT", &path, &save(&rule)).await;
    assert_eq!(
        body["config_patch"]["value"]["include_channels"],
        json!(["70", "71"])
    );
    assert_eq!(body["config_patch"]["value"]["enabled"], false);
    rule.enabled = true;
    assert_ne!(
        f.request("PUT", &path, &save(&rule).to_string()).await.0,
        StatusCode::OK
    );
    rule.enabled = false;
    rule.include_channels.push(74);
    assert_ne!(
        f.request("PUT", &path, &save(&rule).to_string()).await.0,
        StatusCode::OK
    );
    rule.include_channels.pop();

    let channels =
        [(71, "text"), (74, "forum")].map(|(id, kind)| db::guild_data::ServerChannelName {
            id: id.to_string(),
            name: kind.into(),
            kind: kind.into(),
            parent_id: None,
            position: 0,
        });
    store
        .replace_server_names(
            scope,
            db::guild_data::ServerNames {
                channels: channels.into(),
                ..Default::default()
            },
            1_700,
        )
        .await
        .unwrap();
    for enabled in [true, false] {
        rule.enabled = true;
        db::upsert_rule(&bot.db, 10, id, &rule).await.unwrap();
        rule.enabled = enabled;
        let body = f.json_ok("PUT", &path, &save(&rule)).await;
        let saved = db::get_rule(&bot.db, 10, id).await.unwrap().unwrap();
        assert_eq!(saved.enabled, enabled);
        assert_eq!(saved.include_channels, [71]);
        assert_eq!(
            saved.whitelist_channels,
            [72],
            "thread exceptions survive the server-channel snapshot"
        );
        assert_eq!(saved.whitelist_roles, [7]);
        assert_eq!(body["config_patch"]["value"], json!(saved));
    }
    rule.enabled = true;
    rule.include_channels = vec![70, 74];
    let (status, body) = f.request("PUT", &path, &save(&rule).to_string()).await;
    assert_ne!(status, StatusCode::OK);
    assert!(body.to_string().contains("unsupported"), "{body}");
    rule.include_channels = vec![70];
    let body = f.json_ok("PUT", &path, &save(&rule)).await;
    assert_eq!(body["config_patch"]["value"]["include_channels"], json!([]));
    assert_eq!(body["config_patch"]["value"]["enabled"], false);
}

#[tokio::test]
async fn analytics_serves_each_range_from_stored_data_and_caches_it_per_membership() {
    let f = Fixture::new(true).await;
    let enrollment = f.enroll_and_activate(10).await;
    let (store, scope) = f.app.tenant.live(enrollment.clone()).await.unwrap();
    store
        .initialize_member_directory(scope.clone(), 42, 1_000)
        .await
        .unwrap();
    let moderator = 9_007_199_254_740_993_i64;
    observe_test_member(
        &store,
        &scope,
        moderator,
        (Some("mod-user"), Some("Moderator One"), None),
        (900, 1_500),
    )
    .await;
    db::insert_enrolled_event(
        &f.app.db,
        Some(enrollment.clone()),
        "mod_action",
        Some(7),
        Some(moderator),
        &json!({"action": "ban"}),
    )
    .await
    .unwrap();
    // Only the user's authorization guild-list snapshot reaches Discord; the
    // API has no bot token and the panels never call Discord.
    let other_calls = |f: &Fixture| f.member_calls() + f.me_calls() + f.token_calls();
    let (guild_lists, others) = (f.calls(), other_calls(&f));
    let request_range = async |days| {
        let response = f
            .router
            .clone()
            .oneshot(
                Request::post(format!("/api/guilds/10/analytics?days={days}"))
                    .header("cookie", &f.cookie)
                    .header("x-jmodguard-enrollment", &enrollment.id)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["content-type"], "application/json");
        super::assert_uncacheable_headers(response.headers());
        axum::body::to_bytes(response.into_body(), 512 * 1024)
            .await
            .unwrap()
    };
    let cold = request_range(7).await;
    for (days, bytes) in [
        (7, cold.clone()),
        (30, request_range(30).await),
        (90, request_range(90).await),
    ] {
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["window_days"], days);
        assert_eq!(body["series"].as_array().unwrap().len(), days as usize);
        assert_eq!(body["mod_action_kinds"][0]["key"], "ban");
        assert_eq!(body["moderators"][0]["moderator_id"], "9007199254740993");
        assert_eq!(body["moderators"][0]["name"], "Moderator One");
        assert_eq!(body["members"]["current"], 1);
    }
    assert_eq!(
        f.post_ok("/api/guilds/10/analytics", "").await["window_days"],
        30
    );
    assert!(f.calls() - guild_lists <= 1);
    assert_eq!(other_calls(&f), others, "no other Discord call");

    // A cached range answers without rereading new records until it expires.
    db::insert_enrolled_event(
        &f.app.db,
        Some(enrollment.clone()),
        "mod_action",
        Some(7),
        Some(moderator),
        &json!({"action": "kick"}),
    )
    .await
    .unwrap();
    assert_eq!(request_range(7).await, cold);
    f.token_is("POST", "/api/guilds/10/analytics?days=7", "", None, 409)
        .await;
    let unauthenticated = f
        .router
        .clone()
        .oneshot(
            Request::post("/api/guilds/10/analytics?days=7")
                .header("x-jmodguard-enrollment", &enrollment.id)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauthenticated.status(), StatusCode::UNAUTHORIZED);
    // A new membership never reads the old membership's entry.
    f.retire(10, 100).await;
    db::enroll_test_dashboard_guild(&f.app.db, 10, 101)
        .await
        .unwrap();
    let fresh = f.post_ok("/api/guilds/10/analytics?days=7", "").await;
    assert_eq!(fresh["mod_action_kinds"].as_array().unwrap().len(), 2);
    assert!(
        fresh["members"].is_null(),
        "the replacement store is unavailable"
    );

    // A partial answer does not hide newly written data on the next read.
    let replacement = f.enrollment(10).await;
    db::insert_enrolled_event(
        &f.app.db,
        Some(replacement),
        "mod_action",
        Some(7),
        Some(moderator),
        &json!({"action": "warn"}),
    )
    .await
    .unwrap();
    let partial = f.post_ok("/api/guilds/10/analytics?days=7", "").await;
    assert_eq!(partial["mod_action_kinds"].as_array().unwrap().len(), 3);

    for bad in ["days=14", "days=0", "days=-7", "days=abc", "range=7"] {
        f.post_is(&format!("/api/guilds/10/analytics?{bad}"), "", 400)
            .await;
    }
}

pub(super) struct AnalyticsLoadProbe {
    key: state::AnalyticsCacheKey,
    requests: tokio::sync::Semaphore,
    aggregates: tokio::sync::Semaphore,
    release: tokio::sync::Semaphore,
}

thread_local! {
    // Each test runs on its own current-thread runtime.
    static ANALYTICS_PROBE: std::cell::RefCell<Option<Arc<AnalyticsLoadProbe>>> =
        const { std::cell::RefCell::new(None) };
}

impl AnalyticsLoadProbe {
    fn install(key: state::AnalyticsCacheKey) -> Arc<Self> {
        let probe = Arc::new(Self {
            key,
            requests: tokio::sync::Semaphore::new(0),
            aggregates: tokio::sync::Semaphore::new(0),
            release: tokio::sync::Semaphore::new(0),
        });
        ANALYTICS_PROBE.with(|slot| *slot.borrow_mut() = Some(Arc::clone(&probe)));
        probe
    }

    async fn wait_for_requests(&self, count: u32) {
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            self.requests.acquire_many(count),
        )
        .await
        .expect("authorized analytics requests did not reach the cache")
        .unwrap()
        .forget();
    }

    pub(super) async fn before_aggregate(&self) {
        self.aggregates.add_permits(1);
        self.release.acquire().await.unwrap().forget();
    }
}

pub(super) fn analytics_request_started(
    key: &state::AnalyticsCacheKey,
) -> Option<Arc<AnalyticsLoadProbe>> {
    ANALYTICS_PROBE.with(|slot| {
        let slot = slot.borrow();
        let probe = slot.as_ref().filter(|probe| &probe.key == key)?;
        probe.requests.add_permits(1);
        Some(Arc::clone(probe))
    })
}

#[tokio::test]
async fn analytics_overlapping_sessions_share_only_the_exact_unexpired_load() {
    let sql = Arc::new(db::StartupProbe::default());
    let _probe = db::enter_startup_probe(Some(Arc::clone(&sql)));
    let f = Fixture::new(false).await;
    let enrollment = f.enroll_and_activate(10).await;

    let cookie = f.session_cookie(99, Some("other-user-token"), None).await;
    let key = (10, enrollment.id.clone(), 7);
    let request = |c| {
        f.owner_for(
            c,
            "POST",
            "/api/guilds/10/analytics?days=7",
            "",
            Some(&enrollment.id),
        )
    };
    let sql_counts = || {
        (
            probe_statements(&sql, "db/analytics:"),
            probe_statements(&sql, "guild db/guild_data/member_directory:"),
        )
    };

    for expired in [false, true] {
        if expired {
            f.app.analytics_cache.expire_for_test(&key);
        }
        let load = AnalyticsLoadProbe::install(key.clone());
        let before = sql_counts();
        let (first, second, other_cost) =
            tokio::join!(request(&f.cookie), request(&cookie), async {
                load.wait_for_requests(2).await;
                assert_eq!(load.aggregates.available_permits(), 1, "expired={expired}");
                let before_other = sql_counts();
                let other_days = if expired { 90 } else { 30 };
                let other_path = format!("/api/guilds/10/analytics?days={other_days}");
                let other = tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    f.token_is("POST", &other_path, "", Some(&enrollment.id), 200),
                )
                .await
                .expect("another range must progress while the 7-day load is blocked");
                assert_eq!(other["window_days"], other_days);
                assert!(!other["members"].is_null());
                let after_other = sql_counts();
                let other_cost = (
                    after_other.0 - before_other.0,
                    after_other.1 - before_other.1,
                );

                f.token_is(
                    "POST",
                    "/api/guilds/10/analytics?days=7",
                    "",
                    Some("older-enrollment"),
                    409,
                )
                .await;
                load.release.add_permits(1);
                other_cost
            });
        assert_eq!(first.0, StatusCode::OK, "{}", first.1);
        assert_eq!(first, second);
        assert_eq!(first.1["window_days"], 7);
        assert!(!first.1["members"].is_null());
        assert_eq!(load.aggregates.available_permits(), 1);
        let after = sql_counts();
        assert_eq!(after.0 - before.0 - other_cost.0, 4);
        assert!(other_cost.1 > 0);
        assert_eq!(after.1 - before.1 - other_cost.1, other_cost.1);
    }
    f.app.analytics_cache.expire_for_test(&key);
    let load = AnalyticsLoadProbe::install(key);
    let mut old_membership = Box::pin(request(&f.cookie));
    tokio::select! {
        _ = &mut old_membership => panic!("old membership must wait at the aggregate"),
        _ = load.wait_for_requests(1) => {}
    }
    f.retire(10, 100).await;
    db::enroll_test_dashboard_guild(&f.app.db, 10, 101)
        .await
        .unwrap();
    let replacement = f.enrollment(10).await;
    let current = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        f.token_is(
            "POST",
            "/api/guilds/10/analytics?days=7",
            "",
            Some(&replacement.id),
            200,
        ),
    )
    .await
    .expect("a replacement enrollment must progress while the old one is blocked");
    assert!(
        current["members"].is_null(),
        "the directory still belongs to the old enrollment"
    );
    drop(old_membership);
    ANALYTICS_PROBE.with(|slot| *slot.borrow_mut() = None);
}

/// Waits for the API's own task to save this sign-in name.
async fn account_name_saved(app: &ApiState, user_id: i64, username: &str) {
    let saved = async {
        loop {
            let names = db::saved_account_names(&app.db).await.unwrap();
            if names
                .iter()
                .any(|(id, name)| *id == user_id && name.username == username)
            {
                return;
            }
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(10), saved)
        .await
        .expect("the sign-in name was saved");
}

#[tokio::test]
async fn system_admin_can_approve_enrollment_until_revoked_but_cannot_use_updates() {
    let f = Fixture::new(false).await;
    let owner = f.session_cookie(99, None, None).await;
    let grant = r#"{"user_id":"42"}"#;
    for (path, body) in [
        ("/api/system-admins", ""),
        ("/api/system-admins/grant", grant),
        ("/api/server-enrollments/pending", ""),
    ] {
        f.owner_post_is(path, body, 403).await;
    }
    assert_eq!(
        f.as_post_ok(&owner, "/api/system-admins/grant", grant)
            .await["changed"],
        true
    );
    assert_eq!(
        f.as_post_ok(&owner, "/api/system-admins/grant", grant)
            .await["changed"],
        false
    );
    let list = f.as_post_ok(&owner, "/api/system-admins", "").await;
    assert_eq!(list["admins"].as_array().unwrap().len(), 1);
    assert_eq!(list["admins"][0]["user_id"], "42");
    let profile = json!({"display_name": "tester", "username": "tester"});
    assert_eq!(list["names"], json!({"42": profile}), "the last sign-in");
    account_name_saved(&f.app, 42, "tester").await;
    // A save already queued uses a newer profile that arrives before it runs.
    let mut newer = (*f.app.user_cache.get(&42).unwrap()).clone();
    newer.0 += std::time::Duration::from_nanos(1);
    newer.1.username = "renamed".into();
    super::directory::save_account_name(&f.app, 42);
    f.app.user_cache.insert(42, newer);
    account_name_saved(&f.app, 42, "renamed").await;
    callback_login(&f, Session::new(None, Arc::new(f.store.clone()), None)).await;
    account_name_saved(&f.app, 42, "live-profile").await;
    f.app.user_cache.clear();
    let restarted = f.as_post_ok(&owner, "/api/system-admins", "").await;
    assert_eq!(restarted["names"]["42"]["username"], "live-profile");
    let revoke_body = json!({"grant_id": list["admins"][0]["grant_id"]}).to_string();

    let me = f.owner_post("/api/me", "").await;
    assert_eq!(me["is_bot_owner"], false);
    assert_eq!(me["is_system_admin"], true);
    assert_eq!(me["can_enroll_server"], false);
    assert_eq!(
        me["install_url"].as_str(),
        oauth::guild_install_url("42").as_deref()
    );
    f.post_is("/api/server-admins/grant", r#"{"user_id":"55"}"#, 403)
        .await;
    assert_eq!(
        f.owner_post("/api/server-admins/grant", r#"{"user_id":"55"}"#)
            .await["changed"],
        true
    );

    let observed = db::enroll_guild(&f.app.db, 10, 100).await.unwrap().unwrap();
    let (server_admin, _) = db::server_admin_enrollments(&f.app.db, 55).await.unwrap();
    db::request_server_enrollment(
        &f.app.db,
        55,
        server_admin.grant_id.clone(),
        10,
        "Pending guild".into(),
    )
    .await
    .unwrap();
    let pending = f.owner_post("/api/server-enrollments/pending", "").await;
    assert_eq!(pending["requests"][0]["guild_id"], "10");
    assert_eq!(pending["requests"][0]["user_id"], "55");
    // A system admin gets the name Bot servers already shows for the applicant,
    // never the one in a server's member directory.
    f.activate(10).await;
    let (store, scope) = f.live(10).await;
    store
        .initialize_member_directory(scope.clone(), 42, 1_000)
        .await
        .unwrap();
    let member = (Some("member.name"), Some("Member"), Some("Server nickname"));
    observe_test_member(&store, &scope, 55, member, (900, 1_500)).await;
    db::record_guild_join_info(&f.app.db, 10, "Pending guild", None, None, 100)
        .await
        .unwrap();
    // The bot saves the ID when Discord sent no name for whoever added it.
    for (saved, shown) in [("55", Value::Null), ("Ada", json!("Ada"))] {
        db::record_guild_adder(&f.app.db, 10, 100, "55", saved)
            .await
            .unwrap();
        let named = f.owner_post("/api/server-enrollments/pending", "").await;
        assert_eq!(named["names"]["55"]["display_name"], shown);
    }
    f.exec_batch("ALTER TABLE account_names RENAME TO missing_account_names")
        .await;
    let named = f.owner_post("/api/server-enrollments/pending", "").await;
    assert_eq!(named["names"]["55"]["display_name"], "Ada");
    f.exec_batch("ALTER TABLE guild_join_info RENAME TO private_fixture_table")
        .await;
    let unnamed = f.owner_post("/api/server-enrollments/pending", "").await;
    assert_eq!(unnamed, pending, "a failed lookup keeps the whole queue");
    f.exec_batch("ALTER TABLE private_fixture_table RENAME TO guild_join_info")
        .await;
    f.exec_batch("ALTER TABLE missing_account_names RENAME TO account_names")
        .await;
    let review_body = json!({"request_id": pending["requests"][0]["request_id"]}).to_string();
    f.owner_post("/api/server-enrollments/10/approve", &review_body)
        .await;
    let (_, requests) = db::server_admin_enrollments(&f.app.db, 55).await.unwrap();
    db::finish_server_enrollment(&f.app.db, 10, 55, requests[0].request_id.clone())
        .await
        .unwrap();
    assert_eq!(
        db::dashboard_guild_enrollment(&f.app.db, 10).await.unwrap(),
        Some((observed, db::GuildDashboardAccess::Delegated(55)))
    );

    let server_revoke = json!({"grant_id": server_admin.grant_id}).to_string();
    let limit_body = json!({"grant_id": server_admin.grant_id, "server_limit": 0}).to_string();
    let assignment_revoke = json!({
        "grant_id": server_admin.grant_id,
        "request_id": requests[0].request_id,
    })
    .to_string();
    for (method, path, body) in [
        ("POST", "/api/system-admins", ""),
        ("POST", "/api/system-admins/grant", r#"{"user_id":"55"}"#),
        ("DELETE", "/api/system-admins/42", revoke_body.as_str()),
        ("POST", "/api/server-admins", ""),
        ("DELETE", "/api/server-admins/55", server_revoke.as_str()),
        ("PUT", "/api/server-admins/55", limit_body.as_str()),
        (
            "DELETE",
            "/api/server-admins/55/servers/10",
            assignment_revoke.as_str(),
        ),
        ("GET", "/api/updates", ""),
        ("POST", "/api/updates", ""),
        ("POST", "/api/updates/check", r#"{"component":"invalid"}"#),
        (
            "POST",
            "/api/updates/install",
            r#"{"component":"invalid","digest":"fixture"}"#,
        ),
        (
            "POST",
            "/api/updates/policy",
            r#"{"component":"invalid","channel":"stable","cadence":"off"}"#,
        ),
        ("POST", "/api/updates/alert-channel", r#"{"channel_id":""}"#),
        ("GET", "/api/service-upgrade", ""),
        (
            "POST",
            "/api/service-upgrade",
            r#"{"bot_digest":"","api_digest":"","confirmed":false}"#,
        ),
        (
            "POST",
            "/api/service-upgrade/check",
            r#"{"channel":"invalid"}"#,
        ),
        ("POST", "/api/service-upgrade/cancel", r#"{"id":"fixture"}"#),
    ] {
        f.owner_is(method, path, body, 403).await;
    }
    let response = f
        .owner_is("PUT", "/api/guilds/0/settings", r#"{"prefix":"~"}"#, 400)
        .await;
    assert_eq!(
        response["error"],
        "global config requires the configured bot owner (bot.owner_id)"
    );

    assert_eq!(
        f.owner_as_ok(&owner, "DELETE", "/api/system-admins/42", &revoke_body)
            .await["changed"],
        true
    );
    assert_eq!(db::saved_account_names(&f.app.db).await.unwrap(), []);
    assert_eq!(f.owner_post("/api/me", "").await["is_system_admin"], false);
    for (path, body) in [
        ("/api/server-admins/grant", r#"{"user_id":"56"}"#),
        ("/api/server-admin-requests/55/deny", review_body.as_str()),
        ("/api/server-enrollments/pending", ""),
        ("/api/server-enrollments/10/approve", review_body.as_str()),
        ("/api/server-enrollments/10/deny", review_body.as_str()),
    ] {
        f.owner_post_is(path, body, 403).await;
    }

    assert_eq!(
        f.as_post_ok(&owner, "/api/system-admins/grant", grant)
            .await["changed"],
        true
    );
    assert_eq!(
        f.owner_as_ok(&owner, "DELETE", "/api/system-admins/42", &revoke_body)
            .await["changed"],
        false
    );
    assert_eq!(f.owner_post("/api/me", "").await["is_system_admin"], true);
}

#[tokio::test]
async fn analytics_retries_after_a_cancelled_load_and_directory_outage() {
    let f = Fixture::enrolled(false, &[10]).await;
    let enrollment = f.enrollment(10).await;
    let request = || {
        f.request_token(
            "POST",
            "/api/guilds/10/analytics?days=7",
            "",
            Some(&enrollment.id),
        )
    };
    let load = AnalyticsLoadProbe::install((10, enrollment.id.clone(), 7));
    let (first, second, ()) = tokio::join!(request(), request(), async {
        load.wait_for_requests(2).await;
        assert_eq!(load.aggregates.available_permits(), 1);
        load.release.add_permits(2);
    });
    assert_eq!(first.0, StatusCode::OK, "{}", first.1);
    assert_eq!(first, second);
    assert!(first.1["members"].is_null());
    assert_eq!(
        load.aggregates.available_permits(),
        1,
        "waiting readers must share the available partial response"
    );
    f.app
        .tenant
        .activate(enrollment.clone())
        .await
        .unwrap()
        .unwrap();

    let load = AnalyticsLoadProbe::install((10, enrollment.id.clone(), 7));
    let mut leader = Box::pin(request());
    tokio::select! {
        _ = &mut leader => panic!("leader must wait at the aggregate"),
        _ = load.wait_for_requests(1) => {}
    }
    let mut followers = Box::pin(async { tokio::join!(request(), request()) });
    tokio::select! {
        _ = &mut followers => panic!("both followers must wait for the leader"),
        _ = load.wait_for_requests(2) => {}
    }
    assert_eq!(load.aggregates.available_permits(), 1);
    drop(leader);

    load.release.add_permits(1);
    let (first, second) = tokio::time::timeout(std::time::Duration::from_secs(5), followers)
        .await
        .expect("both followers must share one replacement load after cancellation");
    assert_eq!(first.0, StatusCode::OK, "{}", first.1);
    assert_eq!(first, second);
    assert!(
        !first.1["members"].is_null(),
        "retry the directory after it becomes available"
    );
    assert_eq!(load.aggregates.available_permits(), 2);
    ANALYTICS_PROBE.with(|slot| *slot.borrow_mut() = None);
}

#[tokio::test]
async fn deletion_requests_follow_verify_preview_confirm_and_stay_in_their_server() {
    let f = Fixture::activated(false, &[10, 20]).await;
    let id = "a".repeat(32);
    let path = format!("/api/guilds/10/deletions/{id}");
    let created = f.put_ok(&path, r#"{"subject_id":"4242"}"#).await;
    assert_eq!(created["request"]["state"], "verifying");
    assert_eq!(created["request"]["subject_id"], "4242");
    // An entered ID alone neither previews nor starts the erasure.
    f.post_is(&format!("{path}/preview"), "", 409).await;
    f.req_err(
        "POST",
        &format!("{path}/confirm"),
        "",
        409,
        "deletion_state",
    )
    .await;
    let duplicate = f
        .req_is(
            "PUT",
            &format!("/api/guilds/10/deletions/{}", "b".repeat(32)),
            r#"{"subject_id":"4242"}"#,
            409,
        )
        .await;
    assert_eq!(duplicate["request_id"], id);

    let verified = f
        .post_ok(&format!("{path}/verify"), r#"{"method":"discord_dm"}"#)
        .await;
    assert_eq!(verified["request"]["state"], "verified");
    let preview = f.post_ok(&format!("{path}/preview"), "").await;
    assert_eq!(preview["guild"]["cases_about"], 0);
    assert_eq!(preview["core"]["warnings"], 0);

    // Another server never sees this request, its status or its preview.
    let other = format!("/api/guilds/20/deletions/{id}");
    for route in [
        other.clone(),
        format!("{other}/preview"),
        format!("{other}/confirm"),
    ] {
        f.post_is(&route, "", 404).await;
    }
    let list = f.post_ok("/api/guilds/20/deletions", "").await;
    assert_eq!(list["requests"], json!([]));

    let queued = f.post_ok(&format!("{path}/confirm"), "").await;
    assert_eq!(queued["request"]["state"], "queued");
    assert_eq!(
        db::pending_user_erasures(&f.app.db).await.unwrap().len(),
        1,
        "confirmation hands the request to the bot"
    );
    let list = f.post_ok("/api/guilds/10/deletions", "").await;
    assert_eq!(list["requests"][0]["request_id"], id);
    assert_eq!(list["retention"]["completed_days"], 90);
    f.req_is("DELETE", &path, "", 409).await;
}

#[tokio::test]
async fn deletion_requests_need_a_current_moderator() {
    use db::guild_data::AccessLevel;
    let f = Fixture::activated(false, &[10]).await;
    let list = "/api/guilds/10/deletions";

    // A plain member and a read-only dashboard role are not moderators.
    demote_to_member(&f).await;
    f.req_err("POST", list, "", 403, "moderator_required").await;
    f.discord.member_roles.lock().insert(10, vec!["555".into()]);
    set_access_roles(&f, 10, vec![access_role(555, AccessLevel::Dashboard)]).await;
    f.post_is(list, "", 403).await;
    let me = f.me_ok().await;
    assert_eq!(me["guilds"][0]["access"], "dashboard", "{me}");
    assert_eq!(me["guilds"][0]["can_handle_deletions"], false, "{me}");

    // A moderator role opens Deletions; removing it revokes access.
    set_access_roles(&f, 10, vec![access_role(555, AccessLevel::Moderator)]).await;
    expire_member_roles(&f.app).await;
    f.post_ok(list, "").await;
    let me = f.me_ok().await;
    assert_eq!(me["guilds"][0]["access"], "moderator", "{me}");
    assert_eq!(me["guilds"][0]["can_handle_deletions"], true, "{me}");
    // The moderator level does not reach settings.
    f.req_is("PUT", "/api/guilds/10/settings", r#"{"prefix":"?"}"#, 403)
        .await;
    f.discord.member_roles.lock().insert(10, Vec::new());
    db::record_access_marks(&f.app.db, vec![], vec![(10, 42)])
        .await
        .unwrap();
    f.post_is(list, "", 403).await;

    // A Discord moderation permission alone opens Deletions and nothing else.
    expire_auth_cache(&f.app, GUILD_AUTH_CACHE_TTL).await;
    f.set_guild_perms(&[10, 20], 1 << 1);
    let body = f.post_ok(list, "").await;
    assert!(
        f.request("POST", "/api/guilds/10/cases", "")
            .await
            .0
            .is_client_error()
    );
    let me = f.me_ok().await;
    assert_eq!(me["guilds"][0]["access"], "none", "{me}");
    assert_eq!(me["guilds"][0]["can_handle_deletions"], true, "{me}");
    // The list hands the page its membership token, which writes then require.
    let token = body["enrollment_id"].as_str().unwrap();
    assert_eq!(token.len(), 32, "{body}");
    let path = format!("/api/guilds/10/deletions/{}", "e".repeat(32));
    f.token_is("PUT", &path, r#"{"subject_id":"4343"}"#, None, 409)
        .await;
    f.token_is("PUT", &path, r#"{"subject_id":"4343"}"#, Some(token), 200)
        .await;
    // Losing that permission revokes it on the next fresh check.
    expire_auth_cache(&f.app, GUILD_AUTH_CACHE_TTL).await;
    f.set_guild_perms(&[10, 20], 0);
    f.post_is(list, "", 403).await;
}

#[tokio::test]
async fn view_as_reads_deletions_but_cannot_change_them() {
    let f = Fixture::activated(true, &[10]).await;
    let launched = f
        .post_ok(
            "/api/preview",
            r#"{"guild_id":"10","profile":"administrator"}"#,
        )
        .await;
    let token = launched["token"].as_str().unwrap();
    f.preview_ok("POST", "/api/guilds/10/deletions", "", token)
        .await;
    let path = format!("/api/guilds/10/deletions/{}", "a".repeat(32));
    for (method, route, body) in [
        ("PUT", path.clone(), r#"{"subject_id":"4242"}"#),
        (
            "POST",
            format!("{path}/verify"),
            r#"{"method":"discord_dm"}"#,
        ),
        ("POST", format!("{path}/confirm"), ""),
        ("POST", format!("{path}/retry"), ""),
        ("DELETE", path.clone(), ""),
    ] {
        f.preview_err(method, &route, body, token, 403, "preview_read_only")
            .await;
    }
}

#[tokio::test]
async fn operator_requests_cover_every_hosted_server_and_stay_private() {
    let f = Fixture::activated(true, &[10, 20]).await;
    let id = "c".repeat(32);
    let base = format!("/api/owner/deletions/{id}");
    let created = f.owner_ok("PUT", &base, r#"{"subject_id":"4242"}"#).await;
    let guilds = created["guilds"].as_array().unwrap();
    assert_eq!(guilds.len(), 2, "{created}");
    assert!(guilds.iter().all(|g| g["error"].is_null()), "{created}");
    f.owner_post(
        &format!("{base}/verify"),
        r#"{"method":"signed_in_ticket"}"#,
    )
    .await;
    let preview = f.owner_post(&format!("{base}/preview"), "").await;
    assert_eq!(
        preview["guilds"][0]["ok"]["guild"]["cases_about"], 0,
        "{preview}"
    );
    let list = f.owner_post("/api/owner/deletions", "").await;
    assert_eq!(list["requests"][0]["request_id"], id);
    // Every row of one request records the same start time.
    let starts: std::collections::BTreeSet<_> = list["requests"][0]["guilds"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| g["request"]["created_at_ms"].as_i64().unwrap())
        .collect();
    assert_eq!(starts.len(), 1, "{list}");
    assert_eq!(list["requests"][0]["recovery_open"], true, "{list}");
    assert_eq!(list["requests"][0]["guilds"].as_array().unwrap().len(), 2);

    // A server's moderators never see the operator's request.
    let guild_list = f.post_ok("/api/guilds/10/deletions", "").await;
    assert_eq!(guild_list["requests"], json!([]));
    f.post_is(&format!("/api/guilds/10/deletions/{id}"), "", 404)
        .await;

    assert_eq!(
        list["hosted_guilds"]
            .as_array()
            .unwrap()
            .iter()
            .map(|g| g["guild_id"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["10", "20"],
        "{list}"
    );
    // The same request ID cannot be paired with another account.
    f.owner_is("PUT", &base, r#"{"subject_id":"5353"}"#, 409)
        .await;
    f.owner_ok("DELETE", &base, "").await;
    assert_eq!(
        f.owner_post("/api/owner/deletions", "").await["requests"],
        json!([])
    );

    // Confirmation reaches only the servers named from the preview.
    let id = "e".repeat(32);
    let base = format!("/api/owner/deletions/{id}");
    f.owner_ok("PUT", &base, r#"{"subject_id":"4242"}"#).await;
    f.owner_post(
        &format!("{base}/verify"),
        r#"{"method":"signed_in_ticket"}"#,
    )
    .await;
    let confirm = format!("{base}/confirm");
    // Confirmation must name the previewed servers.
    f.owner_err(
        "POST",
        &confirm,
        r#"{"guilds":[],"subject_id":"4242"}"#,
        400,
        "deletion_invalid",
    )
    .await;
    // A selected server the bot has left reports a failure, alone or not.
    let gone = f
        .owner_post(&confirm, r#"{"guilds":["30"],"subject_id":"4242"}"#)
        .await;
    assert_eq!(gone["guilds"][0]["guild_id"], "30", "{gone}");
    assert!(gone["guilds"][0]["error"].is_string(), "{gone}");
    // Confirmation for an account other than the request's queues nothing.
    let wrong = f
        .owner_post(&confirm, r#"{"guilds":["20"],"subject_id":"5353"}"#)
        .await;
    assert_eq!(wrong["guilds"][0]["code"], "deletion_conflict", "{wrong}");
    let confirmed = f
        .owner_post(&confirm, r#"{"guilds":["20","30"],"subject_id":"4242"}"#)
        .await;
    let guilds = confirmed["guilds"].as_array().unwrap();
    assert_eq!(guilds.len(), 2, "{confirmed}");
    assert_eq!(guilds[0]["guild_id"], "30", "{confirmed}");
    assert!(guilds[0]["error"].is_string(), "{confirmed}");
    assert_eq!(guilds[1]["guild_id"], "20", "{confirmed}");
    assert_eq!(guilds[1]["ok"]["state"], "queued", "{confirmed}");
    let list = f.owner_post("/api/owner/deletions", "").await;
    let states: Vec<_> = list["requests"][0]["guilds"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| (g["guild_id"].clone(), g["request"]["state"].clone()))
        .collect();
    assert!(states.contains(&(json!("10"), json!("verified"))), "{list}");
}

#[tokio::test]
async fn a_finished_operator_request_id_cannot_be_reused() {
    use crate::db::guild_data::{
        DeletionOrigin, DeletionRequestId, DeletionStep, VerificationMethod,
    };
    let f = Fixture::activated(true, &[10, 20]).await;
    let id = "f".repeat(32);
    // A fixed time well ahead, so the finished row is still retained when read.
    let now = 4_102_444_800_000;
    // The first create reached only server 10, which has since finished.
    seed_operator_deletion(&f, 10, &id, 4242, now).await;
    let (store, scope) = f.live(10).await;
    let request = DeletionRequestId::try_from(id.clone()).unwrap();
    for step in [
        DeletionStep::Verify(VerificationMethod::SignedInTicket),
        DeletionStep::Confirm,
    ] {
        store
            .step_deletion_request(
                scope.clone(),
                DeletionOrigin::Operator,
                request.clone(),
                step,
                1,
                now,
            )
            .await
            .unwrap();
    }
    store
        .complete_deletion_request(scope, request, 4242, now)
        .await
        .unwrap();

    for subject in ["5353", "4242"] {
        f.owner_is(
            "PUT",
            &format!("/api/owner/deletions/{id}"),
            &format!(r#"{{"subject_id":"{subject}"}}"#),
            409,
        )
        .await;
    }
    let (store, scope) = f.live(20).await;
    assert!(
        store
            .deletion_requests(scope, DeletionOrigin::Operator, 0)
            .await
            .unwrap()
            .is_empty(),
        "no row is written for another account"
    );

    // Repeating the confirmation after the server finished is not a conflict.
    let repeated = f
        .owner_post(
            &format!("/api/owner/deletions/{id}/confirm"),
            r#"{"guilds":["10"],"subject_id":"4242"}"#,
        )
        .await;
    assert_eq!(
        repeated["guilds"][0]["ok"]["state"], "complete",
        "{repeated}"
    );
}

#[tokio::test]
async fn an_unplaced_server_does_not_block_an_operator_request() {
    let f = Fixture::activated(true, &[10]).await;
    // Server 20 is enrolled but has no guild store yet.
    f.enroll(20).await;
    let base = format!("/api/owner/deletions/{}", "b".repeat(32));
    let created = f.owner_ok("PUT", &base, r#"{"subject_id":"4242"}"#).await;
    let guilds = created["guilds"].as_array().unwrap();
    let ok: Vec<_> = guilds.iter().filter(|g| g["ok"].is_object()).collect();
    assert_eq!(ok.len(), 1, "{created}");
    assert_eq!(ok[0]["guild_id"], "10", "{created}");
    let failed: Vec<_> = guilds.iter().filter(|g| g["error"].is_string()).collect();
    assert_eq!(failed.len(), 1, "{created}");
    assert_eq!(failed[0]["guild_id"], "20", "{created}");
    assert_eq!(failed[0]["code"], "guild_store_unplaced", "{created}");

    // The servers that recorded it can be verified, previewed and confirmed.
    for (step, body) in [
        ("verify", r#"{"method":"signed_in_ticket"}"#),
        ("preview", ""),
        ("confirm", r#"{"guilds":["10"],"subject_id":"4242"}"#),
    ] {
        let result = f.owner_post(&format!("{base}/{step}"), body).await;
        for guild in result["guilds"].as_array().unwrap() {
            match guild["guild_id"].as_str().unwrap() {
                "10" => assert!(guild["ok"].is_object(), "{step}: {result}"),
                _ => assert_eq!(guild["code"], "guild_store_unplaced", "{step}: {result}"),
            }
        }
        if step == "confirm" {
            assert_eq!(result["guilds"].as_array().unwrap().len(), 1, "{result}");
            assert_eq!(result["guilds"][0]["ok"]["state"], "queued", "{result}");
        }
    }
}

#[tokio::test]
async fn an_unreadable_server_stops_an_operator_request_everywhere() {
    let f = Fixture::activated(true, &[10]).await;
    // Server 20 is placed on a store this API cannot open.
    f.enroll(20).await;
    f.place_unreadable_store(20).await;
    let id = "9".repeat(32);
    let base = format!("/api/owner/deletions/{id}");
    let refused = f
        .owner_err(
            "PUT",
            &base,
            r#"{"subject_id":"4242"}"#,
            503,
            "deletion_unreadable",
        )
        .await;
    assert_eq!(refused["written"], false, "{refused}");
    assert_eq!(refused["existing_guilds"], json!([]), "{refused}");
    assert_eq!(refused["guilds"][0]["guild_id"], "20", "{refused}");
    let msg = refused["error"].as_str().unwrap();
    assert!(msg.contains("20") && msg.contains("unknown"), "{refused}");
    let (store, scope) = f.live(10).await;
    assert!(
        store
            .deletion_requests(
                scope.clone(),
                crate::db::guild_data::DeletionOrigin::Operator,
                0
            )
            .await
            .unwrap()
            .is_empty(),
        "the readable server records nothing either"
    );

    // A same-ID retry after an earlier attempt reached server 10 says so.
    seed_operator_deletion(&f, 10, &id, 4242, 4_102_444_800_000).await;
    let retried = f
        .owner_is("PUT", &base, r#"{"subject_id":"4242"}"#, 503)
        .await;
    assert_eq!(retried["existing_guilds"], json!(["10"]), "{retried}");
    assert!(
        retried["error"]
            .as_str()
            .unwrap()
            .contains("already exists in servers 10"),
        "{retried}"
    );

    // Owner steps act only where the request could be checked.
    let verified = f
        .owner_post(
            &format!("{base}/verify"),
            r#"{"method":"signed_in_ticket"}"#,
        )
        .await;
    for guild in verified["guilds"].as_array().unwrap() {
        match guild["guild_id"].as_str().unwrap() {
            "10" => assert_eq!(guild["ok"]["state"], "verified", "{verified}"),
            _ => assert!(guild["error"].is_string(), "{verified}"),
        }
    }
}

#[tokio::test]
async fn a_request_id_naming_two_accounts_cannot_be_acted_on() {
    use crate::db::guild_data::DeletionOrigin;
    let f = Fixture::activated(true, &[10, 20]).await;
    let id = "8".repeat(32);
    // However it happened, the same ID names a different account per server.
    for (guild, subject) in [(10, 4242), (20, 5353)] {
        seed_operator_deletion(&f, guild, &id, subject, 4_102_444_800_000).await;
    }
    let base = format!("/api/owner/deletions/{id}");
    for (step, body) in [
        ("verify", r#"{"method":"signed_in_ticket"}"#),
        ("preview", ""),
        ("confirm", r#"{"guilds":["10","20"],"subject_id":"4242"}"#),
        ("retry", ""),
    ] {
        f.owner_post_is(&format!("{base}/{step}"), body, 409).await;
    }
    // Two concurrent creates for one fresh ID and different accounts: one wins.
    let fresh = "7".repeat(32);
    let fresh_path = format!("/api/owner/deletions/{fresh}");
    let ((sa, _), (sb, _)) = tokio::join!(
        f.owner_for(
            &f.cookie,
            "PUT",
            &fresh_path,
            r#"{"subject_id":"4242"}"#,
            None
        ),
        f.owner_for(
            &f.cookie,
            "PUT",
            &fresh_path,
            r#"{"subject_id":"5353"}"#,
            None
        ),
    );
    let mut statuses = [sa, sb];
    statuses.sort();
    assert_eq!(statuses, [StatusCode::OK, StatusCode::CONFLICT]);
    let mut subjects = std::collections::BTreeSet::new();
    for guild in [10, 20] {
        let (store, scope) = f.live(guild).await;
        for row in store
            .deletion_requests(scope, DeletionOrigin::Operator, 0)
            .await
            .unwrap()
        {
            if row.request_id.as_str() == fresh {
                subjects.insert(row.subject_id);
            }
        }
    }
    assert_eq!(
        subjects.len(),
        1,
        "one account per request ID: {subjects:?}"
    );

    // Cancelling the mixed request still works.
    f.owner_ok("DELETE", &base, "").await;
}

#[tokio::test]
async fn recording_an_operator_request_again_fills_only_its_original_servers() {
    use crate::db::guild_data::DeletionOrigin;
    use db::SqlExecutor;
    let f = Fixture::activated(true, &[10, 20]).await;
    // Server 30 is placed on a store this API cannot open.
    f.enroll(30).await;
    f.place_unreadable_store(30).await;
    let recorded_at = 4_102_444_800_000_i64;
    let id = "6".repeat(32);
    seed_operator_deletion(&f, 10, &id, 4242, recorded_at).await;
    // Servers 20 and 30 joined after the request was recorded.
    let joined_20 = f.enrollment(20).await.joined_at_ns;
    let later = (recorded_at + 1) * 1_000_000;
    f.app
        .db
        .with_conn(move |conn| {
            conn.execute_bounded(
                "UPDATE guild_enrollments SET joined_at_ns=?1 WHERE guild_id IN (20,30)",
                db::params![later],
                64 * 1024 * 1024,
            )
        })
        .await
        .unwrap();
    let base = format!("/api/owner/deletions/{id}");
    // The later server's outage does not block, and nothing is written there.
    let recorded = f.owner_ok("PUT", &base, r#"{"subject_id":"4242"}"#).await;
    let guilds: Vec<_> = recorded["guilds"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| g["guild_id"].as_str().unwrap())
        .collect();
    assert_eq!(guilds, ["10"], "{recorded}");
    assert!(
        recorded["guilds"][0]["ok"].is_object(),
        "the replay returns the live row: {recorded}"
    );

    // Verify, preview and confirm reach the original server while the later
    // server's store stays unavailable.
    for (step, body) in [
        ("verify", r#"{"method":"signed_in_ticket"}"#),
        ("preview", ""),
        ("confirm", r#"{"guilds":["10"],"subject_id":"4242"}"#),
    ] {
        let result = f.owner_post(&format!("{base}/{step}"), body).await;
        let guilds = result["guilds"].as_array().unwrap();
        assert_eq!(guilds.len(), 1, "{step}: {result}");
        assert_eq!(guilds[0]["guild_id"], "10", "{step}: {result}");
        assert!(guilds[0]["ok"].is_object(), "{step}: {result}");
    }
    // Restore the join time so the store opens again, then check it.
    f.app
        .db
        .with_conn(move |conn| {
            conn.execute_bounded(
                "UPDATE guild_enrollments SET joined_at_ns=?1 WHERE guild_id=20",
                db::params![joined_20],
                64 * 1024 * 1024,
            )
        })
        .await
        .unwrap();
    let (store, scope) = f.live(20).await;
    assert!(
        store
            .deletion_requests(scope, DeletionOrigin::Operator, 0)
            .await
            .unwrap()
            .is_empty(),
        "a server that joined later never takes part"
    );
}

#[tokio::test]
async fn system_log_routes_require_current_platform_authority_and_hide_guild_mapping() {
    let f = Fixture::enrolled(false, &[10]).await;
    let enrollment = f.enrollment(10).await;
    let owner = enrollment_approver_cookie(&f).await;
    let list = "/api/system-log-channels";
    let save = "/api/system-log-channels/10";
    let channel = "123456789012345678";
    let body = json!({"enrollment_id": enrollment.id, "channel_id": channel}).to_string();
    let revoke_body = json!({"enrollment_id": enrollment.id, "channel_id": null}).to_string();

    f.owner_post_is(list, "", 403).await;
    f.owner_is("PUT", save, &body, 403).await;
    f.as_post_ok(&owner, list, "").await;
    f.as_post_ok(&owner, "/api/system-admins/grant", r#"{"user_id":"42"}"#)
        .await;
    f.post_is(list, "", 403).await;

    f.owner_ok("PUT", save, &body).await;
    let response = f.owner_post(list, "").await;
    assert_eq!(response["destinations"][0]["channel_id"], channel);
    assert_eq!(response["destinations"][0]["approved"], true);
    let cfg = f
        .token_is(
            "POST",
            "/api/guilds/10/config",
            "",
            Some(&enrollment.id),
            200,
        )
        .await;
    assert!(
        !cfg["log_channels"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["event"] == "system")
    );
    assert!(
        cfg["templates"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["event"] == "system")
    );
    let guild_routes = f
        .token_is(
            "GET",
            "/api/guilds/10/logchannels",
            "",
            Some(&enrollment.id),
            200,
        )
        .await;
    assert_eq!(guild_routes["guild"], json!([]));
    for (method, endpoint, body) in [
        ("POST", "/api/guilds/10/logchannels/system", ""),
        (
            "PUT",
            "/api/guilds/10/logchannels/system",
            r#"{"request_id":"unused","channel_id":"999"}"#,
        ),
        (
            "DELETE",
            "/api/guilds/10/logchannels/system",
            r#"{"request_id":"unused"}"#,
        ),
        ("PUT", "/api/guilds/10/logfilters/system", "{}"),
    ] {
        let (status, response) = f
            .request_token(method, endpoint, body, Some(&enrollment.id))
            .await;
        assert!(status.is_client_error(), "{status} {response}");
        assert!(!response.to_string().contains(channel), "{response}");
    }
    assert_eq!(
        db::approved_system_log_destination(&f.app.db, 10)
            .await
            .unwrap()
            .unwrap()
            .channel_id
            .to_string(),
        channel
    );

    let grant_id = db::list_system_admins(&f.app.db)
        .await
        .unwrap()
        .remove(0)
        .grant_id;
    let remove_grant = json!({"grant_id": grant_id}).to_string();
    f.owner_as_ok(&owner, "DELETE", "/api/system-admins/42", &remove_grant)
        .await;
    f.owner_post_is(list, "", 403).await;
    f.owner_is("PUT", save, &revoke_body, 403).await;
    f.owner_as_ok(&owner, "PUT", save, &revoke_body).await;
    assert!(
        db::approved_system_log_destination(&f.app.db, 10)
            .await
            .unwrap()
            .is_none()
    );
}
