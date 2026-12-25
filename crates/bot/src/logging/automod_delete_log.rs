use super::tests::replay_snapshot;
use super::*;
use crate::automod_delete_marks::UnconfirmedMarkRemoval::{Removed, ReplayPlainDelete};
use crate::automod_delete_marks::{
    AutomodDeleteRoutes, AutomodSettlement, DeleteDisposition, MAX_AUTOMOD_DELETE_MARKS,
    PreparedAutomodDelete, UnconfirmedMarkRemoval, UnconfirmedRemoval,
};
use crate::config::BotProcessConfig;
use crate::db::Db;
use crate::snapshot_capture::peel_automod_bulk_chunk;
use crate::state::BotState;
use jmodguard::db::SqlExecutor;
use serenity::model::id::{ChannelId, GuildId, MessageId};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

struct Fixture {
    app: Arc<BotState>,
    path: std::path::PathBuf,
}

impl Fixture {
    fn new() -> Self {
        Self::open(fixture_path())
    }

    fn open(path: std::path::PathBuf) -> Self {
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

    fn fixture(&self) -> Fixture {
        let path = fixture_path();
        self.copy_to(&path);
        Fixture::open(path)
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

impl Sink {
    fn bodies(&self) -> Vec<String> {
        self.messages
            .lock()
            .iter()
            .map(|(channel, body)| format!("{channel} {body}"))
            .collect()
    }

    #[track_caller]
    fn assert_none(&self, label: &str) {
        let bodies = self.bodies();
        assert!(bodies.is_empty(), "{label}: {bodies:?}");
    }

    /// Exactly one report was sent, to `channel`, with every `present` text and no `absent` text.
    #[track_caller]
    fn assert_one(&self, label: &str, channel: u64, present: &[&str], absent: &[&str]) {
        let bodies = self.bodies();
        assert_eq!(bodies.len(), 1, "{label}: {bodies:?}");
        assert_eq!(self.messages.lock()[0].0.get(), channel, "{label}");
        for text in present {
            assert!(bodies[0].contains(text), "{label}, no {text}: {bodies:?}");
        }
        for text in absent {
            assert!(!bodies[0].contains(text), "{label}, {text}: {bodies:?}");
        }
    }
}

const GUILD: GuildId = GuildId::new(789);
const SOURCE: ChannelId = ChannelId::new(456);
const PENDING: &[MessageId] = &[MessageId::new(123)];
const AUTOMOD_AND_PLAIN: &[(&str, i64)] = &[("automod_delete", 901), ("message_delete", 902)];
const BULK_ONLY: &[(&str, i64)] = &[("message_bulk_delete", 903)];
const IGNORE_AUTHOR: &str = r#"{"users":["42"],"channels":[]}"#;
const AUTOMOD_TITLE: &str = "Automod message deleted";

fn badword(message: u64) -> AutomodDeleteContext<'static> {
    AutomodDeleteContext {
        guild_id: 789,
        channel: 456,
        message,
        rule_id: "badword",
        rule_name: "Bad words",
        reason: "",
    }
}

fn owned(ctx: AutomodDeleteContext<'_>) -> OwnedAutomodDeleteContext {
    OwnedAutomodDeleteContext {
        guild_id: ctx.guild_id,
        channel: ctx.channel,
        message: ctx.message,
        rule_id: ctx.rule_id.into(),
        rule_name: ctx.rule_name.into(),
        reason: ctx.reason.into(),
    }
}

/// A snapshot without an observation gap. `replay_snapshot` is the same row with one.
fn sample_retained(content: &str) -> MessageSnapshot {
    MessageSnapshot {
        continuous: true,
        ..replay_snapshot(content)
    }
}

impl Fixture {
    async fn route(&self, routes: &[(&str, i64)]) {
        for (event, channel) in routes {
            db::upsert_log_channel(&self.app.db, 789, event, *channel)
                .await
                .unwrap();
        }
        self.app.invalidate_configs();
    }

    async fn filter(&self, event: &'static str, data: &'static str) {
        self.app
            .db
            .with_conn(move |conn| {
                conn.execute_bounded(
                    "INSERT INTO log_filters(guild_id,event_type,data) VALUES(789,?1,?2)",
                    db::params![event, data],
                    65_536,
                )?;
                Ok(())
            })
            .await
            .unwrap();
        self.app.invalidate_configs();
    }

    fn prepare(&self, ctx: AutomodDeleteContext<'_>) -> PreparedAutomodDelete {
        self.app.automod_delete_marks.prepare_delete(
            ctx.guild_id,
            ctx.channel,
            ctx.message,
            ctx.rule_id,
            ctx.rule_name,
            ctx.reason,
        )
    }

    fn confirm(
        &self,
        prepared: &PreparedAutomodDelete,
        ctx: AutomodDeleteContext<'_>,
    ) -> Option<AutomodSettlement> {
        self.app.automod_delete_marks.confirm_prepared(
            prepared,
            AutomodDeleteRoutes::default(),
            ctx,
        )
    }

    /// REST succeeds before the gateway delete arrives.
    fn confirmed(&self, ctx: AutomodDeleteContext<'_>) {
        assert!(self.confirm(&self.prepare(ctx), ctx).is_none());
    }

    fn holds_mark(&self, message: u64) -> bool {
        let marks = self.app.automod_delete_marks.inner.lock();
        marks.contains(789, 456, message)
    }

    /// Fills `maps` correlation maps, live marks first and then overflow rows,
    /// with other messages. Returns the attempt for message 0.
    fn fill_marks(&self, maps: u64) -> PreparedAutomodDelete {
        let filler = |message| {
            self.prepare(AutomodDeleteContext {
                rule_id: "filler",
                rule_name: "Filler",
                ..badword(message)
            })
        };
        let first = filler(0);
        for message in 1..MAX_AUTOMOD_DELETE_MARKS as u64 * maps {
            filler(message);
        }
        first
    }

    fn observe(&self, message: u64, retained: Option<&MessageSnapshot>) -> Option<MessageReport> {
        observed_delete_report(&self.app, GUILD, SOURCE, MessageId::new(message), retained)
    }

    async fn emit(&self, sink: &Sink, report: MessageReport) -> Delivery {
        emit_to(&self.app, sink, report.guild_id, report.event, report.vars).await
    }

    async fn complete(
        &self,
        sink: &Sink,
        prepared: &PreparedAutomodDelete,
        ctx: AutomodDeleteContext<'_>,
    ) {
        complete_prepared_automod_delete(&self.app, sink, prepared, ctx).await;
    }

    async fn emit_settlement(
        &self,
        sink: &Sink,
        settlement: &AutomodSettlement,
        fallback_to_bulk: bool,
    ) {
        let ctx = AutomodDeleteContext {
            rule_id: &settlement.rule_id,
            rule_name: &settlement.rule_name,
            reason: &settlement.reason,
            ..badword(123)
        };
        let retained = settlement.retained.as_ref();
        emit_reconciled_automod_delete(&self.app, sink, ctx, retained, fallback_to_bulk).await;
    }

    #[track_caller]
    fn rest_failed(
        &self,
        message: u64,
        prepared: &PreparedAutomodDelete,
        action: UnconfirmedMarkRemoval,
    ) -> UnconfirmedRemoval {
        let removal =
            self.app
                .automod_delete_marks
                .remove_unconfirmed(789, 456, message, prepared.attempt);
        assert_eq!(removal.action, action, "message {message}");
        removal
    }

    async fn replay(&self, sink: &Sink, message: u64, removal: &UnconfirmedRemoval) {
        let id = MessageId::new(message);
        replay_unconfirmed_plain_delete(&self.app, sink, GUILD, SOURCE, id, removal).await;
    }

    fn uncertain_settlement(&self, prepared: &PreparedAutomodDelete) -> Option<AutomodSettlement> {
        self.app
            .automod_delete_marks
            .take_uncertain_gateway_settlement(789, 456, 123, prepared.attempt)
    }

    /// Runs one bulk chunk that holds only message 123.
    fn peel_one(&self, individual_route: bool) -> BulkTranscript {
        let mut transcript = BulkTranscript::new(1);
        let peeled = peel_automod_bulk_chunk(
            &self.app,
            GUILD,
            SOURCE,
            PENDING,
            &mut transcript,
            individual_route,
        );
        assert!(peeled.is_empty());
        let kept = if individual_route { &[] } else { PENDING };
        assert_eq!(transcript.pending_automod, kept);
        assert_eq!(transcript.total, kept.len());
        transcript
    }

    async fn settle_bulk(&self, sink: &Sink, outcome: BulkDeliveryOutcome) {
        settle_bulk_delivery(&self.app, sink, GUILD, SOURCE, PENDING, outcome).await;
    }

    /// Polls `send` until it is the one report waiting for a delivery slot.
    async fn poll_until_queued(&self, send: Pin<&mut impl Future<Output = ()>>) {
        let waiters = &self.app.log_delivery_waiters;
        tokio::select! {
            _ = send => panic!("report completed before admission"),
            _ = tokio::time::timeout(Duration::from_secs(2), async {
                while waiters.available_permits() == 128 {
                    tokio::task::yield_now().await;
                }
            }) => assert_eq!(waiters.available_permits(), 127),
        }
    }
}

#[tokio::test]
async fn confirmed_mark_relabels_only_its_own_gateway_delete_once() {
    let core = CoreTemplate::new();
    for (message, rule_id, rule_name) in [(123, "badword", "Bad words"), (10, "invite", "Invites")]
    {
        let f = core.fixture();
        // Without an automod_delete channel the report falls back to message_delete.
        f.route(&[("message_delete", 456)]).await;
        // An unrelated delete, or any delete after a restart, has no mark.
        assert!(!f.app.automod_delete_marks.inner.lock().contains(1, 2, 3));
        for (guild, channel, id) in [(1, 2, 3), (789, 456, 999)] {
            let (guild, channel) = (GuildId::new(guild), ChannelId::new(channel));
            let report = observed_delete_report(&f.app, guild, channel, MessageId::new(id), None)
                .expect("plain delete");
            assert_eq!(report.event, "message_delete", "{id}");
        }

        f.confirmed(AutomodDeleteContext {
            rule_id,
            rule_name,
            ..badword(message)
        });
        let report = f.observe(message, None).expect("automod report");
        assert_eq!(report.event, "automod_delete");
        assert_eq!(report.vars["rule"], rule_name);
        let sink = Sink::default();
        assert_eq!(f.emit(&sink, report).await, Delivery::Sent);
        sink.assert_one(rule_id, 456, &[rule_name], &[]);
        for (plain, label) in [(message, "second echo"), (message + 1, "bulk sibling")] {
            let report = f.observe(plain, None).expect(label);
            assert_eq!(report.event, "message_delete", "{rule_id} {label}");
        }
    }
}

#[tokio::test]
async fn gateway_first_delete_logs_one_automod_report_after_rest_success() {
    let core = CoreTemplate::new();
    for (rule_id, rule_name, text) in [
        ("badword", "Bad words", None),
        ("repeated_text", "Repeated text", None),
        ("badword", "Bad words", Some("kept through settlement")),
    ] {
        let f = core.fixture();
        f.route(&[("automod_delete", 456)]).await;
        let ctx = AutomodDeleteContext {
            rule_id,
            rule_name,
            ..badword(123)
        };
        let prepared = f.prepare(ctx);
        let retained = text.map(sample_retained);
        assert!(f.observe(123, retained.as_ref()).is_none());
        assert!(f.holds_mark(123));
        let settlement = f.confirm(&prepared, ctx).expect("REST success reconciles");
        assert_eq!(settlement.rule_id, rule_id);
        let sink = Sink::default();
        f.emit_settlement(&sink, &settlement, false).await;
        let content = text.unwrap_or("unavailable (not captured)");
        sink.assert_one(rule_name, 456, &[rule_name, content], &[]);
        assert!(!f.holds_mark(123));
    }
}

#[tokio::test]
async fn gateway_first_delete_replays_one_plain_report_without_rest_success() {
    const PLAIN: &[(&str, i64)] = &[("message_delete", 456)];
    let core = CoreTemplate::new();
    // `text` is the snapshot content and coverage the report must show.
    let uncaptured = ["unavailable (not captured)", "observation unavailable"];
    for (label, routes, channel, retained, uncertain, text) in [
        ("failed", PLAIN, 456, None, false, uncaptured),
        (
            "failed with a snapshot",
            PLAIN,
            456,
            Some(sample_retained("plain replay body")),
            false,
            ["plain replay body", "later edits may be missing"],
        ),
        (
            "uncertain",
            AUTOMOD_AND_PLAIN,
            902,
            Some(replay_snapshot("after uncertain REST")),
            true,
            ["after uncertain REST", "observation gap or restart"],
        ),
        (
            "external bulk",
            AUTOMOD_AND_PLAIN,
            902,
            None,
            true,
            uncaptured,
        ),
    ] {
        let f = core.fixture();
        f.route(routes).await;
        let prepared = f.prepare(badword(123));
        if label == "external bulk" {
            let ids = [MessageId::new(123), MessageId::new(124)];
            let mut transcript = BulkTranscript::new(2);
            let peeled =
                peel_automod_bulk_chunk(&f.app, GUILD, SOURCE, &ids, &mut transcript, true);
            assert!(
                peeled.is_empty(),
                "an external bulk delete is not this bot's confirmed delete"
            );
        } else {
            assert!(f.observe(123, retained.as_ref()).is_none(), "{label}");
        }
        if uncertain {
            assert!(f.uncertain_settlement(&prepared).is_none(), "{label}");
        }
        let removal = f.rest_failed(123, &prepared, ReplayPlainDelete);
        assert!(removal.released_settlement.is_none(), "{label}");
        let sink = Sink::default();
        f.replay(&sink, 123, &removal).await;
        let present = ["Message deleted", text[0], text[1]];
        sink.assert_one(label, channel, &present, &[AUTOMOD_TITLE]);
        assert_eq!(
            sink.messages.lock()[0].1["embeds"][0]["fields"][4]["name"],
            "💬 Last observed text",
            "{label}"
        );
    }
}

#[tokio::test]
async fn automod_delete_fallback_inherits_message_delete_ignore_filter() {
    let f = Fixture::new();
    f.route(&[("message_delete", 456)]).await;
    f.filter("message_delete", IGNORE_AUTHOR).await;
    f.confirmed(badword(123));
    let mut report = f.observe(123, None).expect("report");
    assert_eq!(report.event, "automod_delete");
    report.vars.insert("user_id".into(), "42".into());
    let sink = Sink::default();
    assert_eq!(f.emit(&sink, report).await, Delivery::Unconfigured);
    sink.assert_none("ignored author");
}

#[tokio::test]
async fn ambiguous_bulk_log_survives_ttl_without_a_second_report() {
    let f = Fixture::new();
    f.route(BULK_ONLY).await;
    let prepared = f.prepare(badword(123));
    let marks = &f.app.automod_delete_marks;
    let (_, reserved) = marks.observe_and_reserve_bulk_delete(789, 456, 123, None, true);
    assert!(reserved);
    assert!(
        marks
            .finish_bulk_delivery(789, 456, &[123], BulkDeliveryOutcome::Ambiguous)
            .is_empty()
    );
    // The paused clock starts at the settled delivery; prune past its TTL.
    tokio::time::pause();
    let settled = tokio::time::Instant::now().into_std();
    marks.prune_at(settled + std::time::Duration::from_secs(10 * 60 + 5));
    assert!(marks.bulk_log_contains(789, 456, 123));
    let removal = f.rest_failed(123, &prepared, ReplayPlainDelete);
    assert!(removal.covered_by_bulk);
    let sink = Sink::default();
    f.replay(&sink, 123, &removal).await;
    sink.assert_none("TTL dropped the ambiguous bulk row and a second report was emitted");
    assert!(marks.bulk_log_contains(789, 456, 123));
}

#[tokio::test]
async fn saturated_delivery_slots_retry_a_bounded_number_of_reconciled_payloads() {
    use std::sync::atomic::Ordering;
    let f = Fixture::new();
    f.route(&[("automod_delete", 901)]).await;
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
            owned(badword(message)),
            Some(sample_retained("queued-snapshot")),
            false,
        );
    }
    sink.assert_none("every delivery slot is held");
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

#[tokio::test]
async fn bulk_owner_does_not_emit_again_when_an_individual_route_appears() {
    let f = Fixture::new();
    f.route(BULK_ONLY).await;
    let prepared = f.prepare(badword(123));
    let transcript = f.peel_one(false);
    f.route(&[("automod_delete", 901)]).await;
    let sink = Sink::default();
    begin_bulk_delivery(&f.app, GUILD, SOURCE, &transcript.pending_automod);
    let outcome = emit_retained_bulk_to(&f.app, &sink, GUILD, SOURCE, transcript).await;
    assert_eq!(outcome, BulkDeliveryOutcome::Delivered);
    f.settle_bulk(&sink, outcome).await;
    assert!(
        f.confirm(&prepared, badword(123)).is_none(),
        "a delivered bulk transcript must keep the only report"
    );
    sink.assert_one("delivered bulk", 903, &[], &[AUTOMOD_TITLE]);
}

#[tokio::test]
async fn inflight_bulk_releases_one_automod_report_only_if_the_send_fails() {
    let f = Fixture::new();
    f.route(BULK_ONLY).await;
    let prepared = f.prepare(badword(123));
    f.peel_one(false);
    f.route(&[("automod_delete", 901)]).await;
    assert!(f.confirm(&prepared, badword(123)).is_none());
    let sink = Sink::default();
    f.settle_bulk(&sink, BulkDeliveryOutcome::Failed).await;
    sink.assert_one("failed bulk", 901, &["Bad words", "`badword`"], &[]);
}

#[tokio::test]
async fn overlapping_saturated_attempts_share_one_report() {
    let ctx = badword(50_000);
    let core = CoreTemplate::new();
    // Each step settles one of the two attempts; `true` is REST success.
    for (steps, succeeded) in [
        ([(1, true), (0, false)], true),
        ([(0, false), (1, true)], true),
        ([(0, false), (1, false)], false),
    ] {
        let label = format!("{steps:?}");
        let f = core.fixture();
        f.route(AUTOMOD_AND_PLAIN).await;
        f.fill_marks(1);
        let attempts = [f.prepare(ctx), f.prepare(ctx)];
        for prepared in &attempts {
            assert_eq!(prepared.disposition, DeleteDisposition::Unmarked);
        }
        assert!(
            f.observe(ctx.message, None).is_none(),
            "one gateway delete stays pending until an attempt settles"
        );
        let sink = Sink::default();
        for (index, success) in steps {
            if success {
                f.complete(&sink, &attempts[index], ctx).await;
                continue;
            }
            // Only the last of two failures replays the plain delete.
            let action = if index == 1 {
                ReplayPlainDelete
            } else {
                Removed
            };
            let removal = f.rest_failed(ctx.message, &attempts[index], action);
            f.replay(&sink, ctx.message, &removal).await;
        }
        if succeeded {
            sink.assert_one(&label, 901, &["Bad words", "`badword`"], &[]);
            assert!(f.observe(ctx.message, None).is_none(), "{label}");
        } else {
            sink.assert_one(&label, 902, &["Message deleted"], &[AUTOMOD_TITLE]);
        }
    }
}

/// Snapshot expiry for queued-delivery tests. Admission checks it against the
/// real clock, so it stays far in the future; the injected settlement clock
/// reaches it while the report waits for a delivery slot.
const QUEUED_SNAPSHOT_EXPIRY_MS: i64 = 4_102_444_800_000;

fn queued_expiry_clock(
    clock: &std::sync::atomic::AtomicI64,
) -> impl FnOnce() -> chrono::DateTime<chrono::Utc> + '_ {
    || {
        chrono::DateTime::from_timestamp_millis(clock.load(std::sync::atomic::Ordering::SeqCst))
            .unwrap()
    }
}

#[tokio::test]
async fn queued_individual_delete_drops_expired_snapshot() {
    use std::sync::atomic::{AtomicI64, Ordering};
    let core = CoreTemplate::new();
    for automod in [false, true] {
        let f = core.fixture();
        f.route(&[("message_delete", 902)]).await;
        let mut retained = sample_retained("expired-snapshot-secret");
        retained.expires_at_ms = QUEUED_SNAPSHOT_EXPIRY_MS;
        let expiry_clock = AtomicI64::new(QUEUED_SNAPSHOT_EXPIRY_MS - 1);
        let sink = Sink::default();
        let held = f.app.log_delivery_slots.try_acquire_many(4).unwrap();
        let send = async {
            if automod {
                emit_reconciled_automod_delete_with(
                    &f.app,
                    &sink,
                    badword(123),
                    Some(&retained),
                    false,
                    Admission::Immediate,
                    queued_expiry_clock(&expiry_clock),
                )
                .await;
            } else {
                emit_plain_message_delete_with_clock(
                    &f.app,
                    &sink,
                    GUILD,
                    SOURCE,
                    PENDING[0],
                    Some(&retained),
                    queued_expiry_clock(&expiry_clock),
                )
                .await;
            }
        };
        tokio::pin!(send);
        f.poll_until_queued(send.as_mut()).await;
        assert!(retained.expires_at_ms > expiry_clock.load(Ordering::SeqCst));
        // The snapshot expires while the delete waits for a delivery slot.
        expiry_clock.store(retained.expires_at_ms, Ordering::SeqCst);
        drop(held);
        send.await;
        let expired = ["expired-snapshot-secret"];
        let label = format!("automod={automod}");
        sink.assert_one(&label, 902, &["123", "unavailable"], &expired);
    }
}
