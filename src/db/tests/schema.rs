use super::migration_fixtures::{CoreMigrationFile, schema_dump, user_version};
use super::*;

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

const V0_2_1_CORE_VERSION: i64 = 26;
const V0_2_3_CORE_VERSION: i64 = 33;

fn replay_released_core(conn: &Connection, version: i64) {
    apply_historical_core(conn, 0, CORE_BASELINE_VERSION);
    let end = MIGRATIONS.partition_point(|&(at, _)| at <= version);
    // Versions 24–26 still use the original v0.2.1 SQL, verified against the tag.
    apply_core_steps(conn, &MIGRATIONS[1..end]);
}

#[test]
fn audit_log_upgrade_accepts_clock_relative_legacy_dates() {
    let mut conn = Connection::open(":memory:").unwrap();
    replay_released_core(&conn, 29);
    conn.execute_batch_bounded(
        "INSERT INTO events (id, guild_id, event_type, created_at) VALUES
         (1, 42, 'test', '2026-01-01T00:00:00Z'),
         (2, 42, 'test', 'NoW' || char(0) || 'legacy'),
         (3, 42, 'test', 'SuBsEc')",
        1024 * 1024,
    )
    .unwrap();
    migrate_conn(&mut conn).unwrap();
    let dates: String = conn
        .query_row(
            "SELECT group_concat(list_date) FROM (SELECT list_date FROM events ORDER BY id)",
            (),
            |row| Ok(row.get(0)?),
        )
        .unwrap();
    assert_eq!(dates, "1767225600000,0,0");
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
