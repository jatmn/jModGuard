use super::*;

const T_JAN1: &str = "2024-01-01T00:00:00+00:00";
const T_FEB1: &str = "2024-02-01T00:00:00+00:00";
const T_MAR1_00: &str = "2024-03-01T00:00:00+00:00";
const T_MAR1_30: &str = "2024-03-01T00:00:30+00:00";
const T_MAR1_00Z: &str = "2024-03-01T00:00:00Z";
const T_MAR1_30Z: &str = "2024-03-01T00:00:30Z";
const T_APR4: &str = "2024-04-04T00:00:00+00:00";
const T_MAY1: &str = "2024-05-01T00:00:00+00:00";
const T_JUN1: &str = "2024-06-01T00:00:00+00:00";
const AUDIT_BASE: i64 = 1_212_912_186_163_200_001;
const SNOWFLAKE_AUDIT: i64 = 9_007_199_254_740_993;

fn fixture() -> DbFixture {
    DbFixture::new("moderation_scope")
}

fn fixture_from(template: &MigratedTemplate, label: &str) -> DbFixture {
    let (path, db) = template.open_copy(label);
    DbFixture { db, path }
}

fn audit_at_second(second: i64) -> i64 {
    AUDIT_BASE + ((second * 1000) << 22)
}

struct BanScope<'a> {
    db: &'a Db,
    scope: GuildEnrollment,
}

impl<'a> BanScope<'a> {
    async fn enroll(db: &'a Db, guild_id: i64) -> Self {
        Self {
            db,
            scope: enroll_guild(db, guild_id, 100).await.unwrap().unwrap(),
        }
    }

    fn opt(&self) -> Option<GuildEnrollment> {
        Some(self.scope.clone())
    }

    async fn gw(&self, ban: GatewayBanInput<'_>) -> GatewayBanWrite {
        record_gateway_ban(self.db, self.opt(), ban).await.unwrap()
    }

    async fn gw_audit(
        &self,
        ban: GatewayBanInput<'_>,
        audit: impl Into<GatewayBanAuditEntries>,
    ) -> GatewayBanWrite {
        record_gateway_ban_with_audit(self.db, self.opt(), ban, audit)
            .await
            .unwrap()
    }

    async fn manual(&self, ban: GatewayBanInput<'_>, label: &str) -> i64 {
        self.manual_audit(ban, None, label).await
    }

    async fn manual_audit(
        &self,
        ban: GatewayBanInput<'_>,
        audit: impl Into<GatewayBanAuditEntries>,
        label: &str,
    ) -> i64 {
        match self.gw_audit(ban, audit).await {
            GatewayBanWrite::Recorded { row_id } => row_id,
            other => panic!("{label}: expected Recorded, got {other:?}"),
        }
    }

    async fn echo(&self, ban: GatewayBanInput<'_>, label: &str) -> i64 {
        match self.gw(ban).await {
            GatewayBanWrite::OwnedByBot { row_id } => row_id,
            other => panic!("{label}: expected OwnedByBot, got {other:?}"),
        }
    }

    async fn bot_ban(
        &self,
        ban: EnrolledBanInput<'_>,
        mode: BanRecord,
        operation_id: Option<&str>,
    ) -> Option<i64> {
        record_enrolled_ban_if_absent(self.db, self.opt(), ban, mode, operation_id)
            .await
            .unwrap()
    }

    async fn attribute(&self, row_id: i64, mod_id: i64, mod_name: Option<&str>, reason: &str) {
        attribute_enrolled_ban(self.db, self.opt(), row_id, 55, mod_id, mod_name, reason)
            .await
            .unwrap();
    }

    async fn unban(&self) {
        mark_enrolled_unbanned(self.db, self.opt(), 55)
            .await
            .unwrap();
    }

    async fn insert_unban_event(&self, at: &'static str) {
        let guild_id = self.scope.guild_id;
        self.db
            .with_conn(move |conn| {
                let mut tx = conn.transaction_primary_write()?;
                tx.ensure_mutation_receipt()?;
                tx.execute_bounded(
                    "INSERT INTO events (guild_id, event_type, user_id, data, created_at)
                     VALUES (?1, 'member_unban', ?2, '{}', ?3)",
                    params![guild_id, 55_i64, at],
                    SQL_CAP,
                )?;
                tx.commit()?;
                Ok(())
            })
            .await
            .unwrap();
    }

    async fn reconcile(&self, audit_id: i64) -> bool {
        reconcile_gateway_manual_ban_audit_entry(
            self.db,
            self.opt(),
            self.scope.guild_id,
            55,
            audit_id,
        )
        .await
        .unwrap()
    }

    async fn bans(&self) -> Vec<BanRow> {
        list_enrolled_bans(self.db, self.scope.clone(), 10)
            .await
            .unwrap()
    }

    async fn ban_events(&self, user_id: Option<i64>) -> Vec<EventRow> {
        query_enrolled_events(self.db, self.scope.clone(), Some("member_ban"), user_id, 50)
            .await
            .unwrap()
    }

    async fn ban_event_count(&self, user_id: Option<i64>) -> usize {
        member_ban_events(&self.ban_events(user_id).await)
    }

    async fn assert_active(
        &self,
        expected_id: i64,
        expected_rows: Option<usize>,
        expected_events: Option<usize>,
        label: &str,
    ) -> BanRow {
        let rows = self.bans().await;
        if let Some(total) = expected_rows {
            assert_eq!(rows.len(), total, "{label}: ban row count");
        }
        let active: Vec<_> = rows.iter().filter(|row| row.active).collect();
        assert_eq!(active.len(), 1, "{label}: expected one active ban");
        assert_eq!(active[0].id, expected_id, "{label}: active ban id");
        if let Some(events) = expected_events {
            let ban_events = self.ban_events(None).await;
            assert_eq!(
                member_ban_events(&ban_events),
                events,
                "{label}: guild-wide member_ban event count"
            );
            assert!(
                ban_events
                    .iter()
                    .filter(|event| event.event_type == "member_ban")
                    .all(|event| event.user_id == Some(55)),
                "{label}: unexpected member_ban subject in {ban_events:?}"
            );
        }
        active[0].clone()
    }
}

fn dispatch_ban(reason: &str) -> EnrolledBanInput<'_> {
    EnrolledBanInput {
        user_id: 55,
        user_name: None,
        user_display_name: None,
        moderator_id: Some(9),
        moderator_name: None,
        reason,
        occurred_at: None,
    }
}

fn bot_ban_input<'a>(reason: &'a str, occurred_at: Option<&'a str>) -> EnrolledBanInput<'a> {
    EnrolledBanInput {
        moderator_name: Some("bot"),
        occurred_at,
        ..dispatch_ban(reason)
    }
}

fn gw_manual<'a>(occurred_at: Option<&'a str>) -> GatewayBanInput<'a> {
    GatewayBanInput {
        user_id: 55,
        user_name: None,
        user_display_name: None,
        occurred_at,
        owned_by_bot: false,
        operation_id: None,
        member_was_banned: true,
    }
}

fn gw_manual_ext<'a>(
    occurred_at: Option<&'a str>,
    user_name: Option<&'a str>,
    member_was_banned: bool,
) -> GatewayBanInput<'a> {
    GatewayBanInput {
        user_name,
        member_was_banned,
        ..gw_manual(occurred_at)
    }
}

fn gw_bot<'a>(operation_id: Option<&'a str>, occurred_at: Option<&'a str>) -> GatewayBanInput<'a> {
    GatewayBanInput {
        owned_by_bot: true,
        operation_id,
        ..gw_manual(occurred_at)
    }
}

fn member_ban_events(rows: &[EventRow]) -> usize {
    rows.iter()
        .filter(|row| row.event_type == "member_ban")
        .count()
}

fn event_audit_id(event: &EventRow) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(event.data.as_deref()?).unwrap();
    value
        .get("audit_entry_id")
        .map(|id| id.as_str().unwrap().to_owned())
}

async fn install_events_update_trigger(db: &Db, name: &'static str, message: &'static str) {
    db.with_conn(move |conn| {
        conn.execute_batch_bounded(
            &format!(
                "CREATE TRIGGER {name} BEFORE UPDATE ON events \
                 BEGIN SELECT RAISE(ABORT, '{message}'); END;"
            ),
            4096,
        )?;
        Ok(())
    })
    .await
    .unwrap();
}

async fn drop_trigger(db: &Db, name: &'static str) {
    db.with_conn(move |conn| {
        conn.execute_batch_bounded(&format!("DROP TRIGGER {name}"), 4096)?;
        Ok(())
    })
    .await
    .unwrap();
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

// =========================================================================
// Section 1: Scoped Reads, Identity, Warns, Receipts, and Snapshot Isolation
// =========================================================================

#[tokio::test]
async fn moderation_reads_refuse_retired_replaced_and_modified_scopes_even_when_empty() {
    let f = fixture();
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
    let f = fixture();
    let scope = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    f.db.with_conn(|conn| {
        let tx = conn.transaction_immediate()?;
        for i in 0..205i64 {
            tx.execute_bounded(
                "INSERT INTO events(guild_id,event_type,user_id,data,created_at) \
                 VALUES(10,'member_ban',?1,'{\"snowflake\":9007199254740993}','now')",
                params![i],
                SQL_CAP,
            )?;
            tx.execute_bounded(
                "INSERT INTO bans(guild_id,user_id,reason,created_at,active) \
                 VALUES(10,?1,'fixture','now',?2)",
                params![i, i % 2],
                SQL_CAP,
            )?;
        }
        tx.commit()
    })
    .await
    .unwrap();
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
            to_json(&events),
            to_json(&query_events(&f.db, 10, None, None, limit).await.unwrap())
        );
        assert_eq!(
            to_json(&bans),
            to_json(&list_bans(&f.db, 10, limit).await.unwrap())
        );
    }
    // Sparse and absent users retain filters with or without a type even when
    // another guild has a newer row for the same user.
    for event_type in [None, Some("member_ban")] {
        for (user, count) in [(5, 1), (999, 0)] {
            let rows = query_enrolled_events(&f.db, scope.clone(), event_type, Some(user), 50)
                .await
                .unwrap();
            assert_eq!(rows.len(), count);
            assert!(
                rows.iter()
                    .all(|r| r.guild_id == 10 && r.user_id == Some(user))
            );
            assert_eq!(
                to_json(&rows),
                to_json(
                    &query_events(&f.db, 10, event_type, Some(user), 50)
                        .await
                        .unwrap()
                )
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
        to_json(&stats),
        to_json(&guild_stats(&f.db, 10).await.unwrap())
    );
    // Re-enrollment does not purge historical rows or assign them to an enrollment.
    let current = enroll_guild(&f.db, 10, 101).await.unwrap().unwrap();
    denied(&f.db, &scope).await;
    assert_eq!(
        list_enrolled_bans(&f.db, current, 1).await.unwrap().len(),
        1
    );
}

#[tokio::test]
async fn gateway_ban_identity_survives_scoped_read_and_reopen() {
    let f = fixture();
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
    let json = to_json(&rows[0]);
    assert_eq!(json["user_id"], user_id.to_string());
    assert_eq!(json["moderator_id"], "10002");
    assert_eq!(json["reason"], "No reason provided");
    let api = Db::open_with(db_options(&f.path, false)).unwrap();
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
            "wrong membership"
        )
        .await
        .unwrap_err()
        .is::<EnrollmentChanged>()
    );
}

#[tokio::test]
async fn enrolled_warn_persists_without_changing_configuration() {
    let f = fixture();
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
    let f = fixture();
    let scope = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    let version = get_config_version(&f.db).await.unwrap();
    f.db.with_conn(|conn| {
        conn.execute_batch_bounded(
            "CREATE TRIGGER reject_read_receipt BEFORE INSERT ON mutation_receipts \
             BEGIN SELECT RAISE(ABORT,'read wrote receipt'); END",
            SQL_CAP,
        )
    })
    .await
    .unwrap();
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
            SQL_CAP,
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
    let f = fixture();
    let scope = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    let writer_db = f.db.clone();
    let (locked, ready) = tokio::sync::oneshot::channel();
    let (release, wait) = std::sync::mpsc::channel();
    let writer = tokio::spawn(async move {
        writer_db
            .with_conn(move |conn| {
                let tx = conn.transaction_immediate()?;
                tx.execute_bounded(
                    "UPDATE guild_enrollments SET id='replacement',joined_at_ns=101 WHERE guild_id=10",
                    params![],
                    SQL_CAP,
                )?;
                locked.send(()).unwrap();
                wait.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
                tx.commit()
            })
            .await
            .unwrap();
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

// =========================================================================
// Section 2: Bot Dispatch Ban Deduplication and Fresh Reban
// =========================================================================

#[tokio::test]
async fn bot_dispatch_ban_retry_dedup_and_fresh_reban() {
    let f = fixture();

    // Stale active ban is replaced and the same Retry dispatch does not insert twice.
    let s = BanScope::enroll(&f.db, 10).await;
    record_enrolled_ban_with_identity(
        &f.db,
        s.opt(),
        EnrolledBanInput {
            moderator_id: Some(1),
            occurred_at: Some("2020-01-01T00:00:00+00:00"),
            ..dispatch_ban("old reason")
        },
    )
    .await
    .unwrap();
    let retry = || {
        s.bot_ban(
            EnrolledBanInput {
                occurred_at: Some("2024-02-02T00:00:00+00:00"),
                ..dispatch_ban("new reason")
            },
            BanRecord::Retry,
            None,
        )
    };
    let id = retry().await.expect("stale replacement inserts");
    let rows = s.bans().await;
    let active = s.assert_active(id, None, None, "stale replacement").await;
    assert_eq!(active.reason.as_deref(), Some("new reason"));
    assert_eq!(active.moderator_id, Some(9));
    assert!(
        rows.iter()
            .any(|r| !r.active && r.reason.as_deref() == Some("old reason"))
    );
    assert_eq!(retry().await, None);
    assert_eq!(s.bans().await.iter().filter(|r| r.active).count(), 1);

    // Same Retry dispatch without occurred_at inserts once.
    for (guild, reason) in [(11, "handoff"), (12, "spam")] {
        let s = BanScope::enroll(&f.db, guild).await;
        let first = s
            .bot_ban(dispatch_ban(reason), BanRecord::Retry, None)
            .await
            .expect("initial dispatch inserts");
        assert_eq!(
            s.bot_ban(dispatch_ban(reason), BanRecord::Retry, None)
                .await,
            None,
            "{reason}"
        );
        let active = s.assert_active(first, Some(1), None, reason).await;
        assert_eq!(active.reason.as_deref(), Some(reason));
        assert_eq!(active.moderator_id, Some(9));
    }

    // Ended ban does not block a new Retry insert.
    let s = BanScope::enroll(&f.db, 13).await;
    record_enrolled_ban_with_identity(
        &f.db,
        s.opt(),
        EnrolledBanInput {
            moderator_id: Some(1),
            occurred_at: Some("2020-01-01T00:00:00+00:00"),
            ..dispatch_ban("ended")
        },
    )
    .await
    .unwrap();
    s.unban().await;
    assert_eq!(active_ban_row(&f.db, 13, 55).await.unwrap(), None);
    let fresh_id = s
        .bot_ban(
            EnrolledBanInput {
                occurred_at: Some("2024-03-03T00:00:00+00:00"),
                ..dispatch_ban("fresh")
            },
            BanRecord::Retry,
            None,
        )
        .await
        .expect("insert after ended ban");
    let active = s
        .assert_active(fresh_id, Some(2), None, "ended re-insert")
        .await;
    assert_eq!(active.reason.as_deref(), Some("fresh"));

    // Fresh reban inserts a new row with or without an observed unban.
    for (guild, reason, user_name, moderator_id, observed_unban) in [
        (14, "spam", None, Some(9), false),
        (
            15,
            "[automod:invite] posted a link",
            Some("member"),
            None,
            false,
        ),
        (16, "spam", None, Some(9), true),
    ] {
        let s = BanScope::enroll(&f.db, guild).await;
        let fresh = || {
            s.bot_ban(
                EnrolledBanInput {
                    user_name,
                    moderator_id,
                    ..dispatch_ban(reason)
                },
                BanRecord::Fresh,
                None,
            )
        };
        let first = fresh().await.expect("initial ban inserts");
        if observed_unban {
            s.unban().await;
        }
        assert_eq!(
            active_ban_row(&f.db, guild, 55).await.unwrap(),
            (!observed_unban).then_some(first),
            "guild {guild}"
        );
        let replacement = fresh()
            .await
            .unwrap_or_else(|| panic!("fresh reban did not insert in guild {guild}"));
        assert_ne!(replacement, first, "guild {guild}");
        let active = s
            .assert_active(replacement, Some(2), None, &format!("fresh guild {guild}"))
            .await;
        assert_eq!(active.reason.as_deref(), Some(reason));
        assert_eq!(active.moderator_id, moderator_id);
        assert!(s.bans().await.iter().any(|r| r.id == first && !r.active));
    }
}

// =========================================================================
// Section 3: Gateway Manual Bans, Bot Echo Ordering, and Mirror Transitions
// =========================================================================

#[tokio::test]
async fn manual_gateway_ban_dedup_reban_and_unique_active_guard() {
    let f = fixture();

    // Duplicate manual gateway ban deliveries (with and without metadata/timestamps).
    let with_id = |at| GatewayBanInput {
        user_name: Some("member"),
        user_display_name: Some("Member"),
        ..gw_manual(Some(at))
    };
    for (guild, label, first, second, check_stats) in [
        (
            10,
            "manual with identity",
            with_id(T_APR4),
            with_id("2024-04-04T00:00:01+00:00"),
            true,
        ),
        (
            11,
            "duplicate without metadata",
            gw_manual(None),
            gw_manual(None),
            false,
        ),
    ] {
        let s = BanScope::enroll(&f.db, guild).await;
        let row_id = s.manual(first, label).await;
        assert_eq!(
            s.gw(second).await,
            GatewayBanWrite::Existing { row_id },
            "{label}"
        );
        let active = s.assert_active(row_id, Some(1), Some(1), label).await;
        if check_stats {
            assert_eq!(active.moderator_id, None);
            assert_eq!(active.reason.as_deref(), Some(GATEWAY_BAN_REASON));
            let stats = enrolled_guild_stats(&f.db, s.scope.clone()).await.unwrap();
            assert_eq!((stats.bans, stats.events), (1, 1));
        }
    }

    // Manual reban after unban inserts a new row and second member_ban event.
    let s = BanScope::enroll(&f.db, 12).await;
    let first_id = s.manual(gw_manual(None), "first manual").await;
    s.unban().await;
    let second_id = s.manual(gw_manual(None), "reban after unban").await;
    assert_ne!(first_id, second_id);
    s.assert_active(second_id, Some(2), Some(2), "reban after unban")
        .await;

    // Database unique index rejects a second active ban row.
    let s = BanScope::enroll(&f.db, 13).await;
    let row_id = s.manual(gw_manual(None), "unique guard seed").await;
    let error = record_enrolled_ban_with_identity(
        &f.db,
        s.opt(),
        EnrolledBanInput {
            moderator_id: None,
            ..dispatch_ban("second active")
        },
    )
    .await
    .unwrap_err();
    let text = format!("{error:#}");
    assert!(
        text.contains("UNIQUE constraint failed") || text.contains("idx_bans_one_active"),
        "{text}"
    );
    let active = s.assert_active(row_id, Some(1), None, "unique guard").await;
    assert_eq!(active.reason.as_deref(), Some(GATEWAY_BAN_REASON));
}

#[tokio::test]
async fn bot_ban_and_owned_gateway_echo_mirror_ordering() {
    let f = fixture();

    // Bot ban followed by manual-flagged gateway echo keeps bot row and adds no event.
    let s = BanScope::enroll(&f.db, 10).await;
    let inserted = s
        .bot_ban(bot_ban_input("spam", Some(T_APR4)), BanRecord::Fresh, None)
        .await
        .expect("bot ban inserts");
    assert_eq!(
        s.gw(gw_manual_ext(
            Some("2024-04-04T00:00:01+00:00"),
            Some("member"),
            true
        ))
        .await,
        GatewayBanWrite::Existing { row_id: inserted }
    );
    let active = s
        .assert_active(inserted, Some(1), Some(0), "bot ban then echo")
        .await;
    assert_eq!(active.reason.as_deref(), Some("spam"));
    assert_eq!(active.moderator_id, Some(9));
    assert_eq!(active.moderator_name.as_deref(), Some("bot"));

    // Uncertain bot ban echo (no operation id) inserts one active mirror once.
    let s = BanScope::enroll(&f.db, 11).await;
    let row_id = s
        .echo(
            GatewayBanInput {
                user_name: Some("member"),
                ..gw_bot(None, Some(T_APR4))
            },
            "uncertain echo",
        )
        .await;
    assert_eq!(
        s.gw(gw_bot(None, None)).await,
        GatewayBanWrite::Existing { row_id }
    );
    let active = s
        .assert_active(row_id, Some(1), Some(0), "uncertain echo")
        .await;
    assert_eq!(active.moderator_id, None);
    assert_eq!(active.reason.as_deref(), Some(GATEWAY_BAN_REASON));
    assert_eq!(
        enrolled_guild_stats(&f.db, s.scope.clone())
            .await
            .unwrap()
            .bans,
        1
    );

    // Owned echo arrives before command (Fresh or Retry); command fills the same row.
    for (guild, label, op_id, echo_user, mode, mod_name, check_retry_dedup, follow_up) in [
        (
            12,
            "fresh echo before cmd",
            "attempt-same",
            None,
            BanRecord::Fresh,
            None,
            false,
            Some(false),
        ),
        (
            13,
            "fresh echo preserves user",
            "bot-attempt-same",
            Some("member"),
            BanRecord::Fresh,
            Some("bot"),
            false,
            None,
        ),
        (
            14,
            "failed mirror filled by Retry",
            "attempt-same",
            Some("member"),
            BanRecord::Retry,
            Some("bot"),
            true,
            Some(true),
        ),
    ] {
        let s = BanScope::enroll(&f.db, guild).await;
        let row_id = s
            .echo(
                GatewayBanInput {
                    user_name: echo_user,
                    ..gw_bot(Some(op_id), None)
                },
                label,
            )
            .await;
        s.assert_active(row_id, Some(1), Some(0), label).await;
        let make_cmd = || EnrolledBanInput {
            moderator_name: mod_name,
            ..dispatch_ban("spam")
        };
        assert_eq!(
            s.bot_ban(make_cmd(), mode, Some(op_id)).await,
            Some(row_id),
            "{label}"
        );
        if check_retry_dedup {
            assert_eq!(
                s.bot_ban(make_cmd(), BanRecord::Retry, Some(op_id)).await,
                None,
                "{label}: retry"
            );
        }
        if let Some(owned) = follow_up {
            let next = if owned {
                gw_bot(None, None)
            } else {
                gw_manual(None)
            };
            assert_eq!(
                s.gw(next).await,
                GatewayBanWrite::Existing { row_id },
                "{label}: follow-up"
            );
        }
        let active = s.assert_active(row_id, Some(1), Some(0), label).await;
        assert_eq!(active.reason.as_deref(), Some("spam"), "{label}");
        assert_eq!(active.moderator_id, Some(9), "{label}");
        assert_eq!(active.moderator_name.as_deref(), mod_name, "{label}");
        assert_eq!(active.user_name.as_deref(), echo_user, "{label}");
    }
}

#[tokio::test]
async fn fresh_bot_ban_and_bot_echo_mirror_replacement() {
    let f = fixture();

    // Fresh bot ban ends an older manual row or an older uncertain echo row.
    for (guild, label, seed_owned, seed_op, seed_at, new_reason, new_at, events) in [
        (
            10,
            "fresh bot ends older manual",
            false,
            None,
            T_JAN1,
            "spam",
            T_JUN1,
            1,
        ),
        (
            11,
            "fresh bot ends older echo",
            true,
            Some("echo-attempt-old"),
            "2024-02-02T00:00:00+00:00",
            "raid",
            "2024-06-02T00:00:00+00:00",
            0,
        ),
    ] {
        let s = BanScope::enroll(&f.db, guild).await;
        let seed = GatewayBanInput {
            user_name: Some("member"),
            owned_by_bot: seed_owned,
            operation_id: seed_op,
            ..gw_manual(Some(seed_at))
        };
        let old_id = if seed_owned {
            s.echo(seed, label).await
        } else {
            s.manual(seed, label).await
        };
        let new_id = s
            .bot_ban(
                bot_ban_input(new_reason, Some(new_at)),
                BanRecord::Fresh,
                Some("bot-attempt-new"),
            )
            .await
            .unwrap_or_else(|| panic!("{label}: fresh bot ban must insert"));
        assert_ne!(new_id, old_id, "{label}");
        let active = s.assert_active(new_id, Some(2), Some(events), label).await;
        assert_eq!(active.moderator_id, Some(9), "{label}");
        assert_eq!(active.reason.as_deref(), Some(new_reason), "{label}");
        let ended = s.bans().await.into_iter().find(|r| r.id == old_id).unwrap();
        assert!(
            !ended.active && ended.created_at == seed_at && ended.moderator_id.is_none(),
            "{label}"
        );
        assert_eq!(ended.reason.as_deref(), Some(GATEWAY_BAN_REASON), "{label}");
    }

    // Stale bot-owned mirror is replaced by a later manual reban.
    let s = BanScope::enroll(&f.db, 12).await;
    let stale_id = s
        .echo(gw_bot(Some("bot-attempt-old"), Some(T_JAN1)), "stale echo")
        .await;
    let new_id = s
        .manual(
            gw_manual_ext(Some(T_JUN1), Some("member"), true),
            "manual over stale echo",
        )
        .await;
    assert_ne!(new_id, stale_id);
    s.assert_active(new_id, Some(2), Some(1), "manual over stale echo")
        .await;

    // Bot-owned echo keeps the same attempt and replaces a stale one.
    let s = BanScope::enroll(&f.db, 13).await;
    let stale_id = s
        .echo(gw_bot(Some("old-attempt"), Some(T_JAN1)), "initial attempt")
        .await;
    assert_eq!(
        s.gw(gw_bot(
            Some("old-attempt"),
            Some("2024-01-02T00:00:00+00:00")
        ))
        .await,
        GatewayBanWrite::Existing { row_id: stale_id }
    );
    let new_id = s
        .echo(gw_bot(Some("new-attempt"), Some(T_JUN1)), "new attempt")
        .await;
    assert_ne!(new_id, stale_id);
    s.assert_active(new_id, Some(2), None, "new bot attempt")
        .await;
}

#[tokio::test]
async fn stale_and_out_of_order_gateway_echoes_preserve_current_mirrors() {
    let f = fixture();

    // Bot echo with a different operation_id keeps an attributed manual mirror.
    let s = BanScope::enroll(&f.db, 10).await;
    let manual_id = s.manual(gw_manual(Some(T_JAN1)), "attributed manual").await;
    s.attribute(manual_id, 77, Some("mod"), "manual reason")
        .await;
    assert_eq!(
        s.gw(gw_bot(Some("bot-attempt-new"), Some(T_JUN1))).await,
        GatewayBanWrite::Existing { row_id: manual_id }
    );
    assert_eq!(s.ban_event_count(Some(55)).await, 1);

    // Delayed old bot echo does not replace a newer finished bot reban.
    let s = BanScope::enroll(&f.db, 11).await;
    s.echo(gw_bot(Some("old-attempt"), Some(T_JAN1)), "old bot echo")
        .await;
    s.unban().await;
    let new_id = s
        .bot_ban(
            bot_ban_input("new bot reason", Some(T_JUN1)),
            BanRecord::Fresh,
            Some("new-attempt"),
        )
        .await
        .expect("fresh bot reban inserts");
    assert_eq!(
        s.gw(gw_bot(Some("old-attempt"), Some(T_FEB1))).await,
        GatewayBanWrite::Existing { row_id: new_id }
    );
    let active = s
        .assert_active(new_id, None, None, "delayed old echo vs bot reban")
        .await;
    assert_eq!(active.reason.as_deref(), Some("new bot reason"));

    // Delayed old bot echo keeps a newer manual ban (unattributed, attributed, and
    // handler-timestamp arriving after the manual ban).
    for (guild, label, old_at, manual_at, attribution, delayed_at) in [
        (12, "vs unattributed manual", T_JAN1, T_JUN1, None, T_FEB1),
        (
            13,
            "vs attributed manual",
            T_JAN1,
            T_JUN1,
            Some((77, "manual reason")),
            T_FEB1,
        ),
        (
            14,
            "handler timestamps after manual",
            "2024-01-01T00:00:00.000+00:00",
            "2024-01-01T00:00:00.100+00:00",
            Some((88, "live reason")),
            "2024-01-01T00:00:00.105+00:00",
        ),
    ] {
        let s = BanScope::enroll(&f.db, guild).await;
        s.echo(gw_bot(Some("old-attempt"), Some(old_at)), label)
            .await;
        s.unban().await;
        let manual_id = s
            .manual(gw_manual_ext(Some(manual_at), Some("member"), true), label)
            .await;
        if let Some((mod_id, reason)) = attribution {
            s.attribute(manual_id, mod_id, Some("mod"), reason).await;
        }
        assert_eq!(
            s.gw(gw_bot(Some("old-attempt"), Some(delayed_at))).await,
            GatewayBanWrite::Existing { row_id: manual_id },
            "{label}"
        );
        let active = s.assert_active(manual_id, None, Some(1), label).await;
        if let Some((mod_id, reason)) = attribution {
            assert_eq!(active.moderator_id, Some(mod_id), "{label}");
            assert_eq!(active.reason.as_deref(), Some(reason), "{label}");
        }
    }

    // Older manual gateway ban does not replace a newer bot-owned mirror.
    let s = BanScope::enroll(&f.db, 15).await;
    let bot_id = s
        .echo(
            gw_bot(Some("bot-attempt"), Some(T_JUN1)),
            "newer bot mirror",
        )
        .await;
    assert_eq!(
        s.gw(gw_manual_ext(Some(T_JAN1), Some("member"), true))
            .await,
        GatewayBanWrite::Existing { row_id: bot_id }
    );
    s.assert_active(bot_id, None, Some(0), "older manual vs newer bot")
        .await;

    // Completed bot mirror resists late manual echo and delayed stale bot echo
    // even when the moderator reason literally matches GATEWAY_BAN_REASON.
    for (guild, label, filled_reason, follow_up) in [
        (
            16,
            "late manual echo keeps bot mirror",
            "bot reason",
            gw_manual(Some(T_JUN1)),
        ),
        (
            17,
            "delayed echo keeps placeholder-text bot mirror",
            GATEWAY_BAN_REASON,
            gw_bot(Some("stale-echo"), Some(T_FEB1)),
        ),
    ] {
        let s = BanScope::enroll(&f.db, guild).await;
        let row_id = s
            .echo(gw_bot(Some("bot-attempt"), Some(T_JAN1)), label)
            .await;
        assert_eq!(
            s.bot_ban(
                bot_ban_input(filled_reason, Some("2024-01-01T00:00:01+00:00")),
                BanRecord::Fresh,
                Some("bot-attempt"),
            )
            .await,
            Some(row_id),
            "{label}"
        );
        assert_eq!(
            s.gw(follow_up).await,
            GatewayBanWrite::Existing { row_id },
            "{label}"
        );
        let active = s.assert_active(row_id, None, Some(0), label).await;
        assert_eq!(active.moderator_id, Some(9), "{label}");
        assert_eq!(active.moderator_name.as_deref(), Some("bot"), "{label}");
        assert_eq!(active.reason.as_deref(), Some(filled_reason), "{label}");
    }

    // Nullable reason and moderator active mirror is preserved without adding events.
    let s = BanScope::enroll(&f.db, 18).await;
    let row_id =
        f.db.with_conn(|conn| {
            let mut tx = conn.transaction_primary_write()?;
            tx.ensure_mutation_receipt()?;
            tx.execute_bounded(
                "INSERT INTO bans (guild_id, user_id, moderator_id, reason, created_at, active)
                 VALUES (?1, ?2, NULL, NULL, ?3, 1)",
                params![18_i64, 55_i64, T_JAN1],
                SQL_CAP,
            )?;
            let row_id = tx.last_insert_rowid();
            tx.commit()?;
            Ok(row_id)
        })
        .await
        .unwrap();
    assert_eq!(
        s.gw(gw_manual(Some(T_JUN1))).await,
        GatewayBanWrite::Existing { row_id }
    );
    let (bans, active, events) =
        f.db.with_conn(|conn| {
            conn.query_row(
                "SELECT COUNT(*), SUM(active),
                        (SELECT COUNT(*) FROM events
                         WHERE guild_id=18 AND user_id=55 AND event_type='member_ban')
                 FROM bans WHERE guild_id=18 AND user_id=55",
                (),
                |row| Ok((row.get::<i64>(0)?, row.get::<i64>(1)?, row.get::<i64>(2)?)),
            )
        })
        .await
        .unwrap();
    assert_eq!((bans, active, events), (1, 1, 0));
}

#[tokio::test]
async fn stale_manual_mirrors_allow_distinct_rebans_and_page_cleanly() {
    #[derive(Clone, Copy)]
    enum UnbanKind {
        None,
        RawEvent,
        MarkAndGatewayEvent,
    }

    let f = fixture();
    for (guild, label, first_at, user_name, attribute, unban, second_was_banned, verify_paging) in [
        (
            10,
            "attributed + unban event + paging",
            T_JAN1,
            Some("member"),
            true,
            UnbanKind::RawEvent,
            true,
            true,
        ),
        (
            11,
            "placeholder + unban event",
            T_FEB1,
            None,
            false,
            UnbanKind::RawEvent,
            true,
            false,
        ),
        (
            12,
            "attributed + mark_unbanned + gw unban",
            T_JAN1,
            None,
            true,
            UnbanKind::MarkAndGatewayEvent,
            true,
            false,
        ),
        (
            13,
            "attributed + missed unban",
            T_JAN1,
            Some("member"),
            true,
            UnbanKind::None,
            true,
            false,
        ),
        (
            14,
            "attributed + directory absence",
            T_JAN1,
            Some("member"),
            true,
            UnbanKind::None,
            false,
            false,
        ),
        (
            15,
            "placeholder + directory absence",
            T_JAN1,
            None,
            false,
            UnbanKind::None,
            false,
            false,
        ),
    ] {
        let s = BanScope::enroll(&f.db, guild).await;
        let old_id = s
            .manual(gw_manual_ext(Some(first_at), user_name, true), label)
            .await;
        if attribute {
            s.attribute(old_id, 77, Some("mod-one"), "first reason")
                .await;
        }
        match unban {
            UnbanKind::None => {}
            UnbanKind::RawEvent => s.insert_unban_event(T_MAY1).await,
            UnbanKind::MarkAndGatewayEvent => {
                s.unban().await;
                record_gateway_unban_event(&f.db, s.opt(), 55, Some(T_MAY1))
                    .await
                    .unwrap();
            }
        }
        let new_id = s
            .manual(
                gw_manual_ext(Some(T_JUN1), user_name, second_was_banned),
                label,
            )
            .await;
        assert_ne!(new_id, old_id, "{label}");
        s.assert_active(new_id, Some(2), Some(2), label).await;

        if verify_paging {
            record_enrolled_ban(&f.db, s.opt(), 56, None, "other member")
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
                // Replacement sorts first by actor (no moderator); subject name/ID ties break by row ID.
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
                            s.scope.clone(),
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
    }
}

// =========================================================================
// Section 4: Audit-ID Deduplication, Window Boundaries, and Reconciliation
// =========================================================================

#[tokio::test]
async fn known_audit_redelivery_idempotency_and_window_boundaries() {
    let f = fixture();

    // Same audit id stays idempotent across attribution, false precheck, and >2^53 snowflakes.
    for (guild, label, audit_id, user_name, first_at, was_banned, attribute, retries) in [
        (
            10,
            "attributed redelivery",
            3_001,
            Some("member"),
            T_JAN1,
            true,
            true,
            &["2024-01-01T00:00:02+00:00"][..],
        ),
        (
            11,
            "sequential false precheck",
            4_001,
            None,
            T_MAR1_00,
            false,
            false,
            &["2024-03-01T00:00:01+00:00", "2024-03-01T00:00:03+00:00"][..],
        ),
        (
            12,
            "stringified snowflake audit",
            SNOWFLAKE_AUDIT,
            None,
            T_MAR1_00,
            true,
            false,
            &["2024-03-01T00:00:01+00:00"][..],
        ),
        (
            13,
            "false precheck after attribution",
            4_301,
            None,
            T_MAR1_00,
            false,
            true,
            &["2024-03-01T00:00:01+00:00"][..],
        ),
    ] {
        let s = BanScope::enroll(&f.db, guild).await;
        let row_id = s
            .manual_audit(
                gw_manual_ext(Some(first_at), user_name, was_banned),
                Some(audit_id),
                label,
            )
            .await;
        if attribute {
            s.attribute(row_id, 77, Some("mod-one"), "first reason")
                .await;
        }
        for at in retries {
            assert_eq!(
                s.gw_audit(
                    gw_manual_ext(Some(at), user_name, was_banned),
                    Some(audit_id)
                )
                .await,
                GatewayBanWrite::Existing { row_id },
                "{label} at {at}"
            );
            assert_eq!(s.ban_event_count(Some(55)).await, 1, "{label} at {at}");
        }
        let active = s.assert_active(row_id, Some(1), Some(1), label).await;
        if attribute {
            assert_eq!(active.moderator_id, Some(77), "{label}");
            assert_eq!(active.reason.as_deref(), Some("first reason"), "{label}");
        }
    }

    // Distinct audit id within 60 seconds records a distinct manual ban without unban.
    let s = BanScope::enroll(&f.db, 14).await;
    let old_id = s
        .manual_audit(
            gw_manual_ext(Some(T_MAR1_00), Some("member"), false),
            Some(20_001),
            "sub-60s first",
        )
        .await;
    s.attribute(old_id, 77, Some("mod"), "first reason").await;
    let new_id = s
        .manual_audit(
            gw_manual_ext(Some(T_MAR1_30), Some("member"), false),
            Some(20_002),
            "sub-60s reban",
        )
        .await;
    assert_ne!(new_id, old_id);
    s.assert_active(new_id, Some(2), Some(2), "sub-60s reban")
        .await;

    // Id-less delivery after stored snowflake audit dedupes within 60s and replaces beyond 60s.
    let s = BanScope::enroll(&f.db, 15).await;
    let old_id = s
        .manual_audit(
            gw_manual(Some(T_MAR1_00)),
            Some(SNOWFLAKE_AUDIT),
            "stored snowflake",
        )
        .await;
    assert_eq!(
        s.gw_audit(gw_manual_ext(Some(T_MAR1_30), None, false), None)
            .await,
        GatewayBanWrite::Existing { row_id: old_id }
    );
    let new_id = s
        .manual_audit(
            gw_manual_ext(Some("2024-03-01T00:01:01+00:00"), None, false),
            None,
            "beyond 60s",
        )
        .await;
    assert_ne!(new_id, old_id);
    s.assert_active(new_id, Some(2), Some(2), "beyond 60s")
        .await;
}

#[tokio::test]
async fn reconciled_audit_id_governs_redeliveries_and_subsequent_bans() {
    let f = fixture();

    // Id-less redelivery after audit reconciliation preserves original ban (attributed or not),
    // and a later reban after unban still records a distinct ban.
    for (guild, attributed) in [(10, false), (11, true)] {
        let s = BanScope::enroll(&f.db, guild).await;
        let label = format!("reconciled attributed={attributed}");
        let row_id = s
            .manual(gw_manual_ext(Some(T_MAR1_00Z), None, false), &label)
            .await;
        assert!(s.reconcile(AUDIT_BASE).await, "{label}");
        if attributed {
            s.attribute(row_id, 77, Some("moderator"), "manual ban")
                .await;
        }
        assert_eq!(
            s.gw(gw_manual(Some("2024-03-01T00:00:01Z"))).await,
            GatewayBanWrite::Existing { row_id },
            "{label}"
        );
        s.assert_active(row_id, Some(1), Some(1), &label).await;
        let events = s.ban_events(Some(55)).await;
        assert_eq!(
            event_audit_id(&events[0]),
            Some(AUDIT_BASE.to_string()),
            "{label}"
        );

        s.unban().await;
        let new_id = s
            .manual(
                gw_manual_ext(Some("2024-03-01T00:00:02Z"), None, false),
                &label,
            )
            .await;
        assert_ne!(new_id, row_id, "{label}");
        s.assert_active(new_id, Some(2), Some(2), &label).await;
    }

    // Late manual ban audit reconciles onto saved row before unban and next ban within 60s.
    let s = BanScope::enroll(&f.db, 12).await;
    let first_id = s
        .manual(
            gw_manual_ext(Some(T_MAR1_00), Some("member"), false),
            "late reconcile",
        )
        .await;
    assert!(s.reconcile(AUDIT_BASE).await);
    s.unban().await;
    let second_id = s
        .manual(
            gw_manual_ext(Some(T_MAR1_30), Some("member"), true),
            "second after reconcile",
        )
        .await;
    assert_ne!(first_id, second_id);
    s.assert_active(second_id, Some(2), Some(2), "second after reconcile")
        .await;

    // Stale queued audit id already reconciled dedupes a delivery within 60s.
    let s = BanScope::enroll(&f.db, 13).await;
    let first_id = s
        .manual(
            gw_manual_ext(Some(T_MAR1_00), None, false),
            "stale queued audit",
        )
        .await;
    assert!(s.reconcile(AUDIT_BASE + 1).await);
    assert_eq!(
        s.gw_audit(gw_manual(Some(T_MAR1_30)), Some(AUDIT_BASE + 1))
            .await,
        GatewayBanWrite::Existing { row_id: first_id }
    );
}

#[tokio::test]
async fn known_audit_deliveries_preserve_history_and_the_active_ban_after_every_prefix() {
    const IDS: [Option<i64>; 3] = [Some(101), Some(SNOWFLAKE_AUDIT), None];
    let f = fixture();
    let mut guild = 10;
    // Two distinct audit identities and an unban. Reusing an identity
    // leaves the current mirror alone, even after the original row closed.
    for times in [[30, 30, 30], [0, 30, 31], [0, 30, 45]] {
        for prechecks in [[false; 3], [false, true, true], [true; 3]] {
            for second in IDS {
                for third in IDS {
                    guild += 1;
                    let s = BanScope::enroll(&f.db, guild).await;
                    let mut seen = std::collections::BTreeMap::new();
                    let mut active = None;
                    let trace = [Some(101), second, third];
                    for ((audit, time), was_banned) in trace.into_iter().zip(times).zip(prechecks) {
                        if let Some(id) = audit {
                            let at = format!("2024-03-01T00:00:{time:02}+00:00");
                            let result = s
                                .gw_audit(
                                    gw_manual_ext(
                                        Some(&at),
                                        was_banned.then_some("member"),
                                        was_banned,
                                    ),
                                    Some(id),
                                )
                                .await;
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
                            s.unban().await;
                            active = None;
                        }
                        let rows = s.bans().await;
                        assert_eq!(rows.len(), seen.len());
                        assert_eq!(
                            rows.iter()
                                .filter(|r| r.active)
                                .map(|r| r.id)
                                .collect::<Vec<_>>(),
                            active.into_iter().collect::<Vec<_>>(),
                            "{trace:?}"
                        );
                        let events = s.ban_events(Some(55)).await;
                        assert_eq!(events.len(), seen.len(), "{trace:?}");
                        let payloads: Vec<serde_json::Value> = events
                            .iter()
                            .map(|e| serde_json::from_str(e.data.as_deref().unwrap()).unwrap())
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
                                    .any(|e| e["audit_entry_id"] == wire_id && e["ban_id"] == *row),
                                "{trace:?}: expected audit {id} for ban {row}"
                            );
                        }
                    }
                }
            }
        }
    }
}

// =========================================================================
// Section 5: Late Audit Reconciliation, Failure Retries, and Observations
// =========================================================================

#[tokio::test]
async fn late_ban_audit_matches_its_time_subject_guild_and_action_after_reopen() {
    let f = fixture();
    let scope = BanScope::enroll(&f.db, 10).await;
    let other_scope = BanScope::enroll(&f.db, 20).await;
    for (s, user, at) in [
        (&scope, 55, T_MAR1_00Z),
        (&scope, 55, "2024-03-01T00:02:00Z"),
        (&scope, 56, "2024-03-01T00:02:00Z"),
        (&other_scope, 55, "2024-03-01T00:02:00Z"),
    ] {
        s.gw(GatewayBanInput {
            user_id: user,
            ..gw_manual(Some(at))
        })
        .await;
    }
    insert_enrolled_event(
        &f.db,
        scope.opt(),
        "member_unban",
        Some(55),
        None,
        &serde_json::json!({"ban_id": 999}),
    )
    .await
    .unwrap();
    exec_sql(
        &f.db,
        "UPDATE events SET created_at='2024-03-01T00:02:00Z' WHERE event_type='member_unban'",
        (),
    )
    .await;
    // Synthetic snowflake for the second ban, independent of arrival order.
    let audit = 1_212_912_689_479_680_001;
    let reopened = Db::open(&f.path, 2).unwrap();
    for _ in 0..2 {
        assert!(
            reconcile_gateway_manual_ban_audit_entry(&reopened, scope.opt(), 10, 55, audit)
                .await
                .unwrap()
        );
    }
    let events = query_enrolled_events(&reopened, scope.scope.clone(), None, None, 50)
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
            .filter(|e| e.created_at == T_MAR1_00Z
                || e.user_id == Some(56)
                || e.event_type == "member_unban")
            .all(|e| event_audit_id(e).is_none())
    );
    assert!(
        query_enrolled_events(&reopened, other_scope.scope, None, None, 50)
            .await
            .unwrap()
            .iter()
            .all(|e| event_audit_id(e).is_none())
    );
    assert!(
        reconcile_gateway_manual_ban_audit_entry(&reopened, scope.opt(), 20, 55, audit)
            .await
            .unwrap_err()
            .is::<EnrollmentChanged>()
    );
}

#[tokio::test]
async fn late_ban_audit_refuses_ambiguous_and_out_of_window_rows() {
    let probe = Arc::new(StartupProbe::default());
    let _guard = enter_startup_probe(Some(probe.clone()));
    let f = fixture();
    let s = BanScope::enroll(&f.db, 10).await;
    for at in ["2024-03-01T00:00:01Z", "2024-03-01T00:00:02Z"] {
        s.unban().await;
        s.gw(gw_manual_ext(Some(at), None, false)).await;
    }
    let before = probe.immediate();
    for audit in [1_212_912_190_357_504_001, 1_212_912_689_479_680_001] {
        assert!(!s.reconcile(audit).await);
    }
    assert_eq!(
        probe.immediate() - before,
        0,
        "unmatched audits must not reserve the writer"
    );
    let events = s.ban_events(Some(55)).await;
    assert_eq!(events.len(), 2);
    assert!(events.iter().all(|e| event_audit_id(e).is_none()));
}

#[tokio::test]
async fn late_audit_write_failures_retry_and_recover_observations_without_reactivating() {
    let template = MigratedTemplate::new("late_audit_retries");

    // Update failure retries cleanly without overwriting an attached audit identity.
    {
        let f = fixture_from(&template, "audit_update_retry");
        let s = BanScope::enroll(&f.db, 10).await;
        s.gw(gw_manual_ext(Some(T_MAR1_00Z), None, false)).await;
        install_events_update_trigger(&f.db, "fail_audit_update", "injected audit write failure")
            .await;
        let error = reconcile_gateway_manual_ban_audit_entry(&f.db, s.opt(), 10, 55, AUDIT_BASE)
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("injected audit write failure"));
        drop_trigger(&f.db, "fail_audit_update").await;
        assert!(s.reconcile(AUDIT_BASE).await);
        assert!(!s.reconcile(AUDIT_BASE + 1).await);
        let events = s.ban_events(Some(55)).await;
        assert_eq!(events.len(), 1);
        assert_eq!(event_audit_id(&events[0]), Some(AUDIT_BASE.to_string()));
    }

    // Failed observation write recovers on retry and reconciles after reopen.
    {
        let f = fixture_from(&template, "observation_reopen_recovery");
        let s = BanScope::enroll(&f.db, 10).await;
        let row_id = s
            .manual(gw_manual_ext(Some(T_MAR1_00Z), None, false), "first ban")
            .await;
        install_events_update_trigger(&f.db, "fail_observation", "injected observation failure")
            .await;
        let error = record_gateway_ban(&f.db, s.opt(), gw_manual(Some(T_MAR1_30Z)))
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("injected observation failure"));
        drop_trigger(&f.db, "fail_observation").await;
        assert_eq!(
            s.gw_audit(
                gw_manual(Some(T_MAR1_30Z)),
                GatewayBanAuditEntries::Pending(vec![])
            )
            .await,
            GatewayBanWrite::Existing { row_id }
        );
        assert_eq!(s.bans().await.len(), 1);
        let reopened = Db::open(&f.path, 2).unwrap();
        let audit = 1_212_912_311_992_320_001;
        for _ in 0..2 {
            assert!(
                reconcile_gateway_manual_ban_audit_entry(&reopened, s.opt(), 10, 55, audit)
                    .await
                    .unwrap()
            );
        }
        let rows = list_enrolled_bans(&reopened, s.scope.clone(), 10)
            .await
            .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows.iter().filter(|r| r.active).count(), 1);
        assert!(!rows.iter().find(|r| r.id == row_id).unwrap().active);
        let events = query_enrolled_events(&reopened, s.scope, Some("member_ban"), Some(55), 50)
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

    // Late audit failure rollback and retry do not reactivate an unbanned or newer ban.
    for newer_ban in [false, true] {
        let f = fixture_from(&template, "late_audit_no_reactivate");
        let s = BanScope::enroll(&f.db, 10).await;
        for at in [T_MAR1_00Z, T_MAR1_30Z, T_MAR1_30Z] {
            s.gw(gw_manual(Some(at))).await;
        }
        assert_eq!(s.bans().await.len(), 1);
        s.unban().await;
        if newer_ban {
            s.gw(gw_manual(Some("2024-03-01T00:01:30Z"))).await;
        }
        install_events_update_trigger(&f.db, "fail_late_event", "injected late audit failure")
            .await;
        let audit = 1_212_912_311_992_320_001;
        let error = reconcile_gateway_manual_ban_audit_entry(&f.db, s.opt(), 10, 55, audit)
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("injected late audit failure"));
        assert_eq!(s.bans().await.len(), if newer_ban { 2 } else { 1 });
        drop_trigger(&f.db, "fail_late_event").await;
        assert!(s.reconcile(audit).await);
        let rows = s.bans().await;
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
async fn late_audit_pending_entries_retained_observations_and_order() {
    let f = fixture();

    // Pending new ban audit does not attach to an older id-less ban.
    let s = BanScope::enroll(&f.db, 10).await;
    let first = s.gw(gw_manual_ext(Some(T_MAR1_00Z), None, false)).await;
    let audit = 1_212_912_194_551_808_001; // Synthetic action two seconds later.
    assert!(!s.reconcile(audit).await);
    let second = s
        .gw_audit(
            gw_manual(Some("2024-03-01T00:00:02Z")),
            GatewayBanAuditEntries::Pending(vec![audit]),
        )
        .await;
    assert_ne!(first, second);
    assert!(s.reconcile(audit).await);
    let events = s.ban_events(Some(55)).await;
    assert_eq!(events.len(), 2);
    for event in events {
        assert_eq!(
            event_audit_id(&event),
            (event.created_at == "2024-03-01T00:00:02Z").then(|| audit.to_string())
        );
    }

    // Retained observations refuse ambiguous clusters and preserve legacy loss fences.
    let s = BanScope::enroll(&f.db, 11).await;
    for second in 0..20 {
        let at = format!("2024-03-01T00:00:{second:02}Z");
        s.gw(gw_manual(Some(&at))).await;
    }
    let events = s.ban_events(Some(55)).await;
    assert_eq!(events.len(), 1);
    let data: serde_json::Value = serde_json::from_str(events[0].data.as_deref().unwrap()).unwrap();
    assert_eq!(data["gateway_observations"].as_array().unwrap().len(), 19);
    assert!(data.get("observations_lost_through").is_none());
    for second in [10, 14] {
        assert!(!s.reconcile(audit_at_second(second)).await);
    }
    // Older databases can already contain a truncated observation history.
    // Preserve its loss fence; retaining new observations does not erase it.
    let mut legacy = data;
    legacy["gateway_observations"]
        .as_array_mut()
        .unwrap()
        .drain(..11);
    legacy["observations_lost_through"] = serde_json::json!(1_709_251_211_000_i64);
    f.db.with_conn(move |conn| {
        let tx = conn.transaction()?;
        tx.execute_matching(
            "UPDATE events SET data=?1 WHERE guild_id=11 AND user_id=55",
            params![legacy.to_string()],
        )?;
        tx.commit()?;
        Ok(())
    })
    .await
    .unwrap();
    assert!(!s.reconcile(audit_at_second(10)).await);
    assert_eq!(s.bans().await.len(), 1);

    // Multiple retained observations advance active ban in observation order
    // regardless of whether audits arrive forward or in reverse.
    for (guild, reverse) in [(12, false), (13, true)] {
        let s = BanScope::enroll(&f.db, guild).await;
        for second in [0, 20, 40] {
            let at = format!("2024-03-01T00:00:{second:02}Z");
            s.gw(gw_manual(Some(&at))).await;
        }
        assert_eq!(s.bans().await.len(), 1);
        for second in if reverse { [40, 20] } else { [20, 40] } {
            assert!(
                s.reconcile(audit_at_second(second)).await,
                "reverse={reverse} second={second}"
            );
        }
        let rows = s.bans().await;
        assert_eq!(rows.len(), 3, "reverse={reverse}");
        let active: Vec<_> = rows.iter().filter(|r| r.active).collect();
        assert_eq!(active.len(), 1, "reverse={reverse}");
        assert!(
            active[0].created_at.starts_with("2024-03-01T00:00:40"),
            "reverse={reverse}"
        );
    }
}

// =========================================================================
// Section 6: Timed Ban Expiry Binding, Reason Edits, and Action Validation
// =========================================================================

/// A timed ban's deadline may follow the row a command records only while the
/// user's active row is still the one captured before the command read
/// Discord. The check happens in the recording transaction, so a lift or
/// replacement committed after any earlier read is still refused.
#[tokio::test]
async fn command_ban_record_binds_its_expiry_only_to_the_captured_ban() {
    let f = fixture();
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

    // Captured ban still active: replacement takes the deadline; same dispatch keeps it.
    record_ban(&f.db, 10, 21, None, "spam").await.unwrap();
    let captured = active_ban_row(&f.db, 10, 21).await.unwrap();
    let recorded = record(21, "timed", Some(captured)).await;
    assert!(recorded.published.is_some());
    assert_ne!(recorded.published, captured);
    assert_eq!(recorded.expiry_ban, recorded.published);
    let current = active_ban_row(&f.db, 10, 21).await.unwrap();
    let again = record(21, "timed", Some(current)).await;
    assert_eq!(again.published, None);
    assert_eq!(again.expiry_ban, current);

    // Unban + permanent reban (or lift alone) after capture refuses expiry binding.
    record_ban(&f.db, 10, 22, None, "spam").await.unwrap();
    let captured = active_ban_row(&f.db, 10, 22).await.unwrap();
    mark_unbanned(&f.db, 10, 22).await.unwrap();
    record_ban(&f.db, 10, 22, None, "permanent").await.unwrap();
    let replaced = record(22, "timed", Some(captured)).await;
    assert!(replaced.published.is_some());
    assert_eq!(replaced.expiry_ban, None);

    record_ban(&f.db, 10, 23, None, "spam").await.unwrap();
    let captured = active_ban_row(&f.db, 10, 23).await.unwrap();
    mark_unbanned(&f.db, 10, 23).await.unwrap();
    let lifted = record(23, "timed", Some(captured)).await;
    assert!(lifted.published.is_some());
    assert_eq!(lifted.expiry_ban, None);

    // No ban at capture: command row takes deadline unless another ban appeared meanwhile.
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
    let f = fixture();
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
    assert_eq!(
        to_json(&row)["reason_edited_by"],
        "43",
        "snowflakes stay strings"
    );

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
    assert_eq!(
        to_json(&ban(1, None)),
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
