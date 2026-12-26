use super::*;
use crate::bot_actions::{Action, Limits, RequestKeyError};

impl TempDb {
    async fn enqueue(&self, guild: i64, label: &str, action: Action) -> BotAction {
        enqueue_bot_action(
            &self.db,
            guild,
            42,
            &format!("1000_{label}"),
            action,
            1000,
            Limits::default(),
        )
        .await
        .unwrap()
    }

    async fn state(&self, job: &BotAction) -> String {
        bot_action(&self.db, job.guild_id, &job.id)
            .await
            .unwrap()
            .unwrap()
            .state
    }
}

fn unban(user_id: i64) -> Action {
    Action::Unban {
        user_id,
        reason: "appeal accepted".into(),
    }
}

#[tokio::test]
async fn claims_are_exclusive_and_execution_is_consumed_once() {
    let f = TempDb::new();
    f.scope(10).await;
    let pending = f.enqueue(10, "claim", unban(99)).await;
    assert!(
        !finish_bot_action(&f.db, &pending, "succeeded", "not_started")
            .await
            .unwrap()
    );
    let (a, b) = tokio::join!(claim_bot_action(&f.db, 1001), claim_bot_action(&f.db, 1001));
    let claims: Vec<_> = [a.unwrap(), b.unwrap()].into_iter().flatten().collect();
    assert_eq!(claims.len(), 1);
    let job = &claims[0];
    assert!(job.is_claimed());
    assert!(
        !finish_bot_action(&f.db, job, "succeeded", "not_started")
            .await
            .unwrap()
    );
    assert!(begin_bot_action(&f.db, job, 1001).await.unwrap());
    assert!(!cancel_bot_action(&f.db, 10, &job.id).await.unwrap());
    assert!(!begin_bot_action(&f.db, job, 1001).await.unwrap());
    assert!(
        finish_bot_action(&f.db, job, "failed", "permission_denied")
            .await
            .unwrap()
    );
    assert!(
        !finish_bot_action(&f.db, job, "succeeded", "duplicate")
            .await
            .unwrap()
    );
    assert!(
        query_events(&f.db, 10, None, None, 20)
            .await
            .unwrap()
            .is_empty()
    );
    // A pruned request stays used, even when retention is raised afterwards.
    let later = 4_102_444_800; // 2100-01-01, long after the real finish time
    let pruned = prune_bot_action_history(&f.db, later, Limits::default());
    assert_eq!(pruned.await.unwrap(), 1);
    let longer = Limits {
        history_retention_secs: u32::MAX,
        ..Limits::default()
    };
    let error = enqueue_bot_action(&f.db, 10, 42, "1000_claim", unban(99), later, longer)
        .await
        .unwrap_err();
    assert!(matches!(
        error.downcast_ref(),
        Some(RequestKeyError::Expired)
    ));
}

#[tokio::test]
async fn expiry_never_retries_running_work_and_pending_cancellation_releases_target() {
    let f = TempDb::new();
    f.scope(10).await;
    let pending = f.enqueue(10, "cancel", unban(99)).await;
    assert!(cancel_bot_action(&f.db, 10, &pending.id).await.unwrap());
    assert!(!cancel_bot_action(&f.db, 10, &pending.id).await.unwrap());
    f.enqueue(10, "expired_claim", unban(99)).await;
    let claimed = claim_bot_action(&f.db, 1001).await.unwrap().unwrap();
    assert!(!begin_bot_action(&f.db, &claimed, 1300).await.unwrap());
    assert!(claim_bot_action(&f.db, 1300).await.unwrap().is_none());
    assert_eq!(f.state(&claimed).await, "expired");
    f.enqueue(10, "running", unban(99)).await;
    let running = claim_bot_action(&f.db, 1001).await.unwrap().unwrap();
    assert!(begin_bot_action(&f.db, &running, 1001).await.unwrap());
    assert!(claim_bot_action(&f.db, 1300).await.unwrap().is_none());
    assert_eq!(f.state(&running).await, "uncertain");
    let reopened = Db::open(&f.path, 2).unwrap();
    assert!(claim_bot_action(&reopened, 1400).await.unwrap().is_none());
    assert!(
        enqueue_bot_action(
            &reopened,
            10,
            42,
            "1400_duplicate",
            unban(99),
            1400,
            Limits::default()
        )
        .await
        .is_err()
    );
    assert!(!cancel_bot_action(&reopened, 10, &running.id).await.unwrap());
    // Running unban work occupies the target until a known finish; recovery
    // cancel must not pretend the Discord mutation never started.
    assert!(
        finish_bot_action(&reopened, &running, "failed", "confirmed_no_effect")
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn fenced_overdue_actions_do_not_wake_the_poller() {
    let probe = std::sync::Arc::new(StartupProbe::default());
    let f = {
        let _probe = enter_startup_probe(Some(probe.clone()));
        TempDb::new()
    };
    enroll_guild(&f.db, 10, 100).await.unwrap();
    f.enqueue(10, "fenced_running", unban(97)).await;
    let running = claim_bot_action(&f.db, 1001).await.unwrap().unwrap();
    assert!(begin_bot_action(&f.db, &running, 1001).await.unwrap());
    f.enqueue(10, "fenced_claimed", unban(98)).await;
    let claimed = claim_bot_action(&f.db, 1001).await.unwrap().unwrap();
    let pending = f.enqueue(10, "fenced_pending", unban(99)).await;
    insert_write_fence(&f.db, 10).await;

    let transactions = probe.transactions();
    for now in [
        pending.expires_at - 1,
        pending.expires_at,
        pending.expires_at + 1,
    ] {
        assert_eq!(
            bot_work_due(&f.db, now, &[]).await.unwrap(),
            BotWorkDue::Idle
        );
        assert!(claim_bot_action(&f.db, now).await.unwrap().is_none());
    }
    assert_eq!(probe.transactions(), transactions);

    f.db.with_conn(|conn| {
        conn.execute_bounded(
            "DELETE FROM guild_write_fences WHERE guild_id=?1",
            params![10],
            64 * 1024 * 1024,
        )?;
        Ok(())
    })
    .await
    .unwrap();
    let now = pending.expires_at;
    assert_eq!(
        bot_work_due(&f.db, now, &[]).await.unwrap(),
        BotWorkDue::Action
    );
    assert!(claim_bot_action(&f.db, now).await.unwrap().is_none());
    assert_eq!(f.state(&pending).await, "expired");
    assert_eq!(f.state(&claimed).await, "expired");
    assert_eq!(f.state(&running).await, "uncertain");
    assert_eq!(
        bot_work_due(&f.db, now, &[]).await.unwrap(),
        BotWorkDue::Idle
    );
}

#[tokio::test]
async fn completion_rolls_back_its_state_ban_change_and_audit_together() {
    let f = TempDb::new();
    f.scope(10).await;
    f.scope(20).await;
    record_ban(&f.db, 10, 99, Some(42), "spam").await.unwrap();
    record_ban(&f.db, 20, 99, Some(42), "other guild")
        .await
        .unwrap();
    f.enqueue(10, "atomic", unban(99)).await;
    let job = claim_bot_action(&f.db, 1001).await.unwrap().unwrap();
    assert!(begin_bot_action(&f.db, &job, 1001).await.unwrap());
    f.db.with_conn(|conn| conn.execute_batch_bounded("CREATE TRIGGER fail_audit BEFORE INSERT ON events BEGIN SELECT RAISE(ABORT,'test audit failure'); END", 64 * 1024 * 1024)).await.unwrap();
    assert!(
        finish_bot_action(&f.db, &job, "succeeded", "unbanned")
            .await
            .is_err()
    );
    assert_eq!(f.state(&job).await, "running");
    f.db.with_conn(|conn| {
        let active: i64 = conn.query_row("SELECT count(*) FROM bans WHERE active=1", (), |r| {
            Ok(r.get(0)?)
        })?;
        assert_eq!(active, 2);
        conn.execute_batch_bounded("DROP TRIGGER fail_audit", 64 * 1024 * 1024)
    })
    .await
    .unwrap();
    let version = get_config_version(&f.db).await.unwrap();
    assert!(
        finish_bot_action(&f.db, &job, "succeeded", "unbanned")
            .await
            .unwrap()
    );
    assert!(
        !finish_bot_action(&f.db, &job, "succeeded", "duplicate")
            .await
            .unwrap()
    );
    assert_eq!(
        query_events(&f.db, 10, Some("member_unban"), None, 20)
            .await
            .unwrap()
            .len(),
        1
    );
    f.db.with_conn(|conn| {
        let active: i64 = conn.query_row(
            "SELECT count(*) FROM bans WHERE active=1 AND guild_id=10",
            (),
            |r| Ok(r.get(0)?),
        )?;
        assert_eq!(active, 0);
        let active: i64 = conn.query_row(
            "SELECT count(*) FROM bans WHERE active=1 AND guild_id=20",
            (),
            |r| Ok(r.get(0)?),
        )?;
        assert_eq!(active, 1);
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(version, get_config_version(&f.db).await.unwrap());
}

#[tokio::test]
async fn old_claim_and_completion_cannot_change_new_enrollment_or_another_guild() {
    let f = TempDb::new();
    enroll_guild(&f.db, 10, 100).await.unwrap();
    enroll_guild(&f.db, 20, 100).await.unwrap();
    let job = f
        .enqueue(
            10,
            "old",
            Action::SetLogChannel {
                event: "message_edit".into(),
                channel_id: Some(55),
            },
        )
        .await;
    let claim = claim_bot_action(&f.db, 1000).await.unwrap().unwrap();
    assert_eq!(claim.id, job.id);
    assert!(begin_bot_action(&f.db, &claim, 1000).await.unwrap());
    assert!(bot_action_can_dispatch(&f.db, &claim).await.unwrap());
    let other = f.enqueue(20, "other", unban(99)).await;
    enroll_guild(&f.db, 10, 101).await.unwrap();
    assert_eq!(
        bot_action_dispatch(&f.db, &claim).await.unwrap(),
        BotActionDispatch::EnrollmentEnded
    );
    assert!(!bot_action_can_dispatch(&f.db, &claim).await.unwrap());
    assert!(
        !finish_bot_action(&f.db, &claim, "succeeded", "log_channel_set")
            .await
            .unwrap()
    );
    f.db.with_conn(|conn| {
        assert_eq!(
            conn.query_row("SELECT count(*) FROM log_channels", (), |r| Ok(
                r.get::<i64>(0)?
            ))?,
            0
        );
        assert_eq!(
            conn.query_row("SELECT state FROM bot_actions WHERE guild_id=10", (), |r| {
                Ok(r.get::<String>(0)?)
            })?,
            "uncertain"
        );
        Ok(())
    })
    .await
    .unwrap();
    assert!(bot_action(&f.db, 20, &other.id).await.unwrap().is_some());
    // New membership is not blocked by the former membership's uncertain target.
    f.enqueue(
        10,
        "new",
        Action::SetLogChannel {
            event: "message_edit".into(),
            channel_id: Some(56),
        },
    )
    .await;
}
