use super::*;
use parking_lot::Mutex;
use serenity::model::event::GuildCreateEvent;
use serenity::model::guild::{Guild, Member};
use serenity::model::id::{ApplicationId, GuildId, UserId};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn message_json(id: u64, pinned: bool) -> serde_json::Value {
    serde_json::json!({
        "id": id.to_string(), "channel_id": "1",
        "author": {"id": "91", "username": "target", "discriminator": "0"},
        "content": "fixture", "timestamp": "2026-01-01T00:00:00Z", "edited_timestamp": null,
        "tts": false, "mention_everyone": false, "mentions": [], "mention_roles": [],
        "attachments": [], "embeds": [], "pinned": pinned, "type": 0
    })
}

#[tokio::test]
async fn purge_never_deletes_pinned_messages_from_the_fetched_page() {
    // (fetched page as (id, pinned), expected delete request line, expected body ids)
    type PurgeCase = (
        &'static [(u64, bool)],
        Option<&'static str>,
        &'static [&'static str],
    );
    let cases: [PurgeCase; 3] = [
        (
            &[
                (105, true),
                (104, false),
                (103, true),
                (102, false),
                (101, false),
            ],
            Some("POST /api/v10/channels/1/messages/bulk-delete "),
            &["104", "102", "101"],
        ),
        (
            &[(202, true), (201, false), (200, true)],
            Some("DELETE /api/v10/channels/1/messages/201 "),
            &[],
        ),
        (&[(302, true), (301, true)], None, &[]),
    ];
    for (page, expected_delete, expected_ids) in cases {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&requests);
        let page_body = serde_json::Value::Array(
            page.iter()
                .map(|&(id, pinned)| message_json(id, pinned))
                .collect(),
        )
        .to_string();
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut request = Vec::new();
                loop {
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap();
                    assert_ne!(n, 0);
                    request.extend_from_slice(&buf[..n]);
                    if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                        let headers = String::from_utf8_lossy(&request[..end]);
                        let length = headers
                            .lines()
                            .filter_map(|line| line.split_once(':'))
                            .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                            .map(|(_, value)| value.trim().parse::<usize>().unwrap())
                            .unwrap_or(0);
                        if request.len() >= end + 4 + length {
                            break;
                        }
                    }
                }
                let request = String::from_utf8(request).unwrap();
                let (status, body) = if request.starts_with("GET /api/v10/channels/1/messages?") {
                    (200, page_body.clone())
                } else {
                    (204, String::new())
                };
                captured.lock().push(request);
                let response = format!(
                    "HTTP/1.1 {status} Fixture\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });
        let http = Arc::new(
            serenity::http::HttpBuilder::new("fixture")
                .proxy(format!("http://{address}"))
                .application_id(ApplicationId::new(1))
                .ratelimiter_disabled(true)
                .build(),
        );
        let cache = Arc::new(serenity::cache::Cache::new());
        let mut guild = Guild::default();
        guild.id = GuildId::new(10);
        let mut member = Member::default();
        member.guild_id = guild.id;
        member.user.id = UserId::new(7);
        member.user.name = "moderator".into();
        guild.members.insert(member.user.id, member);
        let actor = guild.members[&UserId::new(7)].clone();
        let mut event: GuildCreateEvent =
            serde_json::from_value(serde_json::to_value(guild).unwrap()).unwrap();
        cache.update(&mut event);
        let ctx = mod_reason_dm::fixture_context_for_dm_order_test(http, cache).await;
        // Removes the core and guild-store files on success and on unwind.
        let fixture = crate::commands::tests::CommandTestFixture::new();
        let app = &fixture.app;
        app.activation.mark_lock_held(true);
        let enrollment = db::enroll_guild(&app.db, 10, 100).await.unwrap().unwrap();
        app.tenant.activate(enrollment).await.unwrap();
        // Load through the same overlay used by prefix and slash commands.
        let config = app.configs.get(&app.db, 10).await.unwrap();
        let command = config.commands.get("purge").expect("purge is shipped");
        let count = page.len().to_string();
        let env = CmdEnv {
            app,
            ctx: &ctx,
            cmd: command,
            guild_id: GuildId::new(10),
            channel_id: ChannelId::new(1),
            actor: UserId::new(7),
            actor_member: actor,
            args: Args::new(&count),
            dm: false,
            source_message: None,
        };
        let outcome = run(&env).await.unwrap();
        server.abort();
        let _ = server.await;
        let requests = requests.lock().clone();
        // Purge lists one page; it never fetches older messages to replace pinned ones.
        assert_eq!(
            requests.iter().filter(|r| r.starts_with("GET ")).count(),
            1,
            "one message listing for {page:?}"
        );
        assert!(
            requests[0].starts_with("GET /api/v10/channels/1/messages?")
                && requests[0]
                    .lines()
                    .next()
                    .unwrap()
                    .ends_with(&format!("limit={count} HTTP/1.1")),
            "unexpected fetch {:?}",
            requests[0].lines().next()
        );
        let deletes: Vec<&String> = requests[1..]
            .iter()
            .filter(|r| r.starts_with("POST ") || r.starts_with("DELETE "))
            .collect();
        let unpinned = page.iter().filter(|(_, pinned)| !pinned).count();
        match expected_delete {
            Some(line) => {
                assert_eq!(deletes.len(), 1, "one delete request for {page:?}");
                assert!(
                    deletes[0].starts_with(line),
                    "unexpected delete {:?}",
                    deletes[0].lines().next()
                );
                if !expected_ids.is_empty() {
                    let body = deletes[0].split_once("\r\n\r\n").unwrap().1;
                    let body: serde_json::Value = serde_json::from_str(body).unwrap();
                    assert_eq!(body["messages"], serde_json::json!(expected_ids));
                }
            }
            None => assert!(deletes.is_empty(), "no delete for an all-pinned page"),
        }
        assert_eq!(outcome.vars["count"], unpinned.to_string());
    }
}
