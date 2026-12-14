#![cfg(test)]
use jmodguard::db::{
    Db, DbOpenOptions, access_epoch, access_mark, add_badword, add_warn, bump_config_version,
    get_config_version, get_settings_primary, insert_event, is_schema_not_ready, list_badwords,
    list_warns, load_config_parts_with_version, maintain_access_marks, patch_settings,
    query_events, record_access_marks, test_drop_next_commit_response,
};
use jmodguard_bot::state::ConfigCache;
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

#[tokio::test]
#[ignore = "requires a disposable remote libSQL server"]
async fn server_approval_binds_an_unapproved_remote_membership() {
    use jmodguard::db::{
        GuildDashboardAccess, approve_server_enrollment, dashboard_guild_enrollment, enroll_guild,
        finish_server_enrollment, grant_server_admin, request_server_enrollment,
        revoke_server_admin, server_admin_enrollments,
    };
    let _shared = shared_remote().await;
    let db = Db::open_with(remote_options(true)).unwrap();
    let guild = 88_441;
    let user = 41_001;
    let observed = enroll_guild(&db, guild, 100).await.unwrap().unwrap();
    let (_, status) = dashboard_guild_enrollment(&db, guild)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status, GuildDashboardAccess::Restricted);

    grant_server_admin(&db, user).await.unwrap();
    let (grant, _) = server_admin_enrollments(&db, user).await.unwrap();
    request_server_enrollment(
        &db,
        user,
        grant.grant_id.clone(),
        guild,
        "Direct invite".into(),
    )
    .await
    .unwrap();
    let (_, requests) = server_admin_enrollments(&db, user).await.unwrap();
    let request_id = requests[0].request_id.clone();
    approve_server_enrollment(&db, guild, request_id.clone(), 200)
        .await
        .unwrap();
    finish_server_enrollment(&db, guild, user, request_id)
        .await
        .unwrap();
    let (bound, status) = dashboard_guild_enrollment(&db, guild)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status, GuildDashboardAccess::Delegated(user));
    assert_eq!(bound, observed);

    revoke_server_admin(&db, user, grant.grant_id)
        .await
        .unwrap();
    let (_, status) = dashboard_guild_enrollment(&db, guild)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status, GuildDashboardAccess::Restricted);
}

#[tokio::test]
#[ignore = "requires a disposable remote libSQL server"]
async fn server_approval_requires_application_on_the_remote_writer() {
    use jmodguard::db::{
        ControlOp, ControlReply, GuildDashboardAccess, ManagedServerStatus, ServerAdminError,
        apply_control_as, dashboard_guild_enrollment, dashboard_profile_access, enroll_guild,
        finish_server_enrollment, query_events, server_enrollment_profile,
    };
    let _shared = shared_remote().await;
    let writer = Db::open_with(remote_options(true)).unwrap();
    let reader = Db::open_with(remote_options(false)).unwrap();
    let guild_id = 88_442;
    let user_id = 41_003;

    let submit = ControlOp::ApplyForServerEnrollment {
        user_id,
        guild_id,
        guild_name: "Unenrolled server".into(),
    };
    assert!(matches!(
        apply_control_as(&writer, None, submit.clone(), None, user_id)
            .await
            .unwrap(),
        ControlReply::Saved { .. }
    ));
    assert!(matches!(
        apply_control_as(&writer, None, submit, None, user_id)
            .await
            .unwrap(),
        ControlReply::Unchanged { .. }
    ));
    let pending = server_enrollment_profile(&reader, user_id).await.unwrap();
    let admin = pending.admin_request.unwrap();
    assert!(pending.grant.is_none());
    assert_eq!(pending.requests.len(), 1);
    assert!(pending.requests[0].needs_admin_approval);
    let approve_guild = ControlOp::ApproveServerEnrollment {
        guild_id,
        request_id: pending.requests[0].request_id.clone(),
    };
    let error = apply_control_as(&writer, None, approve_guild.clone(), None, 101)
        .await
        .unwrap_err();
    assert_eq!(
        error.downcast_ref::<ServerAdminError>(),
        Some(&ServerAdminError::ApprovalRequired)
    );
    let approve_admin = ControlOp::ApproveServerAdminRequest {
        user_id,
        request_id: admin.request_id,
    };
    assert!(matches!(
        apply_control_as(&writer, None, approve_admin, None, 101)
            .await
            .unwrap(),
        ControlReply::Saved { .. }
    ));
    assert!(matches!(
        apply_control_as(&writer, None, approve_guild, None, 101)
            .await
            .unwrap(),
        ControlReply::Saved { .. }
    ));
    let approved = server_enrollment_profile(&reader, user_id).await.unwrap();
    assert!(approved.admin_request.is_none());
    assert!(approved.grant.is_some());
    assert_eq!(
        approved.requests[0].status,
        jmodguard::db::ServerEnrollmentStatus::Approved
    );

    let installed = enroll_guild(&writer, guild_id, 100).await.unwrap().unwrap();
    finish_server_enrollment(
        &writer,
        guild_id,
        user_id,
        approved.requests[0].request_id.clone(),
    )
    .await
    .unwrap();
    let overview = dashboard_profile_access(&reader, user_id, vec![guild_id])
        .await
        .unwrap();
    let entry = &overview.managed_enrollments[&guild_id];
    assert_eq!(entry.status, ManagedServerStatus::SetUp);
    let removal = entry.removal.as_ref().unwrap();
    assert!(matches!(
        apply_control_as(
            &writer,
            None,
            ControlOp::RemoveServerEnrollment {
                user_id,
                guild_id,
                enrollment_id: removal.enrollment_id.clone(),
                request_id: removal.request_id.clone(),
            },
            None,
            user_id
        )
        .await
        .unwrap(),
        ControlReply::Saved { .. }
    ));
    assert_eq!(
        dashboard_guild_enrollment(&reader, guild_id).await.unwrap(),
        Some((installed, GuildDashboardAccess::Restricted)),
    );
    let events = query_events(
        &reader,
        guild_id,
        Some("server_enrollment_removed"),
        None,
        10,
    )
    .await
    .unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].actor_id, Some(user_id));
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

    // Ordinary config reads may land on a stale replica immediately after a
    // write. Inject an actual pre-write snapshot and prove the cache falls
    // back to one primary-routed snapshot instead of dropping the request.
    let guild_id = 4_242_u64;
    let stale = load_config_parts_with_version(&bot, guild_id as i64)
        .await
        .expect("capture pre-write config snapshot");
    let cache = ConfigCache::new(stale.0, stale.1.clone());
    patch_settings(
        &bot,
        guild_id as i64,
        Some(Some("replica-safe".into())),
        None,
        None,
    )
    .await
    .expect("commit config change before stale replica read");
    bot.test_inject_next_config_snapshot(stale);
    let loaded = cache
        .get(&bot, guild_id)
        .await
        .expect("stale replica must trigger a primary snapshot, not a config-load failure");
    assert_eq!(loaded.settings.prefix, "replica-safe");

    // Insert identity belongs to the transaction stream that executed the
    // statement. Verify both runtime insert APIs return their persisted IDs.
    let event_id = insert_event(
        &bot,
        42,
        "remote-id-sentinel",
        Some(100),
        Some(200),
        &serde_json::json!({"source": "remote-smoke"}),
    )
    .await
    .expect("remote event insert should return its transaction-owned id");
    assert!(event_id > 0);
    assert!(
        query_events(&api, 42, Some("remote-id-sentinel"), None, 20)
            .await
            .unwrap()
            .iter()
            .any(|row| row.id == event_id)
    );

    let warn_id = add_warn(&bot, 42, 100, 200, "remote-id-sentinel")
        .await
        .expect("remote warn insert should return its transaction-owned id");
    assert!(warn_id > 0);
    assert!(
        list_warns(&api, 42, 100)
            .await
            .unwrap()
            .iter()
            .any(|row| row.id == warn_id)
    );

    exercise_action_storage(&bot, &api).await;
    exercise_membership_storage(&bot, &api).await;
    // This writes mutation receipts, so it must follow removal of the membership exercise's
    // temporary database-wide trigger in the same smoke sequence.
    exercise_system_log_destinations(&bot, &api).await;
    exercise_captured_action_membership(&bot, &api).await;
    exercise_dispatch_completion(&bot).await;
    exercise_nickname_membership(&bot, &api).await;
    exercise_configuration_scopes(&bot, &api).await;
    exercise_invite_description_copy(&bot, &api).await;
    exercise_moderation_scopes(&bot, &api).await;
    exercise_received_gateway_ban_delivery(&bot).await;
    exercise_configuration_reads(&bot, &api).await;
    exercise_guild_store_catalog(&bot, &api).await;
    exercise_resource_rollups(&bot, &api).await;
    exercise_access_mark_retention(&bot).await;

    // The fresh schema must not grow a chat or member archive on remote SQL.
    // Exercise the same check on the remote transport as on local SQLite.
    api.with_conn(|conn| {
        use jmodguard::db::SqlExecutor;
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name IN ('messages','members','users','mutes')",
            (), |r| Ok(r.get(0)?),
        )?;
        anyhow::ensure!(count == 0, "retired history tables exist");
        Ok(())
    }).await.unwrap();

    exercise_remote_capacity_race(&bot, &api).await;
}

async fn exercise_access_mark_retention(bot: &Db) {
    let api = Db::open_with(DbOpenOptions {
        read_only: true,
        ..remote_options(false)
    })
    .unwrap();

    let epoch = record_access_marks(bot, vec![6100], vec![(6200, 42)])
        .await
        .unwrap();
    assert_eq!(access_mark(&api, 6100, 42).await.unwrap(), epoch);
    assert_eq!(access_mark(&api, 6200, 42).await.unwrap(), epoch);

    bot.with_conn(|conn| {
        conn.execute_batch_bounded(
            "UPDATE meta SET value=CAST(value AS INTEGER) || ':1' WHERE key='access_mark:6100'",
            64 * 1024 * 1024,
        )
    })
    .await
    .unwrap();
    maintain_access_marks(bot).await.unwrap();
    assert_eq!(access_mark(&api, 6100, 42).await.unwrap(), 0);
    assert_eq!(access_mark(&api, 6200, 42).await.unwrap(), epoch);
    assert_eq!(access_epoch(&api).await.unwrap(), epoch);
}

// Bot Resources: the bot writes minutes, their hour and its status in one
// remote transaction; the read-only API reads them back in one statement.
async fn exercise_resource_rollups(bot: &Db, api: &Db) {
    use jmodguard::db::{ResourceProcess, record_resource_rollups, resource_records};
    use jmodguard::resources::{HOUR_SECS, MINUTE_SECS, ProcessStatus, Rollup};
    let now = chrono::Utc::now().timestamp();
    let minute = now - now.rem_euclid(MINUTE_SECS) - MINUTE_SECS;
    let mut rollup = Rollup::empty(minute, MINUTE_SECS);
    rollup.data.minutes = 1;
    rollup.data.counters.insert("db_ops".into(), 3);
    let status = ProcessStatus {
        sampled_at_ms: Some(now * 1000),
        interval_ms: 60_000,
        ..ProcessStatus::default()
    };
    let added = record_resource_rollups(
        bot,
        vec![
            (ResourceProcess::Bot, rollup.clone()),
            (ResourceProcess::Api, rollup.clone()),
        ],
        Some((ResourceProcess::Bot, status)),
        now,
    )
    .await
    .expect("bot should save resource rollups on remote libSQL");
    assert_eq!(added.minute_rows_inserted, 2);
    let minutes = resource_records(api, MINUTE_SECS, minute, minute + MINUTE_SECS)
        .await
        .expect("API should read resource rollups on remote libSQL");
    assert_eq!(minutes.bot, vec![rollup.clone()]);
    assert_eq!(minutes.api, vec![rollup]);
    assert_eq!(minutes.statuses.len(), 1);
    let hour = minute - minute.rem_euclid(HOUR_SECS);
    let hours = resource_records(api, HOUR_SECS, hour, hour + HOUR_SECS)
        .await
        .unwrap();
    assert_eq!(hours.bot[0].data.counters["db_ops"], 3);
}

// This uses two independently opened Db pools and the normal 900 MB application
// stop. The large allowance is only a reservation; zeroblob builds its pages
// inside SQLite, so the test does not transmit or allocate anything near 1 GB.
async fn exercise_remote_capacity_race(bot: &Db, api: &Db) {
    use jmodguard::capacity::GROWTH_STOP_BYTES;
    use jmodguard::db::{SqlExecutor, params, usage::measure_database_usage};
    use std::sync::{Arc, Barrier};

    let suffix = format!(
        "{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let table = format!("remote_capacity_probe_{suffix}");
    let index = format!("remote_capacity_index_{suffix}");
    let schema = format!(
        "CREATE TABLE {table}(id INTEGER PRIMARY KEY, writer TEXT NOT NULL, payload BLOB NOT NULL); \
         CREATE INDEX {index} ON {table}(payload)"
    );
    bot.with_conn(move |conn| conn.execute_batch_bounded(&schema, 32 * 1024 * 1024))
        .await
        .unwrap();

    let initial = measure_database_usage(bot, false, None)
        .await
        .unwrap()
        .allocated_bytes;
    const MARGIN: u64 = 8 * 1024 * 1024;
    let allowance = GROWTH_STOP_BYTES
        .checked_sub(initial)
        .and_then(|remaining| remaining.checked_sub(MARGIN))
        .expect("disposable remote database needs room for the capacity probe");
    assert!(
        allowance > 16 * 1024 * 1024,
        "remote capacity probe has insufficient headroom"
    );
    // Each remote write reserves 4 MiB for receipt insertion and another 4 MiB
    // for its commit refresh. The first writer's allowance fits exactly below
    // 900 MB. Twenty 256 KiB BLOBs are stored in both table and index (>8 MiB
    // pages), using much smaller individual values than the rejected 5 MiB,
    // so the second writer cannot fit that same allowance even if rebase refunds
    // an unused receipt reservation. Both start together; IMMEDIATE serializes
    // their primary transactions without a provider quota change.
    let sql = format!(
        "WITH RECURSIVE seq(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM seq WHERE n<20) \
         INSERT INTO {table}(writer,payload) SELECT ?1,zeroblob(?2) FROM seq"
    );
    let gate = Arc::new(Barrier::new(2));
    let bot_gate = Arc::clone(&gate);
    let api_gate = Arc::clone(&gate);
    let bot_sql = sql.clone();
    let bot_write = bot.with_conn(move |conn| {
        bot_gate.wait();
        conn.execute_bounded(&bot_sql, params!["bot", 256 * 1024_i64], allowance)
    });
    let api_write = api.with_conn(move |conn| {
        api_gate.wait();
        conn.execute_bounded(&sql, params!["api", 256 * 1024_i64], allowance)
    });
    let (bot_result, api_result) = tokio::join!(bot_write, api_write);
    let outcomes = [bot_result, api_result];
    assert_eq!(
        outcomes.iter().filter(|outcome| outcome.is_ok()).count(),
        1,
        "exactly one primary writer must spend the shared growth allowance: {outcomes:?}"
    );
    let refused = outcomes
        .iter()
        .find_map(|outcome| outcome.as_ref().err())
        .unwrap();
    assert!(
        refused
            .to_string()
            .contains("application database capacity budget exhausted"),
        "losing writer was not refused by application capacity admission: {refused:#}"
    );

    let count_sql = format!("SELECT COUNT(*) FROM {table}");
    let count: i64 = bot
        .with_conn(move |conn| {
            let tx = conn.transaction_primary_write()?;
            let count = tx.query_row(&count_sql, (), |row| Ok(row.get::<i64>(0)?))?;
            tx.finish_read()?;
            Ok(count)
        })
        .await
        .unwrap();
    assert_eq!(count, 20, "only one complete atomic insert may commit");
    let final_allocation = measure_database_usage(bot, false, None)
        .await
        .unwrap()
        .allocated_bytes;
    assert!(
        final_allocation
            .checked_sub(initial)
            .is_some_and(|growth| growth > MARGIN),
        "probe did not grow table and index beyond the 8 MiB rebase margin"
    );
    assert!(
        final_allocation < GROWTH_STOP_BYTES,
        "probe unexpectedly approached the application growth stop"
    );

    let cleanup = format!("DROP TABLE {table}");
    bot.with_conn(move |conn| conn.execute_batch_bounded(&cleanup, 32 * 1024 * 1024))
        .await
        .unwrap();
}

// Queue storage only: this test never sends a Discord request.
async fn exercise_action_storage(bot: &Db, api: &Db) {
    use jmodguard::bot_actions::{Action, Limits};
    use jmodguard::db::{
        BotWorkDue, begin_bot_action, bot_action, bot_work_due, claim_advised_bot_action,
        enqueue_bot_action, finish_bot_action,
    };
    jmodguard::db::enroll_guild(bot, 900, 100).await.unwrap();
    let version = get_config_version(api).await.unwrap();
    let action = Action::Unban {
        user_id: 901,
        reason: "remote storage smoke".into(),
    };
    test_drop_next_commit_response();
    let first = enqueue_bot_action(
        api,
        900,
        902,
        "1000_remote",
        action.clone(),
        1000,
        Limits::default(),
    )
    .await
    .unwrap();
    let retry = enqueue_bot_action(
        api,
        900,
        902,
        "1000_remote",
        action,
        1000,
        Limits::default(),
    )
    .await
    .unwrap();
    assert_eq!(first.id, retry.id);
    assert!(bot_action(bot, 901, &first.id).await.unwrap().is_none());
    assert_eq!(
        bot_work_due(bot, 1001, &[]).await.unwrap(),
        BotWorkDue::Action
    );
    let claim = claim_advised_bot_action(bot, 1001).await.unwrap().unwrap();
    assert_eq!(claim.id, first.id);
    test_drop_next_commit_response();
    assert!(begin_bot_action(bot, &claim, 1001).await.unwrap());
    assert!(!begin_bot_action(bot, &claim, 1001).await.unwrap());
    test_drop_next_commit_response();
    assert!(
        finish_bot_action(bot, &claim, "succeeded", "synthetic_storage_result")
            .await
            .unwrap()
    );
    assert!(
        !finish_bot_action(bot, &claim, "succeeded", "duplicate")
            .await
            .unwrap()
    );
    assert_eq!(
        bot_action(api, 900, &first.id)
            .await
            .unwrap()
            .unwrap()
            .state,
        "succeeded"
    );
    assert_eq!(
        query_events(api, 900, Some("member_unban"), None, 20)
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(version, get_config_version(api).await.unwrap());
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
    // A rollback can hide executed receipt writes from row-count assertions.
    // Exercise the remote-only receipt path and reject the INSERT itself.
    bot.with_conn(|conn| {
        conn.execute_batch_bounded(
            "CREATE TRIGGER reject_matching_receipt BEFORE INSERT ON mutation_receipts
             BEGIN SELECT RAISE(ABORT, 'matching observation wrote a receipt'); END",
            64 * 1024 * 1024,
        )
    })
    .await
    .unwrap();
    assert_eq!(
        enroll_guild(bot, 800, 100).await.unwrap(),
        Some(first.clone())
    );
    assert!(enroll_guild(bot, 800, 99).await.unwrap().is_none());
    bot.with_conn(|conn| {
        conn.execute_batch_bounded("DROP TRIGGER reject_matching_receipt", 64 * 1024 * 1024)
    })
    .await
    .unwrap();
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

async fn exercise_captured_action_membership(bot: &Db, api: &Db) {
    use jmodguard::bot_actions::{Action, Limits};
    use jmodguard::db::*;
    place_before_remote_erasure(bot, 700).await;
    let old = enroll_guild(bot, 700, 100).await.unwrap().unwrap();
    let first = enqueue_enrolled_bot_action(
        api,
        &old,
        42,
        "1000_bound",
        Action::Unban {
            user_id: 99,
            reason: "storage test".into(),
        },
        1000,
        Limits::default(),
    )
    .await
    .unwrap();
    let claim = claim_bot_action(bot, 1001).await.unwrap().unwrap();
    assert_eq!(claim.id, first.id);
    assert!(begin_bot_action(bot, &claim, 1001).await.unwrap());
    test_drop_next_commit_response();
    retire_guild_enrollment(bot, 700, 100).await.unwrap();
    assert!(
        !finish_bot_action(bot, &claim, "succeeded", "late")
            .await
            .unwrap()
    );
    let current = enroll_guild(bot, 700, 101).await.unwrap().unwrap();
    assert!(
        recent_enrolled_bot_actions(api, &old)
            .await
            .unwrap_err()
            .is::<EnrollmentChanged>()
    );
    assert!(
        cancel_enrolled_bot_action(api, &old, &first.id)
            .await
            .unwrap_err()
            .is::<EnrollmentChanged>()
    );
    assert!(
        recent_enrolled_bot_actions(api, &current)
            .await
            .unwrap()
            .is_empty()
    );
    api.with_conn(move |conn| {
        let state: String = conn.query_row(
            "SELECT state FROM bot_actions WHERE id=?1",
            [first.id],
            |r| Ok(r.get(0)?),
        )?;
        assert_eq!(state, "uncertain");
        Ok(())
    })
    .await
    .unwrap();
}

async fn exercise_nickname_membership(bot: &Db, api: &Db) {
    use jmodguard::db::*;
    enroll_guild(bot, 600, 100).await.unwrap();
    test_drop_next_commit_response();
    patch_settings(api, 600, None, Some(Some("first".into())), None)
        .await
        .unwrap();
    let old = pending_nickname_reconciles(bot, 0, 1)
        .await
        .unwrap()
        .remove(0);
    finish_nickname_reconcile(
        bot,
        &old,
        jmodguard::db::NicknameReconcileStop::Dormant,
        "unknown_guild",
        "unknown",
        1,
    )
    .await
    .unwrap();
    test_drop_next_commit_response();
    enroll_guild(bot, 600, 100).await.unwrap();
    let resumed = pending_nickname_reconciles(bot, 0, 1)
        .await
        .unwrap()
        .remove(0);
    assert_eq!(resumed.job_id, old.job_id);
    assert!(resumed.generation > old.generation);
    // Healthy repeats preserve the reviewed receipt-free observation behavior.
    bot.with_conn(|conn| conn.execute_batch_bounded("CREATE TRIGGER reject_nickname_noop_receipt BEFORE INSERT ON mutation_receipts BEGIN SELECT RAISE(ABORT,'unexpected noop receipt'); END", 64 * 1024 * 1024)).await.unwrap();
    enroll_guild(bot, 600, 100).await.unwrap();
    bot.with_conn(|conn| {
        conn.execute_batch_bounded(
            "DROP TRIGGER reject_nickname_noop_receipt",
            64 * 1024 * 1024,
        )
    })
    .await
    .unwrap();
    test_drop_next_commit_response();
    retire_guild_enrollment(bot, 600, 100).await.unwrap();
    assert!(
        !nickname_reconcile_can_dispatch(bot, &resumed)
            .await
            .unwrap()
    );
    enroll_guild(bot, 600, 101).await.unwrap();
    assert!(
        pending_nickname_reconciles(bot, i64::MAX, 1)
            .await
            .unwrap()
            .is_empty()
    );
    patch_settings(api, 600, None, Some(Some("new".into())), None)
        .await
        .unwrap();
    let current = pending_nickname_reconciles(bot, 0, 1)
        .await
        .unwrap()
        .remove(0);
    acknowledge_nickname_reconcile(bot, &resumed).await.unwrap();
    schedule_nickname_reconcile_retry(bot, &resumed, 1, "late", "late")
        .await
        .unwrap();
    assert!(
        nickname_reconcile_can_dispatch(bot, &current)
            .await
            .unwrap()
    );
    test_drop_next_commit_response();
    acknowledge_nickname_reconcile(bot, &current).await.unwrap();
    assert!(
        pending_nickname_reconciles(bot, i64::MAX, 1)
            .await
            .unwrap()
            .is_empty()
    );
}

async fn exercise_configuration_scopes(bot: &Db, api: &Db) {
    use jmodguard::db::*;
    let source = ConfigurationScope::Guild(enroll_guild(bot, 500, 100).await.unwrap().unwrap());
    let destination =
        ConfigurationScope::Guild(enroll_guild(bot, 501, 100).await.unwrap().unwrap());
    test_drop_next_commit_response();
    patch_enrolled_settings(
        api,
        source.clone(),
        Some(Some("source".into())),
        Some(Some("name".into())),
        false,
    )
    .await
    .unwrap();
    // Empty patches still verify membership but must not insert recovery receipts.
    bot.with_conn(|conn| conn.execute_batch_bounded("CREATE TRIGGER reject_config_noop_receipt BEFORE INSERT ON mutation_receipts BEGIN SELECT RAISE(ABORT,'unexpected noop receipt'); END", 64 * 1024 * 1024)).await.unwrap();
    let settings = patch_enrolled_settings(api, source.clone(), None, None, false)
        .await
        .unwrap();
    assert_eq!(settings.prefix, "source");
    let snapshot = load_enrolled_web_config_snapshot(api, source.clone())
        .await
        .unwrap();
    assert_eq!(snapshot.settings.settings.prefix, "source");
    assert!(snapshot.version >= api.required_config_version());
    bot.with_conn(|conn| {
        conn.execute_batch_bounded("DROP TRIGGER reject_config_noop_receipt", 64 * 1024 * 1024)
    })
    .await
    .unwrap();
    let write = ConfigurationWriteScope::new(source.clone(), source.clone()).unwrap();
    test_drop_next_commit_response();
    let word = add_enrolled_badword(api, write, "scope-sentinel", None)
        .await
        .unwrap();
    assert_eq!(
        list_badwords(api, 500)
            .await
            .unwrap()
            .iter()
            .filter(|row| row.id == word)
            .count(),
        1
    );
    test_drop_next_commit_response();
    copy_enrolled_guild_config(
        api,
        source.clone(),
        destination.clone(),
        vec!["settings".into(), "badwords".into()],
    )
    .await
    .unwrap();
    assert_eq!(
        get_settings_primary(api, 501).await.unwrap().prefix,
        "source"
    );
    let jobs = pending_nickname_reconciles(bot, 0, 25).await.unwrap();
    assert!(
        jobs.iter()
            .any(|job| job.guild_id == 501 && job.nickname == "name")
    );
    retire_guild_enrollment(bot, 500, 100).await.unwrap();
    enroll_guild(bot, 500, 101).await.unwrap();
    let before = get_primary_versions(bot).await.unwrap();
    assert!(
        patch_enrolled_settings(api, source.clone(), None, None, false)
            .await
            .unwrap_err()
            .is::<EnrollmentChanged>()
    );
    assert!(
        copy_enrolled_guild_config(api, source.clone(), destination, vec!["all".into()])
            .await
            .unwrap_err()
            .is::<EnrollmentChanged>()
    );
    assert!(
        load_enrolled_web_config_snapshot(api, source.clone())
            .await
            .err()
            .unwrap()
            .is::<EnrollmentChanged>()
    );
    let global = ConfigurationWriteScope::new(source, ConfigurationScope::Global).unwrap();
    assert!(
        upsert_enrolled_template(api, global, "scope-sentinel", "rejected")
            .await
            .unwrap_err()
            .is::<EnrollmentChanged>()
    );
    let after = get_primary_versions(bot).await.unwrap();
    assert_eq!(before.config_revision, after.config_revision);
    assert_eq!(before.slash_revision, after.slash_revision);
    assert_eq!(
        get_settings_primary(api, 501).await.unwrap().prefix,
        "source"
    );
}

// Copied stale invite text reaches the save guard on the remote transport.
async fn exercise_invite_description_copy(bot: &Db, api: &Db) {
    use jmodguard::db::*;
    // The crate-private obsolete shipped wording. If it drifts, the missing-target
    // case copies this text unchanged and fails below.
    const OLD: &str =
        "Discord invite links (whitelisted servers can be configured in params.allowlist_guilds).";
    async fn stored_invite(db: &Db, guild: i64) -> serde_json::Value {
        db.with_conn(move |conn| {
            // The copy and lost-COMMIT reconciliation do not fence replica reads.
            let tx = conn.transaction_primary_snapshot()?;
            let json: String = tx.query_row(
                "SELECT data FROM rules WHERE guild_id = ?1 AND rule_id = 'invite'",
                params![guild],
                |row| Ok(row.get(0)?),
            )?;
            tx.finish_read()?;
            Ok(serde_json::from_str(&json)?)
        })
        .await
        .unwrap()
    }
    let source = ConfigurationScope::Guild(enroll_guild(bot, 520, 100).await.unwrap().unwrap());
    let custom = ConfigurationScope::Guild(enroll_guild(bot, 521, 100).await.unwrap().unwrap());
    let missing = ConfigurationScope::Guild(enroll_guild(bot, 522, 100).await.unwrap().unwrap());
    let shipped = get_rule(api, 0, "invite").await.unwrap().unwrap();
    assert_ne!(shipped.description, OLD);
    let mut stale = shipped.clone();
    stale.description = OLD.into();
    stale.enabled = false;
    stale.params = serde_json::json!({"allowlist_codes": ["remote-code"]});
    let stale_json = serde_json::to_string(&stale).unwrap();
    // A save would apply the guard; store the stale row as an old editor left it.
    bot.with_conn(move |conn| {
        conn.execute_bounded(
            "INSERT INTO rules(guild_id, rule_id, data) VALUES (520, 'invite', ?1)",
            params![stale_json],
            64 * 1024,
        )?;
        Ok(())
    })
    .await
    .unwrap();
    let mut target = shipped.clone();
    target.description = "Remote target guidance".into();
    upsert_rule(bot, 521, "invite", &target).await.unwrap();
    for (destination, expected) in [
        (custom, target.description.as_str()),
        (missing, shipped.description.as_str()),
    ] {
        test_drop_next_commit_response();
        copy_enrolled_guild_config(
            api,
            source.clone(),
            destination.clone(),
            vec!["rules".into()],
        )
        .await
        .unwrap();
        let mut want = serde_json::to_value(&stale).unwrap();
        want["description"] = serde_json::json!(expected);
        assert_eq!(stored_invite(api, destination.guild_id()).await, want);
    }
    assert_eq!(
        stored_invite(api, 520).await,
        serde_json::to_value(&stale).unwrap()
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

    let old = now - 1000;
    let job = enqueue_bot_action(
        bot,
        600,
        42,
        &format!("{old}_late-log"),
        Action::SetLogChannel {
            event: "message_edit".into(),
            channel_id: Some(123),
        },
        old,
        Limits::default(),
    )
    .await
    .unwrap();
    let claim = claim_bot_action(bot, old).await.unwrap().unwrap();
    assert_eq!(claim.id, job.id);
    assert!(begin_bot_action(bot, &claim, old).await.unwrap());
    let before = get_primary_versions(bot).await.unwrap();
    test_drop_next_commit_response();
    assert!(
        finish_dispatched_bot_action(bot, &claim, "succeeded", "log_channel_set", None)
            .await
            .unwrap()
    );
    assert_eq!(
        bot_action(bot, 600, &job.id).await.unwrap().unwrap().state,
        "failed"
    );
    assert!(list_log_channels(bot, 600).await.unwrap().is_empty());
    assert_eq!(
        get_primary_versions(bot).await.unwrap().config_revision,
        before.config_revision
    );
}

async fn exercise_moderation_scopes(bot: &Db, api: &Db) {
    use jmodguard::db::{
        EnrollmentChanged, enroll_guild, enrolled_guild_stats, list_enrolled_bans,
        query_enrolled_events, record_ban, retire_guild_enrollment,
    };
    place_before_remote_erasure(bot, 450).await;
    let scope = enroll_guild(bot, 450, 100).await.unwrap().unwrap();
    insert_event(
        bot,
        450,
        "member_ban",
        Some(451),
        Some(452),
        &serde_json::json!({"source":"scope-smoke"}),
    )
    .await
    .unwrap();
    record_ban(bot, 450, 451, Some(452), "scope smoke")
        .await
        .unwrap();
    let version = get_config_version(api).await.unwrap();
    bot.with_conn(|conn| conn.execute_batch_bounded("CREATE TRIGGER reject_moderation_read_receipt BEFORE INSERT ON mutation_receipts BEGIN SELECT RAISE(ABORT,'read wrote receipt'); END", 64 * 1024 * 1024)).await.unwrap();
    let events = query_enrolled_events(api, scope.clone(), Some("member_ban"), Some(451), 1)
        .await
        .unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].guild_id, 450);
    let bans = list_enrolled_bans(api, scope.clone(), 1).await.unwrap();
    assert_eq!(bans.len(), 1);
    assert_eq!(bans[0].user_id, 451);
    let stats = enrolled_guild_stats(api, scope.clone()).await.unwrap();
    assert_eq!((stats.events, stats.bans, stats.warns), (1, 1, 0));
    assert_eq!(get_config_version(api).await.unwrap(), version);
    bot.with_conn(|conn| {
        conn.execute_batch_bounded(
            "DROP TRIGGER reject_moderation_read_receipt",
            64 * 1024 * 1024,
        )
    })
    .await
    .unwrap();
    retire_guild_enrollment(bot, 450, 100).await.unwrap();
    let current = enroll_guild(bot, 450, 101).await.unwrap().unwrap();
    for error in [
        query_enrolled_events(api, scope.clone(), None, None, 50)
            .await
            .unwrap_err(),
        list_enrolled_bans(api, scope.clone(), 100)
            .await
            .unwrap_err(),
        enrolled_guild_stats(api, scope).await.unwrap_err(),
    ] {
        assert!(error.is::<EnrollmentChanged>());
    }
    // Placed-guild rows remain until its asynchronous erasure worker runs.
    assert_eq!(enrolled_guild_stats(api, current).await.unwrap().events, 1);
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
    // Built-in identity is shared by both backends, including reset of rows
    // accepted before writers canonicalized the storage key.
    let write = ConfigurationWriteScope::new(scope.clone(), scope.clone()).unwrap();
    let mut ban = jmodguard::defaults::default_commands()
        .into_iter()
        .find(|c| c.name == "ban")
        .unwrap();
    ban.enabled = false;
    upsert_enrolled_command(bot, write.clone(), "Ban", &ban)
        .await
        .unwrap();
    let stored = get_enrolled_command(api, scope.clone(), "BAN")
        .await
        .unwrap()
        .guild
        .unwrap();
    assert_eq!(stored.name, "ban");
    assert!(!stored.enabled);
    let raw = serde_json::to_string(&stored).unwrap();
    bot.with_conn(move |conn| {
        conn.execute_bounded(
            "INSERT INTO commands(guild_id,name,data) VALUES(460,'BAN',?1)",
            jmodguard::db::params![raw],
            64 * 1024 * 1024,
        )?;
        Ok(())
    })
    .await
    .unwrap();
    delete_enrolled_command(bot, write, "ban").await.unwrap();
    assert!(
        list_enrolled_commands(api, scope.clone())
            .await
            .unwrap()
            .guild
            .iter()
            .all(|(name, _)| !name.eq_ignore_ascii_case("ban"))
    );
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

async fn place_before_remote_erasure(db: &Db, guild: i64) {
    use jmodguard::db::guild_stores::*;
    let store = StoreId::new();
    register_store(db, store.clone(), StorePolicy::Shared)
        .await
        .unwrap();
    assign_initial_placement(db, guild, store).await.unwrap();
}

async fn exercise_received_gateway_ban_delivery(bot: &Db) {
    use jmodguard::db::{self, SqlExecutor, params};
    let scope = db::enroll_guild(bot, 8844, 100).await.unwrap().unwrap();
    let at = chrono::Utc::now().timestamp_millis() - 20_000;
    let delivery = db::GatewayBanDelivery {
        id: "remote-received-ban".into(),
        enrollment: scope.clone(),
        user_id: 55,
        observed_at: chrono::DateTime::from_timestamp_millis(at)
            .unwrap()
            .to_rfc3339(),
        payload: db::GatewayBanPayload::Ban {
            user_name: "received user".into(),
            user_display_name: None,
            owned_by_bot: false,
            operation_id: None,
            member_was_banned: false,
            pending_audits: vec![],
            overlapping_deliveries: vec![],
            audit_after_ms: 0,
        },
        case: None,
    };
    test_drop_next_commit_response();
    db::save_gateway_ban_delivery(bot, delivery.clone())
        .await
        .unwrap();
    db::save_gateway_ban_delivery(bot, delivery.clone())
        .await
        .unwrap();
    test_drop_next_commit_response();
    let result = db::apply_gateway_ban_delivery(bot, delivery.id.clone())
        .await
        .unwrap();
    db::mark_enrolled_unbanned(bot, Some(scope.clone()), 55)
        .await
        .unwrap();
    assert_eq!(
        db::apply_gateway_ban_delivery(bot, delivery.id.clone())
            .await
            .unwrap(),
        result
    );
    let (bans, active, events) = bot.with_conn(|conn| conn.query_row(
        "SELECT (SELECT count(*) FROM bans WHERE guild_id=8844), (SELECT count(*) FROM bans WHERE guild_id=8844 AND active=1), (SELECT count(*) FROM events WHERE guild_id=8844)",
        params![], |row| Ok((row.get::<i64>(0)?,row.get::<i64>(1)?,row.get::<i64>(2)?)),
    )).await.unwrap();
    assert_eq!((bans, active, events), (1, 0, 1));
    let entry_id = ((at - 1_420_070_400_000) << 22) + 1;
    let attribution = db::GatewayBanAuditAttribution {
        moderator_id: 77,
        moderator_name: Some("moderator".into()),
        reason: "late recovered audit".into(),
    };
    let audit = db::GatewayBanDelivery {
        id: "remote-received-audit".into(),
        enrollment: scope.clone(),
        user_id: 55,
        observed_at: delivery.observed_at,
        payload: db::GatewayBanPayload::Audit {
            entry_id,
            attribution: attribution.clone(),
        },
        case: None,
    };
    test_drop_next_commit_response();
    db::save_gateway_ban_delivery(bot, audit.clone())
        .await
        .unwrap();
    test_drop_next_commit_response();
    let matched = bot
        .with_conn(move |conn| {
            db::reconcile_gateway_manual_ban_audit_entry_conn(
                conn,
                &scope,
                8844,
                55,
                entry_id,
                Some(&attribution),
            )
        })
        .await
        .unwrap();
    assert!(matched);
    test_drop_next_commit_response();
    db::acknowledge_gateway_ban_audit(bot, audit.clone())
        .await
        .unwrap();
    db::acknowledge_gateway_ban_audit(bot, audit).await.unwrap();
    let count = bot.with_conn(move |conn| conn.query_row("SELECT count(*) FROM events WHERE guild_id=8844 AND actor_id=77 AND CAST(json_extract(data,'$.audit_entry_id') AS INTEGER)=?1",params![entry_id],|row|Ok(row.get::<i64>(0)?))).await.unwrap();
    assert_eq!(count, 1);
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
