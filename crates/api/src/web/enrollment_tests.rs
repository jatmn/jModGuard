//! Authenticated HTTP regressions with local OAuth responses and real SQLite.
use super::*;
use crate::db;
use axum::body::Body;
use axum::extract::State;
use axum::http::Request;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tower::ServiceExt;

struct DiscordStub {
    guilds: parking_lot::Mutex<Vec<oauth::DiscordGuild>>,
    /// Holds the next guild list response until the test releases it.
    guild_response: parking_lot::Mutex<Option<Arc<GuildResponseGate>>>,
    calls: AtomicUsize,
    me_calls: AtomicUsize,
    retire_during_lookup: parking_lot::Mutex<Option<db::Db>>,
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

async fn stub_member(
    State(stub): State<Arc<DiscordStub>>,
    axum::extract::Path(guild): axum::extract::Path<u64>,
) -> Response {
    stub.member_calls.fetch_add(1, Ordering::SeqCst);
    match stub.member_roles.lock().get(&guild) {
        Some(roles) => Json(json!({ "roles": roles })).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn stub_token() -> Json<Value> {
    Json(json!({
        "access_token": "refreshed-token",
        "refresh_token": "refreshed-refresh",
        "expires_in": 3600,
    }))
}

async fn stub_me(State(stub): State<Arc<DiscordStub>>, headers: HeaderMap) -> Json<Value> {
    stub.me_calls.fetch_add(1, Ordering::SeqCst);
    let other = headers["authorization"] == "Bearer other-user-token";
    Json(json!({
        "id": if other { "99" } else { "42" },
        "username": "live-profile",
        "global_name": null,
        "avatar": null
    }))
}

async fn stub_guilds(
    State(stub): State<Arc<DiscordStub>>,
    headers: HeaderMap,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Json<Value> {
    let bearer = headers["authorization"].to_str().unwrap();
    assert!(
        matches!(
            bearer,
            "Bearer fixture-token" | "Bearer refreshed-token" | "Bearer other-user-token"
        ),
        "{bearer}"
    );
    stub.calls.fetch_add(1, Ordering::SeqCst);
    let retire = stub.retire_during_lookup.lock().take();
    if let Some(db) = retire {
        db::retire_guild_enrollment(&db, 10, 100).await.unwrap();
    }
    let guilds = if query.contains_key("after") {
        Vec::new()
    } else {
        stub.guilds.lock().clone()
    };
    let gate = stub.guild_response.lock().take();
    if let Some(gate) = gate {
        gate.captured.notify_one();
        gate.release.notified().await;
    }
    Json(json!(guilds))
}

impl Fixture {
    async fn new(operator: bool) -> Self {
        Self::with_oauth_client_id(operator, "42").await
    }
    async fn with_oauth_client_id(operator: bool, oauth_client_id: &str) -> Self {
        let mut cfg = crate::config::ApiProcessConfig::default();
        cfg.bot.owner_id = if operator { 42 } else { 99 };
        cfg.web.oauth_client_id = oauth_client_id.into();
        let discord = Arc::new(DiscordStub {
            guilds: parking_lot::Mutex::new(vec![managed_guild(10), managed_guild(20)]),
            guild_response: parking_lot::Mutex::new(None),
            calls: AtomicUsize::new(0),
            me_calls: AtomicUsize::new(0),
            retire_during_lookup: parking_lot::Mutex::new(None),
            member_roles: parking_lot::Mutex::new(std::collections::HashMap::new()),
            member_calls: AtomicUsize::new(0),
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let routes = Router::new()
            .route("/members/{guild}/member", get(stub_member))
            .route("/token", axum::routing::post(stub_token))
            .route("/me", get(stub_me))
            .route("/guilds", get(stub_guilds))
            .with_state(Arc::clone(&discord));
        let server = tokio::spawn(async move {
            axum::serve(listener, routes).await.unwrap();
        });
        let path = std::env::temp_dir().join(format!(
            "jmodguard_api_enrollment_{:032x}.db",
            rand::random::<u128>()
        ));
        let db = db::Db::open(&path, 2).unwrap();
        let mut app = ApiState::new(cfg, db).unwrap();
        let oauth = Arc::get_mut(&mut Arc::get_mut(&mut app).unwrap().oauth).unwrap();
        oauth.guilds_endpoint = Some(format!("http://{address}/guilds"));
        oauth.token_endpoint = Some(format!("http://{address}/token"));
        oauth.me_endpoint = Some(format!("http://{address}/me"));
        oauth.member_endpoint = Some(format!("http://{address}/members"));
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
    ) -> (StatusCode, Value) {
        let response = self.router.clone().oneshot(request).await.unwrap();
        if check_uncacheable {
            super::assert_uncacheable_headers(response.headers());
        }
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 512 * 1024)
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
        for &guild in guilds {
            f.enroll_and_activate(guild).await;
        }
        f
    }
    async fn enrollment(&self, guild: i64) -> db::GuildEnrollment {
        db::guild_enrollment(&self.app.db, guild)
            .await
            .unwrap()
            .unwrap()
    }
    fn session_id(&self) -> tower_sessions::session::Id {
        self.cookie.split_once('=').unwrap().1.parse().unwrap()
    }
    async fn session_cookie(&self, user_id: u64, token: Option<&str>) -> String {
        let session = Session::new(None, Arc::new(self.store.clone()), None);
        session.insert(SESSION_USER, user_id).await.unwrap();
        if let Some(token) = token {
            session.insert(SESSION_TOKEN, token).await.unwrap();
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
    fn calls(&self) -> usize {
        self.discord.calls.load(Ordering::SeqCst)
    }
    fn me_calls(&self) -> usize {
        self.discord.me_calls.load(Ordering::SeqCst)
    }
    fn member_calls(&self) -> usize {
        self.discord.member_calls.load(Ordering::SeqCst)
    }
    async fn resolve_guild_token(&self, path: &str) -> Option<String> {
        let guild = path.split('/').nth(3)?.parse::<i64>().ok()?;
        let enrollment = db::guild_enrollment(&self.app.db, guild).await.ok()??;
        Some(enrollment.id)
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
        self.request_token(method, path, body, token.as_deref())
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
    async fn post_ok(&self, path: &str, body: &str) -> Value {
        self.req_is("POST", path, body, 200).await
    }
    async fn post_is(&self, path: &str, body: &str, expected: u16) -> Value {
        self.req_is("POST", path, body, expected).await
    }
    async fn put_ok(&self, path: &str, body: &str) -> Value {
        self.req_is("PUT", path, body, 200).await
    }
    async fn json_is(&self, method: &str, path: &str, body: &Value, expected: u16) -> Value {
        self.req_is(method, path, &body.to_string(), expected).await
    }
    async fn json_ok(&self, method: &str, path: &str, body: &Value) -> Value {
        self.req_is(method, path, &body.to_string(), 200).await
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
        self.send_request(req, false).await
    }
    async fn preview_ok(&self, method: &str, path: &str, body: &str, preview: &str) -> Value {
        let (status, value) = self.request_preview(method, path, body, preview).await;
        assert_eq!(status, StatusCode::OK, "{method} {path}: {value}");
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
        self.send_request(req, true).await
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
        self.send_request(req.body(Body::from(body.to_owned())).unwrap(), false)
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
    async fn owner_post(&self, path: &str, body: &str) -> Value {
        self.owner_post_is(path, body, 200).await
    }
    async fn owner_post_is(&self, path: &str, body: &str, expected: u16) -> Value {
        self.owner_as_is(&self.cookie, "POST", path, body, expected)
            .await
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

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
        crate::tenant::remove_sidecars(&self.path);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", self.path.display()));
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

fn access_role(role_id: i64, level: db::guild_data::AccessLevel) -> db::guild_data::AccessRole {
    db::guild_data::AccessRole { role_id, level }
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

#[tokio::test(flavor = "multi_thread")]
async fn action_key_errors_survive_the_bot_control_link() {
    let mut f = Fixture::enrolled(true, &[10]).await;
    let bot = f.attach_save_writer().await;
    for (key, status, code) in [
        ("1_old", StatusCode::GONE, "action_request_expired"),
        ("invalid", StatusCode::BAD_REQUEST, "action_request_invalid"),
    ] {
        f.req_err(
            "POST",
            "/api/guilds/10/unban",
            &json!({"request_id":key,"user_id":"99"}).to_string(),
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
        let (status, value) = f.request_preview(method, &path, body, token).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}: {value}");
        assert_eq!(
            value["code"], "preview_read_only",
            "{method} {path}: {value}"
        );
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
    *f.discord.guild_response.lock() = Some(Arc::clone(&refresh));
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

#[tokio::test]
async fn system_admin_can_add_a_bot_server_without_a_server_admin_grant() {
    let f = Fixture::with_oauth_client_id(false, "123456789012345678").await;
    let owner = f.session_cookie(99, None).await;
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
    let enrollment = f.enrollment(guild).await;
    let (store, scope) = f.app.tenant.live(enrollment).await.unwrap();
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

    let cookie = f.session_cookie(99, Some("other-user-token")).await;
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
