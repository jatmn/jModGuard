//! The production API open is read-only. A settings save reaches a separate writer.
#![cfg(test)]
use jmodguard::config::{ApiProcessConfig, BotProcessConfig, ControlSecret};
use jmodguard::db::{self, Db, SqlExecutor};
use jmodguard::tenant::TenantRuntime;
use jmodguard_api::web::state::ApiState;
use jmodguard_api::web::updates::{
    RELEASE_LOOKUP_TIMEOUT, ReleaseCheckTick, ScheduledInstallPolicy, poll_scheduled_installs,
    record_release_checks, run_release_check_loop,
};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

const CHECKED_AT: i64 = 1_700_000_000;

fn temp_db(label: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "api_writer_{label}_{}_{}.db",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ))
}

struct InstallSnapshot {
    desired: Option<db::ComponentRelease>,
    desired_launcher: Option<db::ComponentRelease>,
    installed: Option<db::ComponentRelease>,
    state: String,
    auto_last_digest: Option<String>,
    auto_last_window: Option<String>,
}

async fn install_snapshot(db: &Db, component: &str) -> InstallSnapshot {
    let row = db::component_update(db, component).await.unwrap();
    let component_id = component.to_owned();
    let (auto_last_digest, auto_last_window) = db
        .with_conn(move |conn| {
            conn.query_row(
                "SELECT auto_last_digest, auto_last_window FROM component_updates WHERE component=?1",
                [component_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
        })
        .await
        .unwrap();
    InstallSnapshot {
        desired: row.desired,
        desired_launcher: row.desired_launcher,
        installed: row.installed,
        state: row.state,
        auto_last_digest,
        auto_last_window,
    }
}

async fn assert_install_unchanged(db: &Db, component: &str, before: &InstallSnapshot) {
    let after = install_snapshot(db, component).await;
    assert_eq!(after.desired, before.desired, "{component} desired");
    assert_eq!(
        after.desired_launcher, before.desired_launcher,
        "{component} desired_launcher"
    );
    assert_eq!(after.installed, before.installed, "{component} installed");
    assert_eq!(after.state, before.state, "{component} state");
    assert_ne!(after.state, "queued", "{component}");
    assert_eq!(
        after.auto_last_digest, before.auto_last_digest,
        "{component} auto_last_digest"
    );
    assert_eq!(
        after.auto_last_window, before.auto_last_window,
        "{component} auto_last_window"
    );
}

fn discover_release(
    component: &str,
    channel: &str,
    digest_nibble: char,
) -> Pin<Box<dyn std::future::Future<Output = anyhow::Result<db::ComponentRelease>> + Send>> {
    let release = test_release(component, channel, digest_nibble);
    Box::pin(async move { Ok(release) })
}

fn test_release(component: &str, channel: &str, digest_nibble: char) -> db::ComponentRelease {
    let digest = format!("sha256:{}", digest_nibble.to_string().repeat(64));
    db::ComponentRelease {
        upgrade: None,
        component: component.into(),
        channel: channel.into(),
        release_id: "test".into(),
        source_sha: "a".repeat(40),
        published_at: "2026-10-01T00:00:00Z".into(),
        image: format!("ghcr.io/jatmn/jmodguard-{component}"),
        digest,
        min_schema: db::CORE_SCHEMA_VERSION,
        max_schema: db::CORE_SCHEMA_VERSION,
        result_schema: db::CORE_SCHEMA_VERSION,
        min_api: 1,
        max_api: 1,
        launcher_protocol: 1,
        launcher: None,
        base_abi: if component == "webui" {
            "static-webui-v1".into()
        } else {
            "debian-bookworm-amd64".into()
        },
    }
}

fn pending_shutdown() -> Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
    Box::pin(std::future::pending())
}

fn watch_shutdown(
    rx: &tokio::sync::watch::Receiver<bool>,
) -> Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
    let mut rx = rx.clone();
    Box::pin(async move {
        while !*rx.borrow_and_update() {
            if rx.changed().await.is_err() {
                return;
            }
        }
    })
}

fn cleanup(path: &Path) {
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        let _ = std::fs::remove_file(format!("{}.guild.db{suffix}", path.display()));
    }
    jmodguard::tenant::remove_sidecars(path);
    if let Some(name) = path.file_name() {
        let mut key = name.to_os_string();
        key.push(".writer-link");
        let _ = std::fs::remove_file(path.with_file_name(key));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn api_paths_open_no_write_connection_and_save_through_the_bot() {
    let path = temp_db("control");
    let bot_db = Db::open(&path, 2).unwrap();
    let mut bot_cfg = BotProcessConfig::default();
    bot_cfg.db.path = path.clone();
    bot_cfg.bot.control_bind = "127.0.0.1:0".into();
    bot_cfg.bot.control_secret = ControlSecret::new("x".repeat(32));
    let _tenant = TenantRuntime::open(
        &bot_db,
        &bot_cfg.db,
        &bot_cfg.guild_stores,
        &bot_cfg.evidence,
    )
    .unwrap();
    let enrollment = db::enroll_test_dashboard_guild(&bot_db, 55_555, 1)
        .await
        .unwrap();
    let bot = jmodguard_bot::state::BotState::new(bot_cfg, bot_db).unwrap();
    bot.activation.mark_lock_held(true);
    assert!(
        db::claim_active_bot(
            &bot.db,
            bot.activation.instance(),
            jmodguard::control::now_ms(),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
        .await
        .unwrap()
    );
    bot.install_control_actor_lookup(|actor, _op| {
        (actor == 7).then_some(db::CachedGuildActor {
            guild_owner_id: 0,
            permissions: 1 << 5,
        })
    });
    let bound = jmodguard_bot::control_server::spawn(Arc::clone(&bot))
        .unwrap()
        .expect("control listener");

    let mut cfg = ApiProcessConfig::default();
    cfg.db.path = path.clone();
    cfg.db.pool_size = 2;
    cfg.bot.control_secret = ControlSecret::new("x".repeat(32));
    let opts = cfg.db_open_options();
    assert!(opts.read_only, "production API options stay read-only");
    assert!(!opts.migrate);
    let probe = Arc::new(db::StartupProbe::default());
    let _guard = db::enter_startup_probe(Some(Arc::clone(&probe)));
    let db = Db::open_with(opts).unwrap();
    assert!(db.is_read_only());
    let refused = db
        .with_conn(|conn| conn.transaction_immediate().map(|_| ()))
        .await;
    assert!(
        refused.is_err(),
        "a read-only API connection cannot begin a write"
    );
    assert_eq!(probe.immediate(), 0);
    cfg.bot.control_target = bound.to_string();
    let app = ApiState::new(cfg, db).unwrap();
    // The API's cost collector can persist through the normal process-only
    // writer operation while the API's own SQLite connection stays read-only.
    use db::bunny_costs::{
        BunnyCostSnapshot, BunnyDayCost, BunnyMonthData, BunnyService, bunny_cost_snapshots,
    };
    let month = chrono::NaiveDate::from_ymd_opt(2026, 10, 1).unwrap();
    let observed = month.and_hms_opt(12, 0, 0).unwrap().and_utc().timestamp();
    let first = [3; 32];
    let second = [4; 32];
    for (source_digest, fetched_at, cost) in [
        (first, observed, 0.25),
        (second, observed + 1, 0.75),
        (first, observed - 1, 0.10),
        (first, observed, 0.25),
    ] {
        let snapshot = BunnyCostSnapshot {
            month,
            fetched_at,
            data: BunnyMonthData {
                days: [(
                    month,
                    BunnyDayCost {
                        storage: cost,
                        ..BunnyDayCost::default()
                    },
                )]
                .into(),
                ..BunnyMonthData::default()
            },
        };
        assert!(matches!(
            app.commit(db::ControlOp::StoreBunnyCostSnapshot {
                service: BunnyService::Storage,
                source_digest,
                snapshot,
            })
            .await
            .unwrap(),
            db::ControlReply::Saved { .. },
        ));
    }
    for (digest, expected) in [(first, 0.25), (second, 0.75)] {
        let costs = bunny_cost_snapshots(&app.db, BunnyService::Storage, digest, month, month)
            .await
            .unwrap();
        assert_eq!(costs.len(), 1, "both source histories survive the switch");
        assert_eq!(costs[0].data.month_to_date, Some(expected));
    }

    let rejected = app
        .commit_actor(
            9,
            db::ControlOp::PatchSettings {
                scope: db::ScopeWire {
                    global: false,
                    guild_id: 55_555,
                    enrollment_id: enrollment.id.clone(),
                    joined_at_ns: 1,
                },
                prefix: db::FieldPatch::Set("!revoked".into()),
                bot_name: db::FieldPatch::Absent,
                reconcile: false,
            },
        )
        .await
        .unwrap();
    assert!(matches!(rejected, db::ControlReply::Failed { .. }));
    assert_ne!(
        db::get_settings(&bot.db, 55_555).await.unwrap().prefix,
        "!revoked"
    );
    let reply = app
        .commit_actor(
            7,
            db::ControlOp::PatchSettings {
                scope: db::ScopeWire {
                    global: false,
                    guild_id: 55_555,
                    enrollment_id: enrollment.id.clone(),
                    joined_at_ns: 1,
                },
                prefix: db::FieldPatch::Set("!saved".into()),
                bot_name: db::FieldPatch::Absent,
                reconcile: false,
            },
        )
        .await
        .unwrap();
    assert!(matches!(reply, db::ControlReply::Saved { .. }));
    assert_eq!(
        probe.immediate(),
        0,
        "the settings save must not open a write transaction on the API"
    );
    assert_eq!(
        db::get_settings(&bot.db, 55_555).await.unwrap().prefix,
        "!saved"
    );
    // Only the production bot writer can persist the managed list.
    let scope = db::ConfigurationScope::Guild(enrollment.clone());
    let hash = "ab".repeat(32);
    let add = db::ControlOp::AddKnownBadImage {
        scope: scope.to_wire(),
        hash: hash.clone(),
        note: Some("confirmed spam".into()),
    };
    assert!(matches!(
        app.commit_actor(9, add.clone()).await.unwrap(),
        db::ControlReply::Failed { .. }
    ));
    let db::ControlReply::Saved { body: saved } = app.commit_actor(7, add.clone()).await.unwrap()
    else {
        panic!("the writer did not acknowledge the inserted image");
    };
    let db::ControlReply::Unchanged { body: duplicate } = app.commit_actor(7, add).await.unwrap()
    else {
        panic!("the writer did not acknowledge the original image");
    };
    let saved_patch = &saved["config_patch"];
    let duplicate_patch = &duplicate["config_patch"];
    assert_eq!(duplicate_patch["value"], saved_patch["value"]);
    assert_eq!(
        duplicate_patch["previous_revision"],
        saved_patch["revision"]
    );
    assert_eq!(duplicate_patch["revision"], saved_patch["revision"]);
    let rows = db::load_enrolled_web_config_snapshot(&app.db, scope.clone())
        .await
        .unwrap()
        .known_bad_images;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].hash, hash);
    assert_eq!(rows[0].actor, "unknown");
    assert_eq!(saved_patch["value"], serde_json::json!(rows[0]));
    assert_eq!(probe.immediate(), 0, "hash saves open no API writer");
    let remove = db::ControlOp::RemoveKnownBadImage {
        scope: scope.to_wire(),
        hash,
    };
    assert!(matches!(
        app.commit_actor(7, remove).await.unwrap(),
        db::ControlReply::Saved { .. }
    ));
    assert!(
        db::load_enrolled_web_config_snapshot(&app.db, scope)
            .await
            .unwrap()
            .known_bad_images
            .is_empty()
    );
    drop(app);
    drop(bot);
    cleanup(&path);
}

#[tokio::test(flavor = "multi_thread")]
async fn missing_control_secret_fails_api_writes_closed() {
    let path = temp_db("secret");
    let _writer = Db::open(&path, 2).unwrap();
    let mut cfg = ApiProcessConfig::default();
    cfg.db.path = path.clone();
    cfg.db.pool_size = 2;
    let db = Db::open_with(cfg.db_open_options()).unwrap();
    assert!(db.is_read_only());
    let app = ApiState::new(cfg, db).unwrap();
    let error = app
        .commit(db::ControlOp::AbortUpgrade { id: "1".into() })
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "control link unavailable");
    drop(app);
    cleanup(&path);
}

#[tokio::test(flavor = "multi_thread")]
async fn missing_control_secret_does_not_start_the_listener() {
    let path = temp_db("bot-secret");
    let db = Db::open(&path, 2).unwrap();
    let mut cfg = BotProcessConfig::default();
    cfg.db.path = path.clone();
    cfg.bot.control_bind = "127.0.0.1:0".into();
    let bot = jmodguard_bot::state::BotState::new(cfg, db).unwrap();
    let started = jmodguard_bot::control_server::spawn(Arc::clone(&bot)).unwrap();
    assert!(started.is_none());
    drop(bot);
    cleanup(&path);
}

#[tokio::test(flavor = "multi_thread")]
async fn normal_api_routes_and_startup_do_not_open_a_writer() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let path = temp_db("router");
    let schema = Db::open(&path, 2).unwrap();
    drop(schema);
    let mut cfg = ApiProcessConfig::default();
    cfg.db.path = path.clone();
    cfg.db.pool_size = 2;
    let opts = cfg.db_open_options();
    assert!(opts.read_only);
    assert!(!opts.migrate);
    let flag = Arc::new(AtomicBool::new(false));
    db::arm_writer_open_tripwire(Arc::clone(&flag));
    let db = jmodguard_api::startup::open_database(&cfg).await.unwrap();
    assert!(db.is_read_only());
    assert!(
        !flag.load(Ordering::SeqCst),
        "startup open must stay read-only"
    );
    let app = ApiState::new(cfg, db).unwrap();
    assert!(app.db.is_read_only());
    let _router = jmodguard_api::web::router(Arc::clone(&app));
    assert!(
        !flag.load(Ordering::SeqCst),
        "building the normal router must not open a writer"
    );
    cleanup(&path);
}

async fn read_serves_and_write_is_unavailable(cfg: ApiProcessConfig, path: PathBuf) {
    let db = Db::open_with(cfg.db_open_options()).unwrap();
    assert!(db.is_read_only());
    let app = ApiState::new(cfg, db).unwrap();
    assert!(app.poll_config_version().await.is_ok());
    let error = app
        .commit(db::ControlOp::AbortUpgrade { id: "1".into() })
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "control link unavailable");
    drop(app);
    cleanup(&path);
}

#[tokio::test(flavor = "multi_thread")]
async fn unset_control_target_serves_a_read_and_a_write_is_unavailable() {
    let path = temp_db("unset-bind");
    let _writer = Db::open(&path, 2).unwrap();
    let mut cfg = ApiProcessConfig::default();
    cfg.db.path = path.clone();
    cfg.db.pool_size = 2;
    cfg.bot.control_secret = ControlSecret::new("x".repeat(32));
    assert!(cfg.bot.control_target.is_empty());
    read_serves_and_write_is_unavailable(cfg, path).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn empty_control_target_serves_a_read_and_a_write_is_unavailable() {
    let path = temp_db("empty-bind");
    let _writer = Db::open(&path, 2).unwrap();
    let mut cfg = ApiProcessConfig::default();
    cfg.db.path = path.clone();
    cfg.db.pool_size = 2;
    cfg.bot.control_target = String::new();
    cfg.bot.control_secret = ControlSecret::new("x".repeat(32));
    read_serves_and_write_is_unavailable(cfg, path).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn owner_check_through_the_control_link_stores_a_fresh_candidate() {
    let path = temp_db("check");
    let bot_db = Db::open(&path, 2).unwrap();
    let mut bot_cfg = BotProcessConfig::default();
    bot_cfg.db.path = path.clone();
    bot_cfg.bot.control_bind = "127.0.0.1:0".into();
    bot_cfg.bot.control_secret = ControlSecret::new("x".repeat(32));
    let bot = jmodguard_bot::state::BotState::new(bot_cfg, bot_db).unwrap();
    bot.activation.mark_lock_held(true);
    assert!(
        db::claim_active_bot(
            &bot.db,
            bot.activation.instance(),
            jmodguard::control::now_ms(),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
        .await
        .unwrap()
    );
    let bound = jmodguard_bot::control_server::spawn(Arc::clone(&bot))
        .unwrap()
        .expect("control listener");
    let mut cfg = ApiProcessConfig::default();
    cfg.db.path = path.clone();
    cfg.db.pool_size = 2;
    cfg.bot.control_secret = ControlSecret::new("x".repeat(32));
    cfg.bot.control_target = bound.to_string();
    let probe = Arc::new(db::StartupProbe::default());
    let _guard = db::enter_startup_probe(Some(Arc::clone(&probe)));
    let db = Db::open_with(cfg.db_open_options()).unwrap();
    let app = Arc::new(ApiState::new(cfg, db).unwrap());
    let state = db::component_update(&app.db, "bot").await.unwrap();
    let now = CHECKED_AT;
    let candidate = db::ComponentRelease {
        component: "bot".into(),
        channel: state.channel.clone(),
        release_id: "test".into(),
        source_sha: "a".repeat(40),
        published_at: "2026-10-01T00:00:00Z".into(),
        image: "ghcr.io/jatmn/jmodguard-bot".into(),
        digest: format!("sha256:{}", "c".repeat(64)),
        min_schema: db::CORE_SCHEMA_VERSION,
        max_schema: db::CORE_SCHEMA_VERSION,
        result_schema: db::CORE_SCHEMA_VERSION,
        min_api: 1,
        max_api: 1,
        launcher_protocol: 1,
        launcher: None,
        base_abi: "debian-bookworm-amd64".into(),
        upgrade: None,
    };
    let reply = app
        .commit(db::ControlOp::RecordUpdateCheck {
            component: "bot".into(),
            channel: state.channel.clone(),
            candidate: Some(candidate),
            error: None,
            now,
        })
        .await
        .unwrap();
    assert!(matches!(reply, db::ControlReply::Saved { .. }), "{reply:?}");
    let stored = db::component_update(&bot.db, "bot").await.unwrap();
    assert_eq!(
        stored.candidate.unwrap().digest,
        format!("sha256:{}", "c".repeat(64))
    );
    assert!(
        !jmodguard_api::web::updates::release_check_is_stale(stored.checked_at, now),
        "an install immediately after Check must not be stale"
    );
    let before_probe = probe.immediate();
    let before_bot = install_snapshot(&bot.db, "bot").await;
    let before_api = install_snapshot(&bot.db, "api").await;
    let before_webui = install_snapshot(&bot.db, "webui").await;
    assert!(
        record_release_checks(
            &app,
            |component, channel| discover_release(component, channel, 'd'),
            RELEASE_LOOKUP_TIMEOUT,
            pending_shutdown(),
        )
        .await
        .finished
    );
    assert_eq!(
        probe.immediate(),
        before_probe,
        "the hourly API timer must not open a local write transaction"
    );
    let expected_digest = format!("sha256:{}", "d".repeat(64));
    for component in ["bot", "api", "webui"] {
        let stored = db::component_update(&bot.db, component).await.unwrap();
        assert_eq!(stored.candidate.unwrap().digest, expected_digest);
        assert!(stored.checked_at.is_some());
        assert!(stored.check_error.is_none());
    }
    assert_install_unchanged(&bot.db, "bot", &before_bot).await;
    assert_install_unchanged(&bot.db, "api", &before_api).await;
    assert_install_unchanged(&bot.db, "webui", &before_webui).await;

    let policy = app
        .commit(db::ControlOp::SetUpdatePolicy {
            component: "api".into(),
            channel: "stable".into(),
            cadence: "daily".into(),
            unattended_allowed: true,
        })
        .await
        .unwrap();
    assert!(matches!(policy, db::ControlReply::Saved { .. }));
    let before_api = install_snapshot(&bot.db, "api").await;
    assert!(
        record_release_checks(
            &app,
            |component, channel| discover_release(component, channel, 'e'),
            RELEASE_LOOKUP_TIMEOUT,
            pending_shutdown(),
        )
        .await
        .finished
    );
    let api_row = db::component_update(&bot.db, "api").await.unwrap();
    assert!(api_row.desired.is_none());
    assert_ne!(api_row.state, "queued");
    assert_install_unchanged(&bot.db, "api", &before_api).await;
    drop(app);
    drop(bot);
    cleanup(&path);
}

#[tokio::test(flavor = "multi_thread")]
async fn background_check_records_the_channel_digest_and_does_not_install() {
    let (bot, app, path, _enrollment) = linked_writer("bg-digest").await;
    let probe = Arc::new(db::StartupProbe::default());
    let _guard = db::enter_startup_probe(Some(Arc::clone(&probe)));
    let before_probe = probe.immediate();
    let snapshots = [
        ("bot", install_snapshot(&bot.db, "bot").await),
        ("api", install_snapshot(&bot.db, "api").await),
        ("webui", install_snapshot(&bot.db, "webui").await),
    ];
    app.commit(db::ControlOp::RecordUpdateCheck {
        component: "bot".into(),
        channel: db::component_update(&app.db, "bot").await.unwrap().channel,
        candidate: None,
        error: Some("seed".into()),
        now: CHECKED_AT,
    })
    .await
    .unwrap();
    assert!(
        record_release_checks(
            &app,
            |component, channel| discover_release(component, channel, 'f'),
            RELEASE_LOOKUP_TIMEOUT,
            pending_shutdown(),
        )
        .await
        .finished
    );
    assert_eq!(probe.immediate(), before_probe);
    let expected_digest = format!("sha256:{}", "f".repeat(64));
    for component in ["bot", "api", "webui"] {
        let stored = db::component_update(&bot.db, component).await.unwrap();
        assert_eq!(stored.candidate.unwrap().digest, expected_digest);
        assert!(stored.checked_at.is_some());
        assert!(stored.check_error.is_none());
    }
    for (component, before) in snapshots {
        assert_install_unchanged(&bot.db, component, &before).await;
    }
    drop(app);
    drop(bot);
    cleanup(&path);
}

#[tokio::test(flavor = "multi_thread")]
async fn background_check_records_a_lookup_error_and_does_not_install() {
    let (bot, app, path, _enrollment) = linked_writer("bg-err").await;
    let seed = test_release("bot", "latest", '1');
    app.commit(db::ControlOp::RecordUpdateCheck {
        component: "bot".into(),
        channel: "latest".into(),
        candidate: Some(seed.clone()),
        error: None,
        now: 1,
    })
    .await
    .unwrap();
    let before = [
        ("bot", install_snapshot(&bot.db, "bot").await),
        ("api", install_snapshot(&bot.db, "api").await),
        ("webui", install_snapshot(&bot.db, "webui").await),
    ];
    let calls = AtomicUsize::new(0);
    assert!(
        record_release_checks(
            &app,
            |_component, _channel| {
                calls.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { anyhow::bail!("registry lookup failed") })
            },
            RELEASE_LOOKUP_TIMEOUT,
            pending_shutdown(),
        )
        .await
        .finished
    );
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    for component in ["bot", "api", "webui"] {
        let stored = db::component_update(&bot.db, component).await.unwrap();
        assert!(
            stored
                .check_error
                .as_deref()
                .is_some_and(|err| err.contains("registry lookup failed"))
        );
        assert!(stored.checked_at.is_some());
    }
    let bot_row = db::component_update(&bot.db, "bot").await.unwrap();
    assert_eq!(bot_row.candidate.unwrap().digest, seed.digest);
    for (component, snap) in before {
        assert_install_unchanged(&bot.db, component, &snap).await;
    }
    drop(app);
    drop(bot);
    cleanup(&path);
}

#[tokio::test(flavor = "multi_thread")]
async fn background_check_records_a_lookup_timeout_and_does_not_install() {
    let (bot, app, path, _enrollment) = linked_writer("bg-timeout").await;
    let before = [
        ("bot", install_snapshot(&bot.db, "bot").await),
        ("api", install_snapshot(&bot.db, "api").await),
        ("webui", install_snapshot(&bot.db, "webui").await),
    ];
    assert!(
        tokio::time::timeout(
            Duration::from_secs(2),
            record_release_checks(
                &app,
                // A lookup that never answers can only end at the lookup timeout.
                |_component, _channel| Box::pin(std::future::pending()),
                Duration::from_millis(50),
                pending_shutdown(),
            )
        )
        .await
        .expect("release checks exceeded their timeout budget")
        .finished
    );
    for component in ["bot", "api", "webui"] {
        let stored = db::component_update(&bot.db, component).await.unwrap();
        assert!(
            stored
                .check_error
                .as_deref()
                .is_some_and(|err| err.contains("timed out"))
        );
    }
    for (component, snap) in before {
        assert_install_unchanged(&bot.db, component, &snap).await;
    }
    drop(app);
    drop(bot);
    cleanup(&path);
}

#[tokio::test(flavor = "multi_thread")]
async fn background_check_records_http_429_and_does_not_retry() {
    let (bot, app, path, _enrollment) = linked_writer("bg-429").await;
    let seed = test_release("bot", "latest", '3');
    app.commit(db::ControlOp::RecordUpdateCheck {
        component: "bot".into(),
        channel: "latest".into(),
        candidate: Some(seed.clone()),
        error: None,
        now: 1,
    })
    .await
    .unwrap();
    let before = install_snapshot(&bot.db, "bot").await;
    let calls = AtomicUsize::new(0);
    assert!(
        record_release_checks(
            &app,
            |_component, _channel| {
                calls.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { anyhow::bail!("registry returned HTTP 429") })
            },
            RELEASE_LOOKUP_TIMEOUT,
            pending_shutdown(),
        )
        .await
        .finished
    );
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    let bot_row = db::component_update(&bot.db, "bot").await.unwrap();
    assert!(
        bot_row
            .check_error
            .as_deref()
            .is_some_and(|err| err.contains("429"))
    );
    assert_eq!(bot_row.candidate.unwrap().digest, seed.digest);
    assert_install_unchanged(&bot.db, "bot", &before).await;
    drop(app);
    drop(bot);
    cleanup(&path);
}

#[tokio::test(flavor = "multi_thread")]
async fn background_check_skips_record_when_update_lease_held() {
    let (bot, app, path, _enrollment) = linked_writer("bg-lease").await;
    let owner = test_release("bot", "latest", '3');
    assert!(
        record_release_checks(
            &app,
            |component, channel| discover_release(component, channel, '3'),
            RELEASE_LOOKUP_TIMEOUT,
            pending_shutdown(),
        )
        .await
        .finished
    );
    let seeded = db::component_update(&bot.db, "bot").await.unwrap();
    assert_eq!(seeded.candidate.unwrap().digest, owner.digest);
    // Claim at the completed check's UTC timestamp, the clock the next check uses.
    let now = seeded.checked_at.expect("seed bot check was recorded");
    let held = "ab".repeat(16);
    let claim = app
        .commit(db::ControlOp::ClaimUpdateLease {
            component: "bot".into(),
            owner: held.clone(),
            now,
            ttl: 240,
        })
        .await
        .unwrap();
    assert!(matches!(claim, db::ControlReply::Saved { .. }), "{claim:?}");
    assert!(
        record_release_checks(
            &app,
            |component, channel| discover_release(component, channel, 'd'),
            RELEASE_LOOKUP_TIMEOUT,
            pending_shutdown(),
        )
        .await
        .finished
    );
    let bot_row = db::component_update(&bot.db, "bot").await.unwrap();
    assert_eq!(bot_row.candidate.unwrap().digest, owner.digest);
    let api_row = db::component_update(&bot.db, "api").await.unwrap();
    assert_eq!(
        api_row.candidate.unwrap().digest,
        format!("sha256:{}", "d".repeat(64))
    );
    app.commit(db::ControlOp::ReleaseUpdateLease {
        component: "bot".into(),
        owner: held,
    })
    .await
    .unwrap();
    drop(app);
    drop(bot);
    cleanup(&path);
}

#[tokio::test(flavor = "multi_thread")]
async fn background_check_skips_scheduled_install_when_update_lease_held() {
    let (bot, app, path, _enrollment) = linked_writer("bg-lease-install").await;
    app.commit(db::ControlOp::SetUpdatePolicy {
        component: "bot".into(),
        channel: "nightly".into(),
        cadence: "weekly".into(),
        unattended_allowed: true,
    })
    .await
    .unwrap();
    app.commit(db::ControlOp::SetUpdatePolicy {
        component: "api".into(),
        channel: "stable".into(),
        cadence: "daily".into(),
        unattended_allowed: true,
    })
    .await
    .unwrap();
    let now = seed_promoted_checks(&app, &bot.db).await;
    let held = "cd".repeat(16);
    let claim = app
        .commit(db::ControlOp::ClaimUpdateLease {
            component: "bot".into(),
            owner: held.clone(),
            now,
            ttl: 240,
        })
        .await
        .unwrap();
    assert!(matches!(claim, db::ControlReply::Saved { .. }), "{claim:?}");
    let before_bot = install_snapshot(&bot.db, "bot").await;
    let apply = ScheduledInstallPolicy::enabled(true, true);
    let batch = record_release_checks(
        &app,
        |component, channel| {
            let nibble = if component == "api" { 'a' } else { 'c' };
            let release = promoted_release(component, channel, nibble);
            Box::pin(async move { Ok(release) })
        },
        RELEASE_LOOKUP_TIMEOUT,
        pending_shutdown(),
    )
    .await;
    assert!(batch.finished);
    assert!(batch.lease_held.contains("bot"));
    poll_scheduled_installs(&app, &batch.lease_held, apply).await;
    assert_install_unchanged(&bot.db, "bot", &before_bot).await;
    let api_row = db::component_update(&bot.db, "api").await.unwrap();
    assert_eq!(api_row.state, "queued");
    assert_eq!(
        api_row.desired.unwrap().digest,
        format!("sha256:{}", "a".repeat(64))
    );
    app.commit(db::ControlOp::ReleaseUpdateLease {
        component: "bot".into(),
        owner: held,
    })
    .await
    .unwrap();
    drop(app);
    drop(bot);
    cleanup(&path);
}

#[tokio::test(flavor = "multi_thread")]
async fn background_check_skips_overlapping_ticks() {
    let (bot, app, path, _enrollment) = linked_writer("bg-overlap").await;
    let gate = Arc::new(tokio::sync::Notify::new());
    let tick_notify = Arc::new(tokio::sync::Notify::new());
    let in_flight = Arc::new(AtomicUsize::new(0));
    let calls = Arc::new(AtomicUsize::new(0));
    let (lookup_started_tx, mut lookup_started_rx) = tokio::sync::mpsc::channel(8);
    let (parked_tx, mut parked_rx) = tokio::sync::watch::channel(0u32);
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let app_task = Arc::clone(&app);
    let gate_worker = Arc::clone(&gate);
    let in_flight_worker = Arc::clone(&in_flight);
    let calls_worker = Arc::clone(&calls);
    let tick = ReleaseCheckTick::coalescing(Arc::clone(&tick_notify), parked_tx);
    tick.fire();
    let worker = tokio::spawn(async move {
        run_release_check_loop(
            app_task,
            tick,
            RELEASE_LOOKUP_TIMEOUT,
            move |component, channel| {
                let (component, channel) = (component.to_owned(), channel.to_owned());
                let gate = Arc::clone(&gate_worker);
                let in_flight = Arc::clone(&in_flight_worker);
                let calls = Arc::clone(&calls_worker);
                let lookup_started_tx = lookup_started_tx.clone();
                Box::pin(async move {
                    let ordinal = calls.fetch_add(1, Ordering::SeqCst) + 1;
                    let active = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                    assert!(active <= 1, "overlapping release checks");
                    lookup_started_tx
                        .send(ordinal)
                        .await
                        .expect("test must receive lookup start signals");
                    if ordinal == 1 {
                        gate.notified().await;
                    }
                    in_flight.fetch_sub(1, Ordering::SeqCst);
                    Ok(test_release(&component, &channel, '4'))
                })
            },
            || watch_shutdown(&stop_rx),
            ScheduledInstallPolicy::enabled(false, false),
        )
        .await;
    });
    let wait = Duration::from_secs(5);
    assert_eq!(
        tokio::time::timeout(wait, lookup_started_rx.recv())
            .await
            .expect("first lookup did not start in time"),
        Some(1)
    );
    tick_notify.notify_one();
    tick_notify.notify_one();
    tick_notify.notify_one();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    gate.notify_one();
    for expected in [2, 3] {
        assert_eq!(
            tokio::time::timeout(wait, lookup_started_rx.recv())
                .await
                .expect("lookup did not finish the first tick in time"),
            Some(expected)
        );
    }
    for expected in [4, 5, 6] {
        assert_eq!(
            tokio::time::timeout(wait, lookup_started_rx.recv())
                .await
                .expect("second tick did not run in time"),
            Some(expected)
        );
    }
    assert_eq!(calls.load(Ordering::SeqCst), 6);
    const SECOND_TICK_PARKED: u32 = 2;
    let parked = tokio::time::timeout(wait, async {
        while *parked_rx.borrow() < SECOND_TICK_PARKED {
            if parked_rx.changed().await.is_err() {
                break;
            }
        }
    })
    .await;
    assert!(
        parked.is_ok() && *parked_rx.borrow() >= SECOND_TICK_PARKED,
        "release check loop did not park after the second tick"
    );
    let _ = stop_tx.send(true);
    worker.await.unwrap();
    drop(app);
    drop(bot);
    cleanup(&path);
}

#[tokio::test(flavor = "multi_thread")]
async fn background_check_stops_on_shutdown_without_installing() {
    let (bot, app, path, _enrollment) = linked_writer("bg-shutdown").await;
    let api_gate = Arc::new(tokio::sync::Notify::new());
    let webui_called = Arc::new(AtomicUsize::new(0));
    let (api_entered_tx, mut api_entered_rx) = tokio::sync::mpsc::channel(1);
    let tick_notify = Arc::new(tokio::sync::Notify::new());
    let (parked_tx, _parked_rx) = tokio::sync::watch::channel(0u32);
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let app_task = Arc::clone(&app);
    let api_gate_worker = Arc::clone(&api_gate);
    let webui_called_worker = Arc::clone(&webui_called);
    let tick = ReleaseCheckTick::coalescing(Arc::clone(&tick_notify), parked_tx);
    tick.fire();
    let worker = tokio::spawn(async move {
        run_release_check_loop(
            app_task,
            tick,
            RELEASE_LOOKUP_TIMEOUT,
            move |component, channel| {
                let (component, channel) = (component.to_owned(), channel.to_owned());
                let api_gate = Arc::clone(&api_gate_worker);
                let webui_called = Arc::clone(&webui_called_worker);
                let api_entered_tx = api_entered_tx.clone();
                Box::pin(async move {
                    if component == "bot" {
                        return Ok(test_release(&component, &channel, '5'));
                    }
                    if component == "api" {
                        let _ = api_entered_tx.try_send(());
                        api_gate.notified().await;
                        Ok(test_release(&component, &channel, '6'))
                    } else {
                        webui_called.fetch_add(1, Ordering::SeqCst);
                        Ok(test_release(&component, &channel, '7'))
                    }
                })
            },
            || watch_shutdown(&stop_rx),
            ScheduledInstallPolicy::enabled(false, false),
        )
        .await;
    });
    let wait = Duration::from_secs(5);
    tokio::time::timeout(wait, api_entered_rx.recv())
        .await
        .expect("api discover did not start in time")
        .expect("api discover exited before signaling");
    let _ = stop_tx.send(true);
    api_gate.notify_one();
    tokio::time::timeout(wait, worker)
        .await
        .expect("release check loop did not stop in time")
        .unwrap();
    let bot_row = db::component_update(&bot.db, "bot").await.unwrap();
    assert_eq!(
        bot_row.candidate.unwrap().digest,
        format!("sha256:{}", "5".repeat(64))
    );
    let api_row = db::component_update(&bot.db, "api").await.unwrap();
    assert!(api_row.check_error.is_none());
    assert_eq!(webui_called.load(Ordering::SeqCst), 0);
    for component in ["bot", "api", "webui"] {
        let row = db::component_update(&bot.db, component).await.unwrap();
        assert_ne!(row.state, "queued");
    }
    for component in ["bot", "api", "webui"] {
        let owner = format!("{:032x}", rand::random::<u128>());
        let claim = app
            .commit(db::ControlOp::ClaimUpdateLease {
                component: component.into(),
                owner,
                now: CHECKED_AT,
                ttl: 240,
            })
            .await
            .unwrap();
        assert_eq!(
            claim,
            db::ControlReply::Saved {
                body: serde_json::json!(true)
            },
            "{component} lease must be free after shutdown"
        );
    }
    drop(app);
    drop(bot);
    cleanup(&path);
}

fn running_observation(now: i64) -> db::ComponentObservation {
    db::ComponentObservation {
        source_sha: "b".repeat(40),
        executable_sha256: "c".repeat(64),
        admin_sha256: None,
        base_image_sha: "d".repeat(40),
        started_at: now,
        min_schema: db::CORE_SCHEMA_VERSION,
        max_schema: db::CORE_SCHEMA_VERSION,
        api_capability: 1,
        self_update_enabled: true,
        base_abi: "debian-bookworm-amd64".into(),
        guild_schema: Some(1),
        update_protocol: db::UPDATE_CONTROL_PROTOCOL,
        launcher_revision: db::LAUNCHER_REVISION,
        baked_launcher_revision: db::LAUNCHER_REVISION,
    }
}

fn promoted_release(component: &str, channel: &str, nibble: char) -> db::ComponentRelease {
    let mut release = test_release(component, channel, nibble);
    release.upgrade = Some(db::UpgradeCompatibility {
        control_protocol: db::UPDATE_CONTROL_PROTOCOL,
        min_core: 15,
        min_guild: 1,
        guild_schema: 1,
    });
    release.launcher = Some(db::LauncherCompatibility {
        revision: db::LAUNCHER_REVISION,
        min_revision: db::REQUIRED_LAUNCHER_REVISION,
    });
    release
}

/// Records promoted `'0'` candidates through a release check, then observes the
/// bot and API at that check's UTC timestamp, the clock scheduled installs use.
/// Returns the timestamp.
async fn seed_promoted_checks(app: &Arc<ApiState>, writer: &Db) -> i64 {
    assert!(
        record_release_checks(
            app,
            |component, channel| {
                let release = promoted_release(component, channel, '0');
                Box::pin(async move { Ok(release) })
            },
            RELEASE_LOOKUP_TIMEOUT,
            pending_shutdown(),
        )
        .await
        .finished
    );
    let checked = db::component_update(writer, "bot").await.unwrap();
    assert_eq!(
        checked.candidate,
        Some(promoted_release("bot", &checked.channel, '0'))
    );
    let now = checked.checked_at.expect("seed bot check was recorded");
    for component in ["bot", "api"] {
        app.commit(db::ControlOp::RecordBakedComponentRunning {
            component: component.into(),
            observation: running_observation(now),
            now,
        })
        .await
        .unwrap();
    }
    now
}

#[tokio::test(flavor = "multi_thread")]
async fn background_check_still_schedules_promoted_cadences() {
    let (bot, app, path, _enrollment) = linked_writer("bg-cadence").await;
    app.commit(db::ControlOp::SetUpdatePolicy {
        component: "bot".into(),
        channel: "nightly".into(),
        cadence: "weekly".into(),
        unattended_allowed: true,
    })
    .await
    .unwrap();
    app.commit(db::ControlOp::SetUpdatePolicy {
        component: "api".into(),
        channel: "stable".into(),
        cadence: "daily".into(),
        unattended_allowed: true,
    })
    .await
    .unwrap();
    seed_promoted_checks(&app, &bot.db).await;
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    // The loop reports each tick it finishes, scheduled installs included.
    let (parked_tx, mut parked_rx) = tokio::sync::watch::channel(0u32);
    let app_task = Arc::clone(&app);
    let worker = tokio::spawn(async move {
        let tick_notify = Arc::new(tokio::sync::Notify::new());
        let tick = ReleaseCheckTick::coalescing(tick_notify.clone(), parked_tx);
        tick.fire();
        run_release_check_loop(
            app_task,
            tick,
            RELEASE_LOOKUP_TIMEOUT,
            |component, channel| {
                let nibble = match component {
                    "bot" => 'b',
                    "api" => 'a',
                    _ => 'c',
                };
                let release = promoted_release(component, channel, nibble);
                Box::pin(async move { Ok(release) })
            },
            || watch_shutdown(&stop_rx),
            ScheduledInstallPolicy::enabled(true, true),
        )
        .await;
    });
    tokio::time::timeout(
        Duration::from_secs(3),
        parked_rx.wait_for(|ticks| *ticks >= 1),
    )
    .await
    .expect("the release check tick did not finish")
    .unwrap();
    let _ = stop_tx.send(true);
    worker.await.unwrap();
    let bot_row = db::component_update(&bot.db, "bot").await.unwrap();
    let api_row = db::component_update(&bot.db, "api").await.unwrap();
    let webui_row = db::component_update(&bot.db, "webui").await.unwrap();
    assert_eq!(bot_row.state, "queued");
    assert_eq!(api_row.state, "queued");
    assert_eq!(
        bot_row.desired.unwrap().digest,
        format!("sha256:{}", "b".to_string().repeat(64))
    );
    assert_eq!(
        api_row.desired.unwrap().digest,
        format!("sha256:{}", "a".to_string().repeat(64))
    );
    assert!(webui_row.desired.is_none());
    assert_ne!(webui_row.state, "queued");
    assert!(webui_row.candidate.is_some());
    drop(app);
    drop(bot);
    cleanup(&path);
}

#[tokio::test(flavor = "multi_thread")]
async fn scheduled_install_respects_active_lease_without_skip_set() {
    let (bot, app, path, _enrollment) = linked_writer("bg-active-lease").await;
    app.commit(db::ControlOp::SetUpdatePolicy {
        component: "bot".into(),
        channel: "stable".into(),
        cadence: "daily".into(),
        unattended_allowed: true,
    })
    .await
    .unwrap();
    let now = seed_promoted_checks(&app, &bot.db).await;
    let held = "ef".repeat(16);
    app.commit(db::ControlOp::ClaimUpdateLease {
        component: "bot".into(),
        owner: held.clone(),
        now,
        ttl: 240,
    })
    .await
    .unwrap();
    let before = install_snapshot(&bot.db, "bot").await;
    poll_scheduled_installs(
        &app,
        &std::collections::HashSet::new(),
        ScheduledInstallPolicy::enabled(true, true),
    )
    .await;
    assert_install_unchanged(&bot.db, "bot", &before).await;
    app.commit(db::ControlOp::ReleaseUpdateLease {
        component: "bot".into(),
        owner: held,
    })
    .await
    .unwrap();
    drop(app);
    drop(bot);
    cleanup(&path);
}

fn writer_db(bot: &Arc<std::sync::Mutex<Option<Arc<jmodguard_bot::state::BotState>>>>) -> Db {
    bot.lock().unwrap().as_ref().expect("bot writer").db.clone()
}

#[tokio::test(flavor = "multi_thread")]
async fn background_check_skips_install_after_failed_renew() {
    let (bot, app, path, _enrollment) = linked_writer("bg-renew-fail").await;
    let bot_slot = Arc::new(std::sync::Mutex::new(Some(bot)));
    let db = writer_db(&bot_slot);
    app.commit(db::ControlOp::SetUpdatePolicy {
        component: "bot".into(),
        channel: "stable".into(),
        cadence: "daily".into(),
        unattended_allowed: true,
    })
    .await
    .unwrap();
    let seed = promoted_release("bot", "stable", '4');
    let initial = record_release_checks(
        &app,
        |component, channel| {
            let release = promoted_release(component, channel, '4');
            Box::pin(async move { Ok(release) })
        },
        RELEASE_LOOKUP_TIMEOUT,
        pending_shutdown(),
    )
    .await;
    assert!(initial.finished);
    let checked = db::component_update(&db, "bot").await.unwrap();
    assert_eq!(checked.candidate.as_ref(), Some(&seed));
    // Use the completed check's UTC timestamp for both compatibility observations.
    let now = checked.checked_at.expect("initial bot check was recorded");
    for component in ["bot", "api"] {
        app.commit(db::ControlOp::RecordBakedComponentRunning {
            component: component.into(),
            observation: running_observation(now),
            now,
        })
        .await
        .unwrap();
    }
    let gate = Arc::new(tokio::sync::Notify::new());
    let gate_release = Arc::clone(&gate);
    let (bot_entered_tx, mut bot_entered_rx) = tokio::sync::mpsc::channel(1);
    let app_task = Arc::clone(&app);
    let worker = tokio::spawn(async move {
        record_release_checks(
            &app_task,
            move |component, channel| {
                let (component, channel) = (component.to_owned(), channel.to_owned());
                let gate = Arc::clone(&gate);
                let bot_entered_tx = bot_entered_tx.clone();
                Box::pin(async move {
                    if component == "bot" {
                        let _ = bot_entered_tx.try_send(());
                        gate.notified().await;
                        Ok(promoted_release(&component, &channel, '5'))
                    } else {
                        Ok(promoted_release(&component, &channel, '6'))
                    }
                })
            },
            RELEASE_LOOKUP_TIMEOUT,
            pending_shutdown(),
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(5), bot_entered_rx.recv())
        .await
        .expect("bot check did not start in time");
    let owner: String = db
        .with_conn(|conn| {
            conn.query_row(
                "SELECT lease_owner FROM component_updates WHERE component='bot'",
                (),
                |row| row.get::<String>(0).map_err(anyhow::Error::from),
            )
        })
        .await
        .unwrap();
    app.commit(db::ControlOp::ReleaseUpdateLease {
        component: "bot".into(),
        owner,
    })
    .await
    .unwrap();
    gate_release.notify_one();
    let batch = tokio::time::timeout(Duration::from_secs(5), worker)
        .await
        .expect("release checks did not finish in time")
        .unwrap();
    assert!(batch.finished);
    assert!(batch.lease_held.contains("bot"));
    let candidate = db::component_update(&db, "bot")
        .await
        .unwrap()
        .candidate
        .expect("bot candidate available to the scheduler");
    let before = install_snapshot(&db, "bot").await;
    let apply = ScheduledInstallPolicy::enabled(true, true);
    poll_scheduled_installs(&app, &batch.lease_held, apply).await;
    assert_install_unchanged(&db, "bot", &before).await;
    // With only the skip set removed, the same writer must queue the eligible candidate.
    poll_scheduled_installs(&app, &std::collections::HashSet::new(), apply).await;
    let queued = install_snapshot(&db, "bot").await;
    assert_eq!(queued.state, "queued");
    assert_eq!(queued.desired, Some(candidate));
    drop(app);
    drop(bot_slot);
    cleanup(&path);
}

#[tokio::test(flavor = "multi_thread")]
async fn check_without_a_control_target_is_control_link_unavailable() {
    let path = temp_db("check-down");
    let _writer = Db::open(&path, 2).unwrap();
    let mut cfg = ApiProcessConfig::default();
    cfg.db.path = path.clone();
    cfg.db.pool_size = 2;
    cfg.bot.control_secret = ControlSecret::new("x".repeat(32));
    let db = Db::open_with(cfg.db_open_options()).unwrap();
    let app = Arc::new(ApiState::new(cfg, db).unwrap());
    let error = jmodguard_api::web::updates::check_one(&app, "bot")
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "control link unavailable");
    drop(app);
    cleanup(&path);
}

fn add_badword(enrollment: &db::GuildEnrollment, pattern: &str) -> db::ControlOp {
    let scope = db::ScopeWire {
        global: false,
        guild_id: enrollment.guild_id,
        enrollment_id: enrollment.id.clone(),
        joined_at_ns: enrollment.joined_at_ns,
    };
    db::ControlOp::AddBadword {
        request: scope.clone(),
        target: scope,
        pattern: pattern.into(),
        note: None,
    }
}

async fn linked_writer(
    label: &str,
) -> (
    Arc<jmodguard_bot::state::BotState>,
    Arc<ApiState>,
    PathBuf,
    db::GuildEnrollment,
) {
    let (bot, path, enrollment) = writer_bot(label).await;
    let bound = jmodguard_bot::control_server::spawn(Arc::clone(&bot))
        .unwrap()
        .expect("control listener");
    let app = linked_api(&path, bound);
    (bot, app, path, enrollment)
}

async fn writer_bot(
    label: &str,
) -> (
    Arc<jmodguard_bot::state::BotState>,
    PathBuf,
    db::GuildEnrollment,
) {
    let path = temp_db(label);
    let bot_db = Db::open(&path, 2).unwrap();
    let mut bot_cfg = BotProcessConfig::default();
    bot_cfg.db.path = path.clone();
    bot_cfg.bot.control_bind = "127.0.0.1:0".into();
    bot_cfg.bot.control_secret = ControlSecret::new("x".repeat(32));
    let _tenant = TenantRuntime::open(
        &bot_db,
        &bot_cfg.db,
        &bot_cfg.guild_stores,
        &bot_cfg.evidence,
    )
    .unwrap();
    let enrollment = db::enroll_test_dashboard_guild(&bot_db, 55_555, 1)
        .await
        .unwrap();
    let bot = jmodguard_bot::state::BotState::new(bot_cfg, bot_db).unwrap();
    bot.activation.mark_lock_held(true);
    assert!(
        db::claim_active_bot(
            &bot.db,
            bot.activation.instance(),
            jmodguard::control::now_ms(),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
        .await
        .unwrap()
    );
    bot.install_control_actor_lookup(|actor, _| {
        (actor == 7).then_some(db::CachedGuildActor {
            guild_owner_id: 0,
            permissions: 1 << 5,
        })
    });
    (bot, path, enrollment)
}

fn linked_api(path: &Path, control_target: std::net::SocketAddr) -> Arc<ApiState> {
    let mut cfg = ApiProcessConfig::default();
    cfg.db.path = path.to_path_buf();
    cfg.db.pool_size = 2;
    cfg.bot.control_secret = ControlSecret::new("x".repeat(32));
    cfg.bot.control_target = control_target.to_string();
    let db = Db::open_with(cfg.db_open_options()).unwrap();
    ApiState::new(cfg, db).unwrap()
}

/// A verified request frame the API sent to the writer.
struct SentFrame {
    lookup: bool,
    expires_ms: i64,
}

/// Forwards API control connections to the writer. Each request frame is
/// verified with the shared secret and reported before it is forwarded.
async fn observed_link(
    writer: std::net::SocketAddr,
) -> (
    std::net::SocketAddr,
    tokio::sync::mpsc::UnboundedReceiver<SentFrame>,
) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (sent, frames) = tokio::sync::mpsc::unbounded_channel();
    let nonces = Arc::new(parking_lot::Mutex::new(
        jmodguard::control::NonceWindow::new(),
    ));
    tokio::spawn(async move {
        while let Ok((mut api, _)) = listener.accept().await {
            let sent = sent.clone();
            let nonces = Arc::clone(&nonces);
            tokio::spawn(async move {
                let Ok(len) = api.read_u32().await else {
                    return;
                };
                let mut body = vec![0; len as usize];
                if api.read_exact(&mut body).await.is_err() {
                    return;
                }
                let (op, _, expires_ms, _) =
                    jmodguard::control::open_frame("x".repeat(32).as_bytes(), &body, &nonces)
                        .expect("the API sent a valid control frame");
                let _ = sent.send(SentFrame {
                    lookup: matches!(op, db::ControlOp::LookupResult),
                    expires_ms,
                });
                let mut writer = tokio::net::TcpStream::connect(writer).await.unwrap();
                writer.write_all(&len.to_be_bytes()).await.unwrap();
                writer.write_all(&body).await.unwrap();
                let _ = tokio::io::copy_bidirectional(&mut api, &mut writer).await;
            });
        }
    });
    (addr, frames)
}

async fn next_frame(frames: &mut tokio::sync::mpsc::UnboundedReceiver<SentFrame>) -> SentFrame {
    tokio::time::timeout(Duration::from_secs(20), frames.recv())
        .await
        .expect("the API did not send the expected frame")
        .expect("the observed link stopped")
}

/// A held write whose first reply timed out, so the API is polling for its result.
struct HeldWrite {
    bot: Arc<jmodguard_bot::state::BotState>,
    app: Arc<ApiState>,
    path: PathBuf,
    enrollment: db::GuildEnrollment,
    hold: jmodguard_bot::activation::RuleHold,
    writer_clock: Arc<std::sync::atomic::AtomicI64>,
    expires_ms: i64,
    pending: tokio::task::JoinHandle<anyhow::Result<(bool, serde_json::Value)>>,
}

/// The writer's expiry checks read `writer_clock`; the API stamps each
/// request's expiry from its own wall clock.
async fn held_write(label: &str, pattern: &str) -> HeldWrite {
    let (bot, path, enrollment) = writer_bot(label).await;
    let writer_clock = Arc::new(std::sync::atomic::AtomicI64::new(0));
    let (waiting, held) = tokio::sync::oneshot::channel();
    let bound = jmodguard_bot::control_server::spawn_with_test_hooks(
        Arc::clone(&bot),
        jmodguard_bot::control_server::ListenerTestHooks {
            waiting_for_moderation: Some(waiting),
            wall_time_ms: Some(Arc::clone(&writer_clock)),
            ..Default::default()
        },
    )
    .unwrap()
    .expect("control listener");
    let (link, mut frames) = observed_link(bound).await;
    let app = linked_api(&path, link);
    let hold = bot.activation.hold_rule();
    let app_task = Arc::clone(&app);
    let op = add_badword(&enrollment, pattern);
    let pending = tokio::spawn(async move { app_task.commit_json_actor(7, op).await });
    let write = next_frame(&mut frames).await;
    assert!(!write.lookup, "the first frame is the write");
    tokio::time::timeout(Duration::from_secs(10), held)
        .await
        .expect("the write did not wait behind the moderation hold")
        .expect("the writer dropped its hold signal");
    // The API reads the write reply for at most its socket timeout, then polls.
    let lookup = next_frame(&mut frames).await;
    assert!(
        lookup.lookup,
        "the API polls after the write reply times out"
    );
    assert_eq!(lookup.expires_ms, write.expires_ms);
    HeldWrite {
        bot,
        app,
        path,
        enrollment,
        hold,
        writer_clock,
        expires_ms: write.expires_ms,
        pending,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn held_moderation_saves_one_badword_when_released_before_expiry() {
    let HeldWrite {
        bot,
        app,
        path,
        enrollment,
        hold,
        writer_clock,
        expires_ms,
        pending,
    } = held_write("hold-save", "once").await;
    // Release at the expiry instant itself: the request is still live.
    writer_clock.store(expires_ms, Ordering::SeqCst);
    drop(hold);
    let saved = pending.await.unwrap().unwrap();
    assert!(!saved.0);
    assert_eq!(
        db::list_enrolled_badwords(&bot.db, db::ConfigurationScope::Guild(enrollment.clone()))
            .await
            .unwrap()
            .len(),
        1
    );
    drop(app);
    drop(bot);
    cleanup(&path);
}

#[tokio::test(flavor = "multi_thread")]
async fn held_moderation_past_expiry_returns_request_expired_and_a_fresh_submit_applies_once() {
    let HeldWrite {
        bot,
        app,
        path,
        enrollment,
        hold,
        writer_clock,
        expires_ms,
        pending,
    } = held_write("hold-expire", "late").await;
    writer_clock.store(expires_ms + 1, Ordering::SeqCst);
    drop(hold);
    let error = pending.await.unwrap().unwrap_err();
    assert_eq!(error.to_string(), "request expired");
    assert!(
        db::list_enrolled_badwords(&bot.db, db::ConfigurationScope::Guild(enrollment.clone()))
            .await
            .unwrap()
            .is_empty()
    );
    // A fresh attempt is stamped later by the API, so it is live at this instant.
    writer_clock.store(expires_ms, Ordering::SeqCst);
    let saved = app
        .commit_json_actor(7, add_badword(&enrollment, "late"))
        .await
        .unwrap();
    assert!(!saved.0);
    assert_eq!(
        db::list_enrolled_badwords(&bot.db, db::ConfigurationScope::Guild(enrollment.clone()))
            .await
            .unwrap()
            .len(),
        1
    );
    drop(app);
    drop(bot);
    cleanup(&path);
}

#[derive(Clone, Default)]
struct LogLevels(Arc<std::sync::Mutex<Vec<tracing::Level>>>);

impl tracing::Subscriber for LogLevels {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        if event.metadata().target() == "jmodguard_api::web::updates" {
            self.0.lock().unwrap().push(*event.metadata().level());
        }
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

// Real read-only API, SQLite and refused/authentication-failing loopback links.
#[tokio::test]
async fn startup_release_check_waiting_is_info_but_failed_checks_warn() {
    let (bot, app, path, _enrollment) = linked_writer("check-log-level").await;
    let (addr, _reservation) = jmodguard::control::test_support::reserve_refused_endpoint().await;
    let target = addr.to_string();
    for waiting in [true, false] {
        let mut cfg = (*app.cfg).clone();
        if waiting {
            cfg.bot.control_target = target.clone();
        } else {
            cfg.bot.control_secret = ControlSecret::new("y".repeat(32));
        }
        let db = Db::open_with(cfg.db_open_options()).unwrap();
        let api = ApiState::new(cfg, db).unwrap();
        let capture = LogLevels::default();
        let guard = tracing::subscriber::set_default(capture.clone());
        let batch = record_release_checks(
            &api,
            |_, _| panic!("a failed lease claim must not discover releases"),
            RELEASE_LOOKUP_TIMEOUT,
            pending_shutdown(),
        )
        .await;
        drop(guard);
        assert!(batch.finished);
        let expected = if waiting {
            tracing::Level::INFO
        } else {
            tracing::Level::WARN
        };
        assert_eq!(*capture.0.lock().unwrap(), vec![expected; 3]);
        for component in ["bot", "api", "webui"] {
            assert!(
                db::component_update(&bot.db, component)
                    .await
                    .unwrap()
                    .checked_at
                    .is_none()
            );
        }
    }
    drop(app);
    drop(bot);
    cleanup(&path);
}
