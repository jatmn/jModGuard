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
        (false, Some(CURRENT), CURRENT, CURRENT),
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
