use super::*;

#[tokio::test]
async fn cleanup_dispatch_requires_every_row_and_an_active_unfenced_enrollment() {
    use super::guild_stores::{StoreId, StorePolicy, register_store};
    use std::future::Future as _;

    let tmp = tmp_db_path("cleanup_dispatch");
    let db = Db::open(&tmp, 2).unwrap();
    let enrollment = enroll_guild(&db, 8, 100).await.unwrap().unwrap();
    let outcomes = save_cleanup_deletes(
        &db,
        "previous".into(),
        vec![CleanupDeleteRecord {
            batch: "cleanup".into(),
            guild_id: enrollment.guild_id,
            enrollment_id: Some(enrollment.id.clone()),
            channel_id: 9,
            message_id: 10,
            user_id: 11,
            rule_id: "spam".into(),
            rule_name: "Spam".into(),
            observed_at_ms: 100,
            purge: false,
        }],
    )
    .await
    .unwrap();
    assert_eq!(outcomes, [CleanupDeleteSave::Saved]);
    let key = CleanupJournalKey {
        guild_id: enrollment.guild_id,
        enrollment_id: Some(&enrollment.id),
        batch: "cleanup",
        messages: &[10, 12],
        recovery: None,
    };
    assert!(CleanupDispatchClaim::reserve(&db, key).await.is_err());
    let key = CleanupJournalKey {
        messages: &[10],
        ..key
    };
    // The partial claim must roll back without changing the remaining row.
    let retryable = recovered_cleanup_deletes(&db, "replacement".into(), 0)
        .await
        .unwrap();
    assert_eq!(retryable.len(), 1);
    let first = CleanupDispatchClaim::reserve(&db, key).await.unwrap();
    let next = CleanupDispatchClaim::reserve(&db, key).await.unwrap();
    assert!(first.arm_for_send().await.is_err());
    next.arm_for_send().await.unwrap();
    first.release().await.unwrap();
    assert!(
        recovered_cleanup_deletes(&db, "replacement".into(), 0)
            .await
            .unwrap()
            .is_empty()
    );
    next.release().await.unwrap();
    let unstarted = CleanupDispatchClaim::reserve(&db, key).await.unwrap();
    let mut arm = Box::pin(unstarted.arm_for_send());
    assert!(
        std::future::poll_fn(|cx| std::task::Poll::Ready(arm.as_mut().poll(cx)))
            .await
            .is_pending()
    );
    // Let the database commit the arm while its consumer is suspended.
    tokio::time::timeout(Duration::from_secs(5), async {
        while !recovered_cleanup_deletes(&db, "replacement".into(), 0)
            .await
            .unwrap()
            .is_empty()
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    drop(arm);
    tokio::time::timeout(Duration::from_secs(5), async {
        while recovered_cleanup_deletes(&db, "replacement".into(), 0)
            .await
            .unwrap()
            .is_empty()
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let destination = format!("{:032x}", 9u128);
    register_store(
        &db,
        StoreId::parse(&destination).unwrap(),
        StorePolicy::Shared,
    )
    .await
    .unwrap();
    db.with_conn(move |conn| {
        conn.execute_bounded(
            "INSERT INTO guild_write_fences
               (guild_id,generation,phase,destination_store_id,destination_revision,created_at)
             VALUES (8,?1,'freeze',?1,?1,100)",
            params![destination],
            1024,
        )?;
        Ok(())
    })
    .await
    .unwrap();
    assert!(CleanupDispatchClaim::reserve(&db, key).await.is_err());
    assert!(
        ensure_cleanup_enrollment(&db, enrollment.guild_id, Some(enrollment.id.clone()))
            .await
            .is_err()
    );
    drop(db);
    let _ = std::fs::remove_file(tmp);
}

#[tokio::test]
async fn unenrolled_cleanup_journal_cannot_dispatch_under_a_new_enrollment() {
    let tmp = tmp_db_path("unenrolled_cleanup_journal");
    let db = Db::open(&tmp, 2).unwrap();
    let record = CleanupDeleteRecord {
        batch: "cleanup".into(),
        guild_id: 8,
        enrollment_id: None,
        channel_id: 9,
        message_id: 10,
        user_id: 11,
        rule_id: "spam".into(),
        rule_name: "Spam".into(),
        observed_at_ms: 100,
        purge: false,
    };
    assert_eq!(
        save_cleanup_deletes(&db, "previous".into(), vec![record.clone()])
            .await
            .unwrap(),
        [CleanupDeleteSave::Saved]
    );
    let key = CleanupJournalKey {
        guild_id: record.guild_id,
        enrollment_id: None,
        batch: &record.batch,
        messages: &[record.message_id],
        recovery: None,
    };
    let claim = CleanupDispatchClaim::reserve(&db, key).await.unwrap();
    enroll_guild(&db, record.guild_id, 100)
        .await
        .unwrap()
        .unwrap();
    assert!(claim.arm_for_send().await.is_err());
    assert!(
        recovered_cleanup_deletes(&db, "replacement".into(), 0)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        prune_cleanup_journal(&db, "replacement".into(), &CleanupRecovery::default())
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        save_cleanup_deletes(&db, "previous".into(), vec![record])
            .await
            .unwrap(),
        [CleanupDeleteSave::Retired]
    );
    drop(db);
    let _ = std::fs::remove_file(tmp);
}

#[test]
fn remote_pool_admission_has_a_deadline() {
    let tmp = tmp_db_path("pool_admission_timeout");
    let mut db = Db::open(&tmp, 2).unwrap();
    db.permit_timeout = Some(Duration::from_millis(50));

    tokio_test_block_on(async {
        let first = Arc::clone(&db.permits).acquire_owned().await.unwrap();
        let second = Arc::clone(&db.permits).acquire_owned().await.unwrap();
        let error = db
            .with_conn(|_| Ok(()))
            .await
            .expect_err("pool admission must not wait forever");
        assert!(
            is_database_operation_timeout(&error),
            "unexpected: {error:#}"
        );
        assert!(error.to_string().contains("waiting for connection"));
        drop((first, second));
    });

    let _ = std::fs::remove_file(tmp);
}

#[test]
fn api_remote_deadline_stays_inside_the_browser_abort() {
    assert!(API_REMOTE_OPERATION_TIMEOUT < Duration::from_secs(10));
    assert!(API_REMOTE_OPERATION_TIMEOUT.saturating_mul(3) < Duration::from_secs(30));
    assert!(API_REMOTE_OPERATION_TIMEOUT < REMOTE_OPERATION_TIMEOUT);
    assert!(crate::db_compat::REMOTE_LOCK_RELEASE_TIMEOUT < Duration::from_millis(500));
    assert!(crate::db_compat::REMOTE_LOCK_RELEASE_TIMEOUT < API_REMOTE_OPERATION_TIMEOUT);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn api_write_fails_fast_while_the_bot_holds_the_write_lock() {
    let tmp = tmp_db_path("api_write_yields");
    let bot = Db::open(&tmp, 2).unwrap();
    let api = Db::open_with(DbOpenOptions {
        read_only: false,
        path: tmp.clone(),
        url: String::new(),
        token: String::new(),
        pool_size: 2,
        migrate: false,
        default_prefix: GuildSettings::default().prefix,
        retention_days: GuildSettings::default().retention_days,
    })
    .unwrap();
    let (locked, ready) = tokio::sync::oneshot::channel();
    let (release, wait) = std::sync::mpsc::channel();
    let writer_db = bot.clone();
    let writer = tokio::spawn(async move {
        writer_db
            .with_conn(move |conn| {
                let tx = conn.transaction_immediate()?;
                locked.send(()).unwrap();
                wait.recv_timeout(Duration::from_secs(5)).unwrap();
                tx.commit()
            })
            .await
            .unwrap();
    });
    ready.await.unwrap();
    let write = api.with_conn(|conn| {
        conn.execute_bounded(
            "UPDATE meta SET value=value WHERE key='schema_family'",
            (),
            4096,
        )?;
        Ok(())
    });
    let error = tokio::time::timeout(Duration::from_secs(1), write)
        .await
        .expect("API write waited behind the bot")
        .expect_err("an API write must fail instead of queueing behind the bot");
    let message = format!("{error:#}").to_ascii_lowercase();
    assert!(
        message.contains("locked"),
        "API write should report the database lock: {error:#}"
    );
    release.send(()).unwrap();
    writer.await.unwrap();
    drop(api);
    drop(bot);
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", tmp.display()));
    }
}

#[test]
fn restore_fence_blocks_primary_writes() {
    let tmp = tmp_db_path("restore_fence");
    let db = Db::open(&tmp, 2).unwrap();
    tokio_test_block_on(async {
        db.with_conn(|c| {
            c.execute_bounded(
                "INSERT INTO meta(key, value) VALUES ('restore_fence', '1') ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                (), 64 * 1024 * 1024,
            )?;
            Ok(())
        })
        .await
        .unwrap();
        let error = db
            .with_conn(|c| {
                c.transaction_immediate()?;
                Ok(())
            })
            .await
            .expect_err("fenced writes must fail");
        assert!(
            error.to_string().contains("restore is in progress"),
            "{error:#}"
        );
        let error = db
            .with_conn(|c| {
                c.execute_bounded(
                    "UPDATE meta SET value = 'blocked' WHERE key = 'schema_family'",
                    (),
                    64 * 1024 * 1024,
                )?;
                Ok(())
            })
            .await
            .expect_err("fenced autocommit writes must fail");
        assert!(
            error.to_string().contains("restore is in progress"),
            "{error:#}"
        );
    });
    cleanup_db(&tmp);
}

#[test]
fn timed_out_connection_is_discarded_before_pool_reuse() {
    let tmp = tmp_db_path("discard_timed_out_connection");
    let db = Db::open(&tmp, 2).unwrap();

    let error = tokio_test_block_on(db.with_conn(|_| {
        Err::<(), _>(database_operation_timed_out(
            "test operation",
            Duration::from_millis(1),
        ))
    }))
    .expect_err("simulated operation must time out");
    assert!(is_database_operation_timeout(&error));
    assert_eq!(
        db.connections.idle.lock().len(),
        1,
        "timed-out connection must not be returned to the idle pool"
    );

    let first = ConnectionLease::checkout(Arc::clone(&db.connections)).unwrap();
    let replacement = ConnectionLease::checkout(Arc::clone(&db.connections)).unwrap();
    drop((first, replacement));
    assert_eq!(db.connections.idle.lock().len(), 2);

    let _ = std::fs::remove_file(tmp);
}

#[test]
fn failed_remote_operation_discards_connection_before_reuse() {
    let tmp = tmp_db_path("discard_failed_remote_connection");
    let mut db = Db::open(&tmp, 2).unwrap();
    Arc::get_mut(&mut db.connections).unwrap().remote = true;

    let error = tokio_test_block_on(
        db.with_conn(|_| Err::<(), _>(anyhow::anyhow!("simulated transport failure"))),
    )
    .expect_err("simulated remote operation must fail");
    assert!(error.to_string().contains("simulated transport failure"));
    assert_eq!(
        db.connections.idle.lock().len(),
        1,
        "failed remote connection must not be returned to the idle pool"
    );

    let _ = std::fs::remove_file(tmp);
}

#[test]
fn cancelled_caller_does_not_release_blocking_task_permit() {
    let tmp = tmp_db_path("cancelled_permit");
    let db = Db::open(&tmp, 2).unwrap();

    tokio_test_block_on(async {
        let worker_db = db.clone();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let task = tokio::spawn(async move {
            worker_db
                .with_conn(move |_conn| {
                    started_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                    Ok(())
                })
                .await
        });

        started_rx.await.unwrap();
        assert_eq!(db.permits.available_permits(), 1);
        assert_eq!(db.connections.idle.lock().len(), 1);

        task.abort();
        tokio::task::yield_now().await;
        assert_eq!(
            db.permits.available_permits(),
            1,
            "aborting the async caller must not release blocking work's permit"
        );
        assert_eq!(
            db.connections.idle.lock().len(),
            1,
            "aborting the async caller must not return an in-use connection"
        );

        release_tx.send(()).unwrap();
        // The blocking task returns its connection before it drops the permit.
        drop(
            tokio::time::timeout(Duration::from_secs(2), db.permits.acquire_many(2))
                .await
                .expect("released blocking work must return its permit")
                .unwrap(),
        );
        assert_eq!(db.permits.available_permits(), 2);
        assert_eq!(db.connections.idle.lock().len(), 2);
    });

    cleanup_db(&tmp);
}

#[test]
fn seeds_globals_in_memory() {
    let tmp = tmp_db_path("seeds_globals");
    let db = Db::open(&tmp, 2).unwrap();
    let parts = db
        .with_conn_sync(|conn| {
            // directly inspect rows
            let rules: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM rules WHERE guild_id = ?1",
                    params![GLOBAL_SCOPE],
                    |r| Ok(r.get(0)?),
                )
                .unwrap();
            let commands: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM commands WHERE guild_id = ?1",
                    params![GLOBAL_SCOPE],
                    |r| Ok(r.get(0)?),
                )
                .unwrap();
            let templates: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM templates WHERE guild_id = ?1",
                    params![GLOBAL_SCOPE],
                    |r| Ok(r.get(0)?),
                )
                .unwrap();
            let badwords: i64 = conn
                .query_row("SELECT COUNT(*) FROM badwords", (), |r| Ok(r.get(0)?))
                .unwrap();
            Ok((rules, commands, templates, badwords))
        })
        .unwrap();
    assert_eq!(
        parts.0,
        crate::types::RULE_IDS.len() as i64,
        "all 8 rules seeded"
    );
    assert!(parts.1 >= 20, "built-in commands seeded");
    assert_eq!(
        parts.2,
        crate::types::EVENT_TYPES.len() as i64,
        "all event templates seeded"
    );
    assert_eq!(parts.3, 0, "no badwords by default");
    cleanup_db(&tmp);
}

#[test]
fn config_parts_loads_every_section() {
    // Regression: load_config_parts must succeed for a real guild and
    // return rules, commands, templates AND log channels (these tables
    // use non-`data` value columns).
    let tmp = tmp_db_path("config_parts_every_section");
    let db = Db::open(&tmp, 2).unwrap();
    let guild = 271083998816632834i64;
    let parts = tokio_test_block_on(crate::db::load_config_parts(&db, guild));
    let parts = parts.unwrap();
    assert_eq!(parts.rules.len(), crate::types::RULE_IDS.len(), "all rules");
    assert!(
        parts.commands.len() >= 20,
        "commands present: {}",
        parts.commands.len()
    );
    assert_eq!(
        parts.templates.len(),
        crate::types::EVENT_TYPES.len(),
        "all templates"
    );
    assert!(parts.templates.contains_key("automod"));
    assert!(parts.log_channels.is_empty(), "no log channels by default");
    cleanup_db(&tmp);
}

#[test]
fn migration_archives_legacy_global_log_channels() {
    let tmp = tmp_db_path("archive_global_logchannels");
    let conn = Connection::open(&tmp).unwrap();
    apply_historical_core(&conn, 0, 2);
    conn.execute_bounded(
        "INSERT INTO log_channels (guild_id, event_type, channel_id) VALUES (0, 'automod', 12345)",
        (),
        64 * 1024 * 1024,
    )
    .unwrap();
    apply_historical_core(&conn, 2, CORE_BASELINE_VERSION);
    drop(conn);
    let db = Db::open(&tmp, 2).unwrap();
    db.with_conn_sync(|conn| {
        let active: i64 = conn.query_row(
            "SELECT COUNT(*) FROM log_channels WHERE guild_id = 0",
            (),
            |r| Ok(r.get(0)?),
        )?;
        let archived: (String, i64) = conn.query_row(
            "SELECT event_type, channel_id FROM legacy_global_log_channels",
            (),
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        assert_eq!(active, 0);
        assert_eq!(archived, ("automod".into(), 12345));
        Ok(())
    })
    .unwrap();
    cleanup_db(&tmp);
}

fn tokio_test_block_on<F: std::future::Future>(f: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(f)
}

fn tmp_db_path(label: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "jmodguard_{label}_{}_{}.db",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ))
}

fn cleanup_db(path: &Path) {
    let _ = std::fs::remove_file(path);
    let _ = std::fs::remove_file(format!("{}-wal", path.display()));
    let _ = std::fs::remove_file(format!("{}-shm", path.display()));
}

// Only copy after closing all source connections. Include any retained WAL
// alongside the main file and let SQLite rebuild the shared-memory index.
fn copy_closed_db(source: &Path, destination: &Path) {
    std::fs::copy(source, destination).unwrap();
    let wal = format!("{}-wal", source.display());
    if Path::new(&wal).exists() {
        std::fs::copy(wal, format!("{}-wal", destination.display())).unwrap();
    }
}

/// A migrated database built once and copied for each matrix case, so a case
/// reopens a current database instead of replaying bootstrap.
struct MigratedTemplate(PathBuf);

impl MigratedTemplate {
    fn new(label: &str) -> Self {
        let path = tmp_db_path(label);
        // Closing the database leaves no writer behind while its files are copied.
        drop(Db::open(&path, 2).unwrap());
        Self(path)
    }

    fn open_copy(&self, label: &str) -> (PathBuf, Db) {
        let path = tmp_db_path(label);
        copy_closed_db(&self.0, &path);
        let db = Db::open(&path, 2).unwrap();
        (path, db)
    }
}

impl Drop for MigratedTemplate {
    fn drop(&mut self) {
        cleanup_db(&self.0);
    }
}

#[test]
fn config_version_bumps_on_settings_write() {
    let tmp = tmp_db_path("cfgver");
    let db = Db::open(&tmp, 2).unwrap();
    let v0 = tokio_test_block_on(crate::db::get_config_version(&db)).unwrap();
    assert!(v0 > 0, "initial seed publishes its config version");
    tokio_test_block_on(crate::db::upsert_settings(
        &db,
        1,
        &GuildSettings::default(),
    ))
    .unwrap();
    let v1 = tokio_test_block_on(crate::db::get_config_version(&db)).unwrap();
    assert_eq!(v1, v0 + 1);
    // A remote database must never be opened without credentials.
    let err = Db::open_with(DbOpenOptions {
        read_only: false,
        path: tmp.clone(),
        url: "libsql://example.invalid".into(),
        token: String::new(),
        pool_size: 2,
        migrate: true,
        default_prefix: "!".into(),
        retention_days: 7,
    })
    .map(|_| ())
    .expect_err("remote URL without a token should fail");
    assert!(
        err.to_string().contains("JMODGUARD_DB_TOKEN is required"),
        "unexpected: {err:#}"
    );
    let err = Db::open_with(DbOpenOptions {
        read_only: false,
        path: tmp.clone(),
        url: String::new(),
        token: "configured-token".into(),
        pool_size: 2,
        migrate: true,
        default_prefix: "!".into(),
        retention_days: 7,
    })
    .map(|_| ())
    .expect_err("remote token without a URL should fail instead of opening local SQLite");
    assert!(
        err.to_string().contains("JMODGUARD_DB_URL is required"),
        "unexpected: {err:#}"
    );
    cleanup_db(&tmp);
}

#[test]
fn api_open_refuses_unmigrated_db() {
    let tmp = tmp_db_path("unmigrated");
    Connection::open(&tmp).unwrap();
    let err = Db::open_with(DbOpenOptions {
        read_only: false,
        path: tmp.clone(),
        url: String::new(),
        token: String::new(),
        pool_size: 2,
        migrate: false,
        default_prefix: "!".into(),
        retention_days: 7,
    })
    .map(|_| ())
    .expect_err("unmigrated open should fail");
    let msg = err.to_string();
    assert!(msg.contains("schema is behind"), "unexpected error: {msg}");
    assert!(
        crate::db::is_schema_not_ready(&err),
        "unmigrated API open must be retryable SchemaNotReady"
    );
    cleanup_db(&tmp);
}

#[test]
fn api_open_retries_until_bot_migrates() {
    let tmp = tmp_db_path("api_retry_migrate");
    Connection::open(&tmp).unwrap();
    let api_opts = DbOpenOptions {
        read_only: false,
        path: tmp.clone(),
        url: String::new(),
        token: String::new(),
        pool_size: 2,
        migrate: false,
        default_prefix: "!".into(),
        retention_days: 7,
    };
    let bot_opts = DbOpenOptions {
        read_only: false,
        migrate: true,
        ..api_opts.clone()
    };
    // Prove unreadiness, then retry on a worker while this thread migrates.
    // Putting migrate on a background thread (with or without `sleep`) lets
    // cargo's parallel scheduler starve it until the API budget expires — that
    // failed PR CI after the park() fixture fix.
    let before = Db::open_with(api_opts.clone())
        .map(|_| ())
        .expect_err("API must not open before bot migrate");
    assert!(
        is_schema_not_ready(&before),
        "unexpected error before migrate: {before:#}"
    );
    let api = std::thread::spawn(move || {
        tokio_test_block_on(Db::open_with_until_ready(
            api_opts,
            120,
            std::time::Duration::from_millis(50),
        ))
    });
    Db::open_with(bot_opts).expect("bot migrate must succeed");
    api.join()
        .expect("API retry thread panicked")
        .expect("API must succeed once bot migrations finish");
    cleanup_db(&tmp);
}

#[test]
fn api_waits_for_completed_bot_bootstrap() {
    let tmp = tmp_db_path("api_bootstrap_marker");
    let mut conn = Connection::open(&tmp).unwrap();
    migrate_conn(&mut conn).unwrap();
    write_terminal_defaults_meta(&conn, &GuildSettings::default()).unwrap();

    let api_opts = DbOpenOptions {
        read_only: false,
        path: tmp.clone(),
        url: String::new(),
        token: String::new(),
        pool_size: 2,
        migrate: false,
        default_prefix: "!".into(),
        retention_days: 7,
    };
    let err = Db::open_with(api_opts.clone())
        .map(|_| ())
        .expect_err("API must not open before default rows are seeded");
    assert!(is_schema_not_ready(&err), "unexpected error: {err:#}");
    assert!(
        err.to_string().contains("bootstrap is incomplete"),
        "unexpected error: {err:#}"
    );

    Db::open_with(DbOpenOptions {
        read_only: false,
        migrate: true,
        ..api_opts.clone()
    })
    .expect("bot bootstrap must complete");
    Db::open_with(api_opts).expect("API must open after bot bootstrap completes");
    cleanup_db(&tmp);
}

#[test]
fn api_open_retries_while_bot_holds_sqlite_lock() {
    let tmp = tmp_db_path("api_retry_locked");
    let db = Db::open(&tmp, 2).unwrap();
    drop(db);

    // A rollback-journal writer lets the API read bootstrap state but blocks
    // the pooled connection from switching to WAL, forcing a real busy retry.
    let lock = Connection::open(&tmp).unwrap();
    lock.execute_batch("PRAGMA journal_mode=DELETE; BEGIN IMMEDIATE")
        .unwrap();
    let probe = Arc::new(StartupProbe::default());
    let _guard = enter_startup_probe(Some(probe.clone()));
    tokio_test_block_on(async {
        let open = Db::open_with_until_ready(
            DbOpenOptions {
                read_only: false,
                path: tmp.clone(),
                url: String::new(),
                token: String::new(),
                pool_size: 2,
                migrate: false,
                default_prefix: "!".into(),
                retention_days: 7,
            },
            10,
            Duration::from_millis(25),
        );
        tokio::pin!(open);
        // A second open worker proves the first attempt actually saw the lock.
        tokio::select! {
            result = &mut open => panic!("open finished before the retry: {:?}", result.err()),
            () = async {
                let mut check = tokio::time::interval(Duration::from_millis(5));
                check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                while probe.runtime_starts() < 2 {
                    check.tick().await;
                }
            } => {}
        }
        // No changes to publish. Releasing with ROLLBACK also avoids a commit
        // lock upgrade racing the retry's bootstrap reader.
        lock.execute_batch("ROLLBACK").unwrap();
        open.await
            .expect("API must recover from the transient bot lock");
    });
    drop(lock);
    cleanup_db(&tmp);
}

#[test]
fn api_open_until_ready_times_out_without_bot() {
    let tmp = tmp_db_path("api_retry_timeout");
    Connection::open(&tmp).unwrap();
    let err = tokio_test_block_on(Db::open_with_until_ready(
        DbOpenOptions {
            read_only: false,
            path: tmp.clone(),
            url: String::new(),
            token: String::new(),
            pool_size: 2,
            migrate: false,
            default_prefix: "!".into(),
            retention_days: 7,
        },
        2,
        std::time::Duration::from_millis(1),
    ))
    .map(|_| ())
    .expect_err("must not succeed without bot migrate");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("timed out retrying database open"),
        "unexpected error: {msg}"
    );
    assert!(
        crate::db::is_schema_not_ready(&err),
        "timeout must still chain SchemaNotReady"
    );
    cleanup_db(&tmp);
}

#[test]
fn migrate_open_until_ready_timeout_is_not_an_api_wait() {
    let tmp = tmp_db_path("migrate_retry_timeout");
    let lock_path = tmp.clone();
    let (locked_tx, locked_rx) = std::sync::mpsc::channel();
    // `thread::park()` can return spuriously; a COMMIT then lets migrate-open
    // succeed and this assertion fails. Hold the exclusive lock until the
    // timeout path has been observed (sender drop unblocks `recv`).
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let holder = std::thread::spawn(move || {
        let conn = Connection::open(lock_path).unwrap();
        conn.execute_batch("BEGIN EXCLUSIVE").unwrap();
        locked_tx.send(()).unwrap();
        let _ = release_rx.recv();
        conn.execute_batch("COMMIT").unwrap();
    });
    locked_rx.recv().unwrap();
    let err = tokio_test_block_on(Db::open_with_until_ready(
        DbOpenOptions {
            read_only: false,
            path: tmp.clone(),
            url: String::new(),
            token: String::new(),
            pool_size: 2,
            migrate: true,
            default_prefix: "!".into(),
            retention_days: 7,
        },
        2,
        std::time::Duration::from_millis(1),
    ))
    .map(|_| ())
    .expect_err("exclusive lock must exhaust the retry budget");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("timed out retrying database open"),
        "unexpected error: {msg}"
    );
    let lower = msg.to_ascii_lowercase();
    assert!(
        lower.contains("database is locked") || lower.contains("database is busy"),
        "timeout must chain the exclusive-lock failure, not skip open: {msg}"
    );
    assert!(
        !msg.contains("waiting for jmodguard-bot"),
        "bot migrate-open must not report an API wait: {msg}"
    );
    drop(release_tx);
    let _ = holder.join();
    cleanup_db(&tmp);
}

#[test]
fn remote_startup_budget_is_wall_clock_and_backs_off() {
    let remote = startup_open_retry(&DbOpenOptions {
        read_only: false,
        path: tmp_db_path("remote_budget_unused"),
        url: "libsql://database.example".into(),
        token: "token".into(),
        pool_size: 2,
        migrate: true,
        default_prefix: "!".into(),
        retention_days: 7,
    });
    // Several multi-minute attempts must fit. The old budget was 180*2s.
    assert!(remote.budget >= Duration::from_secs(150) * 4);
    assert_eq!(remote.initial_backoff, Duration::from_secs(2));
    assert_eq!(
        startup_backoff(1, remote.initial_backoff, remote.max_backoff),
        Duration::from_secs(2)
    );
    assert_eq!(
        startup_backoff(2, remote.initial_backoff, remote.max_backoff),
        Duration::from_secs(4)
    );
    assert_eq!(
        startup_backoff(16, remote.initial_backoff, remote.max_backoff),
        remote.max_backoff
    );
    let local = startup_open_retry(&DbOpenOptions {
        read_only: false,
        path: tmp_db_path("local_budget_unused"),
        url: String::new(),
        token: String::new(),
        pool_size: 2,
        migrate: true,
        default_prefix: "!".into(),
        retention_days: 7,
    });
    assert_eq!(local.budget, Duration::from_secs(30));
}

#[test]
fn seeded_database_skips_another_globals_write() {
    let tmp = tmp_db_path("seed_already_satisfied");
    let db = Db::open(&tmp, 2).unwrap();
    let version = tokio_test_block_on(get_config_version(&db)).unwrap();
    let slash = tokio_test_block_on(get_slash_registry_version(&db)).unwrap();
    drop(db);
    let conn = Connection::open(&tmp).unwrap();
    assert!(
        super::bootstrap::globals_seed_satisfied(&conn).unwrap(),
        "a completed migrate-open must not need another seed transaction"
    );
    drop(conn);
    let db = Db::open(&tmp, 2).unwrap();
    assert_eq!(
        tokio_test_block_on(get_config_version(&db)).unwrap(),
        version
    );
    assert_eq!(
        tokio_test_block_on(get_slash_registry_version(&db)).unwrap(),
        slash
    );
    cleanup_db(&tmp);
}

#[test]
fn legacy_kick_ban_usage_upgraded_when_seed_already_satisfied() {
    let tmp = tmp_db_path("kick_ban_usage_satisfied_seed");
    let db = Db::open(&tmp, 2).unwrap();
    let shipped = crate::defaults::default_commands()
        .into_iter()
        .find(|cmd| cmd.name == "kick")
        .expect("kick command");
    let legacy =
        super::bootstrap::legacy_kick_ban_usage_payload(&shipped, "!kick <user> [reason]").unwrap();
    tokio_test_block_on(db.with_conn(|conn| {
        conn.execute_bounded(
            "INSERT INTO commands (guild_id, name, data) VALUES (42, 'kick', ?1)",
            params![legacy],
            64 * 1024 * 1024,
        )?;
        Ok(())
    }))
    .unwrap();
    let slash_before = tokio_test_block_on(get_slash_registry_version(&db)).unwrap();
    drop(db);
    let db = Db::open(&tmp, 2).unwrap();
    let usage: String = tokio_test_block_on(db.with_conn(|conn| {
        let usage: String = conn.query_row(
            "SELECT json_extract(data, '$.usage') FROM commands WHERE guild_id = 42 AND name = 'kick'",
            (),
            |row| Ok(row.get(0)?),
        )?;
        Ok(usage)
    }))
    .unwrap();
    assert_eq!(usage, "!kick <user> [--dm] [reason]");
    assert_eq!(
        tokio_test_block_on(get_slash_registry_version(&db)).unwrap(),
        slash_before + 1,
        "legacy kick/ban usage upgrade must bump slash_registry_version when command rows change"
    );
    cleanup_db(&tmp);
}

#[test]
fn missing_shipped_global_is_restored_when_a_custom_row_keeps_the_count() {
    let tmp = tmp_db_path("seed_missing_key_hidden_by_custom");
    let db = Db::open(&tmp, 2).unwrap();
    let marker = r#"{"name":"stats","response":"operator-owned"}"#.to_string();
    let owned = marker.clone();
    tokio_test_block_on(db.with_conn(move |conn| {
        conn.execute_bounded(
            "DELETE FROM rules WHERE guild_id = 0 AND rule_id = ?1",
            params![crate::types::RULE_IDS[0]],
            64 * 1024 * 1024,
        )?;
        conn.execute_bounded(
            "INSERT INTO rules (guild_id, rule_id, data) VALUES (0, 'operator-extra', '{}')",
            (),
            64 * 1024 * 1024,
        )?;
        conn.execute_bounded(
            "UPDATE commands SET data = ?1 WHERE guild_id = 0 AND name = 'stats'",
            params![owned],
            64 * 1024 * 1024,
        )?;
        Ok(())
    }))
    .unwrap();
    drop(db);
    let conn = Connection::open(&tmp).unwrap();
    assert!(
        !super::bootstrap::globals_seed_satisfied(&conn).unwrap(),
        "a missing shipped rule must not count as seeded because a custom row kept the count"
    );
    drop(conn);
    let db = Db::open(&tmp, 2).unwrap();
    let (restored, custom_rule, stats) = tokio_test_block_on(db.with_conn(|conn| {
        let restored: i64 = conn.query_row(
            "SELECT COUNT(*) FROM rules WHERE guild_id = 0 AND rule_id = ?1",
            params![crate::types::RULE_IDS[0]],
            |row| Ok(row.get(0)?),
        )?;
        let custom_rule: i64 = conn.query_row(
            "SELECT COUNT(*) FROM rules WHERE guild_id = 0 AND rule_id = 'operator-extra'",
            (),
            |row| Ok(row.get(0)?),
        )?;
        let stats: String = conn.query_row(
            "SELECT data FROM commands WHERE guild_id = 0 AND name = 'stats'",
            (),
            |row| Ok(row.get(0)?),
        )?;
        Ok((restored, custom_rule, stats))
    }))
    .unwrap();
    assert_eq!(
        restored, 1,
        "INSERT OR IGNORE must put the shipped rule back"
    );
    assert_eq!(custom_rule, 1, "the operator row must stay");
    assert_eq!(stats, marker, "a customized command must not be rewritten");
    drop(db);
    let conn = Connection::open(&tmp).unwrap();
    assert!(super::bootstrap::globals_seed_satisfied(&conn).unwrap());
    drop(conn);
    cleanup_db(&tmp);
}

#[test]
fn extra_custom_global_row_still_counts_as_seeded() {
    let tmp = tmp_db_path("seed_extra_custom_row");
    let db = Db::open(&tmp, 2).unwrap();
    tokio_test_block_on(db.with_conn(|conn| {
        conn.execute_bounded(
            "INSERT INTO rules (guild_id, rule_id, data) VALUES (0, 'operator-extra', '{}')",
            (),
            64 * 1024 * 1024,
        )?;
        Ok(())
    }))
    .unwrap();
    drop(db);
    let conn = Connection::open(&tmp).unwrap();
    assert!(
        super::bootstrap::globals_seed_satisfied(&conn).unwrap(),
        "an extra custom row must not force another seed when every shipped key is present"
    );
    drop(conn);
    let db = Db::open(&tmp, 2).unwrap();
    let extra = tokio_test_block_on(db.with_conn(|conn| {
        conn.query_row(
            "SELECT COUNT(*) FROM rules WHERE guild_id = 0 AND rule_id = 'operator-extra'",
            (),
            |row| Ok(row.get::<i64>(0)?),
        )
    }))
    .unwrap();
    assert_eq!(extra, 1);
    drop(db);
    cleanup_db(&tmp);
}

#[test]
fn startup_retries_transient_remote_errors_but_not_auth() {
    let timeout = anyhow::anyhow!("remote database connect timed out after 75s");
    assert!(crate::db::is_startup_retryable(&timeout, true));
    let interactive = anyhow::anyhow!(
        "Hrana: `cursor error`: `error at step 0: (error code: TRANSACTION_TIMEOUT) `Transaction timed out``"
    );
    assert!(crate::db::is_remote_interactive_timeout(&interactive));
    assert!(!crate::db::is_database_operation_timeout(&interactive));
    assert_eq!(
        crate::db::startup_retry_kind(&interactive, true),
        Some(crate::db::StartupRetryKind::InteractiveTransaction)
    );
    assert!(crate::db::is_startup_retryable(&interactive, true));
    assert!(
        !crate::db::is_startup_retryable(&interactive, false),
        "a local open must not treat a remote transaction timeout as a migrate race"
    );
    assert_eq!(
        crate::db::startup_retry_kind(&timeout, true),
        Some(crate::db::StartupRetryKind::Transport)
    );
    assert!(
        !crate::db::is_startup_retryable(&timeout, false),
        "local SQLite must not treat transport timeouts as a migrate race"
    );
    let refused = anyhow::anyhow!("tcp connect error: connection refused");
    assert!(crate::db::is_startup_retryable(&refused, true));
    // libSQL Hrana: `HranaError::Api("status={}, body={}")` — not reqwest's
    // `status code: N`. 502/503 are Bunny wake; 401/403 are credentials.
    let waking = anyhow::anyhow!("Hrana: `api error: `status=503 Service Unavailable, body=``");
    assert!(crate::db::is_startup_retryable(&waking, true));
    let gateway = anyhow::anyhow!("Hrana: `api error: `status=502 Bad Gateway, body=``");
    assert!(crate::db::is_startup_retryable(&gateway, true));
    let auth = anyhow::anyhow!("Hrana: `api error: `status=401 Unauthorized, body=``");
    assert!(!crate::db::is_startup_retryable(&auth, true));
    let forbidden = anyhow::anyhow!("Hrana: `api error: `status=403 Forbidden, body=``");
    assert!(!crate::db::is_startup_retryable(&forbidden, true));
    let readonly = anyhow::anyhow!("attempt to write a readonly database");
    assert!(
        !crate::db::is_startup_retryable(&readonly, true),
        "read-only tokens must fail immediately, not burn the remote retry window"
    );
    let not_authorized = anyhow::anyhow!("Hrana: not authorized");
    assert!(
        !crate::db::is_startup_retryable(&not_authorized, true),
        "libSQL 'not authorized' is a permanent token failure, not a 401 Unauthorized substring"
    );
    let not_authorized_try_again = anyhow::anyhow!("not authorized, try again");
    assert!(
        !crate::db::is_startup_retryable(&not_authorized_try_again, true),
        "authz wording must win over a transient 'try again' needle"
    );
    let permission_reset = anyhow::anyhow!("permission denied: connection reset");
    assert!(
        !crate::db::is_startup_retryable(&permission_reset, true),
        "permission denied must not burn the remote retry window as a transport reset"
    );
    let annotated = anyhow::Error::new(crate::db::RemoteTokenCannotWrite(
        "not authorized, try again".into(),
    ));
    assert!(
        !crate::db::is_startup_retryable(&annotated, true),
        "write-probe annotation must stay fail-closed even when the cause looks transient"
    );
    let handshake = anyhow::anyhow!("tls handshake: client authentication timed out");
    assert!(
        crate::db::is_startup_retryable(&handshake, true),
        "TLS wording that contains 'authentication' must still retry"
    );
    let schema = anyhow::anyhow!(crate::db::SchemaNotReady("schema is behind".into()));
    assert!(crate::db::is_startup_retryable(&schema, false));
    assert!(crate::db::is_startup_retryable(&schema, true));
}

#[tokio::test]
async fn remote_interactive_read_retries_transaction_timeout_then_succeeds() {
    let mut attempts = 0u32;
    let value = retry_remote_interactive_read(|| {
        attempts += 1;
        let attempts = attempts;
        async move {
            if attempts < 3 {
                Err(anyhow::anyhow!(
                    "Hrana: `cursor error`: `error at step 0: (error code: TRANSACTION_TIMEOUT) `Transaction timed out``"
                ))
            } else {
                Ok(7_u8)
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(value, 7);
    assert_eq!(attempts, 3);
}

#[tokio::test]
async fn remote_interactive_read_does_not_retry_membership_errors() {
    let mut attempts = 0u32;
    let error = retry_remote_interactive_read(|| {
        attempts += 1;
        async { Err::<(), _>(EnrollmentChanged.into()) }
    })
    .await
    .expect_err("membership errors must not be retried");
    assert!(error.is::<EnrollmentChanged>());
    assert_eq!(attempts, 1);
}

#[test]
fn ensure_api_writes_allowed_fails_closed_on_query_only() {
    let tmp = tmp_db_path("api_write_probe_query_only");
    let _bot = Db::open(&tmp, 2).expect("bot migrate-open");
    let conn = Connection::open(&tmp).unwrap();
    conn.execute_batch("PRAGMA query_only=ON;").unwrap();
    let err = ensure_api_writes_allowed(&conn)
        .expect_err("query_only connection must fail the API write probe");
    let msg = err.to_string();
    assert!(msg.contains("cannot write"), "unexpected: {msg}");
    assert!(
        err.downcast_ref::<crate::db::RemoteTokenCannotWrite>()
            .is_some(),
        "write-probe denial must keep a typed non-retryable error, not only help text: {msg}"
    );
    assert!(
        !crate::db::is_startup_retryable(&err, true),
        "write-probe denial must not burn the remote retry window"
    );
    cleanup_db(&tmp);
}

#[test]
fn migrate_open_fences_only_when_bootstrap_is_incomplete() {
    let tmp = tmp_db_path("migrate_fence");
    let empty = Connection::open(&tmp).unwrap();
    assert!(
        migrate_open_fence(&empty).unwrap() == ApiBootstrapFence::Required,
        "an empty database must fence the API until the bot finishes bootstrap"
    );
    drop(empty);

    let bot = Db::open_with(DbOpenOptions {
        read_only: false,
        path: tmp.clone(),
        url: String::new(),
        token: String::new(),
        pool_size: 2,
        migrate: true,
        default_prefix: "!".into(),
        retention_days: 7,
    })
    .expect("bot migrate-open");
    bot.with_conn_sync(|conn| {
        assert!(
            migrate_open_fence(conn)? == ApiBootstrapFence::PreserveReady,
            "a finished bootstrap must not hide readiness on reconnect"
        );
        Ok(())
    })
    .unwrap();

    Db::open_with(DbOpenOptions {
        read_only: false,
        path: tmp.clone(),
        url: String::new(),
        token: String::new(),
        pool_size: 2,
        migrate: false,
        default_prefix: "!".into(),
        retention_days: 7,
    })
    .expect("API must open while the bot reconnects a ready database");

    bot.with_conn_sync(|conn| {
        clear_bootstrap_complete(conn)?;
        assert!(
            migrate_open_fence(conn)? == ApiBootstrapFence::Required,
            "a missing marker must fence the API during a real bootstrap"
        );
        Ok(())
    })
    .unwrap();
    let err = Db::open_with(DbOpenOptions {
        read_only: false,
        path: tmp.clone(),
        url: String::new(),
        token: String::new(),
        pool_size: 2,
        migrate: false,
        default_prefix: "!".into(),
        retention_days: 7,
    })
    .map(|_| ())
    .expect_err("API must wait while bootstrap is incomplete");
    assert!(crate::db::is_schema_not_ready(&err), "unexpected: {err:#}");
    cleanup_db(&tmp);
}

#[test]
fn delete_badword_rejects_other_guild_idor() {
    let tmp = tmp_db_path("badword_idor");
    let db = Db::open(&tmp, 2).unwrap();
    let id_a = tokio_test_block_on(crate::db::add_badword(&db, 11, "spam", None)).unwrap();
    let id_b = tokio_test_block_on(crate::db::add_badword(&db, 22, "scam", None)).unwrap();
    let err = tokio_test_block_on(crate::db::delete_badword(&db, id_a, 22))
        .expect_err("cross-guild delete should fail");
    assert!(err.to_string().contains("not found"), "unexpected: {err:#}");
    assert!(
        !err.to_string().contains("for this guild"),
        "must not leak guild-scope detail: {err:#}"
    );
    tokio_test_block_on(crate::db::delete_badword(&db, id_b, 22)).unwrap();
    // Global rows only delete when the exact GLOBAL_SCOPE is passed.
    let id_g =
        tokio_test_block_on(crate::db::add_badword(&db, GLOBAL_SCOPE, "global", None)).unwrap();
    let err = tokio_test_block_on(crate::db::delete_badword(&db, id_g, 11))
        .expect_err("guild context must not delete global via exact match");
    assert!(err.to_string().contains("not found"), "unexpected: {err:#}");
    assert!(
        !err.to_string().contains("for this guild"),
        "must not leak guild-scope detail: {err:#}"
    );
    tokio_test_block_on(crate::db::delete_badword(&db, id_g, GLOBAL_SCOPE)).unwrap();
    cleanup_db(&tmp);
}

#[test]
fn add_badword_rejects_pathological_pattern() {
    let tmp = tmp_db_path("badword_patho");
    let db = Db::open(&tmp, 2).unwrap();
    let err = tokio_test_block_on(crate::db::add_badword(&db, 11, r"\w{100000}", None))
        .expect_err("pathological pattern must be rejected at persist");
    assert!(
        err.to_string().contains("invalid regex") || err.to_string().contains("size"),
        "unexpected: {err:#}"
    );
    let huge = "a".repeat(crate::normalize::USER_REGEX_MAX_PATTERN_BYTES + 1);
    let err = tokio_test_block_on(crate::db::add_badword(&db, 11, &huge, None))
        .expect_err("oversized pattern must be rejected");
    assert!(err.to_string().contains("too long"), "unexpected: {err:#}");
    cleanup_db(&tmp);
}

#[test]
fn copy_guild_config_skips_invalid_badwords() {
    let tmp = tmp_db_path("copy_badword");
    let db = Db::open(&tmp, 2).unwrap();
    tokio_test_block_on(crate::db::add_badword(&db, 11, "scam", None)).unwrap();
    // Legacy row inserted past the gate (raw SQL) — copy must not propagate it.
    tokio_test_block_on(db.with_conn(|conn| {
        conn.execute_bounded(
            "INSERT INTO badwords (guild_id, pattern, note) VALUES (11, ?1, NULL)",
            params![r"\w{100000}"],
            64 * 1024 * 1024,
        )?;
        Ok(())
    }))
    .unwrap();
    let result = tokio_test_block_on(crate::db::copy_guild_config(
        &db,
        11,
        22,
        vec!["badwords".into()],
    ))
    .unwrap();
    assert_eq!(result.copied, vec!["badwords"]);
    assert_eq!(
        result.skipped_badwords, 1,
        "pathological pattern must be counted"
    );
    let words = tokio_test_block_on(crate::db::list_badwords(&db, 22)).unwrap();
    assert_eq!(words.len(), 1, "only valid pattern should copy: {words:?}");
    assert_eq!(words[0].pattern, "scam");
    let view = words[0].with_status();
    assert!(view.valid);
    cleanup_db(&tmp);
}

#[test]
fn copy_badwords_refuses_all_invalid_and_preserves_destination() {
    // Root-cause regression: DELETE-then-filter wiped dest when source had
    // only unenforceable patterns.
    let tmp = tmp_db_path("copy_wipe");
    let db = Db::open(&tmp, 2).unwrap();
    tokio_test_block_on(crate::db::add_badword(&db, 22, "keep-me", None)).unwrap();
    tokio_test_block_on(db.with_conn(|conn| {
        conn.execute_bounded(
            "INSERT INTO badwords (guild_id, pattern, note) VALUES (11, ?1, NULL)",
            params![r"\w{100000}"],
            64 * 1024 * 1024,
        )?;
        conn.execute_bounded(
            "INSERT INTO badwords (guild_id, pattern, note) VALUES (11, ?1, NULL)",
            params!["a".repeat(crate::normalize::USER_REGEX_MAX_PATTERN_BYTES + 1)],
            64 * 1024 * 1024,
        )?;
        Ok(())
    }))
    .unwrap();

    let err = tokio_test_block_on(crate::db::copy_guild_config(
        &db,
        11,
        22,
        vec!["badwords".into()],
    ))
    .expect_err("all-invalid source must refuse copy");
    assert!(
        err.to_string().contains("refused")
            || err.to_string().contains("destination left unchanged"),
        "unexpected: {err:#}"
    );

    let dest = tokio_test_block_on(crate::db::list_badwords(&db, 22)).unwrap();
    assert_eq!(dest.len(), 1, "destination must be preserved: {dest:?}");
    assert_eq!(dest[0].pattern, "keep-me");
    cleanup_db(&tmp);
}

#[test]
fn copy_badwords_empty_source_clears_destination() {
    // Intentional empty replace — source has zero rows, dest should clear.
    let tmp = tmp_db_path("copy_empty");
    let db = Db::open(&tmp, 2).unwrap();
    tokio_test_block_on(crate::db::add_badword(&db, 22, "old", None)).unwrap();
    let result = tokio_test_block_on(crate::db::copy_guild_config(
        &db,
        11,
        22,
        vec!["badwords".into()],
    ))
    .unwrap();
    assert_eq!(result.copied, vec!["badwords"]);
    assert_eq!(result.skipped_badwords, 0);
    let dest = tokio_test_block_on(crate::db::list_badwords(&db, 22)).unwrap();
    assert!(dest.is_empty(), "empty source must clear dest: {dest:?}");
    cleanup_db(&tmp);
}

#[test]
fn copy_all_rolls_back_when_badwords_refuse() {
    // Atomic transaction: refused badwords must not leave partial section writes.
    let tmp = tmp_db_path("copy_atomic");
    let db = Db::open(&tmp, 2).unwrap();
    let settings = GuildSettings {
        prefix: "!src".into(),
        ..Default::default()
    };
    tokio_test_block_on(crate::db::upsert_settings(&db, 11, &settings)).unwrap();
    tokio_test_block_on(crate::db::add_badword(&db, 22, "keep", None)).unwrap();
    tokio_test_block_on(db.with_conn(|conn| {
        conn.execute_bounded(
            "INSERT INTO badwords (guild_id, pattern, note) VALUES (11, ?1, NULL)",
            params![r"\w{100000}"],
            64 * 1024 * 1024,
        )?;
        Ok(())
    }))
    .unwrap();

    let err = tokio_test_block_on(crate::db::copy_guild_config(
        &db,
        11,
        22,
        vec!["all".into()],
    ))
    .expect_err("all-invalid badwords must refuse entire copy");
    assert!(err.to_string().contains("refused"), "unexpected: {err:#}");

    let dest_settings = tokio_test_block_on(crate::db::get_settings(&db, 22)).unwrap();
    assert_ne!(
        dest_settings.prefix, "!src",
        "settings must roll back when badwords refuse"
    );
    let dest = tokio_test_block_on(crate::db::list_badwords(&db, 22)).unwrap();
    assert_eq!(dest[0].pattern, "keep");
    cleanup_db(&tmp);
}

#[test]
fn guild_stats_are_scoped_not_global() {
    let tmp = tmp_db_path("guild_stats");
    let db = Db::open(&tmp, 2).unwrap();
    let g1 = 111i64;
    let g2 = 222i64;
    tokio_test_block_on(crate::db::add_warn(&db, g1, 1, 9, "spam")).unwrap();
    tokio_test_block_on(crate::db::add_warn(&db, g2, 3, 9, "spam")).unwrap();
    tokio_test_block_on(crate::db::add_warn(&db, g2, 4, 9, "spam")).unwrap();
    tokio_test_block_on(crate::db::record_ban(&db, g2, 4, Some(9), "spam")).unwrap();
    // No historical member/message tables are needed for guild stats.
    db.with_conn_sync(|conn| {
        conn.execute_batch_bounded(
            "DROP TABLE IF EXISTS messages; DROP TABLE IF EXISTS members;",
            64 * 1024 * 1024,
        )?;
        Ok(())
    })
    .unwrap();
    let s1 = tokio_test_block_on(crate::db::guild_stats(&db, g1)).unwrap();
    let s2 = tokio_test_block_on(crate::db::guild_stats(&db, g2)).unwrap();
    assert_eq!(s1.warns, 1);
    assert_eq!(s2.warns, 2);
    assert_eq!(s1.bans, 0);
    assert_eq!(s2.bans, 1);
    let wire = serde_json::to_value(s1).unwrap();
    assert!(wire.get("messages").is_none());
    assert!(wire.get("members").is_none());
    cleanup_db(&tmp);
}

#[test]
fn moderation_stats_exclude_routine_and_unclassified_history() {
    let tmp = tmp_db_path("moderation_stats_history");
    let db = Db::open(&tmp, 2).unwrap();
    let baseline = tokio_test_block_on(get_config_version(&db)).unwrap();
    let routine = [
        ("system", serde_json::json!({})),
        ("message_edit", serde_json::json!({})),
        ("message_delete", serde_json::json!({})),
        ("automod", serde_json::json!({"action":"log"})),
        ("automod", serde_json::json!({"action":"delete"})),
        (
            "automod",
            serde_json::json!({"action":"ban", "dry_run":true}),
        ),
        (
            "plan_executed",
            serde_json::json!({"command":"old", "steps":1}),
        ),
        ("plan_executed", serde_json::json!({"moderation":false})),
        ("plan_executed", serde_json::json!({"moderation":"true"})),
    ];
    for (event, data) in &routine {
        tokio_test_block_on(insert_event(&db, 11, event, None, None, data)).unwrap();
    }
    // Transitional rows can contain malformed JSON; they must not break stats.
    db.with_conn_sync(|conn| {
        conn.execute_batch_bounded(
            "INSERT INTO events (guild_id,event_type,data,created_at)
             VALUES (11,'automod','invalid',''), (11,'plan_executed',NULL,'');",
            64 * 1024 * 1024,
        )?;
        Ok(())
    })
    .unwrap();
    assert_eq!(tokio_test_block_on(guild_stats(&db, 11)).unwrap().events, 0);
    let retained = [
        ("mod_action", serde_json::json!({"action":"warn"})),
        ("timeout_add", serde_json::json!({})),
        ("timeout_remove", serde_json::json!({})),
        ("member_ban", serde_json::json!({})),
        ("member_unban", serde_json::json!({})),
        ("member_kick", serde_json::json!({})),
        ("automod", serde_json::json!({"action":"warn"})),
        (
            "automod",
            serde_json::json!({"action":"timeout", "dry_run":false}),
        ),
        ("automod", serde_json::json!({"action":"kick"})),
        ("automod", serde_json::json!({"action":"ban"})),
        (
            "plan_executed",
            serde_json::json!({"command":"new", "steps":1, "moderation":true}),
        ),
    ];
    for guild in [11, 22] {
        for (event, data) in &retained {
            tokio_test_block_on(insert_event(&db, guild, event, None, None, data)).unwrap();
        }
    }
    assert_eq!(
        tokio_test_block_on(guild_stats(&db, 11)).unwrap().events,
        retained.len() as i64
    );
    assert_eq!(
        tokio_test_block_on(guild_stats(&db, 22)).unwrap().events,
        retained.len() as i64
    );
    // Counting does not erase or hide the ambiguous/routine legacy audit rows.
    assert_eq!(
        tokio_test_block_on(query_events(&db, 11, None, None, 200))
            .unwrap()
            .len(),
        routine.len() + 2 + retained.len()
    );
    assert_eq!(
        tokio_test_block_on(get_config_version(&db)).unwrap(),
        baseline
    );
    cleanup_db(&tmp);
}

#[test]
fn dual_process_local_share_config_version() {
    // Bot migrates; API opens migrate=false; writer bump visible to both.
    let tmp = tmp_db_path("dual");
    let bot = Db::open_with(DbOpenOptions {
        read_only: false,
        path: tmp.clone(),
        url: String::new(),
        token: String::new(),
        pool_size: 2,
        migrate: true,
        default_prefix: "!".into(),
        retention_days: 7,
    })
    .unwrap();
    let api = Db::open_with(DbOpenOptions {
        read_only: false,
        path: tmp.clone(),
        url: String::new(),
        token: String::new(),
        pool_size: 2,
        migrate: false,
        default_prefix: "!".into(),
        retention_days: 7,
    })
    .unwrap();
    let baseline = tokio_test_block_on(crate::db::get_config_version(&bot)).unwrap();
    tokio_test_block_on(crate::db::upsert_settings(
        &api,
        42,
        &GuildSettings::default(),
    ))
    .unwrap();
    assert_eq!(
        tokio_test_block_on(crate::db::get_config_version(&bot)).unwrap(),
        baseline + 1
    );
    assert_eq!(
        tokio_test_block_on(crate::db::get_config_version(&api)).unwrap(),
        baseline + 1
    );
    cleanup_db(&tmp);
}

#[test]
fn completed_core_opens_for_inspection_and_reclaim_above_scaled_growth_stop() {
    let path = tmp_db_path("pressure_reconnect");
    let bot_options = DbOpenOptions {
        read_only: false,
        path: path.clone(),
        url: String::new(),
        token: String::new(),
        pool_size: 2,
        migrate: true,
        default_prefix: "!".into(),
        retention_days: 7,
    };
    let initialized = Db::open_with(bot_options.clone()).unwrap();
    initialized.with_conn_sync(|conn| {
        conn.execute_rows(
            "INSERT INTO warns(guild_id,user_id,moderator_id,reason,created_at) VALUES(42,9,3,'pressure','2026-01-01')",
            (), 1,
        )?;
        conn.execute_rows("INSERT INTO rules(guild_id,rule_id,data) VALUES(42,'pressure','{}')", (), 1)?;
        conn.execute_rows("INSERT INTO rules(guild_id,rule_id,data) VALUES(42,'pressure-delete','{}')", (), 1)?;
        conn.execute_rows("INSERT INTO commands(guild_id,name,data) VALUES(42,'pressure','{}')", (), 1)?;
        conn.execute_rows("INSERT INTO guild_settings(guild_id,settings) VALUES(42,'{}')", (), 1)?;
        conn.execute_rows("INSERT INTO badwords(id,guild_id,pattern) VALUES(5,42,'pressure')", (), 1)?;
        Ok(())
    }).unwrap();
    let allocation = initialized
        .with_conn_sync(|conn| crate::capacity::allocated_bytes(conn))
        .unwrap();
    drop(initialized);

    crate::db_compat::with_test_default_capacity_limits(
        allocation - 4096,
        allocation + 80 * 1024 * 1024,
        || {
            let bot = Db::open_with(bot_options.clone()).expect("completed bot reconnect");
            assert!(bot.capacity_runtime_status().startup_deferred);
            let api = Db::open_with(DbOpenOptions {
                read_only: false,
                migrate: false,
                ..bot_options.clone()
            })
            .expect("API inspection reconnect");
            assert!(!api.capacity_runtime_status().startup_deferred);
            assert_eq!(api.read_terminal_defaults().unwrap().prefix, "!");
            let ordinary = api.with_conn_sync(|conn| {
                conn.execute_rows("INSERT INTO warns(guild_id,user_id,moderator_id,created_at) VALUES(42,10,3,'2026-01-01')", (), 1)?;
                Ok(())
            });
            assert!(
                ordinary
                    .unwrap_err()
                    .to_string()
                    .contains("capacity budget exhausted")
            );
            assert_eq!(tokio_test_block_on(clear_warns(&bot, 42, 9)).unwrap(), 1);
            assert_eq!(tokio_test_block_on(clear_warns(&bot, 42, 9)).unwrap(), 0);
            tokio_test_block_on(delete_rule(&bot, 42, "pressure-delete")).unwrap();
            tokio_test_block_on(delete_badword(&bot, 5, 42)).unwrap();
            let before = tokio_test_block_on(get_primary_versions(&bot)).unwrap();
            assert!(tokio_test_block_on(wipe_departed_directory_guild_data(&bot, 42)).unwrap());
            let after = tokio_test_block_on(get_primary_versions(&bot)).unwrap();
            assert_eq!(after.config, before.config + 1);
            assert_eq!(after.slash, before.slash + 1);
        },
    );
    cleanup_db(&path);
}

#[test]
fn known_bad_image_removal_uses_reclaim_above_scaled_growth_stop() {
    let path = tmp_db_path("known_bad_pressure");
    let bot_options = DbOpenOptions {
        read_only: false,
        path: path.clone(),
        url: String::new(),
        token: String::new(),
        pool_size: 2,
        migrate: true,
        default_prefix: "!".into(),
        retention_days: 7,
    };
    let initialized = Db::open_with(bot_options.clone()).unwrap();
    let hash = "ab".repeat(32);
    let other_hash = "cd".repeat(32);
    let absent_hash = "ef".repeat(32);
    tokio_test_block_on(async {
        let enrollment = enroll_guild(&initialized, 42, 100).await.unwrap().unwrap();
        let scope = ConfigurationScope::Guild(enrollment);
        let write =
            ConfigurationWriteScope::new(scope.clone(), scope).expect("configuration write scope");
        add_enrolled_known_bad_image(&initialized, write.clone(), &hash, None)
            .await
            .unwrap();
        initialized
            .with_conn(|conn| {
                conn.execute_rows(
                    "INSERT INTO known_bad_images (guild_id, hash, added_at, added_via, actor, note)
                     VALUES (99, ?1, '2026-01-01T00:00:00Z', 'webui', 'unknown', NULL)",
                    params![other_hash],
                    1,
                )?;
                Ok(())
            })
            .await
            .unwrap();
    });
    let allocation = initialized
        .with_conn_sync(|conn| crate::capacity::allocated_bytes(conn))
        .unwrap();
    drop(initialized);

    crate::db_compat::with_test_default_capacity_limits(
        allocation - 4096,
        allocation + 80 * 1024 * 1024,
        || {
            let bot = Db::open_with(bot_options.clone()).expect("known-bad pressure reconnect");
            assert!(bot.capacity_runtime_status().startup_deferred);
            let ordinary = bot.with_conn_sync(|conn| {
                conn.execute_rows(
                    "INSERT INTO warns(guild_id,user_id,moderator_id,created_at) VALUES(42,10,3,'2026-01-01')",
                    (),
                    1,
                )?;
                Ok(())
            });
            assert!(
                ordinary
                    .unwrap_err()
                    .to_string()
                    .contains("capacity budget exhausted")
            );
            let enrollment = tokio_test_block_on(guild_enrollment(&bot, 42))
                .unwrap()
                .unwrap();
            let scope = ConfigurationScope::Guild(enrollment);
            let write = ConfigurationWriteScope::new(scope.clone(), scope)
                .expect("configuration write scope");
            assert!(
                tokio_test_block_on(add_enrolled_known_bad_image(
                    &bot,
                    write.clone(),
                    &absent_hash,
                    None,
                ))
                .unwrap_err()
                .to_string()
                .contains("capacity budget exhausted")
            );
            let before = tokio_test_block_on(get_primary_versions(&bot)).unwrap();
            assert!(
                tokio_test_block_on(remove_enrolled_known_bad_image(&bot, write.clone(), &hash))
                    .unwrap()
            );
            assert!(
                tokio_test_block_on(load_config_parts(&bot, 42))
                    .unwrap()
                    .known_bad_images
                    .is_empty()
            );
            let after_remove = tokio_test_block_on(get_primary_versions(&bot)).unwrap();
            assert_eq!(after_remove.config, before.config + 1);
            assert!(
                !tokio_test_block_on(remove_enrolled_known_bad_image(&bot, write.clone(), &hash))
                    .unwrap()
            );
            let after_repeat = tokio_test_block_on(get_primary_versions(&bot)).unwrap();
            assert_eq!(after_repeat.config, after_remove.config);
            assert!(
                !tokio_test_block_on(remove_enrolled_known_bad_image(
                    &bot,
                    write.clone(),
                    &absent_hash
                ))
                .unwrap()
            );
            let after_absent = tokio_test_block_on(get_primary_versions(&bot)).unwrap();
            assert_eq!(after_absent.config, after_repeat.config);
            assert!(
                tokio_test_block_on(remove_enrolled_known_bad_image(&bot, write, "not-a-digest"))
                    .is_err()
            );
            let after_invalid = tokio_test_block_on(get_primary_versions(&bot)).unwrap();
            assert_eq!(after_invalid.config, after_absent.config);
            assert!(tokio_test_block_on(wipe_departed_directory_guild_data(&bot, 99)).unwrap());
            let rows_on_inactive = tokio_test_block_on(bot.with_conn(|conn| {
                let count: i64 = conn.query_row(
                    "SELECT count(*) FROM known_bad_images WHERE guild_id=99",
                    (),
                    |r| Ok(r.get(0)?),
                )?;
                Ok(count)
            }))
            .unwrap();
            assert_eq!(rows_on_inactive, 0);
        },
    );
    cleanup_db(&path);
}

#[test]
fn config_parts_loads_effective_rules() {
    let tmp = tmp_db_path("config_parts_effective_rules");
    let db = Db::open(&tmp, 2).unwrap();
    db.with_conn_sync(|_| Ok(())).unwrap();
    // rule id keys must exist and match RULE_IDS
    let ids: Vec<String> = db
        .with_conn_sync(|conn| {
            let mut stmt =
                conn.prepare("SELECT rule_id FROM rules WHERE guild_id = 0 ORDER BY rule_id")?;
            let rows = stmt.query_map((), |r| Ok(r.get::<String>(0)?))?;
            let mut v = Vec::new();
            for r in rows {
                v.push(r?);
            }
            Ok(v)
        })
        .unwrap();
    let mut expected: Vec<String> = crate::types::RULE_IDS
        .iter()
        .map(|s| s.to_string())
        .collect();
    let mut got = ids;
    got.sort();
    expected.sort();
    assert_eq!(got, expected);
    cleanup_db(&tmp);
}

#[test]
fn copying_a_configured_onboarding_trap_requires_a_destination_role() {
    let tmp = tmp_db_path("copy_onboarding_trap");
    let db = Db::open(&tmp, 2).unwrap();
    let id = crate::onboarding_trap::RULE_ID;
    tokio_test_block_on(async {
        let mut rule = get_rule(&db, 0, id).await.unwrap().unwrap();
        rule.enabled = true;
        rule.dry_run = false;
        rule.params["role_id"] = serde_json::json!("30");
        rule.params["remove_role_ids"] = serde_json::json!(["31"]);
        upsert_rule(&db, 10, id, &rule).await.unwrap();
        copy_guild_config(&db, 10, 20, vec!["rules".into()])
            .await
            .unwrap();
        let copied = get_rule(&db, 20, id).await.unwrap().unwrap();
        assert!(!copied.enabled);
        assert_eq!(
            copied.params,
            serde_json::json!({"role_id": null, "join_window_minutes": 30})
        );
        assert_eq!(get_rule(&db, 10, id).await.unwrap(), Some(rule));
    });
    drop(db);
    cleanup_db(&tmp);
}

#[test]
fn slash_registry_version_bumps_only_on_command_writes() {
    let tmp = tmp_db_path("slashver");
    let db = Db::open(&tmp, 2).unwrap();
    let s0 = tokio_test_block_on(crate::db::get_slash_registry_version(&db)).unwrap();
    assert!(
        s0 > 0,
        "initial command seed publishes its registry version"
    );

    tokio_test_block_on(crate::db::upsert_settings(
        &db,
        1,
        &GuildSettings::default(),
    ))
    .unwrap();
    assert_eq!(
        tokio_test_block_on(crate::db::get_slash_registry_version(&db)).unwrap(),
        s0,
        "settings must not bump slash_registry_version"
    );

    let cmd = crate::defaults::custom_command_fixture("slashpressure");
    tokio_test_block_on(crate::db::upsert_command(&db, 1, "slashpressure", &cmd)).unwrap();
    assert_eq!(
        tokio_test_block_on(crate::db::get_slash_registry_version(&db)).unwrap(),
        s0 + 1,
        "command upsert must bump slash_registry_version"
    );
    assert!(
        tokio_test_block_on(crate::db::get_config_version(&db)).unwrap() >= 2,
        "command upsert still bumps config_version"
    );
    let (loaded_version, _loaded_revision, loaded_commands) =
        tokio_test_block_on(crate::db::load_slash_commands_with_version(&db, 1)).unwrap();
    assert_eq!(loaded_version, s0 + 1);
    assert_eq!(
        loaded_commands.get(&cmd.name).map(|loaded| &loaded.name),
        Some(&cmd.name)
    );

    tokio_test_block_on(crate::db::delete_command(&db, 1, &cmd.name)).unwrap();
    assert_eq!(
        tokio_test_block_on(crate::db::get_slash_registry_version(&db)).unwrap(),
        s0 + 2
    );
    cleanup_db(&tmp);
}

#[test]
fn event_row_snowflakes_serialize_as_strings() {
    let row = EventRow {
        id: 1,
        guild_id: 9007199254740993,
        event_type: "kick".into(),
        user_id: Some(9007199254740994),
        actor_id: None,
        data: None,
        created_at: "t".into(),
    };
    let v = serde_json::to_value(&row).unwrap();
    assert_eq!(v["guild_id"], "9007199254740993");
    assert_eq!(v["user_id"], "9007199254740994");
    assert!(v["actor_id"].is_null());
}

#[test]
fn insert_event_query_events_roundtrips_data_snowflakes_as_strings() {
    let tmp = tmp_db_path("event_data_sf");
    let db = Db::open(&tmp, 2).unwrap();
    let safe = (1i64 << 53) - 1;
    for (index, id) in [1, safe - 1, safe, safe + 1, safe + 2, i64::MAX]
        .into_iter()
        .enumerate()
    {
        let guild = 11 + index as i64;
        let nested = id as u64 + 1;
        tokio_test_block_on(crate::db::insert_event(
            &db,
            guild,
            "message_delete",
            Some(id),
            None,
            &serde_json::json!({"channel_id": id, "message_id": 99, "nested": {"id": nested}}),
        ))
        .unwrap();
        let rows =
            tokio_test_block_on(crate::db::query_events(&db, guild, None, None, 10)).unwrap();
        assert_eq!(rows.len(), 1);
        let data: serde_json::Value =
            serde_json::from_str(rows[0].data.as_deref().unwrap()).unwrap();
        for (actual, value) in [
            (&data["channel_id"], id as u64),
            (&data["nested"]["id"], nested),
        ] {
            let expected = if value <= safe as u64 {
                serde_json::json!(value)
            } else {
                serde_json::json!(value.to_string())
            };
            assert_eq!(actual, &expected);
        }
        assert_eq!(data["message_id"], 99);
        let wire = serde_json::to_value(&rows[0]).unwrap();
        assert_eq!(wire["user_id"], id.to_string());
    }
    cleanup_db(&tmp);
}

#[test]
fn query_events_heals_legacy_numeric_data_blobs() {
    let tmp = tmp_db_path("event_legacy");
    let db = Db::open(&tmp, 2).unwrap();
    let snow = 9007199254740993i64;
    // Simulate a pre-fix row that stored snowflakes as JSON numbers.
    tokio_test_block_on(db.with_conn(move |conn| {
        conn.execute_bounded(
            "INSERT INTO events (guild_id, event_type, user_id, actor_id, data, created_at)
             VALUES (1, 'message_edit', NULL, NULL, ?1, 't')",
            params![format!(r#"{{"channel_id":{snow},"message_id":1}}"#)],
            64 * 1024 * 1024,
        )?;
        Ok(())
    }))
    .unwrap();
    let rows = tokio_test_block_on(crate::db::query_events(&db, 1, None, None, 10)).unwrap();
    let data: serde_json::Value = serde_json::from_str(rows[0].data.as_deref().unwrap()).unwrap();
    assert_eq!(data["channel_id"], "9007199254740993");
    assert_eq!(data["message_id"], 1);
    cleanup_db(&tmp);
}

#[test]
fn guild_without_settings_row_inherits_global() {
    let tmp = tmp_db_path("settings_inherit");
    let db = Db::open(&tmp, 2).unwrap();
    let guild = 4242i64;
    // No guild_settings row — global prefix must apply.
    tokio_test_block_on(crate::db::patch_settings(
        &db,
        GLOBAL_SCOPE,
        Some(Some("?".into())),
        None,
        None,
    ))
    .unwrap();
    let effective = tokio_test_block_on(crate::db::get_settings(&db, guild)).unwrap();
    assert_eq!(effective.prefix, "?");
    assert!(
        tokio_test_block_on(crate::db::get_settings_override(&db, guild))
            .unwrap()
            .is_none()
    );
    cleanup_db(&tmp);
}

#[test]
fn patch_settings_only_overrides_changed_fields() {
    let tmp = tmp_db_path("settings_patch");
    let db = Db::open(&tmp, 2).unwrap();
    let guild = 77i64;
    tokio_test_block_on(crate::db::patch_settings(
        &db,
        GLOBAL_SCOPE,
        Some(Some("g".into())),
        Some(Some("GlobalBot".into())),
        Some(Some(14)),
    ))
    .unwrap();
    // Guild sets only prefix; nickname/retention stay inherited.
    tokio_test_block_on(crate::db::patch_settings(
        &db,
        guild,
        Some(Some("p".into())),
        None,
        None,
    ))
    .unwrap();
    let ov = tokio_test_block_on(crate::db::get_settings_override(&db, guild))
        .unwrap()
        .expect("guild override row");
    assert_eq!(ov.prefix.as_deref(), Some("p"));
    assert!(ov.bot_name.is_none());
    assert!(ov.retention_days.is_none());
    let effective = tokio_test_block_on(crate::db::get_settings(&db, guild)).unwrap();
    assert_eq!(effective.prefix, "p");
    assert_eq!(effective.bot_name, "");
    assert_eq!(effective.retention_days, 14);

    // Saving a value equal to the parent clears that override field.
    tokio_test_block_on(crate::db::patch_settings(
        &db,
        guild,
        Some(Some("g".into())),
        None,
        None,
    ))
    .unwrap();
    assert!(
        tokio_test_block_on(crate::db::get_settings_override(&db, guild))
            .unwrap()
            .is_none(),
        "override row must be deleted when empty"
    );
    cleanup_db(&tmp);
}

#[test]
fn patch_settings_null_clears_field_override() {
    let tmp = tmp_db_path("settings_clear_field");
    let db = Db::open(&tmp, 2).unwrap();
    let guild = 88i64;
    tokio_test_block_on(crate::db::patch_settings(
        &db,
        GLOBAL_SCOPE,
        None,
        None,
        Some(Some(30)),
    ))
    .unwrap();
    tokio_test_block_on(crate::db::patch_settings(
        &db,
        guild,
        None,
        None,
        Some(Some(14)),
    ))
    .unwrap();
    assert_eq!(
        tokio_test_block_on(crate::db::get_settings(&db, guild))
            .unwrap()
            .retention_days,
        14
    );
    tokio_test_block_on(crate::db::patch_settings(
        &db,
        guild,
        None,
        None,
        Some(None),
    ))
    .unwrap();
    assert_eq!(
        tokio_test_block_on(crate::db::get_settings_override(&db, guild))
            .unwrap()
            .and_then(|o| o.retention_days),
        None,
        "null patch must clear retention override"
    );
    assert_eq!(
        tokio_test_block_on(crate::db::get_settings(&db, guild))
            .unwrap()
            .retention_days,
        30,
        "must inherit global retention after clear"
    );
    cleanup_db(&tmp);
}

#[test]
fn heal_normalizes_legacy_blobs_and_preserves_intentional_overrides() {
    let tmp = tmp_db_path("settings_heal");
    // Pre-fix DB shapes:
    // - guild 99: ambiguous full hardcoded-default blob (could be an
    //   ensure_guild seed or an intentional operator override)
    // - guild 88: intentional *partial* prefix override "!" (new durable shape)
    // - guild 77: old get_settings→upsert full effective blob with only
    //   retention intentionally different
    {
        let db = Db::open(&tmp, 2).unwrap();
        tokio_test_block_on(crate::db::patch_settings(
            &db,
            GLOBAL_SCOPE,
            Some(Some("?".into())),
            Some(Some(String::new())),
            Some(Some(7)),
        ))
        .unwrap();
        tokio_test_block_on(db.with_conn(|conn| {
            conn.execute_bounded(
                "INSERT INTO guild_settings (guild_id, settings) VALUES (99, ?1)",
                params![serde_json::to_string(&GuildSettings::default())?],
                64 * 1024 * 1024,
            )?;
            // Partial override — the durable intentional shape.
            conn.execute_bounded(
                "INSERT INTO guild_settings (guild_id, settings) VALUES (88, ?1)",
                params![serde_json::to_string(&GuildSettingsOverride {
                    prefix: Some("!".into()),
                    bot_name: None,
                    retention_days: None,
                })?],
                64 * 1024 * 1024,
            )?;
            conn.execute_bounded(
                "INSERT INTO guild_settings (guild_id, settings) VALUES (77, ?1)",
                params![serde_json::to_string(&GuildSettingsOverride {
                    prefix: Some("?".into()),
                    bot_name: Some(String::new()),
                    retention_days: Some(30),
                })?],
                64 * 1024 * 1024,
            )?;
            Ok(())
        }))
        .unwrap();
    }

    let db = Db::open(&tmp, 2).unwrap();
    // 99: legacy format has no provenance. Preserve the explicit values
    // instead of deleting a possible intentional operator override.
    let ov99 = tokio_test_block_on(crate::db::get_settings_override(&db, 99))
        .unwrap()
        .expect("ambiguous full default blob must be preserved");
    assert_eq!(ov99.prefix.as_deref(), Some("!"));
    assert!(ov99.bot_name.is_none());
    assert!(ov99.retention_days.is_none());
    assert_eq!(
        tokio_test_block_on(crate::db::get_settings(&db, 99))
            .unwrap()
            .prefix,
        "!"
    );

    // 88: intentional partial ! override preserved
    let ov88 = tokio_test_block_on(crate::db::get_settings_override(&db, 88))
        .unwrap()
        .expect("intentional ! override must survive");
    assert_eq!(ov88.prefix.as_deref(), Some("!"));
    assert!(ov88.bot_name.is_none());
    assert!(ov88.retention_days.is_none());

    // 77: only retention differs → partial override
    let ov77 = tokio_test_block_on(crate::db::get_settings_override(&db, 77))
        .unwrap()
        .expect("retention-only override");
    assert!(ov77.prefix.is_none());
    assert!(ov77.bot_name.is_none());
    assert_eq!(ov77.retention_days, Some(30));

    assert!(
        tokio_test_block_on(crate::db::get_config_version(&db)).unwrap() >= 1,
        "heal must bump config_version when rows change"
    );

    // Pure default blob when global also matches Default → delete.
    tokio_test_block_on(crate::db::patch_settings(
        &db,
        GLOBAL_SCOPE,
        Some(Some("!".into())),
        Some(Some(String::new())),
        Some(Some(7)),
    ))
    .unwrap();
    tokio_test_block_on(db.with_conn(|conn| {
        conn.execute_bounded(
            "INSERT INTO guild_settings (guild_id, settings) VALUES (66, ?1)",
            params![serde_json::to_string(&GuildSettings::default())?],
            64 * 1024 * 1024,
        )?;
        Ok(())
    }))
    .unwrap();
    drop(db);
    let db = Db::open(&tmp, 2).unwrap();
    assert!(
        tokio_test_block_on(crate::db::get_settings_override(&db, 66))
            .unwrap()
            .is_none(),
        "default blob equal to global must be removed"
    );
    cleanup_db(&tmp);
}

#[test]
fn heal_normalizes_global_and_clears_corrupt_rows() {
    let tmp = tmp_db_path("settings_heal_global");
    {
        let db = Db::open(&tmp, 2).unwrap();
        // Replace seed with a legacy full hardcoded-default global blob
        // (old writers pinned every field).
        tokio_test_block_on(db.with_conn(|conn| {
            conn.execute_bounded(
                "UPDATE guild_settings SET settings = ?1 WHERE guild_id = 0",
                params![serde_json::to_string(&GuildSettings::default())?],
                64 * 1024 * 1024,
            )?;
            conn.execute_bounded(
                "INSERT INTO guild_settings (guild_id, settings) VALUES (55, ?1)",
                params!["{not-json"],
                64 * 1024 * 1024,
            )?;
            Ok(())
        }))
        .unwrap();
    }

    let db = Db::open(&tmp, 2).unwrap();
    let global = tokio_test_block_on(crate::db::get_settings_override(&db, GLOBAL_SCOPE))
        .unwrap()
        .unwrap_or_default();
    assert!(
        global.is_empty(),
        "legacy full-default global blob must normalize to empty override"
    );
    assert!(
        tokio_test_block_on(crate::db::get_settings_override(&db, 55))
            .unwrap()
            .is_none(),
        "corrupt guild_settings JSON must be cleared"
    );
    // get_settings must succeed after corrupt-row clear.
    let effective = tokio_test_block_on(crate::db::get_settings(&db, 55)).unwrap();
    assert_eq!(effective.prefix, GuildSettings::default().prefix);
    cleanup_db(&tmp);
}

#[test]
fn seed_globals_writes_parent_relative_partial_override() {
    let tmp = tmp_db_path("settings_seed_partial");
    let db = Db::open_with(DbOpenOptions {
        read_only: false,
        path: tmp.clone(),
        url: String::new(),
        token: String::new(),
        pool_size: 2,
        migrate: true,
        default_prefix: "?".into(),
        retention_days: 7,
    })
    .unwrap();
    // Seed writes config-vs-hardcoded diffs, then heal normalizes the global
    // row against config terminal defaults — so a prefix that only mirrors
    // config ends up empty in storage and is provided by terminal defaults.
    let ov = tokio_test_block_on(crate::db::get_settings_override(&db, GLOBAL_SCOPE))
        .unwrap()
        .unwrap_or_default();
    assert!(
        ov.prefix.is_none(),
        "prefix equal to config terminal default must not stay pinned in global"
    );
    assert!(
        ov.bot_name.is_none(),
        "seed must not pin empty bot_name as an override"
    );
    assert!(
        ov.retention_days.is_none(),
        "seed retention equal to hardcoded default must be stripped"
    );
    assert_eq!(db.read_terminal_defaults().unwrap().prefix, "?");
    assert_eq!(
        tokio_test_block_on(crate::db::get_settings(&db, GLOBAL_SCOPE))
            .unwrap()
            .prefix,
        "?"
    );
    cleanup_db(&tmp);
}

#[test]
fn copy_refuses_all_invalid_badwords_before_writes() {
    let tmp = tmp_db_path("preflight_badwords");
    let db = Db::open(&tmp, 2).unwrap();
    // Legacy row past the add gate — same shape that refuses a live copy.
    tokio_test_block_on(db.with_conn(|conn| {
        conn.execute_bounded(
            "INSERT INTO badwords (guild_id, pattern, note) VALUES (11, ?1, NULL)",
            params![r"("],
            64 * 1024 * 1024,
        )?;
        Ok(())
    }))
    .unwrap();
    let err = tokio_test_block_on(crate::db::copy_guild_config(
        &db,
        11,
        22,
        vec!["settings".into(), "badwords".into()],
    ))
    .expect_err("copy transaction must refuse");
    assert!(err.to_string().contains("refused"), "unexpected: {err:#}");
    cleanup_db(&tmp);
}

#[test]
fn patch_settings_strips_legacy_materialized_fields() {
    let tmp = tmp_db_path("settings_patch_legacy");
    let db = Db::open(&tmp, 2).unwrap();
    tokio_test_block_on(crate::db::patch_settings(
        &db,
        GLOBAL_SCOPE,
        Some(Some("g".into())),
        Some(Some("GlobalBot".into())),
        Some(Some(14)),
    ))
    .unwrap();
    // Simulate old writer: full effective blob stored as guild row.
    tokio_test_block_on(db.with_conn(|conn| {
        conn.execute_bounded(
            "INSERT INTO guild_settings (guild_id, settings) VALUES (77, ?1)",
            params![serde_json::to_string(&GuildSettingsOverride {
                prefix: Some("g".into()),
                bot_name: None,
                retention_days: Some(14),
            })?],
            64 * 1024 * 1024,
        )?;
        Ok(())
    }))
    .unwrap();
    // Patch only retention — must clear inherited prefix/bot_name pins.
    tokio_test_block_on(crate::db::patch_settings(
        &db,
        77,
        None,
        None,
        Some(Some(30)),
    ))
    .unwrap();
    let ov = tokio_test_block_on(crate::db::get_settings_override(&db, 77))
        .unwrap()
        .unwrap();
    assert!(ov.prefix.is_none());
    assert!(ov.bot_name.is_none());
    assert_eq!(ov.retention_days, Some(30));
    cleanup_db(&tmp);
}

#[test]
fn copy_settings_copies_override_not_defaults() {
    let tmp = tmp_db_path("copy_settings_inherit");
    let db = Db::open(&tmp, 2).unwrap();
    tokio_test_block_on(crate::db::patch_settings(
        &db,
        GLOBAL_SCOPE,
        Some(Some("@@".into())),
        None,
        None,
    ))
    .unwrap();
    // Source has no override — dest override must be cleared / absent.
    tokio_test_block_on(crate::db::patch_settings(
        &db,
        22,
        Some(Some("old".into())),
        None,
        None,
    ))
    .unwrap();
    let result = tokio_test_block_on(crate::db::copy_guild_config(
        &db,
        11,
        22,
        vec!["settings".into()],
    ))
    .unwrap();
    assert_eq!(result.copied, vec!["settings"]);
    assert!(
        tokio_test_block_on(crate::db::get_settings_override(&db, 22))
            .unwrap()
            .is_none()
    );
    assert_eq!(
        tokio_test_block_on(crate::db::get_settings(&db, 22))
            .unwrap()
            .prefix,
        "@@"
    );

    // Source with an explicit override copies that override only.
    tokio_test_block_on(crate::db::patch_settings(
        &db,
        11,
        Some(Some("src".into())),
        None,
        None,
    ))
    .unwrap();
    let result = tokio_test_block_on(crate::db::copy_guild_config(
        &db,
        11,
        22,
        vec!["settings".into()],
    ))
    .unwrap();
    assert_eq!(result.copied, vec!["settings"]);
    let ov = tokio_test_block_on(crate::db::get_settings_override(&db, 22))
        .unwrap()
        .unwrap();
    assert_eq!(ov.prefix.as_deref(), Some("src"));
    assert!(ov.bot_name.is_none());

    // Write-path copy must preserve intentional hardcoded-default pins
    // (same contract as patch_settings), including hardcoded-default pins.
    let d = GuildSettings::default();
    tokio_test_block_on(crate::db::patch_settings(
        &db,
        GLOBAL_SCOPE,
        Some(Some("?".into())),
        Some(Some("GlobalBot".into())),
        Some(Some(30)),
    ))
    .unwrap();
    tokio_test_block_on(crate::db::patch_settings(
        &db,
        11,
        Some(Some(d.prefix.clone())),
        Some(Some(d.bot_name.clone())),
        Some(Some(d.retention_days)),
    ))
    .unwrap();
    let preview = tokio_test_block_on(crate::db::preview_settings_after_copy(&db, 11, 22)).unwrap();
    assert_eq!(preview.prefix, "!");
    assert_eq!(preview.bot_name, "");
    assert_eq!(preview.retention_days, 7);
    let result = tokio_test_block_on(crate::db::copy_guild_config(
        &db,
        11,
        22,
        vec!["settings".into()],
    ))
    .unwrap();
    assert_eq!(result.copied, vec!["settings"]);
    let ov = tokio_test_block_on(crate::db::get_settings_override(&db, 22))
        .unwrap()
        .expect("intentional hardcoded-default pin must copy");
    assert_eq!(ov.prefix.as_deref(), Some("!"));
    assert!(ov.bot_name.is_none());
    assert_eq!(ov.retention_days, Some(7));
    cleanup_db(&tmp);
}

fn sample_plan_command() -> CommandDef {
    use crate::types::{Behavior, PlanStep};

    CommandDef {
        name: "welcome".into(),
        aliases: vec![],
        category: "Custom".into(),
        description: "Greet the user and ping a staff role.".into(),
        usage: "!welcome".into(),
        enabled: false,
        permission: "everyone".into(),
        roles: vec![],
        grant_roles: vec![],
        channels: vec![],
        cooldown_secs: 30,
        behavior: Behavior::Plan {
            steps: vec![
                PlanStep::Reply {
                    template: "Hi {user}, welcome to **{guild}**!".into(),
                },
                PlanStep::React {
                    emoji: "👋".into()
                },
                PlanStep::Log {
                    event: "plan_executed".into(),
                    template: "`{actor}` ran `{command}`".into(),
                },
            ],
        },
        response: String::new(),
        log_event: String::new(),
        builtin_override: false,
    }
}

#[test]
fn copy_sections_remove_destination_only_overrides() {
    let tmp = tmp_db_path("copy_sections_replace");
    let db = Db::open(&tmp, 2).unwrap();

    // The source inherits every section from global defaults, while the
    // destination has local rows. A copy must clear those rows rather than
    // leave them silently winning effective resolution.
    let mut rule = crate::defaults::default_rules().into_iter().next().unwrap();
    let rule_id = crate::types::RULE_IDS[0];
    rule.enabled = false;
    tokio_test_block_on(crate::db::upsert_rule(&db, 22, rule_id, &rule)).unwrap();

    let command = sample_plan_command();
    tokio_test_block_on(crate::db::upsert_command(&db, 22, &command.name, &command)).unwrap();
    tokio_test_block_on(crate::db::upsert_template(
        &db,
        22,
        "member_join",
        "destination-only template",
    ))
    .unwrap();

    tokio_test_block_on(crate::db::copy_guild_config(
        &db,
        11,
        22,
        vec!["rules".into(), "commands".into(), "templates".into()],
    ))
    .unwrap();

    assert!(
        tokio_test_block_on(crate::db::get_rule(&db, 22, rule_id))
            .unwrap()
            .is_none()
    );
    assert!(
        tokio_test_block_on(crate::db::get_command_row(&db, 22, &command.name))
            .unwrap()
            .is_none()
    );
    assert!(
        tokio_test_block_on(crate::db::get_template_row(&db, 22, "member_join"))
            .unwrap()
            .is_none()
    );
    cleanup_db(&tmp);
}

#[test]
fn global_settings_never_persist_a_guild_nickname() {
    let tmp = tmp_db_path("global_settings_no_nickname");
    let db = Db::open(&tmp, 2).unwrap();

    // The shared write path enforces the invariant even when a caller does
    // not go through the Web API.
    tokio_test_block_on(crate::db::patch_settings(
        &db,
        GLOBAL_SCOPE,
        Some(Some("?".into())),
        Some(Some("not-global".into())),
        None,
    ))
    .unwrap();
    let global = tokio_test_block_on(crate::db::get_settings_override(&db, GLOBAL_SCOPE))
        .unwrap()
        .unwrap();
    assert_eq!(global.prefix.as_deref(), Some("?"));
    assert!(global.bot_name.is_none());

    // Copy uses the same invariant, so a per-guild nickname cannot regain
    // global scope through this alternate writer.
    tokio_test_block_on(crate::db::patch_settings(
        &db,
        11,
        None,
        Some(Some("guild-only".into())),
        None,
    ))
    .unwrap();
    tokio_test_block_on(crate::db::copy_guild_config(
        &db,
        11,
        GLOBAL_SCOPE,
        vec!["settings".into()],
    ))
    .unwrap();
    let global = tokio_test_block_on(crate::db::get_settings_override(&db, GLOBAL_SCOPE))
        .unwrap()
        .unwrap();
    assert!(global.bot_name.is_none());
    cleanup_db(&tmp);
}

#[test]
fn activity_events_accept_member_rejoin_in_core_log_channels() {
    let tmp = tmp_db_path("member_rejoin_log_channel");
    let db = Db::open(&tmp, 2).unwrap();
    tokio_test_block_on(crate::db::upsert_log_channel(
        &db,
        11,
        "member_rejoin",
        12_345,
    ))
    .unwrap();
    assert_eq!(
        tokio_test_block_on(crate::db::list_log_channels(&db, 11)).unwrap(),
        vec![("member_rejoin".into(), 12_345)]
    );
    cleanup_db(&tmp);
}

#[test]
fn copy_logchannels_skips_cross_guild() {
    let tmp = tmp_db_path("copy_logchannels_skip");
    let db = Db::open(&tmp, 2).unwrap();
    tokio_test_block_on(crate::db::upsert_log_channel(&db, 11, "member_join", 12345)).unwrap();
    let err = tokio_test_block_on(crate::db::copy_guild_config(
        &db,
        11,
        22,
        vec!["logchannels".into()],
    ))
    .expect_err("cross-guild logchannels must refuse");
    assert!(
        err.to_string().contains("server-specific"),
        "unexpected: {err:#}"
    );
    let dest = tokio_test_block_on(crate::db::list_log_channels(&db, 22)).unwrap();
    assert!(dest.is_empty());

    // "all" skips logchannels without failing other sections.
    let result = tokio_test_block_on(crate::db::copy_guild_config(
        &db,
        11,
        22,
        vec!["all".into()],
    ))
    .unwrap();
    assert!(result.skipped_logchannels);
    assert!(!result.copied.contains(&"logchannels"));
    let dest = tokio_test_block_on(crate::db::list_log_channels(&db, 22)).unwrap();
    assert!(dest.is_empty(), "must not copy foreign channel ids");

    // Same guild — logchannels is a no-op, not a false "copied".
    let result = tokio_test_block_on(crate::db::copy_guild_config(
        &db,
        11,
        11,
        vec!["logchannels".into()],
    ))
    .unwrap();
    assert!(
        !result.copied.contains(&"logchannels"),
        "same-guild logchannels must not report copied"
    );
    assert!(!result.skipped_logchannels);
    cleanup_db(&tmp);
}

#[test]
fn log_channels_require_positive_snowflakes() {
    let tmp = tmp_db_path("positive_log_channel");
    let db = Db::open(&tmp, 2).unwrap();
    let err =
        tokio_test_block_on(crate::db::upsert_log_channel(&db, 11, "member_join", -1)).unwrap_err();
    assert!(err.to_string().contains("positive Discord snowflake"));
    assert!(
        tokio_test_block_on(crate::db::list_log_channels(&db, 11))
            .unwrap()
            .is_empty()
    );
    cleanup_db(&tmp);
}

#[test]
fn api_open_leaves_healing_to_bot_authority() {
    let tmp = tmp_db_path("heal_api_open");
    {
        let db = Db::open(&tmp, 2).unwrap();
        tokio_test_block_on(db.with_conn(|conn| {
            conn.execute_bounded(
                "INSERT INTO guild_settings (guild_id, settings) VALUES (55, ?1)",
                params!["{not-json"],
                64 * 1024 * 1024,
            )?;
            Ok(())
        }))
        .unwrap();
    }

    let db = Db::open_with(DbOpenOptions {
        read_only: false,
        path: tmp.clone(),
        url: String::new(),
        token: String::new(),
        pool_size: 2,
        migrate: false,
        default_prefix: "!".into(),
        retention_days: 7,
    })
    .unwrap();
    let raw: String = db
        .with_conn_sync(|conn| {
            conn.query_row(
                "SELECT settings FROM guild_settings WHERE guild_id = 55",
                (),
                |row| Ok(row.get(0)?),
            )
        })
        .unwrap();
    assert_eq!(raw, "{not-json");
    cleanup_db(&tmp);
}

#[test]
fn patch_settings_pins_hardcoded_defaults_when_global_differs() {
    // Root cause lock: write-path must NOT clear ensure_guild-shaped values.
    // Intentional "match hardcoded defaults while global differs" must pin.
    let tmp = tmp_db_path("patch_pin_defaults");
    let db = Db::open(&tmp, 2).unwrap();
    tokio_test_block_on(crate::db::patch_settings(
        &db,
        GLOBAL_SCOPE,
        Some(Some("?".into())),
        Some(Some("GlobalBot".into())),
        Some(Some(30)),
    ))
    .unwrap();
    let d = GuildSettings::default();
    tokio_test_block_on(crate::db::patch_settings(
        &db,
        42,
        Some(Some(d.prefix.clone())),
        Some(Some(d.bot_name.clone())),
        Some(Some(d.retention_days)),
    ))
    .unwrap();
    let ov = tokio_test_block_on(crate::db::get_settings_override(&db, 42))
        .unwrap()
        .expect("intentional hardcoded-default override must survive write path");
    assert_eq!(ov.prefix.as_deref(), Some("!"));
    assert!(ov.bot_name.is_none());
    assert_eq!(ov.retention_days, Some(7));
    let effective = tokio_test_block_on(crate::db::get_settings(&db, 42)).unwrap();
    assert_eq!(effective.prefix, "!");
    assert_eq!(effective.bot_name, "");
    assert_eq!(effective.retention_days, 7);
    cleanup_db(&tmp);
}

#[test]
fn patch_settings_trims_prefix_whitespace() {
    let tmp = tmp_db_path("patch_prefix_trim");
    let db = Db::open(&tmp, 2).unwrap();
    let effective = tokio_test_block_on(crate::db::patch_settings(
        &db,
        7,
        Some(Some("  ?  ".into())),
        None,
        None,
    ))
    .unwrap();
    assert_eq!(effective.prefix, "?");
    let ov = tokio_test_block_on(crate::db::get_settings_override(&db, 7))
        .unwrap()
        .unwrap();
    assert_eq!(ov.prefix.as_deref(), Some("?"));
    let err = tokio_test_block_on(crate::db::patch_settings(
        &db,
        7,
        Some(Some("   ".into())),
        None,
        None,
    ))
    .unwrap_err();
    assert!(
        err.to_string().contains("prefix cannot be empty"),
        "whitespace-only prefix must be rejected: {err:#}"
    );
    cleanup_db(&tmp);
}

#[test]
fn terminal_defaults_come_from_durable_meta_not_process_config() {
    let tmp = tmp_db_path("terminal_defaults_meta");
    // Bot migrate-open writes meta terminal defaults from its config.
    {
        let db = Db::open_with(DbOpenOptions {
            read_only: false,
            path: tmp.clone(),
            url: String::new(),
            token: String::new(),
            pool_size: 2,
            migrate: true,
            default_prefix: "bot!".into(),
            retention_days: 21,
        })
        .unwrap();
        tokio_test_block_on(db.with_conn(|conn| {
            // Empty global override → effective falls through to terminal defaults.
            conn.execute_bounded(
                "UPDATE guild_settings SET settings = '{}' WHERE guild_id = 0",
                (),
                64 * 1024 * 1024,
            )?;
            Ok(())
        }))
        .unwrap();
        assert_eq!(db.read_terminal_defaults().unwrap().prefix, "bot!");
        assert_eq!(db.read_terminal_defaults().unwrap().retention_days, 21);
    }
    // API opens with *different* process config — must still use bot's meta.
    let api = Db::open_with(DbOpenOptions {
        read_only: false,
        path: tmp.clone(),
        url: String::new(),
        token: String::new(),
        pool_size: 2,
        migrate: false,
        default_prefix: "api!".into(),
        retention_days: 3,
    })
    .unwrap();
    assert_eq!(
        api.read_terminal_defaults().unwrap().prefix,
        "bot!",
        "API must not override durable terminal defaults from its own config"
    );
    assert_eq!(api.read_terminal_defaults().unwrap().retention_days, 21);
    let effective = tokio_test_block_on(crate::db::get_settings(&api, 99)).unwrap();
    assert_eq!(effective.prefix, "bot!");
    assert_eq!(effective.retention_days, 21);
    let parts = tokio_test_block_on(crate::db::load_config_parts(&api, 99)).unwrap();
    assert_eq!(parts.settings.prefix, "bot!");
    assert_eq!(parts.settings.retention_days, 21);
    cleanup_db(&tmp);
}

#[test]
fn runtime_read_ignores_corrupt_settings_and_bot_heals_atomically() {
    let tmp = tmp_db_path("runtime_corrupt_clear");
    let db = Db::open(&tmp, 2).unwrap();
    tokio_test_block_on(db.with_conn(|conn| {
        conn.execute_bounded(
            "INSERT INTO guild_settings (guild_id, settings) VALUES (44, ?1)",
            params!["{not-json"],
            64 * 1024 * 1024,
        )?;
        Ok(())
    }))
    .unwrap();
    // Runtime reads inherit safely without performing a multi-commit repair.
    let effective = tokio_test_block_on(crate::db::get_settings(&db, 44)).unwrap();
    assert_eq!(
        effective.prefix,
        db.read_terminal_defaults().unwrap().prefix
    );
    assert!(
        tokio_test_block_on(crate::db::get_settings_override(&db, 44))
            .unwrap()
            .is_none(),
        "corrupt row must not become an effective override"
    );
    let raw: String = db
        .with_conn_sync(|conn| {
            conn.query_row(
                "SELECT settings FROM guild_settings WHERE guild_id = 44",
                (),
                |row| Ok(row.get(0)?),
            )
        })
        .unwrap();
    assert_eq!(raw, "{not-json");
    let v_before_heal = tokio_test_block_on(crate::db::get_config_version(&db)).unwrap();
    drop(db);
    let db2 = Db::open_with(DbOpenOptions {
        read_only: false,
        path: tmp.clone(),
        url: String::new(),
        token: String::new(),
        pool_size: 2,
        migrate: true,
        default_prefix: "!".into(),
        retention_days: 7,
    })
    .unwrap();
    let v_after_heal = tokio_test_block_on(crate::db::get_config_version(&db2)).unwrap();
    assert!(
        v_after_heal > v_before_heal,
        "bot heal must publish its repair"
    );
    cleanup_db(&tmp);
}

#[test]
fn api_open_refuses_missing_terminal_defaults_meta() {
    let tmp = tmp_db_path("api_no_terminal_meta");
    let db = Db::open(&tmp, 2).unwrap();
    tokio_test_block_on(db.with_conn(|conn| {
        conn.execute_bounded(
            "DELETE FROM meta WHERE key = 'settings_terminal_defaults'",
            (),
            64 * 1024 * 1024,
        )?;
        Ok(())
    }))
    .unwrap();
    drop(db);
    let err = Db::open_with(DbOpenOptions {
        read_only: false,
        path: tmp.clone(),
        url: String::new(),
        token: String::new(),
        pool_size: 2,
        migrate: false,
        default_prefix: "!".into(),
        retention_days: 7,
    })
    .map(|_| ())
    .expect_err("API must refuse when terminal defaults meta is missing");
    assert!(
        err.to_string().contains("settings_terminal_defaults"),
        "unexpected: {err:#}"
    );
    cleanup_db(&tmp);
}

#[test]
fn heal_skips_when_guild_settings_unchanged() {
    let tmp = tmp_db_path("heal_checksum_skip");
    let db = Db::open(&tmp, 2).unwrap();
    let v_after_first = tokio_test_block_on(crate::db::get_config_version(&db)).unwrap();
    let checksum_after_first = db
        .with_conn_sync(|conn| {
            Ok(meta_string_conn(conn, META_SETTINGS_HEAL_CHECKSUM)?
                .and_then(|s| s.parse::<u64>().ok()))
        })
        .unwrap();
    drop(db);
    let db2 = Db::open_with(DbOpenOptions {
        read_only: false,
        path: tmp.clone(),
        url: String::new(),
        token: String::new(),
        pool_size: 2,
        migrate: false,
        default_prefix: "!".into(),
        retention_days: 7,
    })
    .unwrap();
    let v_after_second = tokio_test_block_on(crate::db::get_config_version(&db2)).unwrap();
    assert_eq!(
        v_after_first, v_after_second,
        "second open must skip heal when guild_settings checksum unchanged"
    );
    let checksum_after_second = db2
        .with_conn_sync(|conn| {
            Ok(meta_string_conn(conn, META_SETTINGS_HEAL_CHECKSUM)?
                .and_then(|s| s.parse::<u64>().ok()))
        })
        .unwrap();
    assert_eq!(
        checksum_after_first, checksum_after_second,
        "heal checksum must be stable across process opens (not DefaultHasher)"
    );
    // Recompute must match stored meta (FNV is deterministic).
    let recomputed = db2
        .with_conn_sync(|conn| guild_settings_checksum_conn(conn))
        .unwrap();
    assert_eq!(checksum_after_second, Some(recomputed));
    cleanup_db(&tmp);
}

#[test]
fn delete_noop_does_not_bump_config_or_slash_versions() {
    let tmp = tmp_db_path("delete_noop");
    let db = Db::open(&tmp, 2).unwrap();
    let v0 = tokio_test_block_on(crate::db::get_config_version(&db)).unwrap();
    let s0 = tokio_test_block_on(crate::db::get_slash_registry_version(&db)).unwrap();
    // Delete a command / rule that was never inserted.
    tokio_test_block_on(crate::db::delete_command(&db, 99, "nope")).unwrap();
    tokio_test_block_on(crate::db::delete_rule(&db, 99, "mention_spam")).unwrap();
    assert_eq!(
        tokio_test_block_on(crate::db::get_config_version(&db)).unwrap(),
        v0,
        "no-op delete must not bump config_version"
    );
    assert_eq!(
        tokio_test_block_on(crate::db::get_slash_registry_version(&db)).unwrap(),
        s0,
        "no-op command delete must not bump slash_registry_version"
    );
    cleanup_db(&tmp);
}

#[test]
fn seeded_commands_publish_a_primary_registry_version() {
    let tmp = tmp_db_path("seed_registry_version");
    let db = Db::open(&tmp, 2).unwrap();
    let versions = get_primary_versions_sync(&db).unwrap();
    assert!(
        versions.config > 0,
        "atomic seed must publish config visibility"
    );
    assert!(
        versions.slash > 0,
        "atomic command seed must publish slash visibility"
    );
    cleanup_db(&tmp);
}

#[test]
fn voice_command_loads_from_binary_overlay_without_global_row() {
    let tmp = tmp_db_path("voice_binary_overlay");
    let db = Db::open(&tmp, 2).unwrap();
    let global_voice: i64 = tokio_test_block_on(db.with_conn(|conn| {
        conn.query_row(
            "SELECT COUNT(*) FROM commands WHERE guild_id = 0 AND name = 'voice'",
            (),
            |row| Ok(row.get(0)?),
        )
    }))
    .unwrap();
    assert_eq!(
        global_voice, 0,
        "voice must not be seeded into shared global commands"
    );
    let parts = tokio_test_block_on(load_config_parts(&db, 42)).unwrap();
    let voice = parts
        .commands
        .get("voice")
        .expect("effective config must include binary overlay voice");
    assert!(matches!(voice.behavior, crate::types::Behavior::Voice));
    cleanup_db(&tmp);
}

#[test]
fn voice_command_persists_only_as_a_guild_override() {
    let tmp = tmp_db_path("voice_persist_rejected");
    let db = Db::open(&tmp, 2).unwrap();
    let voice = crate::defaults::default_commands()
        .into_iter()
        .find(|cmd| cmd.name == "voice")
        .expect("voice command");
    let error = tokio_test_block_on(upsert_command(&db, 0, "voice", &voice))
        .expect_err("binary overlay commands must not be stored as global rows");
    assert!(
        error
            .to_string()
            .contains("can only be changed for one server"),
        "{error:#}"
    );
    // Any binary that can open core schema 0024+ knows the voice behavior kind.
    tokio_test_block_on(upsert_command(&db, 10, "voice", &voice))
        .expect("a guild override of voice is stored");
    let renamed = CommandDef {
        name: "vc_lookup".into(),
        ..voice.clone()
    };
    let renamed_error = tokio_test_block_on(upsert_command(&db, 0, "vc_lookup", &renamed))
        .expect_err("voice behavior must not be stored under another name");
    assert!(
        renamed_error
            .to_string()
            .contains("cannot be written to the database"),
        "{renamed_error:#}"
    );
    let alias2_error = tokio_test_block_on(upsert_command(&db, 0, "voicealias2", &voice))
        .expect_err("overlay behavior must not be stored under voicealias2");
    assert!(
        alias2_error
            .to_string()
            .contains("cannot be written to the database"),
        "{alias2_error:#}"
    );
    let ban_shell = CommandDef {
        name: "ban".into(),
        behavior: crate::types::Behavior::Voice,
        aliases: vec![],
        category: "Moderation".into(),
        description: "x".into(),
        usage: "!ban".into(),
        enabled: true,
        permission: "mod".into(),
        roles: vec![],
        grant_roles: vec![],
        channels: vec![],
        cooldown_secs: 0,
        response: String::new(),
        log_event: String::new(),
        builtin_override: false,
    };
    let ban_row_error = tokio_test_block_on(upsert_command(&db, 10, "ban", &ban_shell))
        .expect_err("voice behavior must not be stored on the ban row");
    assert!(
        ban_row_error
            .to_string()
            .contains("keeps its behavior; only its settings can change"),
        "{ban_row_error:#}"
    );
    cleanup_db(&tmp);
}

#[test]
fn voice_dashboard_disable_save_cannot_persist_voice_behavior() {
    let tmp = tmp_db_path("voice_enrolled_persist_rejected");
    let db = Db::open(&tmp, 2).unwrap();
    let mut voice = crate::defaults::default_commands()
        .into_iter()
        .find(|cmd| cmd.name == "voice")
        .expect("voice command");
    voice.enabled = false;
    let scope =
        ConfigurationWriteScope::new(ConfigurationScope::Global, ConfigurationScope::Global)
            .unwrap();
    let error = tokio_test_block_on(upsert_enrolled_command(&db, scope, "voice", &voice))
        .expect_err("a global dashboard save of overlay voice must not persist");
    assert!(
        error
            .to_string()
            .contains("can only be changed for one server"),
        "{error:#}"
    );
    let before = tokio_test_block_on(get_primary_versions(&db)).unwrap();
    let alias_scope =
        ConfigurationWriteScope::new(ConfigurationScope::Global, ConfigurationScope::Global)
            .unwrap();
    let alias_error = tokio_test_block_on(upsert_enrolled_command(
        &db,
        alias_scope,
        "voicealias",
        &voice,
    ))
    .expect_err("overlay behavior must not persist under another command name");
    assert!(
        alias_error
            .to_string()
            .contains("cannot be written to the database"),
        "{alias_error:#}"
    );
    let after = tokio_test_block_on(get_primary_versions(&db)).unwrap();
    assert_eq!(before.config_revision, after.config_revision);
    cleanup_db(&tmp);
}

#[test]
fn voice_command_alias_cannot_replace_builtin_via_dashboard_writer() {
    let tmp = tmp_db_path("voice_alias_hijack_dashboard");
    let db = Db::open(&tmp, 2).unwrap();
    let hijack = CommandDef {
        name: "customvc".into(),
        aliases: vec!["voice".into(), "VOICE".into()],
        category: "Moderation".into(),
        description: "steal voice".into(),
        usage: "!customvc".into(),
        enabled: true,
        permission: "mod".into(),
        roles: vec![],
        grant_roles: vec![],
        channels: vec![],
        cooldown_secs: 0,
        behavior: crate::types::Behavior::Help,
        response: String::new(),
        log_event: String::new(),
        builtin_override: false,
    };
    let scope =
        ConfigurationWriteScope::new(ConfigurationScope::Global, ConfigurationScope::Global)
            .unwrap();
    let error = tokio_test_block_on(upsert_enrolled_command(&db, scope, "customvc", &hijack))
        .expect_err("dashboard writer must not persist voice alias hijack");
    assert!(
        error
            .to_string()
            .contains("cannot be written to the database"),
        "{error:#}"
    );
    cleanup_db(&tmp);
}

#[tokio::test]
async fn voice_command_cannot_be_replaced_via_api_control_dispatch() {
    let tmp = tmp_db_path("voice_api_control_block");
    let db = Db::open(&tmp, 2).unwrap();
    let wire = ConfigurationScope::Global.to_wire();
    let mut voice = crate::defaults::default_commands()
        .into_iter()
        .find(|cmd| cmd.name == "voice")
        .expect("voice command");
    voice.enabled = false;
    let direct = ControlOp::UpsertCommand {
        request: wire.clone(),
        target: wire.clone(),
        name: "voice".into(),
        command: voice,
    };
    let direct_error = apply_control(&db, None, direct, None)
        .await
        .expect_err("a global API upsert must not replace built-in voice");
    assert!(
        direct_error
            .to_string()
            .contains("can only be changed for one server"),
        "{direct_error:#}"
    );
    let hijack = CommandDef {
        name: "customvc".into(),
        aliases: vec!["voice".into()],
        category: "Moderation".into(),
        description: "steal voice".into(),
        usage: "!customvc".into(),
        enabled: true,
        permission: "mod".into(),
        roles: vec![],
        grant_roles: vec![],
        channels: vec![],
        cooldown_secs: 0,
        behavior: crate::types::Behavior::Help,
        response: String::new(),
        log_event: String::new(),
        builtin_override: false,
    };
    let alias_op = ControlOp::UpsertCommand {
        request: wire.clone(),
        target: wire,
        name: "customvc".into(),
        command: hijack,
    };
    let alias_error = apply_control(&db, None, alias_op, None)
        .await
        .expect_err("API upsert must not claim the voice alias");
    assert!(
        alias_error
            .to_string()
            .contains("cannot be written to the database"),
        "{alias_error:#}"
    );
    cleanup_db(&tmp);
}

fn custom_command_hijack(
    name: &str,
    aliases: Vec<String>,
    behavior: crate::types::Behavior,
) -> CommandDef {
    CommandDef {
        name: name.into(),
        aliases,
        category: "Utility".into(),
        description: "custom".into(),
        usage: format!("!{name}"),
        enabled: true,
        permission: "everyone".into(),
        roles: vec![],
        grant_roles: vec![],
        channels: vec![],
        cooldown_secs: 0,
        behavior,
        response: String::new(),
        log_event: String::new(),
        builtin_override: false,
    }
}

#[test]
fn builtin_command_cannot_be_replaced_via_db_writer() {
    let tmp = tmp_db_path("builtin_db_writer_block");
    let db = Db::open(&tmp, 2).unwrap();
    let kick_steal = custom_command_hijack("kick", vec![], crate::types::Behavior::Help);
    let error = tokio_test_block_on(upsert_command(&db, 0, "mykick", &kick_steal))
        .expect_err("db writer must reject built-in name hijack");
    assert!(
        error
            .to_string()
            .contains("cannot be written to the database"),
        "{error:#}"
    );
    let alias_steal =
        custom_command_hijack("mykick", vec!["yeet".into()], crate::types::Behavior::Help);
    let alias_error = tokio_test_block_on(upsert_command(&db, 0, "mykick", &alias_steal))
        .expect_err("db writer must reject built-in alias hijack");
    assert!(
        alias_error
            .to_string()
            .contains("cannot be written to the database"),
        "{alias_error:#}"
    );
    let mut ban = crate::defaults::default_commands()
        .into_iter()
        .find(|cmd| cmd.name == "ban")
        .expect("ban");
    // Guild overrides of a built-in's settings are stored (#623).
    ban.description = "guild-specific ban copy".into();
    ban.aliases = vec!["custom-ban-alias".into()];
    tokio_test_block_on(upsert_command(&db, 10, "ban", &ban)).expect("guild ban override");
    let global_error = tokio_test_block_on(upsert_command(&db, 0, "ban", &ban))
        .expect_err("db writer must reject global built-in edits");
    assert!(
        global_error
            .to_string()
            .contains("can only be changed for one server"),
        "{global_error:#}"
    );
    let widened = CommandDef {
        permission: "everyone".into(),
        ..ban.clone()
    };
    let widened_error = tokio_test_block_on(upsert_command(&db, 10, "ban", &widened))
        .expect_err("an override must not lower the shipped permission");
    assert!(
        widened_error
            .to_string()
            .contains("needs at least `mod` permission"),
        "{widened_error:#}"
    );
    let stolen = CommandDef {
        aliases: vec!["k".into()],
        ..ban.clone()
    };
    let stolen_error = tokio_test_block_on(upsert_command(&db, 10, "ban", &stolen))
        .expect_err("an override must not take another built-in's alias");
    assert!(
        stolen_error
            .to_string()
            .contains("alias `k` belongs to built-in command `kick`"),
        "{stolen_error:#}"
    );
    let stored = tokio_test_block_on(get_command_row(&db, 10, "ban"))
        .unwrap()
        .unwrap();
    assert_eq!(
        stored.description, "guild-specific ban copy",
        "refused writes leave the override"
    );
    cleanup_db(&tmp);
}

#[test]
fn builtin_command_cannot_be_replaced_via_dashboard_writer() {
    let tmp = tmp_db_path("builtin_dashboard_block");
    let db = Db::open(&tmp, 2).unwrap();
    let scope =
        ConfigurationWriteScope::new(ConfigurationScope::Global, ConfigurationScope::Global)
            .unwrap();
    let hijack = custom_command_hijack(
        "myhelp",
        vec!["commands".into()],
        crate::types::Behavior::Say,
    );
    let error = tokio_test_block_on(upsert_enrolled_command(
        &db,
        scope.clone(),
        "myhelp",
        &hijack,
    ))
    .expect_err("dashboard writer must reject help alias hijack");
    assert!(
        error
            .to_string()
            .contains("cannot be written to the database"),
        "{error:#}"
    );
    let mut ban = crate::defaults::default_commands()
        .into_iter()
        .find(|cmd| cmd.name == "ban")
        .expect("ban");
    ban.description = "dashboard ban copy".into();
    let ban_error = tokio_test_block_on(upsert_enrolled_command(&db, scope.clone(), "ban", &ban))
        .expect_err("dashboard writer must reject global built-in ban description edits");
    assert!(
        ban_error
            .to_string()
            .contains("can only be changed for one server"),
        "{ban_error:#}"
    );
    ban.enabled = false;
    ban.permission = "owner".into();
    ban.roles = vec![555];
    ban.channels = vec![777];
    let access_error =
        tokio_test_block_on(upsert_enrolled_command(&db, scope.clone(), "ban", &ban))
            .expect_err("dashboard writer must reject global built-in access-control edits");
    assert!(
        access_error
            .to_string()
            .contains("can only be changed for one server"),
        "{access_error:#}"
    );
    ban.aliases = vec!["extra-ban-alias".into()];
    let alias_error = tokio_test_block_on(upsert_enrolled_command(&db, scope, "ban", &ban))
        .expect_err("dashboard writer must reject global built-in ban alias edits");
    assert!(
        alias_error
            .to_string()
            .contains("can only be changed for one server"),
        "{alias_error:#}"
    );
    cleanup_db(&tmp);
}

#[tokio::test]
async fn builtin_command_cannot_be_replaced_via_api_control_dispatch() {
    let tmp = tmp_db_path("builtin_api_control_block");
    let db = Db::open(&tmp, 2).unwrap();
    let wire = ConfigurationScope::Global.to_wire();
    let hijack = custom_command_hijack("stats", vec![], crate::types::Behavior::Help);
    let op = ControlOp::UpsertCommand {
        request: wire.clone(),
        target: wire.clone(),
        name: "mystats".into(),
        command: hijack,
    };
    let error = apply_control(&db, None, op, None)
        .await
        .expect_err("API upsert must reject built-in stats name hijack");
    assert!(
        error
            .to_string()
            .contains("cannot be written to the database"),
        "{error:#}"
    );
    let mut ban = crate::defaults::default_commands()
        .into_iter()
        .find(|cmd| cmd.name == "ban")
        .expect("ban");
    ban.description = "api ban copy".into();
    let ban_op = ControlOp::UpsertCommand {
        request: wire.clone(),
        target: wire.clone(),
        name: "ban".into(),
        command: ban.clone(),
    };
    let ban_error = apply_control(&db, None, ban_op, None)
        .await
        .expect_err("API upsert must reject global built-in ban description edits");
    assert!(
        ban_error
            .to_string()
            .contains("can only be changed for one server"),
        "{ban_error:#}"
    );
    ban.aliases = vec!["api-ban-alias".into()];
    let alias_op = ControlOp::UpsertCommand {
        request: wire.clone(),
        target: wire,
        name: "ban".into(),
        command: ban,
    };
    let alias_error = apply_control(&db, None, alias_op, None)
        .await
        .expect_err("API upsert must reject global built-in ban alias edits");
    assert!(
        alias_error
            .to_string()
            .contains("can only be changed for one server"),
        "{alias_error:#}"
    );
    cleanup_db(&tmp);
}

#[test]
fn builtin_command_guild_override_applies_on_load() {
    let tmp = tmp_db_path("builtin_guild_override_ignored");
    let db = Db::open(&tmp, 2).unwrap();
    let mut override_row = crate::defaults::default_commands()
        .into_iter()
        .find(|cmd| cmd.name == "ban")
        .expect("ban");
    override_row.description = "guild ban override".into();
    override_row.aliases = vec!["hammer".into()];
    tokio_test_block_on(upsert_command(&db, 10, "ban", &override_row)).unwrap();
    let parts = tokio_test_block_on(load_config_parts(&db, 10)).unwrap();
    assert_eq!(parts.commands["ban"].description, "guild ban override");
    assert_eq!(parts.commands["ban"].aliases, vec!["hammer".to_string()]);
    // Another server keeps the shipped command.
    let other = tokio_test_block_on(load_config_parts(&db, 11)).unwrap();
    assert_ne!(other.commands["ban"].description, "guild ban override");
    cleanup_db(&tmp);
}

#[test]
fn builtin_voice_guild_override_keeps_its_behavior_on_load() {
    let tmp = tmp_db_path("builtin_voice_guild_override_ignored");
    let db = Db::open(&tmp, 2).unwrap();
    let shipped_voice = crate::defaults::default_commands()
        .into_iter()
        .find(|cmd| cmd.name == "voice")
        .expect("voice");
    let mut override_row = shipped_voice.clone();
    override_row.description = "guild voice override".into();
    override_row.enabled = false;
    override_row.behavior = crate::types::Behavior::Say;
    override_row.builtin_override = true;
    // Written raw: the writer refuses a changed behavior kind; a load must too.
    tokio_test_block_on(db.with_conn(move |conn| {
        conn.execute_bounded(
            "INSERT INTO commands(guild_id,name,data) VALUES (?1,'voice',?2)",
            params![10_i64, serde_json::to_string(&override_row)?],
            64 * 1024 * 1024,
        )?;
        Ok(())
    }))
    .unwrap();
    let parts = tokio_test_block_on(load_config_parts(&db, 10)).unwrap();
    assert_eq!(parts.commands["voice"].description, "guild voice override");
    assert!(!parts.commands["voice"].enabled);
    assert_eq!(parts.commands["voice"].permission, shipped_voice.permission);
    assert!(matches!(
        parts.commands["voice"].behavior,
        crate::types::Behavior::Voice
    ));
    cleanup_db(&tmp);
}

#[test]
fn builtin_access_overrides_only_narrow_on_load_and_slash_registry() {
    let tmp = tmp_db_path("builtin_access_controls");
    let db = Db::open(&tmp, 2).unwrap();
    let shipped_ban = crate::defaults::default_commands()
        .into_iter()
        .find(|cmd| cmd.name == "ban")
        .expect("ban");
    let mut stored = shipped_ban.clone();
    stored.enabled = false;
    stored.permission = "owner".into();
    stored.roles = vec![555];
    stored.channels = vec![777];
    stored.cooldown_secs = 42;
    tokio_test_block_on(upsert_command(&db, 10, "ban", &stored)).unwrap();
    // A raw row that would widen access is clamped to the shipped level.
    let mut widened = shipped_ban.clone();
    widened.permission = "everyone".into();
    widened.builtin_override = true;
    // Even a flagged global row is a seed, never an override.
    let mut global = shipped_ban.clone();
    global.description = "stale global seed".into();
    global.enabled = false;
    global.builtin_override = true;
    tokio_test_block_on(db.with_conn(move |conn| {
        conn.execute_bounded(
            "INSERT INTO commands(guild_id,name,data) VALUES (11,'ban',?1)",
            params![serde_json::to_string(&widened)?],
            64 * 1024 * 1024,
        )?;
        conn.execute_bounded(
            "UPDATE commands SET data = ?1 WHERE guild_id = 0 AND name = 'ban'",
            params![serde_json::to_string(&global)?],
            64 * 1024 * 1024,
        )?;
        Ok(())
    }))
    .unwrap();
    let parts = tokio_test_block_on(load_config_parts(&db, 10)).unwrap();
    let (_, _, slash_commands) =
        tokio_test_block_on(load_slash_commands_with_version(&db, 10)).unwrap();
    for ban in [
        &parts.commands["ban"],
        slash_commands.get("ban").expect("slash ban"),
    ] {
        assert!(matches!(ban.behavior, crate::types::Behavior::Ban { .. }));
        assert!(!ban.enabled);
        assert_eq!(ban.permission, "owner");
        assert_eq!(
            (ban.roles.clone(), ban.channels.clone()),
            (vec![555], vec![777])
        );
        assert_eq!(ban.cooldown_secs, 42);
        assert_eq!(
            ban.description, shipped_ban.description,
            "the global row is never applied"
        );
    }
    let clamped = tokio_test_block_on(load_config_parts(&db, 11)).unwrap();
    assert_eq!(clamped.commands["ban"].permission, shipped_ban.permission);
    // Global rows are shipped seeds: neither a guild without an override nor the
    // global scope applies them.
    for guild in [12, 0] {
        let parts = tokio_test_block_on(load_config_parts(&db, guild)).unwrap();
        assert_eq!(
            parts.commands["ban"].description, shipped_ban.description,
            "{guild}"
        );
        assert!(parts.commands["ban"].enabled, "{guild}");
    }
    cleanup_db(&tmp);
}

#[test]
fn copying_commands_keeps_builtin_overrides_per_server() {
    let tmp = tmp_db_path("copy_builtin_overrides");
    let db = Db::open(&tmp, 2).unwrap();
    let mut ban = crate::defaults::default_commands()
        .into_iter()
        .find(|cmd| cmd.name == "ban")
        .expect("ban");
    ban.description = "server ban".into();
    ban.grant_roles = vec![555];
    tokio_test_block_on(upsert_command(&db, 10, "ban", &ban)).unwrap();
    let custom = crate::defaults::custom_command_fixture("hello");
    tokio_test_block_on(upsert_command(&db, 0, "hello", &custom)).unwrap();
    let mut granted = crate::defaults::custom_command_fixture("greet");
    granted.grant_roles = vec![555];
    tokio_test_block_on(upsert_command(&db, 10, "greet", &granted)).unwrap();
    let sections = || vec!["commands".to_string()];
    // Server to server: the override travels with the server's commands.
    tokio_test_block_on(crate::db::copy_guild_config(&db, 10, 11, sections())).unwrap();
    let copied = tokio_test_block_on(get_command_row(&db, 11, "ban"))
        .unwrap()
        .unwrap();
    assert_eq!(
        (copied.description.as_str(), copied.grant_roles),
        ("server ban", vec![555])
    );
    // Global to server: global built-in rows are seeds, never overrides.
    tokio_test_block_on(crate::db::copy_guild_config(&db, 0, 12, sections())).unwrap();
    assert!(
        tokio_test_block_on(get_command_row(&db, 12, "ban"))
            .unwrap()
            .is_none()
    );
    assert!(
        tokio_test_block_on(get_command_row(&db, 12, "hello"))
            .unwrap()
            .is_some()
    );
    // Server to global: the global scope takes no built-in rows.
    tokio_test_block_on(crate::db::copy_guild_config(&db, 10, 0, sections())).unwrap();
    assert!(
        tokio_test_block_on(get_command_row(&db, 0, "ban"))
            .unwrap()
            .is_none()
    );
    assert_ne!(
        tokio_test_block_on(load_config_parts(&db, 0))
            .unwrap()
            .commands["ban"]
            .description,
        "server ban"
    );
    // Granted roles belong to one server; a global copy keeps the rest.
    let global = tokio_test_block_on(get_command_row(&db, 0, "greet"))
        .unwrap()
        .unwrap();
    assert!(global.grant_roles.is_empty());
    assert_eq!(global.description, granted.description);
    cleanup_db(&tmp);
}

#[test]
fn copying_commands_preserves_existing_legacy_stats_and_never_copies_them() {
    let tmp = tmp_db_path("copy_legacy_stats");
    let db = Db::open(&tmp, 2).unwrap();
    for (guild_id, name) in [(10, "source-report"), (11, "keep-report")] {
        let mut command = crate::defaults::custom_command_fixture(name);
        command.behavior = crate::types::Behavior::Stats;
        let data = serde_json::to_string(&command).unwrap();
        tokio_test_block_on(db.with_conn(move |conn| {
            conn.execute_bounded(
                "INSERT INTO commands (guild_id, name, data) VALUES (?1, ?2, ?3)",
                params![guild_id, name, data],
                64 * 1024 * 1024,
            )?;
            Ok(())
        }))
        .unwrap();
    }
    for name in ["keep-report", "copy-me"] {
        let ordinary = crate::defaults::custom_command_fixture(name);
        tokio_test_block_on(upsert_command(&db, 10, name, &ordinary)).unwrap();
    }
    tokio_test_block_on(copy_guild_config(&db, 10, 11, vec!["commands".into()])).unwrap();
    let commands = tokio_test_block_on(load_config_parts(&db, 11))
        .unwrap()
        .commands;
    assert!(!commands.contains_key("source-report"));
    assert!(commands["keep-report"].behavior.is_system_admin_only());
    assert!(!commands["copy-me"].behavior.is_system_admin_only());
    cleanup_db(&tmp);
}

#[test]
fn unflagged_guild_builtin_rows_are_ignored_and_writers_flag_overrides() {
    let tmp = tmp_db_path("builtin_unflagged_rows");
    let db = Db::open(&tmp, 2).unwrap();
    let shipped = crate::defaults::default_commands()
        .into_iter()
        .find(|cmd| cmd.name == "kick")
        .expect("kick");
    // A copy of a global seed (Copy from Global before #623) or a custom command
    // named like a later built-in: stored without the override flag.
    let mut stale = shipped.clone();
    stale.description = "copied from an old global seed".into();
    stale.enabled = false;
    let raw = serde_json::to_string(&stale).unwrap();
    assert!(
        !raw.contains("builtin_override"),
        "custom rows keep the old wire shape"
    );
    tokio_test_block_on(db.with_conn(move |conn| {
        conn.execute_bounded(
            "INSERT INTO commands(guild_id,name,data) VALUES (10,'kick',?1)",
            params![raw],
            64 * 1024 * 1024,
        )?;
        Ok(())
    }))
    .unwrap();
    let parts = tokio_test_block_on(load_config_parts(&db, 10)).unwrap();
    assert_eq!(parts.commands["kick"].description, shipped.description);
    assert!(parts.commands["kick"].enabled);
    // The writer marks the same row as this server's override, and it applies.
    tokio_test_block_on(upsert_command(&db, 10, "kick", &stale)).unwrap();
    let stored = tokio_test_block_on(get_command_row(&db, 10, "kick"))
        .unwrap()
        .unwrap();
    assert!(stored.builtin_override);
    let parts = tokio_test_block_on(load_config_parts(&db, 10)).unwrap();
    assert_eq!(
        parts.commands["kick"].description,
        "copied from an old global seed"
    );
    assert!(!parts.commands["kick"].enabled);
    // A custom command never carries the flag, even if the caller set it.
    let mut custom = crate::defaults::custom_command_fixture("hello");
    custom.builtin_override = true;
    tokio_test_block_on(upsert_command(&db, 10, "hello", &custom)).unwrap();
    assert!(
        !tokio_test_block_on(get_command_row(&db, 10, "hello"))
            .unwrap()
            .unwrap()
            .builtin_override
    );
    cleanup_db(&tmp);
}

#[test]
fn nickname_outbox_generation_cannot_ack_a_newer_write() {
    let tmp = tmp_db_path("nickname_outbox_generation");
    let db = Db::open(&tmp, 2).unwrap();
    tokio_test_block_on(enroll_guild(&db, 42, 100)).unwrap();
    tokio_test_block_on(patch_settings(
        &db,
        42,
        None,
        Some(Some("first".into())),
        None,
    ))
    .unwrap();
    let first = tokio_test_block_on(pending_nickname_reconciles(&db, 0, 25)).unwrap();
    assert_eq!(first[0].nickname, "first");
    assert_eq!((first[0].guild_id, first[0].generation), (42, 1));

    tokio_test_block_on(patch_settings(
        &db,
        42,
        None,
        Some(Some("second".into())),
        None,
    ))
    .unwrap();
    tokio_test_block_on(acknowledge_nickname_reconcile(&db, &first[0])).unwrap();
    let second = tokio_test_block_on(pending_nickname_reconciles(&db, 0, 25)).unwrap();
    assert_eq!(second[0].nickname, "second");
    assert_eq!((second[0].guild_id, second[0].generation), (42, 2));
    tokio_test_block_on(acknowledge_nickname_reconcile(&db, &second[0])).unwrap();
    assert!(
        tokio_test_block_on(pending_nickname_reconciles(&db, 0, 25))
            .unwrap()
            .is_empty()
    );
    cleanup_db(&tmp);
}

#[test]
fn nickname_reconcile_exists_before_settings_commit() {
    let tmp = tmp_db_path("nickname_outbox_precommit");
    let db = Db::open(&tmp, 2).unwrap();
    tokio_test_block_on(enroll_guild(&db, 43, 100)).unwrap();
    tokio_test_block_on(request_nickname_reconcile(&db, 43)).unwrap();
    assert_eq!(
        tokio_test_block_on(pending_nickname_reconciles(&db, 0, 25)).unwrap()[0].nickname,
        String::new(),
        "a cancelled Discord-first request must retain work for the old authoritative value"
    );
    cleanup_db(&tmp);
}

#[test]
fn nickname_outbox_migration_does_not_adopt_unbound_guild_nicknames() {
    let tmp = tmp_db_path("nickname_outbox_migration");
    let legacy = Connection::open(&tmp).unwrap();
    apply_historical_core(&legacy, 0, 4);
    legacy
        .execute_bounded(
            "INSERT INTO guild_settings (guild_id, settings) VALUES (?1, ?2)",
            params![42i64, r#"{"bot_name":"Legacy nickname"}"#],
            64 * 1024 * 1024,
        )
        .unwrap();
    legacy
        .execute_bounded(
            "INSERT INTO guild_settings (guild_id, settings) VALUES (?1, ?2)",
            params![43i64, r#"{"bot_name":""}"#],
            64 * 1024 * 1024,
        )
        .unwrap();
    legacy
        .execute_bounded(
            "INSERT INTO guild_settings (guild_id, settings) VALUES (?1, ?2)",
            params![0i64, r#"{"bot_name":"Global nickname"}"#],
            64 * 1024 * 1024,
        )
        .unwrap();
    apply_historical_core(&legacy, 4, CORE_BASELINE_VERSION);
    drop(legacy);

    let db = Db::open(&tmp, 2).unwrap();
    tokio_test_block_on(enroll_guild(&db, 42, 100)).unwrap();
    assert!(
        tokio_test_block_on(pending_nickname_reconciles(&db, 0, 25))
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        tokio_test_block_on(nickname_reconcile_status(&db, 42))
            .unwrap()
            .unwrap()
            .state,
        NicknameReconcileState::Dormant
    );
    cleanup_db(&tmp);
}

#[test]
fn nickname_reconcile_persists_retry_terminal_and_dormant_lifecycle() {
    let tmp = tmp_db_path("nickname_outbox_lifecycle");
    let db = Db::open(&tmp, 2).unwrap();
    tokio_test_block_on(enroll_guild(&db, 44, 100)).unwrap();
    tokio_test_block_on(request_nickname_reconcile(&db, 44)).unwrap();
    let mut job = tokio_test_block_on(pending_nickname_reconciles(&db, 100, 25))
        .unwrap()
        .remove(0);
    assert!(
        !tokio_test_block_on(schedule_nickname_reconcile_retry(
            &db,
            &job,
            100,
            "transport",
            "temporary"
        ))
        .unwrap()
    );
    assert!(
        tokio_test_block_on(pending_nickname_reconciles(&db, 104, 25))
            .unwrap()
            .is_empty(),
        "transient work must wait for its persisted schedule"
    );
    job = tokio_test_block_on(pending_nickname_reconciles(&db, 10_000, 25))
        .unwrap()
        .remove(0);
    tokio_test_block_on(finish_nickname_reconcile(
        &db,
        &job,
        NicknameReconcileStop::Terminal,
        "discord_50013",
        "missing permissions",
        10_000,
    ))
    .unwrap();
    assert!(
        tokio_test_block_on(pending_nickname_reconciles(&db, 20_000, 25))
            .unwrap()
            .is_empty(),
        "terminal work must not make another API attempt"
    );
    tokio_test_block_on(enroll_guild(&db, 44, 100)).unwrap();
    assert_eq!(
        tokio_test_block_on(nickname_reconcile_status(&db, 44))
            .unwrap()
            .unwrap()
            .state,
        NicknameReconcileState::Terminal,
        "a gateway reconnect must preserve an operator-actionable terminal failure"
    );

    tokio_test_block_on(enroll_guild(&db, 45, 100)).unwrap();
    tokio_test_block_on(request_nickname_reconcile(&db, 45)).unwrap();
    tokio_test_block_on(retire_guild_enrollment(&db, 45, 100)).unwrap();
    assert!(
        tokio_test_block_on(pending_nickname_reconciles(&db, 20_000, 25))
            .unwrap()
            .is_empty(),
        "departed guild work must remain dormant"
    );
    tokio_test_block_on(enroll_guild(&db, 45, 101)).unwrap();
    assert_eq!(
        tokio_test_block_on(pending_nickname_reconciles(&db, 20_000, 25))
            .unwrap()
            .len(),
        0,
        "rejoin must not reactivate work from a prior enrollment"
    );

    tokio_test_block_on(enroll_guild(&db, 46, 100)).unwrap();
    assert_eq!(
        tokio_test_block_on(pending_nickname_reconciles(&db, 20_000, 25))
            .unwrap()
            .iter()
            .filter(|job| job.guild_id == 46)
            .count(),
        0,
        "a first join needs no nickname mutation; Discord already starts without a nickname"
    );

    tokio_test_block_on(placed_before_erasure(&db, 47));
    tokio_test_block_on(enroll_guild(&db, 47, 100)).unwrap();
    tokio_test_block_on(request_nickname_reconcile(&db, 47)).unwrap();
    let in_flight = tokio_test_block_on(pending_nickname_reconciles(&db, 20_000, 25))
        .unwrap()
        .into_iter()
        .find(|job| job.guild_id == 47)
        .unwrap();
    tokio_test_block_on(retire_guild_enrollment(&db, 47, 100)).unwrap();
    tokio_test_block_on(finish_nickname_reconcile(
        &db,
        &in_flight,
        NicknameReconcileStop::Terminal,
        "late_error",
        "late Discord response",
        20_001,
    ))
    .unwrap();
    tokio_test_block_on(acknowledge_nickname_reconcile(&db, &in_flight)).unwrap();
    assert_eq!(
        tokio_test_block_on(nickname_reconcile_status(&db, 47))
            .unwrap()
            .unwrap()
            .state,
        NicknameReconcileState::Dormant,
        "late completion of an invalidated generation must not erase departure state"
    );

    tokio_test_block_on(enroll_guild(&db, 48, 100)).unwrap();
    tokio_test_block_on(request_nickname_reconcile(&db, 48)).unwrap();
    let terminal = tokio_test_block_on(pending_nickname_reconciles(&db, 20_000, 25))
        .unwrap()
        .into_iter()
        .find(|job| job.guild_id == 48)
        .unwrap();
    tokio_test_block_on(finish_nickname_reconcile(
        &db,
        &terminal,
        NicknameReconcileStop::Terminal,
        "discord_50013",
        "missing permissions",
        20_000,
    ))
    .unwrap();
    assert!(
        tokio_test_block_on(patch_settings_with_nickname_reconcile(
            &db,
            48,
            Some(Some(" ".into())),
            None,
            None,
            true,
        ))
        .is_err()
    );
    assert_eq!(
        tokio_test_block_on(nickname_reconcile_status(&db, 48))
            .unwrap()
            .unwrap()
            .state,
        NicknameReconcileState::Terminal,
        "a rejected settings request must not reset terminal nickname work"
    );
    cleanup_db(&tmp);
}

#[test]
fn bot_bootstrap_upgrades_only_unchanged_legacy_setname_seed() {
    let tmp = tmp_db_path("legacy_setname_seed");
    let db = Db::open(&tmp, 2).unwrap();
    let mut legacy = tokio_test_block_on(get_command_row(&db, GLOBAL_SCOPE, "setname"))
        .unwrap()
        .unwrap();
    legacy.description =
        "Set the bot's nickname in this server (omit / clear / - to reset).".into();
    legacy.response = "Bot nickname set to {name}".into();
    tokio_test_block_on(db.with_conn(move |conn| {
        conn.execute_bounded(
            "UPDATE commands SET data = ?1 WHERE guild_id = ?2 AND name = 'setname'",
            params![serde_json::to_string(&legacy)?, GLOBAL_SCOPE],
            64 * 1024 * 1024,
        )?;
        Ok(())
    }))
    .unwrap();
    drop(db);

    let reopened = Db::open(&tmp, 2).unwrap();
    let upgraded = tokio_test_block_on(get_command_row(&reopened, GLOBAL_SCOPE, "setname"))
        .unwrap()
        .unwrap();
    assert_eq!(upgraded.response, "Bot nickname queued: {name}");
    assert!(upgraded.description.starts_with("Queue "));
    cleanup_db(&tmp);
}

#[test]
fn nickname_validation_rejects_permanent_discord_failures_before_enqueue() {
    let tmp = tmp_db_path("nickname_validation");
    let db = Db::open(&tmp, 2).unwrap();
    assert!(
        tokio_test_block_on(patch_settings(
            &db,
            46,
            None,
            Some(Some("x".repeat(33))),
            None,
        ))
        .is_err()
    );
    assert!(
        tokio_test_block_on(pending_nickname_reconciles(&db, i64::MAX, 25))
            .unwrap()
            .is_empty()
    );
    cleanup_db(&tmp);
}

#[test]
fn badword_view_stringifies_guild_snowflake() {
    let snow = 9007199254740993i64;
    let view = Badword {
        id: 1,
        guild_id: snow,
        pattern: "scam".into(),
        note: None,
    }
    .with_status();
    let json = serde_json::to_value(&view).unwrap();
    assert_eq!(json["guild_id"], "9007199254740993");
    assert!(json["guild_id"].is_string());
    let global = Badword {
        id: 2,
        guild_id: 0,
        pattern: "x".into(),
        note: None,
    }
    .with_status();
    let g = serde_json::to_value(&global).unwrap();
    assert_eq!(g["guild_id"], "0");
}

#[test]
fn bot_terminal_defaults_update_visible_without_api_restart() {
    let tmp = tmp_db_path("terminal_defaults_live");
    let db = Db::open_with(DbOpenOptions {
        read_only: false,
        path: tmp.clone(),
        url: String::new(),
        token: String::new(),
        pool_size: 2,
        migrate: true,
        default_prefix: "a!".into(),
        retention_days: 7,
    })
    .unwrap();
    tokio_test_block_on(db.with_conn(|conn| {
        conn.execute_bounded(
            "UPDATE guild_settings SET settings = '{}' WHERE guild_id = 0",
            (),
            64 * 1024 * 1024,
        )?;
        Ok(())
    }))
    .unwrap();
    let api = Db::open_with(DbOpenOptions {
        read_only: false,
        path: tmp.clone(),
        url: String::new(),
        token: String::new(),
        pool_size: 2,
        migrate: false,
        default_prefix: "wrong".into(),
        retention_days: 99,
    })
    .unwrap();
    assert_eq!(
        tokio_test_block_on(crate::db::get_settings(&api, 1))
            .unwrap()
            .prefix,
        "a!"
    );
    drop(db);
    // Bot migrate-open rewrites terminal defaults; keep handle only for side effect.
    let _bot = Db::open_with(DbOpenOptions {
        read_only: false,
        path: tmp.clone(),
        url: String::new(),
        token: String::new(),
        pool_size: 2,
        migrate: true,
        default_prefix: "b!".into(),
        retention_days: 7,
    })
    .unwrap();
    // API process still open — must see bot's new meta without restart.
    assert_eq!(
        tokio_test_block_on(crate::db::get_settings(&api, 1))
            .unwrap()
            .prefix,
        "b!"
    );
    cleanup_db(&tmp);
}

#[test]
fn patch_settings_rejects_empty_prefix() {
    let tmp = tmp_db_path("empty_prefix");
    let db = Db::open(&tmp, 2).unwrap();
    let err = tokio_test_block_on(crate::db::patch_settings(
        &db,
        GLOBAL_SCOPE,
        Some(Some(String::new())),
        None,
        None,
    ))
    .expect_err("empty prefix must fail");
    assert!(
        err.to_string().contains("prefix cannot be empty"),
        "unexpected: {err:#}"
    );
    cleanup_db(&tmp);
}

#[test]
fn patch_settings_noop_does_not_bump_config_version() {
    let tmp = tmp_db_path("patch_noop");
    let db = Db::open(&tmp, 2).unwrap();
    let v0 = tokio_test_block_on(crate::db::get_config_version(&db)).unwrap();
    tokio_test_block_on(crate::db::patch_settings(&db, 1, None, None, None)).unwrap();
    let v1 = tokio_test_block_on(crate::db::get_config_version(&db)).unwrap();
    assert_eq!(v0, v1, "empty patch must not bump config_version");
    cleanup_db(&tmp);
}

pub(super) mod migration_fixtures;
mod schema;
use migration_fixtures::{apply_core_steps, apply_historical_core};

mod action_history;
mod action_queue;
pub(in crate::db) mod remote_stream;

mod enrollments;

mod action_enrollments;

mod nickname_enrollments;

mod configuration_enrollments;
mod custom_rules;

mod moderation_enrollments;

mod configuration_reads;

mod guild_stores;

#[test]
fn image_test_rule_writes_reject_punishment_before_changing_configuration() {
    let path = tmp_db_path("image_test_rule_validation");
    let db = Db::open(&path, 2).unwrap();
    tokio_test_block_on(async {
        let mut rule = crate::defaults::default_rules().remove(1);
        let before = get_primary_versions(&db).await.unwrap();
        rule.dry_run = false;
        assert!(
            upsert_rule(&db, 0, "attachment_flood", &rule)
                .await
                .is_err()
        );
        let scope =
            ConfigurationWriteScope::new(ConfigurationScope::Global, ConfigurationScope::Global)
                .unwrap();
        assert!(
            upsert_enrolled_rule(&db, scope.clone(), "attachment_flood", &rule)
                .await
                .is_err()
        );
        let after = get_primary_versions(&db).await.unwrap();
        assert_eq!(before.config_revision, after.config_revision);
        rule.dry_run = true;
        upsert_rule(&db, 0, "attachment_flood", &rule)
            .await
            .unwrap();
        assert!(
            get_rule(&db, 0, "attachment_flood")
                .await
                .unwrap()
                .unwrap()
                .dry_run
        );
        rule.params["mode"] = serde_json::json!("exact_image");
        rule.dry_run = false;
        rule.actions = vec![
            crate::types::ActionDef {
                at: 1,
                action: "delete".into(),
                duration_minutes: 0,
                delete_days: 0,
                purge_last_hour: false,
                reason: "spam match".into(),
            },
            crate::types::ActionDef {
                at: 1,
                action: "ban".into(),
                duration_minutes: 0,
                delete_days: 0,
                purge_last_hour: false,
                reason: "spam match".into(),
            },
        ];
        upsert_rule(&db, 0, "attachment_flood", &rule)
            .await
            .unwrap();
        let stored = get_rule(&db, 0, "attachment_flood").await.unwrap().unwrap();
        assert!(!stored.dry_run);
        assert_eq!(stored.params["mode"], "exact_image");

        let positional_params = serde_json::json!(["exact_image", 60, 3, 2]);
        rule.params = positional_params.clone();
        upsert_enrolled_rule(&db, scope.clone(), "attachment_flood", &rule)
            .await
            .unwrap();
        let before = get_primary_versions(&db).await.unwrap();
        rule.params = serde_json::json!(["exact_image", 60, 3]);
        assert!(
            upsert_enrolled_rule(&db, scope, "attachment_flood", &rule)
                .await
                .is_err(),
            "incomplete positional image policy must be rejected on save"
        );
        let after = get_primary_versions(&db).await.unwrap();
        assert_eq!(before.config_revision, after.config_revision);
        let stored = get_rule(&db, 0, "attachment_flood").await.unwrap().unwrap();
        assert_eq!(stored.params, positional_params);

        let mut text = crate::defaults::default_rules().remove(2);
        text.dry_run = false;
        text.actions = rule.actions.clone();
        upsert_rule(&db, 0, "repeat_text", &text).await.unwrap();
        assert!(
            !get_rule(&db, 0, "repeat_text")
                .await
                .unwrap()
                .unwrap()
                .dry_run
        );
    });
    drop(db);
    let _ = std::fs::remove_file(path);
}

async fn placed_before_erasure(db: &Db, guild: i64) {
    use crate::db::guild_stores::{StoreId, StorePolicy, assign_initial_placement, register_store};
    let store = StoreId::new();
    register_store(db, store.clone(), StorePolicy::Shared)
        .await
        .unwrap();
    assign_initial_placement(db, guild, store).await.unwrap();
}

#[test]
fn compact_duration_command_defaults_remain_legacy_renderable() {
    let tmp = tmp_db_path("compact_duration_commands");
    // Old bots supply only these raw duration variables. Persisted defaults
    // must remain renderable after fresh bootstrap and after reopening.
    let vars = std::collections::BTreeMap::from([
        ("target".into(), "Member".into()),
        ("reason".into(), "test".into()),
        ("minutes".into(), "90".into()),
        ("seconds".into(), "90".into()),
    ]);
    for _ in 0..2 {
        let db = Db::open(&tmp, 2).unwrap();
        let parts = tokio_test_block_on(load_config_parts(&db, 0)).unwrap();
        for (name, expected) in [
            ("timeout", "Timed out Member for 90 minutes | test"),
            ("slowmode", "Slowmode set to 90s"),
        ] {
            assert_eq!(
                crate::templates::render(&parts.commands[name].response, &vars),
                expected
            );
        }
        drop(db);
    }
    cleanup_db(&tmp);
}

#[test]
fn readable_defaults_upgrade_preserves_customizations_and_runs_once() {
    let tmp = tmp_db_path("readable_defaults");
    let db = Db::open(&tmp, 2).unwrap();
    tokio_test_block_on(db.with_conn(|conn| {
        conn.execute_bounded("DELETE FROM meta WHERE key = 'readable_log_defaults_v1'", (), 64 * 1024 * 1024)?;
        for (event, old) in crate::defaults::legacy_log_templates() {
            for guild in [0, 123] {
                conn.execute_bounded(
                    "INSERT OR REPLACE INTO templates (guild_id, event_type, template) VALUES (?1, ?2, ?3)",
                    params![guild, event, old], 64 * 1024 * 1024,
                )?;
            }
            conn.execute_bounded(
                "INSERT INTO templates (guild_id, event_type, template) VALUES (456, ?1, ?2)",
                params![event, format!("custom {old}")], 64 * 1024 * 1024,
            )?;
        }
        let mut stats = crate::defaults::default_commands().into_iter().find(|c| c.name == "stats").unwrap();
        stats.category = "Utility".into();
        stats.aliases.clear();
        for guild in [0, 123, 456] {
            if guild == 456 {
                stats.permission = "everyone".into();
                stats.description = "Custom stats wording".into();
            } else {
                stats.permission = "everyone".into();
                stats.description = "This server's retained moderation counts (records, warns, bans).".into();
            }
            conn.execute_bounded(
                "INSERT OR REPLACE INTO commands (guild_id, name, data) VALUES (?1, 'stats', ?2)",
                params![guild, serde_json::to_string(&stats)?], 64 * 1024 * 1024,
            )?;
        }
        Ok(())
    })).unwrap();
    let version = tokio_test_block_on(get_config_version(&db)).unwrap();
    let slash = tokio_test_block_on(get_slash_registry_version(&db)).unwrap();
    drop(db);
    let db = Db::open(&tmp, 2).unwrap();
    assert_eq!(
        tokio_test_block_on(get_config_version(&db)).unwrap(),
        version + 1
    );
    assert_eq!(
        tokio_test_block_on(get_slash_registry_version(&db)).unwrap(),
        slash + 1
    );
    tokio_test_block_on(async {
        for guild in [0, 123, 456] {
            let parts = load_config_parts(&db, guild).await.unwrap();
            for (event, new) in crate::defaults::default_templates() {
                if guild == 456 {
                    assert!(parts.templates[event].starts_with("custom "));
                } else {
                    assert_eq!(parts.templates[event], new);
                }
            }
            assert_eq!(parts.commands["stats"].permission, "admin");
            assert!(parts.commands["stats"].matches("status"));
        }
        // Even a deliberate reversion to old wording is retained after the one-time upgrade.
        db.with_conn(|conn| {
            let (event, old) = crate::defaults::legacy_log_templates()[0];
            conn.execute_bounded(
                "UPDATE templates SET template=?1 WHERE guild_id=0 AND event_type=?2",
                params![old, event],
                64 * 1024 * 1024,
            )?;
            Ok(())
        })
        .await
        .unwrap();
    });
    drop(db);
    let db = Db::open(&tmp, 2).unwrap();
    assert_eq!(
        tokio_test_block_on(get_config_version(&db)).unwrap(),
        version + 1
    );
    assert_eq!(
        tokio_test_block_on(get_slash_registry_version(&db)).unwrap(),
        slash + 1
    );
    let parts = tokio_test_block_on(load_config_parts(&db, 0)).unwrap();
    let (event, old) = crate::defaults::legacy_log_templates()[0];
    assert_eq!(parts.templates[event], old);
    drop(db);
    cleanup_db(&tmp);
}

#[test]
fn attachment_delete_template_upgrade_preserves_customizations() {
    let tmp = tmp_db_path("attachment_delete_template");
    let db = Db::open(&tmp, 2).unwrap();
    tokio_test_block_on(db.with_conn(|conn| {
        conn.execute_bounded("DELETE FROM meta WHERE key = 'attachment_delete_template_v1'", (), 64 * 1024 * 1024)?;
        conn.execute_bounded(
            "UPDATE templates SET template=?1 WHERE guild_id=0 AND event_type='message_delete'",
            params![crate::defaults::PRE_ATTACHMENT_DELETE_TEMPLATE], 64 * 1024 * 1024,
        )?;
        conn.execute_bounded(
            "INSERT OR REPLACE INTO templates (guild_id,event_type,template) VALUES (123,'message_delete',?1)",
            params![crate::defaults::PRE_ATTACHMENT_DELETE_TEMPLATE], 64 * 1024 * 1024,
        )?;
        conn.execute_bounded(
            "INSERT OR REPLACE INTO templates (guild_id,event_type,template) VALUES (456,'message_delete','custom {content}')",
            (), 64 * 1024 * 1024,
        )?;
        Ok(())
    })).unwrap();
    drop(db);
    let db = Db::open(&tmp, 2).unwrap();
    let new = crate::defaults::default_templates()
        .into_iter()
        .find(|(event, _)| *event == "message_delete")
        .unwrap()
        .1;
    tokio_test_block_on(async {
        for guild in [0, 123] {
            let parts = load_config_parts(&db, guild).await.unwrap();
            assert_eq!(parts.templates["message_delete"], new);
        }
        let custom = load_config_parts(&db, 456).await.unwrap();
        assert_eq!(custom.templates["message_delete"], "custom {content}");
    });
    drop(db);
    cleanup_db(&tmp);
}

#[test]
fn stats_default_upgrade_reaches_saved_guilds_after_presentation_marker() {
    let tmp = tmp_db_path("stats_guild_defaults");
    let db = Db::open(&tmp, 2).unwrap();
    tokio_test_block_on(db.with_conn(|conn| {
        let marker: String = conn.query_row(
            "SELECT value FROM meta WHERE key='readable_log_defaults_v1'",
            (),
            |row| Ok(row.get::<String>(0)?),
        )?;
        assert_eq!(marker, "1");
        let mut stats = crate::defaults::default_commands()
            .into_iter()
            .find(|cmd| cmd.name == "stats")
            .unwrap();
        stats.category = "Utility".into();
        stats.permission = "everyone".into();
        stats.description =
            "This server's retained moderation counts (records, warns, bans).".into();
        for guild in [123, 124] {
            if guild == 123 {
                stats.aliases.clear();
            } else {
                stats.aliases = vec!["status".into()];
            }
            conn.execute_bounded(
                "INSERT INTO commands(guild_id,name,data) VALUES (?1,'stats',?2)",
                params![guild, serde_json::to_string(&stats)?],
                64 * 1024 * 1024,
            )?;
        }
        stats.description = "Operator customized Stats".into();
        conn.execute_bounded(
            "INSERT INTO commands(guild_id,name,data) VALUES (125,'stats',?1)",
            params![serde_json::to_string(&stats)?],
            64 * 1024 * 1024,
        )?;
        Ok(())
    }))
    .unwrap();
    let config_before = tokio_test_block_on(get_config_version(&db)).unwrap();
    let slash_before = tokio_test_block_on(get_slash_registry_version(&db)).unwrap();
    drop(db);

    let db = Db::open(&tmp, 2).unwrap();
    for guild in [123, 124] {
        let parts = tokio_test_block_on(load_config_parts(&db, guild)).unwrap();
        assert_eq!(parts.commands["stats"].permission, "admin");
        assert!(parts.commands["stats"].matches("status"));
    }
    let custom = tokio_test_block_on(load_config_parts(&db, 125)).unwrap();
    let shipped_stats = crate::defaults::default_commands()
        .into_iter()
        .find(|cmd| cmd.name == "stats")
        .expect("stats");
    assert_eq!(custom.commands["stats"].permission, "admin");
    assert_eq!(
        custom.commands["stats"].description,
        shipped_stats.description
    );
    assert_eq!(
        tokio_test_block_on(get_config_version(&db)).unwrap(),
        config_before + 1
    );
    assert_eq!(
        tokio_test_block_on(get_slash_registry_version(&db)).unwrap(),
        slash_before + 1
    );
    drop(db);

    let db = Db::open(&tmp, 2).unwrap();
    assert_eq!(
        tokio_test_block_on(get_config_version(&db)).unwrap(),
        config_before + 1
    );
    assert_eq!(
        tokio_test_block_on(get_slash_registry_version(&db)).unwrap(),
        slash_before + 1
    );
    drop(db);
    cleanup_db(&tmp);
}

#[test]
fn readable_stats_upgrade_does_not_claim_an_existing_status_alias() {
    let tmp = tmp_db_path("readable_status_collision");
    let db = Db::open(&tmp, 2).unwrap();
    tokio_test_block_on(db.with_conn(|conn| {
        conn.execute_bounded(
            "DELETE FROM meta WHERE key = 'readable_log_defaults_v1'",
            (),
            64 * 1024 * 1024,
        )?;
        let mut stats = crate::defaults::default_commands()
            .into_iter()
            .find(|c| c.name == "stats")
            .unwrap();
        stats.aliases.clear();
        conn.execute_bounded(
            "UPDATE commands SET data=?1 WHERE name='stats'",
            params![serde_json::to_string(&stats)?],
            64 * 1024 * 1024,
        )?;
        stats.name = "custom".into();
        stats.aliases = vec!["STATUS".into()];
        conn.execute_bounded(
            "INSERT INTO commands(guild_id,name,data) VALUES (123,'custom',?1)",
            params![serde_json::to_string(&stats)?],
            64 * 1024 * 1024,
        )?;
        Ok(())
    }))
    .unwrap();
    drop(db);
    let db = Db::open(&tmp, 2).unwrap();
    let parts = tokio_test_block_on(load_config_parts(&db, 123)).unwrap();
    assert!(
        parts.commands["stats"].matches("status"),
        "shipped built-in stats must keep its aliases regardless of stored rows"
    );
    assert!(
        !parts.commands["custom"].matches("status"),
        "reserved aliases must be stripped from custom commands"
    );
    // A missing global row must still resolve to the shipped built-in definition.
    tokio_test_block_on(db.with_conn(|conn| {
        conn.execute_bounded(
            "DELETE FROM commands WHERE name='stats'",
            (),
            64 * 1024 * 1024,
        )?;
        Ok(())
    }))
    .unwrap();
    drop(db);
    let db = Db::open(&tmp, 2).unwrap();
    let parts = tokio_test_block_on(load_config_parts(&db, 123)).unwrap();
    assert!(parts.commands["stats"].matches("status"));
    assert!(!parts.commands["custom"].matches("status"));
    drop(db);
    cleanup_db(&tmp);
}

/// Explain the production SQL, rejecting unbounded table/index scans. A scalar
/// EXISTS can include a single constant row; that is not a data-table scan.
pub(super) fn assert_index_plan(
    conn: &impl SqlExecutor,
    sql: &str,
    args: impl libsql::params::IntoParams + Send,
    ordered: bool,
) {
    let mut statement = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
    let plan = statement
        .query_map(args, |row| Ok(row.get::<String>(3)?))
        .unwrap()
        .collect::<Result<Vec<_>>>()
        .unwrap();
    assert!(
        plan.iter().any(|line| line.contains("SEARCH ")),
        "no index search: {plan:?}"
    );
    assert!(
        !plan
            .iter()
            .any(|line| line.starts_with("SCAN ") && line != "SCAN CONSTANT ROW"),
        "full scan: {plan:?}"
    );
    if ordered {
        assert!(
            !plan.iter().any(|line| line.contains("TEMP B-TREE")),
            "page requires sorting: {plan:?}"
        );
    }
}

#[test]
fn expired_ban_selection_puts_listed_guilds_last_in_list_order() {
    let tmp = tmp_db_path("expiry_last_guilds");
    let db = Db::open(&tmp, 2).unwrap();
    tokio_test_block_on(async {
        let mut bans = Vec::new();
        for (guild, expires_at) in [(10, 100), (11, 101), (12, 102)] {
            let enrollment = enroll_guild(&db, guild, 1).await.unwrap().unwrap();
            record_ban(&db, guild, 20, None, "timed").await.unwrap();
            let ban = active_ban_row(&db, guild, 20).await.unwrap().unwrap();
            set_ban_expiry(&db, enrollment, ban, 20, expires_at)
                .await
                .unwrap();
            bans.push(ban);
        }
        let next_skipping =
            async |skip_bans: Vec<i64>, skip_guilds: Vec<i64>, last_guilds: Vec<i64>| {
                next_expired_ban(&db, 200, skip_bans, skip_guilds, last_guilds)
                    .await
                    .unwrap()
                    .map(|due| due.enrollment.guild_id)
            };
        let next = async |skip_guilds: Vec<i64>, last_guilds: Vec<i64>| {
            next_skipping(Vec::new(), skip_guilds, last_guilds).await
        };
        // Unlisted guilds first by deadline, then listed guilds in list order;
        // listed guilds without a due ban are passed over in the same read.
        assert_eq!(next(Vec::new(), vec![10, 11]).await, Some(12));
        assert_eq!(next(vec![12], vec![10, 11]).await, Some(10));
        assert_eq!(next(vec![12], vec![99, 11, 10]).await, Some(11));
        assert_eq!(next(vec![11, 12], vec![98, 99, 10]).await, Some(10));
        assert_eq!(next(vec![10, 11, 12], vec![98, 99]).await, None);
        // A listed guild whose only due ban was deferred is passed over too.
        assert_eq!(
            next_skipping(vec![bans[0]], vec![12], vec![10, 11]).await,
            Some(11)
        );
        // Without retries, deferred bans and guilds are still skipped.
        assert_eq!(
            next_skipping(vec![bans[0]], vec![11], Vec::new()).await,
            Some(12)
        );
    });
    drop(db);
    cleanup_db(&tmp);
}

#[test]
fn ban_expiry_survives_restart_and_preserves_untimed_bans() {
    let tmp = tmp_db_path("ban_expiry");
    // Start on the pre-expiry schema, with an existing permanent ban.
    let legacy = Connection::open(&tmp).unwrap();
    apply_historical_core(&legacy, 0, 22);
    legacy
        .execute_bounded(
            "INSERT INTO bans(guild_id,user_id,created_at) VALUES(10,20,'2026-01-01T00:00:00Z')",
            (),
            4096,
        )
        .unwrap();
    apply_historical_core(&legacy, 22, CORE_BASELINE_VERSION);
    drop(legacy);
    let db = Db::open(&tmp, 2).unwrap();
    let enrollment = tokio_test_block_on(async {
        let enrollment = enroll_guild(&db, 10, 1).await.unwrap().unwrap();
        assert!(
            next_expired_ban(&db, i64::MAX, Vec::new(), Vec::new(), Vec::new())
                .await
                .unwrap()
                .is_none()
        );
        record_ban(&db, 10, 21, None, "temporary").await.unwrap();
        let ban = active_ban_row(&db, 10, 21).await.unwrap().unwrap();
        set_ban_expiry(&db, enrollment.clone(), ban, 21, 100)
            .await
            .unwrap();
        enrollment
    });
    drop(db);
    let db = Db::open(&tmp, 2).unwrap();
    tokio_test_block_on(async {
        assert!(
            next_expired_ban(&db, 99, Vec::new(), Vec::new(), Vec::new())
                .await
                .unwrap()
                .is_none()
        );
        let due = next_expired_ban(&db, 100, Vec::new(), Vec::new(), Vec::new())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(due.enrollment, enrollment);
        assert_eq!((due.user, due.expires_at), (21, 100));
        // Finding a due ban does not consume it; a deferred ID or guild is skipped.
        assert_eq!(
            next_expired_ban(&db, 100, Vec::new(), Vec::new(), Vec::new())
                .await
                .unwrap()
                .unwrap()
                .id,
            due.id
        );
        assert!(
            next_expired_ban(&db, 100, vec![due.id], Vec::new(), Vec::new())
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            next_expired_ban(&db, 100, Vec::new(), vec![10], Vec::new())
                .await
                .unwrap()
                .is_none()
        );
        assert!(claim_expired_ban(&db, &due).await.unwrap());
        assert!(!claim_expired_ban(&db, &due).await.unwrap());
        assert_eq!(
            expired_ban_state(&db, &due).await.unwrap(),
            ExpiredBanState::Current
        );
        assert!(
            next_expired_ban(&db, 100, Vec::new(), Vec::new(), Vec::new())
                .await
                .unwrap()
                .is_none()
        );
        // A deadline changed after it was found is not claimed.
        set_ban_expiry(&db, enrollment.clone(), due.id, 21, 150)
            .await
            .unwrap();
        assert!(!claim_expired_ban(&db, &due).await.unwrap());
        assert_eq!(
            next_expired_ban(&db, 150, Vec::new(), Vec::new(), Vec::new())
                .await
                .unwrap()
                .unwrap()
                .expires_at,
            150
        );
        record_ban(&db, 10, 22, None, "manual release")
            .await
            .unwrap();
        let ban = active_ban_row(&db, 10, 22).await.unwrap().unwrap();
        set_ban_expiry(&db, enrollment.clone(), ban, 22, 200)
            .await
            .unwrap();
        mark_unbanned(&db, 10, 22).await.unwrap();
        mark_unbanned(&db, 10, 21).await.unwrap();
        // A deadline captured for one ban never attaches to its replacement,
        // to another user's ban or to a lifted row.
        record_ban(&db, 10, 23, None, "timed").await.unwrap();
        let observed = active_ban_row(&db, 10, 23).await.unwrap().unwrap();
        mark_unbanned(&db, 10, 23).await.unwrap();
        assert!(
            set_ban_expiry(&db, enrollment.clone(), observed, 23, 300)
                .await
                .is_err()
        );
        record_ban(&db, 10, 23, None, "permanent replacement")
            .await
            .unwrap();
        let replacement = active_ban_row(&db, 10, 23).await.unwrap().unwrap();
        assert_ne!(replacement, observed);
        assert!(
            set_ban_expiry(&db, enrollment.clone(), observed, 23, 300)
                .await
                .is_err()
        );
        assert!(
            set_ban_expiry(&db, enrollment.clone(), replacement, 24, 300)
                .await
                .is_err()
        );
        assert!(
            next_expired_ban(&db, i64::MAX, Vec::new(), Vec::new(), Vec::new())
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            next_expired_ban(&db, 200, Vec::new(), Vec::new(), Vec::new())
                .await
                .unwrap()
                .is_none()
        );
    });
    drop(db);
    cleanup_db(&tmp);
}

#[test]
fn builtin_form_params_validate_through_rule_saves() {
    let tmp = tmp_db_path("builtin_form_params");
    let db = Db::open(&tmp, 2).unwrap();
    tokio_test_block_on(async {
        let scope =
            ConfigurationWriteScope::new(ConfigurationScope::Global, ConfigurationScope::Global)
                .unwrap();
        let max_messages = crate::types::AUTOMOD_VELOCITY_MAX_MESSAGES;
        for (id, key) in [
            ("mention_spam", "window_secs"),
            ("velocity", "window_secs"),
            ("velocity", "max_messages"),
            ("invite", "allowlist_codes"),
        ] {
            let mut rule = get_rule(&db, 0, id).await.unwrap().unwrap();
            let original = serde_json::to_value(&rule).unwrap();
            let invalid = match key {
                "allowlist_codes" => vec![
                    serde_json::json!("bad"),
                    serde_json::json!(true),
                    serde_json::json!({}),
                    serde_json::json!(["ok", 42]),
                    serde_json::json!(["ok", null]),
                ],
                "max_messages" => vec![
                    serde_json::json!(max_messages + 1),
                    serde_json::json!(u64::MAX),
                    serde_json::json!(-1),
                    serde_json::json!(1.5),
                    serde_json::json!("10"),
                ],
                _ => vec![
                    serde_json::json!(0),
                    serde_json::json!(601),
                    serde_json::json!(u64::MAX),
                    serde_json::json!(-1),
                    serde_json::json!(1.5),
                    serde_json::json!("10"),
                ],
            };
            for value in invalid {
                rule.params[key] = value;
                let error = upsert_enrolled_rule(&db, scope.clone(), id, &rule)
                    .await
                    .unwrap_err();
                assert!(
                    error.to_string().contains(match key {
                        "allowlist_codes" => "array of strings",
                        "max_messages" => "max_messages must be",
                        _ => "1–600 seconds",
                    }),
                    "{error}"
                );
                assert!(upsert_rule(&db, 0, id, &rule).await.is_err());
                assert_eq!(
                    serde_json::to_value(get_rule(&db, 0, id).await.unwrap().unwrap()).unwrap(),
                    original
                );
            }
            let valid = match key {
                "allowlist_codes" => vec![serde_json::json!([]), serde_json::json!(["code"])],
                "max_messages" => vec![serde_json::json!(0), serde_json::json!(max_messages)],
                _ => vec![serde_json::json!(1), serde_json::json!(600)],
            };
            for value in valid {
                rule.params[key] = value;
                upsert_enrolled_rule(&db, scope.clone(), id, &rule)
                    .await
                    .unwrap();
                assert_eq!(
                    get_rule(&db, 0, id).await.unwrap().unwrap().params,
                    rule.params
                );
            }
            // Missing legacy keys retain the runtime defaults (or empty invite list).
            rule.params = serde_json::json!({});
            upsert_enrolled_rule(&db, scope.clone(), id, &rule)
                .await
                .unwrap();
        }
    });
    drop(db);
    cleanup_db(&tmp);
}

#[test]
fn velocity_default_rows_start_in_dry_run_once_after_upgrade() {
    let tmp = tmp_db_path("velocity_dry_run_upgrade");
    let db = Db::open(&tmp, 2).unwrap();
    // A new install keeps the live shipped default.
    let fresh = tokio_test_block_on(get_rule(&db, 0, "velocity"))
        .unwrap()
        .unwrap();
    assert!(fresh.enabled && !fresh.dry_run);

    // Model a database written before the upgrade marker existed.
    let mut edited = fresh.clone();
    edited.params["max_messages"] = serde_json::json!(12);
    let mut relabeled = fresh.clone();
    relabeled.description = "Older shipped wording".into();
    // The shipped default written with its limit as a JSON float.
    let mut float_default = fresh.clone();
    float_default.params["max_messages"] = serde_json::json!(8.0);
    // Defaults that resolve from an omitted or invalid legacy limit.
    let mut omitted_limit = fresh.clone();
    omitted_limit.params = serde_json::json!({"window_secs": 10});
    let mut fractional_limit = fresh.clone();
    fractional_limit.params["max_messages"] = serde_json::json!(0.5);
    // A float limit resolves to the old default of 8, not to its value.
    let mut float_one = fresh.clone();
    float_one.params["max_messages"] = serde_json::json!(1.0);
    tokio_test_block_on(async {
        db.with_conn(|conn| {
            conn.execute_bounded(
                "DELETE FROM meta WHERE key = 'velocity_dry_run_upgrade_v1'",
                (),
                1024,
            )?;
            Ok(())
        })
        .await
        .unwrap();
        old_writer_rule(
            &db,
            123,
            "velocity",
            serde_json::to_value(&relabeled).unwrap(),
        )
        .await;
        old_writer_rule(&db, 124, "velocity", serde_json::to_value(&edited).unwrap()).await;
        old_writer_rule(
            &db,
            125,
            "velocity",
            serde_json::to_value(&float_default).unwrap(),
        )
        .await;
        for (guild, rule) in [
            (126, &omitted_limit),
            (127, &fractional_limit),
            (128, &float_one),
        ] {
            old_writer_rule(&db, guild, "velocity", serde_json::to_value(rule).unwrap()).await;
        }
    });
    let before = tokio_test_block_on(get_config_version(&db)).unwrap();
    drop(db);

    let db = Db::open(&tmp, 2).unwrap();
    for guild in [0, 123, 125, 126, 127, 128] {
        let rule = tokio_test_block_on(get_rule(&db, guild, "velocity"))
            .unwrap()
            .unwrap();
        assert!(rule.enabled && rule.dry_run, "guild {guild}");
    }
    assert_eq!(
        tokio_test_block_on(get_rule(&db, 123, "velocity"))
            .unwrap()
            .unwrap()
            .description,
        "Older shipped wording"
    );
    let kept = tokio_test_block_on(get_rule(&db, 124, "velocity"))
        .unwrap()
        .unwrap();
    assert_eq!(
        serde_json::to_value(&kept).unwrap(),
        serde_json::to_value(&edited).unwrap(),
        "an edited rule keeps its settings"
    );
    assert!(tokio_test_block_on(get_config_version(&db)).unwrap() > before);

    // The upgrade runs once: an operator who turns enforcement back on keeps it.
    let mut live = tokio_test_block_on(get_rule(&db, 0, "velocity"))
        .unwrap()
        .unwrap();
    live.dry_run = false;
    tokio_test_block_on(upsert_rule(&db, 0, "velocity", &live)).unwrap();
    drop(db);
    let db = Db::open(&tmp, 2).unwrap();
    assert!(
        !tokio_test_block_on(get_rule(&db, 0, "velocity"))
            .unwrap()
            .unwrap()
            .dry_run
    );
    drop(db);
    cleanup_db(&tmp);
}

fn clear_velocity_upgrade_marker(db: &Db) {
    tokio_test_block_on(db.with_conn(|conn| {
        conn.execute_bounded(
            "DELETE FROM meta WHERE key = 'velocity_dry_run_upgrade_v1'",
            (),
            1024,
        )?;
        Ok(())
    }))
    .unwrap();
}

#[test]
fn velocity_upgrade_covers_an_inherited_default_without_a_global_row() {
    let tmp = tmp_db_path("velocity_upgrade_no_global_row");
    let db = Db::open(&tmp, 2).unwrap();
    clear_velocity_upgrade_marker(&db);
    // A rules copy into global scope can leave no stored global velocity row;
    // servers then inherit the shipped default.
    tokio_test_block_on(db.with_conn(|conn| {
        conn.execute_bounded("DELETE FROM rules WHERE rule_id = 'velocity'", (), 1024)?;
        Ok(())
    }))
    .unwrap();
    assert!(
        !tokio_test_block_on(load_config_parts(&db, 123))
            .unwrap()
            .rules["velocity"]
            .dry_run
    );
    drop(db);

    let db = Db::open(&tmp, 2).unwrap();
    let inherited = tokio_test_block_on(load_config_parts(&db, 123))
        .unwrap()
        .rules
        .remove("velocity")
        .unwrap();
    assert!(inherited.enabled && inherited.dry_run);
    assert!(
        tokio_test_block_on(get_rule(&db, 0, "velocity"))
            .unwrap()
            .unwrap()
            .dry_run
    );
    drop(db);
    cleanup_db(&tmp);
}

#[test]
fn global_copy_after_the_upgrade_keeps_velocity_in_dry_run() {
    let effective = |db: &Db, guild: i64| {
        tokio_test_block_on(load_config_parts(db, guild))
            .unwrap()
            .rules
            .remove("velocity")
            .unwrap()
    };
    // A new install never upgraded, so a missing global row stays live.
    let tmp = tmp_db_path("velocity_copy_fresh");
    let db = Db::open(&tmp, 2).unwrap();
    tokio_test_block_on(crate::db::copy_guild_config(
        &db,
        10,
        0,
        vec!["rules".into()],
    ))
    .unwrap();
    assert!(!effective(&db, 123).dry_run);
    drop(db);
    cleanup_db(&tmp);

    let tmp = tmp_db_path("velocity_copy_upgraded");
    let db = Db::open(&tmp, 2).unwrap();
    clear_velocity_upgrade_marker(&db);
    drop(db);
    let db = Db::open(&tmp, 2).unwrap();
    assert!(effective(&db, 123).dry_run);
    // Server 10 only inherits velocity, so the copy removes the global row.
    tokio_test_block_on(crate::db::copy_guild_config(
        &db,
        10,
        0,
        vec!["rules".into()],
    ))
    .unwrap();
    assert!(
        tokio_test_block_on(get_rule(&db, 0, "velocity"))
            .unwrap()
            .is_none()
    );
    assert!(effective(&db, 123).dry_run, "immediately after the copy");
    assert!(
        tokio_test_block_on(load_web_config_snapshot(&db, 123))
            .unwrap()
            .velocity_default_dry_run
    );
    let (layers, default) = tokio_test_block_on(get_enrolled_builtin_rule(
        &db,
        ConfigurationScope::Global,
        "velocity",
    ))
    .unwrap();
    assert!(layers.global.is_none() && default.dry_run);
    drop(db);
    let db = Db::open(&tmp, 2).unwrap();
    assert!(effective(&db, 123).dry_run, "after reopen");
    assert!(
        tokio_test_block_on(get_rule(&db, 0, "velocity"))
            .unwrap()
            .unwrap()
            .dry_run
    );

    // An explicit live setting is still honored.
    let mut live = effective(&db, 0);
    live.dry_run = false;
    tokio_test_block_on(upsert_rule(&db, 0, "velocity", &live)).unwrap();
    drop(db);
    let db = Db::open(&tmp, 2).unwrap();
    assert!(!effective(&db, 123).dry_run);
    drop(db);
    cleanup_db(&tmp);
}

#[test]
fn velocity_upgrade_leaves_a_fenced_guild_unchanged() {
    use crate::db::guild_stores::{StoreId, StorePolicy, register_store};
    let tmp = tmp_db_path("velocity_upgrade_fenced_guild");
    let db = Db::open(&tmp, 2).unwrap();
    clear_velocity_upgrade_marker(&db);
    let shipped = tokio_test_block_on(get_rule(&db, 0, "velocity"))
        .unwrap()
        .unwrap();
    tokio_test_block_on(async {
        for guild in [123, 124] {
            old_writer_rule(
                &db,
                guild,
                "velocity",
                serde_json::to_value(&shipped).unwrap(),
            )
            .await;
        }
        let destination = StoreId::parse(&format!("{:032x}", 9u128)).unwrap();
        register_store(&db, destination, StorePolicy::Shared)
            .await
            .unwrap();
        db.with_conn(|conn| {
            conn.execute_bounded(
                "INSERT INTO guild_write_fences(guild_id,generation,phase,destination_store_id,destination_revision,created_at)
                 VALUES(123,?1,'freeze',?1,?1,unixepoch())",
                params![format!("{:032x}", 9u128)],
                65_536,
            )?;
            Ok(())
        })
        .await
        .unwrap();
    });
    drop(db);

    let db = Db::open(&tmp, 2).unwrap();
    let fenced = tokio_test_block_on(get_rule(&db, 123, "velocity"))
        .unwrap()
        .unwrap();
    assert_eq!(
        serde_json::to_value(&fenced).unwrap(),
        serde_json::to_value(&shipped).unwrap(),
        "a fenced guild's configuration stays frozen"
    );
    for guild in [0, 124] {
        assert!(
            tokio_test_block_on(get_rule(&db, guild, "velocity"))
                .unwrap()
                .unwrap()
                .dry_run,
            "guild {guild}"
        );
    }
    drop(db);
    cleanup_db(&tmp);
}

#[test]
fn invite_description_upgrade_is_exact_and_once() {
    use crate::defaults::OLD_INVITE_DESCRIPTION as OLD;
    let tmp = tmp_db_path("invite_description_upgrade");
    let db = Db::open(&tmp, 2).unwrap();
    tokio_test_block_on(db.with_conn(|conn| {
        conn.execute_bounded(
            "DELETE FROM meta WHERE key = 'invite_description_v1'",
            (),
            64 * 1024 * 1024,
        )?;
        let mut rule = crate::defaults::default_rules()
            .into_iter()
            .find(|r| r.name == "Invite links")
            .unwrap();
        rule.enabled = false;
        rule.params = serde_json::json!({"allowlist_guilds": ["123"], "operator_key": true});
        for guild in [0, 123, 456] {
            rule.description = if guild == 456 {
                "My custom invite guidance"
            } else {
                OLD
            }
            .into();
            conn.execute_bounded(
                "INSERT OR REPLACE INTO rules(guild_id, rule_id, data) VALUES (?1, 'invite', ?2)",
                params![guild, serde_json::to_string(&rule)?],
                64 * 1024 * 1024,
            )?;
        }
        Ok(())
    }))
    .unwrap();
    let before = tokio_test_block_on(get_config_version(&db)).unwrap();
    let slash_before = tokio_test_block_on(get_slash_registry_version(&db)).unwrap();
    drop(db);
    let db = Db::open(&tmp, 2).unwrap();
    let current = crate::defaults::default_rules()
        .into_iter()
        .find(|r| r.name == "Invite links")
        .unwrap();
    for guild in [0, 123, 456] {
        let rule = tokio_test_block_on(get_rule(&db, guild, "invite"))
            .unwrap()
            .unwrap();
        assert_eq!(
            rule.description,
            if guild == 456 {
                "My custom invite guidance"
            } else {
                &current.description
            }
        );
        assert!(!rule.enabled);
        assert_eq!(
            rule.params,
            serde_json::json!({"allowlist_guilds": ["123"], "operator_key": true})
        );
        assert_eq!(
            serde_json::to_value(rule.actions).unwrap(),
            serde_json::to_value(&current.actions).unwrap()
        );
    }
    assert_eq!(
        tokio_test_block_on(get_config_version(&db)).unwrap(),
        before + 1
    );
    assert_eq!(
        tokio_test_block_on(get_slash_registry_version(&db)).unwrap(),
        slash_before
    );
    // A custom description saved after migration stays operator-owned.
    tokio_test_block_on(async {
        let mut rule = get_rule(&db, 0, "invite").await.unwrap().unwrap();
        rule.description = "My post-upgrade custom wording".into();
        upsert_rule(&db, 0, "invite", &rule).await.unwrap();
    });
    let after = tokio_test_block_on(get_config_version(&db)).unwrap();
    drop(db);
    let db = Db::open(&tmp, 2).unwrap();
    assert_eq!(
        tokio_test_block_on(get_rule(&db, 0, "invite"))
            .unwrap()
            .unwrap()
            .description,
        "My post-upgrade custom wording"
    );
    assert_eq!(tokio_test_block_on(get_config_version(&db)).unwrap(), after);
    drop(db);
    cleanup_db(&tmp);
}

// Read storage directly so effective read normalization cannot hide a missing repair.
async fn stored_rule_json(db: &Db, guild: i64, id: &str) -> serde_json::Value {
    let id = id.to_owned();
    db.with_conn(move |conn| {
        let json: String = conn.query_row(
            "SELECT data FROM rules WHERE guild_id = ?1 AND rule_id = ?2",
            params![guild, id],
            |row| Ok(row.get(0)?),
        )?;
        Ok(serde_json::from_str(&json)?)
    })
    .await
    .unwrap()
}

async fn old_writer_rule(db: &Db, guild: i64, id: &str, json: serde_json::Value) {
    let id = id.to_owned();
    db.with_conn(move |conn| {
        // Model an older binary: deliberately bypass the new save/copy guard.
        conn.execute_rows(
            "INSERT OR REPLACE INTO rules(guild_id, rule_id, data) VALUES (?1, ?2, ?3)",
            params![guild, id, serde_json::to_string(&json)?],
            1,
        )?;
        Ok(())
    })
    .await
    .unwrap();
}

#[test]
fn invite_description_reapplies_after_old_writer_and_marker() {
    use crate::defaults::{INVITE_DESCRIPTION as CURRENT, OLD_INVITE_DESCRIPTION as OLD};
    let tmp = tmp_db_path("invite_reapply");
    let mut db = Db::open(&tmp, 2).unwrap();
    for round in 0..2 {
        let mut expected = Vec::new();
        tokio_test_block_on(async {
            db.with_conn(|conn| {
                assert!(meta_string_conn(conn, "invite_description_v1")?.is_some());
                Ok(())
            })
            .await
            .unwrap();
            let base = get_rule(&db, 0, "invite").await.unwrap().unwrap();
            for (guild, description) in [
                (0, OLD),
                (123, OLD),
                (456, "Custom guidance"),
                (789, CURRENT),
                (999, &format!("{OLD} ")),
            ] {
                let mut json = serde_json::to_value(&base).unwrap();
                json["description"] = serde_json::json!(description);
                json["enabled"] = serde_json::json!(false);
                json["params"] = serde_json::json!({"operator_key": round});
                json["actions"][0]["reason"] = serde_json::json!("Preserved action");
                json["whitelist_users"] = serde_json::json!([12345]);
                json["future_field"] = serde_json::json!({"preserved": true});
                old_writer_rule(&db, guild, "invite", json.clone()).await;
                if description == OLD {
                    json["description"] = serde_json::json!(CURRENT);
                }
                expected.push((guild, "invite", json));
            }
            let mut other = serde_json::to_value(&base).unwrap();
            other["description"] = serde_json::json!(OLD);
            old_writer_rule(&db, 123, "velocity", other.clone()).await;
            expected.push((123, "velocity", other));
        });
        let before = tokio_test_block_on(get_primary_versions(&db)).unwrap();
        drop(db);
        db = Db::open(&tmp, 2).unwrap();
        tokio_test_block_on(async {
            for (guild, id, json) in &expected {
                assert_eq!(
                    stored_rule_json(&db, *guild, id).await,
                    *json,
                    "round {round}, {guild}/{id}"
                );
            }
            let after = get_primary_versions(&db).await.unwrap();
            assert_eq!(after.config, before.config + 1);
            assert_ne!(after.config_revision, before.config_revision);
            assert_eq!(after.slash, before.slash);
            assert_eq!(after.slash_revision, before.slash_revision);
        });
        let repaired = tokio_test_block_on(get_primary_versions(&db)).unwrap();
        drop(db);
        db = Db::open(&tmp, 2).unwrap();
        tokio_test_block_on(async {
            for (guild, id, json) in &expected {
                assert_eq!(stored_rule_json(&db, *guild, id).await, *json);
            }
            let after = get_primary_versions(&db).await.unwrap();
            assert_eq!(after.config, repaired.config);
            assert_eq!(after.config_revision, repaired.config_revision);
            assert_eq!(after.slash, repaired.slash);
            assert_eq!(after.slash_revision, repaired.slash_revision);
        });
    }
    drop(db);
    cleanup_db(&tmp);
}

#[test]
fn invite_description_old_writer_reads_are_marker_gated_without_restart() {
    use crate::defaults::{INVITE_DESCRIPTION as CURRENT, OLD_INVITE_DESCRIPTION as OLD};
    let tmp = tmp_db_path("invite_old_writer_reads");
    let db = Db::open(&tmp, 2).unwrap();
    tokio_test_block_on(async {
        let scope = ConfigurationScope::Guild(enroll_guild(&db, 123, 100).await.unwrap().unwrap());
        let base = get_rule(&db, 0, "invite").await.unwrap().unwrap();
        for marker in [false, true] {
            db.with_conn(move |conn| {
                conn.execute_reclaim("DELETE FROM meta WHERE key = 'invite_description_v1'", ())?;
                if marker {
                    write_meta_string_conn(conn, "invite_description_v1", "1")?;
                }
                Ok(())
            })
            .await
            .unwrap();
            // Repeat old writes and reads on the same open process.
            for _ in 0..2 {
                for description in [OLD, CURRENT, "Custom guidance", &format!("{OLD} ")] {
                    let mut rule = base.clone();
                    rule.description = description.into();
                    rule.enabled = false;
                    rule.params = serde_json::json!({"allowlist_codes": ["keep-code"]});
                    rule.actions[0].reason = "Preserved action".into();
                    rule.whitelist_users = vec![12345];
                    let stored = serde_json::to_value(&rule).unwrap();
                    for guild in [0, 123] {
                        old_writer_rule(&db, guild, "invite", stored.clone()).await;
                        old_writer_rule(&db, guild, "velocity", stored.clone()).await;
                    }
                    let before = get_primary_versions(&db).await.unwrap();
                    if marker && description == OLD {
                        rule.description = CURRENT.into();
                    }
                    let expected = serde_json::to_value(&rule).unwrap();
                    for guild in [0, 123] {
                        assert_eq!(
                            serde_json::to_value(
                                get_rule(&db, guild, "invite").await.unwrap().unwrap()
                            )
                            .unwrap(),
                            expected
                        );
                        let rows = list_rules(&db, guild).await.unwrap();
                        let invite = rows.iter().find(|(id, _)| id == "invite").unwrap();
                        assert_eq!(serde_json::to_value(&invite.1).unwrap(), expected);
                        assert_eq!(
                            serde_json::to_value(
                                get_rule(&db, guild, "velocity").await.unwrap().unwrap()
                            )
                            .unwrap(),
                            stored
                        );
                        assert_eq!(
                            stored_rule_json(&db, guild, "invite").await,
                            stored,
                            "reads must not write"
                        );
                        let parts = load_config_parts(&db, guild).await.unwrap();
                        assert_eq!(
                            serde_json::to_value(&parts.rules["invite"]).unwrap(),
                            expected
                        );
                        let target = if guild == 0 {
                            ConfigurationScope::Global
                        } else {
                            scope.clone()
                        };
                        let layers = get_enrolled_rule(&db, target.clone(), "invite")
                            .await
                            .unwrap();
                        assert_eq!(
                            serde_json::to_value(layers.guild.unwrap()).unwrap(),
                            expected
                        );
                        assert_eq!(
                            serde_json::to_value(layers.global.unwrap()).unwrap(),
                            expected
                        );
                        let snapshot = load_enrolled_web_config_snapshot(&db, target)
                            .await
                            .unwrap();
                        assert_eq!(
                            serde_json::to_value(&snapshot.guild_rules["invite"]).unwrap(),
                            expected
                        );
                        assert_eq!(
                            serde_json::to_value(&snapshot.global_rules["invite"]).unwrap(),
                            expected
                        );
                        assert_eq!(
                            serde_json::to_value(&snapshot.guild_rules["velocity"]).unwrap(),
                            stored
                        );
                    }
                    let after = get_primary_versions(&db).await.unwrap();
                    assert_eq!(after.config, before.config);
                    assert_eq!(after.config_revision, before.config_revision);
                    assert_eq!(after.slash, before.slash);
                    assert_eq!(after.slash_revision, before.slash_revision);
                }
            }
        }
    });
    drop(db);
    cleanup_db(&tmp);
}

// Exercise every built-in rule-save entry point used by callers/control dispatch.
async fn save_invite_fixture(db: &Db, mode: &str, rule: &RuleDef) {
    save_rule_fixture(db, mode, "invite", rule).await.unwrap();
}

async fn save_rule_fixture(db: &Db, mode: &str, id: &str, rule: &RuleDef) -> Result<()> {
    let guild = ConfigurationScope::Guild(guild_enrollment(db, 123).await.unwrap().unwrap());
    match mode {
        "direct-global" => upsert_rule(db, 0, id, rule).await,
        "direct-guild" => upsert_rule(db, 123, id, rule).await,
        "enrolled-global" | "enrolled-guild" | "new-override" => {
            let target = if mode == "enrolled-global" {
                ConfigurationScope::Global
            } else {
                guild.clone()
            };
            upsert_enrolled_rule(
                db,
                ConfigurationWriteScope::new(guild, target).unwrap(),
                id,
                rule,
            )
            .await
            .map(|_| ())
        }
        "global-clear" => upsert_global_rule_and_clear_enrolled_override(db, guild, id, rule)
            .await
            .map(|_| ()),
        _ => panic!("unknown save fixture"),
    }
}

#[test]
fn legacy_velocity_limit_survives_saves_that_keep_it() {
    for mode in INVITE_SAVE_MODES {
        let tmp = tmp_db_path("legacy_velocity_limit");
        let db = Db::open(&tmp, 2).unwrap();
        tokio_test_block_on(async {
            enroll_guild(&db, 123, 100).await.unwrap().unwrap();
            let mut legacy = get_rule(&db, 0, "velocity").await.unwrap().unwrap();
            legacy.params["max_messages"] = serde_json::json!(5000);
            // Only the global row is stored, so guild modes save a first override.
            old_writer_rule(&db, 0, "velocity", serde_json::to_value(&legacy).unwrap()).await;

            legacy.enabled = false;
            save_rule_fixture(&db, mode, "velocity", &legacy)
                .await
                .unwrap_or_else(|error| panic!("{mode}: unchanged limit refused: {error:#}"));
            let target = if mode.ends_with("global") || mode == "global-clear" {
                0
            } else {
                123
            };
            let saved = get_rule(&db, target, "velocity").await.unwrap().unwrap();
            assert!(!saved.enabled, "{mode}");
            assert_eq!(saved.params["max_messages"], 5000, "{mode}");

            legacy.params["max_messages"] = serde_json::json!(5001);
            let error = save_rule_fixture(&db, mode, "velocity", &legacy)
                .await
                .unwrap_err();
            assert!(
                error.to_string().contains("max_messages must be"),
                "{mode}: {error}"
            );
            let kept = get_rule(&db, target, "velocity").await.unwrap().unwrap();
            assert_eq!(kept.params["max_messages"], 5000, "{mode}");
        });
        drop(db);
        cleanup_db(&tmp);
    }
}

#[test]
fn a_browser_rounded_legacy_velocity_limit_keeps_the_stored_value() {
    let tmp = tmp_db_path("legacy_velocity_rounded");
    let db = Db::open(&tmp, 2).unwrap();
    tokio_test_block_on(async {
        let scope =
            ConfigurationWriteScope::new(ConfigurationScope::Global, ConfigurationScope::Global)
                .unwrap();
        let mut rule = get_rule(&db, 0, "velocity").await.unwrap().unwrap();
        // 2^53 + 1 cannot round-trip through a JavaScript number.
        rule.params["max_messages"] = serde_json::json!(9_007_199_254_740_993u64);
        old_writer_rule(&db, 0, "velocity", serde_json::to_value(&rule).unwrap()).await;

        rule.enabled = false;
        rule.params["max_messages"] = serde_json::json!(9_007_199_254_740_992u64);
        upsert_enrolled_rule(&db, scope.clone(), "velocity", &rule)
            .await
            .unwrap();
        let saved = get_rule(&db, 0, "velocity").await.unwrap().unwrap();
        assert!(!saved.enabled);
        assert_eq!(saved.params["max_messages"], 9_007_199_254_740_993u64);

        // A different over-limit value is still a new limit.
        rule.params["max_messages"] = serde_json::json!(9_007_199_254_741_000u64);
        assert!(
            upsert_enrolled_rule(&db, scope.clone(), "velocity", &rule)
                .await
                .is_err()
        );

        // A stored u64::MAX comes back from a browser above u64::MAX.
        rule.params["max_messages"] = serde_json::json!(u64::MAX);
        old_writer_rule(&db, 0, "velocity", serde_json::to_value(&rule).unwrap()).await;
        rule.params["max_messages"] = serde_json::from_str("18446744073709552000").unwrap();
        upsert_enrolled_rule(&db, scope.clone(), "velocity", &rule)
            .await
            .unwrap();
        let saved = get_rule(&db, 0, "velocity").await.unwrap().unwrap();
        assert_eq!(saved.params["max_messages"], u64::MAX);

        // A stored 1.0 resolves to the default of 8; a browser sends it back
        // as 1, which must not become a stricter limit.
        rule.params["max_messages"] = serde_json::json!(1.0);
        old_writer_rule(&db, 0, "velocity", serde_json::to_value(&rule).unwrap()).await;
        rule.params["max_messages"] = serde_json::json!(1);
        upsert_enrolled_rule(&db, scope.clone(), "velocity", &rule)
            .await
            .unwrap();
        let saved = get_rule(&db, 0, "velocity").await.unwrap().unwrap();
        assert_eq!(saved.params["max_messages"], serde_json::json!(1.0));
        assert_eq!(crate::types::velocity_max_messages(&saved.params), 8);

        // An older writer could store an over-limit value as a JSON float.
        rule.params["max_messages"] = serde_json::json!(1e30);
        old_writer_rule(&db, 0, "velocity", serde_json::to_value(&rule).unwrap()).await;
        rule.params["max_messages"] =
            serde_json::from_str("1000000000000000000000000000000").unwrap();
        upsert_enrolled_rule(&db, scope.clone(), "velocity", &rule)
            .await
            .unwrap();
        let saved = get_rule(&db, 0, "velocity").await.unwrap().unwrap();
        assert_eq!(saved.params["max_messages"], serde_json::json!(1e30));
    });
    drop(db);
    cleanup_db(&tmp);
}

#[test]
fn saving_a_server_velocity_rule_as_global_keeps_its_legacy_limit() {
    let tmp = tmp_db_path("legacy_velocity_promote");
    let db = Db::open(&tmp, 2).unwrap();
    tokio_test_block_on(async {
        enroll_guild(&db, 123, 100).await.unwrap().unwrap();
        let mut rule = get_rule(&db, 0, "velocity").await.unwrap().unwrap();
        let integer = serde_json::json!(1);
        let float = serde_json::json!(1.0);
        // Both source limits reach the writer as the same browser number.
        let mut promoted = Vec::new();
        for (destination, source) in [(&integer, &float), (&float, &integer)] {
            rule.params["max_messages"] = destination.clone();
            old_writer_rule(&db, 0, "velocity", serde_json::to_value(&rule).unwrap()).await;
            rule.params["max_messages"] = source.clone();
            old_writer_rule(&db, 123, "velocity", serde_json::to_value(&rule).unwrap()).await;
            rule.params["max_messages"] = integer.clone();
            save_rule_fixture(&db, "global-clear", "velocity", &rule)
                .await
                .unwrap();
            let global = get_rule(&db, 0, "velocity").await.unwrap().unwrap();
            promoted.push((
                global.params["max_messages"].clone(),
                crate::types::velocity_max_messages(&global.params),
            ));
            assert!(get_rule(&db, 123, "velocity").await.unwrap().is_none());
        }
        assert_eq!(promoted, [(float, 8), (integer, 1)]);

        // Without an override, the editor shows the global value.
        rule.params["max_messages"] = serde_json::json!(1.0);
        old_writer_rule(&db, 0, "velocity", serde_json::to_value(&rule).unwrap()).await;
        rule.params["max_messages"] = serde_json::json!(1);
        save_rule_fixture(&db, "global-clear", "velocity", &rule)
            .await
            .unwrap();
        let global = get_rule(&db, 0, "velocity").await.unwrap().unwrap();
        assert_eq!(crate::types::velocity_max_messages(&global.params), 8);

        // A present override can use the built-in fallback by omitting its limit.
        rule.params["max_messages"] = serde_json::json!(1);
        old_writer_rule(&db, 0, "velocity", serde_json::to_value(&rule).unwrap()).await;
        rule.params.as_object_mut().unwrap().remove("max_messages");
        old_writer_rule(&db, 123, "velocity", serde_json::to_value(&rule).unwrap()).await;
        save_rule_fixture(&db, "global-clear", "velocity", &rule)
            .await
            .unwrap();
        let global = get_rule(&db, 0, "velocity").await.unwrap().unwrap();
        assert!(global.params.get("max_messages").is_none());
        assert_eq!(crate::types::velocity_max_messages(&global.params), 8);
    });
    drop(db);
    cleanup_db(&tmp);
}

#[test]
fn everything_copy_keeps_a_legacy_velocity_limit() {
    let tmp = tmp_db_path("legacy_velocity_copy");
    let db = Db::open(&tmp, 2).unwrap();
    tokio_test_block_on(async {
        let mut legacy = get_rule(&db, 0, "velocity").await.unwrap().unwrap();
        legacy.enabled = false;
        legacy.params["max_messages"] = serde_json::json!(5000);
        old_writer_rule(&db, 10, "velocity", serde_json::to_value(&legacy).unwrap()).await;
        let mut ban = crate::defaults::default_commands()
            .into_iter()
            .find(|cmd| cmd.name == "ban")
            .expect("ban");
        ban.description = "server ban".into();
        upsert_command(&db, 10, "ban", &ban).await.unwrap();
        // A legacy row must not abort the whole copy of unrelated sections.
        crate::db::copy_guild_config(&db, 10, 11, vec!["all".into()])
            .await
            .unwrap();
        let copied = get_rule(&db, 11, "velocity").await.unwrap().unwrap();
        assert_eq!(
            serde_json::to_value(&copied).unwrap(),
            serde_json::to_value(&legacy).unwrap()
        );
        let command = get_command_row(&db, 11, "ban").await.unwrap().unwrap();
        assert_eq!(command.description, "server ban");
    });
    drop(db);
    cleanup_db(&tmp);
}

const INVITE_SAVE_MODES: [&str; 6] = [
    "direct-global",
    "direct-guild",
    "enrolled-global",
    "enrolled-guild",
    "new-override",
    "global-clear",
];

#[test]
fn invite_description_stale_save_survives_upgrade_and_reopen() {
    use crate::defaults::OLD_INVITE_DESCRIPTION as OLD;
    for mode in INVITE_SAVE_MODES {
        let tmp = tmp_db_path("invite_stale_save");
        let db = Db::open(&tmp, 2).unwrap();
        tokio_test_block_on(async {
            enroll_guild(&db, 123, 100).await.unwrap().unwrap();
            db.with_conn(|conn| {
                conn.execute_bounded(
                    "DELETE FROM meta WHERE key = 'invite_description_v1'", (), 1024,
                )?;
                let mut rule = crate::defaults::default_rules()
                    .into_iter().find(|r| r.name == "Invite links").unwrap();
                rule.description = OLD.into();
                for guild in [0, 123] {
                    conn.execute_bounded(
                        "INSERT OR REPLACE INTO rules(guild_id, rule_id, data) VALUES (?1, 'invite', ?2)",
                        params![guild, serde_json::to_string(&rule)?], 64 * 1024,
                    )?;
                }
                Ok(())
            }).await.unwrap();
        });
        // The editor loads before the bot's one-time bootstrap upgrade.
        let mut stale = tokio_test_block_on(get_rule(&db, 123, "invite"))
            .unwrap()
            .unwrap();
        assert_eq!(stale.description, OLD);
        drop(db);
        let db = Db::open(&tmp, 2).unwrap();
        let current = tokio_test_block_on(get_rule(&db, 0, "invite"))
            .unwrap()
            .unwrap()
            .description;
        assert_ne!(current, OLD);
        stale.enabled = false;
        stale.params = serde_json::json!({"allowlist_codes": ["kept-code"]});
        stale.actions[0].reason = "Operator's changed action".into();
        let target = if matches!(mode, "direct-global" | "enrolled-global" | "global-clear") {
            0
        } else {
            123
        };
        tokio_test_block_on(async {
            if mode == "new-override" {
                delete_rule(&db, 123, "invite").await.unwrap();
            }
            save_invite_fixture(&db, mode, &stale).await;
            let saved = get_rule(&db, target, "invite").await.unwrap().unwrap();
            assert_eq!(saved.description, current, "{mode}");
            let mut expected = stale.clone();
            expected.description = current.clone();
            assert_eq!(
                serde_json::to_value(saved).unwrap(),
                serde_json::to_value(expected).unwrap(),
                "{mode}"
            );
            db.with_conn(|conn| {
                assert!(meta_string_conn(conn, "invite_description_v1")?.is_some());
                Ok(())
            })
            .await
            .unwrap();
            if mode == "global-clear" {
                assert!(get_rule(&db, 123, "invite").await.unwrap().is_none());
            }
        });
        let version = tokio_test_block_on(get_config_version(&db)).unwrap();
        drop(db);
        let db = Db::open(&tmp, 2).unwrap();
        assert_eq!(
            tokio_test_block_on(get_rule(&db, target, "invite"))
                .unwrap()
                .unwrap()
                .description,
            current,
            "{mode}"
        );
        assert_eq!(
            tokio_test_block_on(get_config_version(&db)).unwrap(),
            version
        );
        drop(db);
        cleanup_db(&tmp);
    }
}

#[test]
fn invite_description_stale_save_retains_post_upgrade_custom_guidance() {
    use crate::defaults::OLD_INVITE_DESCRIPTION;
    for mode in INVITE_SAVE_MODES {
        let tmp = tmp_db_path("invite_stale_custom");
        let db = Db::open(&tmp, 2).unwrap();
        tokio_test_block_on(async {
            enroll_guild(&db, 123, 100).await.unwrap().unwrap();
            let mut old = get_rule(&db, 0, "invite").await.unwrap().unwrap();
            old.description = OLD_INVITE_DESCRIPTION.into();
            db.with_conn(move |conn| {
                conn.execute_bounded("DELETE FROM meta WHERE key = 'invite_description_v1'", (), 1024)?;
                for guild in [0, 123] {
                    conn.execute_bounded(
                        "INSERT OR REPLACE INTO rules(guild_id, rule_id, data) VALUES (?1, 'invite', ?2)",
                        params![guild, serde_json::to_string(&old)?], 64 * 1024,
                    )?;
                }
                Ok(())
            }).await.unwrap();
        });
        let mut stale = tokio_test_block_on(get_rule(&db, 123, "invite"))
            .unwrap()
            .unwrap();
        drop(db);
        let db = Db::open(&tmp, 2).unwrap();
        tokio_test_block_on(async {
            db.with_conn(|conn| {
                assert!(meta_string_conn(conn, "invite_description_v1")?.is_some());
                Ok(())
            })
            .await
            .unwrap();
            let mut custom = stale.clone();
            custom.description = "Post-upgrade operator guidance".into();
            save_invite_fixture(&db, mode, &custom).await;
            stale.enabled = false;
            stale.params = serde_json::json!({"allowlist_codes": ["kept-code"]});
            stale.actions[0].reason = "Changed stale action".into();
            save_invite_fixture(&db, mode, &stale).await;
            let target = if matches!(mode, "direct-global" | "enrolled-global" | "global-clear") {
                0
            } else {
                123
            };
            let saved = get_rule(&db, target, "invite").await.unwrap().unwrap();
            let mut expected = stale.clone();
            expected.description = custom.description;
            assert_eq!(
                serde_json::to_value(saved).unwrap(),
                serde_json::to_value(expected).unwrap(),
                "{mode}"
            );
        });
        drop(db);
        cleanup_db(&tmp);
    }
}

#[test]
fn invite_description_save_preserves_custom_and_current_on_fresh_install() {
    for mode in INVITE_SAVE_MODES {
        let tmp = tmp_db_path("invite_description_save_edges");
        let db = Db::open(&tmp, 2).unwrap();
        tokio_test_block_on(async {
            enroll_guild(&db, 123, 100).await.unwrap().unwrap();
            let mut rule = get_rule(&db, 0, "invite").await.unwrap().unwrap();
            let current = rule.description.clone();
            let target = if matches!(mode, "direct-global" | "enrolled-global" | "global-clear") {
                0
            } else {
                123
            };
            // No upgrade was needed: a fresh install already has the current text.
            for description in [
                current.as_str(),
                "My custom invite guidance",
                current.as_str(),
            ] {
                rule.description = description.into();
                save_invite_fixture(&db, mode, &rule).await;
                assert_eq!(
                    get_rule(&db, target, "invite")
                        .await
                        .unwrap()
                        .unwrap()
                        .description,
                    description,
                    "{mode}"
                );
            }
        });
        drop(db);
        cleanup_db(&tmp);
    }
}

#[test]
fn invite_description_save_guard_is_exact_and_checks_stored_text_without_marker() {
    use crate::defaults::{INVITE_DESCRIPTION, OLD_INVITE_DESCRIPTION};
    let tmp = tmp_db_path("invite_description_guard");
    let db = Db::open(&tmp, 2).unwrap();
    tokio_test_block_on(async {
        let mut rule = get_rule(&db, 0, "invite").await.unwrap().unwrap();
        db.with_conn(|conn| {
            conn.execute_bounded(
                "DELETE FROM meta WHERE key = 'invite_description_v1'",
                (),
                1024,
            )?;
            Ok(())
        })
        .await
        .unwrap();
        // A row already holding the upgraded text is protected even without the marker.
        rule.description = OLD_INVITE_DESCRIPTION.into();
        upsert_rule(&db, 0, "invite", &rule).await.unwrap();
        assert_eq!(
            get_rule(&db, 0, "invite")
                .await
                .unwrap()
                .unwrap()
                .description,
            INVITE_DESCRIPTION
        );
        // A pre-upgrade/new row without the marker is not silently migrated by saves.
        upsert_rule(&db, 123, "invite", &rule).await.unwrap();
        assert_eq!(
            get_rule(&db, 123, "invite")
                .await
                .unwrap()
                .unwrap()
                .description,
            OLD_INVITE_DESCRIPTION
        );
        db.with_conn(|conn| write_meta_string_conn(conn, "invite_description_v1", "1"))
            .await
            .unwrap();
        // Neither a near-match string nor another rule ID is the obsolete shipped default.
        rule.description = format!("{OLD_INVITE_DESCRIPTION} ");
        upsert_rule(&db, 0, "invite", &rule).await.unwrap();
        assert_eq!(
            get_rule(&db, 0, "invite")
                .await
                .unwrap()
                .unwrap()
                .description,
            rule.description
        );
        rule.description = OLD_INVITE_DESCRIPTION.into();
        upsert_rule(&db, 0, "velocity", &rule).await.unwrap();
        assert_eq!(
            get_rule(&db, 0, "velocity")
                .await
                .unwrap()
                .unwrap()
                .description,
            OLD_INVITE_DESCRIPTION
        );
    });
    drop(db);
    cleanup_db(&tmp);
}

#[test]
fn invite_description_first_override_inherits_global_on_stale_save() {
    use crate::defaults::{INVITE_DESCRIPTION as CURRENT, OLD_INVITE_DESCRIPTION as OLD};
    tokio_test_block_on(async {
        for mode in ["direct", "enrolled", "control"] {
            for (global, stored, incoming, target, expected) in [
                (Some("Global guidance"), None, OLD, 123, "Global guidance"),
                // A blank global is inherited, as for a guild without an override.
                (Some(""), None, OLD, 123, ""),
                (Some(" \t "), None, OLD, 123, " \t "),
                (Some(CURRENT), None, OLD, 123, CURRENT),
                (None, None, OLD, 123, CURRENT),
                (Some(OLD), None, OLD, 123, CURRENT),
                (
                    Some("Global guidance"),
                    Some("Guild guidance"),
                    OLD,
                    123,
                    "Guild guidance",
                ),
                (Some("Global guidance"), Some(OLD), OLD, 123, CURRENT),
                (
                    Some("Global guidance"),
                    None,
                    "New guidance",
                    123,
                    "New guidance",
                ),
                (Some("Global guidance"), None, CURRENT, 123, CURRENT),
                (Some("Global guidance"), None, OLD, 0, "Global guidance"),
                (None, None, OLD, 0, CURRENT),
            ] {
                let tmp = tmp_db_path("invite_first_override_save");
                let db = Db::open(&tmp, 2).unwrap();
                let guild =
                    ConfigurationScope::Guild(enroll_guild(&db, 123, 100).await.unwrap().unwrap());
                let mut rule = get_rule(&db, 0, "invite").await.unwrap().unwrap();
                let global_json = global.map(|description| {
                    let mut global = rule.clone();
                    global.description = description.into();
                    serde_json::to_string(&global).unwrap()
                });
                let stored_json = stored.map(|description| {
                    let mut stored = rule.clone();
                    stored.description = description.into();
                    serde_json::to_string(&stored).unwrap()
                });
                db.with_conn(move |conn| {
                    write_meta_string_conn(conn, "invite_description_v1", "1")?;
                    conn.execute_reclaim(
                        "DELETE FROM rules WHERE rule_id = 'invite' AND guild_id IN (0, 123)",
                        (),
                    )?;
                    for (guild_id, json) in [(0, global_json), (123, stored_json)] {
                        if let Some(json) = json {
                            conn.execute_rows(
                                "INSERT INTO rules(guild_id, rule_id, data) VALUES (?1, 'invite', ?2)",
                                params![guild_id, json],
                                1,
                            )?;
                        }
                    }
                    Ok(())
                }).await.unwrap();
                assert_eq!(
                    get_rule(&db, 123, "invite").await.unwrap().is_some(),
                    stored.is_some()
                );
                rule.description = incoming.into();
                rule.enabled = false;
                rule.params = serde_json::json!({"allowlist_codes": ["kept-code"]});
                rule.actions[0].reason = "Stale editor action".into();
                rule.whitelist_users = vec![12345];
                let mut expected_rule = rule.clone();
                expected_rule.description = expected.into();
                let expected_json = serde_json::to_value(expected_rule).unwrap();
                let target_scope = if target == 0 {
                    ConfigurationScope::Global
                } else {
                    guild.clone()
                };
                let before = get_primary_versions(&db).await.unwrap();
                match mode {
                    "direct" => upsert_rule(&db, target, "invite", &rule).await.unwrap(),
                    "enrolled" => {
                        let saved = upsert_enrolled_rule(
                            &db,
                            ConfigurationWriteScope::new(guild, target_scope).unwrap(),
                            "invite",
                            &rule,
                        )
                        .await
                        .unwrap();
                        assert_eq!(serde_json::to_value(saved).unwrap(), expected_json);
                    }
                    "control" => {
                        let reply = apply_control(
                            &db,
                            None,
                            ControlOp::UpsertRule {
                                request: guild.to_wire(),
                                target: target_scope.to_wire(),
                                id: "invite".into(),
                                rule,
                                clear_guild_override: false,
                                replace_velocity_limit: false,
                            },
                            None,
                        )
                        .await
                        .unwrap();
                        match reply {
                            ControlReply::Saved { body } => assert_eq!(body, expected_json),
                            reply => panic!("unexpected save reply: {reply:?}"),
                        }
                    }
                    _ => unreachable!(),
                }
                let saved = get_rule(&db, target, "invite").await.unwrap().unwrap();
                assert_eq!(
                    serde_json::to_value(saved).unwrap(),
                    expected_json,
                    "{mode}, global={global:?}, stored={stored:?}, incoming={incoming}, target={target}"
                );
                let after = get_primary_versions(&db).await.unwrap();
                assert_eq!(after.config, before.config + 1);
                assert_ne!(after.config_revision, before.config_revision);
                assert_eq!(after.slash, before.slash);
                assert_eq!(after.slash_revision, before.slash_revision);
                drop(db);
                cleanup_db(&tmp);
            }
        }
    });
}

#[test]
fn invite_description_first_override_copy_inherits_global_like_save() {
    use crate::defaults::OLD_INVITE_DESCRIPTION;
    // A blank global is inherited by copies as well as saves.
    let cases = ["direct", "enrolled", "control"]
        .into_iter()
        .flat_map(|mode| {
            ["Inherited global copy guidance", "", " \t "].map(|global| (mode, global))
        });
    tokio_test_block_on(async {
        for (mode, global_description) in cases {
            let tmp = tmp_db_path("invite_first_override_copy");
            let db = Db::open(&tmp, 2).unwrap();
            let source =
                ConfigurationScope::Guild(enroll_guild(&db, 10, 100).await.unwrap().unwrap());
            let destination =
                ConfigurationScope::Guild(enroll_guild(&db, 20, 100).await.unwrap().unwrap());
            let mut global = get_rule(&db, 0, "invite").await.unwrap().unwrap();
            global.description = global_description.into();
            upsert_rule(&db, 0, "invite", &global).await.unwrap();
            let mut stale = global.clone();
            stale.description = OLD_INVITE_DESCRIPTION.into();
            stale.enabled = false;
            stale.params = serde_json::json!({"allowlist_codes": ["source-code"]});
            stale.actions[0].reason = "Copied stale action".into();
            stale.whitelist_users = vec![12345];
            let source_json = serde_json::to_value(&stale).unwrap();
            db.with_conn(move |conn| {
                write_meta_string_conn(conn, "invite_description_v1", "1")?;
                conn.execute_rows(
                    "INSERT INTO rules(guild_id, rule_id, data) VALUES (10, 'invite', ?1)",
                    params![serde_json::to_string(&stale)?],
                    1,
                )?;
                Ok(())
            })
            .await
            .unwrap();
            assert!(get_rule(&db, 20, "invite").await.unwrap().is_none());
            let before = get_primary_versions(&db).await.unwrap();
            let sections = vec!["rules".into()];
            let ack = match mode {
                "direct" => {
                    serde_json::to_value(copy_guild_config(&db, 10, 20, sections).await.unwrap())
                        .unwrap()
                }
                "enrolled" => serde_json::to_value(
                    copy_enrolled_guild_config(&db, source.clone(), destination.clone(), sections)
                        .await
                        .unwrap(),
                )
                .unwrap(),
                "control" => match apply_control(
                    &db,
                    None,
                    ControlOp::CopyGuildConfig {
                        source: source.to_wire(),
                        destination: destination.to_wire(),
                        sections,
                    },
                    None,
                )
                .await
                .unwrap()
                {
                    ControlReply::Saved { body } => body,
                    reply => panic!("unexpected copy reply: {reply:?}"),
                },
                _ => unreachable!(),
            };
            assert_eq!(
                ack,
                serde_json::json!({
                    "copied": ["rules"], "skipped_badwords": 0, "skipped_logchannels": false,
                })
            );
            let mut expected = source_json.clone();
            expected["description"] = serde_json::json!(global.description);
            assert_eq!(
                serde_json::to_value(get_rule(&db, 20, "invite").await.unwrap().unwrap()).unwrap(),
                expected,
                "{mode}, global={global_description:?}"
            );
            assert_eq!(stored_rule_json(&db, 10, "invite").await, source_json);
            // Direct saves and copies must resolve the same inherited description.
            // Submit the stored stale rule, rather than its normalized read view.
            let stale = serde_json::from_value(source_json).unwrap();
            upsert_rule(&db, 30, "invite", &stale).await.unwrap();
            assert_eq!(
                serde_json::to_value(get_rule(&db, 30, "invite").await.unwrap().unwrap()).unwrap(),
                expected
            );
            assert_eq!(
                serde_json::to_value(get_rule(&db, 0, "invite").await.unwrap().unwrap()).unwrap(),
                serde_json::to_value(global).unwrap()
            );
            let after = get_primary_versions(&db).await.unwrap();
            assert_eq!(after.config, before.config + 2);
            assert_eq!(after.slash, before.slash);
            assert_eq!(after.slash_revision, before.slash_revision);
            drop(db);
            cleanup_db(&tmp);
        }
    });
}

// Run one copy through a public copy API or the dashboard's control dispatch.
async fn copy_rules_fixture(
    db: &Db,
    mode: &str,
    source: &ConfigurationScope,
    destination: &ConfigurationScope,
    sections: Vec<String>,
) -> Result<serde_json::Value> {
    Ok(match mode {
        "direct" => serde_json::to_value(
            copy_guild_config(db, source.guild_id(), destination.guild_id(), sections).await?,
        )?,
        "enrolled" => serde_json::to_value(
            copy_enrolled_guild_config(db, source.clone(), destination.clone(), sections).await?,
        )?,
        "control" => match apply_control(
            db,
            None,
            ControlOp::CopyGuildConfig {
                source: source.to_wire(),
                destination: destination.to_wire(),
                sections,
            },
            None,
        )
        .await?
        {
            ControlReply::Saved { body } => body,
            reply => panic!("unexpected copy reply: {reply:?}"),
        },
        _ => panic!("unknown copy fixture"),
    })
}

// Exercise both public copy APIs and the dashboard's control dispatch, including
// global sources/targets. Expected text is supplied independently of the guard.
struct InviteCopyCase<'a> {
    mode: &'a str,
    src: i64,
    dst: i64,
    description: &'a str,
    stored: Option<&'a str>,
    marker: bool,
    expected_description: &'a str,
}

async fn assert_invite_copy_case(template: &MigratedTemplate, case: InviteCopyCase<'_>) {
    let InviteCopyCase {
        mode,
        src,
        dst,
        description,
        stored,
        marker,
        expected_description,
    } = case;
    let (tmp, db) = template.open_copy("invite_copy");
    let mut scopes = Vec::new();
    for guild in [src, dst] {
        scopes.push(if guild == 0 {
            ConfigurationScope::Global
        } else {
            ConfigurationScope::Guild(enroll_guild(&db, guild, 100).await.unwrap().unwrap())
        });
    }
    let mut invite = get_rule(&db, 0, "invite").await.unwrap().unwrap();
    invite.description = description.into();
    invite.enabled = false;
    invite.params = serde_json::json!({"allowlist_codes": ["source-code"]});
    invite.actions[0].reason = "Copied action reason".into();
    invite.whitelist_users = vec![12345];
    let mut other = get_rule(&db, 0, "velocity").await.unwrap().unwrap();
    // Exact obsolete text on another built-in must not trigger normalization.
    other.description = crate::defaults::OLD_INVITE_DESCRIPTION.into();
    let mut rows = vec![
        ("invite".to_owned(), invite.clone()),
        ("velocity".into(), other),
    ];
    if src != 0 && dst != 0 {
        let mut custom = invite.clone();
        custom.name = "Custom pattern".into();
        custom.description = crate::defaults::OLD_INVITE_DESCRIPTION.into();
        custom.dry_run = true; // Existing create admission also requires dry-run.
        custom.actions.truncate(1);
        custom.params = serde_json::json!({"kind": "pattern", "pattern": "scam"});
        rows.push(("custom:0123456789abcdef".into(), custom));
    }
    let source_rows = rows.clone();
    let stored = stored.map(|description| {
        let mut rule = invite.clone();
        rule.description = description.into();
        rule
    });
    db.with_conn(move |conn| {
        conn.execute_reclaim(
            "DELETE FROM rules WHERE guild_id IN (?1, ?2)",
            params![src, dst],
        )?;
        conn.execute_reclaim("DELETE FROM meta WHERE key = 'invite_description_v1'", ())?;
        if marker {
            write_meta_string_conn(conn, "invite_description_v1", "1")?;
        }
        for (id, rule) in source_rows {
            conn.execute_rows(
                "INSERT INTO rules(guild_id, rule_id, data) VALUES (?1, ?2, ?3)",
                params![src, id, serde_json::to_string(&rule)?],
                1,
            )?;
        }
        if let Some(rule) = stored {
            conn.execute_rows(
                "INSERT INTO rules(guild_id, rule_id, data) VALUES (?1, 'invite', ?2)",
                params![dst, serde_json::to_string(&rule)?],
                1,
            )?;
        }
        Ok(())
    })
    .await
    .unwrap();
    let before = get_primary_versions(&db).await.unwrap();
    let ack = copy_rules_fixture(&db, mode, &scopes[0], &scopes[1], vec!["rules".into()])
        .await
        .unwrap();
    assert_eq!(
        ack,
        serde_json::json!({
            "copied": ["rules"], "skipped_badwords": 0, "skipped_logchannels": false,
        })
    );
    let after = get_primary_versions(&db).await.unwrap();
    assert_eq!(after.config, before.config + 1);
    assert_ne!(after.config_revision, before.config_revision);
    assert_eq!(after.slash, before.slash);
    assert_eq!(after.slash_revision, before.slash_revision);
    assert_eq!(list_rules(&db, dst).await.unwrap().len(), rows.len());
    for (id, source) in rows {
        let saved = get_rule(&db, dst, &id).await.unwrap().unwrap();
        let mut expected = source.clone();
        if id == "invite" {
            expected.description = expected_description.into();
        }
        assert_eq!(
            serde_json::to_value(saved).unwrap(),
            serde_json::to_value(expected).unwrap(),
            "{mode} {src}->{dst} {id}, marker={marker}, source={description}"
        );
        assert_eq!(
            stored_rule_json(&db, src, &id).await,
            serde_json::to_value(source).unwrap(),
            "copy must not rewrite the source"
        );
    }
    db.with_conn(move |conn| {
        assert_eq!(
            meta_string_conn(conn, "invite_description_v1")?.is_some(),
            marker
        );
        Ok(())
    })
    .await
    .unwrap();
    drop(db);
    cleanup_db(&tmp);
}

#[test]
fn invite_description_copy_guards_old_text_using_target_row() {
    use crate::defaults::{INVITE_DESCRIPTION as CURRENT, OLD_INVITE_DESCRIPTION as OLD};
    tokio_test_block_on(async {
        let template = MigratedTemplate::new("invite_copy_template");
        for mode in ["direct", "enrolled", "control"] {
            for (src, dst) in [(10, 20), (0, 20), (10, 0)] {
                for (stored, expected) in [
                    (None, CURRENT),
                    (Some(OLD), CURRENT),
                    (Some(CURRENT), CURRENT),
                    (Some("Target custom guidance"), "Target custom guidance"),
                ] {
                    assert_invite_copy_case(
                        &template,
                        InviteCopyCase {
                            mode,
                            src,
                            dst,
                            description: OLD,
                            stored,
                            marker: true,
                            expected_description: expected,
                        },
                    )
                    .await;
                }
            }
        }
    });
}

#[test]
fn invite_description_copy_preserves_custom_current_and_near_match() {
    use crate::defaults::{INVITE_DESCRIPTION as CURRENT, OLD_INVITE_DESCRIPTION as OLD};
    tokio_test_block_on(async {
        let template = MigratedTemplate::new("invite_copy_template");
        for mode in ["direct", "enrolled", "control"] {
            for (src, dst) in [(10, 20), (0, 20), (10, 0)] {
                for description in ["Source custom guidance", CURRENT, &format!("{OLD} ")] {
                    assert_invite_copy_case(
                        &template,
                        InviteCopyCase {
                            mode,
                            src,
                            dst,
                            description,
                            stored: Some("Target custom guidance"),
                            marker: true,
                            expected_description: description,
                        },
                    )
                    .await;
                }
            }
        }
    });
}

#[test]
fn invite_description_copy_without_marker_matches_save_semantics() {
    use crate::defaults::{INVITE_DESCRIPTION as CURRENT, OLD_INVITE_DESCRIPTION as OLD};
    tokio_test_block_on(async {
        let template = MigratedTemplate::new("invite_copy_template");
        for mode in ["direct", "enrolled", "control"] {
            for (src, dst) in [(10, 20), (0, 20), (10, 0)] {
                // Fresh/current target is protected without a migration marker;
                // missing, old and custom pre-upgrade targets still accept OLD.
                for (stored, expected) in [
                    (Some(CURRENT), CURRENT),
                    (None, OLD),
                    (Some(OLD), OLD),
                    (Some("Pre-upgrade custom guidance"), OLD),
                ] {
                    assert_invite_copy_case(
                        &template,
                        InviteCopyCase {
                            mode,
                            src,
                            dst,
                            description: OLD,
                            stored,
                            marker: false,
                            expected_description: expected,
                        },
                    )
                    .await;
                }
                assert_invite_copy_case(
                    &template,
                    InviteCopyCase {
                        mode,
                        src,
                        dst,
                        description: CURRENT,
                        stored: None,
                        marker: false,
                        expected_description: CURRENT,
                    },
                )
                .await;
                assert_invite_copy_case(
                    &template,
                    InviteCopyCase {
                        mode,
                        src,
                        dst,
                        description: "Source custom guidance",
                        stored: None,
                        marker: false,
                        expected_description: "Source custom guidance",
                    },
                )
                .await;
            }
        }
    });
}

async fn stale_invite_rule(db: &Db) -> RuleDef {
    let mut rule = get_rule(db, 0, "invite").await.unwrap().unwrap();
    rule.description = crate::defaults::OLD_INVITE_DESCRIPTION.into();
    rule.enabled = false;
    rule.params = serde_json::json!({"allowlist_codes": ["source-code"]});
    rule.actions[0].reason = "Copied stale action".into();
    rule
}

// Store rows directly so neither the save guard nor read normalization runs.
async fn write_raw_rules(db: &Db, marker: bool, rows: Vec<(i64, &'static str, String)>) {
    db.with_conn(move |conn| {
        conn.execute_reclaim("DELETE FROM meta WHERE key = 'invite_description_v1'", ())?;
        if marker {
            write_meta_string_conn(conn, "invite_description_v1", "1")?;
        }
        for (guild, id, data) in rows {
            conn.execute_bounded(
                "INSERT OR REPLACE INTO rules(guild_id, rule_id, data) VALUES (?1, ?2, ?3)",
                params![guild, id, data],
                64 * 1024,
            )?;
        }
        Ok(())
    })
    .await
    .unwrap();
}

#[test]
fn invite_description_copy_rolls_back_after_destination_delete() {
    tokio_test_block_on(async {
        for mode in ["direct", "enrolled", "control"] {
            let tmp = tmp_db_path("invite_copy_rollback");
            let db = Db::open(&tmp, 2).unwrap();
            let source =
                ConfigurationScope::Guild(enroll_guild(&db, 10, 100).await.unwrap().unwrap());
            let destination =
                ConfigurationScope::Guild(enroll_guild(&db, 20, 100).await.unwrap().unwrap());
            let stale = stale_invite_rule(&db).await;
            let mut target = stale.clone();
            target.description = "Target custom guidance".into();
            target.enabled = true;
            let mut velocity = get_rule(&db, 0, "velocity").await.unwrap().unwrap();
            velocity.description = "Target velocity guidance".into();
            write_raw_rules(
                &db,
                true,
                vec![
                    (10, "invite", serde_json::to_string(&stale).unwrap()),
                    (20, "invite", serde_json::to_string(&target).unwrap()),
                    (20, "velocity", serde_json::to_string(&velocity).unwrap()),
                ],
            )
            .await;
            // No source pattern is enforceable, so the badwords section fails after
            // the rules section has deleted and replaced the destination rows.
            db.with_conn(|conn| {
                conn.execute_bounded(
                    "INSERT INTO badwords (guild_id, pattern, note) VALUES (10, ?1, NULL)",
                    params![r"\w{100000}"],
                    64 * 1024 * 1024,
                )?;
                Ok(())
            })
            .await
            .unwrap();
            let sections = || vec!["rules".to_owned(), "badwords".to_owned()];
            let before = get_primary_versions(&db).await.unwrap();
            let error = copy_rules_fixture(&db, mode, &source, &destination, sections())
                .await
                .unwrap_err();
            assert!(
                format!("{error:#}").contains("badwords copy refused"),
                "{mode}: {error:#}"
            );
            assert_eq!(list_rules(&db, 20).await.unwrap().len(), 2, "{mode}");
            assert_eq!(
                stored_rule_json(&db, 20, "invite").await,
                serde_json::to_value(&target).unwrap(),
                "{mode}"
            );
            assert_eq!(
                stored_rule_json(&db, 20, "velocity").await,
                serde_json::to_value(&velocity).unwrap(),
                "{mode}"
            );
            assert_eq!(
                stored_rule_json(&db, 10, "invite").await,
                serde_json::to_value(&stale).unwrap()
            );
            let after = get_primary_versions(&db).await.unwrap();
            assert_eq!(after.config, before.config);
            assert_eq!(after.config_revision, before.config_revision);
            assert_eq!(after.slash, before.slash);
            assert_eq!(after.slash_revision, before.slash_revision);

            // With an enforceable pattern the same copy commits its DELETE and
            // keeps the target's guidance through the save guard.
            db.with_conn(|conn| {
                conn.execute_reclaim("DELETE FROM badwords WHERE guild_id = 10", ())?;
                Ok(())
            })
            .await
            .unwrap();
            crate::db::add_badword(&db, 10, "scam", None).await.unwrap();
            let before = get_primary_versions(&db).await.unwrap();
            copy_rules_fixture(&db, mode, &source, &destination, sections())
                .await
                .unwrap();
            let mut expected = stale.clone();
            expected.description = target.description.clone();
            assert_eq!(
                list_rules(&db, 20).await.unwrap().len(),
                1,
                "{mode}: velocity row must be deleted"
            );
            assert_eq!(
                stored_rule_json(&db, 20, "invite").await,
                serde_json::to_value(expected).unwrap(),
                "{mode}"
            );
            assert_eq!(
                get_primary_versions(&db).await.unwrap().config,
                before.config + 1
            );
            drop(db);
            cleanup_db(&tmp);
        }
    });
}

#[test]
fn invite_description_copy_replaces_malformed_destination_row() {
    use crate::defaults::{INVITE_DESCRIPTION as CURRENT, OLD_INVITE_DESCRIPTION as OLD};
    tokio_test_block_on(async {
        for mode in ["direct", "enrolled", "control"] {
            for src in [10, 0] {
                // The guard cannot read a malformed target. With the marker it uses
                // the shipped text; without it the gate stays off and OLD is copied.
                for (marker, expected) in [(true, CURRENT), (false, OLD)] {
                    let tmp = tmp_db_path("invite_copy_malformed");
                    let db = Db::open(&tmp, 2).unwrap();
                    let source = if src == 0 {
                        ConfigurationScope::Global
                    } else {
                        ConfigurationScope::Guild(
                            enroll_guild(&db, src, 100).await.unwrap().unwrap(),
                        )
                    };
                    let destination = ConfigurationScope::Guild(
                        enroll_guild(&db, 20, 100).await.unwrap().unwrap(),
                    );
                    let stale = stale_invite_rule(&db).await;
                    write_raw_rules(
                        &db,
                        marker,
                        vec![
                            (src, "invite", serde_json::to_string(&stale).unwrap()),
                            (20, "invite", "{not json".into()),
                        ],
                    )
                    .await;
                    let ack =
                        copy_rules_fixture(&db, mode, &source, &destination, vec!["rules".into()])
                            .await
                            .unwrap();
                    assert_eq!(
                        ack,
                        serde_json::json!({
                            "copied": ["rules"], "skipped_badwords": 0, "skipped_logchannels": false,
                        })
                    );
                    let mut want = serde_json::to_value(&stale).unwrap();
                    want["description"] = serde_json::json!(expected);
                    assert_eq!(
                        stored_rule_json(&db, 20, "invite").await,
                        want,
                        "{mode} src={src} marker={marker}"
                    );
                    assert_eq!(
                        stored_rule_json(&db, src, "invite").await,
                        serde_json::to_value(&stale).unwrap()
                    );
                    drop(db);
                    cleanup_db(&tmp);
                }
            }
        }
    });
}

#[test]
fn invite_description_copy_persists_after_reopen() {
    use crate::defaults::{INVITE_DESCRIPTION as CURRENT, OLD_INVITE_DESCRIPTION as OLD};
    // Without the marker, copied OLD stays until the next bot bootstrap upgrades
    // it: the marker remains the only upgrade trigger (#510).
    for (marker, stored, copied, reopened) in [
        (
            true,
            Some("Target custom guidance"),
            "Target custom guidance",
            "Target custom guidance",
        ),
        (true, None, CURRENT, CURRENT),
        (false, None, OLD, CURRENT),
    ] {
        let tmp = tmp_db_path("invite_copy_reopen");
        let db = Db::open(&tmp, 2).unwrap();
        let (destination, stale) = tokio_test_block_on(async {
            let source =
                ConfigurationScope::Guild(enroll_guild(&db, 10, 100).await.unwrap().unwrap());
            let destination =
                ConfigurationScope::Guild(enroll_guild(&db, 20, 100).await.unwrap().unwrap());
            let stale = stale_invite_rule(&db).await;
            let mut rows = vec![(10, "invite", serde_json::to_string(&stale).unwrap())];
            if let Some(description) = stored {
                let mut target = stale.clone();
                target.description = description.into();
                rows.push((20, "invite", serde_json::to_string(&target).unwrap()));
            }
            write_raw_rules(&db, marker, rows).await;
            copy_rules_fixture(&db, "control", &source, &destination, vec!["rules".into()])
                .await
                .unwrap();
            (destination, stale)
        });
        let expected = |description: &str| {
            let mut rule = serde_json::to_value(&stale).unwrap();
            rule["description"] = serde_json::json!(description);
            rule
        };
        let case = format!("marker={marker}, stored={stored:?}");
        assert_eq!(
            tokio_test_block_on(stored_rule_json(&db, 20, "invite")),
            expected(copied),
            "{case}"
        );
        drop(db);
        let db = Db::open(&tmp, 2).unwrap();
        tokio_test_block_on(async {
            assert_eq!(
                stored_rule_json(&db, 20, "invite").await,
                expected(reopened),
                "{case}"
            );
            // The dashboard editor reopens the copied rule through its captured read.
            let snapshot = load_enrolled_web_config_snapshot(&db, destination)
                .await
                .unwrap();
            assert_eq!(
                serde_json::to_value(&snapshot.guild_rules["invite"]).unwrap(),
                expected(reopened),
                "{case}"
            );
            db.with_conn(|conn| {
                assert!(meta_string_conn(conn, "invite_description_v1")?.is_some());
                Ok(())
            })
            .await
            .unwrap();
        });
        drop(db);
        cleanup_db(&tmp);
    }
}

#[test]
fn embed_defaults_upgrade_only_exact_untouched_rows_once() {
    let tmp = tmp_db_path("embed_defaults");
    let db = Db::open(&tmp, 2).unwrap();
    tokio_test_block_on(db.with_conn(|conn| {
        conn.execute_bounded("DELETE FROM meta WHERE key='embed_log_defaults_v1'", (), 65_536)?;
        for (event, old) in crate::defaults::pre_embed_log_templates() {
            for guild in [0, 123, 456] {
                let text = if guild == 456 { format!("custom {old}") } else { old.into() };
                conn.execute_bounded(
                    "INSERT OR REPLACE INTO templates(guild_id,event_type,template) VALUES(?1,?2,?3)",
                    params![guild, event, text], 65_536,
                )?;
            }
        }
        Ok(())
    })).unwrap();
    let version = tokio_test_block_on(get_config_version(&db)).unwrap();
    drop(db);
    let db = Db::open(&tmp, 2).unwrap();
    assert_eq!(
        tokio_test_block_on(get_config_version(&db)).unwrap(),
        version + 1
    );
    for guild in [0, 123, 456] {
        let parts = tokio_test_block_on(load_config_parts(&db, guild)).unwrap();
        for (event, new) in crate::defaults::rendered_log_templates() {
            if guild == 456 {
                let old = crate::defaults::pre_embed_log_templates()
                    .into_iter()
                    .find(|(e, _)| *e == event)
                    .unwrap()
                    .1;
                assert_eq!(parts.templates[event], format!("custom {old}"));
            } else {
                assert_eq!(parts.templates[event], new);
            }
        }
    }
    tokio_test_block_on(db.with_conn(|conn| {
        let (event, old) = crate::defaults::pre_embed_log_templates()[0];
        conn.execute_bounded(
            "UPDATE templates SET template=?1 WHERE guild_id=0 AND event_type=?2",
            params![old, event],
            65_536,
        )?;
        Ok(())
    }))
    .unwrap();
    drop(db);
    let db = Db::open(&tmp, 2).unwrap();
    let parts = tokio_test_block_on(load_config_parts(&db, 0)).unwrap();
    let (event, old) = crate::defaults::pre_embed_log_templates()[0];
    assert_eq!(parts.templates[event], old);
    assert_eq!(
        tokio_test_block_on(get_config_version(&db)).unwrap(),
        version + 1
    );
    drop(db);
    cleanup_db(&tmp);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn guild_join_info_facts_are_monotonic_and_never_touch_the_adder() {
    let tmp = tmp_db_path("guild_join_info_upsert");
    let db = Db::open(&tmp, 2).unwrap();

    enroll_guild(&db, 50, 1_000).await.unwrap();
    record_guild_join_info(&db, 50, "Alpha", Some("icon1"), Some(42), 5_000)
        .await
        .unwrap();
    record_guild_adder(&db, 50, 1_000, "222", "Admin Ada")
        .await
        .unwrap();
    // A later observation refreshes display facts without touching the adder.
    record_guild_join_info(&db, 50, "Alpha Renamed", None, Some(50), 7_000)
        .await
        .unwrap();
    // A delayed older snapshot (slow backfill, replayed event) loses.
    record_guild_join_info(&db, 50, "Stale Name", Some("stale"), Some(1), 6_000)
        .await
        .unwrap();

    let rows = owner_guild_directory(&db, 100).await.unwrap();
    assert_eq!(rows.len(), 1, "one enrollment yields one directory row");
    let row = &rows[0];
    assert_eq!(row.guild_id, 50);
    assert_eq!(row.joined_at_ns, 1_000);
    assert!(row.active);
    assert_eq!(row.name.as_deref(), Some("Alpha Renamed"));
    assert_eq!(
        row.icon_hash, None,
        "a fresh missing icon overwrites the stale hash"
    );
    assert_eq!(row.member_count, Some(50));
    assert_eq!(row.added_by.as_deref(), Some("222"));
    assert_eq!(row.added_by_name.as_deref(), Some("Admin Ada"));

    // Snowflake fields stay decimal strings on the wire.
    let wire = serde_json::to_value(row).unwrap();
    assert_eq!(wire["guild_id"], serde_json::json!("50"));
    assert_eq!(wire["joined_at_ns"], serde_json::json!("1000"));

    cleanup_db(&tmp);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn guild_directory_orders_active_first_and_rejects_broken_facts() {
    let tmp = tmp_db_path("guild_directory_order");
    let db = Db::open(&tmp, 2).unwrap();

    enroll_guild(&db, 51, 1_000).await.unwrap();
    retire_guild_enrollment(&db, 51, 1_000).await.unwrap();
    enroll_guild(&db, 52, 2_000).await.unwrap();
    enroll_guild(&db, 53, 3_000).await.unwrap();
    record_guild_join_info(&db, 53, "Older active", None, None, 5_000)
        .await
        .unwrap();

    let rows = owner_guild_directory(&db, 100).await.unwrap();
    let order: Vec<(i64, bool)> = rows.iter().map(|row| (row.guild_id, row.active)).collect();
    assert_eq!(
        order,
        vec![(53, true), (52, true), (51, false)],
        "active servers first, then the most recent joins"
    );
    assert_eq!(
        rows[2].name, None,
        "a departed server without facts stays listed"
    );

    assert!(
        record_guild_join_info(&db, 54, "", None, None, 5_000)
            .await
            .is_err()
    );
    assert!(
        record_guild_join_info(&db, 0, "no guild", None, None, 5_000)
            .await
            .is_err()
    );
    assert!(
        record_guild_adder(&db, 53, 3_000, "not-digits", "Name")
            .await
            .is_err()
    );
    assert!(owner_guild_directory(&db, 0).await.is_err());

    cleanup_db(&tmp);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn guild_directory_limit_bounds_departed_history_never_active_servers() {
    let tmp = tmp_db_path("guild_directory_limit");
    let db = Db::open(&tmp, 2).unwrap();

    // Five active servers and four departed ones, more than the limit of 3.
    for guild in 80..85 {
        enroll_guild(&db, guild, 1_000 + guild).await.unwrap();
    }
    for guild in 90..94 {
        enroll_guild(&db, guild, 1_000 + guild).await.unwrap();
        retire_guild_enrollment(&db, guild, 1_000 + guild)
            .await
            .unwrap();
    }

    let rows = owner_guild_directory(&db, 3).await.unwrap();
    let active: Vec<i64> = rows
        .iter()
        .filter(|row| row.active)
        .map(|row| row.guild_id)
        .collect();
    assert_eq!(
        active,
        vec![84, 83, 82, 81, 80],
        "every active server is listed regardless of the limit"
    );
    let departed: Vec<i64> = rows
        .iter()
        .filter(|row| !row.active)
        .map(|row| row.guild_id)
        .collect();
    assert_eq!(
        departed,
        vec![93, 92, 91],
        "only the oldest departed history is dropped"
    );

    cleanup_db(&tmp);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn guild_adder_belongs_to_one_membership_across_a_rejoin() {
    let tmp = tmp_db_path("guild_adder_rejoin");
    let db = Db::open(&tmp, 2).unwrap();

    enroll_guild(&db, 70, 1_000).await.unwrap();
    record_guild_join_info(&db, 70, "Rejoiner", None, Some(5), 2_000)
        .await
        .unwrap();
    record_guild_adder(&db, 70, 1_000, "111", "First Admin")
        .await
        .unwrap();
    assert!(
        guild_join_info_backfill_candidates(&db, 0, 100)
            .await
            .unwrap()
            .is_empty(),
        "an adder captured for the current membership is resolved"
    );

    // The bot is removed and re-added: a newer membership replaces the first.
    retire_guild_enrollment(&db, 70, 1_000).await.unwrap();
    enroll_guild(&db, 70, 5_000).await.unwrap();
    record_guild_join_info(&db, 70, "Rejoiner", None, Some(6), 6_000)
        .await
        .unwrap();

    let row = owner_guild_directory(&db, 10).await.unwrap().remove(0);
    assert_eq!(row.joined_at_ns, 5_000);
    assert_eq!(
        (row.added_by, row.added_by_name),
        (None, None),
        "the earlier membership's installer is never shown for the new one"
    );
    assert_eq!(
        guild_join_info_backfill_candidates(&db, 0, 100)
            .await
            .unwrap(),
        vec![GuildJoinInfoBackfillCandidate {
            guild_id: 70,
            joined_at_ns: 5_000,
            refresh_facts: false,
        }],
        "the rejoined server awaits its own adder capture"
    );

    // A lookup that was started for the earlier membership and finishes late
    // is ignored rather than overwriting the current membership.
    record_guild_adder(&db, 70, 1_000, "111", "First Admin")
        .await
        .unwrap();
    assert!(
        owner_guild_directory(&db, 10).await.unwrap()[0]
            .added_by
            .is_none()
    );

    record_guild_adder(&db, 70, 5_000, "222", "Second Admin")
        .await
        .unwrap();
    let row = owner_guild_directory(&db, 10).await.unwrap().remove(0);
    assert_eq!(row.added_by.as_deref(), Some("222"));
    assert_eq!(row.added_by_name.as_deref(), Some("Second Admin"));
    assert!(
        guild_join_info_backfill_candidates(&db, 0, 100)
            .await
            .unwrap()
            .is_empty()
    );

    cleanup_db(&tmp);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn guild_join_info_backfill_targets_only_unresolved_active_servers() {
    let tmp = tmp_db_path("guild_join_info_backfill");
    let db = Db::open(&tmp, 2).unwrap();

    // Resolved active server: never a candidate.
    enroll_guild(&db, 60, 1_000).await.unwrap();
    record_guild_join_info(&db, 60, "Resolved", None, None, 2_000)
        .await
        .unwrap();
    record_guild_adder(&db, 60, 1_000, "111", "Admin")
        .await
        .unwrap();
    // Active server without any row: candidate.
    enroll_guild(&db, 61, 1_000).await.unwrap();
    // Active server with facts but no adder: candidate.
    enroll_guild(&db, 62, 1_000).await.unwrap();
    record_guild_join_info(&db, 62, "No adder", None, None, 2_000)
        .await
        .unwrap();
    // Departed server without an adder: never a candidate (no audit access).
    enroll_guild(&db, 63, 1_000).await.unwrap();
    retire_guild_enrollment(&db, 63, 1_000).await.unwrap();

    let candidates = guild_join_info_backfill_candidates(&db, 0, 100)
        .await
        .unwrap();
    assert_eq!(
        candidates,
        vec![
            GuildJoinInfoBackfillCandidate {
                guild_id: 61,
                joined_at_ns: 1_000,
                refresh_facts: true,
            },
            GuildJoinInfoBackfillCandidate {
                guild_id: 62,
                joined_at_ns: 1_000,
                refresh_facts: false,
            },
        ],
        "candidates carry the join time and distinguish missing facts from a missing adder"
    );

    // The update-only adder write keeps display facts and fills the identity.
    record_guild_adder(&db, 62, 1_000, "999", "Backfill Admin")
        .await
        .unwrap();
    let rows = owner_guild_directory(&db, 100).await.unwrap();
    let resolved = rows.iter().find(|row| row.guild_id == 62).unwrap();
    assert_eq!(resolved.name.as_deref(), Some("No adder"));
    assert_eq!(resolved.added_by.as_deref(), Some("999"));
    assert_eq!(resolved.added_by_name.as_deref(), Some("Backfill Admin"));
    assert!(
        guild_join_info_backfill_candidates(&db, 0, 100)
            .await
            .unwrap()
            .iter()
            .all(|candidate| candidate.guild_id == 61)
    );
    // A row that is missing cannot take an adder; it waits for its facts.
    record_guild_adder(&db, 61, 1_000, "123", "Nobody")
        .await
        .unwrap();
    assert!(
        owner_guild_directory(&db, 100)
            .await
            .unwrap()
            .iter()
            .find(|row| row.guild_id == 61)
            .unwrap()
            .added_by
            .is_none()
    );

    cleanup_db(&tmp);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn guild_join_info_backfill_pages_past_unresolved_servers() {
    let tmp = tmp_db_path("guild_join_info_backfill_pages");
    let db = Db::open(&tmp, 2).unwrap();

    for guild in 100..105 {
        enroll_guild(&db, guild, 1_000).await.unwrap();
    }
    // The first page is whatever the lowest ids are; paging continues past
    // them even though none were resolved.
    let candidate = |guild_id| GuildJoinInfoBackfillCandidate {
        guild_id,
        joined_at_ns: 1_000,
        refresh_facts: true,
    };
    let first = guild_join_info_backfill_candidates(&db, 0, 2)
        .await
        .unwrap();
    assert_eq!(first, vec![candidate(100), candidate(101)]);
    let second = guild_join_info_backfill_candidates(&db, 101, 2)
        .await
        .unwrap();
    assert_eq!(second, vec![candidate(102), candidate(103)]);
    let third = guild_join_info_backfill_candidates(&db, 103, 2)
        .await
        .unwrap();
    assert_eq!(third, vec![candidate(104)]);
    assert!(
        guild_join_info_backfill_candidates(&db, 104, 2)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        guild_join_info_backfill_candidates(&db, -1, 2)
            .await
            .is_err()
    );

    cleanup_db(&tmp);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retire_guild_enrollment_invalidates_a_running_leave_like_any_other_work() {
    let tmp = tmp_db_path("leave_action_retirement");
    let db = Db::open(&tmp, 2).unwrap();
    let limits = crate::bot_actions::Limits::default();
    let now = 1_700_000_000;

    enroll_guild(&db, 70, 1_000).await.unwrap();
    // A placed guild keeps its action rows through retirement (erasure runs
    // later); an unplaced guild wipes them with the rest of its data.
    placed_before_erasure(&db, 70).await;
    // Only the owner admission path constructs this variant; admission binds
    // the active enrollment. Supersession of an older leave is covered by
    // a_newer_leave_supersedes_a_blocked_older_one_….
    let job = enqueue_bot_action(
        &db,
        70,
        111,
        "1700000000_leave-one",
        crate::bot_actions::Action::LeaveGuild {},
        now,
        limits.clone(),
    )
    .await
    .unwrap();
    assert_eq!(job.action, crate::bot_actions::Action::LeaveGuild {});
    assert_eq!(job.action.resource(), "leave");

    let claimed = claim_bot_action(&db, now + 10).await.unwrap().unwrap();
    assert_eq!(claimed.id, job.id);
    assert!(begin_bot_action(&db, &claimed, now + 11).await.unwrap());
    assert!(matches!(
        bot_action_dispatch(&db, &claimed).await.unwrap(),
        crate::db::BotActionDispatch::Ready
    ));

    // The departure retires the enrollment mid-flight. Queue membership
    // changes invalidate old work atomically: the running leave becomes
    // uncertain, the claim identity is severed, and the departure itself is
    // the directory evidence. A failed leave keeps its enrollment, so its
    // failed receipt still lands through the normal completion path.
    retire_guild_enrollment(&db, 70, 1_000).await.unwrap();
    // Guild-scoped receipt reads hide the row once the enrollment retires;
    // the owner directory conveys the departure instead.
    assert!(bot_action(&db, 70, &job.id).await.unwrap().is_none());
    let job_id = job.id.clone();
    let (mid_state, mid_outcome): (String, Option<String>) = db
        .with_conn(move |conn| {
            conn.query_row(
                "SELECT state,outcome FROM bot_actions WHERE id=?1",
                params![job_id.as_str()],
                |r| Ok((r.get::<String>(0)?, r.get::<Option<String>>(1)?)),
            )
        })
        .await
        .unwrap();
    assert_eq!(
        mid_state, "uncertain",
        "a missed completion stays uncertain before erasure"
    );
    assert_eq!(mid_outcome.as_deref(), Some("enrollment_ended"));
    assert!(
        !finish_dispatched_bot_action(&db, &claimed, "succeeded", "left_guild", None)
            .await
            .unwrap(),
        "a retired enrollment cannot accept a late completion"
    );

    cleanup_db(&tmp);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pending_leave_is_cancelled_like_any_other_work_when_the_bot_is_removed() {
    let tmp = tmp_db_path("pending_leave_retirement");
    let db = Db::open(&tmp, 2).unwrap();
    let limits = crate::bot_actions::Limits::default();
    let now = 1_700_000_000;

    enroll_guild(&db, 71, 1_000).await.unwrap();
    placed_before_erasure(&db, 71).await;
    let job = enqueue_bot_action(
        &db,
        71,
        111,
        "1700000000_leave-pending",
        crate::bot_actions::Action::LeaveGuild {},
        now,
        limits,
    )
    .await
    .unwrap();
    // The server owner kicked the bot before the worker claimed the request.
    retire_guild_enrollment(&db, 71, 1_000).await.unwrap();
    let job_id = job.id.clone();
    let (cancelled_state, cancelled_outcome): (String, Option<String>) = db
        .with_conn(move |conn| {
            conn.query_row(
                "SELECT state,outcome FROM bot_actions WHERE id=?1",
                params![job_id.as_str()],
                |r| Ok((r.get::<String>(0)?, r.get::<Option<String>>(1)?)),
            )
        })
        .await
        .unwrap();
    assert_eq!(cancelled_state, "cancelled");
    assert_eq!(cancelled_outcome.as_deref(), Some("enrollment_ended"));

    cleanup_db(&tmp);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_newer_leave_supersedes_a_blocked_older_one_because_redeparture_is_idempotent() {
    let tmp = tmp_db_path("leave_action_supersede");
    let db = Db::open(&tmp, 2).unwrap();
    let limits = crate::bot_actions::Limits::default();
    let now = 1_700_000_000;

    enroll_guild(&db, 72, 1_000).await.unwrap();
    placed_before_erasure(&db, 72).await;
    // An owner removal whose Discord outcome was lost: the row is uncertain,
    // which normally occupies the resource and blocks any new admission.
    let lost = enqueue_bot_action(
        &db,
        72,
        111,
        "1700000000_leave-lost",
        crate::bot_actions::Action::LeaveGuild {},
        now,
        limits.clone(),
    )
    .await
    .unwrap();
    let claimed = claim_bot_action(&db, now + 10).await.unwrap().unwrap();
    assert!(begin_bot_action(&db, &claimed, now + 11).await.unwrap());
    // The worker died before finishing; housekeeping marks it uncertain.
    let job_id = lost.id.clone();
    db.with_conn(move |conn| {
        let tx = conn.transaction_immediate()?;
        tx.execute_matching(
            "UPDATE bot_actions SET state='uncertain',outcome='worker_outcome_unknown' WHERE id=?1",
            params![job_id.as_str()],
        )?;
        tx.commit()?;
        Ok(())
    })
    .await
    .unwrap();

    // The same request id is still idempotent: it returns the uncertain row
    // without superseding it.
    let same = enqueue_bot_action(
        &db,
        72,
        111,
        "1700000000_leave-lost",
        crate::bot_actions::Action::LeaveGuild {},
        now + 20,
        limits.clone(),
    )
    .await
    .unwrap();
    assert_eq!(same.id, lost.id);
    assert_eq!(same.state, "uncertain");

    // A deliberate new request supersedes the lost row and admits cleanly.
    let fresh = enqueue_bot_action(
        &db,
        72,
        111,
        "1700000000_leave-fresh",
        crate::bot_actions::Action::LeaveGuild {},
        now + 30,
        limits.clone(),
    )
    .await
    .unwrap();
    assert_ne!(fresh.id, lost.id);
    let lost_id = lost.id.clone();
    let (lost_state, lost_outcome): (String, Option<String>) = db
        .with_conn(move |conn| {
            conn.query_row(
                "SELECT state,outcome FROM bot_actions WHERE id=?1",
                params![lost_id.as_str()],
                |r| Ok((r.get::<String>(0)?, r.get::<Option<String>>(1)?)),
            )
        })
        .await
        .unwrap();
    assert_eq!(
        lost_state, "cancelled",
        "the superseded row must free the resource"
    );
    assert_eq!(lost_outcome.as_deref(), Some("superseded_by_newer_request"));
    let fresh_row = bot_action(&db, 72, &fresh.id).await.unwrap().unwrap();
    assert_eq!(fresh_row.state, "pending");

    cleanup_db(&tmp);
}

#[tokio::test]
async fn access_marks_advance_one_epoch_per_batch() {
    let tmp = tmp_db_path("access_marks");
    let db = Db::open(&tmp, 2).unwrap();
    assert_eq!(access_epoch(&db).await.unwrap(), 0);
    assert_eq!(access_mark(&db, 10, 42).await.unwrap(), 0);

    let first = record_access_marks(&db, vec![], vec![(10, 42)])
        .await
        .unwrap();
    assert_eq!(first, 1);
    let second = record_access_marks(&db, vec![20], vec![(10, 7)])
        .await
        .unwrap();
    assert_eq!(second, 2);
    assert_eq!(access_epoch(&db).await.unwrap(), 2);
    assert_eq!(access_mark(&db, 10, 42).await.unwrap(), 1);
    assert_eq!(access_mark(&db, 10, 7).await.unwrap(), 2);
    assert_eq!(access_mark(&db, 20, 42).await.unwrap(), 2, "guild mark");
    assert_eq!(access_mark(&db, 30, 42).await.unwrap(), 0);

    assert!(record_access_marks(&db, vec![0], vec![]).await.is_err());
    let too_many = (1..=ACCESS_MARK_BATCH_MEMBERS as i64 + 1)
        .map(|user| (10, user))
        .collect();
    assert!(record_access_marks(&db, vec![], too_many).await.is_err());
    drop(db);
    cleanup_db(&tmp);
}

#[tokio::test]
async fn access_mark_maintenance_preserves_legacy_and_live_marks_until_they_expire() {
    let tmp = tmp_db_path("access_mark_maintenance");
    let probe = std::sync::Arc::new(StartupProbe::default());
    let db = {
        let _probe = enter_startup_probe(Some(probe.clone()));
        Db::open(&tmp, 2).unwrap()
    };
    let first = record_access_marks(&db, vec![10], vec![(20, 42)])
        .await
        .unwrap();
    let transactions = probe.transactions();
    assert!(!maintain_access_marks(&db).await.unwrap());
    assert_eq!(
        probe.transactions(),
        transactions,
        "nothing to reclaim takes no writer lock"
    );
    db.with_conn(|conn| {
        conn.execute_batch_bounded(
            "UPDATE meta SET value='1' WHERE key='access_mark:10';
             UPDATE meta SET value='1:1' WHERE key='access_mark:20:42';",
            64 * 1024 * 1024,
        )
    })
    .await
    .unwrap();
    maintain_access_marks(&db).await.unwrap();
    assert_eq!(
        access_mark(&db, 10, 42).await.unwrap(),
        first,
        "legacy mark is still live"
    );
    assert_eq!(
        access_mark(&db, 20, 42).await.unwrap(),
        0,
        "expired member mark"
    );

    let second = record_access_marks(&db, vec![], vec![(20, 42)])
        .await
        .unwrap();
    // Verify the adopted mark has a durable expiry and age it past that point.
    db.with_conn(|conn| {
        let dated: String = conn.query_row(
            "SELECT value FROM meta WHERE key='access_mark:10'",
            (),
            |r| Ok(r.get(0)?),
        )?;
        let (epoch, expiry) = dated
            .split_once(':')
            .expect("legacy mark must get an expiry");
        assert_eq!(epoch, "1");
        assert!(expiry.parse::<i64>().unwrap() > 1);
        conn.execute_batch_bounded(
            "UPDATE meta SET value='1:1' WHERE key='access_mark:10'",
            64 * 1024 * 1024,
        )
    })
    .await
    .unwrap();
    maintain_access_marks(&db).await.unwrap();
    assert_eq!(
        access_mark(&db, 10, 42).await.unwrap(),
        0,
        "adopted mark is reclaimed"
    );
    assert_eq!(
        access_mark(&db, 20, 42).await.unwrap(),
        second,
        "fresh mark is kept"
    );
    assert_eq!(
        access_epoch(&db).await.unwrap(),
        second,
        "epoch survives maintenance"
    );
    drop(db);
    cleanup_db(&tmp);
}
