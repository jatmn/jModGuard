//! jModGuard API / WebUI process (axum only — no Discord gateway).

use anyhow::{Context as _, Result};
use jmodguard::idle_poll::IdlePoll;
use jmodguard_api::config::ApiProcessConfig;
use jmodguard_api::{health, init_tracing, shutdown_signal, web};
use jmodguard_updater::oci::Registry;
use std::sync::Arc;
use std::time::Duration;

fn api_worker_threads() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(2)
        .clamp(2, 4)
}

fn main() -> Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(api_worker_threads())
        .max_blocking_threads(32)
        .enable_all()
        .build()
        .context("failed to start API async runtime")?;
    runtime.block_on(async_main())
}

async fn async_main() -> Result<()> {
    let cfg = ApiProcessConfig::load()?;
    let offline_write =
        std::env::var("JMODGUARD_PROCESS_PROBE").ok().as_deref() == Some("api-write");

    init_tracing(&cfg.log, "api");
    jmodguard::set_shutdown_context("api");
    jmodguard::resources::set_build_commit(option_env!("JMODGUARD_BUILD_SHA"));
    jmodguard::resources::process_started_at_ms();
    if let Some(message) = jmodguard::launcher_child::refusal_message() {
        tracing::error!("{message}");
        let listener = tokio::net::TcpListener::bind(&cfg.web.bind)
            .await
            .with_context(|| format!("failed to bind API on {}", cfg.web.bind))?;
        let bound = listener.local_addr()?;
        tracing::info!("health listener (api) on http://{bound}/health");
        health::serve_while(&listener, shutdown_signal()).await;
        jmodguard::log_shutdown_finished("api");
        tracing::info!("API process stopped");
        return Ok(());
    }
    if !offline_write
        && (cfg.web.oauth_client_id.is_empty() || cfg.web.oauth_client_secret.is_empty())
    {
        anyhow::bail!(
            "Discord OAuth credentials required for jmodguard-api. Set \
             `oauth_client_id` / `oauth_client_secret` in config.toml \
             (see config.example.toml) or JMODGUARD_OAUTH_CLIENT_ID / \
             JMODGUARD_OAUTH_CLIENT_SECRET."
        );
    }
    if std::env::var("JMODGUARD_UPDATE_MAINTENANCE").as_deref() == Ok("1") {
        return web::recovery::serve(cfg).await;
    }

    jmodguard::cgroup::spawn_container_usage_sampler();

    if offline_write {
        jmodguard_api::startup::write_shared_config(cfg).await?;
        tracing::info!("API process stopped");
        return Ok(());
    }

    if cfg.bot.owner_id == 0 {
        tracing::warn!(
            "bot.owner_id is 0 — global WebUI config edits (scope=global / guild_id=0) \
             are blocked until you set your Discord user ID in config.toml"
        );
    }

    // Bind first so platform GET/HEAD /health succeeds while the remote
    // database is still waking, the bot is still migrating, or ApiState
    // primes primary version baselines (a blocking remote read). Only
    // /health is live on this socket until axum takes over; other paths
    // return 503. `serve_while` owns every pre-axum step so the bind is
    // never idle between open and `axum::serve`.
    let web_bind = cfg.web.bind.clone();
    let listener = tokio::net::TcpListener::bind(&web_bind)
        .await
        .with_context(|| format!("failed to bind API on {web_bind}"))?;
    tracing::info!("API liveness on http://{web_bind}/health");

    // Reserve the web socket first: an overlapping private read bind should
    // disable container readings, not prevent the API from starting.
    jmodguard::read_link::spawn_container_read_listener(
        &cfg.bot.read_bind,
        cfg.bot.control_secret.as_str(),
    );

    // API expects the bot (or a one-shot migrate) to have applied schema already.
    // Wait briefly so systemd/container start order can race the bot's first migrate.
    let cfg_for_state = cfg.clone();
    let open_cfg = cfg.clone();
    let db_label = cfg.db.log_label();
    let web_app = health::serve_while(&listener, async {
        tokio::select! {
            result = async {
                let db = jmodguard_api::startup::open_database(&open_cfg)
                    .await
                    .with_context(|| {
                        format!(
                            "failed to open database {db_label} (API opens with migrate=false — start jmodguard-bot once first, or apply migrations)"
                        )
                    })?;
                tracing::info!("database ready (migrate=false) at {db_label}");
                // The starting-state read uses the database-open retry budget.
                // Router build stays off this task so `/health` keeps answering.
                let app = jmodguard_api::startup::build_state(cfg_for_state, db).await?;
                let router_app = Arc::clone(&app);
                let web_app = tokio::task::spawn_blocking(move || web::router(router_app))
                    .await
                    .context("router worker stopped before returning")?;
                jmodguard::mark_child_ready().context("failed to signal API readiness")?;
                jmodguard::set_process_ready(true);
                // Runtime work starts only after the serving artifact exists.
                // Starting the poller before `web::router` succeeded would leave
                // a background task on a process that then failed to listen.
                let log_dir = (!app.cfg.log.directory.as_os_str().is_empty())
                    .then(|| app.cfg.log.directory.clone());
                let poll_start = tokio::time::Instant::now();
                tokio::spawn(web::resources::run_rollups(log_dir, poll_start));
                web::bunny_costs::spawn(&app);
                let poll_secs = app.cfg.bot.config_poll_secs.max(1);
                let update_app = Arc::clone(&app);
                let release_check = tokio::spawn(async move {
                    let registry = Arc::new(std::sync::OnceLock::<Arc<Registry>>::new());
                    web::updates::run_release_check_loop(
                        update_app,
                        web::updates::ReleaseCheckTick::interval(
                            web::updates::RELEASE_CHECK_INTERVAL,
                        ),
                        web::updates::RELEASE_LOOKUP_TIMEOUT,
                        move |component, channel| {
                            let (component, channel) = (component.to_owned(), channel.to_owned());
                            let registry = Arc::clone(&registry);
                            Box::pin(async move {
                                let client = match registry.get() {
                                    Some(existing) => Arc::clone(existing),
                                    None => {
                                        let built = Arc::new(Registry::ghcr()?);
                                        Arc::clone(registry.get_or_init(|| built))
                                    }
                                };
                                client.discover(&component, &channel).await
                            })
                        },
                        || Box::pin(shutdown_signal()),
                        web::updates::ScheduledInstallPolicy::from_env(),
                    )
                    .await;
                });
                tokio::spawn(async move {
                    let mut interval =
                        IdlePoll::ApiVersions.interval(poll_start, Duration::from_secs(poll_secs));
                    loop {
                        interval.tick().await;
                        app.sweep_caches().await;
                        match app.poll_config_version().await {
                            Ok(true) => {
                                tracing::info!(
                                    "config_version changed; API read observation updated"
                                )
                            }
                            Ok(false) => {}
                            Err(error) if !jmodguard::db::is_primary_outage(&error) => {
                                tracing::warn!("config_version poll failed: {error:#}");
                            }
                            Err(_) => {}
                        }
                    }
                });
                Ok::<_, anyhow::Error>(Some((web_app, release_check)))
            } => result,
            _ = shutdown_signal() => {
                tracing::info!("shutdown during API startup");
                jmodguard::log_shutdown_finished("api");
                Ok(None)
            }
        }
    })
    .await?;

    let Some((web_app, release_check)) = web_app else {
        tracing::info!("API process stopped");
        return Ok(());
    };

    tracing::info!("API listening on http://{web_bind}");
    let serve_result = axum::serve(listener, web_app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .context("web server error");
    match tokio::time::timeout(web::updates::RELEASE_CHECK_SHUTDOWN_DRAIN, release_check).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            tracing::warn!("release check task stopped with error: {error}");
        }
        Err(_) => {
            tracing::warn!(
                "release check task did not finish within {:?}",
                web::updates::RELEASE_CHECK_SHUTDOWN_DRAIN
            );
        }
    }
    serve_result?;
    jmodguard::log_shutdown_finished("api");
    tracing::info!("API process stopped");
    Ok(())
}
