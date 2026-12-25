use super::*;
use serenity::{
    client::EventHandler,
    model::id::{ChannelId, MessageId, UserId},
    model::timestamp::Timestamp,
};
use std::sync::atomic::{AtomicBool, Ordering};

struct DiscordStub {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    requests: Arc<Mutex<Vec<String>>>,
    reports: Arc<Mutex<Vec<serde_json::Value>>>,
    ctx: Context,
}

impl DiscordStub {
    async fn new() -> Self {
        let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let http = Arc::new(
            serenity::http::HttpBuilder::new("fixture")
                .proxy(format!("http://{addr}"))
                .ratelimiter_disabled(true)
                .build(),
        );
        let ctx = delete_context(http).await;
        let stop = Arc::new(AtomicBool::new(false));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let reports = Arc::new(Mutex::new(Vec::new()));
        let server_stop = Arc::clone(&stop);
        let server_requests = Arc::clone(&requests);
        let server_reports = Arc::clone(&reports);
        let thread = std::thread::spawn(move || {
            crate::spam_actions::tests::serve_discord_stub(
                listener,
                server_requests,
                server_stop,
                move |method, path, body| {
                    if method == "POST" && path.ends_with("/channels/999/messages") {
                        server_reports
                            .lock()
                            .push(serde_json::from_str(body).unwrap());
                    }
                    None
                },
            );
        });
        Self {
            stop,
            thread: Some(thread),
            requests,
            reports,
            ctx,
        }
    }
}

impl Drop for DiscordStub {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.thread.take().unwrap().join().unwrap();
    }
}

struct Fixture {
    handler: crate::handlers::Handler,
    discord: DiscordStub,
    path: std::path::PathBuf,
}

impl Fixture {
    async fn new(cfg: jmodguard::config::BotProcessConfig, rule: crate::types::RuleDef) -> Self {
        let path =
            std::env::temp_dir().join(format!("image_gateway_{:032x}.db", rand::random::<u128>()));
        let app = BotState::new(cfg, crate::db::Db::open(&path, 2).unwrap()).unwrap();
        assert!(
            crate::db::claim_active_bot(
                &app.db,
                app.activation.instance(),
                jmodguard::control::now_ms(),
                Arc::new(AtomicBool::new(false)),
            )
            .await
            .unwrap()
        );
        app.activation.mark_lock_held(true);
        app.activation.note_discord_connected();
        let enrollment = crate::db::enroll_guild(&app.db, 1, 1)
            .await
            .unwrap()
            .unwrap();
        app.tenant.activate(enrollment).await.unwrap();
        for (id, mut selected) in jmodguard::types::RULE_IDS
            .iter()
            .copied()
            .zip(crate::defaults::default_rules())
        {
            if id == "attachment_flood" {
                selected = rule.clone();
            } else {
                selected.enabled = false;
            }
            crate::db::upsert_rule(&app.db, 1, id, &selected)
                .await
                .unwrap();
        }
        crate::db::upsert_log_channel(&app.db, 1, "automod", 999)
            .await
            .unwrap();
        app.poll_config_version().await.unwrap();
        Self {
            handler: crate::handlers::Handler { app },
            discord: DiscordStub::new().await,
            path,
        }
    }

    async fn post(&self, author: u64, channel: u64, message: u64, age_secs: i64, image_count: u64) {
        let mut msg = Message::default();
        msg.id = MessageId::new(message);
        msg.channel_id = ChannelId::new(channel);
        msg.guild_id = Some(GuildId::new(1));
        msg.author.id = UserId::new(author);
        msg.author.name = "fixture".into();
        msg.timestamp =
            Timestamp::from_millis(chrono::Utc::now().timestamp_millis() - age_secs * 1000)
                .unwrap();
        msg.member = Some(Box::new(
            serde_json::from_value(serde_json::json!({
                "roles": ["7"], "deaf": false, "mute": false, "flags": 0,
            }))
            .unwrap(),
        ));
        for image in 0..image_count {
            let attachment = message + 1000 + 10000 * image;
            let filename = format!("image-{image}.jpg");
            msg.attachments.push(serde_json::from_value(serde_json::json!({
                "id": attachment.to_string(),
                "filename": filename,
                "size": 90536,
                "url": format!("https://cdn.discordapp.com/attachments/{channel}/{attachment}/{filename}"),
                "proxy_url": "",
                "width": 100,
                "height": 100,
                "content_type": "image/jpeg"
            })).unwrap());
        }
        self.handler.message(self.discord.ctx.clone(), msg).await;
    }

    async fn drain(&self) {
        tokio::time::timeout(Duration::from_secs(15), async {
            while self.handler.app.activation.in_flight() != 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }

    async fn burst(&self) {
        self.post(99, 101, 1010, 1, 1).await;
        self.post(99, 102, 1011, 0, 1).await;
        self.drain().await;
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        crate::tenant::remove_sidecars(&self.path);
    }
}

fn live_rule() -> crate::types::RuleDef {
    let mut rule = crate::defaults::default_rules().remove(1);
    rule.dry_run = false;
    rule.params["mode"] = "exact_image".into();
    rule.actions = serde_json::from_value(serde_json::json!([
        {"action": "delete"}, {"action": "ban", "purge_last_hour": true}
    ]))
    .unwrap();
    rule
}

#[tokio::test]
async fn gateway_two_channel_image_burst_bans_and_sweeps_previous_hour() {
    assert_ban_and_sweep(Default::default()).await;
}

async fn assert_ban_and_sweep(cfg: jmodguard::config::BotProcessConfig) {
    let fixture = Fixture::new(cfg, live_rule()).await;
    fixture.post(99, 103, 1001, 3500, 0).await;
    fixture.post(99, 104, 1002, 600, 0).await;
    fixture.post(99, 103, 1003, 3660, 0).await;
    fixture.post(98, 104, 1004, 600, 0).await;
    fixture.burst().await;
    let seen = fixture.discord.requests.lock().clone();
    assert!(
        !seen.iter().any(|line| line.starts_with("PATCH ")),
        "unexpected timeout: {seen:?}"
    );
    let bans: Vec<_> = seen
        .iter()
        .filter(|line| line.starts_with("PUT "))
        .collect();
    assert_eq!(bans.len(), 1, "{seen:?}");
    crate::spam_actions::tests::assert_ban_request(bans[0], 1, 99, 3600);
    let mut deletes: Vec<_> = seen
        .iter()
        .filter(|line| line.starts_with("DELETE "))
        .map(String::as_str)
        .collect();
    deletes.sort_unstable();
    assert_eq!(
        deletes,
        [
            "DELETE /api/v10/channels/101/messages/1010",
            "DELETE /api/v10/channels/102/messages/1011",
            "DELETE /api/v10/channels/103/messages/1001",
            "DELETE /api/v10/channels/104/messages/1002",
        ]
    );
    let reports = fixture.discord.reports.lock();
    assert_eq!(reports.len(), 1);
    let report = &reports[0];
    assert!(
        report["components"].as_array().is_none_or(Vec::is_empty),
        "{report}"
    );
    assert!(
        report["embeds"]
            .as_array()
            .is_some_and(|embeds| !embeds.is_empty()),
        "{report}"
    );
    let text = crate::logging::tests::log_text(report);
    assert!(
        text.contains("ban Succeeded") && text.contains("deleted 4 messages"),
        "{text}"
    );
}

#[tokio::test]
async fn gateway_fast_image_deletes_without_banning_when_moderator_status_is_unknown() {
    let mut rule = live_rule();
    rule.skip_moderators = true;
    let fixture = Fixture::new(Default::default(), rule).await;
    // The member lookup succeeds, but the Gateway cache has no guild roles.
    fixture.burst().await;
    assert_eq!(
        *fixture.discord.requests.lock(),
        [
            "GET /api/v10/guilds/1/members/99",
            "DELETE /api/v10/channels/101/messages/1010",
            "DELETE /api/v10/channels/102/messages/1011",
            "POST /api/v10/channels/999/messages",
        ]
    );
    let reports = fixture.discord.reports.lock();
    assert_eq!(reports.len(), 1);
    let text = crate::logging::tests::log_text(&reports[0]);
    assert!(
        text.contains("Matching image attachment metadata"),
        "{text}"
    );
    assert!(text.contains("moderator status unknown"), "{text}");
}

#[tokio::test]
async fn gateway_fast_image_dry_run_logs_without_mutations_or_components() {
    let mut rule = live_rule();
    rule.dry_run = true;
    rule.params["mode"] = "exact_image_test".into();
    rule.actions = serde_json::from_value(serde_json::json!([
        {"action": "log", "purge_last_hour": true}
    ]))
    .unwrap();
    let fixture = Fixture::new(Default::default(), rule).await;
    fixture.post(99, 103, 1001, 600, 0).await;
    fixture.burst().await;
    assert_eq!(
        *fixture.discord.requests.lock(),
        ["POST /api/v10/channels/999/messages"]
    );
    let reports = fixture.discord.reports.lock();
    assert_eq!(reports.len(), 1);
    let report = &reports[0];
    assert!(
        report["components"].as_array().is_none_or(Vec::is_empty),
        "{report}"
    );
    let text = crate::logging::tests::log_text(report);
    assert!(
        text.contains("Exact image spam test") && text.contains("log only"),
        "{text}"
    );
}

#[tokio::test]
async fn gateway_fast_match_requires_one_author_two_channels_and_a_recent_pair() {
    let fixture = Fixture::new(Default::default(), live_rule()).await;
    fixture.post(99, 101, 1001, 12, 1).await;
    fixture.post(99, 102, 1002, 0, 1).await; // The only recent post by author 99.
    fixture.post(99, 102, 1003, 0, 1).await; // Repetition in the same channel.
    fixture.post(98, 103, 1004, 0, 1).await; // Another author.
    fixture.drain().await;
    let seen = fixture.discord.requests.lock();
    assert!(seen.is_empty(), "{seen:?}");
}
