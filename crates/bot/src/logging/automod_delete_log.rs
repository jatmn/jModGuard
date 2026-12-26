use super::tests::replay_snapshot;
use super::*;
use crate::config::BotProcessConfig;
use crate::db::Db;
use crate::state::BotState;
use serenity::model::id::ChannelId;
use std::sync::Arc;

struct Fixture {
    app: Arc<BotState>,
    path: std::path::PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let path = fixture_path();
        let db = Db::open(&path, 2).unwrap();
        let mut cfg = BotProcessConfig::default();
        cfg.log.discord_concurrency = 4;
        let app = BotState::new(cfg, db).unwrap();
        app.activation.mark_lock_held(true);
        Self { app, path }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", self.path.display()));
        }
        crate::tenant::remove_sidecars(&self.path);
    }
}

fn fixture_path() -> std::path::PathBuf {
    std::env::temp_dir().join(format!(
        "automod_delete_log_{:032x}",
        rand::random::<u128>()
    ))
}

/// A migrated core database built once and copied for each matrix case, so a
/// case reopens a current core instead of replaying its bootstrap.
pub(crate) struct CoreTemplate(std::path::PathBuf);

impl CoreTemplate {
    pub(crate) fn new() -> Self {
        let path = fixture_path();
        // Closing the database leaves no writer behind while its files are copied.
        drop(Db::open(&path, 2).unwrap());
        Self(path)
    }

    pub(crate) fn copy_to(&self, path: &std::path::Path) {
        std::fs::copy(&self.0, path).unwrap();
        let wal = format!("{}-wal", self.0.display());
        if std::path::Path::new(&wal).exists() {
            std::fs::copy(wal, format!("{}-wal", path.display())).unwrap();
        }
    }
}

impl Drop for CoreTemplate {
    fn drop(&mut self) {
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", self.0.display()));
        }
    }
}

#[derive(Default)]
struct Sink {
    messages: parking_lot::Mutex<Vec<(ChannelId, serde_json::Value)>>,
    sent: tokio::sync::Notify,
}

#[serenity::async_trait]
impl LogDelivery for Sink {
    async fn send(&self, channel: ChannelId, message: CreateMessage) -> anyhow::Result<()> {
        self.messages
            .lock()
            .push((channel, serde_json::to_value(message)?));
        self.sent.notify_one();
        Ok(())
    }
}

#[tokio::test]
async fn saturated_delivery_slots_retry_a_bounded_number_of_reconciled_payloads() {
    use std::sync::atomic::Ordering;
    let f = Fixture::new();
    db::upsert_log_channel(&f.app.db, 789, "automod_delete", 901)
        .await
        .unwrap();
    f.app.invalidate_configs();
    // Load the real route before pausing so time cannot advance while the
    // unrelated database runtime is still loading the initial configuration.
    f.app.configs.get(&f.app.db, 789).await.unwrap();
    tokio::time::pause();
    let held = Arc::clone(&f.app.log_delivery_slots)
        .try_acquire_many_owned(4)
        .unwrap();
    let sink = Arc::new(Sink::default());
    for message in 1..=130 {
        spawn_reconciled_automod_delete(
            Arc::clone(&f.app),
            Arc::clone(&sink),
            OwnedAutomodDeleteContext {
                guild_id: 789,
                channel: 456,
                message,
                rule_id: "badword".into(),
                rule_name: "Bad words".into(),
                reason: String::new(),
            },
            Some(replay_snapshot("queued-snapshot")),
            false,
        );
    }
    assert!(
        sink.messages.lock().is_empty(),
        "every delivery slot is held"
    );
    assert_eq!(
        f.app.log_delivery_failures.load(Ordering::Relaxed),
        2,
        "only reports beyond the 128 waiting-report budget should drop"
    );
    // With paused time, the timeout elapses once the spawned workers are
    // waiting on the held slots.
    assert!(
        tokio::time::timeout(Duration::from_millis(1), sink.sent.notified())
            .await
            .is_err()
    );
    drop(held);
    tokio::time::timeout(Duration::from_secs(5), async {
        while sink.messages.lock().len() < 128 {
            sink.sent.notified().await;
        }
    })
    .await
    .expect("queued reports should send when delivery slots free");
    let sent = sink.messages.lock();
    assert_eq!(sent.len(), 128);
    assert_eq!(
        f.app.log_delivery_failures.load(Ordering::Relaxed),
        2,
        "releasing delivery slots should not drop any queued reports"
    );
    assert!(
        sent.iter()
            .all(|(channel, body)| *channel == ChannelId::new(901)
                && body.to_string().contains("queued-snapshot"))
    );
}
