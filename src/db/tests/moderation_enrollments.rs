use super::*;

const T_MAR1_00Z: &str = "2024-03-01T00:00:00Z";
const T_APR4: &str = "2024-04-04T00:00:00+00:00";
const SNOWFLAKE_AUDIT: i64 = 9_007_199_254_740_993;

fn fixture() -> DbFixture {
    DbFixture::new("moderation_scope")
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

    async fn unban(&self) {
        mark_enrolled_unbanned(self.db, self.opt(), 55)
            .await
            .unwrap();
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
