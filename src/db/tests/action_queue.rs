use super::*;
use crate::bot_actions::{Action, Limits};

const OCCUPYING_LOG_STATES: [&str; 4] = ["pending", "claimed", "running", "uncertain"];

struct Fixture {
    db: Db,
    path: PathBuf,
}
impl Fixture {
    async fn new(guilds: &[i64]) -> Self {
        let path = tmp_db_path("action_queue");
        let db = Db::open(&path, 2).unwrap();
        for &guild in guilds {
            enroll_guild(&db, guild, 100).await.unwrap();
        }
        Self { db, path }
    }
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
    async fn prepare_log_action(&self, state: &str) -> BotAction {
        let mut job = self.enqueue(10, state, channel(Some(100))).await;
        if state != "pending" {
            let claimed = claim_bot_action(&self.db, 1001).await.unwrap().unwrap();
            assert_eq!(claimed.id, job.id);
            job = claimed;
        }
        if matches!(state, "running" | "uncertain") {
            assert!(begin_bot_action(&self.db, &job, 1001).await.unwrap());
        }
        if state == "uncertain" {
            assert!(
                finish_bot_action(&self.db, &job, "uncertain", "unknown")
                    .await
                    .unwrap()
            );
        }
        assert_eq!(self.state(&job).await, state);
        // Keep the worker's original claim for the late begin and finish attempts.
        job
    }
    async fn assert_log_action_cancelled(&self, job: &BotAction, outcome: &str) {
        let stored = bot_action(&self.db, 10, &job.id).await.unwrap().unwrap();
        assert_eq!(stored.state, "cancelled");
        assert_eq!(stored.outcome.as_deref(), Some(outcome));
        assert!(!begin_bot_action(&self.db, job, 1001).await.unwrap());
        assert!(
            !finish_bot_action(&self.db, job, "succeeded", "late")
                .await
                .unwrap()
        );
    }
    async fn state(&self, job: &BotAction) -> String {
        bot_action(&self.db, job.guild_id, &job.id)
            .await
            .unwrap()
            .unwrap()
            .state
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", self.path.display()));
        }
    }
}
fn unban(user_id: i64) -> Action {
    Action::Unban {
        user_id,
        reason: "appeal accepted".into(),
    }
}
fn channel(id: Option<i64>) -> Action {
    Action::SetLogChannel {
        event: "member_join".into(),
        channel_id: id,
    }
}

#[tokio::test]
async fn a_full_delegated_queue_does_not_prevent_revocation_at_the_growth_guard() {
    let f = Fixture::new(&[10]).await;
    let actor = 42;
    grant_server_admin(&f.db, actor).await.unwrap();
    let (grant, _) = server_admin_enrollments(&f.db, actor).await.unwrap();
    request_server_enrollment(&f.db, actor, grant.grant_id.clone(), 10, "Delegated".into())
        .await
        .unwrap();
    let requests = pending_server_enrollments(&f.db).await.unwrap();
    let request_id = requests[0].request_id.clone();
    approve_server_enrollment(&f.db, 10, request_id.clone(), 200)
        .await
        .unwrap();
    finish_server_enrollment(&f.db, 10, actor, request_id)
        .await
        .unwrap();
    for subject in 1..=i64::from(Limits::default().pending_per_guild) {
        f.enqueue(10, &format!("capacity_{subject}"), unban(subject))
            .await;
    }

    let allocated =
        f.db.with_conn(|conn| crate::capacity::allocated_bytes(conn))
            .await
            .unwrap();
    // A normal grant deletion fits, even with too little growth headroom
    // for a conservative rewrite of every action row in a full queue.
    let limited = crate::db_compat::with_test_default_capacity_limits(
        allocated + 32 * 1024 * 1024,
        crate::capacity::RECLAIM_STOP_BYTES,
        || Db::open(&f.path, 2),
    )
    .unwrap();
    assert!(
        revoke_server_admin(&limited, actor, grant.grant_id)
            .await
            .unwrap()
    );
    assert_eq!(
        dashboard_guild_enrollment(&limited, 10)
            .await
            .unwrap()
            .unwrap()
            .1,
        GuildDashboardAccess::Restricted
    );
}

#[tokio::test]
async fn claims_are_exclusive_and_execution_is_consumed_once() {
    let f = Fixture::new(&[10]).await;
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
}

#[tokio::test]
async fn expiry_never_retries_running_work_and_pending_cancellation_releases_target() {
    let f = Fixture::new(&[10]).await;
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
        Fixture::new(&[]).await
    };
    enroll_guild(&f.db, 10, 100).await.unwrap();
    f.enqueue(10, "fenced_running", unban(97)).await;
    let running = claim_bot_action(&f.db, 1001).await.unwrap().unwrap();
    assert!(begin_bot_action(&f.db, &running, 1001).await.unwrap());
    f.enqueue(10, "fenced_claimed", unban(98)).await;
    let claimed = claim_bot_action(&f.db, 1001).await.unwrap().unwrap();
    let pending = f.enqueue(10, "fenced_pending", unban(99)).await;
    let destination = crate::db::guild_stores::StoreId::new();
    crate::db::guild_stores::register_store(
        &f.db,
        destination.clone(),
        crate::db::guild_stores::StorePolicy::Dedicated { guild_id: 10 },
    )
    .await
    .unwrap();
    {
        use crate::db::SqlExecutor as _;
        f.db.with_conn(move |conn| {
            conn.execute_bounded(
                "INSERT INTO guild_write_fences(
                    guild_id,generation,phase,destination_store_id,destination_revision,created_at
                 ) VALUES(?1,?2,'freeze',?3,?2,unixepoch())",
                libsql::params![10, format!("{:032x}", 9u128), destination.as_str()],
                64 * 1024 * 1024,
            )?;
            Ok(())
        })
    }
    .await
    .unwrap();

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
    let f = Fixture::new(&[10, 20]).await;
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
async fn queued_log_channel_admission_supersedes_occupying_work() {
    let f = Fixture::new(&[10]).await;
    for state in OCCUPYING_LOG_STATES {
        let job = f.prepare_log_action(state).await;
        let replacement = f
            .enqueue(10, &format!("{state}_newer"), channel(Some(200)))
            .await;
        assert_eq!(replacement.state, "pending");
        f.assert_log_action_cancelled(&job, "superseded_by_newer_request")
            .await;
        delete_log_channel(&f.db, 10, "member_join").await.unwrap();
    }
    let blocking = f.enqueue(10, "unban_block", unban(99)).await;
    let claimed = claim_bot_action(&f.db, 1001).await.unwrap().unwrap();
    assert_eq!(claimed.id, blocking.id);
    assert!(
        enqueue_bot_action(
            &f.db,
            10,
            42,
            "1000_unban_conflict",
            unban(99),
            1000,
            Limits::default()
        )
        .await
        .is_err()
    );
    assert_eq!(f.state(&claimed).await, "claimed");
}
