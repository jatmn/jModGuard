use super::*;
use crate::config::BotProcessConfig;
use crate::db::Db;
use crate::state::BotState;
use jmodguard::db::SqlExecutor;
use serenity::model::id::{ChannelId, GuildId, MessageId};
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
async fn confirmed_mark_emits_automod_delete_not_plain_delete() {
    let f = Fixture::new();
    db::upsert_log_channel(&f.app.db, 789, "message_delete", 456)
        .await
        .unwrap();
    let delete_attempt =
        f.app
            .automod_delete_marks
            .prepare_delete(789, 456, 123, "badword", "Bad words", "");
    f.app.automod_delete_marks.confirm_prepared(
        &delete_attempt,
        crate::automod_delete_marks::AutomodDeleteRoutes::default(),
        AutomodDeleteContext {
            guild_id: 789,
            channel: 456,
            message: 123,
            rule_id: "badword",
            rule_name: "Bad words",
            reason: "",
        },
    );
    let report = observed_delete_report(
        &f.app,
        GuildId::new(789),
        ChannelId::new(456),
        MessageId::new(123),
        None,
    )
    .expect("automod report");
    assert_eq!(report.event, "automod_delete");
    assert_eq!(report.vars["rule"], "Bad words");
    let sink = Sink::default();
    assert_eq!(
        emit_to(&f.app, &sink, report.guild_id, report.event, report.vars).await,
        Delivery::Sent
    );
    let body = sink.messages.lock()[0].1.to_string();
    assert!(body.contains("Bad words"));
    let plain = observed_delete_report(
        &f.app,
        GuildId::new(789),
        ChannelId::new(456),
        MessageId::new(123),
        None,
    )
    .expect("plain follow-up");
    assert_eq!(plain.event, "message_delete");
}

#[tokio::test]
async fn automod_delete_channel_falls_back_to_message_delete() {
    let f = Fixture::new();
    db::upsert_log_channel(&f.app.db, 789, "message_delete", 456)
        .await
        .unwrap();
    let delete_attempt = f
        .app
        .automod_delete_marks
        .prepare_delete(789, 456, 123, "invite", "Invites", "");
    f.app.automod_delete_marks.confirm_prepared(
        &delete_attempt,
        crate::automod_delete_marks::AutomodDeleteRoutes::default(),
        AutomodDeleteContext {
            guild_id: 789,
            channel: 456,
            message: 123,
            rule_id: "invite",
            rule_name: "Invites",
            reason: "",
        },
    );
    let report = observed_delete_report(
        &f.app,
        GuildId::new(789),
        ChannelId::new(456),
        MessageId::new(123),
        None,
    )
    .expect("report");
    let sink = Sink::default();
    emit_to(&f.app, &sink, report.guild_id, report.event, report.vars).await;
    assert_eq!(sink.messages.lock()[0].0, ChannelId::new(456));
}

#[tokio::test]
async fn unrelated_delete_stays_plain() {
    let f = Fixture::new();
    let report = observed_delete_report(
        &f.app,
        GuildId::new(789),
        ChannelId::new(456),
        MessageId::new(999),
        None,
    )
    .expect("plain delete");
    assert_eq!(report.event, "message_delete");
}

#[tokio::test]
async fn restart_substitute_has_no_mark() {
    let f = Fixture::new();
    assert!(!f.app.automod_delete_marks.inner.lock().contains(1, 2, 3));
    let report = observed_delete_report(
        &f.app,
        GuildId::new(1),
        ChannelId::new(2),
        MessageId::new(3),
        None,
    )
    .expect("plain delete");
    assert_eq!(report.event, "message_delete");
}

#[tokio::test]
async fn double_emit_path_consumes_mark_once() {
    let f = Fixture::new();
    let delete_attempt =
        f.app
            .automod_delete_marks
            .prepare_delete(789, 456, 123, "badword", "Bad words", "");
    f.app.automod_delete_marks.confirm_prepared(
        &delete_attempt,
        crate::automod_delete_marks::AutomodDeleteRoutes::default(),
        AutomodDeleteContext {
            guild_id: 789,
            channel: 456,
            message: 123,
            rule_id: "badword",
            rule_name: "Bad words",
            reason: "",
        },
    );
    let first = observed_delete_report(
        &f.app,
        GuildId::new(789),
        ChannelId::new(456),
        MessageId::new(123),
        None,
    )
    .expect("first");
    assert_eq!(first.event, "automod_delete");
    let second = observed_delete_report(
        &f.app,
        GuildId::new(789),
        ChannelId::new(456),
        MessageId::new(123),
        None,
    )
    .expect("second");
    assert_eq!(second.event, "message_delete");
}

#[tokio::test]
async fn gateway_delete_before_rest_confirm_reconciles_automod_delete() {
    let f = Fixture::new();
    db::upsert_log_channel(&f.app.db, 789, "automod_delete", 456)
        .await
        .unwrap();
    let delete_attempt =
        f.app
            .automod_delete_marks
            .prepare_delete(789, 456, 123, "badword", "Bad words", "");
    assert!(
        observed_delete_report(
            &f.app,
            GuildId::new(789),
            ChannelId::new(456),
            MessageId::new(123),
            None,
        )
        .is_none()
    );
    assert!(
        f.app
            .automod_delete_marks
            .inner
            .lock()
            .contains(789, 456, 123)
    );
    let reconcile = f.app.automod_delete_marks.confirm_prepared(
        &delete_attempt,
        crate::automod_delete_marks::AutomodDeleteRoutes::default(),
        AutomodDeleteContext {
            guild_id: 789,
            channel: 456,
            message: 123,
            rule_id: "badword",
            rule_name: "Bad words",
            reason: "",
        },
    );
    assert_eq!(
        reconcile.as_ref().map(|s| s.rule_id.as_str()),
        Some("badword")
    );
    let sink = Sink::default();
    let reconcile = reconcile.unwrap();
    emit_reconciled_automod_delete(
        &f.app,
        &sink,
        AutomodDeleteContext {
            guild_id: 789,
            channel: 456,
            message: 123,
            rule_id: &reconcile.rule_id,
            rule_name: &reconcile.rule_name,
            reason: &reconcile.reason,
        },
        reconcile.retained.as_ref(),
        false,
    )
    .await;
    assert_eq!(sink.messages.lock().len(), 1);
    assert!(
        !f.app
            .automod_delete_marks
            .inner
            .lock()
            .contains(789, 456, 123)
    );
}

#[tokio::test]
async fn gateway_first_spam_delete_reconciles_with_only_automod_channel() {
    let f = Fixture::new();
    db::upsert_log_channel(&f.app.db, 789, "automod_delete", 456)
        .await
        .unwrap();
    let delete_attempt = f.app.automod_delete_marks.prepare_delete(
        789,
        456,
        123,
        "repeated_text",
        "Repeated text",
        "",
    );
    assert!(
        observed_delete_report(
            &f.app,
            GuildId::new(789),
            ChannelId::new(456),
            MessageId::new(123),
            None,
        )
        .is_none()
    );
    let reconcile = f
        .app
        .automod_delete_marks
        .confirm_prepared(
            &delete_attempt,
            crate::automod_delete_marks::AutomodDeleteRoutes::default(),
            AutomodDeleteContext {
                guild_id: 789,
                channel: 456,
                message: 123,
                rule_id: "repeated_text",
                rule_name: "Repeated text",
                reason: "",
            },
        )
        .expect("spam reconcile");
    let sink = Sink::default();
    emit_reconciled_automod_delete(
        &f.app,
        &sink,
        AutomodDeleteContext {
            guild_id: 789,
            channel: 456,
            message: 123,
            rule_id: &reconcile.rule_id,
            rule_name: &reconcile.rule_name,
            reason: &reconcile.reason,
        },
        reconcile.retained.as_ref(),
        false,
    )
    .await;
    assert_eq!(sink.messages.lock().len(), 1);
    assert!(
        sink.messages.lock()[0]
            .1
            .to_string()
            .contains("Repeated text")
    );
}

async fn set_log_filter(app: &BotState, event: &str, data: Option<&str>) {
    let event = event.to_string();
    let data = data.map(str::to_string);
    app.db
        .with_conn(move |conn| {
            conn.execute_bounded(
                "DELETE FROM log_filters WHERE guild_id=789 AND event_type=?1",
                db::params![event.clone()],
                65_536,
            )?;
            if let Some(data) = data {
                conn.execute_bounded(
                    "INSERT INTO log_filters(guild_id,event_type,data) VALUES(789,?1,?2)",
                    db::params![event, data],
                    65_536,
                )?;
            }
            Ok(())
        })
        .await
        .unwrap();
    app.invalidate_configs();
}

#[tokio::test]
async fn automod_delete_fallback_inherits_message_delete_ignore_filter() {
    let f = Fixture::new();
    db::upsert_log_channel(&f.app.db, 789, "message_delete", 456)
        .await
        .unwrap();
    set_log_filter(
        &f.app,
        "message_delete",
        Some(r#"{"users":["42"],"channels":[]}"#),
    )
    .await;
    let delete_attempt =
        f.app
            .automod_delete_marks
            .prepare_delete(789, 456, 123, "badword", "Bad words", "");
    f.app.automod_delete_marks.confirm_prepared(
        &delete_attempt,
        crate::automod_delete_marks::AutomodDeleteRoutes::default(),
        AutomodDeleteContext {
            guild_id: 789,
            channel: 456,
            message: 123,
            rule_id: "badword",
            rule_name: "Bad words",
            reason: "",
        },
    );
    let mut report = observed_delete_report(
        &f.app,
        GuildId::new(789),
        ChannelId::new(456),
        MessageId::new(123),
        None,
    )
    .expect("report");
    report.vars.insert("user_id".into(), "42".into());
    let sink = Sink::default();
    let delivery = emit_to(&f.app, &sink, report.guild_id, report.event, report.vars).await;
    assert_eq!(delivery, Delivery::Unconfigured);
    assert!(sink.messages.lock().is_empty());
}

#[tokio::test]
async fn gateway_first_user_ignore_filters_plain_peek_and_reconciled_automod() {
    let f = Fixture::new();
    db::upsert_log_channel(&f.app.db, 789, "message_delete", 456)
        .await
        .unwrap();
    set_log_filter(
        &f.app,
        "message_delete",
        Some(r#"{"users":["42"],"channels":[]}"#),
    )
    .await;
    remember_message(&f.app, 789, 456, 123, Some(42), None, None);
    let delete_attempt =
        f.app
            .automod_delete_marks
            .prepare_delete(789, 456, 123, "badword", "Bad words", "");
    assert!(
        observed_delete_report(
            &f.app,
            GuildId::new(789),
            ChannelId::new(456),
            MessageId::new(123),
            None,
        )
        .is_none()
    );
    let peek = message_delete_report_peek(
        &f.app,
        GuildId::new(789),
        ChannelId::new(456),
        MessageId::new(123),
    );
    assert_eq!(peek.vars["user_id"], "42");
    let sink = Sink::default();
    assert_eq!(
        emit_to(&f.app, &sink, peek.guild_id, peek.event, peek.vars).await,
        Delivery::Unconfigured
    );
    let reconcile = f
        .app
        .automod_delete_marks
        .confirm_prepared(
            &delete_attempt,
            crate::automod_delete_marks::AutomodDeleteRoutes::default(),
            AutomodDeleteContext {
                guild_id: 789,
                channel: 456,
                message: 123,
                rule_id: "badword",
                rule_name: "Bad words",
                reason: "",
            },
        )
        .unwrap();
    emit_reconciled_automod_delete(
        &f.app,
        &sink,
        AutomodDeleteContext {
            guild_id: 789,
            channel: 456,
            message: 123,
            rule_id: &reconcile.rule_id,
            rule_name: &reconcile.rule_name,
            reason: &reconcile.reason,
        },
        reconcile.retained.as_ref(),
        false,
    )
    .await;
    assert!(sink.messages.lock().is_empty());
}

#[test]
fn bulk_transcript_peel_automod_suppresses_empty_bulk() {
    let mut all_automod = BulkTranscript::new(2);
    all_automod.peel_automod_delete();
    all_automod.peel_automod_delete();
    assert!(!all_automod.worth_sending());

    let mut mixed = BulkTranscript::new(2);
    mixed.peel_automod_delete();
    mixed.push_unknown(MessageId::new(11));
    assert_eq!(mixed.total, 1);
    assert!(mixed.worth_sending());
}

#[tokio::test]
async fn bulk_mix_splits_automod_from_plain_ids() {
    let f = Fixture::new();
    let delete_attempt =
        f.app
            .automod_delete_marks
            .prepare_delete(789, 456, 10, "badword", "Bad words", "");
    f.app.automod_delete_marks.confirm_prepared(
        &delete_attempt,
        crate::automod_delete_marks::AutomodDeleteRoutes::default(),
        AutomodDeleteContext {
            guild_id: 789,
            channel: 456,
            message: 10,
            rule_id: "badword",
            rule_name: "Bad words",
            reason: "",
        },
    );
    let automod = observed_delete_report(
        &f.app,
        GuildId::new(789),
        ChannelId::new(456),
        MessageId::new(10),
        None,
    )
    .expect("automod");
    let plain = observed_delete_report(
        &f.app,
        GuildId::new(789),
        ChannelId::new(456),
        MessageId::new(11),
        None,
    )
    .expect("plain");
    assert_eq!(automod.event, "automod_delete");
    assert_eq!(plain.event, "message_delete");
}

#[tokio::test]
async fn rest_failure_replays_plain_delete_after_gateway_pending() {
    use crate::automod_delete_marks::UnconfirmedMarkRemoval;

    let f = Fixture::new();
    db::upsert_log_channel(&f.app.db, 789, "message_delete", 456)
        .await
        .unwrap();
    f.app.invalidate_configs();
    let delete_attempt = f
        .app
        .automod_delete_marks
        .prepare_delete(789, 456, 123, "badword", "Bad words", "")
        .attempt;
    assert!(
        observed_delete_report(
            &f.app,
            GuildId::new(789),
            ChannelId::new(456),
            MessageId::new(123),
            None,
        )
        .is_none()
    );
    let removal = f
        .app
        .automod_delete_marks
        .remove_unconfirmed(789, 456, 123, delete_attempt);
    assert_eq!(removal.action, UnconfirmedMarkRemoval::ReplayPlainDelete);
    let sink = Sink::default();
    emit_plain_message_delete(
        &f.app,
        &sink,
        GuildId::new(789),
        ChannelId::new(456),
        MessageId::new(123),
        removal.retained.as_ref(),
    )
    .await;
    assert_eq!(sink.messages.lock().len(), 1);
}

#[test]
fn automod_delete_report_peeks_snippet_identity() {
    let f = Fixture::new();
    remember_message(&f.app, 789, 456, 123, Some(42), Some("hello"), None);
    let automod = automod_delete_report(
        &f.app,
        AutomodDeleteContext {
            guild_id: 789,
            channel: 456,
            message: 123,
            rule_id: "badword",
            rule_name: "Bad words",
            reason: "",
        },
        None,
    );
    assert_eq!(automod.vars["user_id"], "42");
    let plain = message_delete_report(
        &f.app,
        GuildId::new(789),
        ChannelId::new(456),
        MessageId::new(123),
    );
    assert_eq!(plain.vars["user_id"], "42");
}

#[test]
fn bulk_peel_only_when_automod_individually_routable() {
    let automod = Some(MessageReport {
        retained_expiries: Default::default(),
        guild_id: GuildId::new(789),
        event: "automod_delete",
        vars: BTreeMap::new(),
    });
    assert!(!peel_automod_from_bulk(&automod, false));
    assert!(peel_automod_from_bulk(&automod, true));
    assert!(!peel_automod_from_bulk(&None, false));
    assert!(peel_automod_from_bulk(&None, true));

    let mut bulk_only = BulkTranscript::new(2);
    if peel_automod_from_bulk(&automod, false) {
        bulk_only.peel_automod_delete();
    } else {
        bulk_only.push_unknown(MessageId::new(10));
    }
    assert_eq!(bulk_only.total, 2);
    assert!(bulk_only.worth_sending());
}

fn sample_retained(content: &str) -> crate::db::guild_data::MessageSnapshot {
    use crate::db::guild_data::{MessageSnapshot, SnapshotFields};
    MessageSnapshot {
        guild_id: 789,
        channel_id: 456,
        message_id: 123,
        fields: SnapshotFields {
            content: Some(content.into()),
            author_id: Some(42),
            ..Default::default()
        },
        created_at_ms: 1,
        first_observed_at_ms: 1,
        last_observed_at_ms: 1,
        edit_at_ms: None,
        expires_at_ms: chrono::Utc::now().timestamp_millis() + 86_400_000,
        generation: 1,
        coverage_epoch: 1,
        continuous: true,
        content_supplied: true,
        attachments_supplied: false,
    }
}

#[tokio::test]
async fn deferred_settlement_reapplies_stashed_retained_snapshot() {
    let f = Fixture::new();
    db::upsert_log_channel(&f.app.db, 789, "automod_delete", 456)
        .await
        .unwrap();
    f.app.invalidate_configs();
    let retained = sample_retained("kept through settlement");
    let delete_attempt =
        f.app
            .automod_delete_marks
            .prepare_delete(789, 456, 123, "badword", "Bad words", "");
    assert!(
        observed_delete_report(
            &f.app,
            GuildId::new(789),
            ChannelId::new(456),
            MessageId::new(123),
            Some(&retained),
        )
        .is_none()
    );
    let reconcile = f
        .app
        .automod_delete_marks
        .confirm_prepared(
            &delete_attempt,
            crate::automod_delete_marks::AutomodDeleteRoutes::default(),
            AutomodDeleteContext {
                guild_id: 789,
                channel: 456,
                message: 123,
                rule_id: "badword",
                rule_name: "Bad words",
                reason: "",
            },
        )
        .unwrap();
    let sink = Sink::default();
    emit_reconciled_automod_delete(
        &f.app,
        &sink,
        AutomodDeleteContext {
            guild_id: 789,
            channel: 456,
            message: 123,
            rule_id: &reconcile.rule_id,
            rule_name: &reconcile.rule_name,
            reason: &reconcile.reason,
        },
        reconcile.retained.as_ref(),
        false,
    )
    .await;
    let body = sink.messages.lock()[0].1.to_string();
    assert!(body.contains("kept through settlement"));
}

#[tokio::test]
async fn rest_failure_replay_uses_stashed_retained_snapshot() {
    use crate::automod_delete_marks::UnconfirmedMarkRemoval;

    let f = Fixture::new();
    db::upsert_log_channel(&f.app.db, 789, "message_delete", 456)
        .await
        .unwrap();
    f.app.invalidate_configs();
    let retained = sample_retained("plain replay body");
    let delete_attempt = f
        .app
        .automod_delete_marks
        .prepare_delete(789, 456, 123, "badword", "Bad words", "")
        .attempt;
    assert!(
        observed_delete_report(
            &f.app,
            GuildId::new(789),
            ChannelId::new(456),
            MessageId::new(123),
            Some(&retained),
        )
        .is_none()
    );
    let removal = f
        .app
        .automod_delete_marks
        .remove_unconfirmed(789, 456, 123, delete_attempt);
    assert_eq!(removal.action, UnconfirmedMarkRemoval::ReplayPlainDelete);
    let sink = Sink::default();
    emit_plain_message_delete(
        &f.app,
        &sink,
        GuildId::new(789),
        ChannelId::new(456),
        MessageId::new(123),
        removal.retained.as_ref(),
    )
    .await;
    let body = sink.messages.lock()[0].1.to_string();
    assert!(body.contains("plain replay body"));
}

const PRE_PR_AUTOMOD_DELETE_TEMPLATE: &str = "**:wastebasket: {rule} (`{rule_id}`) deleted `{message_id}` in {channel}**\n\n**Reason:** {reason}";

#[tokio::test]
async fn saved_pre_pr_automod_delete_template_renders_reason() {
    let f = Fixture::new();
    db::upsert_log_channel(&f.app.db, 789, "automod_delete", 901)
        .await
        .unwrap();
    db::upsert_template(
        &f.app.db,
        789,
        "automod_delete",
        PRE_PR_AUTOMOD_DELETE_TEMPLATE,
    )
    .await
    .unwrap();
    f.app.invalidate_configs();
    let prepared = f.app.automod_delete_marks.prepare_delete(
        789,
        456,
        123,
        "badword",
        "Bad words",
        "blocked term",
    );
    f.app.automod_delete_marks.confirm_prepared(
        &prepared,
        crate::automod_delete_marks::AutomodDeleteRoutes::default(),
        AutomodDeleteContext {
            guild_id: 789,
            channel: 456,
            message: 123,
            rule_id: "badword",
            rule_name: "Bad words",
            reason: "blocked term",
        },
    );
    let report = observed_delete_report(
        &f.app,
        GuildId::new(789),
        ChannelId::new(456),
        MessageId::new(123),
        None,
    )
    .expect("confirmed delete");
    assert_eq!(
        report.vars.get("reason").map(String::as_str),
        Some("blocked term")
    );
    let sink = Sink::default();
    emit_to(&f.app, &sink, report.guild_id, report.event, report.vars).await;
    let body = sink.messages.lock()[0].1.to_string();
    assert!(body.contains("**Reason:** blocked term"), "{body}");
    assert!(!body.contains("{reason}"), "{body}");
}

#[tokio::test]
async fn external_bulk_during_pending_delete_timeout_stays_a_plain_delete() {
    let f = Fixture::new();
    db::upsert_log_channel(&f.app.db, 789, "automod_delete", 901)
        .await
        .unwrap();
    db::upsert_log_channel(&f.app.db, 789, "message_delete", 902)
        .await
        .unwrap();
    f.app.invalidate_configs();
    let prepared =
        f.app
            .automod_delete_marks
            .prepare_delete(789, 456, 123, "badword", "Bad words", "");
    let mut transcript = BulkTranscript::new(2);
    let peeled = crate::snapshot_capture::peel_automod_bulk_chunk(
        &f.app,
        GuildId::new(789),
        ChannelId::new(456),
        &[MessageId::new(123), MessageId::new(124)],
        &mut transcript,
        true,
    );
    assert!(
        peeled.iter().all(|report| report.event != "automod_delete"),
        "an external bulk delete is not this bot's confirmed delete"
    );
    let sink = Sink::default();
    if let Some(settlement) = f
        .app
        .automod_delete_marks
        .take_uncertain_gateway_settlement(789, 456, 123, prepared.attempt)
    {
        emit_reconciled_automod_delete(
            &f.app,
            &sink,
            AutomodDeleteContext {
                guild_id: 789,
                channel: 456,
                message: 123,
                rule_id: &settlement.rule_id,
                rule_name: &settlement.rule_name,
                reason: &settlement.reason,
            },
            settlement.retained.as_ref(),
            settlement.fallback_to_bulk,
        )
        .await;
    } else {
        let removal =
            f.app
                .automod_delete_marks
                .remove_unconfirmed(789, 456, 123, prepared.attempt);
        if let Some(settlement) = removal.released_settlement.as_ref() {
            emit_reconciled_automod_delete(
                &f.app,
                &sink,
                AutomodDeleteContext {
                    guild_id: 789,
                    channel: 456,
                    message: 123,
                    rule_id: &settlement.rule_id,
                    rule_name: &settlement.rule_name,
                    reason: &settlement.reason,
                },
                settlement.retained.as_ref(),
                settlement.fallback_to_bulk,
            )
            .await;
        }
        replay_unconfirmed_plain_delete(
            &f.app,
            &sink,
            GuildId::new(789),
            ChannelId::new(456),
            MessageId::new(123),
            &removal,
        )
        .await;
    }
    let bodies = sink_bodies(&sink);
    assert!(
        bodies
            .iter()
            .any(|body| body.contains("902") && body.contains("Message deleted")),
        "{bodies:?}"
    );
    assert!(
        bodies
            .iter()
            .all(|body| !body.contains("Automod message deleted")),
        "{bodies:?}"
    );
}

#[tokio::test]
async fn uncertain_gateway_timeout_keeps_plain_delete_and_retained_text() {
    let f = Fixture::new();
    db::upsert_log_channel(&f.app.db, 789, "automod_delete", 901)
        .await
        .unwrap();
    db::upsert_log_channel(&f.app.db, 789, "message_delete", 902)
        .await
        .unwrap();
    f.app.invalidate_configs();
    let mut retained = sample_retained("after uncertain REST");
    retained.continuous = false;
    let delete_attempt = f
        .app
        .automod_delete_marks
        .prepare_delete(789, 456, 123, "badword", "Bad words", "")
        .attempt;
    assert!(
        observed_delete_report(
            &f.app,
            GuildId::new(789),
            ChannelId::new(456),
            MessageId::new(123),
            Some(&retained),
        )
        .is_none()
    );
    assert!(
        f.app
            .automod_delete_marks
            .take_uncertain_gateway_settlement(789, 456, 123, delete_attempt)
            .is_none()
    );
    let removal = f
        .app
        .automod_delete_marks
        .remove_unconfirmed(789, 456, 123, delete_attempt);
    assert_eq!(
        removal.action,
        crate::automod_delete_marks::UnconfirmedMarkRemoval::ReplayPlainDelete
    );
    let sink = Sink::default();
    replay_unconfirmed_plain_delete(
        &f.app,
        &sink,
        GuildId::new(789),
        ChannelId::new(456),
        MessageId::new(123),
        &removal,
    )
    .await;
    let sent = sink.messages.lock();
    assert_eq!(sent[0].0, ChannelId::new(902));
    let body = sent[0].1.to_string();
    assert!(body.contains("Message deleted"), "{body}");
    assert!(!body.contains("Automod message deleted"), "{body}");
    assert!(body.contains("after uncertain REST"), "{body}");
    assert_eq!(
        sent[0].1["embeds"][0]["fields"][4]["name"],
        "💬 Last observed text"
    );
}

#[test]
fn bulk_only_config_keeps_pending_automod_in_transcript() {
    let mut bulk_only = BulkTranscript::new(2);
    assert!(!peel_automod_from_bulk(&None, false));
    bulk_only.push_unknown(MessageId::new(10));
    assert_eq!(bulk_only.total, 2);
    assert!(bulk_only.worth_sending());
}

#[test]
fn unhooked_bulk_chunk_keeps_gateway_pending_in_transcript_without_individual_route() {
    let f = Fixture::new();
    f.app
        .automod_delete_marks
        .prepare_delete(789, 456, 10, "badword", "Bad words", "");
    let mut transcript = BulkTranscript::new(2);
    for id in [10_u64, 11] {
        let report = observed_delete_report(
            &f.app,
            GuildId::new(789),
            ChannelId::new(456),
            MessageId::new(id),
            None,
        );
        if peel_automod_from_bulk(&report, false) {
            transcript.peel_automod_delete();
        } else {
            transcript.push_unknown(MessageId::new(id));
        }
    }
    assert_eq!(transcript.total, 2);
    assert!(transcript.worth_sending());
}

#[tokio::test]
async fn saturated_report_slots_still_log_reconciled_automod_delete() {
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    let f = Fixture::new();
    db::upsert_log_channel(&f.app.db, 789, "automod_delete", 901)
        .await
        .unwrap();
    f.app.invalidate_configs();
    let held: Vec<_> = (0..32)
        .map(|_| crate::snapshot_capture::acquire_report_slot(&f.app).unwrap())
        .collect();
    let before = f.app.log_delivery_failures.load(Ordering::Relaxed);
    let sink = Arc::new(Sink::default());
    emit_reconciled_automod_delete(
        &f.app,
        sink.as_ref(),
        AutomodDeleteContext {
            guild_id: 789,
            channel: 456,
            message: 123,
            rule_id: "badword",
            rule_name: "Bad words",
            reason: "",
        },
        None,
        false,
    )
    .await;
    spawn_reconciled_automod_delete(
        Arc::clone(&f.app),
        Arc::clone(&sink),
        OwnedAutomodDeleteContext {
            guild_id: 789,
            channel: 456,
            message: 124,
            rule_id: "badword".into(),
            rule_name: "Bad words".into(),
            reason: String::new(),
        },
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
    let bodies = sink_bodies(sink.as_ref());
    assert_eq!(bodies.len(), 2, "{bodies:?}");
    assert!(
        bodies
            .iter()
            .all(|body| body.contains("901") && body.contains("Bad words")),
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
    let routes = [
        (false, false, false),
        (true, false, false),
        (false, true, false),
        (false, false, true),
        (true, true, false),
        (true, false, true),
        (false, true, true),
        (true, true, true),
    ];
    let core = CoreTemplate::new();
    for (automod, message, bulk) in routes {
        for outcome in [
            BulkOutcome::Success,
            BulkOutcome::Failure,
            BulkOutcome::Cancel,
            BulkOutcome::Uncertain,
            BulkOutcome::Race,
        ] {
            account_pending_bulk(&core, automod, message, bulk, outcome, false, false).await;
        }
    }
    account_pending_bulk(&core, true, false, true, BulkOutcome::Failure, true, false).await;
    account_pending_bulk(&core, true, false, true, BulkOutcome::Failure, false, true).await;
}

async fn account_pending_bulk(
    core: &CoreTemplate,
    automod: bool,
    message: bool,
    bulk: bool,
    outcome: BulkOutcome,
    filter_author: bool,
    filter_channel: bool,
) {
    let f = core.fixture();
    if automod {
        db::upsert_log_channel(&f.app.db, 789, "automod_delete", 901)
            .await
            .unwrap();
    }
    if message {
        db::upsert_log_channel(&f.app.db, 789, "message_delete", 902)
            .await
            .unwrap();
    }
    if bulk {
        db::upsert_log_channel(&f.app.db, 789, "message_bulk_delete", 903)
            .await
            .unwrap();
    }
    if filter_author {
        set_log_filter(
            &f.app,
            "message_bulk_delete",
            Some(r#"{"users":["42"],"channels":[]}"#),
        )
        .await;
    }
    if filter_channel {
        set_log_filter(
            &f.app,
            "message_bulk_delete",
            Some(r#"{"users":[],"channels":["456"]}"#),
        )
        .await;
    }
    f.app.invalidate_configs();
    let cfg = f.app.configs.get(&f.app.db, 789).await.unwrap();
    let automod_individual = channel_for(&cfg, "automod_delete").is_some();
    let bulk_configured = channel_for(&cfg, "message_bulk_delete").is_some();
    let message_configured = channel_for(&cfg, "message_delete").is_some();
    assert_eq!(automod_individual, automod || message, "{outcome:?}");
    assert_eq!(bulk_configured, bulk);
    assert_eq!(message_configured, message);

    let attempt =
        f.app
            .automod_delete_marks
            .prepare_delete(789, 456, 123, "badword", "Bad words", "");
    let mut retained = sample_retained("bulk fallback body");
    retained.continuous = false;
    let mut transcript = BulkTranscript::new(2);
    for id in [123_u64, 124] {
        let row = (id == 123).then_some(&retained);
        let report = observed_bulk_delete_report(
            &f.app,
            GuildId::new(789),
            ChannelId::new(456),
            MessageId::new(id),
            row,
        );
        if peel_automod_from_bulk(&report, automod_individual) {
            transcript.peel_automod_delete();
        } else if id == 123 {
            transcript.push(MessageId::new(id), row);
        } else {
            transcript.push_unknown(MessageId::new(id));
        }
    }
    let kept_pending = bulk_configured && transcript.total == 2;
    let sink = Sink::default();
    match outcome {
        BulkOutcome::Success => {
            let settlement = f
                .app
                .automod_delete_marks
                .confirm_prepared(
                    &attempt,
                    crate::automod_delete_marks::AutomodDeleteRoutes::default(),
                    AutomodDeleteContext {
                        guild_id: 789,
                        channel: 456,
                        message: 123,
                        rule_id: "badword",
                        rule_name: "Bad words",
                        reason: "",
                    },
                )
                .expect("gateway observation settles on success");
            emit_reconciled_automod_delete(
                &f.app,
                &sink,
                AutomodDeleteContext {
                    guild_id: 789,
                    channel: 456,
                    message: 123,
                    rule_id: &settlement.rule_id,
                    rule_name: &settlement.rule_name,
                    reason: &settlement.reason,
                },
                settlement.retained.as_ref(),
                false,
            )
            .await;
        }
        BulkOutcome::Failure | BulkOutcome::Race => {
            let removal =
                f.app
                    .automod_delete_marks
                    .remove_unconfirmed(789, 456, 123, attempt.attempt);
            assert_eq!(
                removal.action,
                crate::automod_delete_marks::UnconfirmedMarkRemoval::ReplayPlainDelete,
                "{automod} {message} {bulk} {outcome:?}"
            );
            assert!(!removal.covered_by_bulk, "{automod} {message} {bulk}");
            assert!(!removal.bulk_inflight);
            replay_unconfirmed_plain_delete(
                &f.app,
                &sink,
                GuildId::new(789),
                ChannelId::new(456),
                MessageId::new(123),
                &removal,
            )
            .await;
        }
        BulkOutcome::Uncertain | BulkOutcome::Cancel => {
            if let Some(settlement) = f
                .app
                .automod_delete_marks
                .take_uncertain_gateway_settlement(789, 456, 123, attempt.attempt)
            {
                emit_reconciled_automod_delete(
                    &f.app,
                    &sink,
                    AutomodDeleteContext {
                        guild_id: 789,
                        channel: 456,
                        message: 123,
                        rule_id: &settlement.rule_id,
                        rule_name: &settlement.rule_name,
                        reason: &settlement.reason,
                    },
                    settlement.retained.as_ref(),
                    false,
                )
                .await;
            } else {
                let removal =
                    f.app
                        .automod_delete_marks
                        .remove_unconfirmed(789, 456, 123, attempt.attempt);
                if removal.action
                    == crate::automod_delete_marks::UnconfirmedMarkRemoval::ReplayPlainDelete
                {
                    assert!(!removal.covered_by_bulk);
                    replay_unconfirmed_plain_delete(
                        &f.app,
                        &sink,
                        GuildId::new(789),
                        ChannelId::new(456),
                        MessageId::new(123),
                        &removal,
                    )
                    .await;
                }
            }
        }
    }
    if outcome == BulkOutcome::Race {
        let before = sink.messages.lock().len();
        f.app.snapshots.mark_deleted(
            GuildId::new(789),
            ChannelId::new(456),
            &[MessageId::new(123), MessageId::new(124)],
        );
        let mut later = vec![MessageId::new(123), MessageId::new(124)];
        later.retain(|id| {
            !f.app
                .snapshots
                .deletion_recorded(GuildId::new(789), ChannelId::new(456), *id)
        });
        assert!(
            later.is_empty(),
            "a later bulk must not log the same ids again"
        );
        assert_eq!(sink.messages.lock().len(), before);
    }

    let messages = sink.messages.lock();
    let bodies: Vec<String> = messages
        .iter()
        .map(|(channel, body)| format!("{} {}", channel, body))
        .collect();
    let label = format!(
        "{automod} {message} {bulk} {outcome:?} author={filter_author} channel={filter_channel} {bodies:?}"
    );
    let automod_logged = bodies.iter().any(|body| {
        body.contains("901")
            && body.contains("Automod message deleted")
            && body.contains("Bad words")
    }) || bodies.iter().any(|body| {
        !automod && message && body.contains("902") && body.contains("Automod message deleted")
    });
    let plain_logged = bodies
        .iter()
        .any(|body| body.contains("902") && body.contains("Message deleted"));
    let bulk_logged = bodies.iter().any(|body| body.contains("903"));
    match outcome {
        BulkOutcome::Success => {
            if automod || message {
                assert!(automod_logged, "automod report missing: {label}");
                assert!(
                    !kept_pending,
                    "successful automod also stayed in bulk: {label}"
                );
                assert!(
                    !bulk_logged,
                    "successful automod duplicated into bulk: {label}"
                );
            } else if bulk {
                assert!(
                    kept_pending,
                    "bulk transcript dropped the pending id: {label}"
                );
                assert!(
                    messages.is_empty(),
                    "no individual route should send: {label}"
                );
            } else {
                assert!(messages.is_empty(), "{label}");
            }
        }
        BulkOutcome::Failure | BulkOutcome::Race | BulkOutcome::Uncertain | BulkOutcome::Cancel => {
            if filter_channel {
                assert!(
                    messages.is_empty(),
                    "channel exclusion must suppress the bulk fallback: {label}"
                );
                assert!(!kept_pending, "{label}");
            } else if filter_author {
                assert!(bulk_logged, "{label}");
                assert!(
                    bodies
                        .iter()
                        .all(|body| !body.contains("bulk fallback body")),
                    "filtered bulk exposed retained text: {label}"
                );
                assert!(!kept_pending, "{label}");
            } else if message {
                assert!(plain_logged, "plain delete missing: {label}");
                assert!(!kept_pending, "{label}");
                assert!(!bulk_logged, "plain delete also emitted bulk: {label}");
            } else if automod && bulk {
                assert!(
                    bulk_logged,
                    "failed automod was not replayed to bulk: {label}"
                );
                assert!(
                    bodies
                        .iter()
                        .any(|body| body.contains("last observed: bulk fallback body")),
                    "{label}"
                );
                assert!(!kept_pending, "{label}");
                assert!(!automod_logged, "{label}");
            } else if bulk {
                assert!(kept_pending, "bulk-only pending id was peeled: {label}");
                assert_eq!(messages.len(), 1, "{label}");
                assert!(
                    bodies.iter().any(|body| body.contains("903")
                        && body.contains("last observed: bulk fallback body")),
                    "undelivered bulk did not fall back: {label}"
                );
                assert!(!automod_logged, "{label}");
            } else {
                assert!(messages.is_empty(), "{label}");
            }
        }
    }
    assert!(messages.len() <= 1, "duplicate report: {label}");
}

fn observe_bulk_only_pending(f: &Fixture) -> crate::automod_delete_marks::AutomodDeleteAttempt {
    let attempt = f
        .app
        .automod_delete_marks
        .prepare_delete(789, 456, 123, "badword", "Bad words", "")
        .attempt;
    let mut retained = sample_retained("bulk fallback body");
    retained.continuous = false;
    assert!(
        observed_bulk_delete_report(
            &f.app,
            GuildId::new(789),
            ChannelId::new(456),
            MessageId::new(123),
            Some(&retained),
        )
        .is_none(),
        "observing a pending delete must not emit"
    );
    attempt
}

async fn replay_bulk_only_rest_failure(
    f: &Fixture,
    attempt: crate::automod_delete_marks::AutomodDeleteAttempt,
    sink: &Sink,
) -> crate::automod_delete_marks::UnconfirmedRemoval {
    let removal = f
        .app
        .automod_delete_marks
        .remove_unconfirmed(789, 456, 123, attempt);
    assert_eq!(
        removal.action,
        crate::automod_delete_marks::UnconfirmedMarkRemoval::ReplayPlainDelete
    );
    replay_unconfirmed_plain_delete(
        &f.app,
        sink,
        GuildId::new(789),
        ChannelId::new(456),
        MessageId::new(123),
        &removal,
    )
    .await;
    removal
}

fn sink_bodies(sink: &Sink) -> Vec<String> {
    sink.messages
        .lock()
        .iter()
        .map(|(channel, body)| format!("{channel} {body}"))
        .collect()
}

#[tokio::test]
async fn bulk_only_slot_saturation_replays_one_log_when_rest_fails() {
    for rest_during_inflight in [false, true] {
        let f = Fixture::new();
        db::upsert_log_channel(&f.app.db, 789, "message_bulk_delete", 903)
            .await
            .unwrap();
        f.app.invalidate_configs();
        let attempt = observe_bulk_only_pending(&f);
        let pending = [MessageId::new(123)];
        begin_bulk_delivery(&f.app, GuildId::new(789), ChannelId::new(456), &pending);
        let held: Vec<_> = (0..32)
            .map(|_| crate::snapshot_capture::acquire_report_slot(&f.app).unwrap())
            .collect();
        assert!(
            crate::snapshot_capture::acquire_report_slot(&f.app).is_none(),
            "report slots must be saturated"
        );
        let sink = Sink::default();
        if rest_during_inflight {
            let removal = replay_bulk_only_rest_failure(&f, attempt, &sink).await;
            assert!(removal.bulk_inflight);
            assert!(!removal.covered_by_bulk);
            assert!(
                sink.messages.lock().is_empty(),
                "in-flight bulk must defer the fallback"
            );
            settle_bulk_delivery(
                &f.app,
                &sink,
                GuildId::new(789),
                ChannelId::new(456),
                &pending,
                BulkDeliveryOutcome::Failed,
            )
            .await;
        } else {
            settle_bulk_delivery(
                &f.app,
                &sink,
                GuildId::new(789),
                ChannelId::new(456),
                &pending,
                BulkDeliveryOutcome::Failed,
            )
            .await;
            let removal = replay_bulk_only_rest_failure(&f, attempt, &sink).await;
            assert!(!removal.bulk_inflight);
            assert!(!removal.covered_by_bulk);
        }
        drop(held);
        let bodies = sink_bodies(&sink);
        assert_eq!(bodies.len(), 1, "{bodies:?}");
        assert!(
            bodies[0].contains("903") && bodies[0].contains("last observed: bulk fallback body"),
            "{bodies:?}"
        );
        assert!(
            !bodies[0].contains("Automod message deleted"),
            "fallback must not be labeled automod: {bodies:?}"
        );
    }
}

#[tokio::test]
async fn bulk_only_channel_or_blocked_bulk_suppresses_replay_when_rest_fails() {
    for blocked in [false, true] {
        let f = Fixture::new();
        db::upsert_log_channel(&f.app.db, 789, "message_bulk_delete", 903)
            .await
            .unwrap();
        if blocked {
            f.app.invalidate_configs();
            // Remembered at process start; the block lasts the full target TTL.
            f.app
                .remembered_discord_targets
                .remember_permanent_for_test(
                    crate::discord::DiscordRestTarget::GuildChannel {
                        guild: 789,
                        channel: 903,
                    },
                    f.app.start,
                );
        } else {
            set_log_filter(
                &f.app,
                "message_bulk_delete",
                Some(r#"{"users":[],"channels":["456"]}"#),
            )
            .await;
        }
        let cfg = f.app.configs.get(&f.app.db, 789).await.unwrap();
        assert!(
            bulk_log_suppressed(&f.app, &cfg, 789, ChannelId::new(456)),
            "blocked={blocked}"
        );
        let attempt = observe_bulk_only_pending(&f);
        let pending = [MessageId::new(123)];
        begin_bulk_delivery(&f.app, GuildId::new(789), ChannelId::new(456), &pending);
        let sink = Sink::default();
        let removal = replay_bulk_only_rest_failure(&f, attempt, &sink).await;
        assert!(removal.bulk_inflight, "blocked={blocked}");
        assert!(sink.messages.lock().is_empty());
        settle_bulk_delivery(
            &f.app,
            &sink,
            GuildId::new(789),
            ChannelId::new(456),
            &pending,
            BulkDeliveryOutcome::Failed,
        )
        .await;
        assert!(
            sink.messages.lock().is_empty(),
            "suppressed bulk fallback must not send: blocked={blocked} {:?}",
            sink_bodies(&sink)
        );
    }
}

#[tokio::test]
async fn bulk_only_author_filter_still_redacts_replay_when_rest_fails() {
    let f = Fixture::new();
    db::upsert_log_channel(&f.app.db, 789, "message_bulk_delete", 903)
        .await
        .unwrap();
    set_log_filter(
        &f.app,
        "message_bulk_delete",
        Some(r#"{"users":["42"],"channels":[]}"#),
    )
    .await;
    let cfg = f.app.configs.get(&f.app.db, 789).await.unwrap();
    assert!(
        !bulk_log_suppressed(&f.app, &cfg, 789, ChannelId::new(456)),
        "a user filter must not suppress the bulk summary"
    );
    let attempt = observe_bulk_only_pending(&f);
    let pending = [MessageId::new(123)];
    begin_bulk_delivery(&f.app, GuildId::new(789), ChannelId::new(456), &pending);
    let sink = Sink::default();
    let removal = replay_bulk_only_rest_failure(&f, attempt, &sink).await;
    assert!(removal.bulk_inflight);
    assert!(sink.messages.lock().is_empty());
    settle_bulk_delivery(
        &f.app,
        &sink,
        GuildId::new(789),
        ChannelId::new(456),
        &pending,
        BulkDeliveryOutcome::Failed,
    )
    .await;
    let bodies = sink_bodies(&sink);
    assert_eq!(bodies.len(), 1, "{bodies:?}");
    assert!(bodies[0].contains("903"), "{bodies:?}");
    assert!(bodies[0].contains("excluded by user filter"), "{bodies:?}");
    assert!(
        !bodies[0].contains("bulk fallback body"),
        "user filter exposed retained text: {bodies:?}"
    );
}

#[tokio::test]
async fn delivered_bulk_suppresses_the_rest_failure_replay() {
    for rest_during_inflight in [false, true] {
        let f = Fixture::new();
        db::upsert_log_channel(&f.app.db, 789, "message_bulk_delete", 903)
            .await
            .unwrap();
        f.app.invalidate_configs();
        let attempt = observe_bulk_only_pending(&f);
        let pending = [MessageId::new(123)];
        begin_bulk_delivery(&f.app, GuildId::new(789), ChannelId::new(456), &pending);
        let sink = Sink::default();
        if rest_during_inflight {
            let removal = replay_bulk_only_rest_failure(&f, attempt, &sink).await;
            assert!(removal.bulk_inflight);
            assert!(!removal.covered_by_bulk);
            assert!(sink.messages.lock().is_empty());
        }
        settle_bulk_delivery(
            &f.app,
            &sink,
            GuildId::new(789),
            ChannelId::new(456),
            &pending,
            BulkDeliveryOutcome::Delivered,
        )
        .await;
        if !rest_during_inflight {
            let removal = replay_bulk_only_rest_failure(&f, attempt, &sink).await;
            assert!(removal.covered_by_bulk);
            assert!(!removal.bulk_inflight);
        }
        assert!(
            sink.messages.lock().is_empty(),
            "a delivered bulk must not be logged again"
        );
    }
}

#[tokio::test]
async fn bulk_reservation_stays_atomic_with_the_pending_observation() {
    use crate::automod_delete_marks::{UnconfirmedMarkRemoval, set_bulk_reserve_gap_hook};
    use std::sync::mpsc;

    let f = Fixture::new();
    db::upsert_log_channel(&f.app.db, 789, "message_bulk_delete", 903)
        .await
        .unwrap();
    f.app.invalidate_configs();
    let attempt = f
        .app
        .automod_delete_marks
        .prepare_delete(789, 456, 123, "badword", "Bad words", "")
        .attempt;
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
    let mut retained = sample_retained("bulk fallback body");
    retained.continuous = false;
    let placement = place_bulk_delete(
        &f.app,
        GuildId::new(789),
        ChannelId::new(456),
        MessageId::new(123),
        Some(&retained),
        true,
    );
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
    assert_eq!(removal.action, UnconfirmedMarkRemoval::ReplayPlainDelete);
    assert!(
        removal.bulk_inflight,
        "REST must see the reservation; a gap between observe and reserve emits twice"
    );
    let mut transcript = BulkTranscript::new(1);
    transcript.keep_pending_automod(MessageId::new(123));
    transcript.push(MessageId::new(123), Some(&retained));
    assert!(transcript.worth_sending());
    let sink = Sink::default();
    replay_unconfirmed_plain_delete(
        &f.app,
        &sink,
        GuildId::new(789),
        ChannelId::new(456),
        MessageId::new(123),
        &removal,
    )
    .await;
    assert!(
        sink.messages.lock().is_empty(),
        "in-flight bulk defers the fallback: {:?}",
        sink_bodies(&sink)
    );
    settle_bulk_delivery(
        &f.app,
        &sink,
        GuildId::new(789),
        ChannelId::new(456),
        &transcript.pending_automod,
        BulkDeliveryOutcome::Failed,
    )
    .await;
    let bodies = sink_bodies(&sink);
    assert_eq!(bodies.len(), 1, "{bodies:?}");
    assert!(
        bodies[0].contains("last observed: bulk fallback body"),
        "{bodies:?}"
    );
}

async fn defer_then_expire(
    f: &Fixture,
    channel_event: &str,
    channel_id: i64,
) -> (Sink, crate::automod_delete_marks::UnconfirmedRemoval) {
    db::upsert_log_channel(&f.app.db, 789, channel_event, channel_id)
        .await
        .unwrap();
    f.app.invalidate_configs();
    let attempt = f
        .app
        .automod_delete_marks
        .prepare_delete(789, 456, 123, "badword", "Bad words", "")
        .attempt;
    let mut retained = sample_retained("expired-snapshot-secret");
    retained.continuous = false;
    retained.expires_at_ms = chrono::Utc::now().timestamp_millis() + 1_500;
    let placement = place_bulk_delete(
        &f.app,
        GuildId::new(789),
        ChannelId::new(456),
        MessageId::new(123),
        Some(&retained),
        true,
    );
    assert!(
        placement.reserved_pending,
        "{channel_event} pending id was not reserved"
    );
    let sink = Sink::default();
    let removal = f
        .app
        .automod_delete_marks
        .remove_unconfirmed(789, 456, 123, attempt);
    assert_eq!(
        removal.action,
        crate::automod_delete_marks::UnconfirmedMarkRemoval::ReplayPlainDelete
    );
    assert!(removal.bulk_inflight, "{channel_event}");
    assert_eq!(
        removal
            .retained
            .as_ref()
            .and_then(|row| row.fields.content.as_deref()),
        Some("expired-snapshot-secret"),
        "snapshot must still be valid when the replay is deferred"
    );
    replay_unconfirmed_plain_delete(
        &f.app,
        &sink,
        GuildId::new(789),
        ChannelId::new(456),
        MessageId::new(123),
        &removal,
    )
    .await;
    assert!(
        sink.messages.lock().is_empty(),
        "{channel_event} deferred replay sent early: {:?}",
        sink_bodies(&sink)
    );
    tokio::time::sleep(std::time::Duration::from_millis(2_000)).await;
    (sink, removal)
}

#[tokio::test]
async fn deferred_bulk_replay_drops_text_that_expires_while_inflight() {
    let f = Fixture::new();
    let (sink, _) = defer_then_expire(&f, "message_bulk_delete", 903).await;
    settle_bulk_delivery(
        &f.app,
        &sink,
        GuildId::new(789),
        ChannelId::new(456),
        &[MessageId::new(123)],
        BulkDeliveryOutcome::Failed,
    )
    .await;
    let bodies = sink_bodies(&sink);
    assert_eq!(bodies.len(), 1, "{bodies:?}");
    assert!(
        bodies[0].contains("retained snapshot unavailable"),
        "{bodies:?}"
    );
    assert!(
        !bodies[0].contains("expired-snapshot-secret"),
        "expired snapshot text was published: {bodies:?}"
    );
}

#[tokio::test]
async fn deferred_plain_replay_drops_text_that_expires_while_inflight() {
    let f = Fixture::new();
    let (sink, _) = defer_then_expire(&f, "message_delete", 902).await;
    settle_bulk_delivery(
        &f.app,
        &sink,
        GuildId::new(789),
        ChannelId::new(456),
        &[MessageId::new(123)],
        BulkDeliveryOutcome::Failed,
    )
    .await;
    let bodies = sink_bodies(&sink);
    assert_eq!(bodies.len(), 1, "{bodies:?}");
    assert!(bodies[0].contains("902"), "{bodies:?}");
    assert!(
        bodies[0].contains("unavailable (not captured)"),
        "{bodies:?}"
    );
    assert!(
        !bodies[0].contains("expired-snapshot-secret"),
        "expired snapshot text was published: {bodies:?}"
    );
}

#[tokio::test]
async fn ambiguous_bulk_log_survives_ttl_without_a_second_report() {
    let f = Fixture::new();
    db::upsert_log_channel(&f.app.db, 789, "message_bulk_delete", 903)
        .await
        .unwrap();
    f.app.invalidate_configs();
    let attempt = f
        .app
        .automod_delete_marks
        .prepare_delete(789, 456, 123, "badword", "Bad words", "")
        .attempt;
    let (_, reserved) = f
        .app
        .automod_delete_marks
        .observe_and_reserve_bulk_delete(789, 456, 123, None, true);
    assert!(reserved);
    assert!(
        f.app
            .automod_delete_marks
            .finish_bulk_delivery(789, 456, &[123], BulkDeliveryOutcome::Ambiguous)
            .is_empty()
    );
    // The paused clock starts at the settled delivery; prune past its TTL.
    tokio::time::pause();
    let settled = tokio::time::Instant::now().into_std();
    f.app
        .automod_delete_marks
        .prune_at(settled + std::time::Duration::from_secs(10 * 60 + 5));
    assert!(f.app.automod_delete_marks.bulk_log_contains(789, 456, 123));
    let removal = f
        .app
        .automod_delete_marks
        .remove_unconfirmed(789, 456, 123, attempt);
    assert_eq!(
        removal.action,
        crate::automod_delete_marks::UnconfirmedMarkRemoval::ReplayPlainDelete
    );
    assert!(removal.covered_by_bulk);
    let sink = Sink::default();
    replay_unconfirmed_plain_delete(
        &f.app,
        &sink,
        GuildId::new(789),
        ChannelId::new(456),
        MessageId::new(123),
        &removal,
    )
    .await;
    assert!(
        sink.messages.lock().is_empty(),
        "TTL dropped the ambiguous bulk row and a second report was emitted"
    );
    assert!(f.app.automod_delete_marks.bulk_log_contains(789, 456, 123));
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
            Some(sample_retained("queued-snapshot")),
            false,
        );
    }
    assert!(sink.messages.lock().is_empty());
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
    use crate::automod_delete_marks::{DeleteDisposition, MAX_AUTOMOD_DELETE_MARKS};

    let f = Fixture::new();
    db::upsert_log_channel(&f.app.db, 789, "automod_delete", 901)
        .await
        .unwrap();
    db::upsert_log_channel(&f.app.db, 789, "message_delete", 902)
        .await
        .unwrap();
    f.app.invalidate_configs();
    for message in 0..MAX_AUTOMOD_DELETE_MARKS as u64 {
        f.app
            .automod_delete_marks
            .prepare_delete(789, 456, message, "filler", "Filler", "");
    }
    let gateway_first = 50_000;
    let prepared = f.app.automod_delete_marks.prepare_delete(
        789,
        456,
        gateway_first,
        "badword",
        "Bad words",
        "",
    );
    assert_eq!(prepared.disposition, DeleteDisposition::Unmarked);
    assert!(
        observed_delete_report(
            &f.app,
            GuildId::new(789),
            ChannelId::new(456),
            MessageId::new(gateway_first),
            None,
        )
        .is_none(),
        "a saturated gateway delete must not log as message_delete"
    );
    let sink = Sink::default();
    complete_prepared_automod_delete(
        &f.app,
        &sink,
        &prepared,
        AutomodDeleteContext {
            guild_id: 789,
            channel: 456,
            message: gateway_first,
            rule_id: "badword",
            rule_name: "Bad words",
            reason: "",
        },
    )
    .await;
    let bodies = sink_bodies(&sink);
    assert_eq!(bodies.len(), 1, "{bodies:?}");
    assert!(
        bodies[0].starts_with("901 "),
        "dedicated automod channel: {bodies:?}"
    );
    assert!(bodies[0].contains("Bad words"), "{bodies:?}");
    assert!(bodies[0].contains("`badword`"), "{bodies:?}");
    assert!(
        !bodies[0].contains("902"),
        "plain delete channel was used: {bodies:?}"
    );
    assert!(
        observed_delete_report(
            &f.app,
            GuildId::new(789),
            ChannelId::new(456),
            MessageId::new(gateway_first),
            None,
        )
        .is_none()
    );
    assert_eq!(sink_bodies(&sink).len(), 1);

    let rest_first = 50_001;
    let prepared = f.app.automod_delete_marks.prepare_delete(
        789,
        456,
        rest_first,
        "repeat_text",
        "Repeated text",
        "",
    );
    assert_eq!(prepared.disposition, DeleteDisposition::Unmarked);
    let sink = Sink::default();
    complete_prepared_automod_delete(
        &f.app,
        &sink,
        &prepared,
        AutomodDeleteContext {
            guild_id: 789,
            channel: 456,
            message: rest_first,
            rule_id: "repeat_text",
            rule_name: "Repeated text",
            reason: "",
        },
    )
    .await;
    assert!(
        observed_delete_report(
            &f.app,
            GuildId::new(789),
            ChannelId::new(456),
            MessageId::new(rest_first),
            None,
        )
        .is_none()
    );
    let bodies = sink_bodies(&sink);
    assert_eq!(bodies.len(), 1, "{bodies:?}");
    assert!(bodies[0].starts_with("901 "), "{bodies:?}");
    assert!(bodies[0].contains("Repeated text"), "{bodies:?}");
    assert!(bodies[0].contains("`repeat_text`"), "{bodies:?}");
}

#[tokio::test]
async fn bulk_owner_does_not_emit_again_when_an_individual_route_appears() {
    let f = Fixture::new();
    db::upsert_log_channel(&f.app.db, 789, "message_bulk_delete", 903)
        .await
        .unwrap();
    f.app.invalidate_configs();
    let attempt =
        f.app
            .automod_delete_marks
            .prepare_delete(789, 456, 123, "badword", "Bad words", "");
    let mut transcript = BulkTranscript::new(1);
    let peeled = crate::snapshot_capture::peel_automod_bulk_chunk(
        &f.app,
        GuildId::new(789),
        ChannelId::new(456),
        &[MessageId::new(123)],
        &mut transcript,
        false,
    );
    assert!(peeled.is_empty());
    assert_eq!(transcript.pending_automod, vec![MessageId::new(123)]);
    db::upsert_log_channel(&f.app.db, 789, "automod_delete", 901)
        .await
        .unwrap();
    f.app.invalidate_configs();
    let sink = Sink::default();
    begin_bulk_delivery(
        &f.app,
        GuildId::new(789),
        ChannelId::new(456),
        &transcript.pending_automod,
    );
    let outcome = emit_retained_bulk_to(
        &f.app,
        &sink,
        GuildId::new(789),
        ChannelId::new(456),
        transcript,
    )
    .await;
    assert_eq!(outcome, BulkDeliveryOutcome::Delivered);
    settle_bulk_delivery(
        &f.app,
        &sink,
        GuildId::new(789),
        ChannelId::new(456),
        &[MessageId::new(123)],
        BulkDeliveryOutcome::Delivered,
    )
    .await;
    assert!(
        f.app
            .automod_delete_marks
            .confirm_prepared(
                &attempt,
                crate::automod_delete_marks::AutomodDeleteRoutes::default(),
                AutomodDeleteContext {
                    guild_id: 789,
                    channel: 456,
                    message: 123,
                    rule_id: "badword",
                    rule_name: "Bad words",
                    reason: "",
                },
            )
            .is_none(),
        "a delivered bulk transcript must keep the only report"
    );
    let bodies = sink_bodies(&sink);
    assert_eq!(bodies.len(), 1, "{bodies:?}");
    assert!(bodies[0].starts_with("903 "), "{bodies:?}");
    assert!(!bodies[0].contains("Automod message deleted"), "{bodies:?}");
}

#[tokio::test]
async fn inflight_bulk_releases_one_automod_report_only_if_the_send_fails() {
    let f = Fixture::new();
    db::upsert_log_channel(&f.app.db, 789, "message_bulk_delete", 903)
        .await
        .unwrap();
    f.app.invalidate_configs();
    let attempt =
        f.app
            .automod_delete_marks
            .prepare_delete(789, 456, 123, "badword", "Bad words", "");
    let mut transcript = BulkTranscript::new(1);
    let peeled = crate::snapshot_capture::peel_automod_bulk_chunk(
        &f.app,
        GuildId::new(789),
        ChannelId::new(456),
        &[MessageId::new(123)],
        &mut transcript,
        false,
    );
    assert!(peeled.is_empty());
    assert_eq!(transcript.pending_automod, vec![MessageId::new(123)]);
    db::upsert_log_channel(&f.app.db, 789, "automod_delete", 901)
        .await
        .unwrap();
    f.app.invalidate_configs();
    assert!(
        f.app
            .automod_delete_marks
            .confirm_prepared(
                &attempt,
                crate::automod_delete_marks::AutomodDeleteRoutes::default(),
                AutomodDeleteContext {
                    guild_id: 789,
                    channel: 456,
                    message: 123,
                    rule_id: "badword",
                    rule_name: "Bad words",
                    reason: "",
                },
            )
            .is_none()
    );
    let sink = Sink::default();
    assert!(sink_bodies(&sink).is_empty());
    settle_bulk_delivery(
        &f.app,
        &sink,
        GuildId::new(789),
        ChannelId::new(456),
        &[MessageId::new(123)],
        BulkDeliveryOutcome::Failed,
    )
    .await;
    let bodies = sink_bodies(&sink);
    assert_eq!(bodies.len(), 1, "{bodies:?}");
    assert!(bodies[0].starts_with("901 "), "{bodies:?}");
    assert!(bodies[0].contains("Bad words"), "{bodies:?}");
    assert!(bodies[0].contains("`badword`"), "{bodies:?}");
}

#[tokio::test]
async fn deferred_bulk_only_success_reports_when_the_send_fails() {
    let f = Fixture::new();
    db::upsert_log_channel(&f.app.db, 789, "message_bulk_delete", 903)
        .await
        .unwrap();
    f.app.invalidate_configs();
    let prepared =
        f.app
            .automod_delete_marks
            .prepare_delete(789, 456, 123, "badword", "Bad words", "");
    assert_eq!(
        prepared.disposition,
        crate::automod_delete_marks::DeleteDisposition::Stored
    );
    let mut transcript = BulkTranscript::new(1);
    let peeled = crate::snapshot_capture::peel_automod_bulk_chunk(
        &f.app,
        GuildId::new(789),
        ChannelId::new(456),
        &[MessageId::new(123)],
        &mut transcript,
        false,
    );
    assert!(peeled.is_empty());
    assert_eq!(transcript.pending_automod, vec![MessageId::new(123)]);
    begin_bulk_delivery(
        &f.app,
        GuildId::new(789),
        ChannelId::new(456),
        &transcript.pending_automod,
    );
    let sink = Sink::default();
    complete_prepared_automod_delete(
        &f.app,
        &sink,
        &prepared,
        AutomodDeleteContext {
            guild_id: 789,
            channel: 456,
            message: 123,
            rule_id: "badword",
            rule_name: "Bad words",
            reason: "",
        },
    )
    .await;
    assert!(
        sink_bodies(&sink).is_empty(),
        "success stays deferred while the bulk send is in flight"
    );
    let held = f
        .app
        .log_delivery_slots
        .try_acquire_many(4)
        .expect("the fixture has four delivery permits");
    // Preload config on real time, then advance the delivery-slot timeout on paused time.
    f.app.configs.get(&f.app.db, 789).await.unwrap();
    tokio::time::pause();
    let outcome = emit_retained_bulk_to(
        &f.app,
        &sink,
        GuildId::new(789),
        ChannelId::new(456),
        transcript,
    )
    .await;
    tokio::time::resume();
    assert_eq!(outcome, BulkDeliveryOutcome::Failed);
    assert!(
        sink_bodies(&sink).is_empty(),
        "a full delivery budget must fail before sending"
    );
    drop(held);
    settle_bulk_delivery(
        &f.app,
        &sink,
        GuildId::new(789),
        ChannelId::new(456),
        &[MessageId::new(123)],
        outcome,
    )
    .await;
    let bodies = sink_bodies(&sink);
    assert_eq!(bodies.len(), 1, "{bodies:?}");
    assert!(
        bodies[0].starts_with("903 "),
        "bulk-only guild keeps its one destination: {bodies:?}"
    );
}

#[tokio::test]
async fn overlapping_saturated_attempts_share_one_report() {
    use crate::automod_delete_marks::{
        DeleteDisposition, MAX_AUTOMOD_DELETE_MARKS, UnconfirmedMarkRemoval,
    };

    for success_then_failure in [true, false] {
        let f = Fixture::new();
        db::upsert_log_channel(&f.app.db, 789, "automod_delete", 901)
            .await
            .unwrap();
        db::upsert_log_channel(&f.app.db, 789, "message_delete", 902)
            .await
            .unwrap();
        f.app.invalidate_configs();
        for message in 0..MAX_AUTOMOD_DELETE_MARKS as u64 {
            f.app
                .automod_delete_marks
                .prepare_delete(789, 456, message, "filler", "Filler", "");
        }
        let message = 50_000;
        let first = f.app.automod_delete_marks.prepare_delete(
            789,
            456,
            message,
            "badword",
            "Bad words",
            "",
        );
        let second = f.app.automod_delete_marks.prepare_delete(
            789,
            456,
            message,
            "badword",
            "Bad words",
            "",
        );
        assert_eq!(first.disposition, DeleteDisposition::Unmarked);
        assert_eq!(second.disposition, DeleteDisposition::Unmarked);
        assert!(
            observed_delete_report(
                &f.app,
                GuildId::new(789),
                ChannelId::new(456),
                MessageId::new(message),
                None,
            )
            .is_none(),
            "one gateway delete stays pending until an attempt settles"
        );
        let sink = Sink::default();
        if success_then_failure {
            complete_prepared_automod_delete(
                &f.app,
                &sink,
                &second,
                AutomodDeleteContext {
                    guild_id: 789,
                    channel: 456,
                    message,
                    rule_id: "badword",
                    rule_name: "Bad words",
                    reason: "",
                },
            )
            .await;
            let removal =
                f.app
                    .automod_delete_marks
                    .remove_unconfirmed(789, 456, message, first.attempt);
            assert_eq!(removal.action, UnconfirmedMarkRemoval::Removed);
            replay_unconfirmed_plain_delete(
                &f.app,
                &sink,
                GuildId::new(789),
                ChannelId::new(456),
                MessageId::new(message),
                &removal,
            )
            .await;
        } else {
            let removal =
                f.app
                    .automod_delete_marks
                    .remove_unconfirmed(789, 456, message, first.attempt);
            assert_eq!(removal.action, UnconfirmedMarkRemoval::Removed);
            replay_unconfirmed_plain_delete(
                &f.app,
                &sink,
                GuildId::new(789),
                ChannelId::new(456),
                MessageId::new(message),
                &removal,
            )
            .await;
            complete_prepared_automod_delete(
                &f.app,
                &sink,
                &second,
                AutomodDeleteContext {
                    guild_id: 789,
                    channel: 456,
                    message,
                    rule_id: "badword",
                    rule_name: "Bad words",
                    reason: "",
                },
            )
            .await;
        }
        let bodies = sink_bodies(&sink);
        assert_eq!(bodies.len(), 1, "order {success_then_failure}: {bodies:?}");
        assert!(
            bodies[0].starts_with("901 "),
            "order {success_then_failure}: {bodies:?}"
        );
        assert!(bodies[0].contains("Bad words"), "{bodies:?}");
        assert!(bodies[0].contains("`badword`"), "{bodies:?}");
        assert!(
            bodies.iter().all(|body| !body.starts_with("902 ")),
            "plain replay duplicated the delete: {bodies:?}"
        );
        assert!(
            observed_delete_report(
                &f.app,
                GuildId::new(789),
                ChannelId::new(456),
                MessageId::new(message),
                None,
            )
            .is_none()
        );
    }
}

#[tokio::test]
async fn freed_live_slot_keeps_a_successful_overflow_owner() {
    use crate::automod_delete_marks::{
        DeleteDisposition, MAX_AUTOMOD_DELETE_MARKS, UnconfirmedMarkRemoval,
    };

    for younger_already_pending in [false, true] {
        let f = Fixture::new();
        db::upsert_log_channel(&f.app.db, 789, "automod_delete", 901)
            .await
            .unwrap();
        db::upsert_log_channel(&f.app.db, 789, "message_delete", 902)
            .await
            .unwrap();
        f.app.invalidate_configs();
        let mut filler = None;
        for message in 0..MAX_AUTOMOD_DELETE_MARKS as u64 {
            let attempt = f
                .app
                .automod_delete_marks
                .prepare_delete(789, 456, message, "filler", "Filler", "")
                .attempt;
            if message == 0 {
                filler = Some(attempt);
            }
        }
        let message = 50_000;
        let first = f.app.automod_delete_marks.prepare_delete(
            789,
            456,
            message,
            "badword",
            "Bad words",
            "",
        );
        assert_eq!(first.disposition, DeleteDisposition::Unmarked);
        let younger = if younger_already_pending {
            let younger = f.app.automod_delete_marks.prepare_delete(
                789,
                456,
                message,
                "badword",
                "Bad words",
                "",
            );
            assert_eq!(younger.disposition, DeleteDisposition::Unmarked);
            Some(younger)
        } else {
            None
        };
        let sink = Sink::default();
        complete_prepared_automod_delete(
            &f.app,
            &sink,
            &first,
            AutomodDeleteContext {
                guild_id: 789,
                channel: 456,
                message,
                rule_id: "badword",
                rule_name: "Bad words",
                reason: "",
            },
        )
        .await;
        let freed = f.app.automod_delete_marks.remove_unconfirmed(
            789,
            456,
            0,
            filler.expect("filler attempt"),
        );
        assert_eq!(freed.action, UnconfirmedMarkRemoval::Removed);
        let later = f.app.automod_delete_marks.prepare_delete(
            789,
            456,
            message,
            "badword",
            "Bad words",
            "",
        );
        assert_eq!(
            later.disposition,
            DeleteDisposition::Unmarked,
            "pending={younger_already_pending}: a free live slot must keep the overflow owner"
        );
        assert!(
            observed_delete_report(
                &f.app,
                GuildId::new(789),
                ChannelId::new(456),
                MessageId::new(message),
                None,
            )
            .is_none(),
            "pending={younger_already_pending}: the gateway echo must not log again"
        );
        for prepared in younger.iter().chain(std::iter::once(&later)) {
            let removal =
                f.app
                    .automod_delete_marks
                    .remove_unconfirmed(789, 456, message, prepared.attempt);
            assert_eq!(removal.action, UnconfirmedMarkRemoval::Removed);
            replay_unconfirmed_plain_delete(
                &f.app,
                &sink,
                GuildId::new(789),
                ChannelId::new(456),
                MessageId::new(message),
                &removal,
            )
            .await;
        }
        let bodies = sink_bodies(&sink);
        assert_eq!(
            bodies.len(),
            1,
            "pending={younger_already_pending}: {bodies:?}"
        );
        assert!(
            bodies[0].starts_with("901 "),
            "pending={younger_already_pending}: {bodies:?}"
        );
        assert!(bodies[0].contains("Bad words"), "{bodies:?}");
        assert!(bodies[0].contains("`badword`"), "{bodies:?}");
        assert!(
            bodies.iter().all(|body| !body.starts_with("902 ")),
            "plain replay duplicated the delete: {bodies:?}"
        );
    }
}

#[tokio::test]
async fn overlapping_saturated_failures_replay_one_plain_delete() {
    use crate::automod_delete_marks::{
        DeleteDisposition, MAX_AUTOMOD_DELETE_MARKS, UnconfirmedMarkRemoval,
    };

    let f = Fixture::new();
    db::upsert_log_channel(&f.app.db, 789, "automod_delete", 901)
        .await
        .unwrap();
    db::upsert_log_channel(&f.app.db, 789, "message_delete", 902)
        .await
        .unwrap();
    f.app.invalidate_configs();
    for message in 0..MAX_AUTOMOD_DELETE_MARKS as u64 {
        f.app
            .automod_delete_marks
            .prepare_delete(789, 456, message, "filler", "Filler", "");
    }
    let message = 50_000;
    let first =
        f.app
            .automod_delete_marks
            .prepare_delete(789, 456, message, "badword", "Bad words", "");
    let second =
        f.app
            .automod_delete_marks
            .prepare_delete(789, 456, message, "badword", "Bad words", "");
    assert_eq!(first.disposition, DeleteDisposition::Unmarked);
    assert_eq!(second.disposition, DeleteDisposition::Unmarked);
    assert!(
        observed_delete_report(
            &f.app,
            GuildId::new(789),
            ChannelId::new(456),
            MessageId::new(message),
            None,
        )
        .is_none()
    );
    let sink = Sink::default();
    let first_removal =
        f.app
            .automod_delete_marks
            .remove_unconfirmed(789, 456, message, first.attempt);
    assert_eq!(first_removal.action, UnconfirmedMarkRemoval::Removed);
    replay_unconfirmed_plain_delete(
        &f.app,
        &sink,
        GuildId::new(789),
        ChannelId::new(456),
        MessageId::new(message),
        &first_removal,
    )
    .await;
    let second_removal =
        f.app
            .automod_delete_marks
            .remove_unconfirmed(789, 456, message, second.attempt);
    assert_eq!(
        second_removal.action,
        UnconfirmedMarkRemoval::ReplayPlainDelete
    );
    replay_unconfirmed_plain_delete(
        &f.app,
        &sink,
        GuildId::new(789),
        ChannelId::new(456),
        MessageId::new(message),
        &second_removal,
    )
    .await;
    let bodies = sink_bodies(&sink);
    assert_eq!(bodies.len(), 1, "{bodies:?}");
    assert!(bodies[0].starts_with("902 "), "{bodies:?}");
    assert!(
        bodies.iter().all(|body| !body.starts_with("901 ")),
        "{bodies:?}"
    );
}

#[tokio::test]
async fn peeled_delete_uses_bulk_when_the_individual_route_disappears() {
    let f = Fixture::new();
    db::upsert_log_channel(&f.app.db, 789, "automod_delete", 901)
        .await
        .unwrap();
    db::upsert_log_channel(&f.app.db, 789, "message_bulk_delete", 903)
        .await
        .unwrap();
    f.app.invalidate_configs();
    let attempt =
        f.app
            .automod_delete_marks
            .prepare_delete(789, 456, 123, "badword", "Bad words", "");
    let mut transcript = BulkTranscript::new(1);
    let peeled = crate::snapshot_capture::peel_automod_bulk_chunk(
        &f.app,
        GuildId::new(789),
        ChannelId::new(456),
        &[MessageId::new(123)],
        &mut transcript,
        true,
    );
    assert!(peeled.is_empty());
    assert!(transcript.pending_automod.is_empty());
    assert_eq!(transcript.total, 0);
    db::delete_log_channel(&f.app.db, 789, "automod_delete")
        .await
        .unwrap();
    f.app.invalidate_configs();
    let settlement = f
        .app
        .automod_delete_marks
        .confirm_prepared(
            &attempt,
            crate::automod_delete_marks::AutomodDeleteRoutes::default(),
            AutomodDeleteContext {
                guild_id: 789,
                channel: 456,
                message: 123,
                rule_id: "badword",
                rule_name: "Bad words",
                reason: "",
            },
        )
        .expect("peeled delete still settles");
    assert!(settlement.fallback_to_bulk);
    let sink = Sink::default();
    emit_reconciled_automod_delete(
        &f.app,
        &sink,
        AutomodDeleteContext {
            guild_id: 789,
            channel: 456,
            message: 123,
            rule_id: &settlement.rule_id,
            rule_name: &settlement.rule_name,
            reason: &settlement.reason,
        },
        settlement.retained.as_ref(),
        settlement.fallback_to_bulk,
    )
    .await;
    let bodies = sink_bodies(&sink);
    assert_eq!(bodies.len(), 1, "{bodies:?}");
    assert!(
        bodies[0].starts_with("903 "),
        "bulk destination remains: {bodies:?}"
    );
    assert!(
        bodies.iter().all(|body| !body.starts_with("901 ")),
        "{bodies:?}"
    );
}

#[tokio::test]
async fn single_gateway_success_uses_bulk_only_route() {
    use crate::automod_delete_marks::MAX_AUTOMOD_DELETE_MARKS;

    for overflow in [false, true] {
        let f = Fixture::new();
        db::upsert_log_channel(&f.app.db, 789, "message_bulk_delete", 903)
            .await
            .unwrap();
        f.app.invalidate_configs();
        if overflow {
            for message in 0..MAX_AUTOMOD_DELETE_MARKS as u64 {
                f.app
                    .automod_delete_marks
                    .prepare_delete(789, 456, message, "filler", "Filler", "");
            }
        }
        let prepared = f.app.automod_delete_marks.prepare_delete(
            789,
            456,
            50_000,
            "badword",
            "Bad words",
            "blocked term",
        );
        assert!(
            observed_delete_report(
                &f.app,
                GuildId::new(789),
                ChannelId::new(456),
                MessageId::new(50_000),
                None,
            )
            .is_none()
        );
        let sink = Sink::default();
        complete_prepared_automod_delete(
            &f.app,
            &sink,
            &prepared,
            AutomodDeleteContext {
                guild_id: 789,
                channel: 456,
                message: 50_000,
                rule_id: "badword",
                rule_name: "Bad words",
                reason: "blocked term",
            },
        )
        .await;
        let messages = sink.messages.lock();
        assert_eq!(
            messages.len(),
            1,
            "single gateway success lost its bulk-only owner (overflow={overflow})"
        );
        assert_eq!(messages[0].0, ChannelId::new(903));
    }
}

#[tokio::test]
async fn prepared_success_confirms_before_delivery_admission() {
    for spawned in [false, true] {
        let f = Fixture::new();
        let permits = Arc::clone(&f.app.log_delivery_slots)
            .acquire_many_owned(f.app.cfg.log.discord_concurrency as u32)
            .await
            .unwrap();
        let prepared = f.app.automod_delete_marks.prepare_delete(
            789,
            456,
            123,
            "badword",
            "Bad words",
            "blocked term",
        );
        let sink = Arc::new(Sink::default());
        if spawned {
            spawn_prepared_automod_delete(
                Arc::clone(&f.app),
                Arc::clone(&sink),
                prepared,
                OwnedAutomodDeleteContext {
                    guild_id: 789,
                    channel: 456,
                    message: 123,
                    rule_id: "badword".into(),
                    rule_name: "Bad words".into(),
                    reason: "blocked term".into(),
                },
            )
            .await;
        } else {
            complete_prepared_automod_delete(
                &f.app,
                sink.as_ref(),
                &prepared,
                AutomodDeleteContext {
                    guild_id: 789,
                    channel: 456,
                    message: 123,
                    rule_id: "badword",
                    rule_name: "Bad words",
                    reason: "blocked term",
                },
            )
            .await;
        }
        drop(permits);
        let report = observed_delete_report(
            &f.app,
            GuildId::new(789),
            ChannelId::new(456),
            MessageId::new(123),
            None,
        )
        .expect("success stays confirmed even while all delivery slots are held");
        assert_eq!(report.event, "automod_delete");
        assert_eq!(report.vars["rule"], "Bad words");
    }
}

#[tokio::test]
async fn full_mark_maps_leave_only_the_gateway_report() {
    use crate::automod_delete_marks::{DeleteDisposition, MAX_AUTOMOD_DELETE_MARKS};
    let f = Fixture::new();
    db::upsert_log_channel(&f.app.db, 789, "automod_delete", 901)
        .await
        .unwrap();
    db::upsert_log_channel(&f.app.db, 789, "message_delete", 902)
        .await
        .unwrap();
    f.app.invalidate_configs();
    for message in 0..(MAX_AUTOMOD_DELETE_MARKS as u64 * 2) {
        f.app
            .automod_delete_marks
            .prepare_delete(789, 456, message, "filler", "Filler", "");
    }
    for gateway_first in [false, true] {
        let message = if gateway_first { 50_000 } else { 50_001 };
        let prepared = f.app.automod_delete_marks.prepare_delete(
            789,
            456,
            message,
            "badword",
            "Bad words",
            "blocked term",
        );
        assert_eq!(prepared.disposition, DeleteDisposition::Untracked);
        let sink = Sink::default();
        if gateway_first {
            let report = observed_delete_report(
                &f.app,
                GuildId::new(789),
                ChannelId::new(456),
                MessageId::new(message),
                None,
            )
            .unwrap();
            emit_to(&f.app, &sink, report.guild_id, report.event, report.vars).await;
        }
        complete_prepared_automod_delete(
            &f.app,
            &sink,
            &prepared,
            AutomodDeleteContext {
                guild_id: 789,
                channel: 456,
                message,
                rule_id: "badword",
                rule_name: "Bad words",
                reason: "blocked term",
            },
        )
        .await;
        if !gateway_first {
            let report = observed_delete_report(
                &f.app,
                GuildId::new(789),
                ChannelId::new(456),
                MessageId::new(message),
                None,
            )
            .unwrap();
            emit_to(&f.app, &sink, report.guild_id, report.event, report.vars).await;
        }
        let sent = sink.messages.lock();
        assert_eq!(sent.len(), 1, "full maps must not produce two reports");
        assert_eq!(sent[0].0, ChannelId::new(902));
    }
}

#[tokio::test]
async fn queued_bulk_fallback_rechecks_configuration() {
    for automod in [false, true] {
        for change in ["disabled", "channel", "user", "destination"] {
            let f = Fixture::new();
            db::upsert_log_channel(&f.app.db, 789, "message_bulk_delete", 903)
                .await
                .unwrap();
            f.app.invalidate_configs();
            let retained = sample_retained("queued-private-text");
            let sink = Sink::default();
            let held = f.app.log_delivery_slots.try_acquire_many(4).unwrap();
            let send = async {
                if automod {
                    emit_reconciled_automod_delete(
                        &f.app,
                        &sink,
                        AutomodDeleteContext {
                            guild_id: 789,
                            channel: 456,
                            message: 123,
                            rule_id: "badword",
                            rule_name: "Bad words",
                            reason: "",
                        },
                        Some(&retained),
                        true,
                    )
                    .await;
                } else {
                    emit_replayed_plain_delete(
                        &f.app,
                        &sink,
                        GuildId::new(789),
                        ChannelId::new(456),
                        MessageId::new(123),
                        Some(&retained),
                        false,
                    )
                    .await;
                }
            };
            tokio::pin!(send);
            tokio::select! {
                _ = &mut send => panic!("fallback completed before admission"),
                _ = tokio::time::timeout(Duration::from_secs(2), async {
                    while f.app.log_delivery_waiters.available_permits() == 128 {
                        tokio::task::yield_now().await;
                    }
                }) => {
                    assert_eq!(f.app.log_delivery_waiters.available_permits(), 127);
                }
            }
            match change {
                "disabled" => db::delete_log_channel(&f.app.db, 789, "message_bulk_delete")
                    .await
                    .unwrap(),
                "channel" => {
                    set_log_filter(
                        &f.app,
                        "message_bulk_delete",
                        Some(r#"{"channels":["456"],"users":[]}"#),
                    )
                    .await
                }
                "user" => {
                    set_log_filter(
                        &f.app,
                        "message_bulk_delete",
                        Some(r#"{"channels":[],"users":["42"]}"#),
                    )
                    .await
                }
                "destination" => db::upsert_log_channel(&f.app.db, 789, "message_bulk_delete", 904)
                    .await
                    .unwrap(),
                _ => unreachable!(),
            }
            f.app.invalidate_configs();
            drop(held);
            send.await;
            let bodies = sink_bodies(&sink);
            match change {
                "disabled" | "channel" => {
                    assert!(bodies.is_empty(), "{automod} {change}: {bodies:?}")
                }
                "user" => {
                    assert_eq!(bodies.len(), 1, "{automod}: {bodies:?}");
                    assert!(!bodies[0].contains("queued-private-text"), "{bodies:?}");
                    assert!(bodies[0].contains("excluded"), "{bodies:?}");
                }
                "destination" => {
                    assert_eq!(bodies.len(), 1, "{automod}: {bodies:?}");
                    assert!(bodies[0].starts_with("904 "), "{bodies:?}");
                    assert!(bodies[0].contains("queued-private-text"), "{bodies:?}");
                }
                _ => unreachable!(),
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
    for automod in [false, true] {
        let f = Fixture::new();
        db::upsert_log_channel(&f.app.db, 789, "message_delete", 902)
            .await
            .unwrap();
        f.app.invalidate_configs();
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
                    AutomodDeleteContext {
                        guild_id: 789,
                        channel: 456,
                        message: 123,
                        rule_id: "badword",
                        rule_name: "Bad words",
                        reason: "",
                    },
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
                    GuildId::new(789),
                    ChannelId::new(456),
                    MessageId::new(123),
                    Some(&retained),
                    queued_expiry_clock(&expiry_clock),
                )
                .await;
            }
        };
        tokio::pin!(send);
        tokio::select! {
            _ = &mut send => panic!("delete completed before admission"),
            _ = tokio::time::timeout(Duration::from_secs(2), async {
                while f.app.log_delivery_waiters.available_permits() == 128 {
                    tokio::task::yield_now().await;
                }
            }) => {
                assert_eq!(f.app.log_delivery_waiters.available_permits(), 127);
            }
        }
        assert!(retained.expires_at_ms > expiry_clock.load(Ordering::SeqCst));
        // The snapshot expires while the delete waits for a delivery slot.
        expiry_clock.store(retained.expires_at_ms, Ordering::SeqCst);
        drop(held);
        send.await;
        let bodies = sink_bodies(&sink);
        assert_eq!(bodies.len(), 1, "{automod}: {bodies:?}");
        assert!(bodies[0].contains("123"), "{bodies:?}");
        assert!(bodies[0].contains("unavailable"), "{bodies:?}");
        assert!(!bodies[0].contains("expired-snapshot-secret"), "{bodies:?}");
    }
}

#[tokio::test]
async fn queued_prebuilt_report_drops_expired_fields() {
    use std::sync::atomic::{AtomicI64, Ordering};
    for reserved in [false, true] {
        for edit in [false, true] {
            let f = Fixture::new();
            let event = if edit {
                "message_edit"
            } else {
                "automod_delete"
            };
            db::upsert_log_channel(&f.app.db, 789, event, 902)
                .await
                .unwrap();
            f.app.invalidate_configs();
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
            let mut report = automod_delete_report(
                &f.app,
                AutomodDeleteContext {
                    guild_id: 789,
                    channel: 456,
                    message: 123,
                    rule_id: "badword",
                    rule_name: "Bad words",
                    reason: "",
                },
                None,
            );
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
            use std::future::Future;
            let first =
                std::future::poll_fn(|cx| std::task::Poll::Ready(send.as_mut().poll(cx))).await;
            assert!(first.is_pending());
            assert_eq!(f.app.log_delivery_waiters.available_permits(), 127);
            assert!(retained.expires_at_ms > expiry_clock.load(Ordering::SeqCst));
            // The fields expire while the report waits for a delivery slot.
            expiry_clock.store(retained.expires_at_ms, Ordering::SeqCst);
            drop(held);
            assert_eq!(send.await, Delivery::Sent);
            let bodies = sink_bodies(&sink);
            assert_eq!(bodies.len(), 1, "{bodies:?}");
            assert!(bodies[0].contains("123"), "{bodies:?}");
            assert!(bodies[0].contains("snapshot expired"), "{bodies:?}");
            assert!(!bodies[0].contains("expired-snapshot-secret"), "{bodies:?}");
            assert!(!bodies[0].contains("expired-attachment"), "{bodies:?}");
            if edit {
                assert!(bodies[0].contains("still-valid-edit"), "{bodies:?}");
            }
        }
    }
}
