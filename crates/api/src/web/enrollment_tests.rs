//! Authenticated HTTP regressions with local OAuth responses and real SQLite.
use super::*;
use crate::db;
use axum::body::Body;
use axum::http::Request;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tower::ServiceExt;

struct DiscordStub {
    guilds: parking_lot::Mutex<Vec<oauth::DiscordGuild>>,
    guild_responses:
        parking_lot::Mutex<std::collections::HashMap<&'static str, Arc<GuildResponseGate>>>,
    failed: AtomicBool,
    calls: AtomicUsize,
    token_calls: AtomicUsize,
    refresh_failed: AtomicBool,
    still_unauthorized: AtomicBool,
    me_unauthorized: AtomicBool,
    me_calls: AtomicUsize,
    /// `fixture-token` is rejected until `/token` issues `refreshed-token`.
    unauthorized_until_refresh: AtomicBool,
    retire_during_lookup: parking_lot::Mutex<Option<db::Db>>,
    replace_destination_during_lookup: parking_lot::Mutex<Option<db::Db>>,
    /// `/users/@me/guilds/{id}/member` role IDs; a missing guild is HTTP 404.
    member_roles: parking_lot::Mutex<std::collections::HashMap<u64, Vec<String>>>,
    member_calls: AtomicUsize,
}

#[derive(Default)]
struct GuildResponseGate {
    captured: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

struct Fixture {
    app: Arc<ApiState>,
    router: Router,
    cookie: String,
    store: MemoryStore,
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
        let mut cfg = crate::config::ApiProcessConfig::default();
        cfg.bot.owner_id = if operator { 42 } else { 99 };
        cfg.web.oauth_client_id = oauth_client_id.into();
        Self::with_api_config(cfg).await
    }
    async fn with_api_config(cfg: crate::config::ApiProcessConfig) -> Self {
        let discord = Arc::new(DiscordStub {
            guilds: parking_lot::Mutex::new(vec![managed_guild(10), managed_guild(20)]),
            guild_responses: parking_lot::Mutex::new(std::collections::HashMap::new()),
            failed: AtomicBool::new(false),
            calls: AtomicUsize::new(0),
            token_calls: AtomicUsize::new(0),
            refresh_failed: AtomicBool::new(false),
            still_unauthorized: AtomicBool::new(false),
            me_unauthorized: AtomicBool::new(false),
            me_calls: AtomicUsize::new(0),
            unauthorized_until_refresh: AtomicBool::new(false),
            retire_during_lookup: parking_lot::Mutex::new(None),
            replace_destination_during_lookup: parking_lot::Mutex::new(None),
            member_roles: parking_lot::Mutex::new(std::collections::HashMap::new()),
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
                    let guilds = if query.contains_key("after") {
                        Vec::new()
                    } else {
                        handler.guilds.lock().clone()
                    };
                    let gate = handler.guild_responses.lock().remove(bearer);
                    if let Some(gate) = gate {
                        gate.captured.notify_one();
                        gate.release.notified().await;
                    }
                    Json(serde_json::json!(guilds)).into_response()
                }
            }),
        );
        let server = tokio::spawn(async move {
            axum::serve(listener, routes).await.unwrap();
        });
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
            .token_endpoint = Some(format!("http://{address}/token"));
        Arc::get_mut(&mut Arc::get_mut(&mut app).unwrap().oauth)
            .unwrap()
            .me_endpoint = Some(format!("http://{address}/me"));
        Arc::get_mut(&mut Arc::get_mut(&mut app).unwrap().oauth)
            .unwrap()
            .member_endpoint = Some(format!("http://{address}/members"));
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
            discord,
            server,
            path,
        }
    }
    async fn attach_save_writer(&mut self) -> Arc<jmodguard_bot::state::BotState> {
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
        let target = jmodguard_bot::control_server::spawn(Arc::clone(&bot))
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
}

fn set_flag(flag: &AtomicBool, value: bool) {
    flag.store(value, Ordering::SeqCst);
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
        crate::tenant::remove_sidecars(&self.path);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", self.path.display()));
        }
    }
}

struct TestDiscordActions;

#[async_trait::async_trait]
impl jmodguard_bot::action_worker::DiscordActions for TestDiscordActions {
    fn bot_user_id(&self) -> Option<i64> {
        None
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
    async fn ban(&self, _: i64, _: i64, _: u8, _: &str) -> jmodguard_bot::action_worker::Outcome {
        panic!("not a ban")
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

fn access_role(role_id: i64, level: db::guild_data::AccessLevel) -> db::guild_data::AccessRole {
    db::guild_data::AccessRole { role_id, level }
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

fn action_key(label: &str) -> String {
    format!("{}_{}", chrono::Utc::now().timestamp(), label)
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
    let allowed = TestDiscordActions;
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
    ] {
        let mut cfg = crate::config::ApiProcessConfig::default();
        cfg.web.oauth_client_id = "42".into();
        cfg.web.base_url = base_url.into();
        cfg.web.cors_origins = origins.iter().map(|origin| (*origin).into()).collect();
        let f = Fixture::with_api_config(cfg).await;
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

// --- Owner server directory routes -----------------------------------------

async fn enrollment_approver_cookie(f: &Fixture) -> String {
    f.session_cookie(99, Some("other-user-token"), None).await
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
