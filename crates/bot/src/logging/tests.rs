use super::*;

// Inspect the real builder payload while retaining the existing evidence assertions.
pub(crate) fn log_text(message: &serde_json::Value) -> String {
    assert!(
        message.get("content").is_none(),
        "log content must be an embed"
    );
    assert!(
        message.get("flags").is_none(),
        "the log embed must remain visible"
    );
    assert_eq!(message["embeds"].as_array().unwrap().len(), 1);
    let embed = &message["embeds"][0];
    assert!(embed["color"].as_u64().is_some());
    let fields = embed["fields"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let title = embed["title"].as_str().unwrap();
    // Shipped layouts carry one map emoji per title and label; custom text stays plain.
    let mut text = if fields.is_empty() {
        assert_eq!(map_emoji_prefix(title), None, "custom title: {title}");
        title.to_string()
    } else {
        let emoji = map_emoji_prefix(title).expect(title);
        assert!(
            jmodguard::emoji::EVENTS
                .iter()
                .chain(jmodguard::emoji::ACTIONS)
                .any(|(_, known)| *known == emoji),
            "{title}"
        );
        title[emoji.len() + 1..].to_string()
    };
    if let Some(description) = embed["description"].as_str() {
        text.push_str("\n\n");
        text.push_str(description);
    }
    for (index, field) in fields.iter().enumerate() {
        let name = field["name"].as_str().unwrap();
        let emoji = map_emoji_prefix(name).expect(name);
        let label = &name[emoji.len() + 1..];
        assert_eq!(jmodguard::emoji::label(label), Some(emoji), "{name}");
        text.push_str(if index == 0 { "\n\n" } else { "\n" });
        text.push_str(&format!(
            "**{}:** {}",
            label,
            field["value"].as_str().unwrap()
        ));
    }
    text
}

/// The map emoji (followed by one space) that starts `text`, if any.
pub(crate) fn map_emoji_prefix(text: &str) -> Option<&'static str> {
    jmodguard::emoji::all().find(|emoji| {
        text.strip_prefix(emoji)
            .is_some_and(|rest| rest.starts_with(' '))
    })
}

use crate::config::BotProcessConfig;
use crate::db::Db;
use crate::db::SqlExecutor;
use crate::state::BotState;
use parking_lot::Mutex;

fn snapshot_row(content: Option<&str>, author_id: Option<i64>) -> MessageSnapshot {
    MessageSnapshot {
        guild_id: 789,
        channel_id: 456,
        message_id: 123,
        fields: crate::db::guild_data::SnapshotFields {
            content: content.map(str::to_string),
            author_id,
            ..Default::default()
        },
        created_at_ms: 1,
        first_observed_at_ms: 1,
        last_observed_at_ms: 2,
        edit_at_ms: None,
        expires_at_ms: 86_400_001,
        generation: 1,
        coverage_epoch: 1,
        continuous: false,
        content_supplied: false,
        attachments_supplied: false,
    }
}

fn stub_message_report(event: &'static str) -> MessageReport {
    MessageReport {
        retained_expiries: Default::default(),
        guild_id: GuildId::new(789),
        event,
        vars: message_vars(GuildId::new(789), ChannelId::new(456), MessageId::new(123)),
    }
}

fn test_user(id: u64, name: &str) -> serenity::model::user::User {
    let mut user = serenity::model::user::User::default();
    user.id = serenity::model::id::UserId::new(id);
    user.name = name.into();
    user
}

fn vars_map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).into(), (*v).into()))
        .collect()
}

async fn poll_once<F: std::future::Future + Unpin>(fut: &mut F) -> std::task::Poll<F::Output> {
    std::future::poll_fn(|cx| std::task::Poll::Ready(std::pin::Pin::new(&mut *fut).poll(cx))).await
}

#[tokio::test]
async fn committed_snapshot_transition_reaches_edit_and_delete_delivery() {
    use crate::db::guild_data::{SnapshotFields, SnapshotObservation, SnapshotOutcome};
    let f = Fixture::new();
    let enrollment = f.enroll(789, 100).await;
    f.app.tenant.activate(enrollment.clone()).await.unwrap();
    let (store, scope) = f.app.tenant.live(enrollment).await.unwrap();
    f.set_log_channel("message_edit", 456).await;
    f.set_log_channel("message_delete", 456).await;
    // The store compares retention with its real write clock, so this fixture
    // message is created in the future and stays unexpired for the whole test.
    let now = 4_102_444_800_000;
    let observation = SnapshotObservation {
        channel_id: 456,
        message_id: 123,
        created_at_ms: now - 1000,
        observed_at_ms: now,
        edit_at_ms: None,
        coverage_epoch: 7,
        fields: SnapshotFields {
            content: Some("before text".into()),
            attachments: Some(Vec::new()),
            author_id: Some(42),
            author_name: Some("human".into()),
            ..Default::default()
        },
    };
    assert_eq!(
        store
            .observe_snapshot(scope.clone(), observation.clone())
            .await
            .unwrap(),
        SnapshotOutcome::Stored
    );
    let mut edit_obs = observation;
    edit_obs.fields.author_id = None;
    edit_obs.fields.author_name = None;
    let sink = Sink::default();
    for (step, text, ts, expected_before) in [
        (1, "after text", FIRST_EDIT, "before text"),
        (2, "final text", SECOND_EDIT, "after text"),
    ] {
        edit_obs.observed_at_ms = now + step;
        edit_obs.edit_at_ms = Some(now + step);
        edit_obs.fields.content = Some(text.into());
        let transition = store
            .apply_snapshot_edit_existing(scope.clone(), edit_obs.clone())
            .await
            .unwrap();
        assert_eq!(transition.outcome, SnapshotOutcome::Stored);
        assert_eq!(
            transition
                .before
                .as_ref()
                .unwrap()
                .fields
                .content
                .as_deref(),
            Some(expected_before)
        );
        assert_eq!(
            transition.after.as_ref().unwrap().fields.content.as_deref(),
            Some(text)
        );
        let mut edit = edit_report(
            &edited_at(serde_json::json!({"content": text}), ts),
            Some(42),
        )
        .unwrap();
        apply_retained_edit(
            &mut edit,
            transition.before.as_ref(),
            transition.after.as_ref(),
        );
        assert_eq!(
            emit_to(&f.app, &sink, edit.guild_id, edit.event, edit.vars).await,
            Delivery::Sent
        );
    }
    let deleted = store
        .take_snapshot_at_epoch(scope, 456, 123, now + 3, 7)
        .await
        .unwrap()
        .unwrap();
    let mut deletion = stub_message_report("message_delete");
    apply_retained_delete(&mut deletion, Some(&deleted));
    assert_eq!(
        emit_to(
            &f.app,
            &sink,
            deletion.guild_id,
            deletion.event,
            deletion.vars
        )
        .await,
        Delivery::Sent
    );
    let messages = sink.messages.lock();
    let texts: Vec<_> = messages.iter().map(|(_, m)| log_text(m)).collect();
    assert!(texts[0].contains("before text") && texts[0].contains("after text"));
    assert!(texts[1].contains("after text") && texts[1].contains("final text"));
    assert!(texts[2].contains("final text") && texts[2].contains("<@42>"));
}

const FIRST_EDIT: &str = "2026-09-21T00:00:01.000Z";
const SECOND_EDIT: &str = "2026-09-21T00:00:02.000Z";

fn update(fields: serde_json::Value) -> MessageUpdateEvent {
    let mut value = serde_json::json!({"id":"123", "channel_id":"456", "guild_id":"789"});
    value
        .as_object_mut()
        .unwrap()
        .extend(fields.as_object().unwrap().clone());
    serde_json::from_value(value).unwrap()
}

fn edited(fields: serde_json::Value) -> MessageUpdateEvent {
    edited_at(fields, FIRST_EDIT)
}

fn edited_at(mut fields: serde_json::Value, timestamp: &str) -> MessageUpdateEvent {
    fields.as_object_mut().unwrap().insert(
        "edited_timestamp".into(),
        serde_json::Value::String(timestamp.to_string()),
    );
    update(fields)
}

fn edit_report(event: &MessageUpdateEvent, known_author_id: Option<u64>) -> Option<MessageReport> {
    message_update_report(event, known_author_id, None, None)
}

#[test]
fn message_update_report_filters_non_edits_dms_and_bot_own_logs() {
    let report = edit_report(&edited(serde_json::json!({"content":"new text"})), None).unwrap();
    assert_eq!(report.vars["after"], "new text");
    assert_eq!(report.vars["before"], "unavailable (not captured)");
    assert_eq!(report.vars["mention"], "unavailable");
    assert_eq!(
        report.vars["message_url"],
        "https://discord.com/channels/789/456/123"
    );
    let attachment_only =
        edit_report(&edited(serde_json::json!({"attachments":[]})), None).unwrap();
    assert_eq!(attachment_only.vars["attachments"], "0");
    assert_eq!(attachment_only.vars["after"], "not supplied in this update");
    assert_eq!(
        edit_report(&edited(serde_json::json!({"content":""})), None)
            .unwrap()
            .vars["after"],
        ""
    );

    let mut dm = edited(serde_json::json!({"content":"private"}));
    dm.guild_id = None;
    let ignored = [
        dm,
        update(serde_json::json!({"embeds":[],"pinned":true})),
        update(serde_json::json!({
            "content":"https://tenor.com/view/example-gif-21572821",
            "attachments":[],
            "embeds":[{"url":"https://tenor.com/view/example.gif"}]
        })),
        update(serde_json::json!({"content":"new text"})),
        update(serde_json::json!({"attachments":[]})),
        update(serde_json::json!({
            "content":"replying to that gif",
            "attachments":[],
            "type": 19,
            "timestamp":"2026-09-22T14:52:00.000Z",
            "message_reference": {"message_id":"111","channel_id":"456","guild_id":"789"}
        })),
    ];
    for event in &ignored {
        assert!(edit_report(event, None).is_none());
    }

    let nested =
        "**:pencil2: Message updated in <#456>**\nCurrent text: https://tenor.com/view/example";
    let mut log_update = edited(serde_json::json!({"content": nested}));
    log_update.author = Some(test_user(99, "jModGuard"));
    assert!(message_update_report(&log_update, None, Some(99), None).is_none());
    assert_eq!(
        message_update_report(&log_update, None, Some(1), None)
            .unwrap()
            .vars["after"],
        nested
    );
    let mut anonymous = edited(serde_json::json!({"content": nested}));
    anonymous.author = None;
    assert!(message_update_report(&anonymous, Some(99), Some(99), None).is_none());
    assert_eq!(
        message_update_report(&anonymous, Some(99), Some(1), None)
            .unwrap()
            .vars["user_id"],
        "99"
    );
}

#[test]
fn delivery_uses_visible_embed_suppresses_mentions_and_bounds_unicode() {
    let payload = serde_json::to_value(log_message(
        "system",
        "{content}",
        &vars_map(&[(
            "content",
            &format!("@everyone <@123> <@&456> {}", "🦀".repeat(3000)),
        )]),
    ))
    .unwrap();
    assert_eq!(payload["allowed_mentions"]["parse"], serde_json::json!([]));
    assert_eq!(payload["allowed_mentions"]["replied_user"], false);
    assert!(payload.get("flags").is_none());
    assert!(payload.get("content").is_none());
    assert_eq!(payload["embeds"][0]["title"], "System notice");
    assert_eq!(payload["embeds"][0]["color"], jmodguard::log_embeds::YELLOW);
    let text = payload["embeds"][0]["description"].as_str().unwrap();
    assert!(text.encode_utf16().count() <= 4096);
    assert!(text.starts_with("@everyone <@123> <@&456>"));
    assert!(text.ends_with('…'));
}

struct Fixture {
    app: Arc<BotState>,
    path: std::path::PathBuf,
}
impl Fixture {
    fn new() -> Self {
        Self::with_timeout(1)
    }
    fn with_timeout(timeout_secs: u64) -> Self {
        let path =
            std::env::temp_dir().join(format!("jmodguard_logs_{:032x}.db", rand::random::<u128>()));
        Self::open_at(path, timeout_secs)
    }
    fn from_core(core: &CoreTemplate, timeout_secs: u64) -> Self {
        let path =
            std::env::temp_dir().join(format!("jmodguard_logs_{:032x}.db", rand::random::<u128>()));
        core.copy_to(&path);
        Self::open_at(path, timeout_secs)
    }
    fn open_at(path: std::path::PathBuf, timeout_secs: u64) -> Self {
        let db = Db::open(&path, 2).unwrap();
        let mut cfg = BotProcessConfig::default();
        cfg.log.discord_concurrency = 1;
        cfg.log.discord_timeout_secs = timeout_secs;
        let app = BotState::new(cfg, db).unwrap();
        app.activation.mark_lock_held(true);
        Self { app, path }
    }

    async fn enroll(&self, guild_id: i64, revision: i64) -> db::GuildEnrollment {
        db::enroll_guild(&self.app.db, guild_id, revision)
            .await
            .unwrap()
            .unwrap()
    }

    async fn set_log_channel(&self, event: &str, channel: i64) {
        self.set_guild_log_channel(789, event, channel).await;
    }

    async fn set_guild_log_channel(&self, guild_id: i64, event: &str, channel: i64) {
        db::upsert_log_channel(&self.app.db, guild_id, event, channel)
            .await
            .unwrap();
    }

    async fn set_filter(&self, event: &str, data: &str) {
        self.set_guild_filter(789, event, data).await;
    }

    async fn set_guild_filter(&self, guild_id: i64, event: &str, data: &str) {
        let (event, data) = (event.to_string(), data.to_string());
        self.app
            .db
            .with_conn(move |conn| {
                conn.execute_bounded(
                    "INSERT INTO log_filters(guild_id,event_type,data) VALUES(?1,?2,?3)",
                    db::params![guild_id, event, data],
                    65_536,
                )?;
                Ok(())
            })
            .await
            .unwrap();
    }

    async fn emit(&self, sink: &impl LogDelivery, event: &str) -> Delivery {
        self.emit_vars(sink, event, BTreeMap::new()).await
    }

    async fn emit_vars(
        &self,
        sink: &impl LogDelivery,
        event: &str,
        vars: BTreeMap<String, String>,
    ) -> Delivery {
        emit_to(&self.app, sink, GuildId::new(789), event, vars).await
    }

    async fn exec_sql(&self, sql: &'static str) {
        self.app
            .db
            .with_conn(move |conn| conn.execute_batch_bounded(sql, 65_536))
            .await
            .unwrap();
    }

    async fn set_system_destination(
        &self,
        enrollment: db::GuildEnrollment,
        channel_id: Option<i64>,
    ) {
        let reply = db::apply_control(
            &self.app.db,
            None,
            db::ControlOp::SetSystemLogDestination {
                enrollment,
                channel_id,
            },
            None,
        )
        .await
        .unwrap();
        assert!(matches!(reply, db::ControlReply::Saved { .. }), "{reply:?}");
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

#[derive(Default)]
struct Sink {
    messages: Mutex<Vec<(ChannelId, serde_json::Value)>>,
}

#[serenity::async_trait]
impl LogDelivery for Sink {
    async fn send(&self, channel: ChannelId, message: CreateMessage) -> anyhow::Result<()> {
        self.messages
            .lock()
            .push((channel, serde_json::to_value(message)?));
        Ok(())
    }
}

#[tokio::test]
async fn persisted_event_filter_blocks_matching_reports_only() {
    let f = Fixture::new();
    f.set_log_channel("message_edit", 456).await;
    f.set_log_channel("message_delete", 456).await;
    f.set_filter("message_edit", r#"{"users":["123"],"channels":["999"]}"#)
        .await;
    let sink = Sink::default();
    for (event, key, val, expected) in [
        ("message_edit", "user_id", "123", Delivery::Unconfigured),
        ("message_edit", "channel_id", "999", Delivery::Unconfigured),
        ("message_edit", "user_id", "124", Delivery::Sent),
        ("message_delete", "user_id", "123", Delivery::Sent),
    ] {
        assert_eq!(
            f.emit_vars(&sink, event, vars_map(&[(key, val)])).await,
            expected
        );
    }
    assert_eq!(sink.messages.lock().len(), 2);
}

fn proxy_http(addr: std::net::SocketAddr, ratelimiter_disabled: bool) -> serenity::http::Http {
    let mut builder = serenity::http::HttpBuilder::new("fixture")
        .proxy(format!("http://{addr}"))
        .application_id(serenity::model::id::ApplicationId::new(1));
    if ratelimiter_disabled {
        builder = builder.ratelimiter_disabled(true);
    }
    builder.build()
}

async fn emit_sys(
    app: &Arc<BotState>,
    sink: &impl LogDelivery,
    guild_id: u64,
    text: &str,
) -> Delivery {
    emit_system_notice_to(
        app,
        sink,
        GuildId::new(guild_id),
        text.into(),
        Admission::Immediate,
    )
    .await
}

async fn system_fixture(core: &CoreTemplate) -> (Fixture, db::GuildEnrollment) {
    let f = Fixture::from_core(core, 1);
    let enrollment = f.enroll(789, 100).await;
    f.set_system_destination(enrollment.clone(), Some(456))
        .await;
    (f, enrollment)
}

async fn set_system_log_test_move_fence(db: &db::Db, guild_id: i64, fenced: bool) {
    let destination = db::guild_stores::StoreId::new();
    if fenced {
        db::guild_stores::register_store(
            db,
            destination.clone(),
            db::guild_stores::StorePolicy::Dedicated { guild_id },
        )
        .await
        .unwrap();
    }
    db.with_conn(move |conn| {
        if fenced {
            conn.execute_bounded(
                "INSERT INTO guild_write_fences(guild_id,generation,phase,
                      destination_store_id,destination_revision,created_at)
                 VALUES (?1,?2,'freeze',?3,?2,unixepoch())",
                db::params![guild_id, "a".repeat(32), destination.as_str()],
                65_536,
            )?;
        } else {
            conn.execute_bounded(
                "DELETE FROM guild_write_fences WHERE guild_id=?1",
                db::params![guild_id],
                65_536,
            )?;
        }
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn system_log_membership_fencing_and_transport_recheck() {
    use std::sync::atomic::Ordering;

    struct ChangingDestinationSink<'a> {
        f: &'a Fixture,
        enrollment: db::GuildEnrollment,
        http: serenity::http::Http,
        install_fence: bool,
    }

    #[serenity::async_trait]
    impl LogDelivery for ChangingDestinationSink<'_> {
        async fn send(&self, _: ChannelId, _: CreateMessage) -> anyhow::Result<()> {
            panic!("system logs must use the fenced transport");
        }

        async fn send_after_rate_limit(
            &self,
            channel: ChannelId,
            message: CreateMessage,
            attachment: Option<CreateAttachment>,
            still_current: &(dyn Fn() -> bool + Sync),
            on_global_rate_limit: &crate::discord::OnGlobalRateLimitCallback,
            attempt: Option<&mut crate::discord::LogAttempt<'_>>,
        ) -> anyhow::Result<bool> {
            // Simulate a change while the report waits for the transport.
            if self.install_fence {
                set_system_log_test_move_fence(&self.f.app.db, self.enrollment.guild_id, true)
                    .await;
            } else {
                self.f
                    .set_system_destination(self.enrollment.clone(), None)
                    .await;
            }
            self.http
                .send_after_rate_limit(
                    channel,
                    message,
                    attachment,
                    still_current,
                    on_global_rate_limit,
                    attempt,
                )
                .await
        }
    }

    let core = CoreTemplate::new();

    // 1. Approved current membership required; legacy destinations/filters ignored.
    let f = Fixture::from_core(&core, 1);
    let enrollment = f.enroll(789, 100).await;
    f.enroll(790, 100).await;
    f.exec_sql(
        "INSERT INTO system_log_destinations(guild_id,channel_id) VALUES (789,111),(790,222);",
    )
    .await;
    f.set_filter("system", r#"{"users":["123"],"channels":[]}"#)
        .await;
    assert!(
        db::upsert_log_channel(&f.app.db, 789, "system", 333)
            .await
            .is_err()
    );
    let sink = Sink::default();
    assert_eq!(
        emit_sys(&f.app, &sink, 789, "fixture").await,
        Delivery::Unconfigured
    );
    assert_eq!(
        emit_sys(&f.app, &sink, 790, "fixture").await,
        Delivery::Unconfigured
    );
    f.set_system_destination(enrollment.clone(), Some(456))
        .await;
    assert_eq!(
        f.emit_vars(&sink, "system", vars_map(&[("user_id", "123")]))
            .await,
        Delivery::Sent,
        "the platform route must ignore the old guild filter"
    );
    assert_eq!(
        emit_sys(&f.app, &sink, 790, "fixture").await,
        Delivery::Unconfigured
    );
    db::retire_guild_enrollment(&f.app.db, 789, 100)
        .await
        .unwrap();
    assert_ne!(enrollment, f.enroll(789, 101).await);
    assert_eq!(
        emit_sys(&f.app, &sink, 789, "fixture").await,
        Delivery::Unconfigured
    );
    assert_eq!(sink.messages.lock().len(), 1);
    assert_eq!(sink.messages.lock()[0].0, ChannelId::new(456));

    // 2. Approval is rechecked at the transport boundary for both revocation and fencing.
    for install_fence in [false, true] {
        let (f, enrollment) = system_fixture(&core).await;
        let (http, calls, server) = discord_status_proxy(404, 10003).await;
        let sink = ChangingDestinationSink {
            f: &f,
            enrollment,
            http,
            install_fence,
        };
        assert_eq!(
            emit_sys(&f.app, &sink, 789, "fixture").await,
            Delivery::Dropped
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        server.abort();
    }
}

#[tokio::test]
async fn graceful_shutdown_notices_cutoff_and_startup_cancellation() {
    let core = CoreTemplate::new();
    let g789 = || vec![GuildId::new(789)];

    let (f, _) = system_fixture(&core).await;

    // 1. Pending startup notices are stopped before sending shutdown notice; late spawn ignored.
    let stop_sink = Arc::new(Sink::default());
    let release_sync = Arc::new(tokio::sync::Notify::new());
    let (sync_started, sync_started_rx) = tokio::sync::oneshot::channel();
    let (app_c, startup_sink, startup_release) = (
        Arc::clone(&f.app),
        Arc::clone(&stop_sink),
        Arc::clone(&release_sync),
    );
    f.app
        .spawn_startup_notice_task(async move {
            let _ = sync_started.send(());
            startup_release.notified().await;
            emit_sys(&app_c, startup_sink.as_ref(), 789, "Bot started").await;
        })
        .await;
    sync_started_rx.await.unwrap();
    f.app.stop_startup_notice_task().await;
    release_sync.notify_waiters();
    assert_eq!(
        emit_shutdown_notices_to(
            &f.app,
            Arc::clone(&stop_sink),
            g789(),
            shutdown_notice_content(61),
            Duration::from_secs(1),
        )
        .await,
        1
    );
    let late_task_ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let ran = Arc::clone(&late_task_ran);
    f.app
        .spawn_startup_notice_task(async move {
            ran.store(true, std::sync::atomic::Ordering::SeqCst);
        })
        .await;
    tokio::task::yield_now().await;
    assert!(!late_task_ran.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(stop_sink.messages.lock().len(), 1);
    assert!(log_text(&stop_sink.messages.lock()[0].1).contains("Bot shutting down"));

    // 2. drain_for_shutdown_notices emits before cutoff, then cuts off.
    let drain_sink = Arc::new(Sink::default());
    let (app_c, delivery) = (Arc::clone(&f.app), Arc::clone(&drain_sink));
    assert!(f.app.activation.may_record());
    crate::activation::drain_for_shutdown_notices(&f.app.activation, async move {
        assert!(app_c.activation.may_record());
        assert_eq!(
            emit_shutdown_notices_to(
                &app_c,
                delivery,
                g789(),
                shutdown_notice_content(1),
                SHUTDOWN_NOTICE_PHASE,
            )
            .await,
            1
        );
    })
    .await;
    assert!(!f.app.activation.may_record() && drain_sink.messages.lock().len() == 1);

    // 3. Lease-loss cutoff emits no shutdown notices.
    let (f, _) = system_fixture(&core).await;
    f.app.activation.note_lease_lost();
    let lost_sink = Arc::new(Sink::default());
    assert_eq!(
        emit_shutdown_notices_to(
            &f.app,
            Arc::clone(&lost_sink),
            g789(),
            shutdown_notice_content(1),
            SHUTDOWN_NOTICE_PHASE,
        )
        .await,
        0
    );
    assert!(lost_sink.messages.lock().is_empty() && !f.app.activation.may_record());
}

#[tokio::test]
async fn configured_routine_delivery_needs_no_history_tables_and_keeps_guild_routes_separate() {
    let f = Fixture::new();
    for (guild, channel) in [(789, 456), (790, 457)] {
        f.set_guild_log_channel(guild, "message_edit", channel)
            .await;
    }
    // Removing these tables makes any accidental history access fail immediately.
    f.exec_sql("DROP TABLE IF EXISTS messages; DROP TABLE IF EXISTS members; DROP TABLE IF EXISTS users; DROP TABLE events;").await;
    let sink = Sink::default();
    for guild in [789, 790] {
        let mut event = edited(serde_json::json!({"content":"hello"}));
        event.guild_id = Some(GuildId::new(guild));
        let report = edit_report(&event, None).unwrap();
        assert_eq!(
            emit_to(&f.app, &sink, report.guild_id, report.event, report.vars).await,
            Delivery::Sent
        );
    }
    // A warm valid config is sufficient during DB failure; do not query history.
    f.exec_sql("DROP TABLE meta;").await;
    assert_eq!(f.emit(&sink, "message_edit").await, Delivery::Sent);
    let sent = sink.messages.lock();
    assert_eq!(
        sent.iter().map(|(ch, _)| ch.get()).collect::<Vec<_>>(),
        [456, 457, 456]
    );
}

/// Fixed observation and audit entry time for member audit fixtures.
const AUDIT_FIXTURE_MS: i64 = 1_790_086_832_000;

fn audit_time(ms: i64) -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::from_timestamp_millis(ms).unwrap()
}

fn audit_fixture(action: Action, target: u64, observed_ms: i64, reason: Option<&str>) -> AuditLogs {
    let id = (((observed_ms as u64 - 1_420_070_400_000) << 22) | action.num() as u64).to_string();
    serde_json::from_value(serde_json::json!({
        "audit_log_entries": [{"id":id,"target_id":target.to_string(),
            "user_id":"777", "action_type":action.num(), "reason":reason}],
        "users":[{"id":"777","username":"moderator","discriminator":"0","avatar":null}],
        "application_commands":[], "auto_moderation_rules":[], "guild_scheduled_events":[],
        "integrations":[], "threads":[], "webhooks":[]
    }))
    .unwrap()
}

struct RepeatedAuditSink {
    reads: std::sync::atomic::AtomicUsize,
    sink: Sink,
    responses: Mutex<std::collections::VecDeque<AuditLogs>>,
    fail_first_send: bool,
    sends: std::sync::atomic::AtomicUsize,
}
impl RepeatedAuditSink {
    fn new(responses: impl IntoIterator<Item = AuditLogs>, fail_first_send: bool) -> Self {
        Self {
            reads: Default::default(),
            sink: Sink::default(),
            responses: Mutex::new(responses.into_iter().collect()),
            fail_first_send,
            sends: Default::default(),
        }
    }
}
#[serenity::async_trait]
impl LogDelivery for RepeatedAuditSink {
    async fn send(&self, channel: ChannelId, message: CreateMessage) -> anyhow::Result<()> {
        if self
            .sends
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            == 0
            && self.fail_first_send
        {
            anyhow::bail!("fixture delivery failed");
        }
        self.sink.send(channel, message).await
    }
    async fn member_audit(&self, _: GuildId, _: Action) -> anyhow::Result<AuditLogs> {
        self.reads
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.responses
            .lock()
            .pop_front()
            .ok_or_else(|| anyhow::anyhow!("no response"))
    }
}

fn current_audit_with_old(action: Action, old: &AuditLogs, now_ms: i64) -> AuditLogs {
    let mut current = audit_fixture(action, 123, now_ms, Some("current action"));
    current.entries[0].user_id = serenity::model::id::UserId::new(888);
    current.entries.push(old.entries[0].clone());
    current
}

fn assert_current_audit_message(sink: &RepeatedAuditSink, context: &str) {
    let messages = sink.sink.messages.lock();
    let last = log_text(&messages.last().unwrap().1);
    assert!(
        last.contains("**Moderator:** <@888>") && last.contains("**Reason:** current action"),
        "{context}: {last}"
    );
    assert!(!last.contains("previous action"), "{context}: {last}");
    assert!(sink.responses.lock().is_empty(), "{context}");
}

#[tokio::test]
async fn repeated_actions_never_reuse_audit_after_sent_filtered_or_failed_report() {
    let f = Fixture::with_timeout(4);
    let mut gid = 789u64;
    for event in ["member_ban", "member_unban"] {
        let action = member_audit_action(event).unwrap();
        for previous in [Delivery::Sent, Delivery::Unconfigured, Delivery::Failed] {
            let guild = GuildId::new(gid);
            gid += 1;
            f.set_guild_log_channel(guild.get() as i64, event, 456)
                .await;
            if previous == Delivery::Unconfigured {
                f.set_guild_filter(
                    guild.get() as i64,
                    event,
                    r#"{"users":["777"],"channels":[]}"#,
                )
                .await;
            }
            let now = AUDIT_FIXTURE_MS;
            let old = || audit_fixture(action, 123, now - 4_000, Some("previous action"));
            let current = current_audit_with_old(action, &old(), now);
            let sink =
                RepeatedAuditSink::new([old(), old(), current], previous == Delivery::Failed);
            let mut vars = templates::user_vars(123, "username", "Display");
            vars.insert("time".into(), audit_time(now).to_rfc3339());
            f.app.configs.get(&f.app.db, guild.get()).await.unwrap();
            tokio::time::pause();
            let first = emit_to(&f.app, &sink, guild, event, vars.clone()).await;
            let second = emit_to(&f.app, &sink, guild, event, vars).await;
            tokio::time::resume();
            assert_eq!((first, second), (previous, Delivery::Sent));
            assert_current_audit_message(&sink, event);
        }
    }
}

async fn discord_status_proxy(
    status: u16,
    code: isize,
) -> (
    serenity::http::Http,
    Arc<std::sync::atomic::AtomicUsize>,
    tokio::task::JoinHandle<()>,
) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&calls);
    let server = tokio::spawn(async move {
        let body = format!(r#"{{"code":{code},"message":"fixture"}}"#);
        while let Ok((mut stream, _)) = listener.accept().await {
            if read_proxied_request(&mut stream).await.is_none() {
                continue;
            }
            counter.fetch_add(1, Ordering::SeqCst);
            write_proxy_reply(&mut stream, status, "Error", &body).await;
        }
    });
    (proxy_http(address, true), calls, server)
}

pub(crate) async fn fixture_discord_http_error(status: u16, code: isize) -> serenity::Error {
    let (http, _, server) = discord_status_proxy(status, code).await;
    let err = ChannelId::new(1)
        .send_message(&http, serenity::builder::CreateMessage::new().content("x"))
        .await
        .unwrap_err();
    server.abort();
    err
}

const CREATED_MESSAGE_JSON: &str = r#"{"id":"1","channel_id":"456","author":{"id":"1","username":"fixture","discriminator":"0"},"content":"","timestamp":"2016-01-01T00:00:00.000000+00:00","edited_timestamp":null,"tts":false,"mention_everyone":false,"mentions":[],"mention_roles":[],"mention_channels":[],"attachments":[],"embeds":[],"pinned":false,"type":0}"#;

#[derive(Clone, Copy)]
pub(super) enum ReplayAttachmentProxy {
    /// 403 when the body names the transcript file; 200 for plain text.
    Forbidden,
    /// Read each request, then leave the connection open.
    Hang,
    /// Definite non-permission failure. No plain-text retry.
    ServerError,
}

/// Returns `None` when the client closes before its whole request arrives.
pub(crate) async fn read_proxied_request(stream: &mut tokio::net::TcpStream) -> Option<Vec<u8>> {
    use tokio::io::AsyncReadExt;
    let mut request = Vec::new();
    let header_end = loop {
        let mut buf = [0u8; 4096];
        let n = stream.read(&mut buf).await.unwrap_or(0);
        if n == 0 {
            return None;
        }
        request.extend_from_slice(&buf[..n]);
        if let Some(pos) = request.windows(4).position(|window| window == b"\r\n\r\n") {
            break pos + 4;
        }
        if request.len() > 64 * 1024 {
            return None;
        }
    };
    let header = String::from_utf8_lossy(&request[..header_end]);
    let length = header
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            if !name.eq_ignore_ascii_case("content-length") {
                return None;
            }
            value.trim().parse::<usize>().ok()
        })
        .unwrap_or(0);
    while request.len() < header_end + length && request.len() < 2 * 1024 * 1024 {
        let mut buf = [0u8; 4096];
        let n = stream.read(&mut buf).await.unwrap_or(0);
        if n == 0 {
            return None;
        }
        request.extend_from_slice(&buf[..n]);
    }
    Some(request)
}

async fn write_proxy_reply(
    stream: &mut tokio::net::TcpStream,
    status: u16,
    reason: &str,
    body: &str,
) {
    use tokio::io::AsyncWriteExt;
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
}

pub(super) fn request_log_payload(request: &str) -> serde_json::Value {
    let body = request.split_once("\r\n\r\n").unwrap().1;
    if let Some((_, json_part)) = body.split_once("name=\"payload_json\"") {
        let json = json_part
            .split_once("\r\n\r\n")
            .unwrap()
            .1
            .split("\r\n--")
            .next()
            .unwrap();
        serde_json::from_str(json).unwrap()
    } else {
        serde_json::from_str(body).unwrap()
    }
}

fn request_names_transcript(request: &[u8]) -> bool {
    request
        .windows("deleted-messages.txt".len())
        .any(|window| window == b"deleted-messages.txt")
}

pub(super) async fn replay_attachment_proxy(
    mode: ReplayAttachmentProxy,
) -> (
    serenity::http::Http,
    Arc<Mutex<Vec<Vec<u8>>>>,
    tokio::task::JoinHandle<()>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let saved = Arc::clone(&requests);
    let server = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let saved = Arc::clone(&saved);
            tokio::spawn(async move {
                let Some(request) = read_proxied_request(&mut stream).await else {
                    return;
                };
                let attachment = request_names_transcript(&request);
                saved.lock().push(request);
                match mode {
                    ReplayAttachmentProxy::Hang => std::future::pending::<()>().await,
                    ReplayAttachmentProxy::ServerError => {
                        write_proxy_reply(
                            &mut stream,
                            500,
                            "Error",
                            r#"{"code":0,"message":"fixture"}"#,
                        )
                        .await;
                    }
                    ReplayAttachmentProxy::Forbidden if attachment => {
                        write_proxy_reply(
                            &mut stream,
                            403,
                            "Forbidden",
                            r#"{"code":50013,"message":"fixture"}"#,
                        )
                        .await;
                    }
                    ReplayAttachmentProxy::Forbidden => {
                        write_proxy_reply(&mut stream, 200, "OK", CREATED_MESSAGE_JSON).await;
                    }
                }
            });
        }
    });
    (proxy_http(address, true), requests, server)
}

pub(super) fn replay_snapshot(content: &str) -> MessageSnapshot {
    let mut row = snapshot_row(Some(content), Some(42));
    row.last_observed_at_ms = 1;
    row.expires_at_ms = chrono::Utc::now().timestamp_millis() + 86_400_000;
    row.content_supplied = true;
    row
}

async fn prepare_replayed_automod_bulk(f: &Fixture, filter: Option<&str>) {
    f.set_log_channel("automod_delete", 901).await;
    f.set_log_channel("message_bulk_delete", 903).await;
    if let Some(data) = filter {
        f.set_filter("message_bulk_delete", data).await;
    }
    f.app.invalidate_configs();
}

async fn replay_failed_automod_bulk(f: &Fixture, sink: &impl LogDelivery, msg_id: u64) {
    let attempt = f
        .app
        .automod_delete_marks
        .prepare_delete(789, 456, msg_id, "badword", "Bad words", "")
        .attempt;
    let mut retained = replay_snapshot("bulk fallback body");
    retained.message_id = msg_id as i64;
    assert!(
        observed_delete_report(
            &f.app,
            GuildId::new(789),
            ChannelId::new(456),
            MessageId::new(msg_id),
            Some(&retained),
        )
        .is_none()
    );
    let removal = f
        .app
        .automod_delete_marks
        .remove_unconfirmed(789, 456, msg_id, attempt);
    assert_eq!(
        removal.action,
        crate::automod_delete_marks::UnconfirmedMarkRemoval::ReplayPlainDelete
    );
    replay_unconfirmed_plain_delete(
        &f.app,
        sink,
        GuildId::new(789),
        ChannelId::new(456),
        MessageId::new(msg_id),
        &removal,
    )
    .await;
}

fn request_text(requests: &[Vec<u8>]) -> Vec<String> {
    requests
        .iter()
        .map(|request| String::from_utf8_lossy(request).into_owned())
        .collect()
}

#[tokio::test]
async fn bulk_text_fallback_delivers_every_part_after_attachment_forbidden() {
    let f = Fixture::with_timeout(30);
    let mut transcript = BulkTranscript::new(200);
    for id in 1..=200 {
        transcript.push(MessageId::new(id), None);
    }
    let display = vars_map(&[("channel", "<#456>"), ("details", "transcript attached")]);
    let parts = fallback_bulk_parts("{details}", &display, &transcript);
    assert!(parts.len() > 1);
    let (http, requests, server) = replay_attachment_proxy(ReplayAttachmentProxy::Forbidden).await;
    let destination = ChannelId::new(456);
    let rest_target = crate::discord::DiscordRestTarget::GuildChannel {
        guild: 789,
        channel: 456,
    };
    let outcome = deliver_attached_bulk(
        &f.app,
        &http,
        &BulkDeliveryRequest {
            destination,
            rest_target,
            template: "{details}",
            display: &display,
            transcript: &transcript,
            deadline: Duration::from_secs(30),
            started: f.app.start,
        },
        None,
    )
    .await;
    assert_eq!(outcome, BulkDeliveryOutcome::Delivered);
    let requests = requests.lock();
    let (attachment, texts) = requests.split_first().unwrap();
    assert!(request_names_transcript(attachment));
    assert_eq!(
        texts.len(),
        parts.len(),
        "every text fallback part must reach Discord"
    );
    for (request, part) in texts.iter().zip(&parts) {
        let payload = request_log_payload(&String::from_utf8_lossy(request));
        assert_eq!(payload["embeds"][0]["description"], part.as_str());
    }
    drop(requests);
    server.abort();
}

#[tokio::test]
async fn replayed_bulk_attachment_fallback_filter_and_non_retry_modes() {
    use std::sync::atomic::Ordering;
    let core = CoreTemplate::new();
    let f = Fixture::from_core(&core, 30);

    // 1. 403 on attachment delivers plain-text fallback with exact embed structure.
    prepare_replayed_automod_bulk(&f, None).await;
    let (http, requests, server) = replay_attachment_proxy(ReplayAttachmentProxy::Forbidden).await;
    let before = f.app.log_delivery_failures.load(Ordering::Relaxed);
    replay_failed_automod_bulk(&f, &http, 123).await;
    let seen = request_text(&requests.lock());
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert!(request_names_transcript(seen[0].as_bytes()) && seen[0].contains("/channels/903/"));
    assert!(!request_names_transcript(seen[1].as_bytes()) && seen[1].contains("/channels/903/"));
    assert!(
        seen[1].contains("Discord rejected the transcript attachment (HTTP 403)")
            && seen[1].contains("bulk fallback body")
    );
    assert_eq!(f.app.log_delivery_failures.load(Ordering::Relaxed), before);
    for (index, request) in seen.iter().enumerate() {
        let payload = request_log_payload(request);
        let embed = &payload["embeds"][0];
        assert_eq!(embed["color"], jmodguard::log_embeds::RED);
        assert_eq!(payload["allowed_mentions"]["parse"], serde_json::json!([]));
        assert!(payload.get("content").is_none() && payload.get("flags").is_none());
        if index == 0 {
            assert_eq!(embed["title"], "🗑️ Messages deleted");
            assert_eq!(embed["fields"][0]["name"], "📍 Channel");
            assert_eq!(embed["fields"][0]["value"], "<#456>");
            assert!(
                embed["fields"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|f| f["name"] == "ℹ️ Details"
                        && f["value"].as_str().unwrap() == "last observed: bulk fallback body")
            );
        } else {
            assert_eq!(embed["title"], "Messages deleted");
            let desc = embed["description"].as_str().unwrap();
            assert!(desc.contains("bulk fallback body") && desc.encode_utf16().count() <= 4096);
        }
    }
    server.abort();

    // 2. Filtered bulk fallback omits retained text.
    prepare_replayed_automod_bulk(&f, Some(r#"{"users":["42"],"channels":[]}"#)).await;
    let (http, requests, server) = replay_attachment_proxy(ReplayAttachmentProxy::Forbidden).await;
    replay_failed_automod_bulk(&f, &http, 124).await;
    let seen = request_text(&requests.lock());
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert!(seen.iter().all(|r| !r.contains("bulk fallback body")));
    assert!(
        seen[1].contains("excluded by user filter")
            || seen[1].contains("Discord rejected the transcript attachment (HTTP 403)")
    );
    server.abort();

    // 3. Server error does not resend plain text.
    f.exec_sql("DELETE FROM log_filters;").await;
    f.app.invalidate_configs();
    let (http, requests, server) =
        replay_attachment_proxy(ReplayAttachmentProxy::ServerError).await;
    replay_failed_automod_bulk(&f, &http, 125).await;
    assert_eq!(requests.lock().len(), 1);
    server.abort();

    // 4. Timeout does not resend plain text and increments delivery failures.
    let f = Fixture::from_core(&core, 1);
    prepare_replayed_automod_bulk(&f, None).await;
    let (http, requests, server) = replay_attachment_proxy(ReplayAttachmentProxy::Hang).await;
    let before = f.app.log_delivery_failures.load(Ordering::Relaxed);
    replay_failed_automod_bulk(&f, &http, 127).await;
    assert_eq!(requests.lock().len(), 1);
    assert!(request_names_transcript(&requests.lock()[0]));
    assert!(f.app.log_delivery_failures.load(Ordering::Relaxed) > before);
    server.abort();
}

async fn defer_inflight_bulk_only(f: &Fixture, msg_id: u64) -> Sink {
    f.set_log_channel("message_bulk_delete", 903).await;
    f.app.invalidate_configs();
    let attempt = f
        .app
        .automod_delete_marks
        .prepare_delete(789, 456, msg_id, "badword", "Bad words", "")
        .attempt;
    let mut retained = replay_snapshot("bulk fallback body");
    retained.message_id = msg_id as i64;
    let placement = place_bulk_delete(
        &f.app,
        GuildId::new(789),
        ChannelId::new(456),
        MessageId::new(msg_id),
        Some(&retained),
        true,
    );
    assert!(placement.reserved_pending);
    let removal = f
        .app
        .automod_delete_marks
        .remove_unconfirmed(789, 456, msg_id, attempt);
    assert!(removal.bulk_inflight);
    let sink = Sink::default();
    replay_unconfirmed_plain_delete(
        &f.app,
        &sink,
        GuildId::new(789),
        ChannelId::new(456),
        MessageId::new(msg_id),
        &removal,
    )
    .await;
    assert!(sink.messages.lock().is_empty());
    sink
}

fn pending_bulk_transcript(msg_id: u64, messages: u64) -> BulkTranscript {
    let mut transcript = BulkTranscript::new(messages as usize);
    let mut retained = replay_snapshot("bulk fallback body");
    retained.message_id = msg_id as i64;
    transcript.keep_pending_automod(MessageId::new(msg_id));
    transcript.push(MessageId::new(msg_id), Some(&retained));
    for id in 2..=messages {
        transcript.push(MessageId::new(1000 + id), None);
    }
    transcript
}

async fn settle_pending_bulk(f: &Fixture, sink: &Sink, msg_id: u64, outcome: BulkDeliveryOutcome) {
    settle_bulk_delivery(
        &f.app,
        sink,
        GuildId::new(789),
        ChannelId::new(456),
        &[MessageId::new(msg_id)],
        outcome,
    )
    .await;
}

#[tokio::test]
async fn definite_bulk_failure_is_replayed_but_ambiguous_is_not() {
    let rejection = anyhow::Error::from(serenity::Error::Json(
        serde_json::from_str::<serde_json::Value>("{").unwrap_err(),
    ));
    assert!(!bulk_send_definitely_rejected(&rejection));
    assert!(!bulk_send_definitely_rejected(&anyhow::anyhow!(
        "transport"
    )));
    assert!(bulk_send_definitely_rejected(&anyhow::Error::from(
        fixture_discord_http_error(500, 0).await
    )));
    let core = CoreTemplate::new();
    // A timeout stays ambiguous and is not replayed. A definite rejection is.
    for (msg_id, mode, expected, expect_replay) in [
        (
            123,
            ReplayAttachmentProxy::Hang,
            BulkDeliveryOutcome::Ambiguous,
            false,
        ),
        (
            124,
            ReplayAttachmentProxy::ServerError,
            BulkDeliveryOutcome::Failed,
            true,
        ),
    ] {
        let f = Fixture::from_core(&core, 1);
        let sink = defer_inflight_bulk_only(&f, msg_id).await;
        let (http, requests, server) = replay_attachment_proxy(mode).await;
        let outcome = emit_retained_bulk_to(
            &f.app,
            &http,
            GuildId::new(789),
            ChannelId::new(456),
            pending_bulk_transcript(msg_id, 1),
        )
        .await;
        assert_eq!(outcome, expected);
        assert_eq!(requests.lock().len(), 1);
        settle_pending_bulk(&f, &sink, msg_id, outcome).await;
        let messages = sink.messages.lock();
        assert_eq!(messages.len(), usize::from(expect_replay));
        if expect_replay {
            assert!(
                format!("{} {}", messages[0].0, messages[0].1)
                    .contains("last observed: bulk fallback body")
            );
        }
        server.abort();
    }
}

#[derive(Clone, Copy)]
pub(super) struct ScriptedHttpReply {
    pub(super) status: u16,
    pub(super) headers: &'static str,
    pub(super) body: &'static str,
}

pub(super) async fn scripted_discord_proxy(
    replies: Vec<ScriptedHttpReply>,
) -> (
    serenity::http::Http,
    Arc<std::sync::atomic::AtomicUsize>,
    tokio::task::JoinHandle<()>,
) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::AsyncWriteExt;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&calls);
    let replies = Arc::new(Mutex::new(replies));
    let server = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            if read_proxied_request(&mut stream).await.is_none() {
                break;
            }
            counter.fetch_add(1, Ordering::SeqCst);
            let reply = {
                let mut pending = replies.lock();
                if pending.is_empty() {
                    ScriptedHttpReply {
                        status: 500,
                        headers: "",
                        body: "unexpected",
                    }
                } else {
                    pending.remove(0)
                }
            };
            let response = format!(
                "HTTP/1.1 {status} Fixture\r\nContent-Type: application/json\r\nContent-Length: {len}\r\nConnection: close\r\n{headers}\r\n{body}",
                status = reply.status,
                len = reply.body.len(),
                headers = reply.headers,
                body = reply.body,
            );
            let _ = stream.write_all(response.as_bytes()).await;
        }
    });
    (proxy_http(address, false), calls, server)
}

#[tokio::test]
async fn queued_bulk_transcript_expires_before_attachment_and_text_fallback() {
    use std::sync::atomic::{AtomicI64, Ordering};
    let f = Fixture::with_timeout(30);
    f.set_log_channel("message_bulk_delete", 903).await;
    f.app.invalidate_configs();
    let fixture_time = 1_700_000_000_000;
    let expiry_clock = AtomicI64::new(fixture_time);
    let mut expired = replay_snapshot("expired-bulk-secret");
    expired.expires_at_ms = fixture_time + 1;
    let mut valid = replay_snapshot("still-valid-bulk-text");
    valid.expires_at_ms = fixture_time + 2;
    let mut transcript = BulkTranscript::new(2);
    transcript.push(MessageId::new(123), Some(&expired));
    transcript.push(MessageId::new(124), Some(&valid));
    let (http, requests, server) = replay_attachment_proxy(ReplayAttachmentProxy::Forbidden).await;
    let held = f.app.log_delivery_slots.acquire().await.unwrap();
    let mut send = Box::pin(emit_retained_bulk_with_journal(
        &f.app,
        &http,
        GuildId::new(789),
        ChannelId::new(456),
        transcript,
        None,
        || chrono::DateTime::from_timestamp_millis(expiry_clock.load(Ordering::SeqCst)).unwrap(),
    ));
    assert!(poll_once(&mut send).await.is_pending());
    assert_eq!(f.app.log_delivery_waiters.available_permits(), 127);
    expiry_clock.store(expired.expires_at_ms, Ordering::SeqCst);
    drop(held);
    let outcome = send.await;
    let seen = request_text(&requests.lock());
    server.abort();
    let _ = server.await;
    assert_eq!(outcome, BulkDeliveryOutcome::Delivered);
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert!(request_names_transcript(seen[0].as_bytes()));
    for request in seen {
        assert!(
            request.contains("Message 123")
                && request.contains("snapshot expired")
                && request.contains("still-valid-bulk-text")
                && !request.contains("expired-bulk-secret"),
            "{request}"
        );
    }
}
