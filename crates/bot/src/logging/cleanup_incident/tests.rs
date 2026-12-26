use super::*;
use crate::logging::tests::log_text;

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
async fn a_claim_interrupted_before_its_first_request_is_recovered_with_one_notice() {
    use db::TEST_CLEANUP_CLAIM_COMMITTED;

    let f = Fixture::new().await;
    f.enroll().await;
    let cleanup = f.begin().await.unwrap();
    f.rest(&cleanup, 1, 101).await;
    drop(cleanup);
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(10)).await;
    tokio::time::resume();
    let committed = Arc::new(tokio::sync::Notify::new());
    // Stop the worker after its claim is saved but before it sends anything.
    tokio::select! {
        () = committed.notified() => {}
        () = TEST_CLEANUP_CLAIM_COMMITTED
            .scope(Arc::clone(&committed), flush(&f.app, &f.sink, false)) =>
        {
            panic!("the flush finished without saving a claim")
        }
    }
    assert!(f.notices().is_empty());
    let path = Arc::clone(&f.path);
    drop(f);

    let restarted = BotState::new(Default::default(), db::Db::open(&path.0, 2).unwrap()).unwrap();
    restarted.activation.mark_lock_held(true);
    let sink = Sink::default();
    let (last, retry) = recover_cleanup_page(&restarted, &sink, 0).await.unwrap();
    assert!(last.is_some() && !retry);
    assert_eq!(
        recover_cleanup_page(&restarted, &sink, 0).await.unwrap(),
        (None, false)
    );
    assert_eq!(sink.0.lock().len(), 1);
}

#[derive(Default)]
struct BlockedSink {
    received: Mutex<Vec<CreateMessage>>,
    entered: tokio::sync::Notify,
}

#[serenity::async_trait]
impl LogDelivery for BlockedSink {
    async fn send(&self, _: ChannelId, message: CreateMessage) -> anyhow::Result<()> {
        self.received.lock().push(message);
        self.entered.notify_one();
        std::future::pending().await
    }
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
    let sink = Arc::new(BlockedSink::default());
    let worker = tokio::spawn({
        let app = Arc::clone(&f.app);
        let sink = Arc::clone(&sink);
        async move { flush(&app, sink.as_ref(), false).await }
    });
    tokio::time::timeout(Duration::from_secs(5), sink.entered.notified())
        .await
        .unwrap();
    assert_eq!(sink.received.lock().len(), 1);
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
