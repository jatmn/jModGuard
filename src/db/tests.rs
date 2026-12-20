use super::*;

pub(super) mod migration_fixtures;
mod schema;
use migration_fixtures::{apply_core_steps, apply_historical_core};

mod action_enrollments;
mod action_history;
mod action_queue;
mod configuration_enrollments;
mod configuration_reads;
mod custom_rules;
mod enrollments;
mod guild_stores;
mod moderation_enrollments;
mod nickname_enrollments;
pub(in crate::db) mod remote_stream;
mod update_state_machine;

const SQL_CAP: u64 = 64 * 1024 * 1024;
const INVITE_SAVE_MODES: [&str; 6] = [
    "direct-global",
    "direct-guild",
    "enrolled-global",
    "enrolled-guild",
    "new-override",
    "global-clear",
];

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

fn open_tmp_db(label: &str) -> (PathBuf, Db) {
    let path = tmp_db_path(label);
    let db = Db::open(&path, 2).unwrap();
    (path, db)
}

fn db_options(path: &Path, migrate: bool) -> DbOpenOptions {
    DbOpenOptions {
        read_only: false,
        path: path.to_owned(),
        url: String::new(),
        token: String::new(),
        pool_size: 2,
        migrate,
        default_prefix: "!".into(),
        retention_days: 7,
    }
}

fn cleanup_db(path: &Path) {
    let _ = std::fs::remove_file(path);
    let _ = std::fs::remove_file(format!("{}-wal", path.display()));
    let _ = std::fs::remove_file(format!("{}-shm", path.display()));
}

struct DbFixture {
    db: Db,
    path: PathBuf,
}

impl DbFixture {
    fn new(label: &str) -> Self {
        let (path, db) = open_tmp_db(label);
        Self { db, path }
    }

    async fn scope(&self, guild: i64) -> ConfigurationScope {
        ConfigurationScope::Guild(enroll_guild(&self.db, guild, 100).await.unwrap().unwrap())
    }
}

impl Drop for DbFixture {
    fn drop(&mut self) {
        cleanup_db(&self.path);
    }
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

fn reopen_db(db: Db, path: &Path) -> Db {
    drop(db);
    Db::open(path, 2).unwrap()
}

fn default_cmd(name: &str) -> CommandDef {
    crate::defaults::default_commands()
        .into_iter()
        .find(|cmd| cmd.name == name)
        .unwrap_or_else(|| panic!("missing default command {name}"))
}

fn default_rule(name: &str) -> RuleDef {
    crate::defaults::default_rules()
        .into_iter()
        .find(|rule| rule.name == name)
        .unwrap_or_else(|| panic!("missing default rule {name}"))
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

fn custom_command_hijack(
    name: &str,
    aliases: &[&str],
    behavior: crate::types::Behavior,
) -> CommandDef {
    CommandDef {
        name: name.into(),
        aliases: aliases.iter().map(|alias| (*alias).into()).collect(),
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

async fn placed_before_erasure(db: &Db, guild: i64) {
    use crate::db::guild_stores::{StoreId, StorePolicy, assign_initial_placement, register_store};
    let store = StoreId::new();
    register_store(db, store.clone(), StorePolicy::Shared)
        .await
        .unwrap();
    assign_initial_placement(db, guild, store).await.unwrap();
}

async fn insert_write_fence(db: &Db, guild: i64) {
    use crate::db::guild_stores::{StoreId, StorePolicy, register_store};
    let destination = format!("{:032x}", 9u128);
    register_store(
        db,
        StoreId::parse(&destination).unwrap(),
        StorePolicy::Shared,
    )
    .await
    .unwrap();
    db.with_conn(move |conn| {
        conn.execute_bounded(
            "INSERT INTO guild_write_fences
               (guild_id,generation,phase,destination_store_id,destination_revision,created_at)
             VALUES (?1,?2,'freeze',?2,?2,100)",
            params![guild, destination],
            65_536,
        )?;
        Ok(())
    })
    .await
    .unwrap();
}

fn cleanup_record(guild_id: i64, enrollment_id: Option<String>) -> CleanupDeleteRecord {
    CleanupDeleteRecord {
        batch: "cleanup".into(),
        guild_id,
        enrollment_id,
        channel_id: 9,
        message_id: 10,
        user_id: 11,
        rule_id: "spam".into(),
        rule_name: "Spam".into(),
        observed_at_ms: 100,
        purge: false,
    }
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

async fn exec_sql(
    db: &Db,
    sql: &'static str,
    args: impl libsql::params::IntoParams + Send + 'static,
) {
    db.with_conn(move |conn| {
        conn.execute_bounded(sql, args, SQL_CAP)?;
        Ok(())
    })
    .await
    .unwrap();
}

async fn query_i64(
    db: &Db,
    sql: &'static str,
    args: impl libsql::params::IntoParams + Send + 'static,
) -> i64 {
    db.with_conn(move |conn| conn.query_row(sql, args, |row| Ok(row.get(0)?)))
        .await
        .unwrap()
}

async fn query_string(
    db: &Db,
    sql: &'static str,
    args: impl libsql::params::IntoParams + Send + 'static,
) -> String {
    db.with_conn(move |conn| conn.query_row(sql, args, |row| Ok(row.get(0)?)))
        .await
        .unwrap()
}

// Read storage directly so effective read normalization cannot hide a missing repair.
async fn stored_rule_json(db: &Db, guild: i64, id: &str) -> serde_json::Value {
    let id = id.to_owned();
    let json = query_string(
        db,
        "SELECT data FROM rules WHERE guild_id = ?1 AND rule_id = ?2",
        params![guild, id],
    )
    .await;
    serde_json::from_str(&json).unwrap()
}

async fn old_writer_rule(db: &Db, guild: i64, id: &str, json: serde_json::Value) {
    let id = id.to_owned();
    let raw = serde_json::to_string(&json).unwrap();
    db.with_conn(move |conn| {
        // Model an older binary: deliberately bypass the new save/copy guard.
        conn.execute_rows(
            "INSERT OR REPLACE INTO rules(guild_id, rule_id, data) VALUES (?1, ?2, ?3)",
            params![guild, id, raw],
            1,
        )?;
        Ok(())
    })
    .await
    .unwrap();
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
        _ => panic!("unknown save fixture: {mode}"),
    }
}

async fn save_command_via(
    db: &Db,
    mode: &str,
    scope: ConfigurationScope,
    name: &str,
    cmd: &CommandDef,
) -> Result<()> {
    match mode {
        "direct" => upsert_command(db, scope.guild_id(), name, cmd).await,
        "dashboard" => {
            let write = ConfigurationWriteScope::new(scope.clone(), scope).unwrap();
            upsert_enrolled_command(db, write, name, cmd).await
        }
        "control" => {
            let wire = scope.to_wire();
            apply_control(
                db,
                None,
                ControlOp::UpsertCommand {
                    request: wire.clone(),
                    target: wire,
                    name: name.into(),
                    command: cmd.clone(),
                },
                None,
            )
            .await
            .map(|_| ())
        }
        _ => panic!("unknown command writer mode: {mode}"),
    }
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
        _ => panic!("unknown copy fixture: {mode}"),
    })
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

fn assert_versions_unchanged(before: &VersionState, after: &VersionState) {
    assert_eq!(after.config, before.config);
    assert_eq!(after.config_revision, before.config_revision);
    assert_eq!(after.slash, before.slash);
    assert_eq!(after.slash_revision, before.slash_revision);
}

fn assert_config_only_bumped(before: &VersionState, after: &VersionState) {
    assert_eq!(after.config, before.config + 1);
    assert_ne!(after.config_revision, before.config_revision);
    assert_eq!(after.slash, before.slash);
    assert_eq!(after.slash_revision, before.slash_revision);
}

async fn bot_action_state(db: &Db, id: &str) -> (String, Option<String>) {
    let id = id.to_owned();
    db.with_conn(move |conn| {
        conn.query_row(
            "SELECT state,outcome FROM bot_actions WHERE id=?1",
            params![id.as_str()],
            |r| Ok((r.get::<String>(0)?, r.get::<Option<String>>(1)?)),
        )
    })
    .await
    .unwrap()
}

async fn enqueue_leave(db: &Db, guild: i64, req_id: &str, now: i64) -> BotAction {
    enqueue_bot_action(
        db,
        guild,
        111,
        req_id,
        crate::bot_actions::Action::LeaveGuild {},
        now,
        crate::bot_actions::Limits::default(),
    )
    .await
    .unwrap()
}

fn to_json<T: serde::Serialize>(value: &T) -> serde_json::Value {
    serde_json::to_value(value).unwrap()
}

async fn rule_req(db: &Db, guild: i64, id: &str) -> RuleDef {
    get_rule(db, guild, id).await.unwrap().unwrap()
}

async fn rule_json(db: &Db, guild: i64, id: &str) -> serde_json::Value {
    to_json(&rule_req(db, guild, id).await)
}

async fn cmd_req(db: &Db, guild: i64, name: &str) -> CommandDef {
    get_command_row(db, guild, name).await.unwrap().unwrap()
}

async fn parts(db: &Db, guild: i64) -> ConfigParts {
    load_config_parts(db, guild).await.unwrap()
}

async fn patch(
    db: &Db,
    guild: i64,
    prefix: Option<&str>,
    bot_name: Option<&str>,
    retention: Option<u32>,
) -> GuildSettings {
    patch_settings(
        db,
        guild,
        prefix.map(|p| Some(p.into())),
        bot_name.map(|b| Some(b.into())),
        retention.map(Some),
    )
    .await
    .unwrap()
}

async fn settings_ov(db: &Db, guild: i64) -> Option<GuildSettingsOverride> {
    get_settings_override(db, guild).await.unwrap()
}

async fn pending_nicks(db: &Db, now: i64) -> Vec<NicknameReconcileJob> {
    pending_nickname_reconciles(db, now, 25).await.unwrap()
}

async fn nick_state(db: &Db, guild: i64) -> NicknameReconcileState {
    nickname_reconcile_status(db, guild)
        .await
        .unwrap()
        .unwrap()
        .state
}

async fn due_ban(db: &Db, now: i64) -> Option<ExpiredBan> {
    next_expired_ban(db, now, vec![], vec![], vec![])
        .await
        .unwrap()
}

async fn assert_invite_marker(db: &Db, present: bool) {
    db.with_conn(move |conn| {
        assert_eq!(
            meta_string_conn(conn, "invite_description_v1")?.is_some(),
            present
        );
        Ok(())
    })
    .await
    .unwrap();
}

async fn copy_sections(db: &Db, src: i64, dst: i64, sections: &[&str]) -> CopyResult {
    copy_guild_config(db, src, dst, sections.iter().map(|s| (*s).into()).collect())
        .await
        .unwrap()
}

fn assert_rules_copy_ack(ack: serde_json::Value) {
    assert_eq!(
        ack,
        serde_json::json!({
            "copied": ["rules"], "skipped_badwords": 0, "skipped_logchannels": false,
        })
    );
}

fn assert_ordinary_write_exhausted(db: &Db) {
    let err = db
        .with_conn_sync(|conn| {
            conn.execute_rows(
                "INSERT INTO warns(guild_id,user_id,moderator_id,created_at) VALUES(42,10,3,'2026-01-01')",
                (),
                1,
            )?;
            Ok(())
        })
        .unwrap_err();
    assert!(err.to_string().contains("capacity budget exhausted"));
}

// =========================================================================
// Section 1: Cleanup Dispatch Journal
// =========================================================================

#[tokio::test]
async fn cleanup_dispatch_requires_every_row_and_an_active_unfenced_enrollment() {
    use std::future::Future as _;

    let f = DbFixture::new("cleanup_dispatch");
    let enrollment = enroll_guild(&f.db, 8, 100).await.unwrap().unwrap();
    let outcomes = save_cleanup_deletes(
        &f.db,
        "previous".into(),
        vec![cleanup_record(
            enrollment.guild_id,
            Some(enrollment.id.clone()),
        )],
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
    assert!(CleanupDispatchClaim::reserve(&f.db, key).await.is_err());
    let key = CleanupJournalKey {
        messages: &[10],
        ..key
    };
    // The partial claim must roll back without changing the remaining row.
    assert_eq!(
        recovered_cleanup_deletes(&f.db, "replacement".into(), 0)
            .await
            .unwrap()
            .len(),
        1
    );
    let first = CleanupDispatchClaim::reserve(&f.db, key).await.unwrap();
    let next = CleanupDispatchClaim::reserve(&f.db, key).await.unwrap();
    assert!(first.arm_for_send().await.is_err());
    next.arm_for_send().await.unwrap();
    first.release().await.unwrap();
    assert!(
        recovered_cleanup_deletes(&f.db, "replacement".into(), 0)
            .await
            .unwrap()
            .is_empty()
    );
    next.release().await.unwrap();
    let unstarted = CleanupDispatchClaim::reserve(&f.db, key).await.unwrap();
    let mut arm = Box::pin(unstarted.arm_for_send());
    assert!(
        std::future::poll_fn(|cx| std::task::Poll::Ready(arm.as_mut().poll(cx)))
            .await
            .is_pending()
    );
    // Let the database commit the arm while its consumer is suspended.
    tokio::time::timeout(Duration::from_secs(5), async {
        while !recovered_cleanup_deletes(&f.db, "replacement".into(), 0)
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
        while recovered_cleanup_deletes(&f.db, "replacement".into(), 0)
            .await
            .unwrap()
            .is_empty()
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    insert_write_fence(&f.db, 8).await;
    assert!(CleanupDispatchClaim::reserve(&f.db, key).await.is_err());
    assert!(
        ensure_cleanup_enrollment(&f.db, enrollment.guild_id, Some(enrollment.id.clone()))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn unenrolled_cleanup_journal_cannot_dispatch_under_a_new_enrollment() {
    let f = DbFixture::new("unenrolled_cleanup_journal");
    let record = cleanup_record(8, None);
    assert_eq!(
        save_cleanup_deletes(&f.db, "previous".into(), vec![record.clone()])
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
    let claim = CleanupDispatchClaim::reserve(&f.db, key).await.unwrap();
    enroll_guild(&f.db, record.guild_id, 100)
        .await
        .unwrap()
        .unwrap();
    assert!(claim.arm_for_send().await.is_err());
    assert!(
        recovered_cleanup_deletes(&f.db, "replacement".into(), 0)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        prune_cleanup_journal(&f.db, "replacement".into(), &CleanupRecovery::default())
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        save_cleanup_deletes(&f.db, "previous".into(), vec![record])
            .await
            .unwrap(),
        [CleanupDeleteSave::Retired]
    );
}

// =========================================================================
// Section 2: Pool, Deadlines, Concurrency, Restore Fence
// =========================================================================

#[tokio::test]
async fn remote_pool_admission_and_api_deadlines() {
    assert!(API_REMOTE_OPERATION_TIMEOUT < Duration::from_secs(10));
    assert!(API_REMOTE_OPERATION_TIMEOUT.saturating_mul(3) < Duration::from_secs(30));
    assert!(API_REMOTE_OPERATION_TIMEOUT < REMOTE_OPERATION_TIMEOUT);
    assert!(crate::db_compat::REMOTE_LOCK_RELEASE_TIMEOUT < Duration::from_millis(500));
    assert!(crate::db_compat::REMOTE_LOCK_RELEASE_TIMEOUT < API_REMOTE_OPERATION_TIMEOUT);

    let mut f = DbFixture::new("pool_admission_timeout");
    f.db.permit_timeout = Some(Duration::from_millis(50));
    let first = Arc::clone(&f.db.permits).acquire_owned().await.unwrap();
    let second = Arc::clone(&f.db.permits).acquire_owned().await.unwrap();
    let error =
        f.db.with_conn(|_| Ok(()))
            .await
            .expect_err("pool admission must not wait forever");
    assert!(
        is_database_operation_timeout(&error),
        "unexpected: {error:#}"
    );
    assert!(error.to_string().contains("waiting for connection"));
    drop((first, second));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn api_write_fails_fast_while_the_bot_holds_the_write_lock() {
    let f = DbFixture::new("api_write_yields");
    let api = Db::open_with(DbOpenOptions {
        default_prefix: GuildSettings::default().prefix,
        retention_days: GuildSettings::default().retention_days,
        ..db_options(&f.path, false)
    })
    .unwrap();
    let (locked, ready) = tokio::sync::oneshot::channel();
    let (release, wait) = std::sync::mpsc::channel();
    let writer_db = f.db.clone();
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
    assert!(
        format!("{error:#}").to_ascii_lowercase().contains("locked"),
        "API write should report the database lock: {error:#}"
    );
    release.send(()).unwrap();
    writer.await.unwrap();
}

#[tokio::test]
async fn restore_fence_blocks_primary_writes() {
    let f = DbFixture::new("restore_fence");
    exec_sql(
        &f.db,
        "INSERT INTO meta(key, value) VALUES ('restore_fence', '1')
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        (),
    )
    .await;
    let tx_err =
        f.db.with_conn(|c| {
            c.transaction_immediate()?;
            Ok(())
        })
        .await
        .expect_err("fenced writes must fail");
    assert!(
        tx_err.to_string().contains("restore is in progress"),
        "{tx_err:#}"
    );
    let exec_err =
        f.db.with_conn(|c| {
            c.execute_bounded(
                "UPDATE meta SET value = 'blocked' WHERE key = 'schema_family'",
                (),
                SQL_CAP,
            )?;
            Ok(())
        })
        .await
        .expect_err("fenced autocommit writes must fail");
    assert!(
        exec_err.to_string().contains("restore is in progress"),
        "{exec_err:#}"
    );
}

#[tokio::test]
async fn failed_or_timed_out_connection_is_discarded_before_pool_reuse() {
    let mut f = DbFixture::new("discard_failed_connection");
    let timeout_err =
        f.db.with_conn(|_| {
            Err::<(), _>(database_operation_timed_out(
                "test operation",
                Duration::from_millis(1),
            ))
        })
        .await
        .expect_err("simulated operation must time out");
    assert!(is_database_operation_timeout(&timeout_err));
    assert_eq!(
        f.db.connections.idle.lock().len(),
        1,
        "timed-out connection must not be returned to the idle pool"
    );

    let first = ConnectionLease::checkout(Arc::clone(&f.db.connections)).unwrap();
    let replacement = ConnectionLease::checkout(Arc::clone(&f.db.connections)).unwrap();
    drop((first, replacement));
    assert_eq!(f.db.connections.idle.lock().len(), 2);

    Arc::get_mut(&mut f.db.connections).unwrap().remote = true;
    let remote_err =
        f.db.with_conn(|_| Err::<(), _>(anyhow::anyhow!("simulated transport failure")))
            .await
            .expect_err("simulated remote operation must fail");
    assert!(
        remote_err
            .to_string()
            .contains("simulated transport failure")
    );
    assert_eq!(
        f.db.connections.idle.lock().len(),
        1,
        "failed remote connection must not be returned to the idle pool"
    );
}

#[tokio::test]
async fn cancelled_caller_does_not_release_blocking_task_permit() {
    let f = DbFixture::new("cancelled_permit");
    let worker_db = f.db.clone();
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
    assert_eq!(f.db.permits.available_permits(), 1);
    assert_eq!(f.db.connections.idle.lock().len(), 1);

    task.abort();
    tokio::task::yield_now().await;
    assert_eq!(
        f.db.permits.available_permits(),
        1,
        "aborting the async caller must not release blocking work's permit"
    );
    assert_eq!(
        f.db.connections.idle.lock().len(),
        1,
        "aborting the async caller must not return an in-use connection"
    );

    release_tx.send(()).unwrap();
    // The blocking task returns its connection before it drops the permit.
    drop(
        tokio::time::timeout(Duration::from_secs(2), f.db.permits.acquire_many(2))
            .await
            .expect("released blocking work must return its permit")
            .unwrap(),
    );
    assert_eq!(f.db.permits.available_permits(), 2);
    assert_eq!(f.db.connections.idle.lock().len(), 2);
}

// =========================================================================
// Section 3: Bootstrap Seeding, Config Parts & Legacy Log Archival
// =========================================================================

#[tokio::test]
async fn fresh_bootstrap_seeds_globals_versions_and_loads_config_parts() {
    let f = DbFixture::new("fresh_bootstrap");
    let versions = get_primary_versions_sync(&f.db).unwrap();
    assert!(
        versions.config > 0,
        "atomic seed must publish config visibility"
    );
    assert!(
        versions.slash > 0,
        "atomic command seed must publish slash visibility"
    );

    let (rules, commands, templates, badwords, global_voice, rule_ids) =
        f.db.with_conn_sync(|conn| {
            let rules: i64 = conn.query_row(
                "SELECT COUNT(*) FROM rules WHERE guild_id = ?1",
                params![GLOBAL_SCOPE],
                |r| Ok(r.get(0)?),
            )?;
            let commands: i64 = conn.query_row(
                "SELECT COUNT(*) FROM commands WHERE guild_id = ?1",
                params![GLOBAL_SCOPE],
                |r| Ok(r.get(0)?),
            )?;
            let templates: i64 = conn.query_row(
                "SELECT COUNT(*) FROM templates WHERE guild_id = ?1",
                params![GLOBAL_SCOPE],
                |r| Ok(r.get(0)?),
            )?;
            let badwords: i64 =
                conn.query_row("SELECT COUNT(*) FROM badwords", (), |r| Ok(r.get(0)?))?;
            let global_voice: i64 = conn.query_row(
                "SELECT COUNT(*) FROM commands WHERE guild_id = 0 AND name = 'voice'",
                (),
                |r| Ok(r.get(0)?),
            )?;
            let mut stmt =
                conn.prepare("SELECT rule_id FROM rules WHERE guild_id = 0 ORDER BY rule_id")?;
            let ids = stmt
                .query_map((), |r| Ok(r.get::<String>(0)?))?
                .collect::<Result<Vec<_>>>()?;
            Ok((rules, commands, templates, badwords, global_voice, ids))
        })
        .unwrap();
    assert_eq!(rules, crate::types::RULE_IDS.len() as i64);
    assert!(commands >= 20, "built-in commands seeded");
    assert_eq!(templates, crate::types::EVENT_TYPES.len() as i64);
    assert_eq!(badwords, 0, "no badwords by default");
    assert_eq!(
        global_voice, 0,
        "voice must not be seeded into shared global commands"
    );
    let mut expected_ids: Vec<String> = crate::types::RULE_IDS
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
    expected_ids.sort();
    assert_eq!(rule_ids, expected_ids);

    // Regression: load_config_parts must return rules, commands (including binary overlay voice),
    // templates, and log channels for a real guild.
    let parts = load_config_parts(&f.db, 271083998816632834).await.unwrap();
    assert_eq!(parts.rules.len(), crate::types::RULE_IDS.len());
    assert!(parts.commands.len() >= 20);
    assert!(matches!(
        parts
            .commands
            .get("voice")
            .expect("effective config must include binary overlay voice")
            .behavior,
        crate::types::Behavior::Voice
    ));
    assert_eq!(parts.templates.len(), crate::types::EVENT_TYPES.len());
    assert!(parts.templates.contains_key("automod"));
    assert!(parts.log_channels.is_empty());
}

#[test]
fn migration_archives_legacy_global_log_channels() {
    let tmp = tmp_db_path("archive_global_logchannels");
    let conn = Connection::open(&tmp).unwrap();
    apply_historical_core(&conn, 0, 2);
    conn.execute_bounded(
        "INSERT INTO log_channels (guild_id, event_type, channel_id) VALUES (0, 'automod', 12345)",
        (),
        SQL_CAP,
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

// =========================================================================
// Section 4: Startup Readiness, Retry, Bootstrap Fencing & Remote Errors
// =========================================================================

#[tokio::test]
async fn config_version_bumps_on_settings_write() {
    let f = DbFixture::new("cfgver");
    let v0 = get_config_version(&f.db).await.unwrap();
    assert!(v0 > 0, "initial seed publishes its config version");
    upsert_settings(&f.db, 1, &GuildSettings::default())
        .await
        .unwrap();
    assert_eq!(get_config_version(&f.db).await.unwrap(), v0 + 1);
    // A remote database must never be opened without both URL and token.
    for (url, token, expected) in [
        (
            "libsql://example.invalid",
            "",
            "JMODGUARD_DB_TOKEN is required",
        ),
        ("", "configured-token", "JMODGUARD_DB_URL is required"),
    ] {
        let err = Db::open_with(DbOpenOptions {
            url: url.into(),
            token: token.into(),
            ..db_options(&f.path, true)
        })
        .map(|_| ())
        .expect_err("incomplete remote credentials should fail");
        assert!(err.to_string().contains(expected), "unexpected: {err:#}");
    }
}

#[tokio::test]
async fn api_open_refuses_and_times_out_on_unready_db() {
    let tmp = tmp_db_path("unmigrated");
    let mut conn = Connection::open(&tmp).unwrap();
    let api_opts = db_options(&tmp, false);

    let err = Db::open_with(api_opts.clone())
        .map(|_| ())
        .expect_err("unmigrated open should fail");
    assert!(err.to_string().contains("schema is behind"), "{err:#}");
    assert!(is_schema_not_ready(&err));

    let timeout_err =
        Db::open_with_until_ready(api_opts.clone(), 2, std::time::Duration::from_millis(1))
            .await
            .map(|_| ())
            .expect_err("must not succeed without bot migrate");
    let msg = format!("{timeout_err:#}");
    assert!(msg.contains("timed out retrying database open"), "{msg}");
    assert!(is_schema_not_ready(&timeout_err));

    // Migrated schema with terminal defaults but incomplete bootstrap must still fence API.
    migrate_conn(&mut conn).unwrap();
    write_terminal_defaults_meta(&conn, &GuildSettings::default()).unwrap();
    drop(conn);
    let err = Db::open_with(api_opts.clone())
        .map(|_| ())
        .expect_err("API must not open before default rows are seeded");
    assert!(is_schema_not_ready(&err), "{err:#}");
    assert!(
        err.to_string().contains("bootstrap is incomplete"),
        "{err:#}"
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
fn api_open_retries_until_bot_migrates() {
    let tmp = tmp_db_path("api_retry_migrate");
    Connection::open(&tmp).unwrap();
    let api_opts = db_options(&tmp, false);
    let bot_opts = DbOpenOptions {
        read_only: false,
        migrate: true,
        ..api_opts.clone()
    };
    let before = Db::open_with(api_opts.clone())
        .map(|_| ())
        .expect_err("API must not open before bot migrate");
    assert!(is_schema_not_ready(&before), "{before:#}");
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

#[tokio::test]
async fn api_open_retries_while_bot_holds_sqlite_lock() {
    let (tmp, db) = open_tmp_db("api_retry_locked");
    drop(db);

    // A rollback-journal writer lets the API read bootstrap state but blocks
    // the pooled connection from switching to WAL, forcing a real busy retry.
    let lock = Connection::open(&tmp).unwrap();
    lock.execute_batch("PRAGMA journal_mode=DELETE; BEGIN IMMEDIATE")
        .unwrap();
    let probe = Arc::new(StartupProbe::default());
    let _guard = enter_startup_probe(Some(probe.clone()));
    let open = Db::open_with_until_ready(db_options(&tmp, false), 10, Duration::from_millis(25));
    tokio::pin!(open);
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
    lock.execute_batch("ROLLBACK").unwrap();
    open.await
        .expect("API must recover from the transient bot lock");
    drop(lock);
    cleanup_db(&tmp);
}

#[test]
fn migrate_open_until_ready_timeout_is_not_an_api_wait() {
    let tmp = tmp_db_path("migrate_retry_timeout");
    let lock_path = tmp.clone();
    let (locked_tx, locked_rx) = std::sync::mpsc::channel();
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
        db_options(&tmp, true),
        2,
        std::time::Duration::from_millis(1),
    ))
    .map(|_| ())
    .expect_err("exclusive lock must exhaust the retry budget");
    let msg = format!("{err:#}");
    assert!(msg.contains("timed out retrying database open"), "{msg}");
    let lower = msg.to_ascii_lowercase();
    assert!(
        lower.contains("database is locked") || lower.contains("database is busy"),
        "timeout must chain the exclusive-lock failure: {msg}"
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
        url: "libsql://database.example".into(),
        token: "token".into(),
        ..db_options(&tmp_db_path("remote_budget_unused"), true)
    });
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
    let local = startup_open_retry(&db_options(&tmp_db_path("local_budget_unused"), true));
    assert_eq!(local.budget, Duration::from_secs(30));
}

#[tokio::test]
async fn globals_seed_satisfaction_handles_complete_extra_and_missing_rows() {
    let (tmp, db) = open_tmp_db("seed_satisfaction");
    let v0 = get_primary_versions(&db).await.unwrap();
    drop(db);

    // Completed migrate-open must not need another seed transaction.
    let conn = Connection::open(&tmp).unwrap();
    assert!(super::bootstrap::globals_seed_satisfied(&conn).unwrap());
    drop(conn);
    let db = Db::open(&tmp, 2).unwrap();
    let v1 = get_primary_versions(&db).await.unwrap();
    assert_eq!((v1.config, v1.slash), (v0.config, v0.slash));

    // An extra custom row keeps seed satisfied and stays intact on reopen.
    exec_sql(
        &db,
        "INSERT INTO rules (guild_id, rule_id, data) VALUES (0, 'operator-extra', '{}')",
        (),
    )
    .await;
    drop(db);
    let conn = Connection::open(&tmp).unwrap();
    assert!(super::bootstrap::globals_seed_satisfied(&conn).unwrap());
    drop(conn);
    let db = Db::open(&tmp, 2).unwrap();
    assert_eq!(
        query_i64(
            &db,
            "SELECT COUNT(*) FROM rules WHERE guild_id = 0 AND rule_id = 'operator-extra'",
            (),
        )
        .await,
        1
    );

    // Deleting a shipped row while the extra custom row keeps the count must mark
    // globals unsatisfied, restore the shipped row, and preserve operator customizations.
    let marker = r#"{"name":"stats","response":"operator-owned"}"#.to_string();
    exec_sql(
        &db,
        "DELETE FROM rules WHERE guild_id = 0 AND rule_id = ?1",
        params![crate::types::RULE_IDS[0]],
    )
    .await;
    exec_sql(
        &db,
        "UPDATE commands SET data = ?1 WHERE guild_id = 0 AND name = 'stats'",
        params![marker.clone()],
    )
    .await;
    drop(db);
    let conn = Connection::open(&tmp).unwrap();
    assert!(
        !super::bootstrap::globals_seed_satisfied(&conn).unwrap(),
        "a missing shipped rule must not count as seeded because a custom row kept the count"
    );
    drop(conn);

    let db = Db::open(&tmp, 2).unwrap();
    assert_eq!(
        query_i64(
            &db,
            "SELECT COUNT(*) FROM rules WHERE guild_id = 0 AND rule_id = ?1",
            params![crate::types::RULE_IDS[0]],
        )
        .await,
        1,
        "INSERT OR IGNORE must put the shipped rule back"
    );
    assert_eq!(
        query_i64(
            &db,
            "SELECT COUNT(*) FROM rules WHERE guild_id = 0 AND rule_id = 'operator-extra'",
            (),
        )
        .await,
        1,
        "the operator row must stay"
    );
    assert_eq!(
        query_string(
            &db,
            "SELECT data FROM commands WHERE guild_id = 0 AND name = 'stats'",
            (),
        )
        .await,
        marker,
        "a customized command must not be rewritten"
    );
    drop(db);
    let conn = Connection::open(&tmp).unwrap();
    assert!(super::bootstrap::globals_seed_satisfied(&conn).unwrap());
    drop(conn);
    cleanup_db(&tmp);
}

#[test]
fn startup_retries_transient_remote_errors_but_not_auth() {
    let interactive = anyhow::anyhow!(
        "Hrana: `cursor error`: `error at step 0: (error code: TRANSACTION_TIMEOUT) `Transaction timed out``"
    );
    assert!(is_remote_interactive_timeout(&interactive));
    assert!(!is_database_operation_timeout(&interactive));
    assert_eq!(
        startup_retry_kind(&interactive, true),
        Some(StartupRetryKind::InteractiveTransaction)
    );
    assert!(is_startup_retryable(&interactive, true));
    assert!(!is_startup_retryable(&interactive, false));

    let timeout = anyhow::anyhow!("remote database connect timed out after 75s");
    assert_eq!(
        startup_retry_kind(&timeout, true),
        Some(StartupRetryKind::Transport)
    );
    assert!(is_startup_retryable(&timeout, true));
    assert!(!is_startup_retryable(&timeout, false));

    for (msg, expected) in [
        ("tcp connect error: connection refused", true),
        (
            "Hrana: `api error: `status=503 Service Unavailable, body=``",
            true,
        ),
        ("Hrana: `api error: `status=502 Bad Gateway, body=``", true),
        ("tls handshake: client authentication timed out", true),
        (
            "Hrana: `api error: `status=401 Unauthorized, body=``",
            false,
        ),
        ("Hrana: `api error: `status=403 Forbidden, body=``", false),
        ("attempt to write a readonly database", false),
        ("Hrana: not authorized", false),
        ("not authorized, try again", false),
        ("permission denied: connection reset", false),
    ] {
        assert_eq!(
            is_startup_retryable(&anyhow::anyhow!(msg), true),
            expected,
            "{msg}"
        );
    }

    let annotated = anyhow::Error::new(RemoteTokenCannotWrite("not authorized, try again".into()));
    assert!(!is_startup_retryable(&annotated, true));
    let schema = anyhow::anyhow!(SchemaNotReady("schema is behind".into()));
    assert!(is_startup_retryable(&schema, false));
    assert!(is_startup_retryable(&schema, true));
}

#[tokio::test]
async fn remote_interactive_read_retries_only_transaction_timeouts() {
    let mut attempts = 0u32;
    let value = retry_remote_interactive_read(|| {
        attempts += 1;
        let current = attempts;
        async move {
            if current < 3 {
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
    assert_eq!((value, attempts), (7, 3));

    let mut membership_attempts = 0u32;
    let error = retry_remote_interactive_read(|| {
        membership_attempts += 1;
        async { Err::<(), _>(EnrollmentChanged.into()) }
    })
    .await
    .expect_err("membership errors must not be retried");
    assert!(error.is::<EnrollmentChanged>());
    assert_eq!(membership_attempts, 1);
}

#[test]
fn ensure_api_writes_allowed_fails_closed_on_query_only() {
    let tmp = tmp_db_path("api_write_probe_query_only");
    let _bot = Db::open(&tmp, 2).expect("bot migrate-open");
    let conn = Connection::open(&tmp).unwrap();
    conn.execute_batch("PRAGMA query_only=ON;").unwrap();
    let err = ensure_api_writes_allowed(&conn)
        .expect_err("query_only connection must fail the API write probe");
    assert!(err.to_string().contains("cannot write"), "{err:#}");
    assert!(err.downcast_ref::<RemoteTokenCannotWrite>().is_some());
    assert!(!is_startup_retryable(&err, true));
    cleanup_db(&tmp);
}

#[test]
fn migrate_open_fences_only_when_bootstrap_is_incomplete() {
    let tmp = tmp_db_path("migrate_fence");
    let empty = Connection::open(&tmp).unwrap();
    assert!(migrate_open_fence(&empty).unwrap() == ApiBootstrapFence::Required);
    drop(empty);

    let bot = Db::open_with(db_options(&tmp, true)).expect("bot migrate-open");
    bot.with_conn_sync(|conn| {
        assert!(migrate_open_fence(conn)? == ApiBootstrapFence::PreserveReady);
        Ok(())
    })
    .unwrap();
    Db::open_with(db_options(&tmp, false))
        .expect("API must open while the bot reconnects a ready database");

    bot.with_conn_sync(|conn| {
        clear_bootstrap_complete(conn)?;
        assert!(migrate_open_fence(conn)? == ApiBootstrapFence::Required);
        Ok(())
    })
    .unwrap();
    let err = Db::open_with(db_options(&tmp, false))
        .map(|_| ())
        .expect_err("API must wait while bootstrap is incomplete");
    assert!(is_schema_not_ready(&err), "{err:#}");
    cleanup_db(&tmp);
}

// =========================================================================
// Section 5: Badwords, Copy Guild Config, Onboarding Trap & Log Channels
// =========================================================================

#[tokio::test]
async fn badword_write_validation_and_guild_isolation() {
    let f = DbFixture::new("badword_validation_idor");
    let id_a = add_badword(&f.db, 11, "spam", None).await.unwrap();
    let id_b = add_badword(&f.db, 22, "scam", None).await.unwrap();
    let id_g = add_badword(&f.db, GLOBAL_SCOPE, "global", None)
        .await
        .unwrap();

    for (id, guild) in [(id_a, 22), (id_g, 11)] {
        let err = delete_badword(&f.db, id, guild)
            .await
            .expect_err("cross-scope delete should fail");
        assert!(err.to_string().contains("not found"), "unexpected: {err:#}");
        assert!(
            !err.to_string().contains("for this guild"),
            "must not leak guild-scope detail: {err:#}"
        );
    }
    delete_badword(&f.db, id_b, 22).await.unwrap();
    delete_badword(&f.db, id_g, GLOBAL_SCOPE).await.unwrap();

    let patho = add_badword(&f.db, 11, r"\w{100000}", None)
        .await
        .expect_err("pathological pattern must be rejected at persist");
    assert!(
        patho.to_string().contains("invalid regex") || patho.to_string().contains("size"),
        "unexpected: {patho:#}"
    );
    let huge = "a".repeat(crate::normalize::USER_REGEX_MAX_PATTERN_BYTES + 1);
    let oversized = add_badword(&f.db, 11, &huge, None)
        .await
        .expect_err("oversized pattern must be rejected");
    assert!(oversized.to_string().contains("too long"), "{oversized:#}");
}

#[tokio::test]
async fn copy_badwords_filters_clears_refuses_and_rolls_back_atomically() {
    let f = DbFixture::new("copy_badwords_matrix");

    // Mixed valid + legacy pathological row: skips invalid and copies valid.
    add_badword(&f.db, 11, "scam", None).await.unwrap();
    exec_sql(
        &f.db,
        "INSERT INTO badwords (guild_id, pattern, note) VALUES (11, ?1, NULL)",
        params![r"\w{100000}"],
    )
    .await;
    let res = copy_guild_config(&f.db, 11, 22, vec!["badwords".into()])
        .await
        .unwrap();
    assert_eq!(res.copied, vec!["badwords"]);
    assert_eq!(res.skipped_badwords, 1);
    let words = list_badwords(&f.db, 22).await.unwrap();
    assert_eq!(words.len(), 1);
    assert_eq!(words[0].pattern, "scam");
    assert!(words[0].with_status().valid);

    // Intentional empty replace: empty source clears destination.
    let res = copy_guild_config(&f.db, 33, 22, vec!["badwords".into()])
        .await
        .unwrap();
    assert_eq!(res.copied, vec!["badwords"]);
    assert_eq!(res.skipped_badwords, 0);
    assert!(list_badwords(&f.db, 22).await.unwrap().is_empty());

    // All-invalid source (pathological, oversized, syntax error) refuses and preserves dest.
    add_badword(&f.db, 22, "keep-me", None).await.unwrap();
    for (guild, pattern) in [
        (44_i64, r"\w{100000}".to_string()),
        (
            44,
            "a".repeat(crate::normalize::USER_REGEX_MAX_PATTERN_BYTES + 1),
        ),
        (55, "(".to_string()),
    ] {
        exec_sql(
            &f.db,
            "INSERT INTO badwords (guild_id, pattern, note) VALUES (?1, ?2, NULL)",
            params![guild, pattern],
        )
        .await;
    }
    let err = copy_guild_config(&f.db, 44, 22, vec!["badwords".into()])
        .await
        .expect_err("all-invalid source must refuse copy");
    assert!(
        err.to_string().contains("refused")
            || err.to_string().contains("destination left unchanged"),
        "{err:#}"
    );
    let err = copy_guild_config(&f.db, 55, 22, vec!["settings".into(), "badwords".into()])
        .await
        .expect_err("syntax-invalid badwords must refuse before writes");
    assert!(err.to_string().contains("refused"), "{err:#}");

    // Atomic transaction: "all" copy rolls back settings when badwords refuse.
    let settings = GuildSettings {
        prefix: "!src".into(),
        ..Default::default()
    };
    upsert_settings(&f.db, 44, &settings).await.unwrap();
    let err = copy_guild_config(&f.db, 44, 22, vec!["all".into()])
        .await
        .expect_err("all-invalid badwords must refuse entire copy");
    assert!(err.to_string().contains("refused"), "{err:#}");
    assert_ne!(get_settings(&f.db, 22).await.unwrap().prefix, "!src");
    let dest = list_badwords(&f.db, 22).await.unwrap();
    assert_eq!(dest.len(), 1);
    assert_eq!(dest[0].pattern, "keep-me");
}

#[tokio::test]
async fn copy_sections_replace_overrides_and_reset_onboarding_trap_role() {
    let f = DbFixture::new("copy_sections_onboarding");

    // Source inherits from global while destination has local overrides; copy clears them.
    let mut rule = crate::defaults::default_rules().into_iter().next().unwrap();
    let rule_id = crate::types::RULE_IDS[0];
    rule.enabled = false;
    upsert_rule(&f.db, 22, rule_id, &rule).await.unwrap();
    let command = sample_plan_command();
    upsert_command(&f.db, 22, &command.name, &command)
        .await
        .unwrap();
    upsert_template(&f.db, 22, "member_join", "destination-only template")
        .await
        .unwrap();
    copy_guild_config(
        &f.db,
        11,
        22,
        vec!["rules".into(), "commands".into(), "templates".into()],
    )
    .await
    .unwrap();
    assert!(get_rule(&f.db, 22, rule_id).await.unwrap().is_none());
    assert!(
        get_command_row(&f.db, 22, &command.name)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        get_template_row(&f.db, 22, "member_join")
            .await
            .unwrap()
            .is_none()
    );

    // Copying a configured onboarding trap disables it and clears server-specific role IDs.
    let trap_id = crate::onboarding_trap::RULE_ID;
    let mut trap = get_rule(&f.db, 0, trap_id).await.unwrap().unwrap();
    trap.enabled = true;
    trap.dry_run = false;
    trap.params["role_id"] = serde_json::json!("30");
    trap.params["remove_role_ids"] = serde_json::json!(["31"]);
    upsert_rule(&f.db, 10, trap_id, &trap).await.unwrap();
    copy_guild_config(&f.db, 10, 20, vec!["rules".into()])
        .await
        .unwrap();
    let copied = get_rule(&f.db, 20, trap_id).await.unwrap().unwrap();
    assert!(!copied.enabled);
    assert_eq!(
        copied.params,
        serde_json::json!({"role_id": null, "join_window_minutes": 30})
    );
    assert_eq!(get_rule(&f.db, 10, trap_id).await.unwrap(), Some(trap));
}

#[tokio::test]
async fn log_channels_validate_snowflakes_accept_rejoin_and_reject_cross_guild_copy() {
    let f = DbFixture::new("log_channels_rules");
    let err = upsert_log_channel(&f.db, 11, "member_join", -1)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("positive Discord snowflake"));
    assert!(list_log_channels(&f.db, 11).await.unwrap().is_empty());

    upsert_log_channel(&f.db, 11, "member_rejoin", 12_345)
        .await
        .unwrap();
    assert_eq!(
        list_log_channels(&f.db, 11).await.unwrap(),
        vec![("member_rejoin".into(), 12_345)]
    );

    let err = copy_guild_config(&f.db, 11, 22, vec!["logchannels".into()])
        .await
        .expect_err("cross-guild logchannels must refuse");
    assert!(err.to_string().contains("server-specific"), "{err:#}");
    assert!(list_log_channels(&f.db, 22).await.unwrap().is_empty());

    // "all" skips logchannels without failing other sections.
    let res = copy_guild_config(&f.db, 11, 22, vec!["all".into()])
        .await
        .unwrap();
    assert!(res.skipped_logchannels);
    assert!(!res.copied.contains(&"logchannels"));
    assert!(list_log_channels(&f.db, 22).await.unwrap().is_empty());

    // Same guild — logchannels is a no-op, not a false "copied".
    let same = copy_guild_config(&f.db, 11, 11, vec!["logchannels".into()])
        .await
        .unwrap();
    assert!(!same.copied.contains(&"logchannels"));
    assert!(!same.skipped_logchannels);
}

// =========================================================================
// Section 6: Stats, Versions, Capacity Reclaim & Snowflake Serialization
// =========================================================================

#[tokio::test]
async fn guild_and_moderation_stats_are_scoped_and_filter_routine_events() {
    let f = DbFixture::new("guild_moderation_stats");
    let baseline = get_config_version(&f.db).await.unwrap();
    add_warn(&f.db, 111, 1, 9, "spam").await.unwrap();
    add_warn(&f.db, 222, 3, 9, "spam").await.unwrap();
    add_warn(&f.db, 222, 4, 9, "spam").await.unwrap();
    record_ban(&f.db, 222, 4, Some(9), "spam").await.unwrap();
    // No historical member/message tables are needed for guild stats.
    f.db.with_conn_sync(|conn| {
        conn.execute_batch_bounded(
            "DROP TABLE IF EXISTS messages; DROP TABLE IF EXISTS members;",
            SQL_CAP,
        )
    })
    .unwrap();
    let s1 = guild_stats(&f.db, 111).await.unwrap();
    let s2 = guild_stats(&f.db, 222).await.unwrap();
    assert_eq!((s1.warns, s1.bans, s2.warns, s2.bans), (1, 0, 2, 1));
    let wire = serde_json::to_value(s1).unwrap();
    assert!(wire.get("messages").is_none() && wire.get("members").is_none());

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
        insert_event(&f.db, 11, event, None, None, data)
            .await
            .unwrap();
    }
    // Transitional rows can contain malformed JSON; they must not break stats.
    f.db.with_conn_sync(|conn| {
        conn.execute_batch_bounded(
            "INSERT INTO events (guild_id,event_type,data,created_at)
             VALUES (11,'automod','invalid',''), (11,'plan_executed',NULL,'');",
            SQL_CAP,
        )
    })
    .unwrap();
    assert_eq!(guild_stats(&f.db, 11).await.unwrap().events, 0);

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
            insert_event(&f.db, guild, event, None, None, data)
                .await
                .unwrap();
        }
        assert_eq!(
            guild_stats(&f.db, guild).await.unwrap().events,
            retained.len() as i64
        );
    }
    // Counting does not erase or hide ambiguous/routine legacy audit rows.
    assert_eq!(
        query_events(&f.db, 11, None, None, 200)
            .await
            .unwrap()
            .len(),
        routine.len() + 2 + retained.len()
    );
    assert_eq!(get_config_version(&f.db).await.unwrap(), baseline);
}

#[tokio::test]
async fn config_and_slash_versions_bump_only_on_effective_writes() {
    let f = DbFixture::new("versions_dual_process");
    let api = Db::open_with(db_options(&f.path, false)).unwrap();
    let v0 = get_config_version(&f.db).await.unwrap();
    let s0 = get_slash_registry_version(&f.db).await.unwrap();
    assert!(s0 > 0);

    // No-op deletes and empty patches bump neither version.
    delete_command(&f.db, 99, "nope").await.unwrap();
    delete_rule(&f.db, 99, "mention_spam").await.unwrap();
    patch_settings(&f.db, 1, None, None, None).await.unwrap();
    assert_eq!(get_config_version(&f.db).await.unwrap(), v0);
    assert_eq!(get_slash_registry_version(&f.db).await.unwrap(), s0);

    // Settings write via API bumps config_version on both processes, not slash version.
    upsert_settings(&api, 42, &GuildSettings::default())
        .await
        .unwrap();
    assert_eq!(get_config_version(&f.db).await.unwrap(), v0 + 1);
    assert_eq!(get_config_version(&api).await.unwrap(), v0 + 1);
    assert_eq!(get_slash_registry_version(&f.db).await.unwrap(), s0);

    // Command upsert and delete bump slash_registry_version and config_version.
    let cmd = crate::defaults::custom_command_fixture("slashpressure");
    upsert_command(&f.db, 1, "slashpressure", &cmd)
        .await
        .unwrap();
    assert_eq!(get_slash_registry_version(&f.db).await.unwrap(), s0 + 1);
    assert!(get_config_version(&f.db).await.unwrap() >= v0 + 2);
    let (loaded_version, _, loaded_commands) =
        load_slash_commands_with_version(&f.db, 1).await.unwrap();
    assert_eq!(loaded_version, s0 + 1);
    assert_eq!(
        loaded_commands.get(&cmd.name).map(|loaded| &loaded.name),
        Some(&cmd.name)
    );

    delete_command(&f.db, 1, &cmd.name).await.unwrap();
    assert_eq!(get_slash_registry_version(&f.db).await.unwrap(), s0 + 2);
}

#[test]
fn completed_core_opens_for_inspection_and_reclaim_above_scaled_growth_stop() {
    let path = tmp_db_path("pressure_reconnect");
    let bot_options = db_options(&path, true);
    let initialized = Db::open_with(bot_options.clone()).unwrap();
    initialized
        .with_conn_sync(|conn| {
            conn.execute_rows(
                "INSERT INTO warns(guild_id,user_id,moderator_id,reason,created_at) VALUES(42,9,3,'pressure','2026-01-01')",
                (),
                1,
            )?;
            conn.execute_rows("INSERT INTO rules(guild_id,rule_id,data) VALUES(42,'pressure','{}')", (), 1)?;
            conn.execute_rows("INSERT INTO rules(guild_id,rule_id,data) VALUES(42,'pressure-delete','{}')", (), 1)?;
            conn.execute_rows("INSERT INTO commands(guild_id,name,data) VALUES(42,'pressure','{}')", (), 1)?;
            conn.execute_rows("INSERT INTO guild_settings(guild_id,settings) VALUES(42,'{}')", (), 1)?;
            conn.execute_rows("INSERT INTO badwords(id,guild_id,pattern) VALUES(5,42,'pressure')", (), 1)?;
            Ok(())
        })
        .unwrap();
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
            assert_ordinary_write_exhausted(&api);
            tokio_test_block_on(async {
                assert_eq!(clear_warns(&bot, 42, 9).await.unwrap(), 1);
                assert_eq!(clear_warns(&bot, 42, 9).await.unwrap(), 0);
                delete_rule(&bot, 42, "pressure-delete").await.unwrap();
                delete_badword(&bot, 5, 42).await.unwrap();
                let before = get_primary_versions(&bot).await.unwrap();
                assert!(wipe_departed_directory_guild_data(&bot, 42).await.unwrap());
                let after = get_primary_versions(&bot).await.unwrap();
                assert_eq!(
                    (after.config, after.slash),
                    (before.config + 1, before.slash + 1)
                );
            });
        },
    );
    cleanup_db(&path);
}

#[test]
fn known_bad_image_removal_uses_reclaim_above_scaled_growth_stop() {
    let path = tmp_db_path("known_bad_pressure");
    let bot_options = db_options(&path, true);
    let initialized = Db::open_with(bot_options.clone()).unwrap();
    let (hash, other_hash, absent_hash) = ("ab".repeat(32), "cd".repeat(32), "ef".repeat(32));
    tokio_test_block_on(async {
        let enrollment = enroll_guild(&initialized, 42, 100).await.unwrap().unwrap();
        let scope = ConfigurationScope::Guild(enrollment);
        let write = ConfigurationWriteScope::new(scope.clone(), scope).unwrap();
        add_enrolled_known_bad_image(&initialized, write, &hash, None)
            .await
            .unwrap();
        initialized
            .with_conn(move |conn| {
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
            assert_ordinary_write_exhausted(&bot);
            tokio_test_block_on(async {
                let scope =
                    ConfigurationScope::Guild(guild_enrollment(&bot, 42).await.unwrap().unwrap());
                let write = ConfigurationWriteScope::new(scope.clone(), scope).unwrap();
                assert!(
                    add_enrolled_known_bad_image(&bot, write.clone(), &absent_hash, None)
                        .await
                        .unwrap_err()
                        .to_string()
                        .contains("capacity budget exhausted")
                );
                let before = get_primary_versions(&bot).await.unwrap();
                assert!(
                    remove_enrolled_known_bad_image(&bot, write.clone(), &hash)
                        .await
                        .unwrap()
                );
                assert!(parts(&bot, 42).await.known_bad_images.is_empty());
                let after_remove = get_primary_versions(&bot).await.unwrap();
                assert_eq!(after_remove.config, before.config + 1);
                for (digest, expect_err) in [
                    (hash.as_str(), false),
                    (absent_hash.as_str(), false),
                    ("not-a-digest", true),
                ] {
                    let res = remove_enrolled_known_bad_image(&bot, write.clone(), digest).await;
                    if expect_err {
                        assert!(res.is_err());
                    } else {
                        assert!(!res.unwrap());
                    }
                    assert_eq!(
                        get_primary_versions(&bot).await.unwrap().config,
                        after_remove.config
                    );
                }
                assert!(wipe_departed_directory_guild_data(&bot, 99).await.unwrap());
                assert_eq!(
                    query_i64(
                        &bot,
                        "SELECT count(*) FROM known_bad_images WHERE guild_id=99",
                        (),
                    )
                    .await,
                    0
                );
            });
        },
    );
    cleanup_db(&path);
}

#[tokio::test]
async fn snowflake_wire_serialization_and_event_data_healing() {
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

    for (id, guild_id, expected) in [(1, 9007199254740993i64, "9007199254740993"), (2, 0, "0")] {
        let json = serde_json::to_value(
            Badword {
                id,
                guild_id,
                pattern: "scam".into(),
                note: None,
            }
            .with_status(),
        )
        .unwrap();
        assert_eq!(json["guild_id"], expected);
        assert!(json["guild_id"].is_string());
    }

    let f = DbFixture::new("event_snowflakes");
    let safe = (1i64 << 53) - 1;
    for (index, id) in [1, safe - 1, safe, safe + 1, safe + 2, i64::MAX]
        .into_iter()
        .enumerate()
    {
        let guild = 11 + index as i64;
        let nested = id as u64 + 1;
        insert_event(
            &f.db,
            guild,
            "message_delete",
            Some(id),
            None,
            &serde_json::json!({"channel_id": id, "message_id": 99, "nested": {"id": nested}}),
        )
        .await
        .unwrap();
        let rows = query_events(&f.db, guild, None, None, 10).await.unwrap();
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
        assert_eq!(
            serde_json::to_value(&rows[0]).unwrap()["user_id"],
            id.to_string()
        );
    }

    // Legacy numeric snowflake blobs heal on read.
    let snow = 9007199254740993i64;
    exec_sql(
        &f.db,
        "INSERT INTO events (guild_id, event_type, user_id, actor_id, data, created_at)
         VALUES (1, 'message_edit', NULL, NULL, ?1, 't')",
        params![format!(r#"{{"channel_id":{snow},"message_id":1}}"#)],
    )
    .await;
    let rows = query_events(&f.db, 1, None, None, 10).await.unwrap();
    let data: serde_json::Value = serde_json::from_str(rows[0].data.as_deref().unwrap()).unwrap();
    assert_eq!(data["channel_id"], "9007199254740993");
    assert_eq!(data["message_id"], 1);
}

// =========================================================================
// Section 7: Settings Inheritance, Patching, Healing, Copy & Terminal Defaults
// =========================================================================

#[tokio::test]
async fn settings_patch_inheritance_overrides_and_validation() {
    let f = DbFixture::new("settings_patch_all");
    let db = &f.db;

    // Prefix trimming and empty/whitespace rejection.
    assert_eq!(patch(db, 7, Some("  ?  "), None, None).await.prefix, "?");
    assert_eq!(
        settings_ov(db, 7).await.unwrap().prefix.as_deref(),
        Some("?")
    );
    for (guild, bad_prefix) in [(7, "   "), (GLOBAL_SCOPE, "")] {
        let err = patch_settings(db, guild, Some(Some(bad_prefix.into())), None, None)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("prefix cannot be empty"),
            "{err:#}"
        );
    }

    // Guild without a settings row inherits global.
    patch(db, GLOBAL_SCOPE, Some("g"), Some("GlobalBot"), Some(14)).await;
    assert_eq!(get_settings(db, 4242).await.unwrap().prefix, "g");
    assert!(settings_ov(db, 4242).await.is_none());

    // Patch overrides only changed fields, clears row when matching parent, and null clears field.
    patch(db, 77, Some("p"), None, None).await;
    let ov = settings_ov(db, 77).await.unwrap();
    assert_eq!(
        (ov.prefix.as_deref(), ov.bot_name, ov.retention_days),
        (Some("p"), None, None)
    );
    let eff = get_settings(db, 77).await.unwrap();
    assert_eq!(
        (
            eff.prefix.as_str(),
            eff.bot_name.as_str(),
            eff.retention_days
        ),
        ("p", "", 14)
    );
    patch(db, 77, Some("g"), None, None).await;
    assert!(settings_ov(db, 77).await.is_none());

    patch(db, 88, None, None, Some(30)).await;
    assert_eq!(get_settings(db, 88).await.unwrap().retention_days, 30);
    patch_settings(db, 88, None, None, Some(None))
        .await
        .unwrap();
    assert_eq!(
        settings_ov(db, 88).await.and_then(|o| o.retention_days),
        None
    );
    assert_eq!(get_settings(db, 88).await.unwrap().retention_days, 14);

    // Patching strips legacy materialized inherited fields.
    let legacy = serde_json::to_string(&GuildSettingsOverride {
        prefix: Some("g".into()),
        bot_name: None,
        retention_days: Some(14),
    })
    .unwrap();
    exec_sql(
        db,
        "INSERT INTO guild_settings (guild_id, settings) VALUES (78, ?1)",
        params![legacy],
    )
    .await;
    patch(db, 78, None, None, Some(30)).await;
    let ov = settings_ov(db, 78).await.unwrap();
    assert_eq!(
        (ov.prefix, ov.bot_name, ov.retention_days),
        (None, None, Some(30))
    );

    // Intentional hardcoded-default pins must survive write path when global differs.
    let d = GuildSettings::default();
    patch(
        db,
        42,
        Some(&d.prefix),
        Some(&d.bot_name),
        Some(d.retention_days),
    )
    .await;
    let ov = settings_ov(db, 42).await.unwrap();
    assert_eq!(
        (ov.prefix.as_deref(), ov.bot_name, ov.retention_days),
        (Some("!"), None, Some(7))
    );
    let eff = get_settings(db, 42).await.unwrap();
    assert_eq!(
        (
            eff.prefix.as_str(),
            eff.bot_name.as_str(),
            eff.retention_days
        ),
        ("!", "", 7)
    );
}

#[tokio::test]
async fn copy_settings_copies_overrides_and_excludes_global_nickname() {
    let f = DbFixture::new("copy_settings_global_nick");
    let db = &f.db;

    // Global settings never persist a guild nickname via patch or copy.
    patch(db, GLOBAL_SCOPE, Some("@@"), Some("not-global"), None).await;
    let global = settings_ov(db, GLOBAL_SCOPE).await.unwrap();
    assert_eq!(
        (global.prefix.as_deref(), global.bot_name),
        (Some("@@"), None)
    );

    // Empty source clears destination override; explicit source copies override only.
    patch(db, 22, Some("old"), None, None).await;
    assert_eq!(
        copy_sections(db, 11, 22, &["settings"]).await.copied,
        vec!["settings"]
    );
    assert!(settings_ov(db, 22).await.is_none());
    assert_eq!(get_settings(db, 22).await.unwrap().prefix, "@@");

    patch(db, 11, Some("src"), None, None).await;
    assert_eq!(
        copy_sections(db, 11, 22, &["settings"]).await.copied,
        vec!["settings"]
    );
    let ov = settings_ov(db, 22).await.unwrap();
    assert_eq!((ov.prefix.as_deref(), ov.bot_name), (Some("src"), None));

    patch(db, 12, None, Some("guild-only"), None).await;
    copy_sections(db, 12, GLOBAL_SCOPE, &["settings"]).await;
    assert!(
        settings_ov(db, GLOBAL_SCOPE)
            .await
            .unwrap()
            .bot_name
            .is_none()
    );

    // Intentional hardcoded-default pin copies and previews faithfully when global differs.
    let d = GuildSettings::default();
    patch(db, GLOBAL_SCOPE, Some("?"), Some("GlobalBot"), Some(30)).await;
    patch(
        db,
        11,
        Some(&d.prefix),
        Some(&d.bot_name),
        Some(d.retention_days),
    )
    .await;
    let preview = preview_settings_after_copy(db, 11, 22).await.unwrap();
    assert_eq!(
        (
            preview.prefix.as_str(),
            preview.bot_name.as_str(),
            preview.retention_days
        ),
        ("!", "", 7)
    );
    assert_eq!(
        copy_sections(db, 11, 22, &["settings"]).await.copied,
        vec!["settings"]
    );
    let ov = settings_ov(db, 22).await.unwrap();
    assert_eq!(
        (ov.prefix.as_deref(), ov.bot_name, ov.retention_days),
        (Some("!"), None, Some(7))
    );
}

#[tokio::test]
async fn settings_heal_normalizes_legacy_blobs_and_corrupt_rows() {
    let (tmp, db) = open_tmp_db("settings_heal");
    patch(&db, GLOBAL_SCOPE, Some("?"), Some(""), Some(7)).await;
    let full_default = serde_json::to_string(&GuildSettings::default()).unwrap();
    let partial_bang = serde_json::to_string(&GuildSettingsOverride {
        prefix: Some("!".into()),
        bot_name: None,
        retention_days: None,
    })
    .unwrap();
    let full_retention = serde_json::to_string(&GuildSettingsOverride {
        prefix: Some("?".into()),
        bot_name: Some(String::new()),
        retention_days: Some(30),
    })
    .unwrap();
    for (guild, raw) in [
        (99, full_default.clone()),
        (88, partial_bang),
        (77, full_retention),
        (55, "{not-json".into()),
    ] {
        exec_sql(
            &db,
            "INSERT INTO guild_settings (guild_id, settings) VALUES (?1, ?2)",
            params![guild, raw],
        )
        .await;
    }

    let db = reopen_db(db, &tmp);
    // 99: ambiguous full default preserved; 88: partial ! preserved; 77: retention-only; 55: cleared.
    for (guild, expected) in [
        (99, (Some("!"), None, None)),
        (88, (Some("!"), None, None)),
        (77, (None, None, Some(30))),
    ] {
        let ov = settings_ov(&db, guild).await.unwrap();
        assert_eq!(
            (ov.prefix.as_deref(), ov.bot_name, ov.retention_days),
            expected
        );
    }
    assert_eq!(get_settings(&db, 99).await.unwrap().prefix, "!");
    assert!(settings_ov(&db, 55).await.is_none());
    assert_eq!(get_settings(&db, 55).await.unwrap().prefix, "?");
    assert!(get_config_version(&db).await.unwrap() >= 1);

    // Pure default blob on global and guild when global matches Default -> normalized/removed.
    exec_sql(
        &db,
        "UPDATE guild_settings SET settings = ?1 WHERE guild_id = 0",
        params![full_default.clone()],
    )
    .await;
    exec_sql(
        &db,
        "INSERT INTO guild_settings (guild_id, settings) VALUES (66, ?1)",
        params![full_default],
    )
    .await;
    let db = reopen_db(db, &tmp);
    assert!(
        settings_ov(&db, GLOBAL_SCOPE)
            .await
            .unwrap_or_default()
            .is_empty()
    );
    assert!(settings_ov(&db, 66).await.is_none());
    assert_eq!(
        get_settings(&db, 55).await.unwrap().prefix,
        GuildSettings::default().prefix
    );
    drop(db);
    cleanup_db(&tmp);
}

#[tokio::test]
async fn settings_heal_respects_bot_authority_and_checksum_skip() {
    let (tmp, db) = open_tmp_db("settings_heal_authority");
    let v_first = get_config_version(&db).await.unwrap();
    let checksum = |conn_db: &Db| {
        conn_db
            .with_conn_sync(|conn| {
                Ok(meta_string_conn(conn, META_SETTINGS_HEAL_CHECKSUM)?
                    .and_then(|s| s.parse::<u64>().ok()))
            })
            .unwrap()
    };
    let c1 = checksum(&db);
    drop(db);

    // Second open skips heal when checksum unchanged (deterministic FNV checksum).
    let api = Db::open_with(db_options(&tmp, false)).unwrap();
    assert_eq!(get_config_version(&api).await.unwrap(), v_first);
    assert_eq!(checksum(&api), c1);
    assert_eq!(
        c1,
        Some(
            api.with_conn_sync(|conn| guild_settings_checksum_conn(conn))
                .unwrap()
        )
    );
    drop(api);

    // Corrupt row is ignored by runtime reads and left untouched by API open, then healed by bot.
    let db = Db::open(&tmp, 2).unwrap();
    exec_sql(
        &db,
        "INSERT INTO guild_settings (guild_id, settings) VALUES (44, '{not-json')",
        (),
    )
    .await;
    assert_eq!(
        get_settings(&db, 44).await.unwrap().prefix,
        db.read_terminal_defaults().unwrap().prefix
    );
    assert!(get_settings_override(&db, 44).await.unwrap().is_none());
    let v_before_heal = get_config_version(&db).await.unwrap();
    drop(db);

    let api = Db::open_with(db_options(&tmp, false)).unwrap();
    assert_eq!(
        query_string(
            &api,
            "SELECT settings FROM guild_settings WHERE guild_id = 44",
            (),
        )
        .await,
        "{not-json"
    );
    drop(api);

    let bot = Db::open_with(db_options(&tmp, true)).unwrap();
    assert!(get_config_version(&bot).await.unwrap() > v_before_heal);
    assert!(get_settings_override(&bot, 44).await.unwrap().is_none());
    drop(bot);
    cleanup_db(&tmp);
}

#[tokio::test]
async fn terminal_defaults_meta_drives_seed_api_reads_and_live_updates() {
    let tmp = tmp_db_path("terminal_defaults");
    let bot = Db::open_with(DbOpenOptions {
        default_prefix: "bot!".into(),
        retention_days: 21,
        ..db_options(&tmp, true)
    })
    .unwrap();

    // Seed normalizes global override relative to config terminal defaults.
    let ov = get_settings_override(&bot, GLOBAL_SCOPE)
        .await
        .unwrap()
        .unwrap_or_default();
    assert!(ov.prefix.is_none() && ov.bot_name.is_none());
    assert_eq!(bot.read_terminal_defaults().unwrap().prefix, "bot!");
    assert_eq!(bot.read_terminal_defaults().unwrap().retention_days, 21);
    assert_eq!(
        get_settings(&bot, GLOBAL_SCOPE).await.unwrap().prefix,
        "bot!"
    );

    exec_sql(
        &bot,
        "UPDATE guild_settings SET settings = '{}' WHERE guild_id = 0",
        (),
    )
    .await;
    // API with different process config must use durable meta from bot.
    let api = Db::open_with(DbOpenOptions {
        default_prefix: "api!".into(),
        retention_days: 3,
        ..db_options(&tmp, false)
    })
    .unwrap();
    assert_eq!(api.read_terminal_defaults().unwrap().prefix, "bot!");
    assert_eq!(api.read_terminal_defaults().unwrap().retention_days, 21);
    let eff = get_settings(&api, 99).await.unwrap();
    assert_eq!((eff.prefix.as_str(), eff.retention_days), ("bot!", 21));
    let parts = load_config_parts(&api, 99).await.unwrap();
    assert_eq!(
        (
            parts.settings.prefix.as_str(),
            parts.settings.retention_days
        ),
        ("bot!", 21)
    );

    // Bot reopen updates terminal defaults and live API sees it without restart.
    drop(bot);
    let _bot2 = Db::open_with(DbOpenOptions {
        default_prefix: "b!".into(),
        ..db_options(&tmp, true)
    })
    .unwrap();
    assert_eq!(get_settings(&api, 1).await.unwrap().prefix, "b!");
    drop(api);

    // Missing terminal defaults meta refuses API open.
    exec_sql(
        &_bot2,
        "DELETE FROM meta WHERE key = 'settings_terminal_defaults'",
        (),
    )
    .await;
    drop(_bot2);
    let err = Db::open_with(db_options(&tmp, false))
        .map(|_| ())
        .expect_err("API must refuse when terminal defaults meta is missing");
    assert!(
        err.to_string().contains("settings_terminal_defaults"),
        "{err:#}"
    );
    cleanup_db(&tmp);
}

// =========================================================================
// Section 8: Built-in & Voice Command Protection, Overrides & Copying
// =========================================================================

#[tokio::test]
async fn builtin_and_voice_commands_cannot_be_replaced_via_any_writer() {
    let f = DbFixture::new("builtin_voice_writers");
    let voice = default_cmd("voice");
    let mut disabled_voice = voice.clone();
    disabled_voice.enabled = false;
    let renamed_voice = CommandDef {
        name: "vc_lookup".into(),
        ..voice.clone()
    };
    let voice_hijack = custom_command_hijack(
        "customvc",
        &["voice", "VOICE"],
        crate::types::Behavior::Help,
    );
    let kick_hijack = custom_command_hijack("kick", &[], crate::types::Behavior::Help);
    let stats_hijack = custom_command_hijack("stats", &[], crate::types::Behavior::Help);
    let yeet_hijack = custom_command_hijack("mykick", &["yeet"], crate::types::Behavior::Help);
    let help_hijack = custom_command_hijack("myhelp", &["commands"], crate::types::Behavior::Say);
    let mut ban_desc = default_cmd("ban");
    ban_desc.description = "global ban edit".into();
    let mut ban_access = ban_desc.clone();
    ban_access.enabled = false;
    ban_access.permission = "owner".into();
    ban_access.roles = vec![555];
    ban_access.channels = vec![777];
    let mut ban_alias = ban_access.clone();
    ban_alias.aliases = vec!["extra-ban-alias".into()];

    let global_rejections: [(&str, &CommandDef, &str); 11] = [
        (
            "voice",
            &disabled_voice,
            "can only be changed for one server",
        ),
        (
            "vc_lookup",
            &renamed_voice,
            "cannot be written to the database",
        ),
        ("voicealias", &voice, "cannot be written to the database"),
        (
            "customvc",
            &voice_hijack,
            "cannot be written to the database",
        ),
        ("mykick", &kick_hijack, "cannot be written to the database"),
        (
            "mystats",
            &stats_hijack,
            "cannot be written to the database",
        ),
        ("mykick", &yeet_hijack, "cannot be written to the database"),
        ("myhelp", &help_hijack, "cannot be written to the database"),
        ("ban", &ban_desc, "can only be changed for one server"),
        ("ban", &ban_access, "can only be changed for one server"),
        ("ban", &ban_alias, "can only be changed for one server"),
    ];
    let before = get_primary_versions(&f.db).await.unwrap();
    for mode in ["direct", "dashboard", "control"] {
        for (name, cmd, needle) in &global_rejections {
            let err = save_command_via(&f.db, mode, ConfigurationScope::Global, name, cmd)
                .await
                .unwrap_err();
            assert!(err.to_string().contains(needle), "{mode} {name}: {err:#}");
        }
    }
    assert_eq!(
        get_primary_versions(&f.db).await.unwrap().config_revision,
        before.config_revision
    );

    // Guild overrides of voice and built-in settings are allowed, but behavior/permission/alias rules hold.
    upsert_command(&f.db, 10, "voice", &voice).await.unwrap();
    let mut ban = default_cmd("ban");
    ban.description = "guild-specific ban copy".into();
    ban.aliases = vec!["custom-ban-alias".into()];
    upsert_command(&f.db, 10, "ban", &ban).await.unwrap();

    let ban_voice = CommandDef {
        behavior: crate::types::Behavior::Voice,
        ..ban.clone()
    };
    let ban_widened = CommandDef {
        permission: "everyone".into(),
        ..ban.clone()
    };
    let ban_stolen = CommandDef {
        aliases: vec!["k".into()],
        ..ban.clone()
    };
    for (cmd, needle) in [
        (
            &ban_voice,
            "keeps its behavior; only its settings can change",
        ),
        (&ban_widened, "needs at least `mod` permission"),
        (&ban_stolen, "alias `k` belongs to built-in command `kick`"),
    ] {
        let err = upsert_command(&f.db, 10, "ban", cmd).await.unwrap_err();
        assert!(err.to_string().contains(needle), "{err:#}");
    }
    assert_eq!(
        cmd_req(&f.db, 10, "ban").await.description,
        "guild-specific ban copy"
    );
}

#[tokio::test]
async fn builtin_command_overrides_apply_narrowly_and_require_flag_on_load() {
    let f = DbFixture::new("builtin_overrides_load");
    let shipped_ban = default_cmd("ban");
    let shipped_voice = default_cmd("voice");
    let shipped_kick = default_cmd("kick");

    // Valid guild override applies on guild 10 only, including narrowed access in slash registry.
    let mut ban_override = shipped_ban.clone();
    ban_override.description = "guild ban override".into();
    ban_override.aliases = vec!["hammer".into()];
    ban_override.enabled = false;
    ban_override.permission = "owner".into();
    ban_override.roles = vec![555];
    ban_override.channels = vec![777];
    ban_override.cooldown_secs = 42;
    upsert_command(&f.db, 10, "ban", &ban_override)
        .await
        .unwrap();

    // Raw voice override with changed behavior keeps Behavior::Voice on load.
    let mut raw_voice = shipped_voice.clone();
    raw_voice.description = "guild voice override".into();
    raw_voice.enabled = false;
    raw_voice.behavior = crate::types::Behavior::Say;
    raw_voice.builtin_override = true;
    // Raw widened ban row on guild 11 must clamp permission; flagged global seed must be ignored.
    let mut widened = shipped_ban.clone();
    widened.permission = "everyone".into();
    widened.builtin_override = true;
    let mut global_seed = shipped_ban.clone();
    global_seed.description = "stale global seed".into();
    global_seed.enabled = false;
    global_seed.builtin_override = true;
    // Unflagged guild built-in row is ignored until written through the writer.
    let mut stale_kick = shipped_kick.clone();
    stale_kick.description = "copied from an old global seed".into();
    stale_kick.enabled = false;
    let raw_kick = serde_json::to_string(&stale_kick).unwrap();
    assert!(!raw_kick.contains("builtin_override"));

    for (sql, guild, data) in [
        (
            "INSERT INTO commands(guild_id,name,data) VALUES (?1,'voice',?2)",
            10_i64,
            serde_json::to_string(&raw_voice).unwrap(),
        ),
        (
            "INSERT INTO commands(guild_id,name,data) VALUES (?1,'ban',?2)",
            11,
            serde_json::to_string(&widened).unwrap(),
        ),
        (
            "UPDATE commands SET data = ?2 WHERE guild_id = ?1 AND name = 'ban'",
            0,
            serde_json::to_string(&global_seed).unwrap(),
        ),
        (
            "INSERT INTO commands(guild_id,name,data) VALUES (?1,'kick',?2)",
            10,
            raw_kick,
        ),
    ] {
        exec_sql(&f.db, sql, params![guild, data]).await;
    }

    let parts10 = load_config_parts(&f.db, 10).await.unwrap();
    let (_, _, slash10) = load_slash_commands_with_version(&f.db, 10).await.unwrap();
    for ban in [&parts10.commands["ban"], &slash10["ban"]] {
        assert!(matches!(ban.behavior, crate::types::Behavior::Ban { .. }));
        assert_eq!(
            (
                ban.description.as_str(),
                &ban.aliases,
                ban.enabled,
                ban.permission.as_str(),
                &ban.roles,
                &ban.channels,
                ban.cooldown_secs,
            ),
            (
                "guild ban override",
                &vec!["hammer".to_string()],
                false,
                "owner",
                &vec![555],
                &vec![777],
                42,
            )
        );
    }
    let v10 = &parts10.commands["voice"];
    assert_eq!(
        (
            v10.description.as_str(),
            v10.enabled,
            v10.permission.as_str()
        ),
        (
            "guild voice override",
            false,
            shipped_voice.permission.as_str()
        )
    );
    assert!(matches!(v10.behavior, crate::types::Behavior::Voice));

    let parts11 = load_config_parts(&f.db, 11).await.unwrap();
    assert_ne!(parts11.commands["ban"].description, "guild ban override");
    assert_eq!(parts11.commands["ban"].permission, shipped_ban.permission);
    for guild in [12, 0] {
        let parts = load_config_parts(&f.db, guild).await.unwrap();
        assert_eq!(parts.commands["ban"].description, shipped_ban.description);
        assert!(parts.commands["ban"].enabled);
    }

    // Unflagged kick row ignored until saved via writer, which flags it; custom never flagged.
    assert_eq!(
        parts10.commands["kick"].description,
        shipped_kick.description
    );
    assert!(parts10.commands["kick"].enabled);
    upsert_command(&f.db, 10, "kick", &stale_kick)
        .await
        .unwrap();
    assert!(cmd_req(&f.db, 10, "kick").await.builtin_override);
    let after_kick = parts(&f.db, 10).await;
    assert_eq!(
        after_kick.commands["kick"].description,
        "copied from an old global seed"
    );
    assert!(!after_kick.commands["kick"].enabled);
    let mut custom = crate::defaults::custom_command_fixture("hello");
    custom.builtin_override = true;
    upsert_command(&f.db, 10, "hello", &custom).await.unwrap();
    assert!(!cmd_req(&f.db, 10, "hello").await.builtin_override);
}

#[tokio::test]
async fn copying_commands_handles_builtin_overrides_and_legacy_stats() {
    let f = DbFixture::new("copy_commands_overrides_stats");
    let db = &f.db;
    let mut ban = default_cmd("ban");
    ban.description = "server ban".into();
    ban.grant_roles = vec![555];
    upsert_command(db, 10, "ban", &ban).await.unwrap();
    upsert_command(
        db,
        0,
        "hello",
        &crate::defaults::custom_command_fixture("hello"),
    )
    .await
    .unwrap();
    let mut greet = crate::defaults::custom_command_fixture("greet");
    greet.grant_roles = vec![555];
    upsert_command(db, 10, "greet", &greet).await.unwrap();

    // Legacy Behavior::Stats rows are never copied from source and preserved on destination.
    for (guild, name) in [(10_i64, "source-report"), (11, "keep-report")] {
        let mut cmd = crate::defaults::custom_command_fixture(name);
        cmd.behavior = crate::types::Behavior::Stats;
        exec_sql(
            db,
            "INSERT INTO commands (guild_id, name, data) VALUES (?1, ?2, ?3)",
            params![guild, name, serde_json::to_string(&cmd).unwrap()],
        )
        .await;
    }
    for name in ["keep-report", "copy-me"] {
        upsert_command(db, 10, name, &crate::defaults::custom_command_fixture(name))
            .await
            .unwrap();
    }

    copy_sections(db, 10, 11, &["commands"]).await;
    let copied_ban = cmd_req(db, 11, "ban").await;
    assert_eq!(
        (copied_ban.description.as_str(), copied_ban.grant_roles),
        ("server ban", vec![555])
    );
    let cmds11 = parts(db, 11).await.commands;
    assert!(!cmds11.contains_key("source-report"));
    assert!(cmds11["keep-report"].behavior.is_system_admin_only());
    assert!(!cmds11["copy-me"].behavior.is_system_admin_only());

    // Global -> server: global built-in rows are seeds, never overrides.
    copy_sections(db, 0, 12, &["commands"]).await;
    assert!(get_command_row(db, 12, "ban").await.unwrap().is_none());
    assert!(get_command_row(db, 12, "hello").await.unwrap().is_some());

    // Server -> global: global scope takes no built-in rows and strips grant_roles.
    copy_sections(db, 10, 0, &["commands"]).await;
    assert!(get_command_row(db, 0, "ban").await.unwrap().is_none());
    assert_ne!(parts(db, 0).await.commands["ban"].description, "server ban");
    let global_greet = cmd_req(db, 0, "greet").await;
    assert!(global_greet.grant_roles.is_empty());
    assert_eq!(global_greet.description, greet.description);
}

// =========================================================================
// Section 9: Nickname Outbox & Validation
// =========================================================================

#[tokio::test]
async fn nickname_outbox_generation_precommit_and_validation() {
    let f = DbFixture::new("nickname_outbox_basic");
    let db = &f.db;

    // Permanent Discord failure (length > 32) rejects before enqueue.
    assert!(
        patch_settings(db, 46, None, Some(Some("x".repeat(33))), None)
            .await
            .is_err()
    );
    assert!(pending_nicks(db, i64::MAX).await.is_empty());

    // Pre-commit reconcile retains work for the old authoritative value.
    enroll_guild(db, 43, 100).await.unwrap();
    request_nickname_reconcile(db, 43).await.unwrap();
    let pre = pending_nicks(db, 0).await;
    assert_eq!(pre[0].nickname, String::new());
    acknowledge_nickname_reconcile(db, &pre[0]).await.unwrap();

    // Generation 1 cannot ack a newer generation 2 write.
    enroll_guild(db, 42, 100).await.unwrap();
    patch(db, 42, None, Some("first"), None).await;
    let first = pending_nicks(db, 0).await;
    assert_eq!(
        (
            first[0].guild_id,
            first[0].generation,
            first[0].nickname.as_str()
        ),
        (42, 1, "first")
    );
    patch(db, 42, None, Some("second"), None).await;
    acknowledge_nickname_reconcile(db, &first[0]).await.unwrap();
    let second = pending_nicks(db, 0).await;
    assert_eq!(
        (
            second[0].guild_id,
            second[0].generation,
            second[0].nickname.as_str()
        ),
        (42, 2, "second")
    );
    acknowledge_nickname_reconcile(db, &second[0])
        .await
        .unwrap();
    assert!(pending_nicks(db, 0).await.is_empty());
}

#[tokio::test]
async fn nickname_outbox_migration_does_not_adopt_unbound_guild_nicknames() {
    let tmp = tmp_db_path("nickname_outbox_migration");
    let legacy = Connection::open(&tmp).unwrap();
    apply_historical_core(&legacy, 0, 4);
    for (guild, json) in [
        (42i64, r#"{"bot_name":"Legacy nickname"}"#),
        (43, r#"{"bot_name":""}"#),
        (0, r#"{"bot_name":"Global nickname"}"#),
    ] {
        legacy
            .execute_bounded(
                "INSERT INTO guild_settings (guild_id, settings) VALUES (?1, ?2)",
                params![guild, json],
                SQL_CAP,
            )
            .unwrap();
    }
    apply_historical_core(&legacy, 4, CORE_BASELINE_VERSION);
    drop(legacy);

    let db = Db::open(&tmp, 2).unwrap();
    enroll_guild(&db, 42, 100).await.unwrap();
    assert!(pending_nicks(&db, 0).await.is_empty());
    assert_eq!(nick_state(&db, 42).await, NicknameReconcileState::Dormant);
    drop(db);
    cleanup_db(&tmp);
}

#[tokio::test]
async fn nickname_reconcile_persists_retry_terminal_and_dormant_lifecycle() {
    let f = DbFixture::new("nickname_outbox_lifecycle");
    let db = &f.db;

    // Retry schedule -> terminal stop -> preserved across reconnect.
    enroll_guild(db, 44, 100).await.unwrap();
    request_nickname_reconcile(db, 44).await.unwrap();
    let job = pending_nicks(db, 100).await.remove(0);
    assert!(
        !schedule_nickname_reconcile_retry(db, &job, 100, "transport", "temporary")
            .await
            .unwrap()
    );
    assert!(pending_nicks(db, 104).await.is_empty());
    let job = pending_nicks(db, 10_000).await.remove(0);
    finish_nickname_reconcile(
        db,
        &job,
        NicknameReconcileStop::Terminal,
        "discord_50013",
        "missing permissions",
        10_000,
    )
    .await
    .unwrap();
    assert!(pending_nicks(db, 20_000).await.is_empty());
    enroll_guild(db, 44, 100).await.unwrap();
    assert_eq!(nick_state(db, 44).await, NicknameReconcileState::Terminal);

    // Departed guild stays dormant across rejoin; first join needs no reconcile.
    enroll_guild(db, 45, 100).await.unwrap();
    request_nickname_reconcile(db, 45).await.unwrap();
    retire_guild_enrollment(db, 45, 100).await.unwrap();
    assert!(pending_nicks(db, 20_000).await.is_empty());
    enroll_guild(db, 45, 101).await.unwrap();
    enroll_guild(db, 46, 100).await.unwrap();
    assert!(pending_nicks(db, 20_000).await.is_empty());

    // Late completion of invalidated generation cannot erase departure Dormant state.
    placed_before_erasure(db, 47).await;
    enroll_guild(db, 47, 100).await.unwrap();
    request_nickname_reconcile(db, 47).await.unwrap();
    let in_flight = pending_nicks(db, 20_000)
        .await
        .into_iter()
        .find(|j| j.guild_id == 47)
        .unwrap();
    retire_guild_enrollment(db, 47, 100).await.unwrap();
    finish_nickname_reconcile(
        db,
        &in_flight,
        NicknameReconcileStop::Terminal,
        "late_error",
        "late Discord response",
        20_001,
    )
    .await
    .unwrap();
    acknowledge_nickname_reconcile(db, &in_flight)
        .await
        .unwrap();
    assert_eq!(nick_state(db, 47).await, NicknameReconcileState::Dormant);

    // Rejected settings request must not reset Terminal nickname state.
    enroll_guild(db, 48, 100).await.unwrap();
    request_nickname_reconcile(db, 48).await.unwrap();
    let terminal = pending_nicks(db, 20_000)
        .await
        .into_iter()
        .find(|j| j.guild_id == 48)
        .unwrap();
    finish_nickname_reconcile(
        db,
        &terminal,
        NicknameReconcileStop::Terminal,
        "discord_50013",
        "missing permissions",
        20_000,
    )
    .await
    .unwrap();
    assert!(
        patch_settings_with_nickname_reconcile(db, 48, Some(Some(" ".into())), None, None, true)
            .await
            .is_err()
    );
    assert_eq!(nick_state(db, 48).await, NicknameReconcileState::Terminal);
}

// =========================================================================
// Section 10: Rule Validation & Bootstrap Content/Template/Stats Upgrades
// =========================================================================

#[tokio::test]
async fn image_test_rule_writes_reject_punishment_before_changing_configuration() {
    let f = DbFixture::new("image_test_rule_validation");
    let db = &f.db;
    let mut rule = crate::defaults::default_rules().remove(1);
    let before = get_primary_versions(db).await.unwrap();
    rule.dry_run = false;
    assert!(upsert_rule(db, 0, "attachment_flood", &rule).await.is_err());
    let scope =
        ConfigurationWriteScope::new(ConfigurationScope::Global, ConfigurationScope::Global)
            .unwrap();
    assert!(
        upsert_enrolled_rule(db, scope.clone(), "attachment_flood", &rule)
            .await
            .is_err()
    );
    assert_eq!(
        get_primary_versions(db).await.unwrap().config_revision,
        before.config_revision
    );

    rule.dry_run = true;
    upsert_rule(db, 0, "attachment_flood", &rule).await.unwrap();
    assert!(rule_req(db, 0, "attachment_flood").await.dry_run);

    rule.params["mode"] = serde_json::json!("exact_image");
    rule.dry_run = false;
    rule.actions = ["delete", "ban"]
        .into_iter()
        .map(|action| crate::types::ActionDef {
            at: 1,
            action: action.into(),
            duration_minutes: 0,
            delete_days: 0,
            purge_last_hour: false,
            reason: "spam match".into(),
        })
        .collect();
    upsert_rule(db, 0, "attachment_flood", &rule).await.unwrap();
    let stored = rule_req(db, 0, "attachment_flood").await;
    assert!(!stored.dry_run && stored.params["mode"] == "exact_image");

    let positional = serde_json::json!(["exact_image", 60, 3, 2]);
    rule.params = positional.clone();
    upsert_enrolled_rule(db, scope.clone(), "attachment_flood", &rule)
        .await
        .unwrap();
    let before = get_primary_versions(db).await.unwrap();
    rule.params = serde_json::json!(["exact_image", 60, 3]);
    assert!(
        upsert_enrolled_rule(db, scope, "attachment_flood", &rule)
            .await
            .is_err()
    );
    assert_eq!(
        get_primary_versions(db).await.unwrap().config_revision,
        before.config_revision
    );
    assert_eq!(rule_req(db, 0, "attachment_flood").await.params, positional);

    let mut text = crate::defaults::default_rules().remove(2);
    text.dry_run = false;
    text.actions = rule.actions;
    upsert_rule(db, 0, "repeat_text", &text).await.unwrap();
    assert!(!rule_req(db, 0, "repeat_text").await.dry_run);
}

#[tokio::test]
async fn builtin_form_params_validate_through_rule_saves() {
    let f = DbFixture::new("builtin_form_params");
    let db = &f.db;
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
        let mut rule = rule_req(db, 0, id).await;
        let original = to_json(&rule);
        let (invalid, needle, valid) = match key {
            "allowlist_codes" => (
                vec![
                    serde_json::json!("bad"),
                    serde_json::json!(true),
                    serde_json::json!({}),
                    serde_json::json!(["ok", 42]),
                    serde_json::json!(["ok", null]),
                ],
                "array of strings",
                vec![serde_json::json!([]), serde_json::json!(["code"])],
            ),
            "max_messages" => (
                vec![
                    serde_json::json!(max_messages + 1),
                    serde_json::json!(u64::MAX),
                    serde_json::json!(-1),
                    serde_json::json!(1.5),
                    serde_json::json!("10"),
                ],
                "max_messages must be",
                vec![serde_json::json!(0), serde_json::json!(max_messages)],
            ),
            _ => (
                vec![
                    serde_json::json!(0),
                    serde_json::json!(601),
                    serde_json::json!(u64::MAX),
                    serde_json::json!(-1),
                    serde_json::json!(1.5),
                    serde_json::json!("10"),
                ],
                "1–600 seconds",
                vec![serde_json::json!(1), serde_json::json!(600)],
            ),
        };
        for value in invalid {
            rule.params[key] = value;
            let error = upsert_enrolled_rule(db, scope.clone(), id, &rule)
                .await
                .unwrap_err();
            assert!(error.to_string().contains(needle), "{error}");
            assert!(upsert_rule(db, 0, id, &rule).await.is_err());
            assert_eq!(rule_json(db, 0, id).await, original);
        }
        for value in valid {
            rule.params[key] = value;
            upsert_enrolled_rule(db, scope.clone(), id, &rule)
                .await
                .unwrap();
            assert_eq!(rule_req(db, 0, id).await.params, rule.params);
        }
        // Missing legacy keys retain runtime defaults (or empty invite list).
        rule.params = serde_json::json!({});
        upsert_enrolled_rule(db, scope.clone(), id, &rule)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn command_bootstrap_upgrades_and_legacy_duration_rendering() {
    let (tmp, mut db) = open_tmp_db("cmd_bootstrap_upgrades");
    let vars = std::collections::BTreeMap::from([
        ("target".into(), "Member".into()),
        ("reason".into(), "test".into()),
        ("minutes".into(), "90".into()),
        ("seconds".into(), "90".into()),
    ]);
    let check_durations = |cfg: &ConfigParts| {
        for (name, expected) in [
            ("timeout", "Timed out Member for 90 minutes | test"),
            ("slowmode", "Slowmode set to 90s"),
        ] {
            assert_eq!(
                crate::templates::render(&cfg.commands[name].response, &vars),
                expected
            );
        }
    };
    check_durations(&parts(&db, 0).await);

    // Seed legacy kick usage on guild 42 and legacy setname on global scope.
    let legacy_kick = super::bootstrap::legacy_kick_ban_usage_payload(
        &default_cmd("kick"),
        "!kick <user> [reason]",
    )
    .unwrap();
    let mut legacy_setname = cmd_req(&db, GLOBAL_SCOPE, "setname").await;
    legacy_setname.description =
        "Set the bot's nickname in this server (omit / clear / - to reset).".into();
    legacy_setname.response = "Bot nickname set to {name}".into();
    exec_sql(
        &db,
        "INSERT INTO commands (guild_id, name, data) VALUES (42, 'kick', ?1)",
        params![legacy_kick],
    )
    .await;
    let slash_before = get_slash_registry_version(&db).await.unwrap();

    db = reopen_db(db, &tmp);
    check_durations(&parts(&db, 0).await);
    let usage = query_string(
        &db,
        "SELECT json_extract(data, '$.usage') FROM commands WHERE guild_id = 42 AND name = 'kick'",
        (),
    )
    .await;
    assert_eq!(usage, "!kick <user> [--dm] [reason]");
    assert_eq!(
        get_slash_registry_version(&db).await.unwrap(),
        slash_before + 1
    );

    exec_sql(
        &db,
        "UPDATE commands SET data = ?1 WHERE guild_id = ?2 AND name = 'setname'",
        params![
            serde_json::to_string(&legacy_setname).unwrap(),
            GLOBAL_SCOPE
        ],
    )
    .await;
    db = reopen_db(db, &tmp);
    let upgraded_setname = cmd_req(&db, GLOBAL_SCOPE, "setname").await;
    assert_eq!(upgraded_setname.response, "Bot nickname queued: {name}");
    assert!(upgraded_setname.description.starts_with("Queue "));
    drop(db);
    cleanup_db(&tmp);
}

#[tokio::test]
async fn template_bootstrap_upgrades_preserve_customizations_and_run_once() {
    let template = MigratedTemplate::new("template_upgrades");

    // 1. Readable defaults upgrade (legacy templates + legacy stats rows), once only.
    {
        let (tmp, mut db) = template.open_copy("readable_defaults");
        db.with_conn(|conn| {
            conn.execute_bounded(
                "DELETE FROM meta WHERE key = 'readable_log_defaults_v1'",
                (),
                SQL_CAP,
            )?;
            for (event, old) in crate::defaults::legacy_log_templates() {
                for guild in [0, 123] {
                    conn.execute_bounded(
                        "INSERT OR REPLACE INTO templates (guild_id, event_type, template) VALUES (?1, ?2, ?3)",
                        params![guild, event, old],
                        SQL_CAP,
                    )?;
                }
                conn.execute_bounded(
                    "INSERT INTO templates (guild_id, event_type, template) VALUES (456, ?1, ?2)",
                    params![event, format!("custom {old}")],
                    SQL_CAP,
                )?;
            }
            let mut stats = default_cmd("stats");
            stats.category = "Utility".into();
            stats.aliases.clear();
            stats.permission = "everyone".into();
            for guild in [0, 123, 456] {
                stats.description = if guild == 456 {
                    "Custom stats wording"
                } else {
                    "This server's retained moderation counts (records, warns, bans)."
                }
                .into();
                conn.execute_bounded(
                    "INSERT OR REPLACE INTO commands (guild_id, name, data) VALUES (?1, 'stats', ?2)",
                    params![guild, serde_json::to_string(&stats)?],
                    SQL_CAP,
                )?;
            }
            Ok(())
        })
        .await
        .unwrap();
        let v0 = get_primary_versions(&db).await.unwrap();
        db = reopen_db(db, &tmp);
        let v1 = get_primary_versions(&db).await.unwrap();
        assert_eq!((v1.config, v1.slash), (v0.config + 1, v0.slash + 1));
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
        // Deliberate reversion after one-time upgrade stays intact on next reopen.
        let (event, old) = crate::defaults::legacy_log_templates()[0];
        exec_sql(
            &db,
            "UPDATE templates SET template=?1 WHERE guild_id=0 AND event_type=?2",
            params![old, event],
        )
        .await;
        db = reopen_db(db, &tmp);
        let v2 = get_primary_versions(&db).await.unwrap();
        assert_eq!((v2.config, v2.slash), (v1.config, v1.slash));
        assert_eq!(
            load_config_parts(&db, 0).await.unwrap().templates[event],
            old
        );
        drop(db);
        cleanup_db(&tmp);
    }

    // 2. Attachment delete template upgrade preserves custom row.
    {
        let (tmp, mut db) = template.open_copy("attachment_delete_template");
        exec_sql(
            &db,
            "DELETE FROM meta WHERE key = 'attachment_delete_template_v1'",
            (),
        )
        .await;
        for (guild, text) in [
            (0_i64, crate::defaults::PRE_ATTACHMENT_DELETE_TEMPLATE),
            (123, crate::defaults::PRE_ATTACHMENT_DELETE_TEMPLATE),
            (456, "custom {content}"),
        ] {
            exec_sql(
                &db,
                "INSERT OR REPLACE INTO templates (guild_id,event_type,template) VALUES (?1,'message_delete',?2)",
                params![guild, text],
            )
            .await;
        }
        db = reopen_db(db, &tmp);
        let new = crate::defaults::default_templates()
            .into_iter()
            .find(|(event, _)| *event == "message_delete")
            .unwrap()
            .1;
        for guild in [0, 123] {
            assert_eq!(
                load_config_parts(&db, guild).await.unwrap().templates["message_delete"],
                new
            );
        }
        assert_eq!(
            load_config_parts(&db, 456).await.unwrap().templates["message_delete"],
            "custom {content}"
        );
        drop(db);
        cleanup_db(&tmp);
    }

    // 3. Embed defaults upgrade runs once on exact untouched rows only.
    {
        let (tmp, mut db) = template.open_copy("embed_defaults");
        db.with_conn(|conn| {
            conn.execute_bounded(
                "DELETE FROM meta WHERE key='embed_log_defaults_v1'",
                (),
                65_536,
            )?;
            for (event, old) in crate::defaults::pre_embed_log_templates() {
                for guild in [0, 123, 456] {
                    let text = if guild == 456 {
                        format!("custom {old}")
                    } else {
                        old.into()
                    };
                    conn.execute_bounded(
                        "INSERT OR REPLACE INTO templates(guild_id,event_type,template) VALUES(?1,?2,?3)",
                        params![guild, event, text],
                        65_536,
                    )?;
                }
            }
            Ok(())
        })
        .await
        .unwrap();
        let v0 = get_config_version(&db).await.unwrap();
        db = reopen_db(db, &tmp);
        assert_eq!(get_config_version(&db).await.unwrap(), v0 + 1);
        for guild in [0, 123, 456] {
            let parts = load_config_parts(&db, guild).await.unwrap();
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
        let (event, old) = crate::defaults::pre_embed_log_templates()[0];
        exec_sql(
            &db,
            "UPDATE templates SET template=?1 WHERE guild_id=0 AND event_type=?2",
            params![old, event],
        )
        .await;
        db = reopen_db(db, &tmp);
        assert_eq!(
            load_config_parts(&db, 0).await.unwrap().templates[event],
            old
        );
        assert_eq!(get_config_version(&db).await.unwrap(), v0 + 1);
        drop(db);
        cleanup_db(&tmp);
    }
}

#[tokio::test]
async fn stats_bootstrap_upgrade_reaches_saved_guilds_without_alias_theft() {
    let (tmp, mut db) = open_tmp_db("stats_upgrade_and_alias");
    assert_eq!(
        query_string(
            &db,
            "SELECT value FROM meta WHERE key='readable_log_defaults_v1'",
            (),
        )
        .await,
        "1"
    );

    // Saved guild stats rows upgrade after the presentation marker and bump versions once.
    let mut legacy = default_cmd("stats");
    legacy.category = "Utility".into();
    legacy.permission = "everyone".into();
    legacy.description = "This server's retained moderation counts (records, warns, bans).".into();
    for (guild, aliases, desc) in [
        (123_i64, vec![], legacy.description.as_str()),
        (124, vec!["status".into()], legacy.description.as_str()),
        (125, vec!["status".into()], "Operator customized Stats"),
    ] {
        let mut row = legacy.clone();
        row.aliases = aliases;
        row.description = desc.into();
        exec_sql(
            &db,
            "INSERT INTO commands(guild_id,name,data) VALUES (?1,'stats',?2)",
            params![guild, serde_json::to_string(&row).unwrap()],
        )
        .await;
    }
    let v0 = get_primary_versions(&db).await.unwrap();
    db = reopen_db(db, &tmp);
    let shipped_stats = default_cmd("stats");
    for guild in [123, 124, 125] {
        let parts = load_config_parts(&db, guild).await.unwrap();
        assert_eq!(parts.commands["stats"].permission, "admin");
        assert!(parts.commands["stats"].matches("status"));
        if guild == 125 {
            assert_eq!(
                parts.commands["stats"].description,
                shipped_stats.description
            );
        }
    }
    let v1 = get_primary_versions(&db).await.unwrap();
    assert_eq!((v1.config, v1.slash), (v0.config + 1, v0.slash + 1));
    db = reopen_db(db, &tmp);
    let v2 = get_primary_versions(&db).await.unwrap();
    assert_eq!((v2.config, v2.slash), (v1.config, v1.slash));

    // A custom command claiming STATUS alias loses the reserved alias while stats keeps it,
    // even if all stored stats rows are deleted.
    exec_sql(
        &db,
        "DELETE FROM meta WHERE key = 'readable_log_defaults_v1'",
        (),
    )
    .await;
    let mut no_alias = default_cmd("stats");
    no_alias.aliases.clear();
    exec_sql(
        &db,
        "UPDATE commands SET data=?1 WHERE name='stats'",
        params![serde_json::to_string(&no_alias).unwrap()],
    )
    .await;
    let mut custom = no_alias;
    custom.name = "custom".into();
    custom.aliases = vec!["STATUS".into()];
    exec_sql(
        &db,
        "INSERT INTO commands(guild_id,name,data) VALUES (123,'custom',?1)",
        params![serde_json::to_string(&custom).unwrap()],
    )
    .await;
    db = reopen_db(db, &tmp);
    let parts = load_config_parts(&db, 123).await.unwrap();
    assert!(parts.commands["stats"].matches("status"));
    assert!(!parts.commands["custom"].matches("status"));

    exec_sql(&db, "DELETE FROM commands WHERE name='stats'", ()).await;
    db = reopen_db(db, &tmp);
    let parts = load_config_parts(&db, 123).await.unwrap();
    assert!(parts.commands["stats"].matches("status"));
    assert!(!parts.commands["custom"].matches("status"));
    drop(db);
    cleanup_db(&tmp);
}

// =========================================================================
// Section 11: Ban Expiry
// =========================================================================

#[tokio::test]
async fn expired_ban_selection_puts_listed_guilds_last_in_list_order() {
    let f = DbFixture::new("expiry_last_guilds");
    let mut bans = Vec::new();
    for (guild, expires_at) in [(10, 100), (11, 101), (12, 102)] {
        let enrollment = enroll_guild(&f.db, guild, 1).await.unwrap().unwrap();
        record_ban(&f.db, guild, 20, None, "timed").await.unwrap();
        let ban = active_ban_row(&f.db, guild, 20).await.unwrap().unwrap();
        set_ban_expiry(&f.db, enrollment, ban, 20, expires_at)
            .await
            .unwrap();
        bans.push(ban);
    }
    for (skip_bans, skip_guilds, last_guilds, expected) in [
        (vec![], vec![], vec![10, 11], Some(12)),
        (vec![], vec![12], vec![10, 11], Some(10)),
        (vec![], vec![12], vec![99, 11, 10], Some(11)),
        (vec![], vec![11, 12], vec![98, 99, 10], Some(10)),
        (vec![], vec![10, 11, 12], vec![98, 99], None),
        (vec![bans[0]], vec![12], vec![10, 11], Some(11)),
        (vec![bans[0]], vec![11], vec![], Some(12)),
    ] {
        let got = next_expired_ban(&f.db, 200, skip_bans, skip_guilds, last_guilds)
            .await
            .unwrap()
            .map(|due| due.enrollment.guild_id);
        assert_eq!(got, expected);
    }
}

#[tokio::test]
async fn ban_expiry_survives_restart_and_preserves_untimed_bans() {
    let tmp = tmp_db_path("ban_expiry");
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
    let enrollment = enroll_guild(&db, 10, 1).await.unwrap().unwrap();
    assert!(due_ban(&db, i64::MAX).await.is_none());
    record_ban(&db, 10, 21, None, "temporary").await.unwrap();
    let ban = active_ban_row(&db, 10, 21).await.unwrap().unwrap();
    set_ban_expiry(&db, enrollment.clone(), ban, 21, 100)
        .await
        .unwrap();

    let db = reopen_db(db, &tmp);
    assert!(due_ban(&db, 99).await.is_none());
    let due = due_ban(&db, 100).await.unwrap();
    assert_eq!(due.enrollment, enrollment);
    assert_eq!((due.user, due.expires_at), (21, 100));
    assert_eq!(due_ban(&db, 100).await.unwrap().id, due.id);
    assert!(
        next_expired_ban(&db, 100, vec![due.id], vec![], vec![])
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        next_expired_ban(&db, 100, vec![], vec![10], vec![])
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
    assert!(due_ban(&db, 100).await.is_none());

    // Changed deadline invalidates prior claim.
    set_ban_expiry(&db, enrollment.clone(), due.id, 21, 150)
        .await
        .unwrap();
    assert!(!claim_expired_ban(&db, &due).await.unwrap());
    assert_eq!(due_ban(&db, 150).await.unwrap().expires_at, 150);

    record_ban(&db, 10, 22, None, "manual release")
        .await
        .unwrap();
    let ban22 = active_ban_row(&db, 10, 22).await.unwrap().unwrap();
    set_ban_expiry(&db, enrollment.clone(), ban22, 22, 200)
        .await
        .unwrap();
    mark_unbanned(&db, 10, 22).await.unwrap();
    mark_unbanned(&db, 10, 21).await.unwrap();

    // Stale ban IDs, lifted rows, and mismatched users cannot receive a deadline.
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
        set_ban_expiry(&db, enrollment, replacement, 24, 300)
            .await
            .is_err()
    );
    assert!(due_ban(&db, i64::MAX).await.is_none());
    assert!(due_ban(&db, 200).await.is_none());
    drop(db);
    cleanup_db(&tmp);
}

// =========================================================================
// Section 12: Velocity Dry-Run Upgrade & Legacy Velocity Limits
// =========================================================================

async fn clear_velocity_upgrade_marker(db: &Db) {
    exec_sql(
        db,
        "DELETE FROM meta WHERE key = 'velocity_dry_run_upgrade_v1'",
        (),
    )
    .await;
}

#[tokio::test]
async fn velocity_dry_run_upgrade_covers_defaults_inherited_and_skips_fenced() {
    let template = MigratedTemplate::new("velocity_upgrade_tpl");

    // 1. Default rows (including float/omitted/fractional limits) upgrade once; edited & fenced stay unchanged.
    {
        let (tmp, mut db) = template.open_copy("velocity_upgrade_rows");
        let fresh = rule_req(&db, 0, "velocity").await;
        assert!(fresh.enabled && !fresh.dry_run);
        clear_velocity_upgrade_marker(&db).await;

        let mut edited = fresh.clone();
        edited.params["max_messages"] = serde_json::json!(12);
        let mut relabeled = fresh.clone();
        relabeled.description = "Older shipped wording".into();
        let mut float_default = fresh.clone();
        float_default.params["max_messages"] = serde_json::json!(8.0);
        let mut omitted_limit = fresh.clone();
        omitted_limit.params = serde_json::json!({"window_secs": 10});
        let mut fractional_limit = fresh.clone();
        fractional_limit.params["max_messages"] = serde_json::json!(0.5);
        let mut float_one = fresh.clone();
        float_one.params["max_messages"] = serde_json::json!(1.0);

        for (guild, rule) in [
            (123, &relabeled),
            (124, &edited),
            (125, &float_default),
            (126, &omitted_limit),
            (127, &fractional_limit),
            (128, &float_one),
            (129, &fresh),
        ] {
            old_writer_rule(&db, guild, "velocity", to_json(rule)).await;
        }
        insert_write_fence(&db, 129).await;
        let before = get_config_version(&db).await.unwrap();

        db = reopen_db(db, &tmp);
        for guild in [0, 123, 125, 126, 127, 128] {
            let rule = rule_req(&db, guild, "velocity").await;
            assert!(rule.enabled && rule.dry_run, "guild {guild}");
        }
        assert_eq!(
            rule_req(&db, 123, "velocity").await.description,
            "Older shipped wording"
        );
        assert_eq!(rule_json(&db, 124, "velocity").await, to_json(&edited));
        assert_eq!(rule_json(&db, 129, "velocity").await, to_json(&fresh));
        assert!(get_config_version(&db).await.unwrap() > before);

        // Upgrade runs once: turning enforcement back on survives reopen.
        let mut live = rule_req(&db, 0, "velocity").await;
        live.dry_run = false;
        upsert_rule(&db, 0, "velocity", &live).await.unwrap();
        db = reopen_db(db, &tmp);
        assert!(!rule_req(&db, 0, "velocity").await.dry_run);
        drop(db);
        cleanup_db(&tmp);
    }

    // 2. Inherited default without a stored global row still upgrades to dry-run.
    {
        let (tmp, mut db) = template.open_copy("velocity_upgrade_no_global");
        clear_velocity_upgrade_marker(&db).await;
        exec_sql(&db, "DELETE FROM rules WHERE rule_id = 'velocity'", ()).await;
        assert!(!parts(&db, 123).await.rules["velocity"].dry_run);
        db = reopen_db(db, &tmp);
        let inherited = parts(&db, 123).await.rules.remove("velocity").unwrap();
        assert!(inherited.enabled && inherited.dry_run);
        assert!(rule_req(&db, 0, "velocity").await.dry_run);
        drop(db);
        cleanup_db(&tmp);
    }
}

#[tokio::test]
async fn global_copy_after_the_upgrade_keeps_velocity_in_dry_run() {
    let template = MigratedTemplate::new("velocity_copy_tpl");

    // A new install never upgraded, so a missing global row stays live.
    let (tmp_fresh, db_fresh) = template.open_copy("velocity_copy_fresh");
    copy_sections(&db_fresh, 10, 0, &["rules"]).await;
    assert!(!parts(&db_fresh, 123).await.rules["velocity"].dry_run);
    drop(db_fresh);
    cleanup_db(&tmp_fresh);

    let (tmp, mut db) = template.open_copy("velocity_copy_upgraded");
    clear_velocity_upgrade_marker(&db).await;
    db = reopen_db(db, &tmp);
    assert!(parts(&db, 123).await.rules["velocity"].dry_run);
    copy_sections(&db, 10, 0, &["rules"]).await;
    assert!(get_rule(&db, 0, "velocity").await.unwrap().is_none());
    assert!(parts(&db, 123).await.rules["velocity"].dry_run);
    assert!(
        load_web_config_snapshot(&db, 123)
            .await
            .unwrap()
            .velocity_default_dry_run
    );
    let (layers, default) = get_enrolled_builtin_rule(&db, ConfigurationScope::Global, "velocity")
        .await
        .unwrap();
    assert!(layers.global.is_none() && default.dry_run);

    db = reopen_db(db, &tmp);
    assert!(parts(&db, 123).await.rules["velocity"].dry_run);
    assert!(rule_req(&db, 0, "velocity").await.dry_run);

    // Explicit live setting is still honored.
    let mut live = parts(&db, 0).await.rules.remove("velocity").unwrap();
    live.dry_run = false;
    upsert_rule(&db, 0, "velocity", &live).await.unwrap();
    db = reopen_db(db, &tmp);
    assert!(!parts(&db, 123).await.rules["velocity"].dry_run);
    drop(db);
    cleanup_db(&tmp);
}

#[tokio::test]
async fn legacy_velocity_limit_survives_saves_and_everything_copy() {
    let f = DbFixture::new("legacy_velocity_saves_copy");
    let db = &f.db;
    enroll_guild(db, 123, 100).await.unwrap().unwrap();
    let base = rule_req(db, 0, "velocity").await;

    for mode in INVITE_SAVE_MODES {
        exec_sql(db, "DELETE FROM rules WHERE rule_id = 'velocity'", ()).await;
        let mut legacy = base.clone();
        legacy.params["max_messages"] = serde_json::json!(5000);
        old_writer_rule(db, 0, "velocity", to_json(&legacy)).await;

        legacy.enabled = false;
        save_rule_fixture(db, mode, "velocity", &legacy)
            .await
            .unwrap_or_else(|e| panic!("{mode}: unchanged limit refused: {e:#}"));
        let target = if mode.ends_with("global") || mode == "global-clear" {
            0
        } else {
            123
        };
        let saved = rule_req(db, target, "velocity").await;
        assert!(
            !saved.enabled && saved.params["max_messages"] == 5000,
            "{mode}"
        );

        legacy.params["max_messages"] = serde_json::json!(5001);
        let err = save_rule_fixture(db, mode, "velocity", &legacy)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("max_messages must be"),
            "{mode}: {err}"
        );
        assert_eq!(
            rule_req(db, target, "velocity").await.params["max_messages"],
            5000,
            "{mode}"
        );
    }

    // "all" copy keeps a legacy velocity limit alongside unrelated sections.
    let mut legacy = base;
    legacy.enabled = false;
    legacy.params["max_messages"] = serde_json::json!(5000);
    old_writer_rule(db, 10, "velocity", to_json(&legacy)).await;
    let mut ban = default_cmd("ban");
    ban.description = "server ban".into();
    upsert_command(db, 10, "ban", &ban).await.unwrap();
    copy_sections(db, 10, 11, &["all"]).await;
    assert_eq!(rule_json(db, 11, "velocity").await, to_json(&legacy));
    assert_eq!(cmd_req(db, 11, "ban").await.description, "server ban");
}

#[tokio::test]
async fn legacy_velocity_limit_handles_browser_rounding_and_global_promotion() {
    let f = DbFixture::new("legacy_velocity_rounding_promote");
    let db = &f.db;
    enroll_guild(db, 123, 100).await.unwrap().unwrap();
    let scope =
        ConfigurationWriteScope::new(ConfigurationScope::Global, ConfigurationScope::Global)
            .unwrap();
    let mut rule = rule_req(db, 0, "velocity").await;

    // Browser-rounded legacy values keep the stored exact representation.
    for (stored, submitted, expected_effective) in [
        (
            serde_json::json!(9_007_199_254_740_993u64),
            serde_json::json!(9_007_199_254_740_992u64),
            None,
        ),
        (
            serde_json::json!(u64::MAX),
            serde_json::from_str("18446744073709552000").unwrap(),
            None,
        ),
        (serde_json::json!(1.0), serde_json::json!(1), Some(8)),
        (
            serde_json::json!(1e30),
            serde_json::from_str("1000000000000000000000000000000").unwrap(),
            None,
        ),
    ] {
        rule.enabled = true;
        rule.params["max_messages"] = stored.clone();
        old_writer_rule(db, 0, "velocity", to_json(&rule)).await;
        rule.enabled = false;
        rule.params["max_messages"] = submitted;
        upsert_enrolled_rule(db, scope.clone(), "velocity", &rule)
            .await
            .unwrap();
        let saved = rule_req(db, 0, "velocity").await;
        assert!(!saved.enabled && saved.params["max_messages"] == stored);
        if let Some(eff) = expected_effective {
            assert_eq!(crate::types::velocity_max_messages(&saved.params), eff);
        }
    }

    // A different over-limit value is still rejected as a new limit.
    rule.params["max_messages"] = serde_json::json!(9_007_199_254_740_993u64);
    old_writer_rule(db, 0, "velocity", to_json(&rule)).await;
    rule.params["max_messages"] = serde_json::json!(9_007_199_254_741_000u64);
    assert!(
        upsert_enrolled_rule(db, scope, "velocity", &rule)
            .await
            .is_err()
    );

    // Promoting a server velocity rule to global preserves its stored limit semantics.
    let (integer, float) = (serde_json::json!(1), serde_json::json!(1.0));
    let mut promoted = Vec::new();
    for (destination, source) in [(&integer, &float), (&float, &integer)] {
        rule.params["max_messages"] = destination.clone();
        old_writer_rule(db, 0, "velocity", to_json(&rule)).await;
        rule.params["max_messages"] = source.clone();
        old_writer_rule(db, 123, "velocity", to_json(&rule)).await;
        rule.params["max_messages"] = integer.clone();
        save_rule_fixture(db, "global-clear", "velocity", &rule)
            .await
            .unwrap();
        let global = rule_req(db, 0, "velocity").await;
        promoted.push((
            global.params["max_messages"].clone(),
            crate::types::velocity_max_messages(&global.params),
        ));
        assert!(get_rule(db, 123, "velocity").await.unwrap().is_none());
    }
    assert_eq!(promoted, [(float, 8), (integer, 1)]);

    // Without an override, editor shows global; with an override omitting max_messages, fallback wins.
    rule.params["max_messages"] = serde_json::json!(1.0);
    old_writer_rule(db, 0, "velocity", to_json(&rule)).await;
    rule.params["max_messages"] = serde_json::json!(1);
    save_rule_fixture(db, "global-clear", "velocity", &rule)
        .await
        .unwrap();
    assert_eq!(
        crate::types::velocity_max_messages(&rule_req(db, 0, "velocity").await.params),
        8
    );

    rule.params["max_messages"] = serde_json::json!(1);
    old_writer_rule(db, 0, "velocity", to_json(&rule)).await;
    rule.params.as_object_mut().unwrap().remove("max_messages");
    old_writer_rule(db, 123, "velocity", to_json(&rule)).await;
    save_rule_fixture(db, "global-clear", "velocity", &rule)
        .await
        .unwrap();
    let global = rule_req(db, 0, "velocity").await;
    assert!(global.params.get("max_messages").is_none());
    assert_eq!(crate::types::velocity_max_messages(&global.params), 8);
}

// =========================================================================
// Section 13: Invite Description Upgrade, Reads, Save Guard & Copy Guard
// =========================================================================

#[tokio::test]
async fn invite_description_upgrade_and_old_writer_reapplication() {
    use crate::defaults::{INVITE_DESCRIPTION as CURRENT, OLD_INVITE_DESCRIPTION as OLD};
    let (tmp, mut db) = open_tmp_db("invite_description_upgrade");

    // 1. Initial one-time upgrade without marker updates exact OLD rows and preserves custom.
    exec_sql(
        &db,
        "DELETE FROM meta WHERE key = 'invite_description_v1'",
        (),
    )
    .await;
    let mut seed_rule = default_rule("Invite links");
    seed_rule.enabled = false;
    seed_rule.params = serde_json::json!({"allowlist_guilds": ["123"], "operator_key": true});
    for (guild, desc) in [(0_i64, OLD), (123, OLD), (456, "My custom invite guidance")] {
        seed_rule.description = desc.into();
        old_writer_rule(&db, guild, "invite", to_json(&seed_rule)).await;
    }
    let v0 = get_primary_versions(&db).await.unwrap();
    db = reopen_db(db, &tmp);
    let shipped = default_rule("Invite links");
    for guild in [0, 123, 456] {
        let rule = rule_req(&db, guild, "invite").await;
        assert_eq!(
            rule.description,
            if guild == 456 {
                "My custom invite guidance"
            } else {
                &shipped.description
            }
        );
        assert!(!rule.enabled);
        assert_eq!(
            rule.params,
            serde_json::json!({"allowlist_guilds": ["123"], "operator_key": true})
        );
        assert_eq!(to_json(&rule.actions), to_json(&shipped.actions));
    }
    let v1 = get_primary_versions(&db).await.unwrap();
    assert_eq!((v1.config, v1.slash), (v0.config + 1, v0.slash));

    // Post-upgrade custom description stays operator-owned across reopen.
    let mut custom = rule_req(&db, 0, "invite").await;
    custom.description = "My post-upgrade custom wording".into();
    upsert_rule(&db, 0, "invite", &custom).await.unwrap();
    let v_custom = get_config_version(&db).await.unwrap();
    db = reopen_db(db, &tmp);
    assert_eq!(
        rule_req(&db, 0, "invite").await.description,
        "My post-upgrade custom wording"
    );
    assert_eq!(get_config_version(&db).await.unwrap(), v_custom);

    // 2. With marker already set, old-writer OLD rows still repair across multiple rounds.
    let near_match = format!("{OLD} ");
    for round in 0..2 {
        assert_invite_marker(&db, true).await;
        let base = rule_req(&db, 0, "invite").await;
        let mut expected = Vec::new();
        for (guild, description) in [
            (0_i64, OLD),
            (123, OLD),
            (456, "Custom guidance"),
            (789, CURRENT),
            (999, near_match.as_str()),
        ] {
            let mut json = to_json(&base);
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
        let mut other = to_json(&base);
        other["description"] = serde_json::json!(OLD);
        old_writer_rule(&db, 123, "velocity", other.clone()).await;
        expected.push((123, "velocity", other));

        let before = get_primary_versions(&db).await.unwrap();
        db = reopen_db(db, &tmp);
        for (guild, id, json) in &expected {
            assert_eq!(
                stored_rule_json(&db, *guild, id).await,
                *json,
                "round {round}, {guild}/{id}"
            );
        }
        assert_config_only_bumped(&before, &get_primary_versions(&db).await.unwrap());

        let repaired = get_primary_versions(&db).await.unwrap();
        db = reopen_db(db, &tmp);
        for (guild, id, json) in &expected {
            assert_eq!(stored_rule_json(&db, *guild, id).await, *json);
        }
        assert_versions_unchanged(&repaired, &get_primary_versions(&db).await.unwrap());
    }
    drop(db);
    cleanup_db(&tmp);
}

#[tokio::test]
async fn invite_description_old_writer_reads_are_marker_gated_without_restart() {
    use crate::defaults::{INVITE_DESCRIPTION as CURRENT, OLD_INVITE_DESCRIPTION as OLD};
    let f = DbFixture::new("invite_old_writer_reads");
    let db = &f.db;
    let scope = f.scope(123).await;
    let base = rule_req(db, 0, "invite").await;
    let near_match = format!("{OLD} ");

    for marker in [false, true] {
        write_raw_rules(db, marker, vec![]).await;
        for _ in 0..2 {
            for description in [OLD, CURRENT, "Custom guidance", near_match.as_str()] {
                let mut rule = base.clone();
                rule.description = description.into();
                rule.enabled = false;
                rule.params = serde_json::json!({"allowlist_codes": ["keep-code"]});
                rule.actions[0].reason = "Preserved action".into();
                rule.whitelist_users = vec![12345];
                let stored = to_json(&rule);
                for guild in [0, 123] {
                    old_writer_rule(db, guild, "invite", stored.clone()).await;
                    old_writer_rule(db, guild, "velocity", stored.clone()).await;
                }
                let before = get_primary_versions(db).await.unwrap();
                if marker && description == OLD {
                    rule.description = CURRENT.into();
                }
                let expected = to_json(&rule);
                for guild in [0, 123] {
                    assert_eq!(rule_json(db, guild, "invite").await, expected);
                    let rows = list_rules(db, guild).await.unwrap();
                    let invite = rows.iter().find(|(id, _)| id == "invite").unwrap();
                    assert_eq!(to_json(&invite.1), expected);
                    assert_eq!(rule_json(db, guild, "velocity").await, stored);
                    assert_eq!(stored_rule_json(db, guild, "invite").await, stored);
                    assert_eq!(to_json(&parts(db, guild).await.rules["invite"]), expected);
                    let target = if guild == 0 {
                        ConfigurationScope::Global
                    } else {
                        scope.clone()
                    };
                    let layers = get_enrolled_rule(db, target.clone(), "invite")
                        .await
                        .unwrap();
                    assert_eq!(to_json(&layers.guild.unwrap()), expected);
                    assert_eq!(to_json(&layers.global.unwrap()), expected);
                    let snapshot = load_enrolled_web_config_snapshot(db, target).await.unwrap();
                    assert_eq!(to_json(&snapshot.guild_rules["invite"]), expected);
                    assert_eq!(to_json(&snapshot.global_rules["invite"]), expected);
                    assert_eq!(to_json(&snapshot.guild_rules["velocity"]), stored);
                }
                assert_versions_unchanged(&before, &get_primary_versions(db).await.unwrap());
            }
        }
    }
}

#[tokio::test]
async fn invite_description_save_guard_across_modes_and_edges() {
    use crate::defaults::{INVITE_DESCRIPTION as CURRENT, OLD_INVITE_DESCRIPTION as OLD};
    let template = MigratedTemplate::new("invite_save_guard_tpl");

    // 1. Across all 6 save modes: fresh install, stale save after upgrade, and post-upgrade custom.
    for mode in INVITE_SAVE_MODES {
        let target = if matches!(mode, "direct-global" | "enrolled-global" | "global-clear") {
            0
        } else {
            123
        };
        let (tmp, mut db) = template.open_copy("invite_stale_mode");
        enroll_guild(&db, 123, 100).await.unwrap().unwrap();

        let mut fresh = rule_req(&db, 0, "invite").await;
        let current = fresh.description.clone();
        assert_ne!(current, OLD);
        for description in [
            current.as_str(),
            "My custom invite guidance",
            current.as_str(),
        ] {
            fresh.description = description.into();
            save_rule_fixture(&db, mode, "invite", &fresh)
                .await
                .unwrap();
            assert_eq!(
                rule_req(&db, target, "invite").await.description,
                description,
                "{mode}"
            );
        }

        // Pre-upgrade state: editor loads OLD before bot bootstrap runs one-time upgrade.
        let mut old_row = default_rule("Invite links");
        old_row.description = OLD.into();
        let old_raw = serde_json::to_string(&old_row).unwrap();
        write_raw_rules(
            &db,
            false,
            vec![(0, "invite", old_raw.clone()), (123, "invite", old_raw)],
        )
        .await;
        let mut stale = rule_req(&db, 123, "invite").await;
        assert_eq!(stale.description, OLD);

        db = reopen_db(db, &tmp);
        assert_eq!(rule_req(&db, 0, "invite").await.description, current);
        stale.enabled = false;
        stale.params = serde_json::json!({"allowlist_codes": ["kept-code"]});
        stale.actions[0].reason = "Operator's changed action".into();
        if mode == "new-override" {
            delete_rule(&db, 123, "invite").await.unwrap();
        }
        save_rule_fixture(&db, mode, "invite", &stale)
            .await
            .unwrap();
        let mut expected = stale.clone();
        expected.description = current.clone();
        assert_eq!(
            rule_json(&db, target, "invite").await,
            to_json(&expected),
            "{mode}"
        );
        assert_invite_marker(&db, true).await;
        if mode == "global-clear" {
            assert!(get_rule(&db, 123, "invite").await.unwrap().is_none());
        }
        let version = get_config_version(&db).await.unwrap();
        db = reopen_db(db, &tmp);
        assert_eq!(
            rule_req(&db, target, "invite").await.description,
            current,
            "{mode}"
        );
        assert_eq!(get_config_version(&db).await.unwrap(), version);

        // Post-upgrade custom guidance is also retained against a subsequent stale save.
        let mut custom = stale.clone();
        custom.description = "Post-upgrade operator guidance".into();
        save_rule_fixture(&db, mode, "invite", &custom)
            .await
            .unwrap();
        stale.actions[0].reason = "Changed stale action".into();
        save_rule_fixture(&db, mode, "invite", &stale)
            .await
            .unwrap();
        let mut expected = stale;
        expected.description = custom.description;
        assert_eq!(
            rule_json(&db, target, "invite").await,
            to_json(&expected),
            "{mode}"
        );
        drop(db);
        cleanup_db(&tmp);
    }

    // 2. Exact guard edges without marker, near-match, and other rule IDs.
    let (tmp, db) = template.open_copy("invite_guard_edges");
    let mut rule = rule_req(&db, 0, "invite").await;
    write_raw_rules(&db, false, vec![]).await;
    rule.description = OLD.into();
    upsert_rule(&db, 0, "invite", &rule).await.unwrap();
    assert_eq!(rule_req(&db, 0, "invite").await.description, CURRENT);
    upsert_rule(&db, 123, "invite", &rule).await.unwrap();
    assert_eq!(rule_req(&db, 123, "invite").await.description, OLD);
    write_raw_rules(&db, true, vec![]).await;
    rule.description = format!("{OLD} ");
    upsert_rule(&db, 0, "invite", &rule).await.unwrap();
    assert_eq!(
        rule_req(&db, 0, "invite").await.description,
        rule.description
    );
    rule.description = OLD.into();
    upsert_rule(&db, 0, "velocity", &rule).await.unwrap();
    assert_eq!(rule_req(&db, 0, "velocity").await.description, OLD);
    drop(db);
    cleanup_db(&tmp);
}

#[tokio::test]
async fn invite_description_first_override_save_and_copy_inherit_global() {
    use crate::defaults::{INVITE_DESCRIPTION as CURRENT, OLD_INVITE_DESCRIPTION as OLD};
    let f = DbFixture::new("invite_first_override");
    let db = &f.db;
    let guild123 = f.scope(123).await;
    let src10 = f.scope(10).await;
    let dst20 = f.scope(20).await;
    let base_invite = rule_req(db, 0, "invite").await;

    // 1. First-override save matrix across direct, enrolled, and control writers.
    for mode in ["direct", "enrolled", "control"] {
        for (global, stored, incoming, target, expected) in [
            (Some("Global guidance"), None, OLD, 123, "Global guidance"),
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
            let mut rows = Vec::new();
            for (guild_id, desc) in [(0, global), (123, stored)] {
                if let Some(desc) = desc {
                    let mut r = base_invite.clone();
                    r.description = desc.into();
                    rows.push((guild_id, "invite", serde_json::to_string(&r).unwrap()));
                }
            }
            exec_sql(
                db,
                "DELETE FROM rules WHERE rule_id = 'invite' AND guild_id IN (0, 123)",
                (),
            )
            .await;
            write_raw_rules(db, true, rows).await;
            assert_eq!(
                get_rule(db, 123, "invite").await.unwrap().is_some(),
                stored.is_some()
            );

            let mut rule = base_invite.clone();
            rule.description = incoming.into();
            rule.enabled = false;
            rule.params = serde_json::json!({"allowlist_codes": ["kept-code"]});
            rule.actions[0].reason = "Stale editor action".into();
            rule.whitelist_users = vec![12345];
            let mut expected_rule = rule.clone();
            expected_rule.description = expected.into();
            let expected_json = to_json(&expected_rule);
            let target_scope = if target == 0 {
                ConfigurationScope::Global
            } else {
                guild123.clone()
            };
            let before = get_primary_versions(db).await.unwrap();
            match mode {
                "direct" => upsert_rule(db, target, "invite", &rule).await.unwrap(),
                "enrolled" => {
                    let saved = upsert_enrolled_rule(
                        db,
                        ConfigurationWriteScope::new(guild123.clone(), target_scope).unwrap(),
                        "invite",
                        &rule,
                    )
                    .await
                    .unwrap();
                    assert_eq!(to_json(&saved), expected_json);
                }
                "control" => match apply_control(
                    db,
                    None,
                    ControlOp::UpsertRule {
                        request: guild123.to_wire(),
                        target: target_scope.to_wire(),
                        id: "invite".into(),
                        rule,
                        clear_guild_override: false,
                        replace_velocity_limit: false,
                    },
                    None,
                )
                .await
                .unwrap()
                {
                    ControlReply::Saved { body } => assert_eq!(body, expected_json),
                    reply => panic!("unexpected save reply: {reply:?}"),
                },
                _ => unreachable!(),
            }
            assert_eq!(
                rule_json(db, target, "invite").await,
                expected_json,
                "{mode}, global={global:?}, stored={stored:?}, incoming={incoming}, target={target}"
            );
            assert_config_only_bumped(&before, &get_primary_versions(db).await.unwrap());
        }
    }

    // 2. First-override copy inherits global (including blank/whitespace global) identically to save.
    for mode in ["direct", "enrolled", "control"] {
        for global_description in ["Inherited global copy guidance", "", " \t "] {
            exec_sql(db, "DELETE FROM rules WHERE guild_id IN (10, 20, 30)", ()).await;
            let mut global = base_invite.clone();
            global.description = global_description.into();
            upsert_rule(db, 0, "invite", &global).await.unwrap();
            let mut stale = global.clone();
            stale.description = OLD.into();
            stale.enabled = false;
            stale.params = serde_json::json!({"allowlist_codes": ["source-code"]});
            stale.actions[0].reason = "Copied stale action".into();
            stale.whitelist_users = vec![12345];
            let source_json = to_json(&stale);
            write_raw_rules(
                db,
                true,
                vec![(10, "invite", serde_json::to_string(&stale).unwrap())],
            )
            .await;
            assert!(get_rule(db, 20, "invite").await.unwrap().is_none());

            let before = get_primary_versions(db).await.unwrap();
            assert_rules_copy_ack(
                copy_rules_fixture(db, mode, &src10, &dst20, vec!["rules".into()])
                    .await
                    .unwrap(),
            );
            let mut expected = source_json.clone();
            expected["description"] = serde_json::json!(global.description);
            assert_eq!(
                rule_json(db, 20, "invite").await,
                expected,
                "{mode}, global={global_description:?}"
            );
            assert_eq!(stored_rule_json(db, 10, "invite").await, source_json);

            let raw_stale: RuleDef = serde_json::from_value(source_json).unwrap();
            upsert_rule(db, 30, "invite", &raw_stale).await.unwrap();
            assert_eq!(rule_json(db, 30, "invite").await, expected);
            assert_eq!(rule_json(db, 0, "invite").await, to_json(&global));
            let after = get_primary_versions(db).await.unwrap();
            assert_eq!(after.config, before.config + 2);
            assert_eq!(
                (after.slash, after.slash_revision),
                (before.slash, before.slash_revision)
            );
        }
    }
}

#[tokio::test]
async fn invite_description_copy_matrix_matches_save_semantics() {
    use crate::defaults::{INVITE_DESCRIPTION as CURRENT, OLD_INVITE_DESCRIPTION as OLD};
    let f = DbFixture::new("invite_copy_matrix");
    let db = &f.db;
    let scope10 = f.scope(10).await;
    let scope20 = f.scope(20).await;
    let base_invite = rule_req(db, 0, "invite").await;
    let base_velocity = rule_req(db, 0, "velocity").await;
    let base_invite_raw = serde_json::to_string(&base_invite).unwrap();
    let near_match = format!("{OLD} ");
    let scope_for = |guild: i64| match guild {
        0 => ConfigurationScope::Global,
        10 => scope10.clone(),
        20 => scope20.clone(),
        _ => unreachable!(),
    };

    let cases: [(&str, Option<&str>, bool, &str); 13] = [
        (OLD, None, true, CURRENT),
        (OLD, Some(OLD), true, CURRENT),
        (OLD, Some(CURRENT), true, CURRENT),
        (
            OLD,
            Some("Target custom guidance"),
            true,
            "Target custom guidance",
        ),
        (
            "Source custom guidance",
            Some("Target custom guidance"),
            true,
            "Source custom guidance",
        ),
        (CURRENT, Some("Target custom guidance"), true, CURRENT),
        (
            near_match.as_str(),
            Some("Target custom guidance"),
            true,
            near_match.as_str(),
        ),
        (OLD, Some(CURRENT), false, CURRENT),
        (OLD, None, false, OLD),
        (OLD, Some(OLD), false, OLD),
        (OLD, Some("Pre-upgrade custom guidance"), false, OLD),
        (CURRENT, None, false, CURRENT),
        (
            "Source custom guidance",
            None,
            false,
            "Source custom guidance",
        ),
    ];

    for mode in ["direct", "enrolled", "control"] {
        for (src, dst) in [(10, 20), (0, 20), (10, 0)] {
            for (description, stored, marker, expected_description) in cases {
                let mut invite = base_invite.clone();
                invite.description = description.into();
                invite.enabled = false;
                invite.params = serde_json::json!({"allowlist_codes": ["source-code"]});
                invite.actions[0].reason = "Copied action reason".into();
                invite.whitelist_users = vec![12345];
                let mut other = base_velocity.clone();
                other.description = OLD.into();
                let mut rows = vec![("invite", invite.clone()), ("velocity", other)];
                if src != 0 && dst != 0 {
                    let mut custom = invite.clone();
                    custom.name = "Custom pattern".into();
                    custom.description = OLD.into();
                    custom.dry_run = true;
                    custom.actions.truncate(1);
                    custom.params = serde_json::json!({"kind": "pattern", "pattern": "scam"});
                    rows.push(("custom:0123456789abcdef", custom));
                }
                let mut raw_rows: Vec<(i64, &'static str, String)> = rows
                    .iter()
                    .map(|(id, r)| (src, *id, serde_json::to_string(r).unwrap()))
                    .collect();
                if src != 0 && dst != 0 {
                    raw_rows.push((0, "invite", base_invite_raw.clone()));
                }
                if let Some(desc) = stored {
                    let mut dst_rule = invite.clone();
                    dst_rule.description = desc.into();
                    raw_rows.push((dst, "invite", serde_json::to_string(&dst_rule).unwrap()));
                }
                exec_sql(db, "DELETE FROM rules WHERE guild_id IN (0, 10, 20)", ()).await;
                write_raw_rules(db, marker, raw_rows).await;

                let before = get_primary_versions(db).await.unwrap();
                assert_rules_copy_ack(
                    copy_rules_fixture(
                        db,
                        mode,
                        &scope_for(src),
                        &scope_for(dst),
                        vec!["rules".into()],
                    )
                    .await
                    .unwrap(),
                );
                assert_config_only_bumped(&before, &get_primary_versions(db).await.unwrap());
                assert_eq!(list_rules(db, dst).await.unwrap().len(), rows.len());
                for (id, source) in rows {
                    let mut expected = source.clone();
                    if id == "invite" {
                        expected.description = expected_description.into();
                    }
                    assert_eq!(
                        rule_json(db, dst, id).await,
                        to_json(&expected),
                        "{mode} {src}->{dst} {id}, marker={marker}, source={description}"
                    );
                    assert_eq!(stored_rule_json(db, src, id).await, to_json(&source));
                }
                assert_invite_marker(db, marker).await;
            }
        }
    }

    // Malformed destination row is replaced cleanly (CURRENT with marker, OLD without).
    let stale = stale_invite_rule(db).await;
    for mode in ["direct", "enrolled", "control"] {
        for src in [10, 0] {
            for (marker, expected) in [(true, CURRENT), (false, OLD)] {
                exec_sql(db, "DELETE FROM rules WHERE guild_id IN (0, 10, 20)", ()).await;
                let mut rows = vec![
                    (src, "invite", serde_json::to_string(&stale).unwrap()),
                    (20, "invite", "{not json".into()),
                ];
                if src != 0 {
                    rows.push((0, "invite", base_invite_raw.clone()));
                }
                write_raw_rules(db, marker, rows).await;
                assert_rules_copy_ack(
                    copy_rules_fixture(db, mode, &scope_for(src), &scope20, vec!["rules".into()])
                        .await
                        .unwrap(),
                );
                let mut want = to_json(&stale);
                want["description"] = serde_json::json!(expected);
                assert_eq!(
                    stored_rule_json(db, 20, "invite").await,
                    want,
                    "{mode} src={src} marker={marker}"
                );
                assert_eq!(stored_rule_json(db, src, "invite").await, to_json(&stale));
            }
        }
    }
}

#[tokio::test]
async fn invite_description_copy_rollback_and_reopen_persistence() {
    use crate::defaults::{INVITE_DESCRIPTION as CURRENT, OLD_INVITE_DESCRIPTION as OLD};
    let template = MigratedTemplate::new("invite_copy_rollback_reopen_tpl");

    // 1. Rollback after destination delete when badwords fail; subsequent valid copy commits.
    for mode in ["direct", "enrolled", "control"] {
        let (tmp, db) = template.open_copy("invite_copy_rollback");
        let source = ConfigurationScope::Guild(enroll_guild(&db, 10, 100).await.unwrap().unwrap());
        let destination =
            ConfigurationScope::Guild(enroll_guild(&db, 20, 100).await.unwrap().unwrap());
        let stale = stale_invite_rule(&db).await;
        let mut target = stale.clone();
        target.description = "Target custom guidance".into();
        target.enabled = true;
        let mut velocity = rule_req(&db, 0, "velocity").await;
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
        exec_sql(
            &db,
            "INSERT INTO badwords (guild_id, pattern, note) VALUES (10, ?1, NULL)",
            params![r"\w{100000}"],
        )
        .await;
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
            to_json(&target),
            "{mode}"
        );
        assert_eq!(
            stored_rule_json(&db, 20, "velocity").await,
            to_json(&velocity),
            "{mode}"
        );
        assert_eq!(stored_rule_json(&db, 10, "invite").await, to_json(&stale));
        assert_versions_unchanged(&before, &get_primary_versions(&db).await.unwrap());

        exec_sql(&db, "DELETE FROM badwords WHERE guild_id = 10", ()).await;
        add_badword(&db, 10, "scam", None).await.unwrap();
        let before = get_primary_versions(&db).await.unwrap();
        copy_rules_fixture(&db, mode, &source, &destination, sections())
            .await
            .unwrap();
        let mut expected = stale;
        expected.description = target.description;
        assert_eq!(list_rules(&db, 20).await.unwrap().len(), 1, "{mode}");
        assert_eq!(
            stored_rule_json(&db, 20, "invite").await,
            to_json(&expected),
            "{mode}"
        );
        assert_eq!(
            get_primary_versions(&db).await.unwrap().config,
            before.config + 1
        );
        drop(db);
        cleanup_db(&tmp);
    }

    // 2. Copied invite description persists across reopen (and marker-less OLD upgrades on reopen).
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
        let (tmp, mut db) = template.open_copy("invite_copy_reopen");
        let source = ConfigurationScope::Guild(enroll_guild(&db, 10, 100).await.unwrap().unwrap());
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
        let expected = |description: &str| {
            let mut rule = to_json(&stale);
            rule["description"] = serde_json::json!(description);
            rule
        };
        let case = format!("marker={marker}, stored={stored:?}");
        assert_eq!(
            stored_rule_json(&db, 20, "invite").await,
            expected(copied),
            "{case}"
        );
        db = reopen_db(db, &tmp);
        assert_eq!(
            stored_rule_json(&db, 20, "invite").await,
            expected(reopened),
            "{case}"
        );
        let snapshot = load_enrolled_web_config_snapshot(&db, destination)
            .await
            .unwrap();
        assert_eq!(
            to_json(&snapshot.guild_rules["invite"]),
            expected(reopened),
            "{case}"
        );
        assert_invite_marker(&db, true).await;
        drop(db);
        cleanup_db(&tmp);
    }
}

// =========================================================================
// Section 14: Guild Join Info, Directory, Backfill, Leave Actions & Access Marks
// =========================================================================

#[tokio::test]
async fn guild_join_info_directory_ordering_monotonicity_and_limits() {
    let f = DbFixture::new("guild_join_info_directory");
    let db = &f.db;

    // 1. Monotonic facts never touch the adder; wire fields stay decimal strings.
    enroll_guild(db, 50, 1_000).await.unwrap();
    record_guild_join_info(db, 50, "Alpha", Some("icon1"), Some(42), 5_000)
        .await
        .unwrap();
    record_guild_adder(db, 50, 1_000, "222", "Admin Ada")
        .await
        .unwrap();
    record_guild_join_info(db, 50, "Alpha Renamed", None, Some(50), 7_000)
        .await
        .unwrap();
    record_guild_join_info(db, 50, "Stale Name", Some("stale"), Some(1), 6_000)
        .await
        .unwrap();

    let rows = owner_guild_directory(db, 100).await.unwrap();
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(
        (
            row.guild_id,
            row.joined_at_ns,
            row.active,
            row.name.as_deref(),
            row.icon_hash.as_deref(),
            row.member_count,
            row.added_by.as_deref(),
            row.added_by_name.as_deref(),
        ),
        (
            50,
            1_000,
            true,
            Some("Alpha Renamed"),
            None,
            Some(50),
            Some("222"),
            Some("Admin Ada"),
        )
    );
    let wire = serde_json::to_value(row).unwrap();
    assert_eq!(wire["guild_id"], "50");
    assert_eq!(wire["joined_at_ns"], "1000");

    // 2. Active-first ordering, departed without facts listed, and broken facts rejected.
    enroll_guild(db, 51, 1_000).await.unwrap();
    retire_guild_enrollment(db, 51, 1_000).await.unwrap();
    enroll_guild(db, 52, 2_000).await.unwrap();
    enroll_guild(db, 53, 3_000).await.unwrap();
    record_guild_join_info(db, 53, "Older active", None, None, 5_000)
        .await
        .unwrap();
    let rows = owner_guild_directory(db, 100).await.unwrap();
    let order: Vec<(i64, bool)> = rows.iter().map(|r| (r.guild_id, r.active)).collect();
    assert_eq!(order, vec![(53, true), (52, true), (50, true), (51, false)]);
    assert_eq!(rows[3].name, None);

    assert!(
        record_guild_join_info(db, 54, "", None, None, 5_000)
            .await
            .is_err()
    );
    assert!(
        record_guild_join_info(db, 0, "no guild", None, None, 5_000)
            .await
            .is_err()
    );
    assert!(
        record_guild_adder(db, 53, 3_000, "not-digits", "Name")
            .await
            .is_err()
    );
    assert!(owner_guild_directory(db, 0).await.is_err());

    // 3. Limit bounds departed history only, never active servers.
    for guild in 80..85 {
        enroll_guild(db, guild, 4_000 + guild).await.unwrap();
    }
    for guild in 90..94 {
        enroll_guild(db, guild, 4_000 + guild).await.unwrap();
        retire_guild_enrollment(db, guild, 4_000 + guild)
            .await
            .unwrap();
    }
    let limited = owner_guild_directory(db, 3).await.unwrap();
    let active: Vec<i64> = limited
        .iter()
        .filter(|r| r.active)
        .map(|r| r.guild_id)
        .collect();
    let departed: Vec<i64> = limited
        .iter()
        .filter(|r| !r.active)
        .map(|r| r.guild_id)
        .collect();
    assert_eq!(active, vec![84, 83, 82, 81, 80, 53, 52, 50]);
    assert_eq!(departed, vec![93, 92, 91]);
}

#[tokio::test]
async fn guild_join_info_adder_rejoin_and_backfill_paging() {
    let f = DbFixture::new("guild_join_info_backfill");
    let db = &f.db;

    // 1. Adder belongs to one membership across rejoin; late lookup for prior membership loses.
    enroll_guild(db, 70, 1_000).await.unwrap();
    record_guild_join_info(db, 70, "Rejoiner", None, Some(5), 2_000)
        .await
        .unwrap();
    record_guild_adder(db, 70, 1_000, "111", "First Admin")
        .await
        .unwrap();
    assert!(
        guild_join_info_backfill_candidates(db, 0, 100)
            .await
            .unwrap()
            .is_empty()
    );

    retire_guild_enrollment(db, 70, 1_000).await.unwrap();
    enroll_guild(db, 70, 5_000).await.unwrap();
    record_guild_join_info(db, 70, "Rejoiner", None, Some(6), 6_000)
        .await
        .unwrap();
    let row = owner_guild_directory(db, 10).await.unwrap().remove(0);
    assert_eq!(
        (row.joined_at_ns, row.added_by, row.added_by_name),
        (5_000, None, None)
    );
    assert_eq!(
        guild_join_info_backfill_candidates(db, 0, 100)
            .await
            .unwrap(),
        vec![GuildJoinInfoBackfillCandidate {
            guild_id: 70,
            joined_at_ns: 5_000,
            refresh_facts: false,
        }]
    );
    record_guild_adder(db, 70, 1_000, "111", "First Admin")
        .await
        .unwrap();
    assert!(
        owner_guild_directory(db, 10).await.unwrap()[0]
            .added_by
            .is_none()
    );
    record_guild_adder(db, 70, 5_000, "222", "Second Admin")
        .await
        .unwrap();
    let row = owner_guild_directory(db, 10).await.unwrap().remove(0);
    assert_eq!(
        (row.added_by.as_deref(), row.added_by_name.as_deref()),
        (Some("222"), Some("Second Admin"))
    );
    assert!(
        guild_join_info_backfill_candidates(db, 0, 100)
            .await
            .unwrap()
            .is_empty()
    );

    // 2. Backfill targets only unresolved active servers (never departed or resolved).
    enroll_guild(db, 60, 1_000).await.unwrap();
    record_guild_join_info(db, 60, "Resolved", None, None, 2_000)
        .await
        .unwrap();
    record_guild_adder(db, 60, 1_000, "111", "Admin")
        .await
        .unwrap();
    enroll_guild(db, 61, 1_000).await.unwrap();
    enroll_guild(db, 62, 1_000).await.unwrap();
    record_guild_join_info(db, 62, "No adder", None, None, 2_000)
        .await
        .unwrap();
    enroll_guild(db, 63, 1_000).await.unwrap();
    retire_guild_enrollment(db, 63, 1_000).await.unwrap();

    assert_eq!(
        guild_join_info_backfill_candidates(db, 0, 100)
            .await
            .unwrap(),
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
        ]
    );
    record_guild_adder(db, 62, 1_000, "999", "Backfill Admin")
        .await
        .unwrap();
    let rows = owner_guild_directory(db, 100).await.unwrap();
    let resolved = rows.iter().find(|r| r.guild_id == 62).unwrap();
    assert_eq!(
        (
            resolved.name.as_deref(),
            resolved.added_by.as_deref(),
            resolved.added_by_name.as_deref(),
        ),
        (Some("No adder"), Some("999"), Some("Backfill Admin"))
    );
    assert!(
        guild_join_info_backfill_candidates(db, 0, 100)
            .await
            .unwrap()
            .iter()
            .all(|c| c.guild_id == 61)
    );
    // Missing facts row cannot take an adder yet.
    record_guild_adder(db, 61, 1_000, "123", "Nobody")
        .await
        .unwrap();
    assert!(
        owner_guild_directory(db, 100)
            .await
            .unwrap()
            .iter()
            .find(|r| r.guild_id == 61)
            .unwrap()
            .added_by
            .is_none()
    );

    // 3. Paging advances past unresolved servers.
    for guild in 100..105 {
        enroll_guild(db, guild, 1_000).await.unwrap();
    }
    let cand = |guild_id| GuildJoinInfoBackfillCandidate {
        guild_id,
        joined_at_ns: 1_000,
        refresh_facts: true,
    };
    assert_eq!(
        guild_join_info_backfill_candidates(db, 99, 2)
            .await
            .unwrap(),
        vec![cand(100), cand(101)]
    );
    assert_eq!(
        guild_join_info_backfill_candidates(db, 101, 2)
            .await
            .unwrap(),
        vec![cand(102), cand(103)]
    );
    assert_eq!(
        guild_join_info_backfill_candidates(db, 103, 2)
            .await
            .unwrap(),
        vec![cand(104)]
    );
    assert!(
        guild_join_info_backfill_candidates(db, 104, 2)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        guild_join_info_backfill_candidates(db, -1, 2)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn retire_guild_enrollment_invalidates_running_and_pending_leaves() {
    let f = DbFixture::new("leave_action_retirement");
    let db = &f.db;
    let now = 1_700_000_000;

    // 1. Running leave becomes uncertain on retirement and rejects late completion.
    enroll_guild(db, 70, 1_000).await.unwrap();
    placed_before_erasure(db, 70).await;
    let running = enqueue_leave(db, 70, "1700000000_leave-one", now).await;
    assert_eq!(running.action, crate::bot_actions::Action::LeaveGuild {});
    assert_eq!(running.action.resource(), "leave");
    let claimed = claim_bot_action(db, now + 10).await.unwrap().unwrap();
    assert_eq!(claimed.id, running.id);
    assert!(begin_bot_action(db, &claimed, now + 11).await.unwrap());
    assert!(matches!(
        bot_action_dispatch(db, &claimed).await.unwrap(),
        crate::db::BotActionDispatch::Ready
    ));
    retire_guild_enrollment(db, 70, 1_000).await.unwrap();
    assert!(bot_action(db, 70, &running.id).await.unwrap().is_none());
    assert_eq!(
        bot_action_state(db, &running.id).await,
        ("uncertain".into(), Some("enrollment_ended".into()))
    );
    assert!(
        !finish_dispatched_bot_action(db, &claimed, "succeeded", "left_guild", None)
            .await
            .unwrap()
    );

    // 2. Pending leave is cancelled when the bot is removed before claim.
    enroll_guild(db, 71, 1_000).await.unwrap();
    placed_before_erasure(db, 71).await;
    let pending = enqueue_leave(db, 71, "1700000000_leave-pending", now).await;
    retire_guild_enrollment(db, 71, 1_000).await.unwrap();
    assert_eq!(
        bot_action_state(db, &pending.id).await,
        ("cancelled".into(), Some("enrollment_ended".into()))
    );
}

#[tokio::test]
async fn a_newer_leave_supersedes_a_blocked_older_one_because_redeparture_is_idempotent() {
    let f = DbFixture::new("leave_action_supersede");
    let db = &f.db;
    let now = 1_700_000_000;

    enroll_guild(db, 72, 1_000).await.unwrap();
    placed_before_erasure(db, 72).await;
    let lost = enqueue_leave(db, 72, "1700000000_leave-lost", now).await;
    let claimed = claim_bot_action(db, now + 10).await.unwrap().unwrap();
    assert!(begin_bot_action(db, &claimed, now + 11).await.unwrap());
    let lost_id = lost.id.clone();
    db.with_conn(move |conn| {
        let tx = conn.transaction_immediate()?;
        tx.execute_matching(
            "UPDATE bot_actions SET state='uncertain',outcome='worker_outcome_unknown' WHERE id=?1",
            params![lost_id.as_str()],
        )?;
        tx.commit()?;
        Ok(())
    })
    .await
    .unwrap();

    // Same request id stays idempotent without superseding.
    let same = enqueue_leave(db, 72, "1700000000_leave-lost", now + 20).await;
    assert_eq!((same.id, same.state), (lost.id.clone(), "uncertain".into()));

    // Newer request supersedes the blocked uncertain row.
    let fresh = enqueue_leave(db, 72, "1700000000_leave-fresh", now + 30).await;
    assert_ne!(fresh.id, lost.id);
    assert_eq!(
        bot_action_state(db, &lost.id).await,
        (
            "cancelled".into(),
            Some("superseded_by_newer_request".into())
        )
    );
    assert_eq!(
        bot_action(db, 72, &fresh.id).await.unwrap().unwrap().state,
        "pending"
    );
}

#[tokio::test]
async fn access_marks_advance_one_epoch_per_batch() {
    let f = DbFixture::new("access_marks");
    let db = &f.db;
    assert_eq!(access_epoch(db).await.unwrap(), 0);
    assert_eq!(access_mark(db, 10, 42).await.unwrap(), 0);

    assert_eq!(
        record_access_marks(db, vec![], vec![(10, 42)])
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        record_access_marks(db, vec![20], vec![(10, 7)])
            .await
            .unwrap(),
        2
    );
    assert_eq!(access_epoch(db).await.unwrap(), 2);
    assert_eq!(access_mark(db, 10, 42).await.unwrap(), 1);
    assert_eq!(access_mark(db, 10, 7).await.unwrap(), 2);
    assert_eq!(access_mark(db, 20, 42).await.unwrap(), 2);
    assert_eq!(access_mark(db, 30, 42).await.unwrap(), 0);

    assert!(record_access_marks(db, vec![0], vec![]).await.is_err());
    let too_many = (1..=ACCESS_MARK_BATCH_MEMBERS as i64 + 1)
        .map(|user| (10, user))
        .collect();
    assert!(record_access_marks(db, vec![], too_many).await.is_err());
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
            SQL_CAP,
        )
    })
    .await
    .unwrap();
    maintain_access_marks(&db).await.unwrap();
    assert_eq!(access_mark(&db, 10, 42).await.unwrap(), first);
    assert_eq!(access_mark(&db, 20, 42).await.unwrap(), 0);

    let second = record_access_marks(&db, vec![], vec![(20, 42)])
        .await
        .unwrap();
    let dated = query_string(&db, "SELECT value FROM meta WHERE key='access_mark:10'", ()).await;
    let (epoch, expiry) = dated
        .split_once(':')
        .expect("legacy mark must get an expiry");
    assert_eq!(epoch, "1");
    assert!(expiry.parse::<i64>().unwrap() > 1);
    exec_sql(
        &db,
        "UPDATE meta SET value='1:1' WHERE key='access_mark:10'",
        (),
    )
    .await;
    maintain_access_marks(&db).await.unwrap();
    assert_eq!(access_mark(&db, 10, 42).await.unwrap(), 0);
    assert_eq!(access_mark(&db, 20, 42).await.unwrap(), second);
    assert_eq!(access_epoch(&db).await.unwrap(), second);
    drop(db);
    cleanup_db(&tmp);
}
