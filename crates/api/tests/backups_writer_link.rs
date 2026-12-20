//! Dual-process integration test: read-only API coordinates backup write pause,
//! chunked restore staging, maintenance restore, and pre-restore download with
//! a real bot writer listener over `WriterLink`.
#![cfg(test)]

use axum::body::Body;
use axum::http::{Request, StatusCode};
use jmodguard::config::ApiProcessConfig;
use jmodguard::db::{self, ControlOp, ControlReply, SqlExecutor};
use jmodguard_api::web::state::ApiState;
use serde_json::{Value, json};
use std::sync::Arc;
use tower::ServiceExt;
use tower_sessions::{MemoryStore, Session};

async fn send(
    router: &axum::Router,
    uri: &str,
    cookie: &str,
    content_type: &str,
    body: Vec<u8>,
) -> (StatusCode, Vec<u8>) {
    let mut b = Request::builder()
        .method("POST")
        .uri(uri)
        .header("cookie", cookie)
        .header("origin", "https://panel.example.test");
    if !content_type.is_empty() {
        b = b.header("content-type", content_type);
    }
    let resp = router
        .clone()
        .oneshot(b.body(Body::from(body)).unwrap())
        .await
        .unwrap();
    let st = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 16 * 1024 * 1024)
        .await
        .unwrap()
        .to_vec();
    (st, bytes)
}

#[tokio::test]
async fn dual_process_readonly_api_delegates_backup_pause_and_restore_to_bot_writer() {
    let dir = std::env::temp_dir().join(format!(
        "jmg-dual-backup-test-{:016x}",
        rand::random::<u64>()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("core.db");
    let bot_db = db::Db::open(&db_path, 4).unwrap();
    bot_db
        .with_conn(|conn| {
            let tx = conn.transaction_immediate()?;
            tx.execute_batch_bounded(
                "INSERT INTO events (guild_id, event_type, data, created_at)
                 VALUES (5050, 'warn', '{\"dual\":\"initial\"}', '2026-12-03 10:00:00')",
                64 * 1024,
            )?;
            tx.commit()?;
            Ok(())
        })
        .await
        .unwrap();

    let secret = "b".repeat(48);
    let mut bot_cfg = jmodguard_bot::config::BotProcessConfig::default();
    bot_cfg.bot.owner_id = 42;
    bot_cfg.bot.control_bind = "127.0.0.1:0".to_owned();
    bot_cfg.bot.control_secret = jmodguard::config::ControlSecret::new(secret.clone());
    bot_cfg.db.path = db_path.clone();
    bot_cfg.evidence.backend = "none".to_owned();

    let bot_state = jmodguard_bot::state::BotState::new(bot_cfg, bot_db.clone()).unwrap();
    // Claim a real production writer lease (starting the real renewal loop!).
    assert!(
        jmodguard_bot::activation::claim_writer_lease(
            bot_state.cfg.bot.control_secret.as_str(),
            &bot_state.db,
            &bot_state.activation,
            Some(&bot_state.tenant),
        )
        .await
        .unwrap(),
        "bot must hold a real claimed writer lease"
    );
    let pause_deadline_ms = Arc::new(std::sync::atomic::AtomicU64::new(30 * 60 * 1000));
    let bound = jmodguard_bot::control_server::spawn_with_test_hooks(
        Arc::clone(&bot_state),
        jmodguard_bot::control_server::ListenerTestHooks {
            export_pause_deadline_ms: Some(Arc::clone(&pause_deadline_ms)),
            ..Default::default()
        },
    )
    .unwrap()
    .expect("bot control listener bound");

    let open_api_db = || {
        db::Db::open_with(db::DbOpenOptions {
            path: db_path.clone(),
            url: String::new(),
            token: String::new(),
            pool_size: 4,
            migrate: false,
            read_only: true,
            default_prefix: "!".to_owned(),
            retention_days: 30,
        })
        .unwrap()
    };
    let api_db = open_api_db();
    assert!(api_db.is_read_only());

    let mut api_cfg = ApiProcessConfig::default();
    api_cfg.bot.owner_id = 42;
    api_cfg.bot.control_target = bound.to_string();
    api_cfg.bot.control_secret = jmodguard::config::ControlSecret::new(secret);
    api_cfg.db.path = db_path.clone();
    api_cfg.web.base_url = "https://panel.example.test".to_owned();
    api_cfg.evidence.backend = "none".to_owned();

    let api_state = ApiState::new(api_cfg.clone(), api_db).unwrap();
    let store = Arc::new(MemoryStore::default());
    let session = Session::new(None, store.clone(), None);
    session.insert("discord_user_id", 42u64).await.unwrap();
    session.insert("access_token", "tok").await.unwrap();
    session.insert("refresh_token", "ref").await.unwrap();
    session.save().await.unwrap();
    let owner_cookie = format!("jmodguard_session={}", session.id().unwrap());
    api_state.install_session_store((*store).clone());
    let router = jmodguard_api::web::router(Arc::clone(&api_state));

    // Direct cargo test runs have no outer CI watchdog.
    tokio::time::timeout(
        std::time::Duration::from_secs(180),
        bot_state.activation.wait_for_recovery_finish(),
    )
    .await
    .expect("bot startup recovery stalled before backup export");

    // 1. Export from read-only API (pauses bot writes via WriterLink, reads, resumes).
    let (st, body) = send(
        &router,
        "/api/owner/backups/export",
        &owner_cookie,
        "application/json",
        br#"{"include_evidence":false}"#.to_vec(),
    )
    .await;
    assert_eq!(
        st,
        StatusCode::OK,
        "export: {}",
        String::from_utf8_lossy(&body)
    );
    let job_id = serde_json::from_slice::<Value>(&body).unwrap()["job"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let done_export = api_state
        .backups
        .wait_for_job_finished(&job_id)
        .await
        .unwrap();
    assert_eq!(
        done_export.state, "succeeded",
        "dual export failed: {done_export:?}"
    );
    let (_, b) = send(
        &router,
        &format!("/api/owner/backups/jobs/{job_id}"),
        &owner_cookie,
        "",
        Vec::new(),
    )
    .await;
    let j: Value = serde_json::from_slice(&b).unwrap();
    assert_eq!(j["job"]["state"], "succeeded");
    let art_id = j["job"]["artifact"]["id"].as_str().unwrap().to_owned();
    assert!(
        !bot_state.activation.is_backup_paused(),
        "bot writes must resume after export"
    );

    let (st, archive_bytes) = send(
        &router,
        &format!("/api/owner/backups/{art_id}/download"),
        &owner_cookie,
        "",
        Vec::new(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let archive_bytes_copy = archive_bytes.clone();

    // Mutate live DB on bot side.
    bot_db
        .with_conn(|conn| {
            let tx = conn.transaction_immediate()?;
            tx.execute_batch_bounded("DELETE FROM events WHERE guild_id = 5050", 64 * 1024)?;
            tx.commit()?;
            Ok(())
        })
        .await
        .unwrap();

    // 2. Preview + apply restore through read-only API -> bot writer!
    let (st, body) = send(
        &router,
        "/api/owner/backups/restore/preview",
        &owner_cookie,
        "application/octet-stream",
        archive_bytes,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let prev: Value = serde_json::from_slice(&body).unwrap();
    let pid = prev["preview_id"].as_str().unwrap().to_owned();
    let phrase = prev["preview"]["confirmation_phrase"]
        .as_str()
        .unwrap()
        .to_owned();

    let hold = bot_state.activation.hold_rule();
    let (st, body) = send(
        &router,
        "/api/owner/backups/restore/apply",
        &owner_cookie,
        "application/json",
        serde_json::to_vec(&json!({ "preview_id": pid, "confirmation": phrase })).unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let rjob_id = serde_json::from_slice::<Value>(&body).unwrap()["job"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    // Hold the restore at its initial drain: the bot owns maintenance but
    // the SQL barrier is down, as during post-replay bootstrap.
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while !bot_state.activation.is_backup_paused() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    for source in ["second API", "restarted API"] {
        let other = ApiState::new(api_cfg.clone(), open_api_db()).unwrap();
        other.install_session_store((*store).clone());
        let (status, response) = send(
            &jmodguard_api::web::router(other.clone()),
            "/api/owner/backups/export",
            &owner_cookie,
            "application/json",
            b"{}".to_vec(),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "{source}: {}",
            String::from_utf8_lossy(&response)
        );
        let export = serde_json::from_slice::<Value>(&response).unwrap();
        let job = other
            .backups
            .wait_for_job_finished(export["job"]["id"].as_str().unwrap())
            .await
            .unwrap();
        assert_eq!(job.state, "failed", "{source}: {job:?}");
        assert!(job.error.unwrap().contains("restore"), "{source}");
        assert!(bot_state.activation.is_backup_paused());
    }
    let foreign_resume = || {
        api_state.commit_actor(
            42,
            ControlOp::BackupResumeWrites {
                pause_id: "foreign".to_owned(),
            },
        )
    };
    assert!(
        matches!(foreign_resume().await.unwrap(), ControlReply::Failed {message, ..} if message.contains("restore"))
    );
    assert!(bot_state.activation.is_backup_paused());
    drop(hold);
    let done_restore = api_state
        .backups
        .wait_for_job_finished(&rjob_id)
        .await
        .unwrap();
    assert_eq!(
        done_restore.state, "succeeded",
        "dual restore failed: {done_restore:?}"
    );
    let (_, b) = send(
        &router,
        &format!("/api/owner/backups/jobs/{rjob_id}"),
        &owner_cookie,
        "",
        Vec::new(),
    )
    .await;
    let j: Value = serde_json::from_slice(&b).unwrap();
    assert_eq!(j["job"]["state"], "succeeded");
    let pre_id = j["job"]["pre_restore_artifact"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Bot resumed writes & API lifted maintenance & bot pre-restore backup streams through API!
    assert!(!bot_state.activation.is_backup_paused());
    assert!(!api_state.backups.is_maintenance_active());
    let (st, pre_bytes) = send(
        &router,
        &format!("/api/owner/backups/{pre_id}/download"),
        &owner_cookie,
        "",
        Vec::new(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(pre_bytes.starts_with(b"JMGBAK01"));

    // Original event is restored on live DB!
    let restored: i64 = api_state
        .db
        .with_conn(|conn| {
            let tx = conn.transaction_primary_snapshot()?;
            let n: i64 = tx.query_row(
                "SELECT COUNT(*) FROM events WHERE guild_id = 5050",
                (),
                |r| Ok(r.get(0)?),
            )?;
            tx.finish_read()?;
            Ok(n)
        })
        .await
        .unwrap();
    assert_eq!(restored, 1);

    // Verify the production lease format is space-delimited and normal CAS renewal
    // succeeds right after restore!
    let lease_row: Option<String> = bot_db
        .with_conn(|conn| {
            let tx = conn.transaction_primary_snapshot()?;
            let v = db::meta_string_conn(&tx, "active_bot_lease")?;
            tx.finish_read()?;
            Ok(v)
        })
        .await
        .unwrap();
    let lease_val = lease_row.expect("active_bot_lease present after restore");
    assert!(
        lease_val.starts_with(&format!("{} ", bot_state.activation.instance())),
        "active_bot_lease must remain space-delimited, got: {lease_val:?}"
    );
    assert!(
        bot_state.activation.may_record(),
        "bot must retain writer authority after restore"
    );

    // Explicitly exercise lease renewal while backup maintenance (restore_fence='1') is armed!
    let lease_until_ms: i64 = lease_val.rsplit_once(' ').unwrap().1.parse().unwrap();
    let probe_now_ms = lease_until_ms.saturating_sub(30_000);
    let pause_id = "export-pause".to_owned();
    api_state
        .commit_json_actor(
            42,
            ControlOp::BackupPauseWrites {
                pause_id: pause_id.clone(),
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        foreign_resume().await.unwrap(),
        ControlReply::Failed { .. }
    ));
    assert!(bot_state.activation.is_backup_paused());
    assert!(bot_db.is_restore_fenced().await.unwrap());
    let renewed = db::renew_active_bot_during_backup_maintenance(
        &bot_db,
        bot_state.activation.instance(),
        probe_now_ms,
    )
    .await
    .unwrap();
    assert!(
        renewed,
        "backup maintenance lease renewal must succeed while restore_fence='1'"
    );
    api_state
        .commit_json_actor(42, ControlOp::BackupResumeWrites { pause_id })
        .await
        .unwrap();
    assert!(!bot_state.activation.is_backup_paused());
    assert!(!bot_db.is_restore_fenced().await.unwrap());

    // Now test a failed apply through the read-only API -> bot writer:
    // the bot rolls back cleanly AND the read-only API still exposes the verified
    // pre-restore snapshot for download!
    let mut bad_reader = jmodguard::backup::crypto::ArchiveFrameReader::open(
        std::io::BufReader::new(std::io::Cursor::new(&archive_bytes_copy)),
        None,
    )
    .unwrap();
    let mut bad_buf = Vec::new();
    {
        let mut bad_writer =
            jmodguard::backup::crypto::ArchiveFrameWriter::new(&mut bad_buf, None).unwrap();
        let mut part_hash = ring::digest::Context::new(&ring::digest::SHA256);
        let mut cur_target = None;
        let mut extra = 0u64;
        let mut new_shas = std::collections::BTreeMap::new();
        while let Some((tag, payload)) = bad_reader.next_frame().unwrap() {
            match tag {
                jmodguard::backup::crypto::TAG_DB_SCHEMA => {
                    let s: jmodguard::backup::format::DbSchemaPart =
                        serde_json::from_slice(&payload).unwrap();
                    cur_target = Some(s.target);
                    extra = 0;
                    part_hash = ring::digest::Context::new(&ring::digest::SHA256);
                    part_hash.update(&[tag]);
                    part_hash.update(&payload);
                    bad_writer.write_frame(tag, &payload, true).unwrap();
                }
                jmodguard::backup::crypto::TAG_DB_ROW_BATCH => {
                    let mut b: jmodguard::backup::format::DbRowBatch =
                        serde_json::from_slice(&payload).unwrap();
                    if b.target != jmodguard::backup::DbTarget::Core
                        && b.table == "store_identity"
                        && !b.rows.is_empty()
                    {
                        b.rows.push(b.rows[0].clone());
                        extra += 1;
                    }
                    let bytes = bad_writer.write_json_frame(tag, &b, true).unwrap();
                    part_hash.update(&[tag]);
                    part_hash.update(&bytes);
                }
                jmodguard::backup::crypto::TAG_DB_SEQUENCES => {
                    part_hash.update(&[tag]);
                    part_hash.update(&payload);
                    bad_writer.write_frame(tag, &payload, true).unwrap();
                }
                jmodguard::backup::crypto::TAG_DB_PART_END => {
                    let mut summary: jmodguard::backup::format::DbPartSummary =
                        serde_json::from_slice(&payload).unwrap();
                    summary.row_count += extra;
                    summary.part_sha256 =
                        jmodguard::backup::crypto::digest_to_hex(part_hash.clone().finish());
                    if let Some(t) = cur_target.take() {
                        new_shas.insert(t, (summary.part_sha256.clone(), summary.row_count));
                    }
                    let _ = bad_writer.write_json_frame(tag, &summary, true).unwrap();
                }
                jmodguard::backup::crypto::TAG_MANIFEST_FOOTER => {
                    let mut m: jmodguard::backup::ArchiveManifest =
                        serde_json::from_slice(&payload).unwrap();
                    if let Some((sha, rows)) = new_shas.get(&jmodguard::backup::DbTarget::Core) {
                        m.core.part_sha256 = sha.clone();
                        m.core.rows = *rows;
                    }
                    for gs in &mut m.guild_stores {
                        if let Some((sha, rows)) = new_shas.get(&gs.target) {
                            gs.part_sha256 = sha.clone();
                            gs.rows = *rows;
                        }
                    }
                    m.content_sha256 = bad_writer.current_content_sha256();
                    let _ = bad_writer.write_json_frame(tag, &m, false).unwrap();
                }
                other => bad_writer.write_frame(other, &payload, true).unwrap(),
            }
        }
        bad_writer.finish().unwrap();
    }

    let (st, body) = send(
        &router,
        "/api/owner/backups/restore/preview",
        &owner_cookie,
        "application/octet-stream",
        bad_buf,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let prev2: Value = serde_json::from_slice(&body).unwrap();
    let pid2 = prev2["preview_id"].as_str().unwrap().to_owned();
    let phrase2 = prev2["preview"]["confirmation_phrase"]
        .as_str()
        .unwrap()
        .to_owned();
    let (st, body) = send(
        &router,
        "/api/owner/backups/restore/apply",
        &owner_cookie,
        "application/json",
        serde_json::to_vec(&json!({ "preview_id": pid2, "confirmation": phrase2 })).unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let fail_job_id = serde_json::from_slice::<Value>(&body).unwrap()["job"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let failed_job = api_state
        .backups
        .wait_for_job_finished(&fail_job_id)
        .await
        .unwrap();
    assert_eq!(failed_job.state, "failed");
    let fail_pre_id = failed_job
        .pre_restore_artifact
        .expect("read-only API must register bot's pre-restore snapshot even after failed apply")
        .id;
    let (st, fail_pre_bytes) = send(
        &router,
        &format!("/api/owner/backups/{fail_pre_id}/download"),
        &owner_cookie,
        "",
        Vec::new(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(fail_pre_bytes.starts_with(b"JMGBAK01"));

    // The bot audited both restores; the read-only API overview shows them.
    let (st, overview) = send(
        &router,
        "/api/owner/backups",
        &owner_cookie,
        "application/json",
        b"{}".to_vec(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let overview: Value = serde_json::from_slice(&overview).unwrap();
    let actions: Vec<&str> = overview["audit"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["action"].as_str())
        .collect();
    for action in ["restore_started", "restore_succeeded", "restore_failed"] {
        assert!(actions.contains(&action), "audit: {actions:?}");
    }

    // A pause no API resumes ends at its deadline with the lease confirmed.
    // An export whose pause outlived it is discarded, whichever side ended it.
    pause_deadline_ms.store(0, std::sync::atomic::Ordering::SeqCst);
    let abandoned = ControlOp::BackupPauseWrites {
        pause_id: "abandoned".to_owned(),
    };
    api_state.commit_json_actor(42, abandoned).await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while bot_state.activation.is_backup_paused() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the bot must end an expired export pause by itself");
    assert!(!bot_db.is_restore_fenced().await.unwrap());
    assert!(bot_state.activation.may_record());
    let (export, json) = ("/api/owner/backups/export", "application/json");
    let (_, body) = send(&router, export, &owner_cookie, json, b"{}".to_vec()).await;
    let job = serde_json::from_slice::<Value>(&body).unwrap()["job"]["id"].clone();
    let backups = &api_state.backups;
    let job = backups.wait_for_job_finished(job.as_str().unwrap()).await;
    let job = job.unwrap();
    assert!(job.artifact.is_none(), "{job:?}");
    assert!(job.error.unwrap().contains("did not confirm"));
    assert!(!bot_state.activation.is_backup_paused());
    assert!(!bot_db.is_restore_fenced().await.unwrap());

    let _ = std::fs::remove_dir_all(&dir);
}
