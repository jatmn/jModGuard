use super::tests::replay_snapshot;
use super::*;
use crate::automod_delete_marks::UnconfirmedMarkRemoval::{Removed, ReplayPlainDelete};
use crate::automod_delete_marks::{
    AutomodDeleteRoutes, AutomodSettlement, DeleteDisposition, MAX_AUTOMOD_DELETE_MARKS,
    PreparedAutomodDelete, UnconfirmedMarkRemoval, UnconfirmedRemoval,
};
use crate::config::BotProcessConfig;
use crate::db::Db;
use crate::snapshot_capture::{acquire_report_slot, peel_automod_bulk_chunk};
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
const IGNORE_CHANNEL: &str = r#"{"users":[],"channels":["456"]}"#;
const AUTOMOD_TITLE: &str = "Automod message deleted";
const BULK_BODY: &str = "bulk fallback body";
const BULK_DETAILS: &str = "last observed: bulk fallback body";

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

    fn hold_report_slots(&self) -> Vec<tokio::sync::OwnedSemaphorePermit> {
        let held = (0..32)
            .map(|_| acquire_report_slot(&self.app).unwrap())
            .collect();
        assert!(
            acquire_report_slot(&self.app).is_none(),
            "report slots must be saturated"
        );
        held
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

#[test]
fn automod_delete_template_fits_discord_limit() {
    let template = crate::defaults::activity_log_templates()
        .into_iter()
        .find(|(event, _)| *event == "automod_delete")
        .map(|(_, body)| body)
        .expect("automod_delete template");
    let mut vars = BTreeMap::from([
        ("channel".into(), "<#456>".into()),
        (
            "message_url".into(),
            "https://discord.com/channels/789/456/123".into(),
        ),
        ("mention".into(), "<@42>".into()),
        ("rule".into(), "Bad words".into()),
        ("rule_id".into(), "badword".into()),
        ("content".into(), "x".repeat(900)),
        ("attachments".into(), "a".repeat(400)),
        (
            "coverage".into(),
            "last observed; observation gap or restart".into(),
        ),
        // Full nanosecond precision is the longest RFC 3339 form `to_rfc3339` emits.
        ("time".into(), "2026-09-21T00:00:00.123456789+00:00".into()),
    ]);
    let rendered = render_log_template("automod_delete", template, &mut vars);
    assert!(rendered.encode_utf16().count() <= 2000);
    assert!(rendered.contains("Bad words"));
    assert!(rendered.contains("**Last observed text:**"));
    assert!(rendered.contains("**Coverage:** last observed; observation gap or restart"));
    assert!(!rendered.contains("{coverage}"));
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
async fn gateway_first_user_ignore_filters_plain_peek_and_reconciled_automod() {
    let f = Fixture::new();
    f.route(&[("message_delete", 456)]).await;
    f.filter("message_delete", IGNORE_AUTHOR).await;
    remember_message(&f.app, 789, 456, 123, Some(42), None, None);
    let prepared = f.prepare(badword(123));
    assert!(f.observe(123, None).is_none());
    let peek = message_delete_report_peek(&f.app, GUILD, SOURCE, MessageId::new(123));
    assert_eq!(peek.vars["user_id"], "42");
    let sink = Sink::default();
    assert_eq!(f.emit(&sink, peek).await, Delivery::Unconfigured);
    let settlement = f.confirm(&prepared, badword(123)).unwrap();
    f.emit_settlement(&sink, &settlement, false).await;
    sink.assert_none("ignored author");
}

#[test]
fn automod_delete_report_peeks_snippet_identity() {
    let f = Fixture::new();
    remember_message(&f.app, 789, 456, 123, Some(42), Some("hello"), None);
    let automod = automod_delete_report(&f.app, badword(123), None);
    assert_eq!(automod.vars["user_id"], "42");
    let plain = message_delete_report(&f.app, GUILD, SOURCE, MessageId::new(123));
    assert_eq!(plain.vars["user_id"], "42");
}

#[test]
fn bulk_transcript_drops_only_individually_routable_automod_ids() {
    let f = Fixture::new();
    f.prepare(badword(10));
    let pending = f.observe(10, None);
    assert!(pending.is_none());
    let plain = f.observe(11, None);
    let automod = Some(automod_delete_report(&f.app, badword(10), None));
    for (label, report, peeled_with_route) in [
        ("automod", &automod, true),
        ("pending", &pending, true),
        ("plain", &plain, false),
    ] {
        assert!(!peel_automod_from_bulk(report, false), "{label}");
        assert_eq!(
            peel_automod_from_bulk(report, true),
            peeled_with_route,
            "{label}"
        );
    }

    let mut kept = BulkTranscript::new(2);
    for id in [10, 11] {
        kept.push_unknown(MessageId::new(id));
        assert_eq!(kept.total, 2);
        assert!(kept.worth_sending());
    }
    let mut mixed = BulkTranscript::new(2);
    mixed.peel_automod_delete();
    mixed.push_unknown(MessageId::new(11));
    assert_eq!(mixed.total, 1);
    assert!(mixed.worth_sending());
    let mut all_automod = BulkTranscript::new(2);
    all_automod.peel_automod_delete();
    all_automod.peel_automod_delete();
    assert!(!all_automod.worth_sending());
}

const PRE_PR_AUTOMOD_DELETE_TEMPLATE: &str = "**:wastebasket: {rule} (`{rule_id}`) deleted `{message_id}` in {channel}**\n\n**Reason:** {reason}";

#[tokio::test]
async fn saved_pre_pr_automod_delete_template_renders_reason() {
    let f = Fixture::new();
    db::upsert_template(
        &f.app.db,
        789,
        "automod_delete",
        PRE_PR_AUTOMOD_DELETE_TEMPLATE,
    )
    .await
    .unwrap();
    f.route(&[("automod_delete", 901)]).await;
    f.confirmed(AutomodDeleteContext {
        reason: "blocked term",
        ..badword(123)
    });
    let report = f.observe(123, None).expect("confirmed delete");
    assert_eq!(report.vars["reason"], "blocked term");
    let sink = Sink::default();
    f.emit(&sink, report).await;
    let present = ["**Reason:** blocked term"];
    sink.assert_one("saved template", 901, &present, &["{reason}"]);
}

#[tokio::test]
async fn saturated_report_slots_still_log_reconciled_automod_delete() {
    use std::sync::atomic::Ordering;

    let f = Fixture::new();
    f.route(&[("automod_delete", 901)]).await;
    let held = f.hold_report_slots();
    let before = f.app.log_delivery_failures.load(Ordering::Relaxed);
    let sink = Arc::new(Sink::default());
    emit_reconciled_automod_delete(&f.app, sink.as_ref(), badword(123), None, false).await;
    spawn_reconciled_automod_delete(
        Arc::clone(&f.app),
        Arc::clone(&sink),
        owned(badword(124)),
        None,
        false,
    );
    // Each send signals the sink, so wait for the spawned reconcile's message.
    tokio::time::timeout(Duration::from_secs(2), async {
        while sink.messages.lock().len() < 2 {
            sink.sent.notified().await;
        }
    })
    .await
    .expect("spawned reconcile did not log under report-slot saturation");
    let bodies = sink.bodies();
    assert_eq!(bodies.len(), 2, "{bodies:?}");
    assert!(
        bodies
            .iter()
            .all(|body| body.starts_with("901 ") && body.contains("Bad words")),
        "{bodies:?}"
    );
    assert_eq!(
        f.app.log_delivery_failures.load(Ordering::Relaxed),
        before,
        "report-slot pressure must not drop a reconcile the direct emit still sends"
    );
    drop(held);
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum BulkOutcome {
    Success,
    Failure,
    Cancel,
    Uncertain,
    Race,
}

#[tokio::test]
async fn pending_bulk_automod_keeps_a_destination_for_every_route_and_outcome() {
    let core = CoreTemplate::new();
    for routes in 0..8 {
        let routes = [1, 2, 4].map(|route| routes & route != 0);
        for outcome in [
            BulkOutcome::Success,
            BulkOutcome::Failure,
            BulkOutcome::Cancel,
            BulkOutcome::Uncertain,
            BulkOutcome::Race,
        ] {
            account_pending_bulk(&core, routes, outcome, None).await;
        }
    }
    for filter in [IGNORE_AUTHOR, IGNORE_CHANNEL] {
        let routes = [true, false, true];
        account_pending_bulk(&core, routes, BulkOutcome::Failure, Some(filter)).await;
    }
}

async fn account_pending_bulk(
    core: &CoreTemplate,
    [automod, message, bulk]: [bool; 3],
    outcome: BulkOutcome,
    filter: Option<&'static str>,
) {
    let label =
        format!("automod={automod} message={message} bulk={bulk} {outcome:?} filter={filter:?}");
    let f = core.fixture();
    for (enabled, route) in [
        (automod, ("automod_delete", 901)),
        (message, ("message_delete", 902)),
        (bulk, ("message_bulk_delete", 903)),
    ] {
        if enabled {
            f.route(&[route]).await;
        }
    }
    if let Some(filter) = filter {
        f.filter("message_bulk_delete", filter).await;
    }
    let cfg = f.app.configs.get(&f.app.db, 789).await.unwrap();
    let individual = channel_for(&cfg, "automod_delete").is_some();
    assert_eq!(individual, automod || message, "{label}");
    assert_eq!(channel_for(&cfg, "message_bulk_delete").is_some(), bulk);
    assert_eq!(channel_for(&cfg, "message_delete").is_some(), message);

    let prepared = f.prepare(badword(123));
    let retained = replay_snapshot(BULK_BODY);
    let mut transcript = BulkTranscript::new(2);
    for (id, row) in [(123, Some(&retained)), (124, None)] {
        let id = MessageId::new(id);
        let report = observed_bulk_delete_report(&f.app, GUILD, SOURCE, id, row);
        if peel_automod_from_bulk(&report, individual) {
            transcript.peel_automod_delete();
        } else if row.is_some() {
            transcript.push(id, row);
        } else {
            transcript.push_unknown(id);
        }
    }
    // Only a pending id without an individual route stays in the transcript.
    assert_eq!(transcript.total, if individual { 1 } else { 2 }, "{label}");

    let sink = Sink::default();
    if outcome == BulkOutcome::Success {
        let settlement = f
            .confirm(&prepared, badword(123))
            .expect("gateway observation settles on success");
        f.emit_settlement(&sink, &settlement, false).await;
    } else {
        if matches!(outcome, BulkOutcome::Uncertain | BulkOutcome::Cancel) {
            assert!(f.uncertain_settlement(&prepared).is_none(), "{label}");
        }
        let removal = f.rest_failed(123, &prepared, ReplayPlainDelete);
        assert!(!removal.covered_by_bulk, "{label}");
        assert!(!removal.bulk_inflight, "{label}");
        f.replay(&sink, 123, &removal).await;
    }
    if outcome == BulkOutcome::Race {
        let ids = [MessageId::new(123), MessageId::new(124)];
        f.app.snapshots.mark_deleted(GUILD, SOURCE, &ids);
        assert!(
            ids.iter()
                .all(|id| f.app.snapshots.deletion_recorded(GUILD, SOURCE, *id)),
            "a later bulk must not log the same ids again"
        );
    }

    if outcome == BulkOutcome::Success {
        let present = [AUTOMOD_TITLE, "Bad words"];
        match (automod, message) {
            (true, _) => sink.assert_one(&label, 901, &present, &[]),
            (false, true) => sink.assert_one(&label, 902, &present, &[]),
            (false, false) => sink.assert_none(&label),
        }
    } else if filter == Some(IGNORE_AUTHOR) {
        let present = ["excluded by user filter"];
        sink.assert_one(&label, 903, &present, &[AUTOMOD_TITLE, BULK_BODY]);
    } else if message {
        sink.assert_one(&label, 902, &["Message deleted"], &[AUTOMOD_TITLE]);
    } else if bulk && filter.is_none() {
        sink.assert_one(&label, 903, &[BULK_DETAILS], &[AUTOMOD_TITLE]);
    } else {
        sink.assert_none(&label);
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum BulkRoute {
    Open,
    ReportSlotsHeld,
    Blocked,
    Filtered(&'static str),
}

#[tokio::test]
async fn bulk_only_rest_failure_replays_only_an_undelivered_unsuppressed_bulk() {
    use BulkDeliveryOutcome::{Delivered, Failed};
    let fallback = Some((BULK_DETAILS, AUTOMOD_TITLE));
    let core = CoreTemplate::new();
    // `inflight` rows fail the REST delete before the transcript send settles.
    // The last column is the text one replayed report must show and must hide.
    for (route, inflight, outcome, replayed) in [
        (BulkRoute::ReportSlotsHeld, false, Failed, fallback),
        (BulkRoute::ReportSlotsHeld, true, Failed, fallback),
        (BulkRoute::Filtered(IGNORE_CHANNEL), true, Failed, None),
        (BulkRoute::Blocked, true, Failed, None),
        (
            BulkRoute::Filtered(IGNORE_AUTHOR),
            true,
            Failed,
            Some(("excluded by user filter", BULK_BODY)),
        ),
        (BulkRoute::Open, false, Delivered, None),
        (BulkRoute::Open, true, Delivered, None),
    ] {
        let label = format!("{route:?} inflight={inflight} {outcome:?}");
        let f = core.fixture();
        f.route(BULK_ONLY).await;
        match route {
            BulkRoute::Filtered(filter) => f.filter("message_bulk_delete", filter).await,
            // Remembered at process start; the block lasts the full target TTL.
            BulkRoute::Blocked => f
                .app
                .remembered_discord_targets
                .remember_permanent_for_test(
                    crate::discord::DiscordRestTarget::GuildChannel {
                        guild: 789,
                        channel: 903,
                    },
                    f.app.start,
                ),
            BulkRoute::Open | BulkRoute::ReportSlotsHeld => {}
        }
        let cfg = f.app.configs.get(&f.app.db, 789).await.unwrap();
        assert_eq!(
            bulk_log_suppressed(&f.app, &cfg, 789, SOURCE),
            matches!(
                route,
                BulkRoute::Blocked | BulkRoute::Filtered(IGNORE_CHANNEL)
            ),
            "{label}"
        );

        let prepared = f.prepare(badword(123));
        let retained = replay_snapshot(BULK_BODY);
        assert!(
            observed_bulk_delete_report(&f.app, GUILD, SOURCE, PENDING[0], Some(&retained))
                .is_none(),
            "observing a pending delete must not emit"
        );
        begin_bulk_delivery(&f.app, GUILD, SOURCE, PENDING);
        let held = (route == BulkRoute::ReportSlotsHeld).then(|| f.hold_report_slots());
        let sink = Sink::default();
        if !inflight {
            f.settle_bulk(&sink, outcome).await;
            sink.assert_none(&label);
        }
        let removal = f.rest_failed(123, &prepared, ReplayPlainDelete);
        assert_eq!(removal.bulk_inflight, inflight, "{label}");
        assert_eq!(
            removal.covered_by_bulk,
            !inflight && outcome == Delivered,
            "{label}"
        );
        f.replay(&sink, 123, &removal).await;
        if inflight {
            // An in-flight bulk defers the fallback.
            sink.assert_none(&label);
            f.settle_bulk(&sink, outcome).await;
        }
        drop(held);
        match replayed {
            Some((shown, hidden)) => sink.assert_one(&label, 903, &[shown], &[hidden]),
            None => sink.assert_none(&label),
        }
    }
}

#[tokio::test]
async fn bulk_reservation_stays_atomic_with_the_pending_observation() {
    use crate::automod_delete_marks::set_bulk_reserve_gap_hook;
    use std::sync::mpsc;

    let f = Fixture::new();
    f.route(BULK_ONLY).await;
    let attempt = f.prepare(badword(123)).attempt;
    let (go, go_thread) = mpsc::channel::<()>();
    let (probe_done, wait_for_probe) = mpsc::channel::<()>();
    let app = Arc::clone(&f.app);
    let racer = std::thread::spawn(move || {
        // Clearing an unused hook drops `go`, so this cannot wait forever.
        go_thread.recv().ok()?;
        let marks = &app.automod_delete_marks;
        // Probe while the reservation hook is waiting and before removal can take the mutex.
        let lock_was_held = marks.inner.try_lock().is_none();
        probe_done.send(()).ok()?;
        Some((
            lock_was_held,
            marks.remove_unconfirmed(789, 456, 123, attempt),
        ))
    });
    set_bulk_reserve_gap_hook(Some(Box::new(move || {
        go.send(())
            .expect("racer thread waits for the reservation gap");
        wait_for_probe
            .recv()
            .expect("racer thread did not probe the reservation lock");
    })));
    let retained = replay_snapshot(BULK_BODY);
    let placement = place_bulk_delete(&f.app, GUILD, SOURCE, PENDING[0], Some(&retained), true);
    set_bulk_reserve_gap_hook(None);
    let (lock_was_held, removal) = racer
        .join()
        .expect("racer thread")
        .expect("reservation hook ran");
    assert!(
        lock_was_held,
        "observation lock must stay held until the bulk reservation"
    );
    assert!(
        placement.reserved_pending,
        "pending observation must reserve coverage before the lock is released"
    );
    assert!(placement.report.is_none());
    assert_eq!(removal.action, ReplayPlainDelete);
    assert!(
        removal.bulk_inflight,
        "REST must see the reservation; a gap between observe and reserve emits twice"
    );
    let mut transcript = BulkTranscript::new(1);
    transcript.keep_pending_automod(PENDING[0]);
    transcript.push(PENDING[0], Some(&retained));
    // Settlement below uses this list, so appending text must not drop the id.
    assert_eq!(transcript.pending_automod, PENDING);
    assert!(transcript.worth_sending());
    let sink = Sink::default();
    f.replay(&sink, 123, &removal).await;
    sink.assert_none("in-flight bulk defers the fallback");
    f.settle_bulk(&sink, BulkDeliveryOutcome::Failed).await;
    sink.assert_one("failed bulk", 903, &[BULK_DETAILS], &[]);
}

/// Defers one replay per route behind an in-flight bulk, then waits until every
/// deferred snapshot has expired. Settlement reads the real clock.
async fn defer_replays_until_expired(
    core: &CoreTemplate,
    routes: &[(&'static str, i64)],
) -> Vec<(Fixture, Sink)> {
    let mut deferred = Vec::new();
    for route in routes {
        let f = core.fixture();
        f.route(&[*route]).await;
        let prepared = f.prepare(badword(123));
        let mut retained = replay_snapshot("expired-snapshot-secret");
        retained.expires_at_ms = chrono::Utc::now().timestamp_millis() + 1_500;
        let placement = place_bulk_delete(&f.app, GUILD, SOURCE, PENDING[0], Some(&retained), true);
        assert!(
            placement.reserved_pending,
            "{route:?} pending id was not reserved"
        );
        let removal = f.rest_failed(123, &prepared, ReplayPlainDelete);
        assert!(removal.bulk_inflight, "{route:?}");
        assert_eq!(
            removal
                .retained
                .as_ref()
                .and_then(|row| row.fields.content.as_deref()),
            Some("expired-snapshot-secret"),
            "snapshot must still be valid when the replay is deferred"
        );
        let sink = Sink::default();
        f.replay(&sink, 123, &removal).await;
        sink.assert_none("deferred replay sent early");
        deferred.push((f, sink));
    }
    tokio::time::sleep(std::time::Duration::from_millis(2_000)).await;
    deferred
}

#[tokio::test]
async fn deferred_replay_drops_text_that_expires_while_inflight() {
    let core = CoreTemplate::new();
    let cases = [
        (
            ("message_bulk_delete", 903),
            "retained snapshot unavailable",
        ),
        (("message_delete", 902), "unavailable (not captured)"),
    ];
    let deferred = defer_replays_until_expired(&core, &cases.map(|(route, _)| route)).await;
    for ((f, sink), ((event, channel), text)) in deferred.iter().zip(cases) {
        f.settle_bulk(sink, BulkDeliveryOutcome::Failed).await;
        let expired = ["expired-snapshot-secret"];
        sink.assert_one(event, channel as u64, &[text], &expired);
    }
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
async fn saturated_delete_emits_automod_delete_on_the_dedicated_channel() {
    let f = Fixture::new();
    f.route(AUTOMOD_AND_PLAIN).await;
    f.fill_marks(1);
    for (message, rule_id, rule_name, gateway_first) in [
        (50_000, "badword", "Bad words", true),
        (50_001, "repeat_text", "Repeated text", false),
    ] {
        let ctx = AutomodDeleteContext {
            rule_id,
            rule_name,
            ..badword(message)
        };
        let prepared = f.prepare(ctx);
        assert_eq!(prepared.disposition, DeleteDisposition::Unmarked);
        if gateway_first {
            assert!(
                f.observe(message, None).is_none(),
                "a saturated gateway delete must not log as message_delete"
            );
        }
        let sink = Sink::default();
        f.complete(&sink, &prepared, ctx).await;
        assert!(f.observe(message, None).is_none(), "{rule_id}");
        sink.assert_one(rule_id, 901, &[rule_name, &format!("`{rule_id}`")], &[]);
    }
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
async fn deferred_bulk_only_success_reports_when_the_send_fails() {
    let f = Fixture::new();
    f.route(BULK_ONLY).await;
    let prepared = f.prepare(badword(123));
    assert_eq!(prepared.disposition, DeleteDisposition::Stored);
    let transcript = f.peel_one(false);
    begin_bulk_delivery(&f.app, GUILD, SOURCE, &transcript.pending_automod);
    let sink = Sink::default();
    f.complete(&sink, &prepared, badword(123)).await;
    sink.assert_none("success stays deferred while the bulk send is in flight");
    let held = f
        .app
        .log_delivery_slots
        .try_acquire_many(4)
        .expect("the fixture has four delivery permits");
    // Preload config on real time, then advance the delivery-slot timeout on paused time.
    f.app.configs.get(&f.app.db, 789).await.unwrap();
    tokio::time::pause();
    let outcome = emit_retained_bulk_to(&f.app, &sink, GUILD, SOURCE, transcript).await;
    tokio::time::resume();
    assert_eq!(outcome, BulkDeliveryOutcome::Failed);
    sink.assert_none("a full delivery budget must fail before sending");
    drop(held);
    f.settle_bulk(&sink, outcome).await;
    sink.assert_one("bulk-only guild keeps its one destination", 903, &[], &[]);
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

#[tokio::test]
async fn freed_live_slot_keeps_a_successful_overflow_owner() {
    let ctx = badword(50_000);
    let core = CoreTemplate::new();
    for younger_already_pending in [false, true] {
        let label = format!("pending={younger_already_pending}");
        let f = core.fixture();
        f.route(AUTOMOD_AND_PLAIN).await;
        let filler = f.fill_marks(1);
        let first = f.prepare(ctx);
        assert_eq!(first.disposition, DeleteDisposition::Unmarked);
        let mut unsettled = Vec::new();
        if younger_already_pending {
            unsettled.push(f.prepare(ctx));
        }
        let sink = Sink::default();
        f.complete(&sink, &first, ctx).await;
        f.rest_failed(0, &filler, Removed);
        unsettled.push(f.prepare(ctx));
        assert!(
            f.observe(ctx.message, None).is_none(),
            "{label}: the gateway echo must not log again"
        );
        for prepared in &unsettled {
            assert_eq!(
                prepared.disposition,
                DeleteDisposition::Unmarked,
                "{label}: a free live slot must keep the overflow owner"
            );
            let removal = f.rest_failed(ctx.message, prepared, Removed);
            f.replay(&sink, ctx.message, &removal).await;
        }
        sink.assert_one(&label, 901, &["Bad words", "`badword`"], &[]);
    }
}

#[tokio::test]
async fn peeled_delete_uses_bulk_when_the_individual_route_disappears() {
    let f = Fixture::new();
    f.route(&[("automod_delete", 901), ("message_bulk_delete", 903)])
        .await;
    let prepared = f.prepare(badword(123));
    f.peel_one(true);
    db::delete_log_channel(&f.app.db, 789, "automod_delete")
        .await
        .unwrap();
    f.app.invalidate_configs();
    let settlement = f
        .confirm(&prepared, badword(123))
        .expect("peeled delete still settles");
    assert!(settlement.fallback_to_bulk);
    let sink = Sink::default();
    f.emit_settlement(&sink, &settlement, settlement.fallback_to_bulk)
        .await;
    sink.assert_one("bulk destination remains", 903, &[], &[]);
}

#[tokio::test]
async fn single_gateway_success_uses_bulk_only_route() {
    let ctx = AutomodDeleteContext {
        reason: "blocked term",
        ..badword(50_000)
    };
    let core = CoreTemplate::new();
    for overflow in [false, true] {
        let f = core.fixture();
        f.route(BULK_ONLY).await;
        if overflow {
            f.fill_marks(1);
        }
        let prepared = f.prepare(ctx);
        assert!(f.observe(ctx.message, None).is_none());
        let sink = Sink::default();
        f.complete(&sink, &prepared, ctx).await;
        sink.assert_one(&format!("overflow={overflow}"), 903, &[], &[]);
    }
}

#[tokio::test]
async fn prepared_success_confirms_before_delivery_admission() {
    let ctx = AutomodDeleteContext {
        reason: "blocked term",
        ..badword(123)
    };
    let core = CoreTemplate::new();
    for spawned in [false, true] {
        let f = core.fixture();
        let permits = Arc::clone(&f.app.log_delivery_slots)
            .acquire_many_owned(f.app.cfg.log.discord_concurrency as u32)
            .await
            .unwrap();
        let prepared = f.prepare(ctx);
        let sink = Arc::new(Sink::default());
        if spawned {
            let app = Arc::clone(&f.app);
            spawn_prepared_automod_delete(app, Arc::clone(&sink), prepared, owned(ctx)).await;
        } else {
            f.complete(&sink, &prepared, ctx).await;
        }
        drop(permits);
        let report = f
            .observe(123, None)
            .expect("success stays confirmed even while all delivery slots are held");
        assert_eq!(report.event, "automod_delete");
        assert_eq!(report.vars["rule"], "Bad words");
    }
}

#[tokio::test]
async fn full_mark_maps_leave_only_the_gateway_report() {
    let f = Fixture::new();
    f.route(AUTOMOD_AND_PLAIN).await;
    f.fill_marks(2);
    for (message, gateway_first) in [(50_001, false), (50_000, true)] {
        let ctx = AutomodDeleteContext {
            reason: "blocked term",
            ..badword(message)
        };
        let prepared = f.prepare(ctx);
        assert_eq!(prepared.disposition, DeleteDisposition::Untracked);
        let sink = Sink::default();
        if !gateway_first {
            f.complete(&sink, &prepared, ctx).await;
        }
        let report = f.observe(message, None).unwrap();
        f.emit(&sink, report).await;
        if gateway_first {
            f.complete(&sink, &prepared, ctx).await;
        }
        sink.assert_one(&format!("gateway_first={gateway_first}"), 902, &[], &[]);
    }
}

#[tokio::test]
async fn queued_bulk_fallback_rechecks_configuration() {
    let core = CoreTemplate::new();
    for automod in [false, true] {
        for change in ["disabled", "channel", "user", "destination"] {
            let f = core.fixture();
            f.route(BULK_ONLY).await;
            let retained = sample_retained("queued-private-text");
            let retained = Some(&retained);
            let sink = Sink::default();
            let held = f.app.log_delivery_slots.try_acquire_many(4).unwrap();
            let send = async {
                if automod {
                    emit_reconciled_automod_delete(&f.app, &sink, badword(123), retained, true)
                        .await;
                } else {
                    let id = PENDING[0];
                    emit_replayed_plain_delete(&f.app, &sink, GUILD, SOURCE, id, retained, false)
                        .await;
                }
            };
            tokio::pin!(send);
            f.poll_until_queued(send.as_mut()).await;
            match change {
                "disabled" => db::delete_log_channel(&f.app.db, 789, "message_bulk_delete")
                    .await
                    .unwrap(),
                "channel" => f.filter("message_bulk_delete", IGNORE_CHANNEL).await,
                "user" => f.filter("message_bulk_delete", IGNORE_AUTHOR).await,
                _ => f.route(&[("message_bulk_delete", 904)]).await,
            }
            f.app.invalidate_configs();
            drop(held);
            send.await;
            let label = format!("automod={automod} {change}");
            let private = "queued-private-text";
            match change {
                "disabled" | "channel" => sink.assert_none(&label),
                "user" => sink.assert_one(&label, 903, &["excluded"], &[private]),
                _ => sink.assert_one(&label, 904, &[private], &[]),
            }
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

#[tokio::test]
async fn queued_prebuilt_report_drops_expired_fields() {
    use std::sync::atomic::{AtomicI64, Ordering};
    let core = CoreTemplate::new();
    for (reserved, edit) in [(false, false), (false, true), (true, false), (true, true)] {
        let f = core.fixture();
        let event = if edit {
            "message_edit"
        } else {
            "automod_delete"
        };
        f.route(&[(event, 902)]).await;
        let mut retained = sample_retained("expired-snapshot-secret");
        retained.expires_at_ms = QUEUED_SNAPSHOT_EXPIRY_MS;
        let expiry_clock = AtomicI64::new(QUEUED_SNAPSHOT_EXPIRY_MS - 1);
        retained.fields.attachments = Some(vec![db::guild_data::SnapshotAttachment {
            description: None,
            id: 1,
            filename: "expired-attachment".into(),
            size: 1,
            content_type: None,
            url: String::new(),
        }]);
        retained.attachments_supplied = true;
        let mut report = automod_delete_report(&f.app, badword(123), None);
        if edit {
            report.event = "message_edit";
            let mut after = sample_retained("still-valid-edit");
            after.expires_at_ms = QUEUED_SNAPSHOT_EXPIRY_MS + 86_400_000;
            apply_retained_edit(&mut report, Some(&retained), Some(&after));
        } else {
            apply_retained_delete(&mut report, Some(&retained));
        }
        let sink = Sink::default();
        let held = f.app.log_delivery_slots.try_acquire_many(4).unwrap();
        let reservation = reserved.then(|| reserve_log_delivery(&f.app).unwrap());
        let send = emit_message_report_with_clock(
            &f.app,
            &sink,
            report,
            reservation,
            queued_expiry_clock(&expiry_clock),
        );
        tokio::pin!(send);
        // Poll the actual dispatcher continuation, including a pre-reserved waiter.
        let first = std::future::poll_fn(|cx| std::task::Poll::Ready(send.as_mut().poll(cx))).await;
        assert!(first.is_pending());
        assert_eq!(f.app.log_delivery_waiters.available_permits(), 127);
        assert!(retained.expires_at_ms > expiry_clock.load(Ordering::SeqCst));
        // The fields expire while the report waits for a delivery slot.
        expiry_clock.store(retained.expires_at_ms, Ordering::SeqCst);
        drop(held);
        assert_eq!(send.await, Delivery::Sent);
        let present = ["123", "snapshot expired", "still-valid-edit"];
        let present = if edit { &present[..] } else { &present[..2] };
        let expired = ["expired-snapshot-secret", "expired-attachment"];
        let label = format!("reserved={reserved} edit={edit}");
        sink.assert_one(&label, 902, present, &expired);
    }
}
