use super::migration_fixtures::{CoreMigrationFile, schema_dump, user_version};
use super::*;

#[test]
fn fresh_schema_has_no_retired_history_and_preserves_retained_records_on_reopen() {
    let (path, db) = open_tmp_db("fresh_schema");
    db.with_conn_sync(|conn| {
        let retired: i64 = conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name IN ('messages','members','users','mutes')",
            (), |r| Ok(r.get(0)?),
        )?;
        assert_eq!(retired, 0);
        assert_eq!(meta_string_conn(conn, "schema_family")?.as_deref(), Some(SCHEMA_FAMILY));
        Ok(())
    }).unwrap();
    let warn = tokio_test_block_on(add_warn(&db, 42, 100, 200, "retained audit")).unwrap();
    tokio_test_block_on(record_ban(&db, 42, 100, Some(200), "retained audit")).unwrap();
    drop(db);
    let api = Db::open_with(db_options(&path, false)).unwrap();
    assert_eq!(
        tokio_test_block_on(list_warns(&api, 42, 100)).unwrap()[0].id,
        warn
    );
    assert_eq!(
        tokio_test_block_on(list_bans(&api, 42, 10)).unwrap().len(),
        1
    );
    assert!(
        tokio_test_block_on(list_bans(&api, 43, 10))
            .unwrap()
            .is_empty()
    );
    drop(api);
    cleanup_db(&path);
}

#[test]
fn old_or_foreign_databases_are_rejected_without_changing_their_rows() {
    for (label, sql) in [
        (
            "old",
            "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT); INSERT INTO meta VALUES ('bootstrap_complete','5'); PRAGMA user_version=5;",
        ),
        // Underscore must be literal when ignoring SQLite-owned objects.
        (
            "foreign",
            "CREATE TABLE sqliteXforeign (value TEXT); INSERT INTO sqliteXforeign VALUES ('keep');",
        ),
        (
            "wrong_family",
            "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT); INSERT INTO meta VALUES ('schema_family','another-app'); PRAGMA user_version=1;",
        ),
    ] {
        let path = tmp_db_path(label);
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch_bounded(sql, 64 * 1024 * 1024).unwrap();
        let before: String = conn
            .query_row(
                "SELECT group_concat(sql, ';') FROM sqlite_master",
                (),
                |r| Ok(r.get(0)?),
            )
            .unwrap();
        for migrate in [true, false] {
            let error = Db::open_with(db_options(&path, migrate))
                .err()
                .expect("must refuse adoption");
            assert!(
                error.downcast_ref::<UnsupportedSchema>().is_some(),
                "{error:#}"
            );
            assert!(!is_startup_retryable(&error, true));
            assert!(!is_startup_retryable(&error, false));
        }
        let after: String = conn
            .query_row(
                "SELECT group_concat(sql, ';') FROM sqlite_master",
                (),
                |r| Ok(r.get(0)?),
            )
            .unwrap();
        assert_eq!(before, after);
        let value: String = if label == "foreign" {
            conn.query_row("SELECT value FROM sqliteXforeign", (), |r| Ok(r.get(0)?))
                .unwrap()
        } else {
            conn.query_row("SELECT value FROM meta", (), |r| Ok(r.get(0)?))
                .unwrap()
        };
        assert_eq!(
            value,
            match label {
                "old" => "5",
                "foreign" => "keep",
                _ => "another-app",
            }
        );
        drop(conn);
        cleanup_db(&path);
    }
}

#[test]
fn supported_versions_require_the_core_family_before_bootstrap_writes() {
    for (version, family) in [
        (CORE_SCHEMA_VERSION, None),
        (CORE_BASELINE_VERSION, Some("another-app")),
    ] {
        let path = tmp_db_path("schema_family_refusal");
        if version == CORE_SCHEMA_VERSION {
            drop(Db::open_with(db_options(&path, true)).unwrap());
        }
        let conn = Connection::open(&path).unwrap();
        let ready = version.to_string();
        if version == CORE_BASELINE_VERSION {
            apply_core_steps(&conn, &MIGRATIONS[..1]);
            write_meta_string_conn(&conn, META_BOOTSTRAP_COMPLETE, &ready).unwrap();
        }
        conn.execute_rows(
            "INSERT INTO guild_settings (guild_id, settings) VALUES (42, ?1)",
            params![r#"{"prefix":"?"}"#],
            1,
        )
        .unwrap();
        if let Some(family) = family {
            write_meta_string_conn(&conn, "schema_family", family).unwrap();
        } else {
            conn.execute_rows("DELETE FROM meta WHERE key='schema_family'", (), 1)
                .unwrap();
        }
        let schema = schema_dump(&conn);

        for migrate in [true, false] {
            let error = Db::open_with(DbOpenOptions {
                read_only: !migrate,
                ..db_options(&path, migrate)
            })
            .err()
            .expect("supported version must not bypass the schema family check");
            assert!(error.is::<UnsupportedSchema>(), "{error:#}");
            assert!(format!("{error:#}").contains("schema family"), "{error:#}");
            assert_eq!(user_version(&conn), version);
            assert_eq!(schema_dump(&conn), schema);
            assert_eq!(
                meta_string_conn(&conn, "schema_family").unwrap().as_deref(),
                family
            );
            assert_eq!(
                meta_string_conn(&conn, META_BOOTSTRAP_COMPLETE)
                    .unwrap()
                    .as_deref(),
                Some(ready.as_str())
            );
            let settings: String = conn
                .query_row(
                    "SELECT settings FROM guild_settings WHERE guild_id=42",
                    (),
                    |row| Ok(row.get(0)?),
                )
                .unwrap();
            assert_eq!(settings, r#"{"prefix":"?"}"#);
        }
        drop(conn);
        cleanup_db(&path);
    }
}

#[test]
fn newer_or_invalid_versions_refuse_before_bootstrap_changes() {
    for version in [0, -1, CORE_SCHEMA_VERSION + 1] {
        let (path, db) = open_tmp_db("schema_version_refusal");
        db.with_conn_sync(move |conn| conn.pragma_update(None, "user_version", version))
            .unwrap();
        for migrate in [true, false] {
            let error = Db::open_with(db_options(&path, migrate))
                .err()
                .expect("must refuse version");
            assert!(
                error.downcast_ref::<UnsupportedSchema>().is_some(),
                "{error:#}"
            );
        }
        db.with_conn_sync(move |conn| {
            let actual: i64 = conn.query_row("PRAGMA user_version", (), |r| Ok(r.get(0)?))?;
            assert_eq!(actual, version);
            assert_eq!(
                meta_string_conn(conn, META_BOOTSTRAP_COMPLETE)?.as_deref(),
                Some(CORE_SCHEMA_VERSION.to_string().as_str())
            );
            Ok(())
        })
        .unwrap();
        drop(db);
        cleanup_db(&path);
    }
}

#[test]
fn first_schema_and_family_marker_rollback_together() {
    let path = tmp_db_path("schema_atomic");
    let conn = Connection::open(&path).unwrap();
    {
        let tx = conn.transaction_primary_write().unwrap();
        tx.execute_batch_bounded(MIGRATIONS[0].1, 64 * 1024 * 1024)
            .unwrap();
        tx.pragma_update(None, "user_version", CORE_BASELINE_VERSION)
            .unwrap();
        // Interrupted initializer before commit: dropping rolls back both.
    }
    assert_eq!(
        conn.query_row("PRAGMA user_version", (), |r| Ok(r.get::<i64>(0)?))
            .unwrap(),
        0
    );
    assert_eq!(
        conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE name NOT GLOB 'sqlite_*'",
            (),
            |r| Ok(r.get::<i64>(0)?)
        )
        .unwrap(),
        0
    );
    drop(conn);
    let db = Db::open(&path, 2).unwrap();
    drop(db);
    cleanup_db(&path);
}

#[test]
fn bot_resumes_each_committed_schema_step_before_api_opens() {
    let prefix = CoreMigrationFile::new("schema_bootstrap_prefix");
    for step in MIGRATIONS {
        let conn = Connection::open(prefix.path()).unwrap();
        apply_core_steps(&conn, std::slice::from_ref(step));
        drop(conn);
        let case = prefix.copy_closed("partial_schema_bootstrap");
        let path = case.path();
        let error = Db::open_with(db_options(path, false))
            .err()
            .expect("API must wait for completed bot bootstrap");
        assert!(is_schema_not_ready(&error), "{error:#}");
        drop(Db::open_with(db_options(path, true)).unwrap());
        let api = Db::open_with(db_options(path, false)).unwrap();
        let parts = tokio_test_block_on(load_config_parts(&api, 42)).unwrap();
        assert_eq!(parts.rules.len(), crate::types::RULE_IDS.len());
        assert_eq!(parts.templates.len(), crate::types::EVENT_TYPES.len());
        drop(api);
    }
}

const V0_2_1_CORE_VERSION: i64 = 26;
const V0_2_3_CORE_VERSION: i64 = 33;

fn replay_released_core(conn: &Connection, version: i64) {
    apply_historical_core(conn, 0, CORE_BASELINE_VERSION);
    let end = MIGRATIONS.partition_point(|&(at, _)| at <= version);
    // Versions 24–26 still use the original v0.2.1 SQL, verified against the tag.
    apply_core_steps(conn, &MIGRATIONS[1..end]);
}

fn frozen_settings_fixture(label: &str, setup: &str) -> (CoreMigrationFile, Connection) {
    let file = CoreMigrationFile::new(label);
    drop(Db::open(file.path(), 2).unwrap());
    let conn = Connection::open(file.path()).unwrap();
    conn.execute_batch_bounded(
        &format!(
            "INSERT INTO guild_store_catalog(store_id) VALUES(lower(hex(randomblob(16))));
             {setup}
             INSERT INTO guild_write_fences
               SELECT 10,lower(hex(randomblob(16))),'freeze',store_id,lower(hex(randomblob(16))),1
               FROM guild_store_catalog;"
        ),
        1024 * 1024,
    )
    .unwrap();
    (file, conn)
}

#[test]
fn frozen_settings_missing_global_row_seeds_only_inheritance() {
    let (file, conn) = frozen_settings_fixture(
        "frozen_missing_global",
        "DELETE FROM guild_settings WHERE guild_id=0;",
    );
    let mut opts = db_options(file.path(), true);
    opts.default_prefix = "changed".into();
    opts.retention_days = 21;
    let db = Db::open_with(opts).unwrap();
    assert_eq!(
        tokio_test_block_on(get_settings(&db, 10)).unwrap(),
        GuildSettings::default()
    );
    assert_eq!(
        read_settings_override_conn(&conn, GLOBAL_SCOPE).unwrap(),
        Some(GuildSettingsOverride::default())
    );
    assert_eq!(
        meta_string_conn(&conn, META_BOOTSTRAP_COMPLETE).unwrap(),
        Some(CORE_SCHEMA_VERSION.to_string())
    );
}

#[test]
fn frozen_settings_reject_whole_invalid_overrides_before_changing_defaults() {
    for bad in [
        r#"{"prefix":"ignored","retention_days":"14"}"#,
        r#"{"prefix":"ignored","retention_days":4294967296}"#,
        r#"{"prefix":42,"retention_days":21}"#,
        r#"{"prefix":"ignored","bot_name":false,"retention_days":21}"#,
        r#"{"prefix":"first","prefix":"second","retention_days":21}"#,
    ] {
        let (file, conn) = frozen_settings_fixture(
            "frozen_invalid_global",
            &format!("UPDATE guild_settings SET settings='{bad}' WHERE guild_id=0;"),
        );
        let mut opts = db_options(file.path(), true);
        opts.default_prefix = "changed".into();
        opts.retention_days = 30;
        let db = Db::open_with(opts).unwrap();
        assert_eq!(
            tokio_test_block_on(get_settings(&db, 10)).unwrap(),
            GuildSettings::default(),
            "{bad}"
        );
        assert_eq!(
            read_settings_override_conn(&conn, GLOBAL_SCOPE).unwrap(),
            Some(GuildSettingsOverride::default()),
            "{bad}"
        );
    }
}

#[test]
fn frozen_settings_allow_repair_when_the_guild_overrides_the_changed_field() {
    let (file, conn) = frozen_settings_fixture(
        "frozen_overridden_nickname",
        r#"UPDATE guild_settings SET settings='{"prefix":"!","bot_name":"legacy"}' WHERE guild_id=0;
           INSERT INTO guild_settings VALUES(10,'{"bot_name":"local"}');"#,
    );
    let db = Db::open(file.path(), 2).unwrap();
    assert_eq!(
        tokio_test_block_on(get_settings(&db, 10)).unwrap().bot_name,
        "local"
    );
    assert_eq!(
        tokio_test_block_on(get_settings(&db, 20)).unwrap(),
        GuildSettings::default()
    );
    assert_eq!(
        read_settings_override_conn(&conn, GLOBAL_SCOPE).unwrap(),
        Some(GuildSettingsOverride::default())
    );
}

#[test]
fn frozen_settings_do_not_pin_ordinary_materialized_nicknames() {
    let (file, conn) = frozen_settings_fixture(
        "frozen_unrelated_nickname",
        r#"INSERT INTO guild_settings VALUES(10,'{"bot_name":"local"}');"#,
    );
    let db = Db::open(file.path(), 2).unwrap();
    // Simulate an old writer materializing the effective settings. Guild 10
    // overrides the nickname, so the move does not defer nickname repair.
    conn.execute_batch_bounded(
        r#"UPDATE guild_settings SET settings='{"bot_name":"old"}' WHERE guild_id=0;
           INSERT INTO guild_settings VALUES(20,'{"prefix":"!","bot_name":"old","retention_days":7}');"#,
        65_536,
    ).unwrap();
    tokio_test_block_on(patch_settings(
        &db,
        20,
        Some(Some("local".into())),
        None,
        None,
    ))
    .unwrap();
    assert_eq!(
        read_settings_override_conn(&conn, 20)
            .unwrap()
            .unwrap()
            .bot_name,
        None
    );
    drop(db);
    let db = Db::open(file.path(), 2).unwrap();
    let effective = tokio_test_block_on(get_settings(&db, 20)).unwrap();
    assert_eq!(effective.bot_name, "");
    assert_eq!(effective.prefix, "local");
}

#[test]
fn global_writes_respect_inherited_fields_of_every_fenced_guild() {
    let file = CoreMigrationFile::new("global_write_fence");
    let db = Db::open(file.path(), 2).unwrap();
    let conn = Connection::open(file.path()).unwrap();
    conn.execute_batch_bounded(
        r#"INSERT INTO guild_store_catalog(store_id) VALUES(lower(hex(randomblob(16))));
           UPDATE guild_settings SET settings='{"prefix":"global","retention_days":14}' WHERE guild_id=0;
           INSERT INTO guild_settings VALUES(10,'{"prefix":"local"}');
           INSERT INTO guild_write_fences
             SELECT 10,lower(hex(randomblob(16))),'freeze',store_id,lower(hex(randomblob(16))),1
             FROM guild_store_catalog;"#,
        1024 * 1024,
    ).unwrap();
    let before = tokio_test_block_on(get_settings(&db, 10)).unwrap();
    let patch = |value: &str| {
        tokio_test_block_on(patch_enrolled_settings(
            &db,
            ConfigurationScope::Global,
            Some(Some(value.to_owned())),
            None,
            false,
        ))
    };
    // The sole frozen guild overrides prefix, but still inherits retention.
    assert_eq!(patch("allowed").unwrap().prefix, "allowed");
    assert_eq!(tokio_test_block_on(get_settings(&db, 10)).unwrap(), before);
    for sql in [
        r#"UPDATE guild_settings SET settings='{"prefix":"allowed","retention_days":8}' WHERE guild_id=0"#,
        // A malformed masked field would also discard the inherited retention.
        r#"UPDATE guild_settings SET settings='{"prefix":false,"retention_days":14}' WHERE guild_id=0"#,
        r#"INSERT OR REPLACE INTO guild_settings VALUES(0,'{"prefix":false,"retention_days":14}')"#,
        r#"INSERT OR REPLACE INTO guild_settings VALUES(0,'{}')"#,
        "DELETE FROM guild_settings WHERE guild_id=0",
        "UPDATE guild_settings SET guild_id=30 WHERE guild_id=0",
    ] {
        let err = conn.execute_bounded(sql, (), 65_536).unwrap_err();
        assert!(
            format!("{err:#}").contains("guild settings write fenced"),
            "{sql}: {err:#}"
        );
    }
    // Guild 20 has no override at all. Its fence also protects the prefix.
    conn.execute_bounded(
        "INSERT INTO guild_write_fences SELECT 20,lower(hex(randomblob(16))),'copy',store_id,lower(hex(randomblob(16))),1 FROM guild_store_catalog",
        (), 65_536
    ).unwrap();
    let version = tokio_test_block_on(get_config_version(&db)).unwrap();
    assert!(
        patch("blocked")
            .unwrap_err()
            .is::<crate::db::guild_stores::GuildWriteFenced>()
    );
    assert_eq!(
        tokio_test_block_on(get_config_version(&db)).unwrap(),
        version
    );
    assert_eq!(
        tokio_test_block_on(get_settings(&db, 20)).unwrap().prefix,
        "allowed"
    );
    drop(db);
    // Force a full seed pass, which must leave the customized global row alone.
    conn.execute_bounded("DELETE FROM templates WHERE guild_id=0", (), 65_536)
        .unwrap();
    let db = Db::open(file.path(), 2).unwrap();
    assert_eq!(
        tokio_test_block_on(get_settings(&db, 20)).unwrap().prefix,
        "allowed"
    );
    conn.execute_bounded("DELETE FROM guild_write_fences", (), 65_536)
        .unwrap();
    assert_eq!(
        tokio_test_block_on(patch_settings(
            &db,
            GLOBAL_SCOPE,
            Some(Some("after".into())),
            None,
            Some(Some(8))
        ))
        .unwrap()
        .prefix,
        "after"
    );
    assert_eq!(
        tokio_test_block_on(get_settings(&db, 10))
            .unwrap()
            .retention_days,
        8
    );
}

#[test]
fn startup_defers_global_repair_for_a_fenced_guild_without_an_override() {
    let file = CoreMigrationFile::new("fenced_global_repair");
    drop(Db::open(file.path(), 2).unwrap());
    let conn = Connection::open(file.path()).unwrap();
    // Guild 10 inherits the legacy global nickname. Guild 20 explicitly
    // chose the same name and must keep it after the global repair.
    conn.execute_batch_bounded(
        r#"INSERT INTO guild_store_catalog(store_id) VALUES(lower(hex(randomblob(16))));
           UPDATE guild_settings SET settings='{"bot_name":"legacy"}' WHERE guild_id=0;
           INSERT INTO guild_settings VALUES(20,'{"bot_name":"legacy"}');
           INSERT INTO guild_write_fences
             SELECT 10,lower(hex(randomblob(16))),'freeze',store_id,lower(hex(randomblob(16))),1
             FROM guild_store_catalog;"#,
        1024 * 1024,
    )
    .unwrap();
    let inherited = effective_settings_conn(&conn, 10, &GuildSettings::default()).unwrap();
    assert_eq!(inherited.bot_name, "legacy");
    let mut changed_defaults = db_options(file.path(), true);
    changed_defaults.default_prefix = "?".into();
    changed_defaults.retention_days = 21;
    let db = Db::open_with(changed_defaults.clone()).unwrap();
    assert_eq!(
        tokio_test_block_on(get_settings(&db, 10)).unwrap(),
        inherited
    );
    assert!(read_settings_override_conn(&conn, 10).unwrap().is_none());
    assert_eq!(
        read_settings_override_conn(&conn, GLOBAL_SCOPE)
            .unwrap()
            .unwrap()
            .bot_name
            .as_deref(),
        Some("legacy")
    );
    assert!(
        meta_string_conn(&conn, META_SETTINGS_HEAL_CHECKSUM)
            .unwrap()
            .is_none()
    );
    let patched = tokio_test_block_on(patch_settings(
        &db,
        20,
        Some(Some("changed".into())),
        None,
        None,
    ))
    .unwrap();
    assert_eq!(patched.prefix, "changed");
    assert_eq!(
        read_settings_override_conn(&conn, 20)
            .unwrap()
            .unwrap()
            .bot_name
            .as_deref(),
        Some("legacy")
    );
    tokio_test_block_on(copy_guild_config(&db, 20, 30, vec!["settings".into()])).unwrap();
    drop(db);

    conn.execute_bounded(
        "DELETE FROM guild_write_fences WHERE guild_id=10",
        (),
        65_536,
    )
    .unwrap();
    let db = Db::open(file.path(), 2).unwrap();
    assert_eq!(
        tokio_test_block_on(get_settings(&db, 10)).unwrap(),
        GuildSettings::default()
    );
    assert_eq!(
        tokio_test_block_on(get_settings(&db, 20)).unwrap().bot_name,
        "legacy"
    );
    assert_eq!(
        tokio_test_block_on(get_settings(&db, 30)).unwrap().bot_name,
        "legacy"
    );
    assert!(
        meta_string_conn(&conn, META_SETTINGS_HEAL_CHECKSUM)
            .unwrap()
            .is_some()
    );
    drop(db);
    let db = Db::open_with(changed_defaults).unwrap();
    let resumed = tokio_test_block_on(get_settings(&db, 10)).unwrap();
    assert_eq!(resumed.prefix, "?");
    assert_eq!(resumed.retention_days, 21);
}

#[test]
fn settings_move_fence_survives_upgrade_on_an_already_open_connection() {
    let file = CoreMigrationFile::new("settings_fence_upgrade");
    let old = Connection::open(file.path()).unwrap();
    replay_released_core(&old, 38);
    old.execute_batch_bounded(
        r#"INSERT INTO guild_store_catalog(store_id) VALUES(lower(hex(randomblob(16))));
           INSERT INTO guild_settings VALUES(10,'{"prefix":"!"}'),(20,'{"prefix":"!"}');
           INSERT INTO nickname_reconcile(guild_id,generation,nickname) VALUES(10,1,'original');
           INSERT INTO guild_write_fences
             SELECT 10,lower(hex(randomblob(16))),'freeze',store_id,lower(hex(randomblob(16))),1
             FROM guild_store_catalog;"#,
        1024 * 1024,
    )
    .unwrap();
    let settings = |guild: i64| {
        old.query_row(
            "SELECT settings FROM guild_settings WHERE guild_id=?1",
            params![guild],
            |row| Ok(row.get::<String>(0)?),
        )
        .optional()
        .unwrap()
    };
    // Exercise the very same connection and statement on both sides of migration.
    let update = "UPDATE guild_settings SET settings='{}' WHERE guild_id=10";
    old.execute_bounded(update, (), 65_536).unwrap();
    old.execute_bounded(
        "UPDATE guild_settings SET settings=?1 WHERE guild_id=10",
        params![r#"{"prefix":"!"}"#],
        65_536,
    )
    .unwrap();

    drop(Db::open(file.path(), 2).unwrap());
    assert_eq!(user_version(&old), CORE_SCHEMA_VERSION);
    assert_eq!(settings(10).as_deref(), Some(r#"{"prefix":"!"}"#));
    assert_eq!(settings(20), None, "unfenced startup repair still runs");

    for sql in [
        update,
        "INSERT OR REPLACE INTO guild_settings VALUES(10,'{}')",
        "DELETE FROM guild_settings WHERE guild_id=10",
        "UPDATE guild_settings SET guild_id=20 WHERE guild_id=10",
        "INSERT INTO nickname_reconcile(guild_id,generation) VALUES(10,2)
         ON CONFLICT(guild_id) DO UPDATE SET generation=generation+1",
        "UPDATE nickname_reconcile SET nickname='replacement' WHERE guild_id=10",
    ] {
        let err = old.execute_bounded(sql, (), 65_536).unwrap_err();
        assert!(
            format!("{err:#}").contains("guild settings write fenced"),
            "{sql}: {err:#}"
        );
    }
    // A worker can still settle a request already sent to Discord.
    old.execute_bounded(
        "UPDATE nickname_reconcile SET state='terminal' WHERE guild_id=10",
        (),
        65_536,
    )
    .unwrap();
    let job: (String, i64, String) = old
        .query_row(
            "SELECT nickname,generation,state FROM nickname_reconcile WHERE guild_id=10",
            (),
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(job, ("original".into(), 1, "terminal".into()));
    assert_eq!(settings(10).as_deref(), Some(r#"{"prefix":"!"}"#));
    old.execute_bounded(
        "DELETE FROM guild_write_fences WHERE guild_id=10",
        (),
        65_536,
    )
    .unwrap();
    drop(Db::open(file.path(), 2).unwrap());
    assert_eq!(
        settings(10),
        None,
        "unfreezing must allow the deferred repair"
    );
}

#[tokio::test]
async fn dashboard_approval_migration_preserves_only_previous_active_memberships() {
    let fixture = CoreMigrationFile::new("dashboard_approval_upgrade");
    let conn = Connection::open(fixture.path()).unwrap();
    replay_released_core(&conn, 31);
    write_meta_string_conn(&conn, META_BOOTSTRAP_COMPLETE, "31").unwrap();
    let tx = conn.transaction_primary_write().unwrap();
    tx.execute_batch_bounded(
        "INSERT INTO guild_enrollments (guild_id, id, joined_at_ns, active)
         VALUES (10, 'legacy-active', 100, 1), (20, 'legacy-retired', 100, 0);",
        16 * 1024,
    )
    .unwrap();
    tx.commit().unwrap();
    drop(conn);

    let db = Db::open(fixture.path(), 2).unwrap();
    let (_, access) = dashboard_guild_enrollment(&db, 10).await.unwrap().unwrap();
    assert_eq!(access, GuildDashboardAccess::DiscordOnly);
    assert!(dashboard_guild_enrollment(&db, 20).await.unwrap().is_none());

    enroll_guild(&db, 20, 200).await.unwrap();
    enroll_guild(&db, 30, 200).await.unwrap();
    for guild in [20, 30] {
        let (_, access) = dashboard_guild_enrollment(&db, guild)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(access, GuildDashboardAccess::Restricted);
    }
    retire_guild_enrollment(&db, 10, 100).await.unwrap();
    enroll_guild(&db, 10, 200).await.unwrap();
    let (_, access) = dashboard_guild_enrollment(&db, 10).await.unwrap().unwrap();
    assert_eq!(access, GuildDashboardAccess::Restricted);
}

#[test]
fn fresh_core_matches_the_v0_2_1_replay_and_later_steps() {
    let fresh = tmp_db_path("core_baseline_fresh");
    drop(Db::open_with(db_options(&fresh, true)).unwrap());
    let replay = tmp_db_path("core_full_replay");
    let conn = Connection::open(&replay).unwrap();
    replay_released_core(&conn, V0_2_1_CORE_VERSION);
    let start = MIGRATIONS.partition_point(|&(at, _)| at <= V0_2_1_CORE_VERSION);
    apply_core_steps(&conn, &MIGRATIONS[start..]);
    let fresh_conn = Connection::open(&fresh).unwrap();
    assert_eq!(user_version(&fresh_conn), user_version(&conn));
    assert_eq!(schema_dump(&fresh_conn), schema_dump(&conn));
    drop((fresh_conn, conn));
    cleanup_db(&fresh);
    cleanup_db(&replay);
}

#[test]
fn released_core_databases_upgrade_with_data_and_reopen() {
    let fresh = tmp_db_path("core_baseline_comparison");
    drop(Db::open_with(db_options(&fresh, true)).unwrap());
    let expected = schema_dump(&Connection::open(&fresh).unwrap());
    cleanup_db(&fresh);
    for released in [
        CORE_BASELINE_VERSION,
        V0_2_1_CORE_VERSION,
        V0_2_3_CORE_VERSION,
    ] {
        let path = tmp_db_path("released_core_upgrade");
        let opts = db_options(&path, true);
        let conn = Connection::open(&path).unwrap();
        replay_released_core(&conn, released);
        write_meta_string_conn(&conn, META_BOOTSTRAP_COMPLETE, &released.to_string()).unwrap();
        conn.execute_batch_bounded(
            r#"INSERT INTO guild_settings VALUES (42, '{"prefix":"?"}');
               INSERT INTO warns (id, guild_id, user_id, moderator_id, reason, created_at)
               VALUES (7, 42, 100, 200, 'retained moderation', '2026-01-01');
               INSERT INTO bans (id, guild_id, user_id, reason, created_at)
               VALUES (8, 42, 101, 'retained ban', '2026-01-02');"#,
            1024 * 1024,
        )
        .unwrap();
        drop(conn);
        let control = UpdateControl::open(&opts).unwrap().unwrap();
        assert_eq!(
            tokio_test_block_on(control.schema_version()).unwrap(),
            released
        );
        assert!(tokio_test_block_on(control.upgrade()).unwrap().is_none());
        drop(control);
        let api_opts = DbOpenOptions {
            read_only: true,
            ..db_options(&path, false)
        };
        assert!(is_schema_not_ready(
            &Db::open_with(api_opts.clone()).err().unwrap()
        ));

        for _ in 0..2 {
            drop(Db::open_with(opts.clone()).unwrap());
            let api = Db::open_with(api_opts.clone()).unwrap();
            api.with_conn_sync(|conn| {
                assert_eq!(user_version(conn), CORE_SCHEMA_VERSION);
                assert_eq!(schema_dump(conn), expected);
                let retained: (String, String, String) = conn.query_row(
                    "SELECT (SELECT settings FROM guild_settings WHERE guild_id=42),
                            (SELECT reason FROM warns WHERE id=7 AND guild_id=42 AND user_id=100 AND moderator_id=200),
                            (SELECT list_reason FROM bans WHERE id=8 AND guild_id=42 AND user_id=101)",
                    (), |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )?;
                assert_eq!(retained, (r#"{"prefix":"?"}"#.into(), "retained moderation".into(), "retained ban".into()));
                Ok(())
            }).unwrap();
        }
        let control = UpdateControl::open(&opts).unwrap().unwrap();
        assert_eq!(
            tokio_test_block_on(control.schema_version()).unwrap(),
            CORE_SCHEMA_VERSION
        );
        drop(control);
        cleanup_db(&path);
    }
}

#[test]
fn pre_v0_2_0_core_is_refused_without_schema_or_data_changes() {
    let path = tmp_db_path("unsupported_core_version");
    let conn = Connection::open(&path).unwrap();
    let released = CORE_BASELINE_VERSION - 1;
    apply_historical_core(&conn, 0, released);
    write_meta_string_conn(&conn, META_BOOTSTRAP_COMPLETE, &released.to_string()).unwrap();
    let before = schema_dump(&conn);
    for migrate in [true, false] {
        let error = Db::open_with(db_options(&path, migrate)).err().unwrap();
        assert!(error.is::<UnsupportedSchema>(), "{error:#}");
        assert!(
            format!("{error:#}").contains("upgrade to v0.2.0 first"),
            "{error:#}"
        );
    }
    assert_eq!(schema_dump(&conn), before);
    assert_eq!(user_version(&conn), released);
    assert_eq!(
        meta_string_conn(&conn, META_BOOTSTRAP_COMPLETE).unwrap(),
        Some(released.to_string())
    );
    drop(conn);
    cleanup_db(&path);
}

#[test]
fn v0_2_3_upgrade_skips_applied_migrations() {
    let path = tmp_db_path("migrate_skips_applied");
    let conn = Connection::open(&path).unwrap();
    replay_released_core(&conn, V0_2_3_CORE_VERSION);
    drop(conn);
    let probe = Arc::new(crate::db_compat::StartupProbe::default());
    let _guard = crate::db_compat::enter_startup_probe(Some(probe.clone()));
    let mut conn = Connection::open(&path).unwrap();
    migrate_conn(&mut conn).unwrap();
    let pending = MIGRATIONS
        .iter()
        .filter(|(version, _)| *version > V0_2_3_CORE_VERSION)
        .count();
    assert_eq!(
        probe.immediate(),
        1 + pending as u64,
        "baseline read plus only the pending migrations after v0.2.3"
    );
    assert_eq!(
        conn.query_row("PRAGMA user_version", (), |r| Ok(r.get::<i64>(0)?))
            .unwrap(),
        CORE_SCHEMA_VERSION
    );
    drop(conn);
    cleanup_db(&path);
}

#[test]
fn ban_list_migration_admits_core_store_with_large_reusable_allocation() {
    let path = tmp_db_path("ban_list_migration_reusable_pages");
    {
        let conn = open_core_26(&path);
        conn.execute_batch_bounded(
            r#"INSERT INTO bans (id, guild_id, user_id, reason, created_at) VALUES
                (7, 10, 123, 'original', '2026-01-01T00:00:00Z'),
                (8, 10, 124, 'untouched', '2026-01-01T00:00:00Z');
            INSERT INTO events (guild_id, event_type, actor_id, data, created_at) VALUES
                (10, 'ban_reason_edit', 80, '{"ban_id":7,"reason":"old"}', '2026-01-02T00:00:00Z'),
                (10, 'ban_reason_edit', 81, '{"ban_id":7,"reason":"Latest"}', '2026-01-03T00:00:00Z'),
                (11, 'ban_reason_edit', 82, '{"ban_id":7,"reason":"foreign"}', '2026-01-04T00:00:00Z');
            CREATE TABLE allocation_fixture (payload BLOB);
            INSERT INTO allocation_fixture VALUES (zeroblob(280000000));
            DROP TABLE allocation_fixture;"#,
            300_000_000,
        )
        .unwrap();
        let allocation = crate::capacity::sample(&conn).unwrap();
        let reusable_pages: i64 = conn
            .query_row("PRAGMA freelist_count", (), |row| Ok(row.get(0)?))
            .unwrap();
        assert!(reusable_pages as u64 * allocation.page_size >= 280_000_000);
        assert!(allocation.allocated_bytes < crate::capacity::GROWTH_STOP_BYTES);
    }

    let db = Db::open(&path, 2).expect("core-26 store with reusable pages should upgrade");
    db.with_conn_sync(|conn| {
        let version: i64 = conn.query_row("PRAGMA user_version", (), |row| Ok(row.get(0)?))?;
        assert_eq!(version, CORE_SCHEMA_VERSION);
        let edited: (String, String, i64, String, String) = conn.query_row(
            "SELECT reason, list_edited_reason, list_reason_edited_by, list_reason_edited_at, list_reason
             FROM bans WHERE id=7",
            (),
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
        )?;
        assert_eq!(
            edited,
            ("original".into(), "Latest".into(), 81, "2026-01-03T00:00:00Z".into(), "latest".into())
        );
        let untouched: (Option<String>, String) = conn.query_row(
            "SELECT list_edited_reason, list_reason FROM bans WHERE id=8",
            (),
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        assert_eq!(untouched, (None, "untouched".into()));
        Ok(())
    })
    .unwrap();
    drop(db);
    cleanup_db(&path);
}

#[test]
fn ban_list_migration_rejects_payload_beyond_growth_budget_before_ddl() {
    let path = tmp_db_path("ban_list_migration_capacity");
    let conn = open_core_26(&path);
    conn.execute_batch_bounded(
        "INSERT INTO bans (guild_id, user_id, reason, created_at)
         VALUES (10, 123, hex(zeroblob(1048576)), '2026-01-01T00:00:00Z');",
        4 * 1024 * 1024,
    )
    .unwrap();
    let allocated = crate::capacity::allocated_bytes(&conn).unwrap();
    drop(conn);

    // Leave room for the fixed DDL allowance, but not the legacy reason index entry
    // and its conservative page allowance.
    let growth_limit = allocated + 8 * 1024 * 1024;
    let error = crate::db_compat::with_test_default_capacity_limits(
        growth_limit,
        crate::capacity::RECLAIM_STOP_BYTES,
        || {
            Db::open(&path, 2)
                .err()
                .expect("migration must refuse growth")
        },
    );
    let message = format!("{error:#}");
    assert!(
        message.contains("migration 27: application database capacity budget exhausted"),
        "{message}"
    );
    let conn = Connection::open(&path).unwrap();
    let version: i64 = conn
        .query_row("PRAGMA user_version", (), |row| Ok(row.get(0)?))
        .unwrap();
    assert_eq!(version, 26);
    let columns: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM pragma_table_xinfo('bans') WHERE name GLOB 'list_*'",
            (),
            |row| Ok(row.get(0)?),
        )
        .unwrap();
    assert_eq!(columns, 0);
    drop(conn);
    cleanup_db(&path);
}

fn open_core_26(path: &Path) -> Connection {
    let conn = Connection::open(path).unwrap();
    let through_26 = MIGRATIONS.partition_point(|(version, _)| *version <= 26);
    apply_core_steps(&conn, &MIGRATIONS[..through_26]);
    write_meta_string_conn(&conn, META_BOOTSTRAP_COMPLETE, "26").unwrap();
    conn
}

#[test]
fn action_schema_upgrade_preserves_version_five_configuration_and_audits() {
    let path = tmp_db_path("queue_upgrade");
    let conn = Connection::open(&path).unwrap();
    apply_historical_core(&conn, 0, 5);
    conn.execute_batch_bounded("INSERT INTO log_channels(guild_id,event_type,channel_id) VALUES(42,'member_join',123);
        INSERT INTO warns(guild_id,user_id,moderator_id,reason,created_at) VALUES(42,100,200,'keep audit','2026-09-07');", 64 * 1024 * 1024).unwrap();
    apply_historical_core(&conn, 5, CORE_BASELINE_VERSION);
    drop(conn);
    assert!(is_schema_not_ready(
        &Db::open_with(db_options(&path, false)).err().unwrap()
    ));
    drop(Db::open_with(db_options(&path, true)).unwrap());
    let api = Db::open_with(db_options(&path, false)).unwrap();
    assert_eq!(
        tokio_test_block_on(list_log_channels(&api, 42)).unwrap()[0].1,
        123
    );
    assert_eq!(
        tokio_test_block_on(list_warns(&api, 42, 100)).unwrap()[0]
            .reason
            .as_deref(),
        Some("keep audit")
    );
    assert!(
        tokio_test_block_on(recent_bot_actions(&api, 42))
            .unwrap()
            .is_empty()
    );
    drop(api);
    cleanup_db(&path);
}

#[test]
fn one_active_ban_migration_collapses_existing_duplicates() {
    let path = tmp_db_path("one_active_ban_migration");
    let mut conn = Connection::open(&path).unwrap();
    let prior = 17; // Test 0018 even after later migrations are added.
    apply_historical_core(&conn, 0, prior);
    conn.execute_batch_bounded(
        "INSERT INTO bans (guild_id, user_id, moderator_id, reason, created_at, active) VALUES
            (10, 55, 9, 'spam', '2024-01-01T00:00:00Z', 1),
            (10, 55, NULL, 'Reason unavailable', '2024-01-01T00:00:01Z', 1),
            (10, 56, NULL, 'Reason unavailable', '2024-01-02T00:00:00Z', 1),
            (10, 56, NULL, 'Reason unavailable', '2024-01-02T00:00:01Z', 1),
            (10, 57, 3, 'ended', '2024-01-03T00:00:00Z', 0),
            (10, 57, 4, 'fresh', '2024-01-04T00:00:00Z', 1);",
        64 * 1024 * 1024,
    )
    .unwrap();
    apply_historical_core(&conn, prior, CORE_BASELINE_VERSION);
    migrate_conn(&mut conn).unwrap();
    let row = |sql: &str| -> (Option<i64>, i64) {
        conn.query_row(sql, (), |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
    };
    assert_eq!(
        row("SELECT moderator_id, active FROM bans WHERE user_id=55 AND reason='spam'"),
        (Some(9), 1)
    );
    assert_eq!(
        row(
            "SELECT moderator_id, active FROM bans WHERE user_id=56 AND reason='Reason unavailable'"
        ),
        (None, 1)
    );
    assert_eq!(
        row("SELECT moderator_id, active FROM bans WHERE user_id=57 AND reason='ended'"),
        (Some(3), 0)
    );
    assert_eq!(
        row("SELECT moderator_id, active FROM bans WHERE user_id=57 AND reason='fresh'"),
        (Some(4), 1)
    );
    assert_eq!(
        conn.query_row("SELECT COUNT(*) FROM bans", (), |r| Ok(r.get::<i64>(0)?))
            .unwrap(),
        4
    );
    let error = conn
        .execute_batch_bounded(
            "INSERT INTO bans (guild_id, user_id, moderator_id, reason, created_at, active) VALUES (10, 55, 1, 'second', '2024-05-01T00:00:00Z', 1);",
            64 * 1024 * 1024,
        )
        .unwrap_err();
    let text = format!("{error:#}");
    assert!(
        text.contains("UNIQUE constraint failed") || text.contains("idx_bans_one_active"),
        "{text}"
    );
    drop(conn);
    cleanup_db(&path);
}

#[test]
fn builtin_command_access_migration_drops_legacy_rows_and_is_idempotent() {
    let path = tmp_db_path("builtin_command_access_migration");
    let mut conn = Connection::open(&path).unwrap();
    let prior = 20; // 0021 deletes built-in and reserved-alias command rows.
    apply_historical_core(&conn, 0, prior);
    let ban = crate::defaults::default_commands()
        .into_iter()
        .find(|cmd| cmd.name == "ban")
        .unwrap();
    let voice = crate::defaults::default_commands()
        .into_iter()
        .find(|cmd| cmd.name == "voice")
        .unwrap();
    let mut legacy_ban = ban.clone();
    legacy_ban.enabled = false;
    legacy_ban.permission = "owner".into();
    legacy_ban.roles = vec![555];
    legacy_ban.channels = vec![777];
    legacy_ban.cooldown_secs = 42;
    legacy_ban.description = "legacy ban".into();
    let mut legacy_voice = voice;
    legacy_voice.enabled = false;
    legacy_voice.permission = "owner".into();
    legacy_voice.cooldown_secs = 9;
    legacy_voice.description = "legacy voice".into();
    legacy_voice.behavior = crate::types::Behavior::Say;
    let mut alias_row = ban;
    alias_row.name = "yeet".into();
    alias_row.enabled = false;
    alias_row.permission = "owner".into();
    let mut custom = crate::defaults::custom_command_fixture("greet");
    custom.aliases = vec!["status".into(), "mine".into()];
    let userinfo = crate::defaults::default_commands()
        .into_iter()
        .find(|cmd| cmd.name == "userinfo")
        .unwrap();
    let mut legacy_userinfo = userinfo;
    legacy_userinfo.enabled = false;
    legacy_userinfo.permission = "owner".into();
    legacy_userinfo.cooldown_secs = 15;
    legacy_userinfo.description = "legacy userinfo".into();
    let inserts = [
        (0_i64, "ban", serde_json::to_string(&legacy_ban).unwrap()),
        (10_i64, "Ban", serde_json::to_string(&legacy_ban).unwrap()),
        (
            10_i64,
            "voice",
            serde_json::to_string(&legacy_voice).unwrap(),
        ),
        (10_i64, "yeet", serde_json::to_string(&alias_row).unwrap()),
        (
            0_i64,
            "userinfo",
            serde_json::to_string(&legacy_userinfo).unwrap(),
        ),
        (
            10_i64,
            "UserInfo",
            serde_json::to_string(&legacy_userinfo).unwrap(),
        ),
        (10_i64, "greet", serde_json::to_string(&custom).unwrap()),
    ];
    for (guild_id, name, data) in inserts {
        conn.execute_bounded(
            "INSERT INTO commands (guild_id, name, data) VALUES (?1, ?2, ?3)",
            params![guild_id, name, data],
            64 * 1024 * 1024,
        )
        .unwrap();
    }
    apply_historical_core(&conn, prior, CORE_BASELINE_VERSION);
    migrate_conn(&mut conn).unwrap();
    let count = |conn: &Connection, sql: &str| -> i64 {
        conn.query_row(sql, (), |row| Ok(row.get(0)?)).unwrap()
    };
    assert_eq!(
        count(
            &conn,
            "SELECT COUNT(*) FROM commands WHERE lower(name) IN ('ban','voice','yeet','userinfo')"
        ),
        0,
        "built-in and reserved-alias rows are removed"
    );
    let greet: String = conn
        .query_row(
            "SELECT data FROM commands WHERE guild_id=10 AND name='greet'",
            (),
            |row| Ok(row.get(0)?),
        )
        .unwrap();
    assert!(greet.contains("status"), "{greet}");
    assert!(greet.contains("mine"), "{greet}");
    let version: i64 = conn
        .query_row("PRAGMA user_version", (), |row| Ok(row.get(0)?))
        .unwrap();
    assert_eq!(version, CORE_SCHEMA_VERSION);
    let changes_before: i64 = count(&conn, "SELECT total_changes()");
    conn.execute_batch_bounded(
        super::migration_fixtures::HISTORICAL_CORE[prior as usize].1,
        64 * 1024 * 1024,
    )
    .unwrap();
    conn.execute_batch_bounded(
        super::migration_fixtures::HISTORICAL_CORE[21].1,
        64 * 1024 * 1024,
    )
    .unwrap();
    assert_eq!(
        count(&conn, "SELECT total_changes()"),
        changes_before,
        "replaying the migration SQL changes nothing"
    );
    assert_eq!(
        count(&conn, "SELECT COUNT(*) FROM commands WHERE name='greet'"),
        1
    );
    migrate_conn(&mut conn).unwrap();
    let version_after: i64 = conn
        .query_row("PRAGMA user_version", (), |row| Ok(row.get(0)?))
        .unwrap();
    assert_eq!(version_after, version);
    assert_eq!(
        count(&conn, "SELECT COUNT(*) FROM commands WHERE name='greet'"),
        1
    );
    assert_eq!(
        count(
            &conn,
            "SELECT COUNT(*) FROM commands WHERE lower(name) IN ('ban','voice','yeet','userinfo')"
        ),
        0
    );
    drop(conn);
    for _ in 0..2 {
        let db = Db::open(&path, 2).unwrap();
        db.with_conn_sync(|conn| {
            let global_ban: i64 = conn.query_row(
                "SELECT COUNT(*) FROM commands WHERE guild_id=0 AND name='ban'",
                (),
                |row| Ok(row.get(0)?),
            )?;
            assert_eq!(global_ban, 1, "seed restores the shipped global ban row");
            let global_userinfo: i64 = conn.query_row(
                "SELECT COUNT(*) FROM commands WHERE guild_id=0 AND name='userinfo'",
                (),
                |row| Ok(row.get(0)?),
            )?;
            assert_eq!(
                global_userinfo, 1,
                "seed restores the shipped global userinfo row"
            );
            let guild_legacy: i64 = conn.query_row(
                "SELECT COUNT(*) FROM commands WHERE guild_id=10 AND lower(name) IN ('ban','voice','yeet','userinfo')",
                (),
                |row| Ok(row.get(0)?),
            )?;
            assert_eq!(guild_legacy, 0);
            let greet: i64 = conn.query_row(
                "SELECT COUNT(*) FROM commands WHERE name='greet'",
                (),
                |row| Ok(row.get(0)?),
            )?;
            assert_eq!(greet, 1);
            Ok(())
        })
        .unwrap();
        drop(db);
    }
    cleanup_db(&path);
}

#[test]
fn system_log_migration_marks_legacy_destinations_inactive() {
    let fresh = CoreMigrationFile::new("release_core_fresh");
    drop(Db::open(fresh.path(), 2).unwrap());
    let fresh = Connection::open(fresh.path()).unwrap();
    for origin in [V0_2_3_CORE_VERSION, 34, 35] {
        check_system_log_migration(origin, &fresh);
    }
}

fn check_system_log_migration(origin: i64, fresh: &Connection) {
    let fixture = CoreMigrationFile::new("system_log_destinations");
    let path = fixture.path();
    let conn = Connection::open(path).unwrap();
    replay_released_core(&conn, V0_2_3_CORE_VERSION);
    const REQUEST_ID: &str = "00000000000000000000000000000001";
    if origin >= 34 {
        apply_core_steps(
            &conn,
            &[(
                34,
                include_str!(
                    "../test_fixtures/pre-v0.2.4/core/0034_server_enrollment_requests.sql"
                ),
            )],
        );
        conn.execute_rows(
            "INSERT INTO server_admin_requests VALUES (7, ?1, 42, 0)",
            params![REQUEST_ID],
            1,
        )
        .unwrap();
        conn.execute_rows(
            "INSERT INTO server_enrollment_denials VALUES (7, 43, ?1)",
            params![REQUEST_ID],
            1,
        )
        .unwrap();
        conn.execute_rows(
            "INSERT INTO server_enrollment_rate_windows VALUES (7, '[100]')",
            (),
            1,
        )
        .unwrap();
    }
    write_meta_string_conn(&conn, META_BOOTSTRAP_COMPLETE, &origin.to_string()).unwrap();
    conn.execute_batch_bounded(
        "INSERT INTO guild_enrollments VALUES (42,'current',100,1);
         INSERT INTO log_channels VALUES
            (0,'system',111),(42,'system',222),(43,'system',333),
            (42,'member_join',444),(44,'system',0);
         INSERT INTO events (guild_id,event_type,data,created_at)
            VALUES (42,'system','retained audit','2026-09-07');
         INSERT INTO templates VALUES (0,'system','retained template');
         INSERT INTO legacy_global_log_channels VALUES ('system',555);
         INSERT INTO bot_actions (id,guild_id,actor_id,request_key,request_created_at,resource,
                                  payload,state,created_at,expires_at,enrollment_id,joined_at_ns)
         VALUES ('legacy',42,7,'legacy',100,'log:system','{}','uncertain',100,200,'current',100),
                ('normal',42,7,'normal',100,'log:member_join','{}','uncertain',100,200,'current',100);",
        64 * 1024 * 1024,
    )
    .unwrap();
    if origin == 35 {
        apply_core_steps(
            &conn,
            &[(
                35,
                include_str!("../test_fixtures/pre-v0.2.4/core/0035_system_log_destinations.sql"),
            )],
        );
    }
    drop(conn);

    if origin < CORE_SCHEMA_VERSION {
        assert!(is_schema_not_ready(
            &Db::open_with(db_options(path, false)).err().unwrap()
        ));
    }
    drop(Db::open_with(db_options(path, true)).unwrap());
    let db = Db::open_with(db_options(path, false)).unwrap();
    let rows = tokio_test_block_on(system_log_destinations(&db)).unwrap();
    assert_eq!(
        rows.iter()
            .map(|row| (
                row.guild_id,
                row.channel_id.as_deref(),
                row.approved,
                row.enrollment.is_some()
            ))
            .collect::<Vec<_>>(),
        [
            (42, Some("222"), false, true),
            (43, Some("333"), false, false)
        ],
    );
    assert!(
        tokio_test_block_on(approved_system_log_destination(&db, 42))
            .unwrap()
            .is_none()
    );
    assert_eq!(
        tokio_test_block_on(list_log_channels(&db, 42)).unwrap(),
        [("member_join".into(), 444)]
    );
    db.with_conn_sync(|conn| {
        assert_eq!(user_version(conn), CORE_SCHEMA_VERSION);
        assert_eq!(schema_dump(conn), schema_dump(fresh), "origin {origin}");
        let retained = conn.query_row(
            "SELECT (SELECT request_id FROM server_admin_requests
                        WHERE user_id=7 AND origin_guild_id=42 AND denied=0),
                    (SELECT request_id FROM server_enrollment_denials
                        WHERE user_id=7 AND guild_id=43),
                    (SELECT submission_times FROM server_enrollment_rate_windows WHERE user_id=7)",
            (),
            |r| {
                Ok((
                    r.get::<Option<String>>(0)?,
                    r.get::<Option<String>>(1)?,
                    r.get::<Option<String>>(2)?,
                ))
            },
        )?;
        assert_eq!(
            retained,
            if origin >= 34 {
                (
                    Some(REQUEST_ID.into()),
                    Some(REQUEST_ID.into()),
                    Some("[100]".into()),
                )
            } else {
                (None, None, None)
            },
            "origin {origin}"
        );
        let (legacy, archive, audit, template): (i64, i64, String, String) = conn.query_row(
            "SELECT (SELECT COUNT(*) FROM log_channels WHERE event_type='system'),
                (SELECT channel_id FROM legacy_global_log_channels WHERE event_type='system'),
                (SELECT data FROM events WHERE event_type='system'),
                (SELECT template FROM templates WHERE event_type='system' AND guild_id=0)",
            (),
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?;
        assert_eq!(
            (legacy, archive, audit.as_str(), template.as_str()),
            (0, 555, "retained audit", "retained template")
        );
        let mut stmt = conn.prepare("SELECT id,state,outcome FROM bot_actions ORDER BY id")?;
        let actions = stmt
            .query_map((), |r| {
                Ok((
                    r.get::<String>(0)?,
                    r.get::<String>(1)?,
                    r.get::<Option<String>>(2)?,
                ))
            })?
            .collect::<Result<Vec<_>>>()?;
        assert_eq!(
            actions,
            [
                (
                    "legacy".into(),
                    "failed".into(),
                    Some("system_log_requires_approval".into())
                ),
                ("normal".into(), "uncertain".into(), None),
            ]
        );
        Ok(())
    })
    .unwrap();
}

#[tokio::test]
async fn fresh_core_bootstrap_uses_single_transaction_and_offloads_current_thread_work() {
    let path = tmp_db_path("fresh_single_tx_bootstrap");
    let probe = Arc::new(crate::db_compat::StartupProbe::default());
    let _guard = crate::db_compat::enter_startup_probe(Some(probe.clone()));

    let mut conn = Connection::open(&path).unwrap();
    migrate_conn(&mut conn).unwrap();
    assert_eq!(
        probe.immediate(),
        1,
        "fresh empty core bootstrap must commit all schema migrations in one immediate transaction"
    );
    assert_eq!(
        conn.query_row("PRAGMA user_version", (), |r| Ok(r.get::<i64>(0)?))
            .unwrap(),
        CORE_SCHEMA_VERSION
    );
    drop(conn);

    // Calling run_cancellable_db_work from a CurrentThread runtime must offload
    // onto a MultiThread worker so DbRuntime::block_on avoids per-query OS
    // thread spawns via std::thread::scope.
    assert_eq!(
        tokio::runtime::Handle::current().runtime_flavor(),
        tokio::runtime::RuntimeFlavor::CurrentThread
    );
    let worker_flavor =
        run_cancellable_db_work(|| Ok(tokio::runtime::Handle::current().runtime_flavor()))
            .await
            .unwrap();
    assert_eq!(worker_flavor, tokio::runtime::RuntimeFlavor::MultiThread);

    cleanup_db(&path);
}
