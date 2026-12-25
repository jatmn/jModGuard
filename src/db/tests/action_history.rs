use super::*;
use crate::bot_actions::{Action, Limits, RequestKeyError};

struct Fixture {
    db: Db,
    path: PathBuf,
}
impl Fixture {
    async fn new(guilds: &[i64]) -> Self {
        let path = tmp_db_path("action_history");
        let db = Db::open(&path, 2).unwrap();
        for &guild in guilds {
            enroll_guild(&db, guild, 100).await.unwrap();
        }
        Self { db, path }
    }
    async fn enqueue(&self, label: &str, now: i64) -> BotAction {
        enqueue_bot_action(
            &self.db,
            10,
            42,
            &format!("{now}_{label}"),
            action(),
            now,
            Limits::default(),
        )
        .await
        .unwrap()
    }
    async fn mark(&self, job: &BotAction, state: &str, finished: i64) {
        let (id, state) = (job.id.clone(), state.to_owned());
        self.db
            .with_conn(move |conn| {
                conn.execute_bounded(
                    "UPDATE bot_actions SET state=?1,finished_at=?2 WHERE id=?3",
                    params![state, finished, id],
                    64 * 1024 * 1024,
                )?;
                Ok(())
            })
            .await
            .unwrap();
    }
    async fn floor(&self) -> i64 {
        self.db
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT CAST(value AS INTEGER) FROM meta WHERE key='action_request_floor'",
                    (),
                    |r| Ok(r.get(0)?),
                )
            })
            .await
            .unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", self.path.display()));
        }
    }
}
fn action() -> Action {
    Action::Unban {
        user_id: 99,
        reason: "appeal".into(),
    }
}
fn limits() -> Limits {
    Limits {
        history_retention_secs: 100,
        cleanup_batch_size: 2,
        ..Limits::default()
    }
}

#[tokio::test]
async fn old_keys_cannot_replay_after_cleanup_restart_or_retention_increase() {
    let f = Fixture::new(&[10]).await;
    let job = f.enqueue("retry", 1000).await;
    f.mark(&job, "succeeded", 1001).await;
    // An extant receipt can still acknowledge a retry after its admission window.
    assert_eq!(
        enqueue_bot_action(&f.db, 10, 42, "1000_retry", action(), 1200, limits())
            .await
            .unwrap()
            .id,
        job.id
    );
    assert_eq!(
        prune_bot_action_history(&f.db, 1200, limits())
            .await
            .unwrap(),
        1
    );
    let reopened = Db::open(&f.path, 2).unwrap();
    let error = enqueue_bot_action(
        &reopened,
        10,
        42,
        "1000_retry",
        action(),
        1200,
        Limits::default(),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        error.downcast_ref::<RequestKeyError>(),
        Some(RequestKeyError::Expired)
    ));
    // Neither a clock moving backwards nor a longer retention setting lowers the floor.
    assert_eq!(
        prune_bot_action_history(&reopened, 1050, Limits::default())
            .await
            .unwrap(),
        0
    );
    for key in ["1099_other", "1100_boundary"] {
        assert!(
            enqueue_bot_action(&reopened, 10, 42, key, action(), 1050, Limits::default())
                .await
                .is_err()
        );
    }
    assert_eq!(f.floor().await, 1100);
    assert!(
        enqueue_bot_action(
            &reopened,
            10,
            42,
            "1200_new",
            action(),
            1200,
            Limits::default()
        )
        .await
        .is_ok()
    );
}
