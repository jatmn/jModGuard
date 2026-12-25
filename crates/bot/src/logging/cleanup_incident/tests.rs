use super::*;
use crate::logging::tests::{
    ScriptedHttpReply, fixture_discord_http_error, log_text, scripted_discord_proxy,
};

const GUILD: u64 = 8;
const SUBJECT: u64 = 9;
const DESTINATION: u64 = 20;
const BAN_REQUESTED_AT_MS: i64 = 3 * 60 * 60 * 1_000;
const PURGE_WINDOW_SECS: u32 = 60 * 60;

#[derive(Default)]
struct Sink(Mutex<Vec<(ChannelId, serde_json::Value)>>);

#[serenity::async_trait]
impl LogDelivery for Sink {
    async fn send(&self, channel: ChannelId, message: CreateMessage) -> anyhow::Result<()> {
        self.0
            .lock()
            .push((channel, serde_json::to_value(message)?));
        Ok(())
    }
}

struct Fixture {
    app: Arc<BotState>,
    path: Arc<FixturePath>,
    sink: Sink,
}

impl Fixture {
    async fn new() -> Self {
        let path = std::env::temp_dir().join(format!("cleanup_{:032x}.db", rand::random::<u128>()));
        let db = db::Db::open(&path, 2).unwrap();
        db::upsert_log_channel(&db, GUILD as i64, "message_delete", DESTINATION as i64)
            .await
            .unwrap();
        let mut cfg = crate::config::BotProcessConfig::default();
        cfg.log.group_automod_cleanup_deletes = true;
        let app = BotState::new(cfg, db).unwrap();
        app.activation.mark_lock_held(true);
        Self {
            app,
            path: Arc::new(FixturePath(path)),
            sink: Sink::default(),
        }
    }

    async fn begin(&self) -> Option<Cleanup<'_>> {
        begin_cleanup(
            &self.app,
            GUILD,
            SUBJECT,
            CleanupRule {
                id: "image_spam",
                name: "Exact image spam",
                reason: "same image",
                action: "ban",
                join_only: false,
                sample: Some((1, 101, "sample from the first channel")),
                hash: Some(&[0xab; 32]),
            },
        )
        .await
    }

    async fn rest(&self, cleanup: &Cleanup<'_>, channel: u64, message: u64) {
        let prepared = self.app.automod_delete_marks.prepare_delete(
            GUILD,
            channel,
            message,
            "image_spam",
            "Exact image spam",
            "same image",
        );
        assert!(
            cleanup
                .deleted(&self.app, channel, message, prepared, false)
                .await
        );
    }

    fn remember(&self, author: u64, channel: u64, message: u64) {
        self.app.recent_messages.remember(
            GUILD,
            author,
            channel,
            message,
            BAN_REQUESTED_AT_MS - 1_000,
        );
    }

    fn single(&self, channel: u64, message: u64) -> Option<MessageReport> {
        observed_delete_report(
            &self.app,
            GuildId::new(GUILD),
            ChannelId::new(channel),
            MessageId::new(message),
            None,
        )
    }

    fn bulk(&self, channel: u64, message: u64) -> BulkDeletePlacement {
        place_bulk_delete(
            &self.app,
            GuildId::new(GUILD),
            ChannelId::new(channel),
            MessageId::new(message),
            None,
            false,
        )
    }

    async fn settle(&self) {
        tokio::time::advance(Duration::from_secs(10)).await;
        flush(&self.app, &self.sink, false).await;
    }

    async fn enroll(&self) -> db::GuildEnrollment {
        let enrollment = db::enroll_guild(&self.app.db, GUILD as i64, 100)
            .await
            .unwrap()
            .unwrap();
        self.app.tenant.activate(enrollment.clone()).await.unwrap();
        enrollment
    }

    async fn set_filter(&self, event: &str, filter: db::LogFilter) {
        let event = event.to_owned();
        let data = serde_json::to_string(&filter).unwrap();
        self.app
            .db
            .with_conn(move |conn| {
                use db::SqlExecutor;
                conn.execute_bounded(
                    "INSERT OR REPLACE INTO log_filters(guild_id,event_type,data) VALUES(?1,?2,?3)",
                    db::params![GUILD, event, data],
                    1,
                )?;
                Ok(())
            })
            .await
            .unwrap();
        self.app.configs.invalidate();
    }

    fn notices(&self) -> Vec<String> {
        self.sink
            .0
            .lock()
            .iter()
            .map(|(_, notice)| log_text(notice))
            .collect()
    }
}

struct FixturePath(std::path::PathBuf);

impl Drop for FixturePath {
    fn drop(&mut self) {
        crate::tenant::remove_sidecars(&self.0);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", self.0.display()));
        }
    }
}

#[tokio::test]
async fn one_notice_for_rest_and_single_and_bulk_purge_echoes_across_three_channels() {
    let f = Fixture::new().await;
    let cleanup = f.begin().await.unwrap();
    f.rest(&cleanup, 1, 101).await;

    // Gateway-first REST echo and a repeated bulk echo for the same message.
    let prepared = cleanup.prepare(&f.app, 1, 102);
    assert!(f.single(1, 102).is_none());
    assert!(cleanup.deleted(&f.app, 1, 102, prepared, false).await);
    assert!(f.bulk(1, 102).report.is_none());
    assert!(f.single(1, 101).is_none());

    f.remember(SUBJECT, 2, 103);
    f.remember(SUBJECT, 3, 104);
    cleanup.begin_purge(PURGE_WINDOW_SECS, BAN_REQUESTED_AT_MS);
    assert!(f.single(2, 103).is_none());
    let purge = f.bulk(3, 104);
    assert!(purge.report.is_none() && !purge.reserved_pending);
    assert!(f.bulk(2, 103).report.is_none());

    cleanup.outcome(CaseOutcome::Succeeded, Some(CaseId::new()));
    drop(cleanup);
    assert!(f.notices().is_empty());
    tokio::time::pause();
    f.settle().await;
    let notices = f.notices();
    assert_eq!(notices.len(), 1, "{notices:?}");
    let body = &notices[0];
    assert!(body.contains("Automod cleanup"));
    assert!(body.contains("**Deleted:** 4"), "{body}");
    assert!(body.contains("<#1> 2, <#2> 1, <#3> 1"), "{body}");
    assert!(body.contains("Banned · Case"), "{body}");
    assert!(body.contains("**Time range:**"));
    assert!(body.contains("sample from the first channel"));
    assert!(body.contains(&"ab".repeat(32)));
    assert!(f.single(2, 103).is_none(), "receipt survives after sending");
}

#[tokio::test]
async fn bulk_only_destination_groups_cleanup_and_excludes_filtered_sources() {
    let f = Fixture::new().await;
    db::delete_log_channel(&f.app.db, GUILD as i64, "message_delete")
        .await
        .unwrap();
    db::upsert_log_channel(&f.app.db, GUILD as i64, "message_bulk_delete", 30)
        .await
        .unwrap();
    f.set_filter(
        "message_bulk_delete",
        db::LogFilter {
            users: vec![],
            channels: vec!["3".into()],
        },
    )
    .await;
    f.set_filter(
        "automod_delete",
        db::LogFilter {
            users: vec![],
            channels: vec!["4".into()],
        },
    )
    .await;

    let cleanup = f.begin().await.expect("bulk-only layout admits cleanup");
    f.rest(&cleanup, 1, 101).await;
    f.remember(SUBJECT, 2, 102);
    f.remember(SUBJECT, 3, 103);
    f.remember(SUBJECT, 4, 104);
    cleanup.begin_purge(PURGE_WINDOW_SECS, BAN_REQUESTED_AT_MS);
    assert!(f.bulk(2, 102).report.is_none());
    assert!(f.bulk(3, 103).report.is_none());
    assert!(f.bulk(4, 104).report.is_none());
    cleanup.outcome(CaseOutcome::Succeeded, None);
    drop(cleanup);

    assert!(f.notices().is_empty());
    tokio::time::pause();
    f.settle().await;
    assert!(f.bulk(2, 102).report.is_none());
    let notices = f.sink.0.lock();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].0.get(), 30);
    let body = log_text(&notices[0].1);
    assert!(body.contains("Automod cleanup"), "{body}");
    assert!(body.contains("**Deleted:** 2"), "{body}");
    assert!(body.contains("<#1> 1, <#2> 1"), "{body}");
    assert!(!body.contains("<#3>"), "{body}");
    assert!(!body.contains("<#4>"), "{body}");
}

#[tokio::test]
async fn purge_preserves_other_users_and_unknown_or_out_of_window_messages() {
    let f = Fixture::new().await;
    let cleanup = f.begin().await.unwrap();
    f.remember(12, 1, 101);
    f.remember(12, 2, 102);
    f.app.recent_messages.remember(
        GUILD,
        SUBJECT,
        3,
        104,
        BAN_REQUESTED_AT_MS - i64::from(PURGE_WINDOW_SECS) * 2 * 1_000,
    );
    cleanup.begin_purge(PURGE_WINDOW_SECS, BAN_REQUESTED_AT_MS);
    for report in [
        f.single(1, 101),
        f.bulk(2, 102).report,
        f.single(3, 103),
        f.single(3, 104),
    ] {
        assert_eq!(report.unwrap().event, "message_delete");
    }
}

#[tokio::test]
async fn planned_restart_flushes_individual_notices_and_replacement_has_no_claims() {
    let f = Fixture::new().await;
    let cleanup = f.begin().await.unwrap();
    f.rest(&cleanup, 1, 101).await;
    f.remember(SUBJECT, 2, 102);
    cleanup.begin_purge(PURGE_WINDOW_SECS, BAN_REQUESTED_AT_MS);
    assert!(f.single(2, 102).is_none());
    drop(cleanup);

    f.app.activation.begin_shutdown();
    flush(&f.app, &f.sink, true).await;
    flush(&f.app, &f.sink, true).await;
    let notices = f.notices();
    assert_eq!(notices.len(), 2);
    assert!(
        notices
            .iter()
            .all(|body| body.contains("Automod message deleted"))
    );
    let restarted = Fixture::new().await;
    assert_eq!(restarted.single(2, 102).unwrap().event, "message_delete");
}

#[tokio::test]
async fn abrupt_restart_recovers_confirmed_deletes_once_as_individual_notices() {
    let f = Fixture::new().await;
    f.enroll().await;
    let cleanup = f.begin().await.unwrap();
    f.rest(&cleanup, 1, 101).await;
    f.remember(SUBJECT, 2, 102);
    cleanup.begin_purge(PURGE_WINDOW_SECS, BAN_REQUESTED_AT_MS);
    let observation = claim_cleanup_gateway(
        &f.app,
        GuildId::new(GUILD),
        ChannelId::new(2),
        MessageId::new(102),
        None,
        GatewayDeleteOrigin::Bulk,
    )
    .unwrap();
    persist_cleanup_observations(&f.app, &[observation]).await;
    cleanup.failed(3, 103, "missing permission");
    let path = Arc::clone(&f.path);
    drop(cleanup);
    assert!(f.notices().is_empty());
    drop(f); // close the original state and database without a shutdown flush

    // Recovery is still needed if an admin disables grouping before restarting.
    let mut cfg = crate::config::BotProcessConfig::default();
    cfg.log.group_automod_cleanup_deletes = false;
    let restarted = BotState::new(cfg, db::Db::open(&path.0, 2).unwrap()).unwrap();
    restarted.activation.mark_lock_held(true);
    let sink = Sink::default();
    let (last, retry) = recover_cleanup_page(&restarted, &sink, 0).await.unwrap();
    assert!(last.is_some() && !retry);
    assert_eq!(
        recover_cleanup_page(&restarted, &sink, 0).await.unwrap(),
        (None, false)
    );
    let notices: Vec<_> = sink
        .0
        .lock()
        .iter()
        .map(|(_, payload)| log_text(payload))
        .collect();
    assert_eq!(notices.len(), 2, "{notices:?}");
    assert!(
        notices
            .iter()
            .any(|text| text.contains("Automod message deleted") && text.contains("<#1>")),
        "{notices:?}"
    );
    assert!(
        notices
            .iter()
            .any(|text| text.contains("Message deleted") && text.contains("<#2>")),
        "{notices:?}"
    );
    assert!(
        notices
            .iter()
            .all(|text| !text.contains("**Deleted:**") && !text.contains("<#3>")),
        "{notices:?}"
    );
}

#[tokio::test]
async fn a_summary_dispatched_before_an_abrupt_restart_is_not_replayed() {
    let f = Fixture::new().await;
    f.enroll().await;
    let cleanup = f.begin().await.unwrap();
    f.rest(&cleanup, 1, 101).await;
    let path = Arc::clone(&f.path);
    drop(cleanup);
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(10)).await;
    tokio::time::resume();
    let sink = Arc::new(FailsOrBlocks {
        response: SummaryResponse::Blocked,
        ..Default::default()
    });
    let worker = tokio::spawn({
        let app = Arc::clone(&f.app);
        let sink = Arc::clone(&sink);
        async move { flush(&app, sink.as_ref(), false).await }
    });
    tokio::time::timeout(Duration::from_secs(5), sink.entered.notified())
        .await
        .unwrap();
    assert_eq!(sink.rejected.lock().len(), 1);
    worker.abort();
    assert!(worker.await.unwrap_err().is_cancelled());
    drop(f);

    let restarted = BotState::new(Default::default(), db::Db::open(&path.0, 2).unwrap()).unwrap();
    restarted.activation.mark_lock_held(true);
    let recovery = Sink::default();
    assert_eq!(
        recover_cleanup_page(&restarted, &recovery, 0)
            .await
            .unwrap(),
        (None, false)
    );
    assert!(recovery.0.lock().is_empty());
}

#[tokio::test]
async fn interrupted_claim_reply_is_retried_or_recovered_with_one_post() {
    use db::TEST_CLEANUP_CLAIM_COMMITTED;
    use std::sync::atomic::Ordering;

    for restart in [false, true] {
        let f = Fixture::new().await;
        f.enroll().await;
        let cleanup = f.begin().await.unwrap();
        f.rest(&cleanup, 1, 101).await;
        drop(cleanup);
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(10)).await;
        tokio::time::resume();

        let (http, posts, server) = scripted_discord_proxy(vec![ScriptedHttpReply {
            status: 200,
            headers: "",
            body: "{}",
        }])
        .await;
        let http = Arc::new(http);
        let committed = Arc::new(tokio::sync::Notify::new());
        let worker = tokio::spawn(TEST_CLEANUP_CLAIM_COMMITTED.scope(Arc::clone(&committed), {
            let app = Arc::clone(&f.app);
            let http = Arc::clone(&http);
            async move { flush(&app, http.as_ref(), false).await }
        }));
        tokio::time::timeout(Duration::from_secs(5), committed.notified())
            .await
            .unwrap();
        assert_eq!(posts.load(Ordering::SeqCst), 0);
        worker.abort();
        assert!(worker.await.unwrap_err().is_cancelled());

        if restart {
            let path = Arc::clone(&f.path);
            drop(f);
            let restarted =
                BotState::new(Default::default(), db::Db::open(&path.0, 2).unwrap()).unwrap();
            restarted.activation.mark_lock_held(true);
            let recovered = recover_cleanup_page(&restarted, http.as_ref(), 0)
                .await
                .unwrap();
            assert!(recovered.0.is_some() && !recovered.1);
            assert_eq!(
                recover_cleanup_page(&restarted, http.as_ref(), 0)
                    .await
                    .unwrap(),
                (None, false)
            );
        } else {
            flush(&f.app, http.as_ref(), false).await;
            flush(&f.app, http.as_ref(), false).await;
        }
        assert_eq!(posts.load(Ordering::SeqCst), 1, "restart={restart}");
        server.abort();
    }
}

#[tokio::test]
async fn recovered_delete_cannot_use_rejoined_membership_after_admission() {
    use std::future::Future;

    for event in ["message_delete", "message_bulk_delete"] {
        let f = Fixture::new().await;
        let old = f.enroll().await;
        let cleanup = f.begin().await.unwrap();
        db::delete_log_channel(&f.app.db, GUILD as i64, "message_delete")
            .await
            .unwrap();
        db::upsert_log_channel(&f.app.db, GUILD as i64, event, DESTINATION as i64)
            .await
            .unwrap();
        f.rest(&cleanup, 1, 101).await;
        drop(cleanup);
        let restarted =
            BotState::new(Default::default(), db::Db::open(&f.path.0, 2).unwrap()).unwrap();
        restarted.activation.mark_lock_held(true);
        let records =
            db::recovered_cleanup_deletes(&restarted.db, restarted.activation.instance().into(), 0)
                .await
                .unwrap();
        let [(_, record)] = records.as_slice() else {
            panic!("expected one recovered delete");
        };
        assert_eq!(record.enrollment_id.as_deref(), Some(old.id.as_str()));
        let notice = IndividualCleanup::from(record);
        let cfg = restarted.configs.get(&restarted.db, GUILD).await.unwrap();
        let slots = &restarted.log_delivery_slots;
        let held = slots
            .acquire_many(slots.available_permits().try_into().unwrap())
            .await
            .unwrap();
        let send = notice.emit(&restarted, &f.sink, &cfg, None, "automod_delete");
        tokio::pin!(send);
        let queued =
            std::future::poll_fn(|cx| std::task::Poll::Ready(send.as_mut().poll(cx))).await;
        assert!(queued.is_pending(), "{event}");

        db::retire_guild_enrollment(&restarted.db, old.guild_id, old.joined_at_ns)
            .await
            .unwrap();
        let new = db::enroll_guild(&restarted.db, old.guild_id, old.joined_at_ns + 1)
            .await
            .unwrap()
            .unwrap();
        assert_ne!(new.id, old.id);
        db::upsert_log_channel(&restarted.db, new.guild_id, event, 30)
            .await
            .unwrap();
        restarted.configs.invalidate();
        drop(held);

        assert!(!send.await, "{event}");
        assert!(f.notices().is_empty(), "{event}");
    }
}

#[tokio::test]
async fn bulk_only_cleanup_fallback_counts_user_filtered_deletes() {
    let f = Fixture::new().await;
    db::delete_log_channel(&f.app.db, GUILD as i64, "message_delete")
        .await
        .unwrap();
    let bulk_destination = 30;
    db::upsert_log_channel(
        &f.app.db,
        GUILD as i64,
        "message_bulk_delete",
        bulk_destination,
    )
    .await
    .unwrap();
    f.set_filter(
        "message_bulk_delete",
        db::LogFilter {
            users: vec![SUBJECT.to_string()],
            channels: vec![],
        },
    )
    .await;
    let cleanup = f.begin().await.unwrap();
    f.rest(&cleanup, 1, 101).await;

    tokio::time::pause();
    tokio::time::advance(MAX_LIFETIME).await;
    flush(&f.app, &f.sink, false).await;
    let notices = f.sink.0.lock();
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert_eq!(notices[0].0.get(), bulk_destination as u64);
    let body = log_text(&notices[0].1);
    assert!(body.contains("1 excluded by user filter"), "{body}");
    assert!(!body.contains("Message 101"), "{body}");
}

#[derive(Default)]
enum SummaryResponse {
    #[default]
    Lost,
    Blocked,
    Rejected(serenity::http::ErrorResponse),
}

#[derive(Default)]
struct FailsOrBlocks {
    rejected: Mutex<Vec<String>>,
    response: SummaryResponse,
    entered: tokio::sync::Notify,
}

impl FailsOrBlocks {
    async fn reject(status: u16, code: isize) -> Self {
        let err = fixture_discord_http_error(status, code).await;
        let serenity::Error::Http(serenity::http::HttpError::UnsuccessfulRequest(response)) = err
        else {
            panic!("expected a definite fixture rejection: {err}")
        };
        Self {
            response: SummaryResponse::Rejected(response),
            ..Default::default()
        }
    }
}

#[serenity::async_trait]
impl LogDelivery for FailsOrBlocks {
    async fn send(&self, _: ChannelId, message: CreateMessage) -> anyhow::Result<()> {
        self.rejected
            .lock()
            .push(log_text(&serde_json::to_value(message)?));
        self.entered.notify_one();
        match &self.response {
            SummaryResponse::Lost => {
                anyhow::bail!("fixture lost the response after accepting the message")
            }
            SummaryResponse::Blocked => std::future::pending().await,
            SummaryResponse::Rejected(error) => Err(serenity::Error::Http(
                serenity::http::HttpError::UnsuccessfulRequest(error.clone()),
            )
            .into()),
        }
    }
}

#[tokio::test]
async fn retry_keeps_absorbed_delete_after_both_sends_fail() {
    let f = Fixture::new().await;
    let cleanup = f.begin().await.unwrap();
    f.rest(&cleanup, 1, 101).await;
    drop(cleanup);
    let reject = FailsOrBlocks::reject(400, 50035).await;

    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(10)).await;
    flush(&f.app, &reject, false).await;
    {
        let rejected = reject.rejected.lock();
        assert_eq!(rejected.len(), 2, "{rejected:?}");
        assert!(rejected[0].contains("Automod cleanup"));
        assert!(rejected[1].contains("Automod message deleted"));
    }
    assert!(
        f.single(1, 101).is_none(),
        "queued fallback still owns the echo"
    );
    f.settle().await;
    assert_eq!(f.notices().len(), 1);
    assert!(f.notices()[0].contains("Automod message deleted"));
    f.settle().await;
    assert_eq!(f.notices().len(), 1);
}

#[tokio::test]
async fn ambiguous_summary_never_retries_or_expands_to_individual_logs() {
    for response in [SummaryResponse::Lost, SummaryResponse::Blocked] {
        let f = Fixture::new().await;
        let cleanup = f.begin().await.unwrap();
        for (channel, message) in [(1, 101), (2, 102), (3, 103)] {
            f.rest(&cleanup, channel, message).await;
        }
        cleanup.failed(4, 104, "missing permission");
        drop(cleanup);

        let sink = FailsOrBlocks {
            response,
            ..Default::default()
        };
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(10)).await;
        flush(&f.app, &sink, false).await;
        {
            let captured = sink.rejected.lock();
            assert_eq!(captured.len(), 1, "{captured:?}");
            assert!(captured[0].contains("**Deleted:** 3"));
            assert!(captured[0].contains("**Delete failures:** 1"));
        }
        f.settle().await;
        f.app.activation.begin_shutdown();
        flush(&f.app, &f.sink, true).await;
        assert!(f.notices().is_empty());
        assert!(f.app.cleanup_incidents.inner.lock().pending.is_empty());
        assert!(f.single(1, 101).is_none());
        tokio::time::resume();
    }
}
