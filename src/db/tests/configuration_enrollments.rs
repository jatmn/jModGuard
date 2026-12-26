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
            let f = DbFixture::new("configuration_enrollment");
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
    let f = DbFixture::new("configuration_enrollment");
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
