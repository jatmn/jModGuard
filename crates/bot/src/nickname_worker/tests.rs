use super::*;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

const JOINED_AT_NS: i64 = 1_000_000_100;

struct Fixture {
    db: db::Db,
    path: std::path::PathBuf,
}
impl Fixture {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "jmodguard_nickname_{:032x}.db",
            rand::random::<u128>()
        ));
        Self {
            db: db::Db::open(&path, 2).unwrap(),
            path,
        }
    }
    async fn job(&self) -> db::NicknameReconcileJob {
        db::enroll_guild(&self.db, 10, JOINED_AT_NS).await.unwrap();
        db::patch_settings(&self.db, 10, None, Some(Some("new nickname".into())), None)
            .await
            .unwrap();
        db::pending_nickname_reconciles(&self.db, 0, 1)
            .await
            .unwrap()
            .remove(0)
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", self.path.display()));
        }
    }
}
struct Source;
#[serenity::async_trait]
impl MembershipSource for Source {
    async fn guilds_after(&self, _: Option<u64>, _: u32) -> Result<Vec<u64>> {
        panic!("nickname work must not list guilds")
    }
    async fn joined_at_ns(&self, guild: u64) -> Result<i64> {
        assert_eq!(guild, 10);
        Ok(JOINED_AT_NS)
    }
}

async fn dormant_read_http(
    code: isize,
) -> (Arc<serenity::http::Http>, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        loop {
            let mut buf = [0; 4096];
            let n = stream.read(&mut buf).await.unwrap();
            assert!(n > 0);
            request.extend_from_slice(&buf[..n]);
            if request.windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
        }
        assert!(request.starts_with(b"GET "), "only a read may fail here");
        let status = if code == 50001 { 403 } else { 404 };
        let body = format!(r#"{{"code":{code},"message":"fixture rejection"}}"#);
        let response = format!(
            "HTTP/1.1 {status} Error\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(response.as_bytes()).await.unwrap();
    });
    let http = serenity::http::HttpBuilder::new("")
        .proxy(format!("http://{address}"))
        .ratelimiter_disabled(true)
        .build();
    (Arc::new(http), server)
}

async fn unknown_nickname_dormant_read_resumes_with_confirmation(membership_read: bool) {
    for code in [50001, 10004] {
        let f = Fixture::new();
        let job = f.job().await;
        let app = BotState::new(Default::default(), f.db.clone()).unwrap();
        app.activation.mark_lock_held(true);
        assert!(
            db::mark_nickname_outcome_unknown(&f.db, &job, 0)
                .await
                .unwrap()
        );
        let (http, server) = dormant_read_http(code).await;
        let me = serenity::model::id::UserId::new(1);
        if membership_read {
            reconcile_nickname_job(Arc::clone(&app), http, me, job.clone()).await;
        } else {
            assert!(dispatch_ready(&f.db, &job, &Source).await.unwrap());
            apply_nickname_edit(
                &app,
                &job,
                || async {
                    http.get_member(serenity::model::id::GuildId::new(job.guild_id as u64), me)
                        .await
                        .map(|member| member.nick)
                        .map_err(anyhow::Error::from)
                },
                || async { panic!("a failed confirmation must not send an edit") },
            )
            .await;
        }
        server.await.unwrap();
        let dormant = db::nickname_reconcile_status(&f.db, job.guild_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(dormant.state, db::NicknameReconcileState::Dormant);
        assert_eq!(dormant.attempt_count, 1);
        assert!(
            db::pending_nickname_reconciles(&f.db, i64::MAX, 1)
                .await
                .unwrap()
                .is_empty()
        );

        let (enrollment, changed) =
            db::enroll_guild_with_change(&f.db, job.guild_id, job.joined_at_ns)
                .await
                .unwrap();
        assert!(!changed);
        assert_eq!(enrollment.unwrap().id, job.enrollment_id);
        let resumed = db::pending_nickname_reconciles(&f.db, 0, 1)
            .await
            .unwrap()
            .remove(0);
        assert_eq!(resumed.job_id, job.job_id);
        assert_eq!(resumed.enrollment_id, job.enrollment_id);
        assert_eq!(resumed.nickname, job.nickname);
        assert_eq!(resumed.generation, job.generation + 1);
        assert_eq!(resumed.attempt_count, 0);
        assert!(!dispatch_ready(&f.db, &job, &Source).await.unwrap());
        assert!(dispatch_ready(&f.db, &resumed, &Source).await.unwrap());

        let confirmations = AtomicUsize::new(0);
        let edits = AtomicUsize::new(0);
        apply_nickname_edit(
            &app,
            &resumed,
            || async {
                confirmations.fetch_add(1, Ordering::SeqCst);
                Ok(Some(resumed.nickname.clone()))
            },
            || async {
                edits.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
        )
        .await;
        assert_eq!(
            edits.load(Ordering::SeqCst),
            0,
            "dormant recovery must confirm an unknown edit before any resend"
        );
        assert_eq!(confirmations.load(Ordering::SeqCst), 1);
        assert_eq!(dormant.last_error_code.as_deref(), Some("outcome_unknown"));
        assert!(
            db::nickname_reconcile_status(&f.db, job.guild_id)
                .await
                .unwrap()
                .is_none(),
            "confirmation of the requested nickname must settle the job"
        );
    }
}

#[tokio::test]
async fn unknown_nickname_membership_read_dormant_recovery_confirms_before_resend() {
    unknown_nickname_dormant_read_resumes_with_confirmation(true).await;
}

#[tokio::test]
async fn unknown_nickname_confirmation_read_dormant_recovery_confirms_before_resend() {
    unknown_nickname_dormant_read_resumes_with_confirmation(false).await;
}
