//! Database startup shared by the API executable and the offline process probe.
//!
//! The probe does not bind HTTP or call Discord. It opens with the API's
//! non-migrating options and commits a settings row the bot process can read.

use crate::config::ApiProcessConfig;
use crate::db::{self, Db};
use crate::web::state::ApiState;
use anyhow::{Context as _, Result};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn write_probe_marker(dir: &Path, name: &str, contents: &str) -> Result<()> {
    let path = dir.join(name);
    let tmp = dir.join(format!("{name}.part"));
    std::fs::write(&tmp, contents).with_context(|| format!("write probe marker {name}"))?;
    std::fs::rename(&tmp, &path).with_context(|| format!("publish probe marker {name}"))?;
    Ok(())
}

pub async fn open_database(cfg: &ApiProcessConfig) -> Result<Db> {
    open_database_with_sleep(cfg, tokio::time::sleep).await
}

async fn open_database_with_sleep<F, Fut>(cfg: &ApiProcessConfig, mut sleep: F) -> Result<Db>
where
    F: FnMut(Duration) -> Fut,
    Fut: Future<Output = ()>,
{
    let opts = cfg.db_open_options();
    let remote = !opts.url.trim().is_empty();
    let budget = db::startup_open_retry(&opts);
    let mut attempt = 0_u32;
    loop {
        attempt += 1;
        let opts = opts.clone();
        let probe = db::current_startup_probe();
        let opened = tokio::task::spawn_blocking(move || {
            let _probe = db::enter_startup_probe(probe);
            // Check before opening: the bot may create the file at any time.
            // A post-error check could mistake creation for a fatal open error.
            if !remote && opts.token.trim().is_empty() && local_database_is_missing(&opts.path) {
                return Err(db::SchemaNotReady(
                    "local database file is not yet created by the bot".into(),
                )
                .into());
            }
            Db::open_with(opts)
        })
        .await
        .context("database open worker stopped before returning")?;
        match opened {
            Ok(db) => return Ok(db),
            Err(error) if db::is_startup_retryable(&error, remote) => {
                tracing::warn!(
                    attempt,
                    kind = ?db::startup_retry_kind(&error, remote),
                    "API database is not ready; retrying without migrating"
                );
                sleep(db::startup_backoff(
                    attempt,
                    budget.initial_backoff,
                    budget.max_backoff,
                ))
                .await;
            }
            Err(error) => return Err(error),
        }
    }
}

// SQLite's open error also covers permissions and invalid paths. Retry only
// confirmed absence of the final entry, not a dangling symlink or missing parent.
fn local_database_is_missing(path: &Path) -> bool {
    // Inspect the raw final component: Path::parent normalizes a trailing `/.`,
    // but the filesystem still treats it as a directory, never a database file.
    if path
        .as_os_str()
        .as_encoded_bytes()
        .rsplit(|byte| std::path::is_separator(char::from(*byte)))
        .next()
        .is_some_and(|component| component.is_empty() || component == b".")
    {
        return false;
    }
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    matches!(std::fs::symlink_metadata(path), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
        && parent.is_dir()
}

/// Prime API state. An older schema or a retryable read waits with a capped
/// delay. The API does not migrate. An incompatible schema still returns.
pub async fn build_state(cfg: ApiProcessConfig, db: Db) -> Result<Arc<ApiState>> {
    build_state_with_sleep(cfg, db, tokio::time::sleep).await
}

async fn build_state_with_sleep<F, Fut>(
    cfg: ApiProcessConfig,
    db: Db,
    mut sleep: F,
) -> Result<Arc<ApiState>>
where
    F: FnMut(Duration) -> Fut,
    Fut: Future<Output = ()>,
{
    let budget = db::startup_open_retry(&cfg.db_open_options());
    let remote = !cfg.db.url.trim().is_empty();
    let started = Instant::now();
    let mut attempt = 0_u32;
    loop {
        attempt += 1;
        let cfg = cfg.clone();
        let db = db.clone();
        let probe = db::current_startup_probe();
        let built = tokio::task::spawn_blocking(move || {
            let _probe = db::enter_startup_probe(probe);
            ApiState::new(cfg, db)
        })
        .await
        .context("app state worker stopped before returning");
        match built {
            Ok(Ok(state)) => {
                let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                tracing::info!(
                    attempt,
                    retried = attempt > 1,
                    elapsed_ms,
                    "starting-state read finished"
                );
                return Ok(state);
            }
            Ok(Err(error)) if db::is_startup_retryable(&error, remote) => {
                tracing::warn!(
                    attempt,
                    kind = ?db::startup_retry_kind(&error, remote),
                    "API starting-state read is not ready; retrying"
                );
            }
            Ok(Err(error)) => return Err(error),
            Err(error) => return Err(error),
        }
        sleep(db::startup_backoff(
            attempt,
            budget.initial_backoff,
            budget.max_backoff,
        ))
        .await;
    }
}

/// Open the shared database without migrating, then commit one prefix change.
pub async fn write_shared_config(cfg: ApiProcessConfig) -> Result<()> {
    let guild_id: i64 = std::env::var("JMODGUARD_PROBE_GUILD")
        .context("JMODGUARD_PROBE_GUILD")?
        .parse()
        .context("JMODGUARD_PROBE_GUILD")?;
    let prefix = std::env::var("JMODGUARD_PROBE_PREFIX").context("JMODGUARD_PROBE_PREFIX")?;
    let dir = PathBuf::from(std::env::var("JMODGUARD_PROBE_DIR").context("JMODGUARD_PROBE_DIR")?);
    let migrate = cfg.db_open_options().migrate;
    write_probe_marker(&dir, "api-migrate", if migrate { "true" } else { "false" })?;
    let port = std::fs::read_to_string(dir.join("writer-port")).context("writer-port")?;
    let scope_id = std::fs::read_to_string(dir.join("writer-scope")).context("writer-scope")?;
    let mut cfg = cfg;
    cfg.bot.control_target = format!("127.0.0.1:{}", port.trim());
    let db = open_database(&cfg).await?;
    let app = ApiState::new(cfg, db)?;
    let reply = app
        .commit_actor(
            1,
            db::ControlOp::PatchSettings {
                scope: db::ScopeWire {
                    global: false,
                    guild_id,
                    enrollment_id: scope_id.trim().to_owned(),
                    joined_at_ns: 1,
                },
                prefix: db::FieldPatch::Set(prefix),
                bot_name: db::FieldPatch::Absent,
                reconcile: false,
            },
        )
        .await?;
    // The marker is the bot's write result. A following read on this process
    // can miss that commit on a replica.
    let seen = prefix_shown_after_write(&reply)?;
    write_probe_marker(&dir, "api-wrote", &seen)?;
    Ok(())
}

/// Value to show after a settings write. This is the bot's response, not a
/// later read of this process's database connection.
pub fn prefix_shown_after_write(reply: &db::ControlReply) -> Result<String> {
    match reply {
        db::ControlReply::Saved { body } | db::ControlReply::Unchanged { body } => body
            .get("prefix")
            .and_then(|value| value.as_str())
            .map(str::to_owned)
            .context("write failed"),
        db::ControlReply::Failed { message, .. } => anyhow::bail!(message.clone()),
        db::ControlReply::Waiting | db::ControlReply::StillWaiting => anyhow::bail!("waiting"),
        db::ControlReply::Busy => anyhow::bail!("busy"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ApiProcessConfig;
    use jmodguard::config::BotProcessConfig;
    use jmodguard::db::{self, Db};
    use jmodguard::tenant::TenantRuntime;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    fn temp_db(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "api_startup_{label}_{}_{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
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

    fn prepare_bot(path: &Path) -> Db {
        let db = Db::open(path, 2).unwrap();
        let mut cfg = BotProcessConfig::default();
        cfg.db.path = path.to_path_buf();
        let _tenant = TenantRuntime::open(&db, &cfg.db, &cfg.guild_stores, &cfg.evidence).unwrap();
        db
    }

    fn api_config(path: &Path) -> ApiProcessConfig {
        let mut cfg = ApiProcessConfig::default();
        cfg.db.path = path.to_path_buf();
        cfg.db.pool_size = 2;
        cfg
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn api_startup_opens_no_write_transaction() {
        let _ready_guard = crate::process_ready_test_lock::ProcessReadyTestGuard::acquire().await;
        let path = temp_db("no_write");
        let prepared = prepare_bot(&path);
        let before_defaults = prepared.read_terminal_defaults().unwrap();
        let before_version = db::get_config_version(&prepared).await.unwrap();
        let before_prefix = db::get_settings(&prepared, 0).await.unwrap().prefix;
        drop(prepared);

        let probe = Arc::new(db::StartupProbe::default());
        let _guard = db::enter_startup_probe(Some(Arc::clone(&probe)));
        let cfg = api_config(&path);
        let db = open_database(&cfg).await.unwrap();
        let app = build_state(cfg, db).await.unwrap();
        crate::web::updates::poll_releases(&app, async |_component, _channel| {
            Ok::<_, anyhow::Error>("digest".to_owned())
        })
        .await;
        let candidates_before = [
            db::component_update(&app.db, "bot")
                .await
                .unwrap()
                .candidate,
            db::component_update(&app.db, "api")
                .await
                .unwrap()
                .candidate,
            db::component_update(&app.db, "webui")
                .await
                .unwrap()
                .candidate,
        ];
        crate::web::updates::record_release_checks(
            &app,
            |_component, _channel| {
                Box::pin(async move {
                    Ok(db::ComponentRelease {
                        upgrade: None,
                        component: "bot".into(),
                        channel: "latest".into(),
                        release_id: "x".into(),
                        source_sha: "a".repeat(40),
                        published_at: "2026-10-01T00:00:00Z".into(),
                        image: "ghcr.io/jatmn/jmodguard-bot".into(),
                        digest: format!("sha256:{}", "b".repeat(64)),
                        min_schema: db::CORE_SCHEMA_VERSION,
                        max_schema: db::CORE_SCHEMA_VERSION,
                        result_schema: db::CORE_SCHEMA_VERSION,
                        min_api: 1,
                        max_api: 1,
                        launcher_protocol: 1,
                        launcher: None,
                        base_abi: "debian-bookworm-amd64".into(),
                    })
                })
            },
            std::time::Duration::from_millis(50),
            Box::pin(std::future::pending()),
        )
        .await;
        assert_eq!(
            probe.immediate(),
            0,
            "API startup and the release check must not open a write transaction"
        );
        let candidates_after = [
            db::component_update(&app.db, "bot")
                .await
                .unwrap()
                .candidate,
            db::component_update(&app.db, "api")
                .await
                .unwrap()
                .candidate,
            db::component_update(&app.db, "webui")
                .await
                .unwrap()
                .candidate,
        ];
        assert_eq!(candidates_before, candidates_after);
        assert_eq!(app.db.read_terminal_defaults().unwrap(), before_defaults);
        assert_eq!(
            db::get_config_version(&app.db).await.unwrap(),
            before_version
        );
        assert_eq!(
            db::get_settings(&app.db, 0).await.unwrap().prefix,
            before_prefix
        );

        let queries = probe.queries();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let probe_check = async {
            for _ in 0..4 {
                let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                stream
                    .write_all(b"GET /ready HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
                    .await
                    .unwrap();
                let mut buf = vec![0u8; 512];
                let n = stream.read(&mut buf).await.unwrap();
                let text = String::from_utf8_lossy(&buf[..n]);
                assert!(
                    text.starts_with("HTTP/1.1 503"),
                    "readiness stays down until startup sets the flag: {text}"
                );
            }
            jmodguard::set_process_ready(true);
            let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            stream
                .write_all(b"GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
                .await
                .unwrap();
            let mut buf = vec![0u8; 256];
            let n = stream.read(&mut buf).await.unwrap();
            let text = String::from_utf8_lossy(&buf[..n]);
            assert!(text.starts_with("HTTP/1.1 200"), "liveness: {text}");
            assert!(text.contains("\r\n\r\nok"), "liveness: {text}");
        };
        jmodguard::health::serve_while(&listener, probe_check).await;
        assert_eq!(
            probe.queries(),
            queries,
            "repeated readiness checks must not query the database"
        );
        drop(app);
        cleanup(&path);
    }

    #[tokio::test(start_paused = true)]
    async fn starting_state_read_retries_then_succeeds_without_writing_defaults() {
        let path = temp_db("retry");
        let prepared = prepare_bot(&path);
        let before_defaults = prepared.read_terminal_defaults().unwrap();
        let before_version = db::get_config_version(&prepared).await.unwrap();
        let before_prefix = db::get_settings(&prepared, 0).await.unwrap().prefix;
        drop(prepared);

        db::test_fail_starting_state_read(&path, 1);
        let cfg = api_config(&path);
        let started = tokio::time::Instant::now();
        let db = open_database(&cfg).await.unwrap();
        let app = build_state(cfg, db)
            .await
            .expect("a failed-then-successful starting-state read must come up");
        assert!(
            started.elapsed() >= Duration::from_millis(900),
            "the retry must use the startup backoff"
        );
        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(app.db.read_terminal_defaults().unwrap(), before_defaults);
        assert_eq!(
            db::get_config_version(&app.db).await.unwrap(),
            before_version
        );
        assert_eq!(
            db::get_settings(&app.db, 0).await.unwrap().prefix,
            before_prefix
        );
        drop(app);
        cleanup(&path);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn older_schema_stays_live_then_becomes_ready_without_exiting() {
        let _ready_guard = crate::process_ready_test_lock::ProcessReadyTestGuard::acquire().await;
        let path = temp_db("older");
        let prepared = prepare_bot(&path);
        drop(prepared);
        db::set_user_version_unfenced(&path, db::CORE_SCHEMA_VERSION - 1).unwrap();
        let cfg = api_config(&path);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let probe = Arc::new(db::StartupProbe::default());
        let _guard = db::enter_startup_probe(Some(Arc::clone(&probe)));
        let tripped = Arc::new(AtomicBool::new(false));
        db::arm_writer_open_tripwire(Arc::clone(&tripped));
        let readiness_published = Arc::new(AtomicBool::new(false));
        let (release_listener, hold_listener) = tokio::sync::oneshot::channel();
        let cfg_wait = cfg.clone();
        let readiness_published_task = Arc::clone(&readiness_published);
        let opened = tokio::spawn(async move {
            crate::health::serve_while(&listener, async move {
                let db = open_database(&cfg_wait).await?;
                readiness_published_task.store(true, Ordering::SeqCst);
                jmodguard::set_process_ready(true);
                hold_listener.await.map_err(|_| {
                    anyhow::anyhow!("startup listener released before probes finished")
                })?;
                Ok::<_, anyhow::Error>(db)
            })
            .await
        });
        assert_eq!(
            wait_status(addr, "GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n", 200).await,
            200
        );
        assert_eq!(
            probe_status_strict(addr, "GET /ready HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n", 503).await,
            503
        );
        assert_eq!(
            probe_status_strict(
                addr,
                "GET /api/guilds HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
                503
            )
            .await,
            503
        );
        assert!(
            !opened.is_finished(),
            "startup must not exit on an older schema"
        );
        let path_upgrade = path.clone();
        std::thread::spawn(move || {
            db::set_user_version_unfenced(&path_upgrade, db::CORE_SCHEMA_VERSION).unwrap();
        })
        .join()
        .unwrap();
        assert!(
            wait_until_flag(&readiness_published).await,
            "startup callback must publish readiness after the schema upgrade"
        );
        assert_eq!(
            wait_status(addr, "GET /ready HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n", 200).await,
            200,
            "the API becomes ready after the schema is upgraded"
        );
        release_listener
            .send(())
            .expect("release startup listener after readiness probe");
        let db = opened.await.unwrap().unwrap();
        assert!(db.is_read_only());
        assert_eq!(probe.immediate(), 0);
        assert!(!tripped.load(Ordering::SeqCst));
        drop(db);
        cleanup(&path);
    }

    fn forbid_retry(message: &'static str) -> impl FnMut(Duration) -> std::future::Ready<()> {
        move |delay| panic!("{message} (attempted backoff {delay:?})")
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn newer_schema_exits_instead_of_waiting() {
        let path = temp_db("newer");
        let prepared = prepare_bot(&path);
        drop(prepared);
        db::set_user_version_unfenced(&path, db::CORE_SCHEMA_VERSION + 1).unwrap();
        let cfg = api_config(&path);
        let opened =
            open_database_with_sleep(&cfg, forbid_retry("a newer schema must not wait")).await;
        let Err(error) = opened else {
            panic!("a newer schema must exit");
        };
        assert!(!db::is_startup_retryable(&error, false), "{error:#}");
        cleanup(&path);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn invalid_local_database_paths_and_contents_do_not_retry() {
        let root = temp_db("invalid_paths");
        std::fs::create_dir(&root).unwrap();
        let corrupt = root.join("corrupt.db");
        std::fs::write(&corrupt, b"not a SQLite database").unwrap();
        let foreign = root.join("foreign.db");
        let foreign_db = libsql::Builder::new_local(&foreign).build().await.unwrap();
        foreign_db
            .connect()
            .unwrap()
            .execute("CREATE TABLE foreign_data (value TEXT)", ())
            .await
            .unwrap();
        drop(foreign_db);
        for path in [
            root.join("absent_parent/app.db"),
            corrupt.join("app.db"),
            root.clone(),
            root.join("absent.db/"),
            root.join("absent.db/."),
            corrupt,
            foreign,
        ] {
            let cfg = api_config(&path);
            let result = open_database_with_sleep(
                &cfg,
                forbid_retry("invalid local databases must fail, not retry"),
            )
            .await;
            assert!(result.is_err(), "unexpectedly opened {}", path.display());
        }
        let mut cfg = api_config(&root.join("absent.db"));
        cfg.db.token = "token-without-url".into();
        let result = open_database_with_sleep(
            &cfg,
            forbid_retry("invalid database configuration must fail, not retry"),
        )
        .await;
        assert!(result.err().unwrap().to_string().contains("db.url"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn inaccessible_parent_and_dangling_database_symlink_do_not_retry() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        struct RestorePermissions<'a>(&'a Path);
        impl Drop for RestorePermissions<'_> {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(self.0, std::fs::Permissions::from_mode(0o700));
            }
        }
        let root = temp_db("denied_paths");
        std::fs::create_dir(&root).unwrap();
        let link = root.join("dangling.db");
        symlink(root.join("absent.db"), &link).unwrap();
        let cfg = api_config(&link);
        let result =
            open_database_with_sleep(&cfg, forbid_retry("dangling link must fail, not retry"))
                .await;
        assert!(result.is_err());
        let denied = root.join("denied");
        std::fs::create_dir(&denied).unwrap();
        std::fs::set_permissions(&denied, std::fs::Permissions::from_mode(0o0)).unwrap();
        {
            let _restore = RestorePermissions(&denied);
            let path = denied.join("app.db");
            // Root may bypass mode bits; only claim a permission failure when real.
            if std::fs::metadata(&path).unwrap_err().kind() == std::io::ErrorKind::PermissionDenied
            {
                let cfg = api_config(&path);
                let result = open_database_with_sleep(
                    &cfg,
                    forbid_retry("permission error must fail, not retry"),
                )
                .await;
                assert!(result.is_err());
            }
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    fn guild_path(core: &Path) -> PathBuf {
        let mut store = core.as_os_str().to_owned();
        store.push(".guild.db");
        PathBuf::from(store)
    }

    fn guild_options(path: PathBuf, read_only: bool) -> db::guild_data::GuildStoreOptions {
        db::guild_data::GuildStoreOptions {
            path,
            url: String::new(),
            token: String::new(),
            pool_size: 2,
            read_only,
        }
    }

    fn shared_registration() -> db::guild_stores::StoreRegistration {
        db::guild_stores::StoreRegistration::for_test(
            db::guild_stores::StoreId::new(),
            db::guild_stores::StorePolicy::Shared,
        )
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn older_guild_store_stays_live_then_becomes_ready_after_bot_migration() {
        let _ready_guard = crate::process_ready_test_lock::ProcessReadyTestGuard::acquire().await;
        let path = temp_db("guild_baseline");
        let core = Db::open(&path, 2).unwrap();
        assert_eq!(
            db::core_schema_version(&core).await.unwrap(),
            db::CORE_SCHEMA_VERSION
        );
        drop(core);
        let guild = guild_path(&path);
        let registration = shared_registration();
        db::guild_data::GuildDataStore::create_historical_store(
            guild_options(guild.clone(), false),
            registration.clone(),
            db::guild_data::SCHEMA_VERSION - 1,
        )
        .unwrap();
        let cfg = api_config(&path);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let probe = Arc::new(db::StartupProbe::default());
        let _guard = db::enter_startup_probe(Some(Arc::clone(&probe)));
        let readiness_published = Arc::new(AtomicBool::new(false));
        let readiness_published_task = Arc::clone(&readiness_published);
        let cfg_wait = cfg.clone();
        let serving = tokio::spawn(async move {
            let router = crate::health::serve_while(&listener, async move {
                let db = open_database(&cfg_wait).await?;
                let state = build_state(cfg_wait, db).await?;
                readiness_published_task.store(true, Ordering::SeqCst);
                jmodguard::set_process_ready(true);
                Ok::<_, anyhow::Error>(crate::web::router(state))
            })
            .await?;
            axum::serve(listener, router)
                .await
                .map_err(|error| anyhow::anyhow!(error))
        });
        assert_eq!(
            wait_status(addr, "GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n", 200).await,
            200
        );
        assert_eq!(
            probe_status_strict(addr, "GET /ready HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n", 503).await,
            503
        );
        assert_eq!(
            probe_status_strict(addr, "GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n", 200).await,
            200
        );
        assert_eq!(
            probe_status_strict(addr, "GET /ready HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n", 503).await,
            503
        );
        assert!(
            !serving.is_finished(),
            "startup must wait while the guild store is on the previous schema"
        );
        std::thread::spawn(move || {
            db::guild_data::GuildDataStore::initialize(guild_options(guild, false), registration)
                .unwrap();
        })
        .join()
        .unwrap();
        assert!(
            wait_until_flag(&readiness_published).await,
            "startup callback must publish readiness after the guild store migration"
        );
        assert_eq!(
            wait_status(addr, "GET /ready HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n", 200).await,
            200,
            "the API becomes ready after the bot migrates the guild store"
        );
        let app_route = wait_status_not(
            addr,
            "GET /api/guilds HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
            &[0, 503],
        )
        .await;
        assert_ne!(
            app_route, 503,
            "an application route must leave the startup page"
        );
        assert_ne!(app_route, 0);
        assert_eq!(
            wait_status(addr, "GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n", 200).await,
            200
        );
        assert!(
            !serving.is_finished(),
            "the API keeps serving after it is ready"
        );
        assert_eq!(probe.immediate(), 0);
        serving.abort();
        cleanup(&path);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn newer_guild_store_exits_instead_of_waiting() {
        let path = temp_db("guild16");
        let core = Db::open(&path, 2).unwrap();
        drop(core);
        let guild = guild_path(&path);
        let registration = shared_registration();
        let store = db::guild_data::GuildDataStore::initialize(
            guild_options(guild.clone(), false),
            registration,
        )
        .unwrap();
        drop(store);
        db::set_user_version_unfenced(&guild, db::guild_data::SCHEMA_VERSION + 1).unwrap();
        let cfg = api_config(&path);
        let db = open_database(&cfg).await.unwrap();
        let built =
            build_state_with_sleep(cfg, db, forbid_retry("a newer guild schema must not wait"))
                .await;
        let Err(error) = built else {
            panic!("a newer guild schema must exit");
        };
        assert!(!db::is_startup_retryable(&error, false), "{error:#}");
        cleanup(&path);
    }

    async fn wait_status(addr: std::net::SocketAddr, request: &str, want: u16) -> u16 {
        wait_status_observed(addr, request, want, |_| {}).await
    }

    /// `wait_status` that reports each unwanted status before it polls again.
    async fn wait_status_observed(
        addr: std::net::SocketAddr,
        request: &str,
        want: u16,
        mut missed: impl FnMut(u16),
    ) -> u16 {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        let mut seen = 0;
        while tokio::time::Instant::now() < deadline {
            seen = http_status(addr, request, Some(deadline)).await;
            if seen == want {
                return seen;
            }
            missed(seen);
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        seen
    }

    async fn wait_until_flag(flag: &AtomicBool) -> bool {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        while tokio::time::Instant::now() < deadline {
            if flag.load(Ordering::SeqCst) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        false
    }

    async fn wait_status_not(addr: std::net::SocketAddr, request: &str, avoid: &[u16]) -> u16 {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        let mut seen = 0;
        while tokio::time::Instant::now() < deadline {
            seen = http_status(addr, request, Some(deadline)).await;
            if seen != 0 && !avoid.contains(&seen) {
                return seen;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        seen
    }

    /// Retries only transient probe failures (`0`). Any other status is returned
    /// immediately so a brief wrong readiness code cannot be masked by polling.
    async fn probe_status_strict(addr: std::net::SocketAddr, request: &str, want: u16) -> u16 {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        let mut seen = 0;
        while tokio::time::Instant::now() < deadline {
            seen = http_status(addr, request, Some(deadline)).await;
            match seen {
                0 => tokio::time::sleep(Duration::from_millis(50)).await,
                status if status == want => return status,
                status => return status,
            }
        }
        seen
    }

    fn probe_request_with_close(request: &str) -> String {
        if request.contains("Connection:") {
            return request.to_owned();
        }
        request.replace("\r\n\r\n", "\r\nConnection: close\r\n\r\n")
    }

    fn try_parse_http_status_line(response: &[u8]) -> Option<u16> {
        let end = response.windows(2).position(|window| window == b"\r\n")?;
        let text = String::from_utf8_lossy(&response[..end]);
        text.split_whitespace().nth(1).unwrap_or("0").parse().ok()
    }

    fn parse_http_status(response: &[u8]) -> u16 {
        try_parse_http_status_line(response).unwrap_or(0)
    }

    #[cfg(unix)]
    fn abort_tcp_with_reset(stream: tokio::net::TcpStream) {
        use std::os::unix::io::AsRawFd;
        let std_stream = stream.into_std().unwrap();
        let linger = libc::linger {
            l_onoff: 1,
            l_linger: 0,
        };
        let result = unsafe {
            libc::setsockopt(
                std_stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_LINGER,
                &linger as *const libc::linger as *const libc::c_void,
                std::mem::size_of::<libc::linger>() as libc::socklen_t,
            )
        };
        assert_eq!(result, 0, "setsockopt(SO_LINGER) failed");
        drop(std_stream);
    }

    fn probe_io_error_is_transient(error: &std::io::Error) -> bool {
        matches!(
            error.kind(),
            std::io::ErrorKind::ConnectionReset
                | std::io::ErrorKind::BrokenPipe
                | std::io::ErrorKind::ConnectionAborted
                | std::io::ErrorKind::ConnectionRefused
                | std::io::ErrorKind::TimedOut
        )
    }

    async fn read_probe_http_status<S: tokio::io::AsyncRead + Unpin>(
        stream: &mut S,
        deadline: Option<tokio::time::Instant>,
    ) -> Result<u16, std::io::Error> {
        read_probe_http_status_buffered(stream, deadline, Vec::new()).await
    }

    async fn read_probe_http_status_buffered<S: tokio::io::AsyncRead + Unpin>(
        stream: &mut S,
        deadline: Option<tokio::time::Instant>,
        mut buf: Vec<u8>,
    ) -> Result<u16, std::io::Error> {
        use tokio::io::AsyncReadExt;
        let mut chunk = [0u8; 256];
        loop {
            if let Some(status) = try_parse_http_status_line(&buf) {
                return Ok(status);
            }
            let read_deadline =
                deadline.unwrap_or_else(|| tokio::time::Instant::now() + Duration::from_secs(2));
            if tokio::time::Instant::now() >= read_deadline {
                return Err(std::io::Error::from(std::io::ErrorKind::TimedOut));
            }
            let n = tokio::time::timeout_at(read_deadline, stream.read(&mut chunk))
                .await
                .map_err(|_| std::io::Error::from(std::io::ErrorKind::TimedOut))??;
            if n == 0 {
                return Ok(try_parse_http_status_line(&buf).unwrap_or(0));
            }
            buf.extend_from_slice(&chunk[..n]);
            if buf.len() > 8192 {
                return Ok(0);
            }
        }
    }

    async fn drain_probe_request(stream: &mut tokio::net::TcpStream) -> std::io::Result<()> {
        use tokio::io::AsyncReadExt;
        let mut buf = [0u8; 256];
        let mut seen = Vec::new();
        while !seen.windows(4).any(|window| window == b"\r\n\r\n") {
            let n = stream.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            seen.extend_from_slice(&buf[..n]);
        }
        Ok(())
    }

    async fn http_probe_once(
        addr: std::net::SocketAddr,
        request: &str,
        deadline: Option<tokio::time::Instant>,
    ) -> Result<u16, std::io::Error> {
        use tokio::io::AsyncWriteExt;
        let work = async {
            let mut stream = tokio::net::TcpStream::connect(addr).await?;
            stream.write_all(request.as_bytes()).await?;
            read_probe_http_status(&mut stream, deadline).await
        };
        match deadline {
            Some(end) => tokio::time::timeout_at(end, work)
                .await
                .map_err(|_| std::io::Error::from(std::io::ErrorKind::TimedOut))?,
            None => work.await,
        }
    }

    async fn http_status(
        addr: std::net::SocketAddr,
        request: &str,
        deadline: Option<tokio::time::Instant>,
    ) -> u16 {
        let request = probe_request_with_close(request);
        // Under parallel test load the health accept loop can reset a just-opened
        // connection (BrokenPipe/ConnectionReset) or refuse while saturated.
        for attempt in 1..=3 {
            if matches!(deadline, Some(end) if tokio::time::Instant::now() >= end) {
                return 0;
            }
            let result = http_probe_once(addr, &request, deadline).await;
            match result {
                Ok(status) => {
                    if status != 0 {
                        return status;
                    }
                    if attempt < 3 {
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                }
                Err(error) if attempt < 3 && probe_io_error_is_transient(&error) => {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
                Err(_) => return 0,
            }
        }
        0
    }

    #[test]
    fn parse_http_status_reads_status_line() {
        assert_eq!(
            parse_http_status(b"HTTP/1.1 503 Service Unavailable\r\n\r\n"),
            503
        );
        assert_eq!(parse_http_status(b"HTTP/1.1 200 OK\r\n\r\nok"), 200);
        assert_eq!(parse_http_status(b""), 0);
        assert_eq!(try_parse_http_status_line(b"HTTP/1.1 2"), None);
        assert_eq!(
            try_parse_http_status_line(b"HTTP/1.1 200 OK\r\n"),
            Some(200)
        );
    }

    #[test]
    fn probe_io_error_is_transient_matches_reset_and_refused() {
        assert!(probe_io_error_is_transient(&std::io::Error::from(
            std::io::ErrorKind::BrokenPipe
        )));
        assert!(probe_io_error_is_transient(&std::io::Error::from(
            std::io::ErrorKind::ConnectionRefused
        )));
        assert!(probe_io_error_is_transient(&std::io::Error::from(
            std::io::ErrorKind::ConnectionReset
        )));
        assert!(!probe_io_error_is_transient(&std::io::Error::from(
            std::io::ErrorKind::InvalidData
        )));
    }

    #[tokio::test(flavor = "current_thread")]
    #[cfg_attr(not(unix), ignore = "needs SO_LINGER reset semantics")]
    async fn http_status_retries_after_connection_reset() {
        use tokio::io::AsyncWriteExt;
        use tokio::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            abort_tcp_with_reset(stream);
            let (mut stream, _) = listener.accept().await.unwrap();
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .await
                .unwrap();
        });
        let status = http_status(
            addr,
            "GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
            None,
        )
        .await;
        assert_eq!(status, 200);
        server.await.unwrap();
    }

    /// Notifies the server when the probe reader's first TCP read completes so the
    /// fragmentation fixture can deliver the remainder only after that consumption.
    struct SignalFirstClientRead {
        inner: tokio::net::TcpStream,
        signal: Option<tokio::sync::oneshot::Sender<()>>,
    }

    impl tokio::io::AsyncRead for SignalFirstClientRead {
        fn poll_read(
            self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            let this = self.get_mut();
            let filled_before = buf.filled().len();
            let poll = std::pin::Pin::new(&mut this.inner).poll_read(cx, buf);
            if poll.is_ready()
                && buf.filled().len() > filled_before
                && let Some(tx) = this.signal.take()
            {
                let _ = tx.send(());
            }
            poll
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn http_status_reads_fragmented_status_line() {
        use tokio::io::AsyncWriteExt;
        use tokio::net::{TcpListener, TcpStream};
        use tokio::sync::oneshot;
        let (client_read_tx, client_read_rx) = oneshot::channel();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            drain_probe_request(&mut stream).await.unwrap();
            stream.write_all(b"HTTP/1.1 ").await.unwrap();
            stream.flush().await.unwrap();
            client_read_rx.await.unwrap();
            stream.write_all(b"200 OK\r\n\r\nok").await.unwrap();
            stream.flush().await.unwrap();
        });
        let mut stream = TcpStream::connect(addr).await.unwrap();
        stream
            .write_all(b"GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut signal_stream = SignalFirstClientRead {
            inner: stream,
            signal: Some(client_read_tx),
        };
        let status = read_probe_http_status(&mut signal_stream, None)
            .await
            .unwrap();
        assert_eq!(status, 200);
        server.await.unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn wait_status_waits_until_listener_is_bound() {
        use tokio::io::AsyncWriteExt;
        // A bound socket that is not listening keeps the port reserved while
        // connections to it are refused.
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = socket.local_addr().unwrap();
        let mut socket = Some(socket);
        let mut server = None;
        let mut misses = 0;
        let status = wait_status_observed(
            addr,
            "GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
            200,
            |seen| {
                assert_eq!(seen, 0, "an unbound probe must not report a status");
                misses += 1;
                // Listen only after a probe has been refused.
                if let Some(socket) = socket.take() {
                    let listener = socket.listen(1).unwrap();
                    server = Some(tokio::spawn(async move {
                        let (mut stream, _) = listener.accept().await.unwrap();
                        drain_probe_request(&mut stream).await.unwrap();
                        stream
                            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                            .await
                            .unwrap();
                    }));
                }
            },
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(misses, 1, "the first probe after listen must succeed");
        server.expect("listener started").await.unwrap();
    }
}
