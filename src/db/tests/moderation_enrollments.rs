use super::*;

struct Fixture {
    db: Db,
    path: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        let path = tmp_db_path("moderation_scope");
        Self {
            db: Db::open(&path, 2).unwrap(),
            path,
        }
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        cleanup_db(&self.path);
    }
}
async fn denied(db: &Db, enrollment: &GuildEnrollment) {
    assert!(
        query_enrolled_events(db, enrollment.clone(), None, None, 50)
            .await
            .unwrap_err()
            .is::<EnrollmentChanged>()
    );
    assert!(
        list_enrolled_bans(db, enrollment.clone(), 100)
            .await
            .unwrap_err()
            .is::<EnrollmentChanged>()
    );
    assert!(
        enrolled_guild_stats(db, enrollment.clone())
            .await
            .unwrap_err()
            .is::<EnrollmentChanged>()
    );
}

#[tokio::test]
async fn moderation_reads_refuse_retired_replaced_and_modified_scopes_even_when_empty() {
    let f = Fixture::new();
    let original = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    for changed in [
        GuildEnrollment {
            guild_id: 0,
            ..original.clone()
        },
        GuildEnrollment {
            guild_id: 20,
            ..original.clone()
        },
        GuildEnrollment {
            id: "forged".into(),
            ..original.clone()
        },
        GuildEnrollment {
            joined_at_ns: 101,
            ..original.clone()
        },
    ] {
        denied(&f.db, &changed).await;
    }
    assert!(
        query_enrolled_events(&f.db, original.clone(), None, None, 50)
            .await
            .unwrap()
            .is_empty()
    );
    retire_guild_enrollment(&f.db, 10, 100).await.unwrap();
    denied(&f.db, &original).await;
    let current = enroll_guild(&f.db, 10, 101).await.unwrap().unwrap();
    denied(&f.db, &original).await;
    assert_eq!(
        enrolled_guild_stats(&f.db, current).await.unwrap().events,
        0
    );
}

#[tokio::test]
async fn moderation_scopes_preserve_filter_order_limits_wire_data_and_guild_isolation() {
    let f = Fixture::new();
    let scope = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    f.db.with_conn(|conn| {
        let tx = conn.transaction_immediate()?;
        for i in 0..205i64 {
            tx.execute_bounded("INSERT INTO events(guild_id,event_type,user_id,data,created_at) VALUES(10,'member_ban',?1,'{\"snowflake\":9007199254740993}','now')", params![i], 64 * 1024 * 1024)?;
            tx.execute_bounded("INSERT INTO bans(guild_id,user_id,reason,created_at,active) VALUES(10,?1,'fixture','now',?2)", params![i, i % 2], 64 * 1024 * 1024)?;
        }
        tx.commit()
    }).await.unwrap();
    insert_event(
        &f.db,
        20,
        "member_ban",
        Some(5),
        None,
        &serde_json::json!({"foreign":"secret"}),
    )
    .await
    .unwrap();
    record_ban(&f.db, 20, 999, None, "foreign secret")
        .await
        .unwrap();
    for limit in [-1, 2, 1000] {
        let events = query_enrolled_events(&f.db, scope.clone(), None, None, limit)
            .await
            .unwrap();
        let bans = list_enrolled_bans(&f.db, scope.clone(), limit)
            .await
            .unwrap();
        assert_eq!(events.len(), limit.clamp(1, 200) as usize);
        assert_eq!(bans.len(), limit.clamp(1, 200) as usize);
        assert!(events.iter().all(|e| e.guild_id == 10));
        assert!(bans.iter().all(|b| b.guild_id == 10));
        assert_eq!(events[0].user_id, Some(204));
        assert_eq!(bans[0].user_id, 204);
        let data: serde_json::Value =
            serde_json::from_str(events[0].data.as_ref().unwrap()).unwrap();
        assert_eq!(data["snowflake"], "9007199254740993");
        assert_eq!(
            serde_json::to_value(events).unwrap(),
            serde_json::to_value(query_events(&f.db, 10, None, None, limit).await.unwrap())
                .unwrap()
        );
        assert_eq!(
            serde_json::to_value(bans).unwrap(),
            serde_json::to_value(list_bans(&f.db, 10, limit).await.unwrap()).unwrap()
        );
    }
    // Sparse and absent users must retain their filters with or without a type.
    // The matching row is near the start of the guild history; another guild
    // has a newer row for the same user.
    for event_type in [None, Some("member_ban")] {
        for (user, count) in [(5, 1), (999, 0)] {
            let rows = query_enrolled_events(&f.db, scope.clone(), event_type, Some(user), 50)
                .await
                .unwrap();
            assert_eq!(rows.len(), count);
            assert!(
                rows.iter()
                    .all(|row| row.guild_id == 10 && row.user_id == Some(user))
            );
            assert_eq!(
                serde_json::to_value(&rows).unwrap(),
                serde_json::to_value(
                    query_events(&f.db, 10, event_type, Some(user), 50)
                        .await
                        .unwrap()
                )
                .unwrap()
            );
        }
    }
    assert!(
        query_enrolled_events(&f.db, scope.clone(), Some("member_kick"), None, 50)
            .await
            .unwrap()
            .is_empty()
    );
    let stats = enrolled_guild_stats(&f.db, scope.clone()).await.unwrap();
    assert_eq!((stats.events, stats.bans, stats.warns), (205, 205, 0));
    assert_eq!(
        serde_json::to_value(stats).unwrap(),
        serde_json::to_value(guild_stats(&f.db, 10).await.unwrap()).unwrap()
    );
    // This boundary does not purge historical rows or assign them to an enrollment.
    let current = enroll_guild(&f.db, 10, 101).await.unwrap().unwrap();
    denied(&f.db, &scope).await;
    assert_eq!(
        list_enrolled_bans(&f.db, current, 1).await.unwrap().len(),
        1
    );
}

#[tokio::test]
async fn gateway_ban_identity_survives_scoped_read_and_reopen() {
    let f = Fixture::new();
    let scope = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    let user_id = 10_001i64;
    record_enrolled_ban_with_identity(
        &f.db,
        Some(scope.clone()),
        EnrolledBanInput {
            user_id,
            user_name: Some("test-user-1"),
            user_display_name: Some("Test-User-1"),
            moderator_id: Some(10_002),
            moderator_name: Some("test-mod-1"),
            reason: "No reason provided",
            occurred_at: Some("2020-01-01T12:00:00Z"),
        },
    )
    .await
    .unwrap();
    let rows = list_enrolled_bans(&f.db, scope.clone(), 10).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].user_name.as_deref(), Some("test-user-1"));
    assert_eq!(rows[0].user_display_name.as_deref(), Some("Test-User-1"));
    assert_eq!(rows[0].moderator_name.as_deref(), Some("test-mod-1"));
    assert_eq!(rows[0].created_at, "2020-01-01T12:00:00Z");
    let json = serde_json::to_value(&rows[0]).unwrap();
    assert_eq!(json["user_id"], user_id.to_string());
    assert_eq!(json["moderator_id"], "10002");
    assert_eq!(json["reason"], "No reason provided");
    let api = Db::open_with(DbOpenOptions {
        read_only: false,
        path: f.path.clone(),
        url: String::new(),
        token: String::new(),
        pool_size: 2,
        migrate: false,
        default_prefix: "!".into(),
        retention_days: 7,
    })
    .unwrap();
    assert_eq!(
        list_bans(&api, 10, 10).await.unwrap()[0]
            .user_name
            .as_deref(),
        Some("test-user-1")
    );
    let later_id = record_enrolled_ban_with_identity(
        &f.db,
        Some(scope.clone()),
        EnrolledBanInput {
            user_id: user_id + 1,
            user_name: Some("other-user"),
            user_display_name: None,
            moderator_id: None,
            moderator_name: None,
            reason: "Reason unavailable",
            occurred_at: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        list_bans(&api, 10, 10).await.unwrap()[0].reason.as_deref(),
        Some("Reason unavailable")
    );
    mark_enrolled_unbanned(&f.db, Some(scope.clone()), user_id + 1)
        .await
        .unwrap();
    attribute_enrolled_ban(
        &f.db,
        Some(scope.clone()),
        later_id,
        user_id + 1,
        777,
        Some("late-moderator"),
        "late audit reason",
    )
    .await
    .unwrap();
    let later = list_bans(&api, 10, 10).await.unwrap();
    assert_eq!(later[0].moderator_id, Some(777));
    assert!(!later[0].active, "a late audit must not undo an unban");
    assert_eq!(later[0].moderator_name.as_deref(), Some("late-moderator"));
    assert_eq!(later[0].reason.as_deref(), Some("late audit reason"));
    assert_eq!(later[1].moderator_name.as_deref(), Some("test-mod-1"));
    retire_guild_enrollment(&f.db, 10, 100).await.unwrap();
    enroll_guild(&f.db, 10, 101).await.unwrap();
    assert!(
        attribute_enrolled_ban(
            &f.db,
            Some(scope),
            later_id,
            user_id + 1,
            778,
            None,
            "wrong membership",
        )
        .await
        .unwrap_err()
        .is::<EnrollmentChanged>()
    );
}

#[tokio::test]
async fn enrolled_warn_persists_without_changing_configuration() {
    let f = Fixture::new();
    let scope = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    let before = get_primary_versions(&f.db).await.unwrap();

    let id = add_enrolled_warn(&f.db, Some(scope), 99, 42, "warning reason")
        .await
        .unwrap();

    let warns = list_warns(&f.db, 10, 99).await.unwrap();
    assert_eq!(warns.len(), 1);
    assert_eq!(warns[0].id, id);
    assert_eq!(warns[0].moderator_id, 42);
    assert_eq!(warns[0].reason.as_deref(), Some("warning reason"));
    let after = get_primary_versions(&f.db).await.unwrap();
    assert_eq!(after.config, before.config);
    assert_eq!(after.config_revision, before.config_revision);
}

#[tokio::test]
async fn moderation_reads_create_no_receipts_or_version_changes_and_fail_closed() {
    let probe = Arc::new(crate::db_compat::StartupProbe::default());
    let _guard = crate::db_compat::enter_startup_probe(Some(probe.clone()));
    let f = Fixture::new();
    let scope = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    let version = get_config_version(&f.db).await.unwrap();
    f.db.with_conn(|conn| conn.execute_batch_bounded("CREATE TRIGGER reject_read_receipt BEFORE INSERT ON mutation_receipts BEGIN SELECT RAISE(ABORT,'read wrote receipt'); END", 64 * 1024 * 1024)).await.unwrap();
    let before = probe.immediate();
    guild_stats(&f.db, 10).await.unwrap();
    query_enrolled_events(&f.db, scope.clone(), None, None, 50)
        .await
        .unwrap();
    list_enrolled_bans(&f.db, scope.clone(), 100).await.unwrap();
    enrolled_guild_stats(&f.db, scope.clone()).await.unwrap();
    assert_eq!(get_config_version(&f.db).await.unwrap(), version);
    assert_eq!(
        probe.immediate(),
        before,
        "bot and dashboard reads must not reserve the writer"
    );
    f.db.with_conn(|conn| {
        conn.execute_batch_bounded(
            "ALTER TABLE guild_enrollments RENAME TO unavailable_enrollments",
            64 * 1024 * 1024,
        )
    })
    .await
    .unwrap();
    for error in [
        query_enrolled_events(&f.db, scope.clone(), None, None, 50)
            .await
            .unwrap_err(),
        list_enrolled_bans(&f.db, scope.clone(), 100)
            .await
            .unwrap_err(),
        enrolled_guild_stats(&f.db, scope).await.unwrap_err(),
    ] {
        assert!(error.is::<EnrollmentUnverified>());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn moderation_read_keeps_prior_membership_without_waiting_for_the_writer() {
    let f = Fixture::new();
    let scope = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    let writer_db = f.db.clone();
    let (locked, ready) = tokio::sync::oneshot::channel();
    let (release, wait) = std::sync::mpsc::channel();
    let writer = tokio::spawn(async move {
        writer_db.with_conn(move |conn| {
            let tx = conn.transaction_immediate()?;
            tx.execute_bounded("UPDATE guild_enrollments SET id='replacement',joined_at_ns=101 WHERE guild_id=10", params![], 64 * 1024 * 1024)?;
            locked.send(()).unwrap();
            wait.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
            tx.commit()
        }).await.unwrap();
    });
    ready.await.unwrap();
    let read = enrolled_guild_stats(&f.db, scope.clone());
    tokio::pin!(read);
    tokio::time::timeout(std::time::Duration::from_millis(500), &mut read)
        .await
        .expect("a primary snapshot must finish while a writer holds the lock")
        .expect("the snapshot still shows the membership committed before the writer");
    release.send(()).unwrap();
    writer.await.unwrap();
    assert!(
        enrolled_guild_stats(&f.db, scope)
            .await
            .unwrap_err()
            .is::<EnrollmentChanged>()
    );
}

#[tokio::test]
async fn stale_active_ban_is_replaced_and_the_same_dispatch_is_not_inserted_twice() {
    let f = Fixture::new();
    let scope = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    record_enrolled_ban_with_identity(
        &f.db,
        Some(scope.clone()),
        EnrolledBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            moderator_id: Some(1),
            moderator_name: None,
            reason: "old reason",
            occurred_at: Some("2020-01-01T00:00:00+00:00"),
        },
    )
    .await
    .unwrap();
    let occurred = "2024-02-02T00:00:00+00:00";
    let id = record_enrolled_ban_if_absent(
        &f.db,
        Some(scope.clone()),
        EnrolledBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            moderator_id: Some(9),
            moderator_name: None,
            reason: "new reason",
            occurred_at: Some(occurred),
        },
        BanRecord::Retry,
        None,
    )
    .await
    .unwrap();
    assert!(id.is_some());
    let rows = list_enrolled_bans(&f.db, scope.clone(), 10).await.unwrap();
    let active: Vec<_> = rows.iter().filter(|row| row.active).collect();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].id, id.unwrap());
    assert_eq!(active[0].reason.as_deref(), Some("new reason"));
    assert_eq!(active[0].moderator_id, Some(9));
    assert!(
        rows.iter()
            .any(|row| !row.active && row.reason.as_deref() == Some("old reason"))
    );
    let again = record_enrolled_ban_if_absent(
        &f.db,
        Some(scope.clone()),
        EnrolledBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            moderator_id: Some(9),
            moderator_name: None,
            reason: "new reason",
            occurred_at: Some(occurred),
        },
        BanRecord::Retry,
        None,
    )
    .await
    .unwrap();
    assert_eq!(again, None);
    assert_eq!(
        list_enrolled_bans(&f.db, scope.clone(), 10)
            .await
            .unwrap()
            .iter()
            .filter(|row| row.active)
            .count(),
        1
    );
}

#[tokio::test]
async fn same_dispatch_without_occurred_at_inserts_once() {
    let f = Fixture::new();
    let scope = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    let first = record_enrolled_ban_if_absent(
        &f.db,
        Some(scope.clone()),
        EnrolledBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            moderator_id: Some(9),
            moderator_name: None,
            reason: "handoff",
            occurred_at: None,
        },
        BanRecord::Retry,
        None,
    )
    .await
    .unwrap();
    assert!(first.is_some());
    let second = record_enrolled_ban_if_absent(
        &f.db,
        Some(scope.clone()),
        EnrolledBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            moderator_id: Some(9),
            moderator_name: None,
            reason: "handoff",
            occurred_at: None,
        },
        BanRecord::Retry,
        None,
    )
    .await
    .unwrap();
    assert_eq!(second, None);
    let rows = list_enrolled_bans(&f.db, scope, 10).await.unwrap();
    let active: Vec<_> = rows.iter().filter(|row| row.active).collect();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].id, first.unwrap());
    assert_eq!(active[0].reason.as_deref(), Some("handoff"));
    assert_eq!(active[0].moderator_id, Some(9));
}

#[tokio::test]
async fn ended_ban_does_not_block_a_new_insert() {
    let f = Fixture::new();
    let scope = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    record_enrolled_ban_with_identity(
        &f.db,
        Some(scope.clone()),
        EnrolledBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            moderator_id: Some(1),
            moderator_name: None,
            reason: "ended",
            occurred_at: Some("2020-01-01T00:00:00+00:00"),
        },
    )
    .await
    .unwrap();
    mark_enrolled_unbanned(&f.db, Some(scope.clone()), 55)
        .await
        .unwrap();
    let id = record_enrolled_ban_if_absent(
        &f.db,
        Some(scope.clone()),
        EnrolledBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            moderator_id: Some(9),
            moderator_name: None,
            reason: "fresh",
            occurred_at: Some("2024-03-03T00:00:00+00:00"),
        },
        BanRecord::Retry,
        None,
    )
    .await
    .unwrap();
    assert!(id.is_some());
    let rows = list_enrolled_bans(&f.db, scope, 10).await.unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows.iter().filter(|row| row.active).count(), 1);
    assert_eq!(
        rows.iter()
            .find(|row| row.active)
            .unwrap()
            .reason
            .as_deref(),
        Some("fresh")
    );
}

#[tokio::test]
async fn fresh_ban_replaces_a_matching_active_row() {
    let f = Fixture::new();
    let scope = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    let first = record_enrolled_ban_if_absent(
        &f.db,
        Some(scope.clone()),
        EnrolledBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            moderator_id: Some(9),
            moderator_name: None,
            reason: "spam",
            occurred_at: None,
        },
        BanRecord::Fresh,
        None,
    )
    .await
    .unwrap();
    assert!(first.is_some());
    let replacement = record_enrolled_ban_if_absent(
        &f.db,
        Some(scope.clone()),
        EnrolledBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            moderator_id: Some(9),
            moderator_name: None,
            reason: "spam",
            occurred_at: None,
        },
        BanRecord::Fresh,
        None,
    )
    .await
    .unwrap();
    assert!(replacement.is_some());
    assert_ne!(replacement, first);
    let rows = list_enrolled_bans(&f.db, scope, 10).await.unwrap();
    let active: Vec<_> = rows.iter().filter(|row| row.active).collect();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].id, replacement.unwrap());
    assert_eq!(rows.iter().filter(|row| !row.active).count(), 1);
}

#[tokio::test]
async fn missed_unban_then_the_same_automod_reban_inserts_a_new_active_row() {
    let f = Fixture::new();
    let scope = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    let reason = "[automod:invite] posted a link";
    let first = record_enrolled_ban_if_absent(
        &f.db,
        Some(scope.clone()),
        EnrolledBanInput {
            user_id: 55,
            user_name: Some("member"),
            user_display_name: None,
            moderator_id: None,
            moderator_name: None,
            reason,
            occurred_at: None,
        },
        BanRecord::Fresh,
        None,
    )
    .await
    .unwrap();
    assert!(first.is_some());
    let replacement = record_enrolled_ban_if_absent(
        &f.db,
        Some(scope.clone()),
        EnrolledBanInput {
            user_id: 55,
            user_name: Some("member"),
            user_display_name: None,
            moderator_id: None,
            moderator_name: None,
            reason,
            occurred_at: None,
        },
        BanRecord::Fresh,
        None,
    )
    .await
    .unwrap();
    assert!(replacement.is_some());
    assert_ne!(replacement, first);
    let rows = list_enrolled_bans(&f.db, scope, 10).await.unwrap();
    let active: Vec<_> = rows.iter().filter(|row| row.active).collect();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].id, replacement.unwrap());
    assert_eq!(active[0].reason.as_deref(), Some(reason));
    assert_eq!(active[0].moderator_id, None);
    assert_eq!(rows.iter().filter(|row| !row.active).count(), 1);
}

#[tokio::test]
async fn unban_then_reban_with_the_same_reason_and_moderator_inserts() {
    let f = Fixture::new();
    let scope = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    let first = record_enrolled_ban_if_absent(
        &f.db,
        Some(scope.clone()),
        EnrolledBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            moderator_id: Some(9),
            moderator_name: None,
            reason: "spam",
            occurred_at: None,
        },
        BanRecord::Fresh,
        None,
    )
    .await
    .unwrap();
    assert!(first.is_some());
    mark_enrolled_unbanned(&f.db, Some(scope.clone()), 55)
        .await
        .unwrap();
    let again = record_enrolled_ban_if_absent(
        &f.db,
        Some(scope.clone()),
        EnrolledBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            moderator_id: Some(9),
            moderator_name: None,
            reason: "spam",
            occurred_at: None,
        },
        BanRecord::Fresh,
        None,
    )
    .await
    .unwrap();
    assert!(again.is_some());
    assert_ne!(again, first);
    let rows = list_enrolled_bans(&f.db, scope, 10).await.unwrap();
    let active: Vec<_> = rows.iter().filter(|row| row.active).collect();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].id, again.unwrap());
    assert_eq!(active[0].reason.as_deref(), Some("spam"));
    assert_eq!(active[0].moderator_id, Some(9));
}

#[tokio::test]
async fn retry_of_the_same_ban_dispatch_inserts_once() {
    let f = Fixture::new();
    let scope = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    let first = record_enrolled_ban_if_absent(
        &f.db,
        Some(scope.clone()),
        EnrolledBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            moderator_id: Some(9),
            moderator_name: None,
            reason: "spam",
            occurred_at: None,
        },
        BanRecord::Retry,
        None,
    )
    .await
    .unwrap();
    let again = record_enrolled_ban_if_absent(
        &f.db,
        Some(scope.clone()),
        EnrolledBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            moderator_id: Some(9),
            moderator_name: None,
            reason: "spam",
            occurred_at: None,
        },
        BanRecord::Retry,
        None,
    )
    .await
    .unwrap();
    assert!(first.is_some());
    assert_eq!(again, None);
    assert_eq!(
        list_enrolled_bans(&f.db, scope, 10)
            .await
            .unwrap()
            .iter()
            .filter(|row| row.active)
            .count(),
        1
    );
}

fn member_ban_events(rows: &[EventRow]) -> usize {
    rows.iter()
        .filter(|row| row.event_type == "member_ban")
        .count()
}

#[tokio::test]
async fn manual_discord_ban_is_recorded_once() {
    let f = Fixture::new();
    let scope = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    let recorded = record_gateway_ban(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: Some("member"),
            user_display_name: Some("Member"),
            occurred_at: Some("2024-04-04T00:00:00+00:00"),
            owned_by_bot: false,
            operation_id: None,
            member_was_banned: true,
        },
    )
    .await
    .unwrap();
    let GatewayBanWrite::Recorded { row_id } = recorded else {
        panic!("a manual ban must insert, got {recorded:?}");
    };
    let again = record_gateway_ban(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: Some("member"),
            user_display_name: Some("Member"),
            occurred_at: Some("2024-04-04T00:00:01+00:00"),
            owned_by_bot: false,
            operation_id: None,
            member_was_banned: true,
        },
    )
    .await
    .unwrap();
    assert_eq!(again, GatewayBanWrite::Existing { row_id });
    let rows = list_enrolled_bans(&f.db, scope.clone(), 10).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert!(rows[0].active);
    assert_eq!(rows[0].id, row_id);
    assert_eq!(rows[0].moderator_id, None);
    assert_eq!(rows[0].reason.as_deref(), Some(GATEWAY_BAN_REASON));
    let events = query_enrolled_events(&f.db, scope.clone(), Some("member_ban"), Some(55), 50)
        .await
        .unwrap();
    assert_eq!(member_ban_events(&events), 1);
    let stats = enrolled_guild_stats(&f.db, scope).await.unwrap();
    assert_eq!((stats.bans, stats.events), (1, 1));
}

#[tokio::test]
async fn duplicate_gateway_ban_events_leave_one_row() {
    let f = Fixture::new();
    let scope = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    let first = record_gateway_ban(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            occurred_at: None,
            owned_by_bot: false,
            operation_id: None,
            member_was_banned: true,
        },
    )
    .await
    .unwrap();
    let second = record_gateway_ban(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            occurred_at: None,
            owned_by_bot: false,
            operation_id: None,
            member_was_banned: true,
        },
    )
    .await
    .unwrap();
    let GatewayBanWrite::Recorded { row_id } = first else {
        panic!("first delivery must insert, got {first:?}");
    };
    assert_eq!(second, GatewayBanWrite::Existing { row_id });
    assert_eq!(
        list_enrolled_bans(&f.db, scope.clone(), 10)
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        member_ban_events(
            &query_enrolled_events(&f.db, scope, Some("member_ban"), None, 50)
                .await
                .unwrap()
        ),
        1
    );
}

#[tokio::test]
async fn bot_ban_is_not_recorded_again_when_the_gateway_echo_arrives() {
    let f = Fixture::new();
    let scope = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    let inserted = record_enrolled_ban_if_absent(
        &f.db,
        Some(scope.clone()),
        EnrolledBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            moderator_id: Some(9),
            moderator_name: Some("bot"),
            reason: "spam",
            occurred_at: Some("2024-04-04T00:00:00+00:00"),
        },
        BanRecord::Fresh,
        None,
    )
    .await
    .unwrap();
    assert!(inserted.is_some());
    let echo = record_gateway_ban(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: Some("member"),
            user_display_name: None,
            occurred_at: Some("2024-04-04T00:00:01+00:00"),
            owned_by_bot: false,
            operation_id: None,
            member_was_banned: true,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        echo,
        GatewayBanWrite::Existing {
            row_id: inserted.unwrap()
        }
    );
    let rows = list_enrolled_bans(&f.db, scope.clone(), 10).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].reason.as_deref(), Some("spam"));
    assert_eq!(rows[0].moderator_id, Some(9));
    assert_eq!(rows[0].moderator_name.as_deref(), Some("bot"));
    assert_eq!(
        member_ban_events(
            &query_enrolled_events(&f.db, scope, Some("member_ban"), None, 50)
                .await
                .unwrap()
        ),
        0
    );
}

#[tokio::test]
async fn gateway_echo_before_the_command_still_leaves_the_bot_row() {
    let f = Fixture::new();
    let scope = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    let recovered = record_gateway_ban(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            occurred_at: None,
            owned_by_bot: true,
            operation_id: Some("attempt-same"),
            member_was_banned: true,
        },
    )
    .await
    .unwrap();
    let GatewayBanWrite::OwnedByBot { row_id } = recovered else {
        panic!("a bot echo with no row must store the mirror, got {recovered:?}");
    };
    assert_eq!(
        list_enrolled_bans(&f.db, scope.clone(), 10)
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        member_ban_events(
            &query_enrolled_events(&f.db, scope.clone(), Some("member_ban"), None, 50)
                .await
                .unwrap()
        ),
        0
    );
    let inserted = record_enrolled_ban_if_absent(
        &f.db,
        Some(scope.clone()),
        EnrolledBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            moderator_id: Some(9),
            moderator_name: None,
            reason: "spam",
            occurred_at: None,
        },
        BanRecord::Fresh,
        Some("attempt-same"),
    )
    .await
    .unwrap();
    assert_eq!(inserted, Some(row_id));
    let echo = record_gateway_ban(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            occurred_at: None,
            owned_by_bot: false,
            operation_id: None,
            member_was_banned: true,
        },
    )
    .await
    .unwrap();
    assert_eq!(echo, GatewayBanWrite::Existing { row_id });
    let rows = list_enrolled_bans(&f.db, scope.clone(), 10).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].reason.as_deref(), Some("spam"));
    assert_eq!(rows[0].moderator_id, Some(9));
    assert_eq!(
        member_ban_events(
            &query_enrolled_events(&f.db, scope, Some("member_ban"), None, 50)
                .await
                .unwrap()
        ),
        0
    );
}

#[tokio::test]
async fn manual_reban_after_unban_inserts_a_new_row() {
    let f = Fixture::new();
    let scope = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    let first = record_gateway_ban(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            occurred_at: None,
            owned_by_bot: false,
            operation_id: None,
            member_was_banned: true,
        },
    )
    .await
    .unwrap();
    mark_enrolled_unbanned(&f.db, Some(scope.clone()), 55)
        .await
        .unwrap();
    let second = record_gateway_ban(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            occurred_at: None,
            owned_by_bot: false,
            operation_id: None,
            member_was_banned: true,
        },
    )
    .await
    .unwrap();
    let GatewayBanWrite::Recorded { row_id: first_id } = first else {
        panic!("first ban must insert, got {first:?}");
    };
    let GatewayBanWrite::Recorded { row_id: second_id } = second else {
        panic!("reban must insert, got {second:?}");
    };
    assert_ne!(first_id, second_id);
    let rows = list_enrolled_bans(&f.db, scope.clone(), 10).await.unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows.iter().filter(|row| row.active).count(), 1);
    assert_eq!(
        member_ban_events(
            &query_enrolled_events(&f.db, scope, Some("member_ban"), None, 50)
                .await
                .unwrap()
        ),
        2
    );
}

#[tokio::test]
async fn database_guard_rejects_a_second_active_ban_row() {
    let f = Fixture::new();
    let scope = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    record_gateway_ban(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            occurred_at: None,
            owned_by_bot: false,
            operation_id: None,
            member_was_banned: true,
        },
    )
    .await
    .unwrap();
    let error = record_enrolled_ban_with_identity(
        &f.db,
        Some(scope.clone()),
        EnrolledBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            moderator_id: None,
            moderator_name: None,
            reason: "second active",
            occurred_at: None,
        },
    )
    .await
    .unwrap_err();
    let text = format!("{error:#}");
    assert!(
        text.contains("UNIQUE constraint failed") || text.contains("idx_bans_one_active"),
        "{text}"
    );
    let rows = list_enrolled_bans(&f.db, scope, 10).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert!(rows[0].active);
    assert_eq!(rows[0].reason.as_deref(), Some(GATEWAY_BAN_REASON));
}

#[tokio::test]
async fn uncertain_bot_ban_echo_inserts_one_active_row() {
    // An uncertain Discord result keeps the bot's suppression and does not
    // insert from the command. The echo is still the bot's, and it is the
    // only chance to store the ban Discord already applied.
    let f = Fixture::new();
    let scope = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    let write = record_gateway_ban(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: Some("member"),
            user_display_name: None,
            occurred_at: Some("2024-04-04T00:00:00+00:00"),
            owned_by_bot: true,
            operation_id: None,
            member_was_banned: true,
        },
    )
    .await
    .unwrap();
    let GatewayBanWrite::OwnedByBot { row_id } = write else {
        panic!("uncertain echo must store the missing row, got {write:?}");
    };
    let again = record_gateway_ban(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            occurred_at: None,
            owned_by_bot: true,
            operation_id: None,
            member_was_banned: true,
        },
    )
    .await
    .unwrap();
    assert_eq!(again, GatewayBanWrite::Existing { row_id });
    let rows = list_enrolled_bans(&f.db, scope.clone(), 10).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert!(rows[0].active);
    assert_eq!(rows[0].id, row_id);
    assert_eq!(rows[0].moderator_id, None);
    assert_eq!(rows[0].reason.as_deref(), Some(GATEWAY_BAN_REASON));
    assert_eq!(
        member_ban_events(
            &query_enrolled_events(&f.db, scope.clone(), Some("member_ban"), None, 50)
                .await
                .unwrap()
        ),
        0
    );
    assert_eq!(enrolled_guild_stats(&f.db, scope).await.unwrap().bans, 1);
}

#[tokio::test]
async fn failed_bot_mirror_echo_inserts_one_active_row() {
    // Discord accepted the ban, but the command's mirror write did not commit.
    // The owned echo stores the one active row and does not add a member_ban
    // event. A later command write fills that same row instead of adding one.
    let f = Fixture::new();
    let scope = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    let write = record_gateway_ban(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: Some("member"),
            user_display_name: None,
            occurred_at: None,
            owned_by_bot: true,
            operation_id: Some("attempt-same"),
            member_was_banned: true,
        },
    )
    .await
    .unwrap();
    let GatewayBanWrite::OwnedByBot { row_id } = write else {
        panic!("echo after a failed mirror must store the row, got {write:?}");
    };
    let rows = list_enrolled_bans(&f.db, scope.clone(), 10).await.unwrap();
    assert_eq!(rows.iter().filter(|row| row.active).count(), 1);
    assert_eq!(
        member_ban_events(
            &query_enrolled_events(&f.db, scope.clone(), Some("member_ban"), None, 50)
                .await
                .unwrap()
        ),
        0
    );
    let filled = record_enrolled_ban_if_absent(
        &f.db,
        Some(scope.clone()),
        EnrolledBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            moderator_id: Some(9),
            moderator_name: Some("bot"),
            reason: "spam",
            occurred_at: None,
        },
        BanRecord::Retry,
        Some("attempt-same"),
    )
    .await
    .unwrap();
    assert_eq!(filled, Some(row_id));
    let again = record_enrolled_ban_if_absent(
        &f.db,
        Some(scope.clone()),
        EnrolledBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            moderator_id: Some(9),
            moderator_name: Some("bot"),
            reason: "spam",
            occurred_at: None,
        },
        BanRecord::Retry,
        Some("attempt-same"),
    )
    .await
    .unwrap();
    assert_eq!(again, None);
    let rows = list_enrolled_bans(&f.db, scope.clone(), 10).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert!(rows[0].active);
    assert_eq!(rows[0].id, row_id);
    assert_eq!(rows[0].reason.as_deref(), Some("spam"));
    assert_eq!(rows[0].moderator_id, Some(9));
    assert_eq!(rows[0].moderator_name.as_deref(), Some("bot"));
    assert_eq!(rows[0].user_name.as_deref(), Some("member"));
    let echo = record_gateway_ban(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            occurred_at: None,
            owned_by_bot: true,
            operation_id: None,
            member_was_banned: true,
        },
    )
    .await
    .unwrap();
    assert_eq!(echo, GatewayBanWrite::Existing { row_id });
    assert_eq!(
        member_ban_events(
            &query_enrolled_events(&f.db, scope, Some("member_ban"), None, 50)
                .await
                .unwrap()
        ),
        0
    );
}

#[tokio::test]
async fn fresh_bot_ban_ends_an_older_manual_row() {
    let f = Fixture::new();
    let scope = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    let created = "2024-01-01T00:00:00+00:00";
    let manual = record_gateway_ban(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: Some("member"),
            user_display_name: None,
            occurred_at: Some(created),
            owned_by_bot: false,
            operation_id: None,
            member_was_banned: true,
        },
    )
    .await
    .unwrap();
    let GatewayBanWrite::Recorded { row_id: old_id } = manual else {
        panic!("manual ban must insert, got {manual:?}");
    };
    let inserted = record_enrolled_ban_if_absent(
        &f.db,
        Some(scope.clone()),
        EnrolledBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            moderator_id: Some(9),
            moderator_name: Some("bot"),
            reason: "spam",
            occurred_at: Some("2024-06-01T00:00:00+00:00"),
        },
        BanRecord::Fresh,
        Some("bot-attempt-new"),
    )
    .await
    .unwrap();
    let new_id = inserted.expect("a new ban inserts its own row");
    assert_ne!(new_id, old_id);
    let rows = list_enrolled_bans(&f.db, scope.clone(), 10).await.unwrap();
    assert_eq!(rows.len(), 2);
    let active: Vec<_> = rows.iter().filter(|row| row.active).collect();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].id, new_id);
    assert_eq!(active[0].moderator_id, Some(9));
    assert_eq!(active[0].reason.as_deref(), Some("spam"));
    let ended = rows.iter().find(|row| row.id == old_id).unwrap();
    assert!(!ended.active);
    assert_eq!(ended.created_at, created);
    assert_eq!(ended.moderator_id, None);
    assert_eq!(ended.reason.as_deref(), Some(GATEWAY_BAN_REASON));
    assert_eq!(
        member_ban_events(
            &query_enrolled_events(&f.db, scope, Some("member_ban"), None, 50)
                .await
                .unwrap()
        ),
        1
    );
}

#[tokio::test]
async fn fresh_bot_ban_ends_an_older_uncertain_echo_row() {
    let f = Fixture::new();
    let scope = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    let created = "2024-02-02T00:00:00+00:00";
    let echo = record_gateway_ban(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: Some("member"),
            user_display_name: None,
            occurred_at: Some(created),
            owned_by_bot: true,
            operation_id: Some("echo-attempt-old"),
            member_was_banned: true,
        },
    )
    .await
    .unwrap();
    let GatewayBanWrite::OwnedByBot { row_id: old_id } = echo else {
        panic!("uncertain echo must store its own row, got {echo:?}");
    };
    let inserted = record_enrolled_ban_if_absent(
        &f.db,
        Some(scope.clone()),
        EnrolledBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            moderator_id: Some(9),
            moderator_name: Some("bot"),
            reason: "raid",
            occurred_at: Some("2024-06-02T00:00:00+00:00"),
        },
        BanRecord::Fresh,
        Some("bot-attempt-new"),
    )
    .await
    .unwrap();
    let new_id = inserted.expect("a distinct ban inserts its own row");
    assert_ne!(new_id, old_id);
    let rows = list_enrolled_bans(&f.db, scope.clone(), 10).await.unwrap();
    assert_eq!(rows.len(), 2);
    let active: Vec<_> = rows.iter().filter(|row| row.active).collect();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].id, new_id);
    assert_eq!(active[0].moderator_id, Some(9));
    assert_eq!(active[0].reason.as_deref(), Some("raid"));
    let ended = rows.iter().find(|row| row.id == old_id).unwrap();
    assert!(!ended.active);
    assert_eq!(ended.created_at, created);
    assert_eq!(ended.moderator_id, None);
    assert_eq!(ended.reason.as_deref(), Some(GATEWAY_BAN_REASON));
    assert_eq!(
        member_ban_events(
            &query_enrolled_events(&f.db, scope, Some("member_ban"), None, 50)
                .await
                .unwrap()
        ),
        0
    );
}

#[tokio::test]
async fn same_attempt_echo_then_command_keeps_one_bot_row() {
    let f = Fixture::new();
    let scope = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    let echo = record_gateway_ban(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: Some("member"),
            user_display_name: None,
            occurred_at: None,
            owned_by_bot: true,
            operation_id: Some("bot-attempt-same"),
            member_was_banned: true,
        },
    )
    .await
    .unwrap();
    let GatewayBanWrite::OwnedByBot { row_id } = echo else {
        panic!("the echo must store the attempt, got {echo:?}");
    };
    let filled = record_enrolled_ban_if_absent(
        &f.db,
        Some(scope.clone()),
        EnrolledBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            moderator_id: Some(9),
            moderator_name: Some("bot"),
            reason: "spam",
            occurred_at: None,
        },
        BanRecord::Fresh,
        Some("bot-attempt-same"),
    )
    .await
    .unwrap();
    assert_eq!(filled, Some(row_id));
    let rows = list_enrolled_bans(&f.db, scope.clone(), 10).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert!(rows[0].active);
    assert_eq!(rows[0].id, row_id);
    assert_eq!(rows[0].moderator_id, Some(9));
    assert_eq!(rows[0].moderator_name.as_deref(), Some("bot"));
    assert_eq!(rows[0].reason.as_deref(), Some("spam"));
    assert_eq!(rows[0].user_name.as_deref(), Some("member"));
    assert_eq!(
        member_ban_events(
            &query_enrolled_events(&f.db, scope, Some("member_ban"), None, 50)
                .await
                .unwrap()
        ),
        0
    );
}

#[tokio::test]
async fn id_less_redelivery_after_audit_reconciliation_preserves_original_ban() {
    for attributed in [false, true] {
        let f = Fixture::new();
        let scope = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
        let first = record_gateway_ban(
            &f.db,
            Some(scope.clone()),
            GatewayBanInput {
                user_id: 55,
                user_name: None,
                user_display_name: None,
                occurred_at: Some("2024-03-01T00:00:00Z"),
                owned_by_bot: false,
                operation_id: None,
                member_was_banned: false,
            },
        )
        .await
        .unwrap();
        let GatewayBanWrite::Recorded { row_id } = first else {
            panic!("first ban must insert, got {first:?}");
        };
        assert!(
            reconcile_gateway_manual_ban_audit_entry(
                &f.db,
                Some(scope.clone()),
                10,
                55,
                1_212_912_186_163_200_001,
            )
            .await
            .unwrap()
        );
        if attributed {
            attribute_enrolled_ban(
                &f.db,
                Some(scope.clone()),
                row_id,
                55,
                77,
                Some("moderator"),
                "manual ban",
            )
            .await
            .unwrap();
        }
        let redelivery = record_gateway_ban(
            &f.db,
            Some(scope.clone()),
            GatewayBanInput {
                user_id: 55,
                user_name: None,
                user_display_name: None,
                occurred_at: Some("2024-03-01T00:00:01Z"),
                owned_by_bot: false,
                operation_id: None,
                member_was_banned: true,
            },
        )
        .await
        .unwrap();
        assert_eq!(redelivery, GatewayBanWrite::Existing { row_id });
        let rows = list_enrolled_bans(&f.db, scope.clone(), 10).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, row_id);
        assert!(rows[0].active);
        let events = query_enrolled_events(&f.db, scope.clone(), Some("member_ban"), Some(55), 50)
            .await
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(
            event_audit_id(&events[0]),
            Some("1212912186163200001".into())
        );

        mark_enrolled_unbanned(&f.db, Some(scope.clone()), 55)
            .await
            .unwrap();
        let reban = record_gateway_ban(
            &f.db,
            Some(scope.clone()),
            GatewayBanInput {
                user_id: 55,
                user_name: None,
                user_display_name: None,
                occurred_at: Some("2024-03-01T00:00:02Z"),
                owned_by_bot: false,
                operation_id: None,
                member_was_banned: false,
            },
        )
        .await
        .unwrap();
        let GatewayBanWrite::Recorded { row_id: new_id } = reban else {
            panic!("reban after unban must insert, got {reban:?}");
        };
        assert_ne!(new_id, row_id);
        let rows = list_enrolled_bans(&f.db, scope.clone(), 10).await.unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows.iter().filter(|row| row.active).count(), 1);
        assert_eq!(rows.iter().find(|row| row.active).unwrap().id, new_id);
        assert_eq!(
            query_enrolled_events(&f.db, scope, Some("member_ban"), Some(55), 50)
                .await
                .unwrap()
                .len(),
            2
        );
    }
}

#[tokio::test]
async fn attributed_manual_gateway_redelivery_stays_idempotent() {
    let f = Fixture::new();
    let scope = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    let first = record_gateway_ban_with_audit(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: Some("member"),
            user_display_name: None,
            occurred_at: Some("2024-01-01T00:00:00+00:00"),
            owned_by_bot: false,
            operation_id: None,
            member_was_banned: true,
        },
        Some(3_001),
    )
    .await
    .unwrap();
    let GatewayBanWrite::Recorded { row_id } = first else {
        panic!("first manual ban must insert, got {first:?}");
    };
    attribute_enrolled_ban(
        &f.db,
        Some(scope.clone()),
        row_id,
        55,
        77,
        Some("mod-one"),
        "first reason",
    )
    .await
    .unwrap();
    let again = record_gateway_ban_with_audit(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: Some("member"),
            user_display_name: None,
            occurred_at: Some("2024-01-01T00:00:02+00:00"),
            owned_by_bot: false,
            operation_id: None,
            member_was_banned: true,
        },
        Some(3_001),
    )
    .await
    .unwrap();
    assert_eq!(again, GatewayBanWrite::Existing { row_id });
    assert_eq!(
        member_ban_events(
            &query_enrolled_events(&f.db, scope.clone(), Some("member_ban"), Some(55), 50)
                .await
                .unwrap()
        ),
        1
    );
    let rows = list_enrolled_bans(&f.db, scope, 10).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert!(rows[0].active);
    assert_eq!(rows[0].moderator_id, Some(77));
    assert_eq!(rows[0].reason.as_deref(), Some("first reason"));
}

#[tokio::test]
async fn stale_attributed_manual_mirror_after_unban_records_a_distinct_gateway_ban() {
    let f = Fixture::new();
    let scope = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    let first = record_gateway_ban(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: Some("member"),
            user_display_name: None,
            occurred_at: Some("2024-01-01T00:00:00+00:00"),
            owned_by_bot: false,
            operation_id: None,
            member_was_banned: true,
        },
    )
    .await
    .unwrap();
    let GatewayBanWrite::Recorded { row_id: old_id } = first else {
        panic!("first manual ban must insert, got {first:?}");
    };
    attribute_enrolled_ban(
        &f.db,
        Some(scope.clone()),
        old_id,
        55,
        77,
        Some("mod-one"),
        "first reason",
    )
    .await
    .unwrap();
    f.db.with_conn(|conn| {
        let mut tx = conn.transaction_primary_write()?;
        tx.ensure_mutation_receipt()?;
        tx.execute_bounded(
            "INSERT INTO events (guild_id, event_type, user_id, data, created_at)
                 VALUES (?1, 'member_unban', ?2, '{}', ?3)",
            params![10_i64, 55_i64, "2024-05-01T00:00:00+00:00"],
            64 * 1024 * 1024,
        )?;
        tx.commit()?;
        Ok(())
    })
    .await
    .unwrap();
    let replacement = record_gateway_ban(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: Some("member"),
            user_display_name: None,
            occurred_at: Some("2024-06-01T00:00:00+00:00"),
            owned_by_bot: false,
            operation_id: None,
            member_was_banned: true,
        },
    )
    .await
    .unwrap();
    let GatewayBanWrite::Recorded { row_id: new_id } = replacement else {
        panic!("a distinct manual ban must insert, got {replacement:?}");
    };
    assert_ne!(new_id, old_id);
    assert_eq!(
        member_ban_events(
            &query_enrolled_events(&f.db, scope.clone(), Some("member_ban"), Some(55), 50)
                .await
                .unwrap()
        ),
        2
    );

    record_enrolled_ban(&f.db, Some(scope.clone()), 56, None, "other member")
        .await
        .unwrap();
    for sort in [
        BanListSort::Subject,
        BanListSort::Id,
        BanListSort::Actor,
        BanListSort::Reason,
        BanListSort::Date,
        BanListSort::Status,
    ] {
        // The replacement sorts first by moderator because it has none.
        // Both subject names and IDs tie, so the row ID orders those sorts.
        let ascending = if sort == BanListSort::Actor {
            [new_id, old_id]
        } else {
            [old_id, new_id]
        };
        for descending in [false, true] {
            let mut expected = ascending;
            if descending {
                expected.reverse();
            }
            let mut after = None;
            for (index, id) in expected.into_iter().enumerate() {
                // Exercise both an omitted total and the full filtered total on the last page.
                let skip_metadata = index != 0 && descending;
                let page = page_enrolled_bans(
                    &f.db,
                    scope.clone(),
                    BanListRequest {
                        filters: BanListFilters {
                            subject: Some(BanListSubject::Id(55)),
                            ..Default::default()
                        },
                        sort,
                        descending,
                        after,
                        limit: 1,
                        skip_metadata,
                    },
                )
                .await
                .unwrap();
                assert_eq!(page.rows.len(), 1);
                assert_eq!(
                    (page.rows[0].id, page.rows[0].active),
                    (id, id == new_id),
                    "{sort:?} descending={descending}"
                );
                assert_eq!(page.total, (!skip_metadata).then_some(2));
                after = page.next;
                assert_eq!(after.is_some(), index == 0);
            }
        }
    }
}

#[tokio::test]
async fn stale_bot_owned_mirror_manual_reban_records_a_new_row() {
    let f = Fixture::new();
    let scope = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    let stale = record_gateway_ban(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            occurred_at: Some("2024-01-01T00:00:00+00:00"),
            owned_by_bot: true,
            operation_id: Some("bot-attempt-old"),
            member_was_banned: true,
        },
    )
    .await
    .unwrap();
    let GatewayBanWrite::OwnedByBot { row_id: stale_id } = stale else {
        panic!("bot echo must store the mirror, got {stale:?}");
    };
    let manual = record_gateway_ban(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: Some("member"),
            user_display_name: None,
            occurred_at: Some("2024-06-01T00:00:00+00:00"),
            owned_by_bot: false,
            operation_id: None,
            member_was_banned: true,
        },
    )
    .await
    .unwrap();
    let GatewayBanWrite::Recorded { row_id: new_id } = manual else {
        panic!("manual reban must insert, got {manual:?}");
    };
    assert_ne!(new_id, stale_id);
    assert_eq!(
        member_ban_events(
            &query_enrolled_events(&f.db, scope.clone(), Some("member_ban"), Some(55), 50)
                .await
                .unwrap()
        ),
        1
    );
    let rows = list_enrolled_bans(&f.db, scope, 10).await.unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows.iter().filter(|row| row.active).count(), 1);
    assert_eq!(rows.iter().find(|row| row.active).unwrap().id, new_id);
}

#[tokio::test]
async fn bot_echo_with_a_different_operation_id_keeps_an_attributed_manual_mirror() {
    let f = Fixture::new();
    let scope = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    let manual = record_gateway_ban(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            occurred_at: Some("2024-01-01T00:00:00+00:00"),
            owned_by_bot: false,
            operation_id: None,
            member_was_banned: true,
        },
    )
    .await
    .unwrap();
    let GatewayBanWrite::Recorded { row_id: manual_id } = manual else {
        panic!("manual ban must insert, got {manual:?}");
    };
    attribute_enrolled_ban(
        &f.db,
        Some(scope.clone()),
        manual_id,
        55,
        77,
        Some("mod"),
        "manual reason",
    )
    .await
    .unwrap();
    let echo = record_gateway_ban(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            occurred_at: Some("2024-06-01T00:00:00+00:00"),
            owned_by_bot: true,
            operation_id: Some("bot-attempt-new"),
            member_was_banned: true,
        },
    )
    .await
    .unwrap();
    assert_eq!(echo, GatewayBanWrite::Existing { row_id: manual_id });
    assert_eq!(
        member_ban_events(
            &query_enrolled_events(&f.db, scope, Some("member_ban"), Some(55), 50)
                .await
                .unwrap()
        ),
        1
    );
}

#[tokio::test]
async fn observed_unban_after_placeholder_allows_a_new_manual_gateway_ban() {
    let f = Fixture::new();
    let scope = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    let first = record_gateway_ban(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            occurred_at: Some("2024-02-01T00:00:00+00:00"),
            owned_by_bot: false,
            operation_id: None,
            member_was_banned: true,
        },
    )
    .await
    .unwrap();
    let GatewayBanWrite::Recorded { row_id: old_id } = first else {
        panic!("first manual ban must insert, got {first:?}");
    };
    f.db.with_conn(|conn| {
        let mut tx = conn.transaction_primary_write()?;
        tx.ensure_mutation_receipt()?;
        tx.execute_bounded(
            "INSERT INTO events (guild_id, event_type, user_id, data, created_at)
                 VALUES (?1, 'member_unban', ?2, '{}', ?3)",
            params![10_i64, 55_i64, "2024-05-01T00:00:00+00:00"],
            64 * 1024 * 1024,
        )?;
        tx.commit()?;
        Ok(())
    })
    .await
    .unwrap();
    let replacement = record_gateway_ban(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            occurred_at: Some("2024-06-01T00:00:00+00:00"),
            owned_by_bot: false,
            operation_id: None,
            member_was_banned: true,
        },
    )
    .await
    .unwrap();
    let GatewayBanWrite::Recorded { row_id: new_id } = replacement else {
        panic!("unban-healed mirror must allow a new ban, got {replacement:?}");
    };
    assert_ne!(new_id, old_id);
    assert_eq!(
        member_ban_events(
            &query_enrolled_events(&f.db, scope, Some("member_ban"), Some(55), 50)
                .await
                .unwrap()
        ),
        2
    );
}

#[tokio::test]
async fn bot_owned_echo_keeps_the_same_attempt_and_replaces_a_stale_one() {
    let f = Fixture::new();
    let scope = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    let stale = record_gateway_ban(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            occurred_at: Some("2024-01-01T00:00:00+00:00"),
            owned_by_bot: true,
            operation_id: Some("old-attempt"),
            member_was_banned: true,
        },
    )
    .await
    .unwrap();
    let GatewayBanWrite::OwnedByBot { row_id: stale_id } = stale else {
        panic!("stale echo must store a row, got {stale:?}");
    };
    let same = record_gateway_ban(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            occurred_at: Some("2024-01-02T00:00:00+00:00"),
            owned_by_bot: true,
            operation_id: Some("old-attempt"),
            member_was_banned: true,
        },
    )
    .await
    .unwrap();
    assert_eq!(same, GatewayBanWrite::Existing { row_id: stale_id });
    let fresh = record_gateway_ban(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            occurred_at: Some("2024-06-01T00:00:00+00:00"),
            owned_by_bot: true,
            operation_id: Some("new-attempt"),
            member_was_banned: true,
        },
    )
    .await
    .unwrap();
    let GatewayBanWrite::OwnedByBot { row_id: new_id } = fresh else {
        panic!("a new bot attempt must store its own row, got {fresh:?}");
    };
    assert_ne!(new_id, stale_id);
    let rows = list_enrolled_bans(&f.db, scope, 10).await.unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows.iter().filter(|row| row.active).count(), 1);
    assert_eq!(rows.iter().find(|row| row.active).unwrap().id, new_id);
}

#[tokio::test]
async fn sequential_same_audit_redeliveries_with_false_precheck_keep_the_original_row() {
    let f = Fixture::new();
    let scope = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    let first = record_gateway_ban_with_audit(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            occurred_at: Some("2024-03-01T00:00:00+00:00"),
            owned_by_bot: false,
            operation_id: None,
            member_was_banned: false,
        },
        Some(4_001),
    )
    .await
    .unwrap();
    let GatewayBanWrite::Recorded { row_id } = first else {
        panic!("first delivery must insert, got {first:?}");
    };
    for at in ["2024-03-01T00:00:01+00:00", "2024-03-01T00:00:03+00:00"] {
        let again = record_gateway_ban_with_audit(
            &f.db,
            Some(scope.clone()),
            GatewayBanInput {
                user_id: 55,
                user_name: None,
                user_display_name: None,
                occurred_at: Some(at),
                owned_by_bot: false,
                operation_id: None,
                member_was_banned: false,
            },
            Some(4_001),
        )
        .await
        .unwrap();
        assert_eq!(again, GatewayBanWrite::Existing { row_id }, "{at}");
        assert_eq!(
            member_ban_events(
                &query_enrolled_events(&f.db, scope.clone(), Some("member_ban"), Some(55), 50)
                    .await
                    .unwrap()
            ),
            1,
            "{at}"
        );
    }
}

#[tokio::test]
async fn delayed_old_bot_echo_does_not_replace_a_newer_reban() {
    let f = Fixture::new();
    let scope = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    let old = record_gateway_ban(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            occurred_at: Some("2024-01-01T00:00:00+00:00"),
            owned_by_bot: true,
            operation_id: Some("old-attempt"),
            member_was_banned: true,
        },
    )
    .await
    .unwrap();
    let GatewayBanWrite::OwnedByBot { row_id: _ } = old else {
        panic!("old echo must store a row, got {old:?}");
    };
    mark_enrolled_unbanned(&f.db, Some(scope.clone()), 55)
        .await
        .unwrap();
    let newer = record_enrolled_ban_if_absent(
        &f.db,
        Some(scope.clone()),
        EnrolledBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            moderator_id: Some(9),
            moderator_name: Some("bot"),
            reason: "new bot reason",
            occurred_at: Some("2024-06-01T00:00:00+00:00"),
        },
        BanRecord::Fresh,
        Some("new-attempt"),
    )
    .await
    .unwrap();
    let new_id = newer.expect("fresh bot reban must insert");
    let resumed = record_gateway_ban(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            occurred_at: Some("2024-02-01T00:00:00+00:00"),
            owned_by_bot: true,
            operation_id: Some("old-attempt"),
            member_was_banned: true,
        },
    )
    .await
    .unwrap();
    assert_eq!(resumed, GatewayBanWrite::Existing { row_id: new_id });
    let rows = list_enrolled_bans(&f.db, scope, 10).await.unwrap();
    assert_eq!(rows.iter().filter(|row| row.active).count(), 1);
    let active = rows.iter().find(|row| row.active).unwrap();
    assert_eq!(active.id, new_id);
    assert_eq!(active.reason.as_deref(), Some("new bot reason"));
}

#[tokio::test]
async fn gateway_unban_event_allows_a_later_manual_ban() {
    let f = Fixture::new();
    let scope = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    let first = record_gateway_ban(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            occurred_at: Some("2024-01-01T00:00:00+00:00"),
            owned_by_bot: false,
            operation_id: None,
            member_was_banned: true,
        },
    )
    .await
    .unwrap();
    let GatewayBanWrite::Recorded { row_id: old_id } = first else {
        panic!("first manual ban must insert, got {first:?}");
    };
    attribute_enrolled_ban(
        &f.db,
        Some(scope.clone()),
        old_id,
        55,
        77,
        Some("mod"),
        "first reason",
    )
    .await
    .unwrap();
    mark_enrolled_unbanned(&f.db, Some(scope.clone()), 55)
        .await
        .unwrap();
    record_gateway_unban_event(
        &f.db,
        Some(scope.clone()),
        55,
        Some("2024-05-01T00:00:00+00:00"),
    )
    .await
    .unwrap();
    let replacement = record_gateway_ban(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            occurred_at: Some("2024-06-01T00:00:00+00:00"),
            owned_by_bot: false,
            operation_id: None,
            member_was_banned: true,
        },
    )
    .await
    .unwrap();
    let GatewayBanWrite::Recorded { row_id: new_id } = replacement else {
        panic!("later manual ban must insert, got {replacement:?}");
    };
    assert_ne!(new_id, old_id);
}

#[tokio::test]
async fn nullable_reason_active_mirror_is_handled() {
    let f = Fixture::new();
    let scope = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    let row_id =
        f.db.with_conn(|conn| {
            let mut tx = conn.transaction_primary_write()?;
            tx.ensure_mutation_receipt()?;
            tx.execute_bounded(
                "INSERT INTO bans (guild_id, user_id, moderator_id, reason, created_at, active)
             VALUES (?1, ?2, NULL, NULL, ?3, 1)",
                params![10_i64, 55_i64, "2024-01-01T00:00:00+00:00"],
                64 * 1024 * 1024,
            )?;
            let row_id = tx.last_insert_rowid();
            tx.commit()?;
            Ok(row_id)
        })
        .await
        .unwrap();
    let write = record_gateway_ban(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            occurred_at: Some("2024-06-01T00:00:00+00:00"),
            owned_by_bot: false,
            operation_id: None,
            member_was_banned: true,
        },
    )
    .await
    .unwrap();
    assert_eq!(write, GatewayBanWrite::Existing { row_id });
    let (bans, active, events) = f.db.with_conn(|conn| {
        conn.query_row(
            "SELECT COUNT(*), SUM(active),
                    (SELECT COUNT(*) FROM events WHERE guild_id=10 AND user_id=55 AND event_type='member_ban')
             FROM bans WHERE guild_id=10 AND user_id=55",
            (),
            |row| Ok((row.get::<i64>(0)?, row.get::<i64>(1)?, row.get::<i64>(2)?)),
        )
    }).await.unwrap();
    assert_eq!((bans, active, events), (1, 1, 0));
}

#[tokio::test]
async fn delayed_old_bot_echo_does_not_replace_a_newer_manual_gateway_ban() {
    let f = Fixture::new();
    let scope = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    let old = record_gateway_ban(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            occurred_at: Some("2024-01-01T00:00:00+00:00"),
            owned_by_bot: true,
            operation_id: Some("old-attempt"),
            member_was_banned: true,
        },
    )
    .await
    .unwrap();
    let GatewayBanWrite::OwnedByBot { row_id: _ } = old else {
        panic!("old echo must store a row, got {old:?}");
    };
    mark_enrolled_unbanned(&f.db, Some(scope.clone()), 55)
        .await
        .unwrap();
    let manual = record_gateway_ban(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: Some("member"),
            user_display_name: None,
            occurred_at: Some("2024-06-01T00:00:00+00:00"),
            owned_by_bot: false,
            operation_id: None,
            member_was_banned: true,
        },
    )
    .await
    .unwrap();
    let GatewayBanWrite::Recorded { row_id: manual_id } = manual else {
        panic!("manual ban must insert, got {manual:?}");
    };
    let resumed = record_gateway_ban(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            occurred_at: Some("2024-02-01T00:00:00+00:00"),
            owned_by_bot: true,
            operation_id: Some("old-attempt"),
            member_was_banned: true,
        },
    )
    .await
    .unwrap();
    assert_eq!(resumed, GatewayBanWrite::Existing { row_id: manual_id });
    let rows = list_enrolled_bans(&f.db, scope, 10).await.unwrap();
    assert_eq!(rows.iter().filter(|row| row.active).count(), 1);
    assert_eq!(rows.iter().find(|row| row.active).unwrap().id, manual_id);
}

#[tokio::test]
async fn delayed_old_bot_echo_does_not_replace_an_attributed_manual_gateway_ban() {
    let f = Fixture::new();
    let scope = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    let _old = record_gateway_ban(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            occurred_at: Some("2024-01-01T00:00:00+00:00"),
            owned_by_bot: true,
            operation_id: Some("old-attempt"),
            member_was_banned: true,
        },
    )
    .await
    .unwrap();
    mark_enrolled_unbanned(&f.db, Some(scope.clone()), 55)
        .await
        .unwrap();
    let manual = record_gateway_ban(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: Some("member"),
            user_display_name: None,
            occurred_at: Some("2024-06-01T00:00:00+00:00"),
            owned_by_bot: false,
            operation_id: None,
            member_was_banned: true,
        },
    )
    .await
    .unwrap();
    let GatewayBanWrite::Recorded { row_id: manual_id } = manual else {
        panic!("manual ban must insert, got {manual:?}");
    };
    attribute_enrolled_ban(
        &f.db,
        Some(scope.clone()),
        manual_id,
        55,
        77,
        Some("mod"),
        "manual reason",
    )
    .await
    .unwrap();
    let resumed = record_gateway_ban(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            occurred_at: Some("2024-02-01T00:00:00+00:00"),
            owned_by_bot: true,
            operation_id: Some("old-attempt"),
            member_was_banned: true,
        },
    )
    .await
    .unwrap();
    assert_eq!(resumed, GatewayBanWrite::Existing { row_id: manual_id });
}

#[tokio::test]
async fn known_audit_deliveries_preserve_history_and_the_active_ban_after_every_prefix() {
    const IDS: [Option<i64>; 3] = [Some(101), Some(9_007_199_254_740_993), None];
    let f = Fixture::new();
    let mut guild = 10;
    // Two distinct audit identities and an unban. Reusing an identity
    // leaves the current mirror alone, even after the original row closed.
    for times in [[30, 30, 30], [0, 30, 31], [0, 30, 45]] {
        for prechecks in [[false; 3], [false, true, true], [true; 3]] {
            for second in IDS {
                for third in IDS {
                    guild += 1;
                    let enrollment = enroll_guild(&f.db, guild, 100).await.unwrap().unwrap();
                    let mut seen = std::collections::BTreeMap::new();
                    let mut active = None;
                    let trace = [Some(101), second, third];
                    for ((audit, time), was_banned) in trace.into_iter().zip(times).zip(prechecks) {
                        if let Some(id) = audit {
                            let at = format!("2024-03-01T00:00:{time:02}+00:00");
                            let result = record_gateway_ban_with_audit(
                                &f.db,
                                Some(enrollment.clone()),
                                GatewayBanInput {
                                    user_id: 55,
                                    user_name: was_banned.then_some("member"),
                                    user_display_name: None,
                                    occurred_at: Some(&at),
                                    owned_by_bot: false,
                                    operation_id: None,
                                    member_was_banned: was_banned,
                                },
                                Some(id),
                            )
                            .await
                            .unwrap();
                            if let Some(&original) = seen.get(&id) {
                                assert_eq!(
                                    result,
                                    GatewayBanWrite::Existing {
                                        row_id: active.unwrap_or(original)
                                    },
                                    "{trace:?}"
                                );
                            } else {
                                let GatewayBanWrite::Recorded { row_id } = result else {
                                    panic!("new audit id {id} in {trace:?}: {result:?}");
                                };
                                assert!(!seen.values().any(|&previous| previous == row_id));
                                seen.insert(id, row_id);
                                active = Some(row_id);
                            }
                        } else {
                            mark_enrolled_unbanned(&f.db, Some(enrollment.clone()), 55)
                                .await
                                .unwrap();
                            active = None;
                        }
                        let rows = list_enrolled_bans(&f.db, enrollment.clone(), 10)
                            .await
                            .unwrap();
                        assert_eq!(rows.len(), seen.len());
                        assert_eq!(
                            rows.iter()
                                .filter(|r| r.active)
                                .map(|r| r.id)
                                .collect::<Vec<_>>(),
                            active.into_iter().collect::<Vec<_>>(),
                            "{trace:?}"
                        );
                        let events = query_enrolled_events(
                            &f.db,
                            enrollment.clone(),
                            Some("member_ban"),
                            Some(55),
                            50,
                        )
                        .await
                        .unwrap();
                        assert_eq!(events.len(), seen.len(), "{trace:?}");
                        let payloads: Vec<serde_json::Value> = events
                            .iter()
                            .map(|event| {
                                serde_json::from_str(event.data.as_deref().unwrap()).unwrap()
                            })
                            .collect();
                        for (id, row) in &seen {
                            let wire_id = if *id == 101 {
                                serde_json::json!(101)
                            } else {
                                serde_json::json!(id.to_string())
                            };
                            assert!(
                                payloads
                                    .iter()
                                    .any(|event| event["audit_entry_id"] == wire_id
                                        && event["ban_id"] == *row),
                                "{trace:?}: expected audit {id} for ban {row}"
                            );
                        }
                    }
                }
            }
        }
    }
}

#[tokio::test]
async fn late_manual_ban_audit_reconciles_onto_saved_row_before_next_ban() {
    let f = Fixture::new();
    let scope = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    let first = record_gateway_ban_with_audit(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: Some("member"),
            user_display_name: None,
            occurred_at: Some("2024-03-01T00:00:00+00:00"),
            owned_by_bot: false,
            operation_id: None,
            member_was_banned: false,
        },
        None,
    )
    .await
    .unwrap();
    let GatewayBanWrite::Recorded { row_id: first_id } = first else {
        panic!("first manual ban must insert, got {first:?}");
    };
    assert!(
        reconcile_gateway_manual_ban_audit_entry(
            &f.db,
            Some(scope.clone()),
            10,
            55,
            1_212_912_186_163_200_001
        )
        .await
        .unwrap()
    );
    mark_enrolled_unbanned(&f.db, Some(scope.clone()), 55)
        .await
        .unwrap();
    let second = record_gateway_ban_with_audit(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: Some("member"),
            user_display_name: None,
            occurred_at: Some("2024-03-01T00:00:30+00:00"),
            owned_by_bot: false,
            operation_id: None,
            member_was_banned: true,
        },
        None,
    )
    .await
    .unwrap();
    let GatewayBanWrite::Recorded { row_id: second_id } = second else {
        panic!("second manual ban must insert after late audit reconcile, got {second:?}");
    };
    assert_ne!(first_id, second_id);
    assert_eq!(
        member_ban_events(
            &query_enrolled_events(&f.db, scope.clone(), Some("member_ban"), Some(55), 50)
                .await
                .unwrap()
        ),
        2
    );
    let rows = list_enrolled_bans(&f.db, scope, 10).await.unwrap();
    assert_eq!(rows.iter().filter(|row| row.active).count(), 1);
    assert_eq!(rows.iter().find(|row| row.active).unwrap().id, second_id);
}

#[tokio::test]
async fn stale_queued_audit_id_does_not_attach_to_later_ban_within_sixty_seconds() {
    let f = Fixture::new();
    let scope = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    let first = record_gateway_ban_with_audit(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            occurred_at: Some("2024-03-01T00:00:00+00:00"),
            owned_by_bot: false,
            operation_id: None,
            member_was_banned: false,
        },
        None,
    )
    .await
    .unwrap();
    let GatewayBanWrite::Recorded { row_id: first_id } = first else {
        panic!("first manual ban must insert, got {first:?}");
    };
    assert!(
        reconcile_gateway_manual_ban_audit_entry(
            &f.db,
            Some(scope.clone()),
            10,
            55,
            1_212_912_186_163_200_002
        )
        .await
        .unwrap()
    );
    let second = record_gateway_ban_with_audit(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            occurred_at: Some("2024-03-01T00:00:30+00:00"),
            owned_by_bot: false,
            operation_id: None,
            member_was_banned: true,
        },
        Some(1_212_912_186_163_200_002),
    )
    .await
    .unwrap();
    assert_eq!(second, GatewayBanWrite::Existing { row_id: first_id });
}

#[tokio::test]
async fn sub_sixty_second_manual_reban_without_unban_records_distinct_gateway_ban() {
    let f = Fixture::new();
    let scope = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    let first = record_gateway_ban_with_audit(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: Some("member"),
            user_display_name: None,
            occurred_at: Some("2024-03-01T00:00:00+00:00"),
            owned_by_bot: false,
            operation_id: None,
            member_was_banned: false,
        },
        Some(20_001),
    )
    .await
    .unwrap();
    let GatewayBanWrite::Recorded { row_id: old_id } = first else {
        panic!("first manual ban must insert, got {first:?}");
    };
    attribute_enrolled_ban(
        &f.db,
        Some(scope.clone()),
        old_id,
        55,
        77,
        Some("mod"),
        "first reason",
    )
    .await
    .unwrap();
    let replacement = record_gateway_ban_with_audit(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: Some("member"),
            user_display_name: None,
            occurred_at: Some("2024-03-01T00:00:30+00:00"),
            owned_by_bot: false,
            operation_id: None,
            member_was_banned: false,
        },
        Some(20_002),
    )
    .await
    .unwrap();
    let GatewayBanWrite::Recorded { row_id: new_id } = replacement else {
        panic!("a distinct manual ban within 60s must insert, got {replacement:?}");
    };
    assert_ne!(new_id, old_id);
    assert_eq!(
        member_ban_events(
            &query_enrolled_events(&f.db, scope.clone(), Some("member_ban"), Some(55), 50)
                .await
                .unwrap()
        ),
        2
    );
    let rows = list_enrolled_bans(&f.db, scope, 10).await.unwrap();
    assert_eq!(rows.iter().filter(|row| row.active).count(), 1);
    assert_eq!(rows.iter().find(|row| row.active).unwrap().id, new_id);
}

#[tokio::test]
async fn id_less_delivery_after_stored_audit_id_can_replace_stale_mirror_beyond_window() {
    let f = Fixture::new();
    let scope = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    let stored_audit = 9007199254740993_i64;
    let first = record_gateway_ban_with_audit(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            occurred_at: Some("2024-03-01T00:00:00+00:00"),
            owned_by_bot: false,
            operation_id: None,
            member_was_banned: true,
        },
        Some(stored_audit),
    )
    .await
    .unwrap();
    let GatewayBanWrite::Recorded { row_id: old_id } = first else {
        panic!("first delivery must insert, got {first:?}");
    };
    let redelivery = record_gateway_ban_with_audit(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            occurred_at: Some("2024-03-01T00:00:30+00:00"),
            owned_by_bot: false,
            operation_id: None,
            member_was_banned: false,
        },
        None,
    )
    .await
    .unwrap();
    assert_eq!(redelivery, GatewayBanWrite::Existing { row_id: old_id });
    let replacement = record_gateway_ban_with_audit(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            occurred_at: Some("2024-03-01T00:01:01+00:00"),
            owned_by_bot: false,
            operation_id: None,
            member_was_banned: false,
        },
        None,
    )
    .await
    .unwrap();
    let GatewayBanWrite::Recorded { row_id: new_id } = replacement else {
        panic!(
            "late id-less delivery with false precheck must replace stale mirror, got {replacement:?}"
        );
    };
    assert_ne!(new_id, old_id);
    let rows = list_enrolled_bans(&f.db, scope, 10).await.unwrap();
    assert_eq!(rows.iter().filter(|row| row.active).count(), 1);
    assert_eq!(rows.iter().find(|row| row.active).unwrap().id, new_id);
}

#[tokio::test]
async fn stringified_snowflake_audit_entry_id_dedupes_redelivery() {
    let f = Fixture::new();
    let scope = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    let audit_entry_id = 9007199254740993_i64;
    let at = "2024-03-01T00:00:00+00:00";
    let first = record_gateway_ban_with_audit(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            occurred_at: Some(at),
            owned_by_bot: false,
            operation_id: None,
            member_was_banned: true,
        },
        Some(audit_entry_id),
    )
    .await
    .unwrap();
    let GatewayBanWrite::Recorded { row_id } = first else {
        panic!("first delivery must insert, got {first:?}");
    };
    let again = record_gateway_ban_with_audit(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            occurred_at: Some("2024-03-01T00:00:01+00:00"),
            owned_by_bot: false,
            operation_id: None,
            member_was_banned: true,
        },
        Some(audit_entry_id),
    )
    .await
    .unwrap();
    assert_eq!(again, GatewayBanWrite::Existing { row_id });
    assert_eq!(
        member_ban_events(
            &query_enrolled_events(&f.db, scope, Some("member_ban"), Some(55), 50)
                .await
                .unwrap()
        ),
        1
    );
}

#[tokio::test]
async fn concurrent_false_precheck_after_attribution_stays_idempotent() {
    let f = Fixture::new();
    let scope = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    let first = record_gateway_ban_with_audit(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            occurred_at: Some("2024-03-01T00:00:00+00:00"),
            owned_by_bot: false,
            operation_id: None,
            member_was_banned: false,
        },
        Some(4_301),
    )
    .await
    .unwrap();
    let GatewayBanWrite::Recorded { row_id } = first else {
        panic!("first delivery must insert, got {first:?}");
    };
    attribute_enrolled_ban(
        &f.db,
        Some(scope.clone()),
        row_id,
        55,
        77,
        Some("mod"),
        "reason",
    )
    .await
    .unwrap();
    let again = record_gateway_ban_with_audit(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            occurred_at: Some("2024-03-01T00:00:01+00:00"),
            owned_by_bot: false,
            operation_id: None,
            member_was_banned: false,
        },
        Some(4_301),
    )
    .await
    .unwrap();
    assert_eq!(again, GatewayBanWrite::Existing { row_id });
    assert_eq!(
        member_ban_events(
            &query_enrolled_events(&f.db, scope, Some("member_ban"), Some(55), 50)
                .await
                .unwrap()
        ),
        1
    );
}

#[tokio::test]
async fn attributed_missed_unban_stale_mirror_records_a_new_gateway_ban() {
    let f = Fixture::new();
    let scope = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    let first = record_gateway_ban(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: Some("member"),
            user_display_name: None,
            occurred_at: Some("2024-01-01T00:00:00+00:00"),
            owned_by_bot: false,
            operation_id: None,
            member_was_banned: true,
        },
    )
    .await
    .unwrap();
    let GatewayBanWrite::Recorded { row_id: old_id } = first else {
        panic!("first manual ban must insert, got {first:?}");
    };
    attribute_enrolled_ban(
        &f.db,
        Some(scope.clone()),
        old_id,
        55,
        77,
        Some("mod-one"),
        "first reason",
    )
    .await
    .unwrap();
    let replacement = record_gateway_ban(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: Some("member"),
            user_display_name: None,
            occurred_at: Some("2024-06-01T00:00:00+00:00"),
            owned_by_bot: false,
            operation_id: None,
            member_was_banned: true,
        },
    )
    .await
    .unwrap();
    let GatewayBanWrite::Recorded { row_id: new_id } = replacement else {
        panic!("missed-unban stale mirror must allow a new ban, got {replacement:?}");
    };
    assert_ne!(new_id, old_id);
    assert_eq!(
        member_ban_events(
            &query_enrolled_events(&f.db, scope.clone(), Some("member_ban"), Some(55), 50)
                .await
                .unwrap()
        ),
        2
    );
    let rows = list_enrolled_bans(&f.db, scope, 10).await.unwrap();
    assert_eq!(rows.iter().filter(|row| row.active).count(), 1);
    assert_eq!(rows.iter().find(|row| row.active).unwrap().id, new_id);
}

#[tokio::test]
async fn delayed_bot_echo_with_handler_timestamps_keeps_manual_gateway_ban() {
    let f = Fixture::new();
    let scope = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    let _stale = record_gateway_ban(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            occurred_at: Some("2024-01-01T00:00:00.000+00:00"),
            owned_by_bot: true,
            operation_id: Some("old-attempt"),
            member_was_banned: true,
        },
    )
    .await
    .unwrap();
    mark_enrolled_unbanned(&f.db, Some(scope.clone()), 55)
        .await
        .unwrap();
    let manual = record_gateway_ban(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: Some("member"),
            user_display_name: None,
            occurred_at: Some("2024-01-01T00:00:00.100+00:00"),
            owned_by_bot: false,
            operation_id: None,
            member_was_banned: true,
        },
    )
    .await
    .unwrap();
    let GatewayBanWrite::Recorded { row_id: manual_id } = manual else {
        panic!("manual ban must insert, got {manual:?}");
    };
    attribute_enrolled_ban(
        &f.db,
        Some(scope.clone()),
        manual_id,
        55,
        88,
        Some("mod"),
        "live reason",
    )
    .await
    .unwrap();
    // The old attempt reaches the handler after the manual ban.
    let resumed = record_gateway_ban(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            occurred_at: Some("2024-01-01T00:00:00.105+00:00"),
            owned_by_bot: true,
            operation_id: Some("old-attempt"),
            member_was_banned: true,
        },
    )
    .await
    .unwrap();
    assert_eq!(resumed, GatewayBanWrite::Existing { row_id: manual_id });
    let rows = list_enrolled_bans(&f.db, scope.clone(), 10).await.unwrap();
    let active = rows.iter().find(|row| row.active).unwrap();
    assert_eq!(active.id, manual_id);
    assert_eq!(active.moderator_id, Some(88));
    assert_eq!(active.reason.as_deref(), Some("live reason"));
    assert_eq!(
        member_ban_events(
            &query_enrolled_events(&f.db, scope, Some("member_ban"), Some(55), 50)
                .await
                .unwrap()
        ),
        1
    );
}

#[tokio::test]
async fn late_bot_echo_keeps_a_newer_finished_bot_owned_mirror() {
    let f = Fixture::new();
    let scope = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    let _old = record_gateway_ban(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            occurred_at: Some("2024-01-01T00:00:00+00:00"),
            owned_by_bot: true,
            operation_id: Some("old-attempt"),
            member_was_banned: true,
        },
    )
    .await
    .unwrap();
    mark_enrolled_unbanned(&f.db, Some(scope.clone()), 55)
        .await
        .unwrap();
    let newer = record_enrolled_ban_if_absent(
        &f.db,
        Some(scope.clone()),
        EnrolledBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            moderator_id: Some(9),
            moderator_name: Some("bot"),
            reason: "new bot reason",
            occurred_at: Some("2024-06-01T00:00:00+00:00"),
        },
        BanRecord::Fresh,
        Some("new-attempt"),
    )
    .await
    .unwrap();
    let new_id = newer.expect("fresh bot reban must insert");
    let resumed = record_gateway_ban(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            occurred_at: Some("2024-02-01T00:00:00+00:00"),
            owned_by_bot: true,
            operation_id: Some("old-attempt"),
            member_was_banned: true,
        },
    )
    .await
    .unwrap();
    assert_eq!(resumed, GatewayBanWrite::Existing { row_id: new_id });
    let rows = list_enrolled_bans(&f.db, scope, 10).await.unwrap();
    assert_eq!(rows.iter().filter(|row| row.active).count(), 1);
    assert_eq!(rows.iter().find(|row| row.active).unwrap().id, new_id);
}

#[tokio::test]
async fn manual_gateway_ban_does_not_replace_a_newer_bot_owned_mirror() {
    let f = Fixture::new();
    let scope = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    let bot = record_gateway_ban(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            occurred_at: Some("2024-06-01T00:00:00+00:00"),
            owned_by_bot: true,
            operation_id: Some("bot-attempt"),
            member_was_banned: true,
        },
    )
    .await
    .unwrap();
    let GatewayBanWrite::OwnedByBot { row_id: bot_id } = bot else {
        panic!("bot echo must store the mirror, got {bot:?}");
    };
    let manual = record_gateway_ban(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: Some("member"),
            user_display_name: None,
            occurred_at: Some("2024-01-01T00:00:00+00:00"),
            owned_by_bot: false,
            operation_id: None,
            member_was_banned: true,
        },
    )
    .await
    .unwrap();
    assert_eq!(manual, GatewayBanWrite::Existing { row_id: bot_id });
    let rows = list_enrolled_bans(&f.db, scope.clone(), 10).await.unwrap();
    assert_eq!(rows.iter().filter(|row| row.active).count(), 1);
    assert_eq!(rows.iter().find(|row| row.active).unwrap().id, bot_id);
    assert_eq!(
        member_ban_events(
            &query_enrolled_events(&f.db, scope, Some("member_ban"), Some(55), 50)
                .await
                .unwrap()
        ),
        0
    );
}

#[tokio::test]
async fn late_gateway_echo_keeps_completed_bot_mirror_without_member_ban_event() {
    let f = Fixture::new();
    let scope = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    let echo = record_gateway_ban(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            occurred_at: Some("2024-01-01T00:00:00+00:00"),
            owned_by_bot: true,
            operation_id: Some("bot-attempt"),
            member_was_banned: true,
        },
    )
    .await
    .unwrap();
    let GatewayBanWrite::OwnedByBot { row_id: _ } = echo else {
        panic!("bot echo must store the mirror, got {echo:?}");
    };
    let bot_id = record_enrolled_ban_if_absent(
        &f.db,
        Some(scope.clone()),
        EnrolledBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            moderator_id: Some(9),
            moderator_name: Some("bot"),
            reason: "bot reason",
            occurred_at: Some("2024-01-01T00:00:01+00:00"),
        },
        BanRecord::Fresh,
        Some("bot-attempt"),
    )
    .await
    .unwrap()
    .expect("command must fill the bot mirror");
    let late = record_gateway_ban(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            occurred_at: Some("2024-06-01T00:00:00+00:00"),
            owned_by_bot: false,
            operation_id: None,
            member_was_banned: true,
        },
    )
    .await
    .unwrap();
    assert_eq!(late, GatewayBanWrite::Existing { row_id: bot_id });
    assert_eq!(
        member_ban_events(
            &query_enrolled_events(&f.db, scope, Some("member_ban"), Some(55), 50)
                .await
                .unwrap()
        ),
        0
    );
}

#[tokio::test]
async fn confirmed_directory_absence_records_a_later_attributed_manual_gateway_ban() {
    let f = Fixture::new();
    let scope = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    let first = record_gateway_ban(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: Some("member"),
            user_display_name: None,
            occurred_at: Some("2024-01-01T00:00:00+00:00"),
            owned_by_bot: false,
            operation_id: None,
            member_was_banned: true,
        },
    )
    .await
    .unwrap();
    let GatewayBanWrite::Recorded { row_id: old_id } = first else {
        panic!("first manual ban must insert, got {first:?}");
    };
    attribute_enrolled_ban(
        &f.db,
        Some(scope.clone()),
        old_id,
        55,
        77,
        Some("mod"),
        "first reason",
    )
    .await
    .unwrap();
    let replacement = record_gateway_ban(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: Some("member"),
            user_display_name: None,
            occurred_at: Some("2024-06-01T00:00:00+00:00"),
            owned_by_bot: false,
            operation_id: None,
            member_was_banned: false,
        },
    )
    .await
    .unwrap();
    let GatewayBanWrite::Recorded { row_id: new_id } = replacement else {
        panic!("confirmed directory absence must allow a distinct manual ban, got {replacement:?}");
    };
    assert_ne!(new_id, old_id);
    assert_eq!(
        member_ban_events(
            &query_enrolled_events(&f.db, scope.clone(), Some("member_ban"), Some(55), 50)
                .await
                .unwrap()
        ),
        2
    );
    let rows = list_enrolled_bans(&f.db, scope, 10).await.unwrap();
    assert_eq!(rows.iter().filter(|row| row.active).count(), 1);
    assert_eq!(rows.iter().find(|row| row.active).unwrap().id, new_id);
}

#[tokio::test]
async fn confirmed_directory_absence_records_a_later_manual_gateway_placeholder_ban() {
    let f = Fixture::new();
    let scope = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    let first = record_gateway_ban(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            occurred_at: Some("2024-01-01T00:00:00+00:00"),
            owned_by_bot: false,
            operation_id: None,
            member_was_banned: true,
        },
    )
    .await
    .unwrap();
    let GatewayBanWrite::Recorded { row_id: old_id } = first else {
        panic!("first manual ban must insert, got {first:?}");
    };
    let replacement = record_gateway_ban(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            occurred_at: Some("2024-06-01T00:00:00+00:00"),
            owned_by_bot: false,
            operation_id: None,
            member_was_banned: false,
        },
    )
    .await
    .unwrap();
    let GatewayBanWrite::Recorded { row_id: new_id } = replacement else {
        panic!(
            "confirmed directory absence must allow a distinct placeholder ban, got {replacement:?}"
        );
    };
    assert_ne!(new_id, old_id);
    assert_eq!(
        member_ban_events(
            &query_enrolled_events(&f.db, scope, Some("member_ban"), Some(55), 50)
                .await
                .unwrap()
        ),
        2
    );
}

#[tokio::test]
async fn delayed_gateway_echo_keeps_bot_mirror_when_reason_matches_placeholder_text() {
    let f = Fixture::new();
    let scope = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    let echo = record_gateway_ban(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            occurred_at: Some("2024-01-01T00:00:00+00:00"),
            owned_by_bot: true,
            operation_id: Some("bot-attempt"),
            member_was_banned: true,
        },
    )
    .await
    .unwrap();
    let GatewayBanWrite::OwnedByBot { row_id } = echo else {
        panic!("bot echo must store the mirror, got {echo:?}");
    };
    let filled = record_enrolled_ban_if_absent(
        &f.db,
        Some(scope.clone()),
        EnrolledBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            moderator_id: Some(9),
            moderator_name: Some("bot"),
            reason: GATEWAY_BAN_REASON,
            occurred_at: Some("2024-01-01T00:00:01+00:00"),
        },
        BanRecord::Fresh,
        Some("bot-attempt"),
    )
    .await
    .unwrap();
    assert_eq!(filled, Some(row_id));
    let resumed = record_gateway_ban(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            occurred_at: Some("2024-02-01T00:00:00+00:00"),
            owned_by_bot: true,
            operation_id: Some("stale-echo"),
            member_was_banned: true,
        },
    )
    .await
    .unwrap();
    assert_eq!(resumed, GatewayBanWrite::Existing { row_id });
    let rows = list_enrolled_bans(&f.db, scope.clone(), 10).await.unwrap();
    let active = rows.iter().find(|row| row.active).unwrap();
    assert_eq!(active.id, row_id);
    assert_eq!(active.moderator_id, Some(9));
    assert_eq!(active.moderator_name.as_deref(), Some("bot"));
    assert_eq!(active.reason.as_deref(), Some(GATEWAY_BAN_REASON));
    assert_eq!(
        member_ban_events(
            &query_enrolled_events(&f.db, scope, Some("member_ban"), Some(55), 50)
                .await
                .unwrap()
        ),
        0
    );
}

fn event_audit_id(event: &EventRow) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(event.data.as_deref()?).unwrap();
    value
        .get("audit_entry_id")
        .map(|id| id.as_str().unwrap().to_owned())
}

#[tokio::test]
async fn late_ban_audit_matches_its_time_subject_guild_and_action_after_reopen() {
    let f = Fixture::new();
    let scope = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    let other_scope = enroll_guild(&f.db, 20, 100).await.unwrap().unwrap();
    for (enrollment, user, at) in [
        (scope.clone(), 55, "2024-03-01T00:00:00Z"),
        (scope.clone(), 55, "2024-03-01T00:02:00Z"),
        (scope.clone(), 56, "2024-03-01T00:02:00Z"),
        (other_scope.clone(), 55, "2024-03-01T00:02:00Z"),
    ] {
        record_gateway_ban(
            &f.db,
            Some(enrollment),
            GatewayBanInput {
                user_id: user,
                user_name: None,
                user_display_name: None,
                occurred_at: Some(at),
                owned_by_bot: false,
                operation_id: None,
                member_was_banned: true,
            },
        )
        .await
        .unwrap();
    }
    insert_enrolled_event(
        &f.db,
        Some(scope.clone()),
        "member_unban",
        Some(55),
        None,
        &serde_json::json!({"ban_id": 999}),
    )
    .await
    .unwrap();
    f.db.with_conn(|conn| {
        conn.execute_bounded(
            "UPDATE events SET created_at='2024-03-01T00:02:00Z' WHERE event_type='member_unban'",
            (),
            4096,
        )?;
        Ok(())
    })
    .await
    .unwrap();
    // Synthetic snowflake for the second ban, independent of arrival order.
    let audit = 1_212_912_689_479_680_001;
    let reopened = Db::open(&f.path, 2).unwrap();
    for _ in 0..2 {
        assert!(reconcile_gateway_manual_ban_audit_entry(
            &reopened, Some(scope.clone()), 10, 55, audit,
        ).await.unwrap());
    }
    let events = query_enrolled_events(&reopened, scope.clone(), None, None, 50)
        .await
        .unwrap();
    let matched: Vec<_> = events
        .iter()
        .filter(|e| event_audit_id(e) == Some(audit.to_string()))
        .collect();
    assert_eq!(matched.len(), 1);
    assert_eq!(matched[0].user_id, Some(55));
    assert_eq!(matched[0].event_type, "member_ban");
    assert_eq!(matched[0].created_at, "2024-03-01T00:02:00Z");
    assert!(
        events
            .iter()
            .filter(|e| e.created_at == "2024-03-01T00:00:00Z"
                || e.user_id == Some(56)
                || e.event_type == "member_unban")
            .all(|e| event_audit_id(e).is_none())
    );
    assert!(
        query_enrolled_events(&reopened, other_scope, None, None, 50)
            .await
            .unwrap()
            .iter()
            .all(|e| event_audit_id(e).is_none())
    );
    assert!(
        reconcile_gateway_manual_ban_audit_entry(&reopened, Some(scope), 20, 55, audit)
            .await
            .unwrap_err()
            .is::<EnrollmentChanged>()
    );
}

#[tokio::test]
async fn late_ban_audit_refuses_ambiguous_and_out_of_window_rows() {
    let f = Fixture::new();
    let scope = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    for at in ["2024-03-01T00:00:01Z", "2024-03-01T00:00:02Z"] {
        mark_enrolled_unbanned(&f.db, Some(scope.clone()), 55)
            .await
            .unwrap();
        record_gateway_ban(
            &f.db,
            Some(scope.clone()),
            GatewayBanInput {
                user_id: 55,
                user_name: None,
                user_display_name: None,
                occurred_at: Some(at),
                owned_by_bot: false,
                operation_id: None,
                member_was_banned: false,
            },
        )
        .await
        .unwrap();
    }
    for audit in [1_212_912_190_357_504_001, 1_212_912_689_479_680_001] {
        assert!(
            !reconcile_gateway_manual_ban_audit_entry(&f.db, Some(scope.clone()), 10, 55, audit)
                .await
                .unwrap()
        );
    }
    let events = query_enrolled_events(&f.db, scope, Some("member_ban"), Some(55), 50)
        .await
        .unwrap();
    assert_eq!(events.len(), 2);
    assert!(events.iter().all(|e| event_audit_id(e).is_none()));
}

#[tokio::test]
async fn late_ban_audit_update_failure_can_retry_without_overwriting_identity() {
    let f = Fixture::new();
    let scope = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    record_gateway_ban(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            occurred_at: Some("2024-03-01T00:00:00Z"),
            owned_by_bot: false,
            operation_id: None,
            member_was_banned: false,
        },
    )
    .await
    .unwrap();
    f.db.with_conn(|conn| {
        conn.execute_batch_bounded("CREATE TRIGGER fail_audit_update BEFORE UPDATE ON events BEGIN SELECT RAISE(ABORT, 'injected audit write failure'); END;", 4096)?;
        Ok(())
    }).await.unwrap();
    let audit = 1_212_912_186_163_200_001;
    let error = reconcile_gateway_manual_ban_audit_entry(&f.db, Some(scope.clone()), 10, 55, audit)
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("injected audit write failure"));
    f.db.with_conn(|conn| {
        conn.execute_batch_bounded("DROP TRIGGER fail_audit_update", 4096)?;
        Ok(())
    })
    .await
    .unwrap();
    assert!(
        reconcile_gateway_manual_ban_audit_entry(&f.db, Some(scope.clone()), 10, 55, audit)
            .await
            .unwrap()
    );
    assert!(
        !reconcile_gateway_manual_ban_audit_entry(&f.db, Some(scope.clone()), 10, 55, audit + 1)
            .await
            .unwrap()
    );
    let events = query_enrolled_events(&f.db, scope, Some("member_ban"), Some(55), 50)
        .await
        .unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(event_audit_id(&events[0]), Some(audit.to_string()));
}

#[tokio::test]
async fn pending_new_ban_audit_does_not_attach_to_an_older_idless_ban() {
    let f = Fixture::new();
    let scope = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    let first = record_gateway_ban(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            occurred_at: Some("2024-03-01T00:00:00Z"),
            owned_by_bot: false,
            operation_id: None,
            member_was_banned: false,
        },
    )
    .await
    .unwrap();
    let audit = 1_212_912_194_551_808_001; // Synthetic action two seconds later.
    assert!(
        !reconcile_gateway_manual_ban_audit_entry(&f.db, Some(scope.clone()), 10, 55, audit)
            .await
            .unwrap()
    );
    let second = record_gateway_ban_with_audit(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            occurred_at: Some("2024-03-01T00:00:02Z"),
            owned_by_bot: false,
            operation_id: None,
            member_was_banned: true,
        },
        GatewayBanAuditEntries::Pending(vec![audit]),
    )
    .await
    .unwrap();
    assert_ne!(first, second);
    assert!(
        reconcile_gateway_manual_ban_audit_entry(&f.db, Some(scope.clone()), 10, 55, audit)
            .await
            .unwrap()
    );
    let events = query_enrolled_events(&f.db, scope, Some("member_ban"), Some(55), 50)
        .await
        .unwrap();
    assert_eq!(events.len(), 2);
    for event in events {
        assert_eq!(
            event_audit_id(&event),
            if event.created_at == "2024-03-01T00:00:02Z" {
                Some(audit.to_string())
            } else {
                None
            }
        );
    }
}

#[tokio::test]
async fn late_audit_recovers_existing_observation_without_unban_after_reopen() {
    let f = Fixture::new();
    let scope = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    let first = record_gateway_ban(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            occurred_at: Some("2024-03-01T00:00:00Z"),
            owned_by_bot: false,
            operation_id: None,
            member_was_banned: false,
        },
    )
    .await
    .unwrap();
    f.db.with_conn(|conn| {
        conn.execute_batch_bounded("CREATE TRIGGER fail_observation BEFORE UPDATE ON events BEGIN SELECT RAISE(ABORT, 'injected observation failure'); END;", 4096)?;
        Ok(())
    }).await.unwrap();
    let error = record_gateway_ban(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            occurred_at: Some("2024-03-01T00:00:30Z"),
            owned_by_bot: false,
            operation_id: None,
            member_was_banned: true,
        },
    )
    .await
    .unwrap_err();
    assert!(format!("{error:#}").contains("injected observation failure"));
    f.db.with_conn(|conn| {
        conn.execute_batch_bounded("DROP TRIGGER fail_observation", 4096)?;
        Ok(())
    })
    .await
    .unwrap();
    let second = record_gateway_ban_with_audit(
        &f.db,
        Some(scope.clone()),
        GatewayBanInput {
            user_id: 55,
            user_name: None,
            user_display_name: None,
            occurred_at: Some("2024-03-01T00:00:30Z"),
            owned_by_bot: false,
            operation_id: None,
            member_was_banned: true,
        },
        GatewayBanAuditEntries::Pending(vec![]),
    )
    .await
    .unwrap();
    let GatewayBanWrite::Recorded { row_id } = first else {
        panic!("first ban missing")
    };
    assert_eq!(second, GatewayBanWrite::Existing { row_id });
    assert_eq!(
        list_enrolled_bans(&f.db, scope.clone(), 10)
            .await
            .unwrap()
            .len(),
        1
    );
    let reopened = Db::open(&f.path, 2).unwrap();
    let audit = 1_212_912_311_992_320_001;
    assert!(
        reconcile_gateway_manual_ban_audit_entry(&reopened, Some(scope.clone()), 10, 55, audit)
            .await
            .unwrap()
    );
    assert!(
        reconcile_gateway_manual_ban_audit_entry(&reopened, Some(scope.clone()), 10, 55, audit)
            .await
            .unwrap()
    );
    let rows = list_enrolled_bans(&reopened, scope.clone(), 10)
        .await
        .unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows.iter().filter(|r| r.active).count(), 1);
    assert!(!rows.iter().find(|r| r.id == row_id).unwrap().active);
    let events = query_enrolled_events(&reopened, scope, Some("member_ban"), Some(55), 50)
        .await
        .unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(
        events
            .iter()
            .filter(|e| event_audit_id(e) == Some(audit.to_string()))
            .count(),
        1
    );
}

#[tokio::test]
async fn existing_observation_retry_and_late_audit_do_not_reactivate_a_newer_ban() {
    for newer_ban in [false, true] {
        let f = Fixture::new();
        let scope = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
        for at in [
            "2024-03-01T00:00:00Z",
            "2024-03-01T00:00:30Z",
            "2024-03-01T00:00:30Z",
        ] {
            record_gateway_ban(
                &f.db,
                Some(scope.clone()),
                GatewayBanInput {
                    user_id: 55,
                    user_name: None,
                    user_display_name: None,
                    occurred_at: Some(at),
                    owned_by_bot: false,
                    operation_id: None,
                    member_was_banned: true,
                },
            )
            .await
            .unwrap();
        }
        assert_eq!(
            list_enrolled_bans(&f.db, scope.clone(), 10)
                .await
                .unwrap()
                .len(),
            1
        );
        mark_enrolled_unbanned(&f.db, Some(scope.clone()), 55)
            .await
            .unwrap();
        if newer_ban {
            record_gateway_ban(
                &f.db,
                Some(scope.clone()),
                GatewayBanInput {
                    user_id: 55,
                    user_name: None,
                    user_display_name: None,
                    occurred_at: Some("2024-03-01T00:01:30Z"),
                    owned_by_bot: false,
                    operation_id: None,
                    member_was_banned: true,
                },
            )
            .await
            .unwrap();
        }
        f.db.with_conn(|conn| {
            conn.execute_batch_bounded("CREATE TRIGGER fail_late_event BEFORE UPDATE ON events BEGIN SELECT RAISE(ABORT, 'injected late audit failure'); END;", 4096)?;
            Ok(())
        }).await.unwrap();
        let audit = 1_212_912_311_992_320_001;
        let error =
            reconcile_gateway_manual_ban_audit_entry(&f.db, Some(scope.clone()), 10, 55, audit)
                .await
                .unwrap_err();
        assert!(format!("{error:#}").contains("injected late audit failure"));
        assert_eq!(
            list_enrolled_bans(&f.db, scope.clone(), 10)
                .await
                .unwrap()
                .len(),
            if newer_ban { 2 } else { 1 }
        );
        f.db.with_conn(|conn| {
            conn.execute_batch_bounded("DROP TRIGGER fail_late_event", 4096)?;
            Ok(())
        })
        .await
        .unwrap();
        assert!(
            reconcile_gateway_manual_ban_audit_entry(&f.db, Some(scope.clone()), 10, 55, audit)
                .await
                .unwrap()
        );
        let rows = list_enrolled_bans(&f.db, scope, 10).await.unwrap();
        assert_eq!(rows.len(), if newer_ban { 3 } else { 2 });
        assert_eq!(
            rows.iter().filter(|r| r.active).count(),
            usize::from(newer_ban)
        );
        assert!(
            rows.iter()
                .filter(|r| r.active)
                .all(|r| r.created_at == "2024-03-01T00:01:30Z")
        );
    }
}

#[tokio::test]
async fn existing_observations_are_retained_and_legacy_lost_candidates_stay_ambiguous() {
    let f = Fixture::new();
    let scope = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    for second in 0..20 {
        let at = format!("2024-03-01T00:00:{second:02}Z");
        record_gateway_ban(
            &f.db,
            Some(scope.clone()),
            GatewayBanInput {
                user_id: 55,
                user_name: None,
                user_display_name: None,
                occurred_at: Some(&at),
                owned_by_bot: false,
                operation_id: None,
                member_was_banned: true,
            },
        )
        .await
        .unwrap();
    }
    let events = query_enrolled_events(&f.db, scope.clone(), Some("member_ban"), Some(55), 50)
        .await
        .unwrap();
    assert_eq!(events.len(), 1);
    let data: serde_json::Value = serde_json::from_str(events[0].data.as_deref().unwrap()).unwrap();
    assert_eq!(data["gateway_observations"].as_array().unwrap().len(), 19);
    assert!(data.get("observations_lost_through").is_none());
    // Retained observations must still refuse an ambiguous cluster.
    for second in [10, 14] {
        let audit = 1_212_912_186_163_200_001 + ((second * 1000) << 22);
        assert!(
            !reconcile_gateway_manual_ban_audit_entry(&f.db, Some(scope.clone()), 10, 55, audit)
                .await
                .unwrap()
        );
    }
    // Older databases can already contain a truncated observation history.
    // Preserve its loss fence; retaining new observations does not erase it.
    let mut legacy = data;
    let observations = legacy["gateway_observations"].as_array_mut().unwrap();
    observations.drain(..11);
    legacy["observations_lost_through"] = serde_json::json!(1_709_251_211_000_i64);
    f.db.with_conn(move |conn| {
        let tx = conn.transaction()?;
        tx.execute_matching(
            "UPDATE events SET data=?1 WHERE guild_id=10 AND user_id=55",
            params![legacy.to_string()],
        )?;
        tx.commit()?;
        Ok(())
    })
    .await
    .unwrap();
    let audit = 1_212_912_186_163_200_001 + ((10 * 1000) << 22);
    assert!(
        !reconcile_gateway_manual_ban_audit_entry(&f.db, Some(scope.clone()), 10, 55, audit)
            .await
            .unwrap()
    );
    assert_eq!(list_enrolled_bans(&f.db, scope, 10).await.unwrap().len(), 1);
}

#[tokio::test]
async fn multiple_existing_observations_advance_active_ban_in_observation_order() {
    for reverse in [false, true] {
        let f = Fixture::new();
        let scope = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
        for second in [0, 20, 40] {
            let at = format!("2024-03-01T00:00:{second:02}Z");
            record_gateway_ban(
                &f.db,
                Some(scope.clone()),
                GatewayBanInput {
                    user_id: 55,
                    user_name: None,
                    user_display_name: None,
                    occurred_at: Some(&at),
                    owned_by_bot: false,
                    operation_id: None,
                    member_was_banned: true,
                },
            )
            .await
            .unwrap();
        }
        assert_eq!(
            list_enrolled_bans(&f.db, scope.clone(), 10)
                .await
                .unwrap()
                .len(),
            1
        );
        for second in if reverse { [40, 20] } else { [20, 40] } {
            let audit = 1_212_912_186_163_200_001 + ((second * 1000) << 22);
            assert!(
                reconcile_gateway_manual_ban_audit_entry(&f.db, Some(scope.clone()), 10, 55, audit)
                    .await
                    .unwrap()
            );
        }
        let rows = list_enrolled_bans(&f.db, scope, 10).await.unwrap();
        assert_eq!(rows.len(), 3);
        let active: Vec<_> = rows.iter().filter(|r| r.active).collect();
        assert_eq!(active.len(), 1);
        assert!(active[0].created_at.starts_with("2024-03-01T00:00:40"));
    }
}

/// A timed ban's deadline may follow the row a command records only while the
/// user's active row is still the one captured before the command read
/// Discord. The check happens in the recording transaction, so a lift or
/// replacement committed after any earlier read is still refused.
#[tokio::test]
async fn command_ban_record_binds_its_expiry_only_to_the_captured_ban() {
    let f = Fixture::new();
    let scope = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    let record = |user: i64, reason: &'static str, captured: Option<Option<i64>>| {
        let (db, scope) = (f.db.clone(), scope.clone());
        async move {
            record_ban_if_absent_binding(
                &db,
                Some(scope),
                EnrolledBanInput {
                    user_id: user,
                    user_name: None,
                    user_display_name: None,
                    moderator_id: Some(7),
                    moderator_name: Some("moderator"),
                    reason,
                    occurred_at: None,
                },
                BanRecord::Retry,
                None,
                captured,
            )
            .await
            .unwrap()
        }
    };

    // The captured ban is still active (a lagging read chose to record):
    // the row that replaces its mirror takes the deadline.
    record_ban(&f.db, 10, 21, None, "spam").await.unwrap();
    let captured = active_ban_row(&f.db, 10, 21).await.unwrap();
    let recorded = record(21, "timed", Some(captured)).await;
    assert!(recorded.published.is_some());
    assert_ne!(recorded.published, captured);
    assert_eq!(recorded.expiry_ban, recorded.published);
    // The same dispatch writes nothing; the captured row keeps the deadline.
    let current = active_ban_row(&f.db, 10, 21).await.unwrap();
    let again = record(21, "timed", Some(current)).await;
    assert_eq!(again.published, None);
    assert_eq!(again.expiry_ban, current);

    // An unban and permanent reban committed after the capture: the command
    // still records its row, but no row may take the deadline.
    record_ban(&f.db, 10, 22, None, "spam").await.unwrap();
    let captured = active_ban_row(&f.db, 10, 22).await.unwrap();
    mark_unbanned(&f.db, 10, 22).await.unwrap();
    record_ban(&f.db, 10, 22, None, "permanent").await.unwrap();
    let replaced = record(22, "timed", Some(captured)).await;
    assert!(replaced.published.is_some());
    assert_eq!(replaced.expiry_ban, None);
    // A lift with the reban not yet recorded is refused the same way.
    record_ban(&f.db, 10, 23, None, "spam").await.unwrap();
    let captured = active_ban_row(&f.db, 10, 23).await.unwrap();
    mark_unbanned(&f.db, 10, 23).await.unwrap();
    let lifted = record(23, "timed", Some(captured)).await;
    assert!(lifted.published.is_some());
    assert_eq!(lifted.expiry_ban, None);

    // No ban was recorded at capture: the command's own row takes the
    // deadline, but not when another path recorded a ban meanwhile.
    let unrecorded = record(24, "timed", Some(None)).await;
    assert!(unrecorded.published.is_some());
    assert_eq!(unrecorded.expiry_ban, unrecorded.published);
    record_ban(&f.db, 10, 25, None, "permanent").await.unwrap();
    let appeared = record(25, "timed", Some(None)).await;
    assert!(appeared.published.is_some());
    assert_eq!(appeared.expiry_ban, None);
    // An unknown capture never binds; plain recording binds nothing.
    let unknown = record(26, "timed", None).await;
    assert!(unknown.published.is_some());
    assert_eq!(unknown.expiry_ban, None);
}

#[tokio::test]
async fn ban_reason_edits_keep_the_original_and_record_each_change() {
    let f = Fixture::new();
    let current = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    let other = enroll_guild(&f.db, 20, 100).await.unwrap().unwrap();
    record_enrolled_ban(&f.db, Some(current.clone()), 7, Some(8), "Spamming")
        .await
        .unwrap();
    record_enrolled_ban(&f.db, Some(other.clone()), 7, Some(8), "Other server")
        .await
        .unwrap();
    let ban = list_enrolled_bans(&f.db, current.clone(), 10)
        .await
        .unwrap()[0]
        .id;
    let foreign = list_enrolled_bans(&f.db, other, 10).await.unwrap()[0].id;

    let first = edit_enrolled_ban_reason(&f.db, current.clone(), ban, 42, "  Raid account ".into())
        .await
        .unwrap();
    assert_eq!(
        first,
        BanReasonEdit {
            changed: true,
            reason: "Raid account".into()
        }
    );
    let again = edit_enrolled_ban_reason(&f.db, current.clone(), ban, 42, "Raid account".into())
        .await
        .unwrap();
    assert!(!again.changed, "an unchanged reason writes nothing");
    edit_enrolled_ban_reason(&f.db, current.clone(), ban, 43, "Raid bot".into())
        .await
        .unwrap();

    let row = list_enrolled_bans(&f.db, current.clone(), 10)
        .await
        .unwrap()[0]
        .clone();
    assert_eq!(
        row.reason.as_deref(),
        Some("Spamming"),
        "the original stays"
    );
    assert_eq!(row.edited_reason.as_deref(), Some("Raid bot"));
    assert_eq!(row.reason_edited_by, Some(43));
    assert!(row.reason_edited_at.is_some());
    let json = serde_json::to_value(&row).unwrap();
    assert_eq!(json["reason_edited_by"], "43", "snowflakes stay strings");

    let edits = query_enrolled_events(
        &f.db,
        current.clone(),
        Some(BAN_REASON_EDIT_EVENT),
        None,
        10,
    )
    .await
    .unwrap();
    assert_eq!(edits.len(), 2, "one history entry per change");
    let latest: serde_json::Value =
        serde_json::from_str(edits[0].data.as_deref().unwrap()).unwrap();
    assert_eq!(latest["previous_reason"], "Raid account");
    assert_eq!(latest["reason"], "Raid bot");
    assert_eq!(edits[0].actor_id, Some(43));
    assert_eq!(edits[0].user_id, Some(7));
    let oldest: serde_json::Value =
        serde_json::from_str(edits[1].data.as_deref().unwrap()).unwrap();
    assert_eq!(oldest["previous_reason"], "Spamming");
    assert_eq!(
        enrolled_guild_stats(&f.db, current.clone())
            .await
            .unwrap()
            .events,
        0,
        "reason edits are not moderation actions"
    );

    for bad in ["", "   ", "line\nbreak"] {
        assert!(
            edit_enrolled_ban_reason(&f.db, current.clone(), ban, 42, bad.into())
                .await
                .is_err(),
            "{bad:?}"
        );
    }
    assert!(
        edit_enrolled_ban_reason(&f.db, current.clone(), ban, 42, "x".repeat(513))
            .await
            .is_err()
    );
    let missing = edit_enrolled_ban_reason(&f.db, current.clone(), foreign, 42, "x".into())
        .await
        .unwrap_err();
    assert!(missing.to_string().contains("ban not found"), "{missing:#}");
    enroll_guild(&f.db, 10, 101).await.unwrap().unwrap();
    assert!(
        edit_enrolled_ban_reason(&f.db, current, ban, 42, "late".into())
            .await
            .unwrap_err()
            .is::<EnrollmentChanged>()
    );
}

#[test]
fn queued_ban_validation_bounds_the_deletion_window_and_duration() {
    use crate::bot_actions::Action;
    let ban = |delete_message_days, duration_minutes| Action::Ban {
        user_id: 7,
        reason: "raid".into(),
        delete_message_days,
        duration_minutes,
    };
    assert!(ban(0, None).validate().is_ok());
    assert!(ban(7, Some(1)).validate().is_ok());
    assert!(ban(8, None).validate().is_err());
    assert!(ban(0, Some(0)).validate().is_err());
    assert!(
        Action::Ban {
            user_id: 0,
            reason: "raid".into(),
            delete_message_days: 0,
            duration_minutes: None
        }
        .validate()
        .is_err()
    );
    assert!(
        Action::Ban {
            user_id: 7,
            reason: "a\nb".into(),
            delete_message_days: 0,
            duration_minutes: None
        }
        .validate()
        .is_err()
    );
    assert_eq!(ban(0, None).resource(), "ban:7");
    let wire = serde_json::to_value(ban(1, None)).unwrap();
    assert_eq!(
        wire,
        serde_json::json!({"kind":"ban","user_id":"7","reason":"raid","delete_message_days":1})
    );
    assert_eq!(
        serde_json::from_value::<Action>(serde_json::json!({
            "kind":"ban","user_id":"7","reason":"raid","delete_message_days":1,"duration_minutes":30
        }))
        .unwrap(),
        ban(1, Some(30))
    );
}
