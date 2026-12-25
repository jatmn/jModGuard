use super::*;
use crate::types::Behavior;

/// Writable command row: storage key matches `name`, no built-in aliases, non-overlay behavior.
fn writable_command_fixture(name: &str) -> CommandDef {
    CommandDef {
        name: name.into(),
        aliases: vec![],
        category: "Fixture".into(),
        description: "fixture".into(),
        usage: format!("!{name}"),
        enabled: true,
        permission: "everyone".into(),
        roles: vec![],
        grant_roles: vec![],
        channels: vec![],
        cooldown_secs: 0,
        behavior: Behavior::Say,
        response: String::new(),
        log_event: String::new(),
        builtin_override: false,
    }
}

fn fixture() -> DbFixture {
    DbFixture::new("configuration_enrollment")
}

#[tokio::test]
async fn copy_checks_both_authorized_memberships_before_any_replacement() {
    for changed_guild in [10, 20] {
        let f = fixture();
        let source = f.scope(10).await;
        let destination = f.scope(20).await;
        patch_enrolled_settings(
            &f.db,
            source.clone(),
            Some(Some("source".into())),
            Some(Some("source".into())),
            false,
        )
        .await
        .unwrap();
        patch_enrolled_settings(
            &f.db,
            destination.clone(),
            Some(Some("destination".into())),
            None,
            false,
        )
        .await
        .unwrap();
        enroll_guild(&f.db, changed_guild, 101).await.unwrap();
        let before = get_primary_versions(&f.db).await.unwrap();
        let error = copy_enrolled_guild_config(&f.db, source, destination, vec!["all".into()])
            .await
            .unwrap_err();
        assert!(error.is::<EnrollmentChanged>());
        assert_eq!(get_settings(&f.db, 20).await.unwrap().prefix, "destination");
        assert!(
            pending_nickname_reconciles(&f.db, 0, 10)
                .await
                .unwrap()
                .iter()
                .all(|job| job.guild_id != 20)
        );
        assert_eq!(
            before.config_revision,
            get_primary_versions(&f.db).await.unwrap().config_revision
        );
    }
}

fn edit_scope(request: &ConfigurationScope, global: bool) -> ConfigurationWriteScope {
    ConfigurationWriteScope::new(
        request.clone(),
        if global {
            ConfigurationScope::Global
        } else {
            request.clone()
        },
    )
    .unwrap()
}

#[tokio::test]
async fn stale_configuration_writes_preserve_rows_and_both_version_markers() {
    for global in [false, true] {
        for rejoin in [false, true] {
            let f = fixture();
            placed_before_erasure(&f.db, 10).await;
            let request = f.scope(10).await;
            let target = if global { 0 } else { 10 };
            let rule = crate::defaults::default_rules().remove(0);
            let command = writable_command_fixture("fixture");
            upsert_rule(&f.db, target, "fixture", &rule).await.unwrap();
            upsert_command(&f.db, target, "fixture", &command)
                .await
                .unwrap();
            upsert_template(&f.db, target, "message_edit", "preserved")
                .await
                .unwrap();
            let word = add_badword(&f.db, target, "preserved", None).await.unwrap();
            retire_guild_enrollment(&f.db, 10, 100).await.unwrap();
            if rejoin {
                enroll_guild(&f.db, 10, 101).await.unwrap();
            }
            let before = get_primary_versions(&f.db).await.unwrap();
            let scope = edit_scope(&request, global);
            let results = [
                upsert_enrolled_rule(&f.db, scope.clone(), "new", &rule)
                    .await
                    .map(|_| ()),
                delete_enrolled_rule(&f.db, scope.clone(), "fixture").await,
                upsert_enrolled_command(
                    &f.db,
                    scope.clone(),
                    "new",
                    &writable_command_fixture("new"),
                )
                .await,
                delete_enrolled_command(&f.db, scope.clone(), "fixture").await,
                upsert_enrolled_template(&f.db, scope.clone(), "message_edit", "changed").await,
                delete_enrolled_template(&f.db, scope.clone(), "message_edit").await,
                add_enrolled_badword(&f.db, scope.clone(), "changed", None)
                    .await
                    .map(|_| ()),
                add_enrolled_badwords(&f.db, scope.clone(), "changed, more", None)
                    .await
                    .map(|_| ()),
                delete_enrolled_badword(&f.db, scope, word).await,
            ];
            for result in results {
                assert!(result.unwrap_err().is::<EnrollmentChanged>());
            }
            assert!(get_rule(&f.db, target, "new").await.unwrap().is_none());
            assert!(get_rule(&f.db, target, "fixture").await.unwrap().is_some());
            assert!(
                get_command_row(&f.db, target, "new")
                    .await
                    .unwrap()
                    .is_none()
            );
            assert!(
                get_command_row(&f.db, target, "fixture")
                    .await
                    .unwrap()
                    .is_some()
            );
            assert_eq!(
                get_template_row(&f.db, target, "message_edit")
                    .await
                    .unwrap()
                    .as_deref(),
                Some("preserved")
            );
            assert!(get_badword_primary(&f.db, word).await.unwrap().is_some());
            assert!(
                list_badwords(&f.db, target)
                    .await
                    .unwrap()
                    .iter()
                    .all(|word| word.pattern != "changed")
            );
            let after = get_primary_versions(&f.db).await.unwrap();
            assert_eq!(before.config_revision, after.config_revision);
            assert_eq!(before.slash_revision, after.slash_revision);
        }
    }
}

#[tokio::test]
async fn current_configuration_edits_preserve_validation_noops_and_exact_badword_scope() {
    let f = fixture();
    let request = f.scope(10).await;
    let other = f.scope(20).await;
    let scope = edit_scope(&request, false);
    let rule = crate::defaults::default_rules().remove(0);
    let command = writable_command_fixture("fixture");
    upsert_enrolled_rule(&f.db, scope.clone(), "fixture", &rule)
        .await
        .unwrap();
    upsert_enrolled_template(&f.db, scope.clone(), "message_edit", "current")
        .await
        .unwrap();
    let before = get_primary_versions(&f.db).await.unwrap();
    upsert_enrolled_command(&f.db, scope.clone(), "fixture", &command)
        .await
        .unwrap();
    let after = get_primary_versions(&f.db).await.unwrap();
    assert!(after.slash > before.slash);
    assert!(after.config > before.config);
    let word = add_enrolled_badword(&f.db, scope.clone(), "current", None)
        .await
        .unwrap();
    let error = delete_enrolled_badword(&f.db, edit_scope(&other, false), word)
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "badword not found");
    assert_eq!(
        delete_enrolled_badword(&f.db, scope.clone(), i64::MAX)
            .await
            .unwrap_err()
            .to_string(),
        "badword not found"
    );
    assert!(
        add_enrolled_badword(&f.db, scope.clone(), "[", None)
            .await
            .is_err()
    );
    delete_enrolled_rule(&f.db, scope.clone(), "fixture")
        .await
        .unwrap();
    delete_enrolled_template(&f.db, scope.clone(), "message_edit")
        .await
        .unwrap();
    delete_enrolled_command(&f.db, scope.clone(), "fixture")
        .await
        .unwrap();
    delete_enrolled_badword(&f.db, scope.clone(), word)
        .await
        .unwrap();
    let before = get_primary_versions(&f.db).await.unwrap();
    delete_enrolled_rule(&f.db, scope.clone(), "fixture")
        .await
        .unwrap();
    delete_enrolled_template(&f.db, scope.clone(), "message_edit")
        .await
        .unwrap();
    delete_enrolled_command(&f.db, scope, "fixture")
        .await
        .unwrap();
    let after = get_primary_versions(&f.db).await.unwrap();
    assert_eq!(before.config_revision, after.config_revision);
    assert_eq!(before.slash_revision, after.slash_revision);
}

#[tokio::test]
async fn configuration_copy_cannot_write_a_fenced_destination() {
    let f = fixture();
    let source = f.scope(10).await;
    let destination = f.scope(20).await;
    upsert_template(&f.db, 10, "notice", "source")
        .await
        .unwrap();
    upsert_template(&f.db, 20, "notice", "destination")
        .await
        .unwrap();
    let store = crate::db::guild_stores::StoreId::new();
    crate::db::guild_stores::register_store(
        &f.db,
        store.clone(),
        crate::db::guild_stores::StorePolicy::Dedicated { guild_id: 20 },
    )
    .await
    .unwrap();
    {
        use crate::db::SqlExecutor as _;
        let destination = store;
        f.db.with_conn(move |conn| {
            conn.execute_bounded(
                "INSERT INTO guild_write_fences(
                    guild_id,generation,phase,destination_store_id,destination_revision,created_at
                 ) VALUES(?1,?2,'freeze',?3,?2,unixepoch())",
                libsql::params![20, format!("{:032x}", 9u128), destination.as_str()],
                64 * 1024 * 1024,
            )?;
            Ok(())
        })
    }
    .await
    .unwrap();

    assert!(
        copy_enrolled_guild_config(&f.db, source, destination, vec!["templates".into()])
            .await
            .is_err()
    );
    assert_eq!(
        get_template_row(&f.db, 20, "notice").await.unwrap(),
        Some("destination".into())
    );
}

#[tokio::test]
async fn atomic_global_rule_save_preserves_both_rows_on_fence_membership_or_commit_failure() {
    for failure in ["fence", "membership", "commit"] {
        let f = fixture();
        let request = f.scope(10).await;
        let original: RuleDef =
            serde_json::from_value(serde_json::json!({"name":"original", "description":""}))
                .unwrap();
        upsert_rule(&f.db, 0, "mention_spam", &original)
            .await
            .unwrap();
        upsert_rule(&f.db, 10, "mention_spam", &original)
            .await
            .unwrap();
        if failure == "fence" {
            let store = crate::db::guild_stores::StoreId::new();
            crate::db::guild_stores::register_store(
                &f.db,
                store.clone(),
                crate::db::guild_stores::StorePolicy::Dedicated { guild_id: 10 },
            )
            .await
            .unwrap();
            f.db.with_conn(move |conn| {
                conn.execute_bounded(
                    "INSERT INTO guild_write_fences(guild_id,generation,phase,destination_store_id,destination_revision,created_at)
                     VALUES(10,?1,'freeze',?2,?1,unixepoch())",
                    params![format!("{:032x}", 9u128), store.as_str()], 4096,
                )?;
                Ok(())
            }).await.unwrap();
        } else if failure == "membership" {
            retire_guild_enrollment(&f.db, 10, 100).await.unwrap();
            enroll_guild(&f.db, 10, 101).await.unwrap();
            // Retirement erased the old membership's rows; protect a replacement override.
            upsert_rule(&f.db, 10, "mention_spam", &original)
                .await
                .unwrap();
        } else {
            f.db.with_conn(|conn| conn.execute_batch_bounded(
                "CREATE TRIGGER refuse_rule_version BEFORE UPDATE ON meta WHEN NEW.key='config_version' BEGIN SELECT RAISE(ABORT,'fixture'); END", 4096
            )).await.unwrap();
        }
        let before = get_primary_versions(&f.db).await.unwrap();
        let mut changed = original;
        changed.name = "must roll back".into();
        assert!(
            upsert_global_rule_and_clear_enrolled_override(
                &f.db,
                request,
                "mention_spam",
                &changed
            )
            .await
            .is_err(),
            "{failure}"
        );
        for guild in [0, 10] {
            assert_eq!(
                get_rule(&f.db, guild, "mention_spam")
                    .await
                    .unwrap()
                    .unwrap()
                    .name,
                "original",
                "{failure}: guild {guild}"
            );
        }
        assert_eq!(
            get_primary_versions(&f.db).await.unwrap(),
            before,
            "{failure}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn identical_command_saves_preserve_versions_across_concurrency_and_restart() {
    let f = fixture();
    let scope = f.scope(10).await;
    let write = edit_scope(&scope, false);
    let mut command = sample_plan_command();
    upsert_enrolled_command(&f.db, write.clone(), &command.name, &command)
        .await
        .unwrap();
    let before = get_primary_versions(&f.db).await.unwrap();
    upsert_enrolled_command(&f.db, write.clone(), &command.name, &command)
        .await
        .unwrap();
    assert_eq!(get_primary_versions(&f.db).await.unwrap(), before);

    command.description.push_str(" changed");
    let (first, second) = tokio::join!(
        upsert_enrolled_command(&f.db, write.clone(), &command.name, &command),
        upsert_enrolled_command(&f.db, write.clone(), &command.name, &command),
    );
    first.unwrap();
    second.unwrap();
    let changed = get_primary_versions(&f.db).await.unwrap();
    assert_eq!(changed.config, before.config + 1);
    assert_eq!(changed.slash, before.slash + 1);
    assert_ne!(changed.config_revision, before.config_revision);
    assert_ne!(changed.slash_revision, before.slash_revision);

    let reopened = Db::open(&f.path, 2).unwrap();
    upsert_enrolled_command(&reopened, write.clone(), &command.name, &command)
        .await
        .unwrap();
    assert_eq!(get_primary_versions(&reopened).await.unwrap(), changed);

    retire_guild_enrollment(&f.db, 10, 100).await.unwrap();
    let retired = get_primary_versions(&f.db).await.unwrap();
    let error = upsert_enrolled_command(&f.db, write, &command.name, &command)
        .await
        .unwrap_err();
    assert!(error.is::<EnrollmentChanged>(), "{error:#}");
    assert_eq!(get_primary_versions(&f.db).await.unwrap(), retired);
}

#[tokio::test]
async fn builtin_writers_refuse_overrides_the_bot_cannot_run() {
    let f = fixture();
    for enrolled in [false, true] {
        let guild = if enrolled { 20 } else { 10 };
        let scope = f.scope(guild).await;
        let write = edit_scope(&scope, false);
        let save = |command: CommandDef| {
            let db = f.db.clone();
            let write = write.clone();
            async move {
                if enrolled {
                    upsert_enrolled_command(&db, write, "ban", &command).await
                } else {
                    upsert_command(&db, guild, "ban", &command).await
                }
            }
        };
        let mut ban = crate::defaults::default_commands()
            .into_iter()
            .find(|c| c.name == "ban")
            .unwrap();
        // Positive control: a real role restriction saves and applies.
        ban.roles = vec![555];
        save(ban.clone()).await.unwrap();
        assert_eq!(
            load_config_parts(&f.db, guild).await.unwrap().commands["ban"].roles,
            vec![555]
        );
        let versions = get_primary_versions(&f.db).await.unwrap();
        for (bad, message) in [
            (
                CommandDef {
                    roles: vec![0],
                    ..ban.clone()
                },
                "cannot be restricted to role ID 0",
            ),
            (
                CommandDef {
                    roles: vec![0, 555],
                    ..ban.clone()
                },
                "cannot be restricted to role ID 0",
            ),
            (
                CommandDef {
                    aliases: vec!["ban hammer".into()],
                    ..ban.clone()
                },
                "must be one word with no spaces",
            ),
            (
                CommandDef {
                    behavior: Behavior::Ban {
                        default_reason: "r".into(),
                        delete_days: 8,
                    },
                    ..ban.clone()
                },
                "delete days must be 0 to 7",
            ),
        ] {
            let error = save(bad).await.expect_err(message);
            assert!(error.to_string().contains(message), "{error:#}");
        }
        // Refused writes leave the saved override and the versions alone.
        assert_eq!(get_primary_versions(&f.db).await.unwrap(), versions);
        assert_eq!(
            load_config_parts(&f.db, guild).await.unwrap().commands["ban"].roles,
            vec![555]
        );
    }
}

#[tokio::test]
async fn badword_setup_batches_are_atomic_deduplicated_and_revisioned() {
    let f = fixture();
    let request = f.scope(10).await;
    let scope = edit_scope(&request, false);
    let before = get_primary_versions(&f.db).await.unwrap();
    let (first, second) = tokio::join!(
        add_enrolled_badwords(
            &f.db,
            scope.clone(),
            "scam, pump and dump",
            Some("original")
        ),
        add_enrolled_badwords(
            &f.db,
            scope.clone(),
            "scam, pump and dump",
            Some("original")
        )
    );
    let first = first.unwrap();
    assert_eq!(
        first.iter().map(|w| w.id).collect::<Vec<_>>(),
        second.unwrap().iter().map(|w| w.id).collect::<Vec<_>>()
    );
    assert_eq!(list_badwords(&f.db, 10).await.unwrap().len(), 2);
    let after = get_primary_versions(&f.db).await.unwrap();
    assert_eq!(after.config, before.config + 1);
    let repeated = add_enrolled_badwords(&f.db, scope.clone(), "SCAM", Some("replacement"))
        .await
        .unwrap();
    assert_eq!(repeated[0].note.as_deref(), Some("original"));
    assert_eq!(
        after.config_revision,
        get_primary_versions(&f.db).await.unwrap().config_revision
    );
    for input in [" ".to_owned(), format!("new,{}", "x".repeat(201))] {
        assert!(
            add_enrolled_badwords(&f.db, scope.clone(), &input, None)
                .await
                .is_err()
        );
    }
    assert_eq!(list_badwords(&f.db, 10).await.unwrap().len(), 2);
    assert_eq!(
        after.config_revision,
        get_primary_versions(&f.db).await.unwrap().config_revision
    );
}

#[tokio::test]
async fn known_spam_departure_erasure_keeps_globals_and_invalidates_configuration() {
    let f = fixture();
    // A placed guild is erased by the deferred lifecycle path, not inline at retirement.
    placed_before_erasure(&f.db, 10).await;
    let scope = f.scope(10).await;
    add_enrolled_known_spam(
        &f.db,
        edit_scope(&scope, false),
        "sample",
        "server sample",
        None,
    )
    .await
    .unwrap();
    let global = add_enrolled_known_spam(
        &f.db,
        edit_scope(&scope, true),
        "url",
        "tinyurl.com/*",
        None,
    )
    .await
    .unwrap();
    assert!(!wipe_departed_directory_guild_data(&f.db, 10).await.unwrap());
    retire_guild_enrollment(&f.db, 10, 100).await.unwrap();
    let before = get_config_version(&f.db).await.unwrap();
    assert!(wipe_departed_directory_guild_data(&f.db, 10).await.unwrap());
    assert!(get_config_version(&f.db).await.unwrap() > before);
    let rows = load_config_parts(&f.db, 10).await.unwrap().known_spam;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, global);
}
