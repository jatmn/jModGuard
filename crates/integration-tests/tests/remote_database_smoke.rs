#![cfg(test)]
use jmodguard::db::{
    Db, DbOpenOptions, add_badword, add_warn, bump_config_version, get_config_version,
    get_settings_primary, is_schema_not_ready, list_badwords, list_warns, patch_settings,
    test_drop_next_commit_response,
};
use std::path::PathBuf;
use std::time::Duration;

/// Every test here shares one remote database, and some change it for
/// everyone while they run: database-wide `mutation_receipts` triggers that
/// reject receipts, the process-wide `test_drop_next_commit_response` hook,
/// and the active-bot lease. Each test holds this lock for its whole run, so
/// they run one at a time.
static SHARED_REMOTE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Set when a test fails while holding [`SHARED_REMOTE`]. It may have left a
/// trigger or an armed hook behind, so later tests stop and point to it.
static SHARED_REMOTE_DIRTY: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

struct SharedRemote {
    _guard: tokio::sync::MutexGuard<'static, ()>,
}

impl Drop for SharedRemote {
    fn drop(&mut self) {
        if std::thread::panicking() {
            SHARED_REMOTE_DIRTY.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }
}

/// Set once the first holder of [`SHARED_REMOTE`] has bootstrapped the
/// fresh database; see [`bootstrap_fresh_remote`].
static SHARED_REMOTE_BOOTSTRAPPED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Wait for the shared remote database. Refuses after an earlier test failed
/// while holding it, so its failure is not reported as this test's. The first
/// holder bootstraps the fresh database, whichever test that is.
async fn shared_remote() -> SharedRemote {
    let guard = SHARED_REMOTE.lock().await;
    assert!(
        !SHARED_REMOTE_DIRTY.load(std::sync::atomic::Ordering::SeqCst),
        "an earlier remote smoke test failed and may have left a receipt trigger \
         or the commit-drop hook behind; see that failure first"
    );
    let shared = SharedRemote { _guard: guard };
    if !SHARED_REMOTE_BOOTSTRAPPED.swap(true, std::sync::atomic::Ordering::SeqCst) {
        bootstrap_fresh_remote();
    }
    shared
}

/// Bootstrap has no mutation-receipt table before its migrations run. A lost
/// response for its first primary transaction must be verified from a fresh
/// primary snapshot rather than making the bot exit. This needs a database no
/// bot has migrated yet, so it runs before any test opens one.
fn bootstrap_fresh_remote() {
    let error = Db::open_with(remote_options(false)).map(|_| ()).expect_err(
        "the remote smoke tests need a fresh disposable database; \
             scripts/ci-remote-database.sh starts one",
    );
    assert!(
        is_schema_not_ready(&error) && error.to_string().contains("user_version=0,"),
        "API open on a database no bot has migrated must wait for the bot: {error:#}"
    );
    test_drop_next_commit_response();
    Db::open_with(remote_options(true)).expect("bot should bootstrap remote database");
}

fn remote_options(migrate: bool) -> DbOpenOptions {
    DbOpenOptions {
        read_only: false,
        // Ignored by the remote backend, but retained for the common config contract.
        path: PathBuf::from("data/jmodguard.db"),
        url: std::env::var("JMODGUARD_REMOTE_TEST_URL")
            .expect("JMODGUARD_REMOTE_TEST_URL must point to a disposable libSQL database"),
        token: std::env::var("JMODGUARD_REMOTE_TEST_TOKEN")
            .expect("JMODGUARD_REMOTE_TEST_TOKEN must be set"),
        pool_size: 4,
        migrate,
        default_prefix: "!".into(),
        retention_days: 30,
    }
}

#[tokio::test]
#[ignore = "requires a disposable remote libSQL server"]
async fn system_admin_revocation_is_visible_across_remote_connections() {
    use jmodguard::db::{
        ControlOp, ControlReply, apply_control, has_system_admin_grant, list_system_admins,
    };
    let _shared = shared_remote().await;
    let writer = Db::open_with(remote_options(true)).unwrap();
    let reader = Db::open_with(remote_options(false)).unwrap();
    let user_id = 41_002;
    assert!(!has_system_admin_grant(&reader, user_id).await.unwrap());
    assert!(matches!(
        apply_control(&writer, None, ControlOp::GrantSystemAdmin { user_id }, None)
            .await
            .unwrap(),
        ControlReply::Saved { .. }
    ));
    assert!(has_system_admin_grant(&reader, user_id).await.unwrap());
    let grant_id = list_system_admins(&reader)
        .await
        .unwrap()
        .into_iter()
        .find(|grant| grant.user_id == user_id)
        .unwrap()
        .grant_id;
    assert!(matches!(
        apply_control(
            &writer,
            None,
            ControlOp::RevokeSystemAdmin { user_id, grant_id },
            None
        )
        .await
        .unwrap(),
        ControlReply::Saved { .. }
    ));
    assert!(!has_system_admin_grant(&reader, user_id).await.unwrap());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a disposable remote libSQL server"]
async fn bot_bootstrap_and_api_share_remote_database() {
    let _shared = shared_remote().await;
    let bot = Db::open_with(remote_options(true)).expect("bot should open remote database");
    let before = get_config_version(&bot)
        .await
        .expect("bot should read config version");
    bump_config_version(&bot)
        .await
        .expect("bot should write config version");

    let api = Db::open_with(remote_options(false)).expect("API should open bootstrapped database");
    let observed = get_config_version(&api)
        .await
        .expect("API should read config version");
    assert_eq!(observed, before + 1);

    let error = bot
        .with_conn(|conn| -> anyhow::Result<()> {
            let tx = conn.transaction()?;
            tx.execute_batch_bounded(
                "UPDATE meta SET value = '999999999' WHERE key = 'config_version'",
                64 * 1024 * 1024,
            )?;
            anyhow::bail!("forced failure after remote transaction write");
        })
        .await
        .expect_err("transaction body must fail");
    assert!(error.to_string().contains("forced failure"));
    assert_eq!(
        get_config_version(&api).await.unwrap(),
        before + 1,
        "failed transaction must not persist its sentinel write"
    );

    tokio::time::timeout(Duration::from_secs(2), bump_config_version(&bot))
        .await
        .expect("next write stalled behind an unrolled-back transaction")
        .expect("next write should succeed after rollback");
    assert_eq!(get_config_version(&bot).await.unwrap(), before + 2);

    // Commit the real remote transaction, then simulate losing its response.
    // The receipt lookup must establish success on a fresh primary-routed
    // connection rather than reporting an error that invites a duplicate retry.
    test_drop_next_commit_response();
    let committed = patch_settings(&bot, 42, Some(Some("?".into())), None, None)
        .await
        .expect("lost COMMIT response should reconcile to the committed outcome");
    assert_eq!(committed.prefix, "?");
    assert_eq!(
        get_settings_primary(&api, 42).await.unwrap().prefix,
        "?",
        "the next authoritative read must observe the reconciled mutation"
    );

    test_drop_next_commit_response();
    let id = add_badword(&bot, 42, "receipt-sentinel", None)
        .await
        .expect("a non-idempotent insert must also reconcile to success");
    let rows = list_badwords(&api, 42).await.unwrap();
    assert_eq!(
        rows.iter().filter(|row| row.id == id).count(),
        1,
        "lost COMMIT response must not invite a duplicate insert retry"
    );

    // The fresh schema must not grow a chat or member archive on remote SQL.
    api.with_conn(|conn| {
        use jmodguard::db::SqlExecutor;
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name IN ('messages','members','users','mutes')",
            (), |r| Ok(r.get(0)?),
        )?;
        anyhow::ensure!(count == 0, "retired history tables exist");
        Ok(())
    }).await.unwrap();

    exercise_membership_storage(&bot, &api).await;
    exercise_system_log_destinations(&bot, &api).await;
    exercise_dispatch_completion(&bot).await;
    exercise_configuration_reads(&bot, &api).await;
    exercise_guild_store_catalog(&bot, &api).await;
}

async fn exercise_membership_storage(bot: &Db, api: &Db) {
    use jmodguard::db::{enroll_guild, guild_enrollment, retire_guild_enrollment};
    let version = get_config_version(api).await.unwrap();
    test_drop_next_commit_response();
    let first = enroll_guild(bot, 800, 100).await.unwrap().unwrap();
    assert_eq!(
        guild_enrollment(api, 800).await.unwrap(),
        Some(first.clone())
    );
    assert_eq!(
        enroll_guild(bot, 800, 100).await.unwrap(),
        Some(first.clone())
    );
    assert!(enroll_guild(bot, 800, 99).await.unwrap().is_none());
    assert!(guild_enrollment(api, 801).await.unwrap().is_none());
    test_drop_next_commit_response();
    retire_guild_enrollment(bot, 800, 100).await.unwrap();
    assert!(enroll_guild(bot, 800, 100).await.unwrap().is_none());
    assert!(guild_enrollment(api, 800).await.unwrap().is_none());
    let next = enroll_guild(bot, 800, 101).await.unwrap().unwrap();
    assert_ne!(first.id, next.id);
    retire_guild_enrollment(bot, 800, 100).await.unwrap();
    assert_eq!(guild_enrollment(api, 800).await.unwrap(), Some(next));
    assert_eq!(get_config_version(api).await.unwrap(), version);
    // Unplaced directory cleanup and captured writers also use remote primary
    // transactions, including recovery after a lost COMMIT response.
    let unplaced = enroll_guild(bot, 801, 100).await.unwrap().unwrap();
    patch_settings(bot, 801, Some(Some("private".into())), None, None)
        .await
        .unwrap();
    add_warn(bot, 801, 99, 42, "private").await.unwrap();
    test_drop_next_commit_response();
    retire_guild_enrollment(bot, 801, 100).await.unwrap();
    assert_eq!(get_settings_primary(api, 801).await.unwrap().prefix, "!");
    assert!(list_warns(api, 801, 99).await.unwrap().is_empty());
    assert!(
        jmodguard::db::record_enrolled_ban(bot, Some(unplaced), 99, Some(42), "late")
            .await
            .is_err()
    );
}

async fn exercise_dispatch_completion(bot: &Db) {
    use jmodguard::bot_actions::{Action, Limits};
    use jmodguard::db::*;
    use jmodguard_bot::action_worker::{DiscordActions, Outcome, WorkerLimits, execute};
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct ReceiptLoss(AtomicUsize);
    #[async_trait::async_trait]
    impl DiscordActions for ReceiptLoss {
        async fn membership_matches(&self, _: &BotAction) -> anyhow::Result<bool> {
            Ok(true)
        }
        async fn authorized(&self, _: &BotAction) -> anyhow::Result<bool> {
            Ok(true)
        }
        async fn valid_log_channel(&self, _: i64, _: i64) -> anyhow::Result<bool> {
            Ok(true)
        }
        async fn unban(&self, _: i64, _: i64, _: &str) -> Outcome {
            self.0.fetch_add(1, Ordering::SeqCst);
            test_drop_next_commit_response();
            Outcome {
                state: "succeeded",
                code: "unbanned",
            }
        }
    }
    let now = chrono::Utc::now().timestamp();
    enroll_guild(bot, 600, 1).await.unwrap();
    let job = enqueue_bot_action(
        bot,
        600,
        42,
        &format!("{now}_worker"),
        Action::Unban {
            user_id: 99,
            reason: "fixture".into(),
        },
        now,
        Limits::default(),
    )
    .await
    .unwrap();
    let claim = claim_bot_action(bot, now).await.unwrap().unwrap();
    assert_eq!(claim.id, job.id);
    let discord = ReceiptLoss(AtomicUsize::new(0));
    execute(bot, &discord, &claim, &WorkerLimits::default())
        .await
        .unwrap();
    execute(bot, &discord, &claim, &WorkerLimits::default())
        .await
        .unwrap();
    assert_eq!(discord.0.load(Ordering::SeqCst), 1);
    assert_eq!(
        bot_action(bot, 600, &job.id).await.unwrap().unwrap().state,
        "succeeded"
    );
    let audits = query_events(bot, 600, None, None, 10).await.unwrap();
    assert_eq!(
        audits
            .iter()
            .filter(|event| event.event_type == "member_unban")
            .count(),
        1
    );
}

async fn exercise_configuration_reads(bot: &Db, api: &Db) {
    use jmodguard::db::*;
    let original = enroll_guild(bot, 460, 100).await.unwrap().unwrap();
    let scope = ConfigurationScope::Guild(original.clone());
    for (guild, text) in [(0, "global read"), (460, "guild read")] {
        upsert_template(bot, guild, "read-scope", text)
            .await
            .unwrap();
        let mut cmd = jmodguard::defaults::custom_command_fixture("read-scope");
        cmd.description = text.into();
        upsert_command(bot, guild, "read-scope", &cmd)
            .await
            .unwrap();
    }
    let before = get_config_version(api).await.unwrap();
    bot.with_conn(|conn| conn.execute_batch_bounded("CREATE TRIGGER reject_individual_read_receipt BEFORE INSERT ON mutation_receipts BEGIN SELECT RAISE(ABORT,'read wrote receipt'); END", 64 * 1024 * 1024)).await.unwrap();
    for captured in [scope.clone(), ConfigurationScope::Global] {
        let pair = get_enrolled_template(api, captured.clone(), "read-scope")
            .await
            .unwrap();
        assert_eq!(pair.global.as_deref(), Some("global read"));
        assert_eq!(
            pair.guild.as_deref(),
            Some(if captured.guild_id() == 0 {
                "global read"
            } else {
                "guild read"
            })
        );
        let commands = list_enrolled_commands(api, captured.clone()).await.unwrap();
        assert!(
            commands
                .global
                .iter()
                .any(|(name, cmd)| name == "read-scope" && cmd.description == "global read")
        );
        get_enrolled_command(api, captured.clone(), "read-scope")
            .await
            .unwrap();
        get_enrolled_rule(api, captured.clone(), "absent")
            .await
            .unwrap();
        list_enrolled_templates(api, captured.clone())
            .await
            .unwrap();
        list_enrolled_badwords(api, captured.clone()).await.unwrap();
        list_enrolled_log_channels(api, captured).await.unwrap();
    }
    assert_eq!(get_config_version(api).await.unwrap(), before);
    bot.with_conn(|conn| {
        conn.execute_batch_bounded(
            "DROP TRIGGER reject_individual_read_receipt",
            64 * 1024 * 1024,
        )
    })
    .await
    .unwrap();
    retire_guild_enrollment(bot, 460, 100).await.unwrap();
    enroll_guild(bot, 460, 101).await.unwrap();
    for result in [
        get_enrolled_rule(api, scope.clone(), "absent")
            .await
            .map(|_| ()),
        get_enrolled_command(api, scope.clone(), "absent")
            .await
            .map(|_| ()),
        list_enrolled_commands(api, scope.clone()).await.map(|_| ()),
        get_enrolled_template(api, scope.clone(), "read-scope")
            .await
            .map(|_| ()),
        list_enrolled_templates(api, scope.clone())
            .await
            .map(|_| ()),
        list_enrolled_badwords(api, scope.clone()).await.map(|_| ()),
        list_enrolled_log_channels(api, scope).await.map(|_| ()),
    ] {
        assert!(result.unwrap_err().is::<EnrollmentChanged>());
    }
}

async fn exercise_guild_store_catalog(bot: &Db, api: &Db) {
    use jmodguard::db::guild_stores::*;
    let shared = StoreId::new();
    let dedicated = StoreId::new();
    let version = get_config_version(api).await.unwrap();
    test_drop_next_commit_response();
    let store = register_store(bot, shared.clone(), StorePolicy::Shared)
        .await
        .unwrap();
    assert_eq!(store_registration(api, &shared).await.unwrap(), Some(store));
    register_store(
        bot,
        dedicated.clone(),
        StorePolicy::Dedicated { guild_id: 480 },
    )
    .await
    .unwrap();
    test_drop_next_commit_response();
    let placement = assign_initial_placement(bot, 470, shared.clone())
        .await
        .unwrap();
    assert_eq!(
        guild_placement(api, 470).await.unwrap(),
        Some(placement.clone())
    );
    assign_initial_placement(bot, 471, shared.clone())
        .await
        .unwrap();
    assign_initial_placement(bot, 480, dedicated.clone())
        .await
        .unwrap();
    bot.with_conn(|c| c.execute_batch_bounded("CREATE TRIGGER reject_store_catalog_receipt BEFORE INSERT ON mutation_receipts BEGIN SELECT RAISE(ABORT,'unexpected receipt'); END", 64 * 1024 * 1024)).await.unwrap();
    register_store(api, shared.clone(), StorePolicy::Shared)
        .await
        .unwrap();
    assert_eq!(
        assign_initial_placement(api, 470, shared.clone())
            .await
            .unwrap(),
        placement
    );
    guild_placement(api, 471).await.unwrap().unwrap();
    assert!(matches!(
        assign_initial_placement(api, 472, dedicated.clone())
            .await
            .unwrap_err()
            .downcast_ref::<CatalogConflict>(),
        Some(CatalogConflict::DedicatedOwner)
    ));
    assert!(matches!(
        assign_initial_placement(api, 480, shared.clone())
            .await
            .unwrap_err()
            .downcast_ref::<CatalogConflict>(),
        Some(CatalogConflict::Placement)
    ));
    let rejected = StoreId::new();
    assert!(
        register_store(api, rejected.clone(), StorePolicy::Shared)
            .await
            .is_err()
    );
    assert!(store_registration(api, &rejected).await.unwrap().is_none());
    assert!(assign_initial_placement(api, 481, shared).await.is_err());
    assert!(guild_placement(api, 481).await.unwrap().is_none());
    bot.with_conn(|c| {
        c.execute_batch_bounded(
            "DROP TRIGGER reject_store_catalog_receipt",
            64 * 1024 * 1024,
        )
    })
    .await
    .unwrap();
    // Remote stream constraints must reject cross-owner placement without relying on PRAGMAs.
    bot.with_conn(move |c| {
        use jmodguard::db::{params, SqlExecutor};
        let tx = c.transaction()?;
        let placement = tx.execute_bounded("INSERT INTO guild_store_placements(guild_id,store_id,revision) VALUES(472,?1,'11111111111111111111111111111111')", params![dedicated.as_str()], 64 * 1024 * 1024).unwrap_err();
        assert!(placement.chain().any(|cause| cause.to_string().contains("invalid guild store placement")), "{placement:#}");
        let catalog = tx.execute_bounded("INSERT OR REPLACE INTO guild_store_catalog(store_id,dedicated_guild_id) VALUES(?1,NULL)", params![dedicated.as_str()], 64 * 1024 * 1024).unwrap_err();
        assert!(catalog.chain().any(|cause| cause.to_string().contains("guild store identity is already registered")), "{catalog:#}");
        tx.commit()
    }).await.unwrap();
    assert!(guild_placement(api, 472).await.unwrap().is_none());
    assert_eq!(get_config_version(api).await.unwrap(), version);
}

async fn exercise_system_log_destinations(writer: &Db, reader: &Db) {
    use jmodguard::db::{
        ControlOp, ControlReply, apply_control, approved_system_log_destination, enroll_guild,
        retire_guild_enrollment, system_log_destinations,
    };

    let guild_id = 88_445;
    let enrollment = enroll_guild(writer, guild_id, 100).await.unwrap().unwrap();
    let change = |channel_id| ControlOp::SetSystemLogDestination {
        enrollment: enrollment.clone(),
        channel_id,
    };

    assert!(
        approved_system_log_destination(reader, guild_id)
            .await
            .unwrap()
            .is_none()
    );
    for channel_id in [Some(123_456_789_012_345_678), None] {
        assert!(matches!(
            apply_control(writer, None, change(channel_id), None)
                .await
                .unwrap(),
            ControlReply::Saved { .. }
        ));
        let row = system_log_destinations(reader)
            .await
            .unwrap()
            .into_iter()
            .find(|row| row.guild_id == guild_id)
            .unwrap();
        assert_eq!(row.approved, channel_id.is_some());
        assert_eq!(
            approved_system_log_destination(reader, guild_id)
                .await
                .unwrap()
                .map(|route| route.channel_id),
            channel_id
        );
    }

    retire_guild_enrollment(writer, guild_id, 100)
        .await
        .unwrap();
    assert!(
        apply_control(writer, None, change(Some(456)), None)
            .await
            .unwrap_err()
            .is::<jmodguard::db::EnrollmentChanged>()
    );
}

/// A leased commit sends its pre-commit checks as one batch. A lease row the
/// batch guard cannot prove still commits: the failed guard must leave the
/// provider's transaction open so the checks can rerun one by one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a disposable remote libSQL server"]
async fn leased_commit_checks_rerun_after_a_failed_guard() {
    use jmodguard::db::{claim_active_bot, meta_string_conn, write_meta_string_conn};
    let _shared = shared_remote().await;

    let bot = Db::open_with(remote_options(true)).expect("bot should bootstrap remote database");
    let writer = Db::open_with(remote_options(false)).expect("second writer should open");
    let instance = format!("{:032x}", std::process::id() as u128 + 0xc0ffee);
    let now = jmodguard::control::now_ms();
    assert!(
        claim_active_bot(
            &bot,
            &instance,
            now,
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
        .await
        .unwrap()
    );
    async fn write_meta(db: &Db, key: &'static str, value: String) -> anyhow::Result<()> {
        db.with_conn(move |conn| {
            let tx = conn.transaction_immediate()?;
            write_meta_string_conn(&tx, key, &value)?;
            tx.commit()
        })
        .await
    }
    async fn marker(db: &Db) -> Option<String> {
        db.with_conn(|conn| meta_string_conn(conn, "leased_commit_smoke"))
            .await
            .unwrap()
    }

    // Two spaces: the Rust lease parser accepts it, the batch guard does not.
    write_meta(
        &writer,
        "active_bot_lease",
        format!("{instance}  {}", now + 60_000),
    )
    .await
    .unwrap();
    write_meta(&bot, "leased_commit_smoke", "first".into())
        .await
        .expect("the one-by-one checks must accept the lease");
    assert_eq!(marker(&writer).await.as_deref(), Some("first"));

    write_meta(&writer, "active_bot_lease", format!("{instance} 1"))
        .await
        .unwrap();
    let error = write_meta(&bot, "leased_commit_smoke", "second".into())
        .await
        .expect_err("an expired lease must refuse the commit");
    assert!(
        format!("{error:#}").contains("active bot lease is not held"),
        "{error:#}"
    );
    assert_eq!(marker(&writer).await.as_deref(), Some("first"));
}
