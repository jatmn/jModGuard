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

fn vars_map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).into(), (*v).into()))
        .collect()
}

async fn poll_once<F: std::future::Future + Unpin>(fut: &mut F) -> std::task::Poll<F::Output> {
    std::future::poll_fn(|cx| std::task::Poll::Ready(std::pin::Pin::new(&mut *fut).poll(cx))).await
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

fn proxy_http(addr: std::net::SocketAddr) -> serenity::http::Http {
    serenity::http::HttpBuilder::new("fixture")
        .proxy(format!("http://{addr}"))
        .application_id(serenity::model::id::ApplicationId::new(1))
        .ratelimiter_disabled(true)
        .build()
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

async fn fence_guild_writes(db: &db::Db, guild_id: i64) {
    let destination = db::guild_stores::StoreId::new();
    db::guild_stores::register_store(
        db,
        destination.clone(),
        db::guild_stores::StorePolicy::Dedicated { guild_id },
    )
    .await
    .unwrap();
    db.with_conn(move |conn| {
        conn.execute_bounded(
            "INSERT INTO guild_write_fences(guild_id,generation,phase,
                  destination_store_id,destination_revision,created_at)
             VALUES (?1,?2,'freeze',?3,?2,unixepoch())",
            db::params![guild_id, "a".repeat(32), destination.as_str()],
            65_536,
        )?;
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
                fence_guild_writes(&self.f.app.db, self.enrollment.guild_id).await;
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
        let event: MessageUpdateEvent = serde_json::from_value(serde_json::json!({
            "id":"123", "channel_id":"456", "guild_id":guild.to_string(), "content":"hello",
            "edited_timestamp":"2026-09-21T00:00:01.000Z"
        }))
        .unwrap();
        let report = message_update_report(&event, None, None, None).unwrap();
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
    (proxy_http(address), calls, server)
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
    (proxy_http(address), requests, server)
}

pub(super) fn replay_snapshot(content: &str) -> MessageSnapshot {
    let mut row = snapshot_row(Some(content), Some(42));
    row.last_observed_at_ms = 1;
    row.expires_at_ms = chrono::Utc::now().timestamp_millis() + 86_400_000;
    row.content_supplied = true;
    row
}

async fn prepare_replayed_automod_bulk(f: &Fixture) {
    f.set_log_channel("automod_delete", 901).await;
    f.set_log_channel("message_bulk_delete", 903).await;
    f.app.invalidate_configs();
}

async fn replay_failed_automod_bulk(f: &Fixture, sink: &impl LogDelivery) {
    let attempt = f
        .app
        .automod_delete_marks
        .prepare_delete(789, 456, 123, "badword", "Bad words", "")
        .attempt;
    let retained = replay_snapshot("bulk fallback body");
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
async fn replayed_bulk_attachment_forbidden_falls_back_to_text() {
    use std::sync::atomic::Ordering;
    let f = Fixture::with_timeout(30);
    prepare_replayed_automod_bulk(&f).await;
    let (http, requests, server) = replay_attachment_proxy(ReplayAttachmentProxy::Forbidden).await;
    let before = f.app.log_delivery_failures.load(Ordering::Relaxed);
    replay_failed_automod_bulk(&f, &http).await;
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

fn pending_bulk_transcript(msg_id: u64) -> BulkTranscript {
    let mut transcript = BulkTranscript::new(1);
    let mut retained = replay_snapshot("bulk fallback body");
    retained.message_id = msg_id as i64;
    transcript.keep_pending_automod(MessageId::new(msg_id));
    transcript.push(MessageId::new(msg_id), Some(&retained));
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
            pending_bulk_transcript(msg_id),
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
