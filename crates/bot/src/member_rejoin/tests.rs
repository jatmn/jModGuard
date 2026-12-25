use crate::cases::record_application;
use crate::config::BotProcessConfig;
use crate::db;
use crate::db::Db;
use crate::db::guild_data::{CaseAction, CaseEvidence, CaseOutcome, MemberObservation};
use crate::state::BotState;
use parking_lot::Mutex;
use serenity::model::id::UserId;
use serenity::model::user::User;
use std::sync::Arc;

fn user(id: u64) -> User {
    let mut user = User::default();
    user.id = UserId::new(id);
    user.name = "member".into();
    user
}

#[tokio::test]
async fn gateway_rejoin_retries_failed_log_before_clearing_receipt() {
    use hyper::service::{make_service_fn, service_fn};
    use hyper::{Body, Method, Request, Response, Server};
    use serenity::client::EventHandler;
    use std::convert::Infallible;
    use std::sync::atomic::AtomicBool;

    const GUILD: i64 = 10;
    const USER: i64 = 42;
    let f = Fixture::new();
    assert!(
        db::claim_active_bot(
            &f.app.db,
            f.app.activation.instance(),
            jmodguard::control::now_ms(),
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .unwrap()
    );
    f.app.activation.mark_lock_held(true);
    f.app.activation.note_discord_connected();
    let enrollment = db::enroll_guild(&f.app.db, GUILD, 100)
        .await
        .unwrap()
        .unwrap();
    f.app.tenant.activate(enrollment.clone()).await.unwrap();
    let (store, scope) = ready_directory(&f.app, &enrollment).await;
    record_application(
        &f.app,
        Some(enrollment),
        crate::cases::CaseEntry {
            action: CaseAction::Kick,
            outcome: CaseOutcome::Succeeded,
            subject: USER as u64,
            actor: Some(1),
            reason: Some("prior case for rejoin".into()),
            evidence: CaseEvidence::Unavailable,
        },
    )
    .await
    .unwrap();
    store
        .observe_member(
            scope.clone(),
            MemberObservation {
                user_id: USER,
                username: Some(Some("member".into())),
                global_name: None,
                nickname: None,
                joined_at_ms: Some(1_000),
                observed_at_ms: 1_000,
                is_join: true,
            },
        )
        .await
        .unwrap();
    store
        .depart_member(scope.clone(), USER, 2_000)
        .await
        .unwrap();
    db::upsert_log_channel(&f.app.db, GUILD, "member_rejoin", 999)
        .await
        .unwrap();
    f.app.invalidate_configs();
    let member: serenity::model::guild::Member = serde_json::from_value(serde_json::json!({
        "guild_id": GUILD.to_string(),
        "user": user(USER as u64),
        "roles": [],
        "joined_at": "1970-01-01T00:00:03Z",
        "deaf": false,
        "mute": false,
        "flags": 0
    }))
    .unwrap();
    let handler = crate::handlers::Handler {
        app: Arc::clone(&f.app),
    };
    let requests = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&requests);
    let server = Server::bind(&([127, 0, 0, 1], 0).into());
    let http = Arc::new(
        serenity::http::HttpBuilder::new("fixture")
            .proxy(format!("http://{}", server.local_addr()))
            .ratelimiter_disabled(true)
            .build(),
    );
    let ctx = crate::commands::mod_reason_dm::fixture_context_for_dm_order_test(
        http,
        Arc::new(serenity::cache::Cache::new()),
    )
    .await;
    let server = tokio::spawn(server.serve(make_service_fn(move |_| {
        let captured = Arc::clone(&captured);
        async move {
            Ok::<_, Infallible>(service_fn(move |request: Request<Body>| {
                let captured = Arc::clone(&captured);
                async move {
                    let (parts, body) = request.into_parts();
                    let body = hyper::body::to_bytes(body).await.unwrap();
                    let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    let mut calls = captured.lock();
                    calls.push((parts.method, parts.uri.path().to_owned(), payload));
                    let (status, body) = if calls.len() == 1 {
                        (400, r#"{"code":50035,"message":"Fixture rejected the log"}"#)
                    } else {
                        (200, r#"{"id":"1000","channel_id":"999","author":{"id":"1","username":"fixture","discriminator":"0","avatar":null},"content":"fixture","timestamp":"2026-01-01T00:00:00Z","tts":false,"mention_everyone":false,"mentions":[],"mention_roles":[],"attachments":[],"embeds":[],"pinned":false,"type":0}"#)
                    };
                    Ok::<_, Infallible>(
                        Response::builder()
                            .status(status)
                            .header("content-type", "application/json")
                            .body(Body::from(body))
                            .unwrap(),
                    )
                }
            }))
        }
    })));

    handler
        .guild_member_addition(ctx.clone(), member.clone())
        .await;
    let pending_after_failure = store.has_pending_rejoin_note(scope.clone(), USER).await;
    handler
        .guild_member_addition(ctx.clone(), member.clone())
        .await;
    let pending_after_success = store.has_pending_rejoin_note(scope.clone(), USER).await;
    handler.guild_member_addition(ctx, member).await;
    let pending_after_duplicate = store.has_pending_rejoin_note(scope, USER).await;
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());

    assert!(
        pending_after_failure.unwrap(),
        "failed log delivery must keep the current stay's receipt"
    );
    assert!(
        !pending_after_success.unwrap(),
        "successful log delivery must clear the current stay's receipt"
    );
    assert!(!pending_after_duplicate.unwrap());
    let requests = requests.lock();
    assert_eq!(
        requests.len(),
        2,
        "one failed post and one successful retry"
    );
    for (method, path, payload) in requests.iter() {
        assert_eq!(method, Method::POST);
        assert_eq!(path, "/api/v10/channels/999/messages");
        assert!(crate::logging::tests::log_text(payload).contains("prior case for rejoin"));
    }
}

struct Fixture {
    app: Arc<BotState>,
    path: std::path::PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let path =
            std::env::temp_dir().join(format!("member_rejoin_{:032x}.db", rand::random::<u128>()));
        let mut cfg = BotProcessConfig::default();
        cfg.log.discord_concurrency = 1;
        cfg.log.discord_timeout_secs = 1;
        Self {
            app: BotState::new(cfg, Db::open(&path, 2).unwrap()).unwrap(),
            path,
        }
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

async fn ready_directory(
    app: &BotState,
    enrollment: &db::GuildEnrollment,
) -> (
    db::guild_data::GuildDataStore,
    db::guild_data::GuildDataScope,
) {
    let (store, scope) = app.tenant.live(enrollment.clone()).await.unwrap();
    store
        .initialize_member_directory(scope.clone(), 42, 1_000)
        .await
        .unwrap();
    store
        .backfill_member_case_index(scope.clone(), 42, 100)
        .await
        .unwrap();
    (store, scope)
}
