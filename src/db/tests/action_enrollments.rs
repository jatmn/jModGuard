use super::*;
use crate::bot_actions::{Action, Limits};

struct Fixture {
    db: Db,
    path: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        let path = tmp_db_path("guild_enrollment");
        Self {
            db: Db::open(&path, 2).unwrap(),
            path,
        }
    }
    async fn enqueue(&self, key: &str, action: Action) -> BotAction {
        enqueue_bot_action(
            &self.db,
            10,
            42,
            &format!("1000_{key}"),
            action,
            1000,
            Limits::default(),
        )
        .await
        .unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        cleanup_db(&self.path);
    }
}
fn unban() -> Action {
    Action::Unban {
        user_id: 99,
        reason: "appeal".into(),
    }
}

#[tokio::test]
async fn old_claim_and_completion_cannot_change_new_enrollment_or_another_guild() {
    let f = Fixture::new();
    enroll_guild(&f.db, 10, 100).await.unwrap();
    enroll_guild(&f.db, 20, 100).await.unwrap();
    let job = f
        .enqueue(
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
    let other = enqueue_bot_action(
        &f.db,
        20,
        42,
        "1000_other",
        unban(),
        1000,
        Limits::default(),
    )
    .await
    .unwrap();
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
        "new",
        Action::SetLogChannel {
            event: "message_edit".into(),
            channel_id: Some(56),
        },
    )
    .await;
}

#[tokio::test]
async fn enrollment_transition_and_queue_cancellation_roll_back_together() {
    let f = Fixture::new();
    let first = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    let job = f.enqueue("rollback", unban()).await;
    f.db.with_conn(|conn| {
        conn.execute_batch_bounded(
            "CREATE TRIGGER reject_enrollment BEFORE UPDATE ON guild_enrollments
        BEGIN SELECT RAISE(ABORT,'test failure'); END",
            64 * 1024 * 1024,
        )
    })
    .await
    .unwrap();
    assert!(retire_guild_enrollment(&f.db, 10, 100).await.is_err());
    assert_eq!(guild_enrollment(&f.db, 10).await.unwrap(), Some(first));
    assert_eq!(
        bot_action(&f.db, 10, &job.id).await.unwrap().unwrap().state,
        "pending"
    );
}

#[tokio::test]
async fn captured_admission_preserves_deduplication_and_transaction_rollback() {
    let f = Fixture::new();
    let current = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    let first = enqueue_enrolled_bot_action(
        &f.db,
        &current,
        42,
        "1000_retry",
        unban(),
        1000,
        Limits::default(),
    )
    .await
    .unwrap();
    let repeated = enqueue_enrolled_bot_action(
        &f.db,
        &current,
        42,
        "1000_retry",
        unban(),
        1001,
        Limits::default(),
    )
    .await
    .unwrap();
    assert_eq!(first.id, repeated.id);
    f.db.with_conn(|conn|conn.execute_batch_bounded("CREATE TRIGGER reject_action AFTER INSERT ON bot_actions BEGIN SELECT RAISE(ABORT,'fixture failure'); END", 64 * 1024 * 1024)).await.unwrap();
    assert!(
        enqueue_enrolled_bot_action(
            &f.db,
            &current,
            42,
            "1000_rollback",
            Action::SetLogChannel {
                event: "message_edit".into(),
                channel_id: Some(55)
            },
            1001,
            Limits::default()
        )
        .await
        .is_err()
    );
    assert_eq!(
        recent_enrolled_bot_actions(&f.db, &current)
            .await
            .unwrap()
            .len(),
        1
    );
}
