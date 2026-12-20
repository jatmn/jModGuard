//! Private writer listener. Started only after this process holds the lease.

use crate::state::BotState;
use jmodguard::control::{self, NonceWindow};
use jmodguard::db::{self, ControlReply};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::io::Write;
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const QUEUE: usize = 8;
const RESULT_CAP: usize = 4096;

struct Job {
    request_id: String,
    op: db::ControlOp,
    actor_user_id: i64,
    expires_ms: i64,
    reply: std::sync::mpsc::Sender<ControlReply>,
}

enum ReplyState {
    Pending,
    Ready(ControlReply),
}

struct StoredReply {
    at: Instant,
    actor_user_id: i64,
    state: ReplyState,
}

type Results = Arc<Mutex<HashMap<String, StoredReply>>>;

enum RequestLookup {
    Ready(ControlReply),
    Pending,
    Foreign,
    Unknown,
}

fn lookup_cached(
    entries: &HashMap<String, StoredReply>,
    request_id: &str,
    actor_user_id: i64,
) -> RequestLookup {
    match entries.get(request_id) {
        Some(entry) if entry.actor_user_id == actor_user_id => match &entry.state {
            ReplyState::Ready(done) => RequestLookup::Ready(done.clone()),
            ReplyState::Pending => RequestLookup::Pending,
        },
        Some(_) => RequestLookup::Foreign,
        None => RequestLookup::Unknown,
    }
}

fn result_ttl() -> Duration {
    Duration::from_millis(
        u64::try_from(control::MAX_AGE_MS)
            .unwrap_or(60_000)
            .saturating_mul(2),
    )
}

/// Drop results a replay can no longer present, then keep the map inside
/// [`RESULT_CAP`] by discarding the oldest finished results. A result that is
/// still in flight stays until it finishes or ages out.
fn evict_results(guard: &mut HashMap<String, StoredReply>, now: Instant) {
    let ttl = result_ttl();
    guard.retain(|_, entry| now.saturating_duration_since(entry.at) <= ttl);
    while guard.len() > RESULT_CAP {
        let oldest_ready = guard
            .iter()
            .filter(|(_, entry)| matches!(entry.state, ReplyState::Ready(_)))
            .min_by_key(|(_, entry)| entry.at)
            .map(|(key, _)| key.clone());
        let Some(key) = oldest_ready else {
            break;
        };
        guard.remove(&key);
    }
    if guard.capacity() > guard.len().saturating_mul(4).max(64) {
        guard.shrink_to_fit();
    }
}

fn evict_and_insert(
    guard: &mut HashMap<String, StoredReply>,
    request_id: String,
    actor_user_id: i64,
    state: ReplyState,
    now: Instant,
) {
    evict_results(guard, now);
    guard.insert(
        request_id,
        StoredReply {
            at: now,
            actor_user_id,
            state,
        },
    );
    evict_results(guard, now);
}

fn not_the_writer() -> ControlReply {
    ControlReply::Failed {
        code: None,
        message: control::NOT_THE_WRITER.into(),
    }
}

fn is_not_the_writer(reply: &ControlReply) -> bool {
    matches!(reply, ControlReply::Failed { message, .. } if message == control::NOT_THE_WRITER || message == control::RECOVERY_IN_PROGRESS)
}

fn remember(
    results: &Results,
    request_id: &str,
    reply: &ControlReply,
    now: impl FnOnce() -> Instant,
) {
    let mut guard = results.lock();
    if is_not_the_writer(reply) {
        guard.remove(request_id);
        return;
    }
    let actor_user_id = guard
        .get(request_id)
        .map(|entry| entry.actor_user_id)
        .unwrap_or(0);
    evict_and_insert(
        &mut guard,
        request_id.to_owned(),
        actor_user_id,
        ReplyState::Ready(reply.clone()),
        now(),
    );
}

fn lookup_reply(results: &Results, request_id: &str, actor_user_id: i64) -> ControlReply {
    let mut guard = results.lock();
    evict_results(&mut guard, Instant::now());
    match lookup_cached(&guard, request_id, actor_user_id) {
        RequestLookup::Ready(done) => done,
        RequestLookup::Pending => ControlReply::StillWaiting,
        RequestLookup::Foreign | RequestLookup::Unknown => ControlReply::Failed {
            code: Some("save_unknown".into()),
            message: control::OUTCOME_UNKNOWN.into(),
        },
    }
}

fn forget(results: &Results, request_id: &str) {
    results.lock().remove(request_id);
}

pub fn spawn(app: Arc<BotState>) -> anyhow::Result<Option<std::net::SocketAddr>> {
    spawn_listener(
        app,
        #[cfg(any(test, feature = "test-support"))]
        ListenerTestHooks::default(),
    )
}

/// Start the listener with fixture hooks. API handoff tests use this to drive
/// the writer's expiry clock and wait for an applied job.
#[cfg(feature = "test-support")]
pub fn spawn_with_test_hooks(
    app: Arc<BotState>,
    hooks: ListenerTestHooks,
) -> anyhow::Result<Option<std::net::SocketAddr>> {
    spawn_listener(app, hooks)
}

#[cfg(any(test, feature = "test-support"))]
#[derive(Default)]
pub struct ListenerTestHooks {
    /// Receives the request ID after the first job's reply is stored.
    pub completion: Option<tokio::sync::oneshot::Sender<String>>,
    /// Fires once when a job first waits behind held moderation.
    pub waiting_for_moderation: Option<tokio::sync::oneshot::Sender<()>>,
    /// Replaces the wall clock in the worker's request-expiry checks.
    pub wall_time_ms: Option<Arc<std::sync::atomic::AtomicI64>>,
    /// Replaces the export pause deadline (ms) for later pauses.
    pub export_pause_deadline_ms: Option<Arc<std::sync::atomic::AtomicU64>>,
}

fn spawn_listener(
    app: Arc<BotState>,
    #[cfg(any(test, feature = "test-support"))] mut hooks: ListenerTestHooks,
) -> anyhow::Result<Option<std::net::SocketAddr>> {
    let key = match control::load_writer_key(app.cfg.bot.control_secret.as_str()) {
        Ok(key) => key,
        Err(error) => {
            tracing::error!("{error}");
            return Ok(None);
        }
    };
    let bind = match control::parse_private_bind(&app.cfg.bot.control_bind) {
        Ok(bind) => bind,
        Err(error) => {
            tracing::error!("control listener disabled: {error:#}");
            return Ok(None);
        }
    };
    let listener = match TcpListener::bind(bind) {
        Ok(listener) => listener,
        Err(error) => {
            tracing::error!("control listener disabled: {error}");
            return Ok(None);
        }
    };
    let bound = match listener.local_addr() {
        Ok(bound) => bound,
        Err(error) => {
            tracing::error!("control listener disabled: {error}");
            return Ok(None);
        }
    };
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Job>(QUEUE);
    let results: Results = Arc::new(Mutex::new(HashMap::new()));
    let backup_state = crate::backup_control::BotBackupState::for_deployment(
        &app.cfg.db.path,
        &app.cfg.log.directory,
    );
    #[cfg(any(test, feature = "test-support"))]
    let backup_state = {
        let mut state = backup_state;
        state.export_pause_deadline_ms = hooks.export_pause_deadline_ms.take();
        state
    };
    let backup_state = Arc::new(backup_state);
    let worker = Arc::clone(&app);
    let worker_results = Arc::clone(&results);
    let worker_backup = Arc::clone(&backup_state);
    tokio::spawn(async move {
        let now_ms = || {
            #[cfg(any(test, feature = "test-support"))]
            if let Some(clock) = &hooks.wall_time_ms {
                return clock.load(Ordering::SeqCst);
            }
            control::now_ms()
        };
        while let Some(job) = rx.recv().await {
            let is_backup_op = crate::backup_control::is_backup_control_op(&job.op);
            if !is_backup_op {
                while worker.activation.moderation_depth() > 0 && worker.activation.may_record() {
                    #[cfg(any(test, feature = "test-support"))]
                    if let Some(waiting) = hooks.waiting_for_moderation.take() {
                        let _ = waiting.send(());
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }
            let writer_ok = if is_backup_op {
                worker.activation.has_writer_authority()
            } else {
                worker.activation.may_record()
            };
            let reply = if !writer_ok {
                not_the_writer()
            } else if now_ms() > job.expires_ms {
                ControlReply::Failed {
                    code: Some("save_expired".into()),
                    message: "request expired".into(),
                }
            } else {
                let decision = authorize_write(&worker, &job).await;
                let writer_still_ok = if is_backup_op {
                    worker.activation.has_writer_authority()
                } else {
                    worker.activation.may_record()
                };
                if !writer_still_ok {
                    not_the_writer()
                } else if now_ms() > job.expires_ms {
                    ControlReply::Failed {
                        code: Some("save_expired".into()),
                        message: "request expired".into(),
                    }
                } else if let Some(rejected) = reject_unauthorized_control(decision) {
                    rejected
                } else if is_backup_op {
                    match crate::backup_control::handle_backup_control(
                        &worker,
                        &worker_backup,
                        job.op,
                    )
                    .await
                    {
                        Ok(ControlReply::Waiting) => not_the_writer(),
                        Ok(reply) => reply,
                        Err(error) => control::failure_reply(&error),
                    }
                } else {
                    match db::apply_control_as(
                        &worker.db,
                        Some(&worker.tenant),
                        job.op,
                        Some(worker.activation.instance()),
                        job.actor_user_id,
                    )
                    .await
                    {
                        Ok(ControlReply::Waiting) => not_the_writer(),
                        Ok(reply) => reply,
                        Err(error) => control::failure_reply(&error),
                    }
                }
            };
            remember(&worker_results, &job.request_id, &reply, Instant::now);
            let _ = job.reply.send(reply);
            #[cfg(any(test, feature = "test-support"))]
            if let Some(completion) = hooks.completion.take() {
                let _ = completion.send(job.request_id);
            }
        }
    });
    let nonces = Arc::new(Mutex::new(NonceWindow::new()));
    let inflight = Arc::new(AtomicUsize::new(0));
    let activation = Arc::clone(&app.activation);
    std::thread::Builder::new()
        .name("writer-link".into())
        .spawn(move || accept_loop(listener, key, tx, nonces, inflight, activation, results))
        .map_err(|_| anyhow::anyhow!("control bind is not private"))?;
    Ok(Some(bound))
}

async fn authorize_write(worker: &BotState, job: &Job) -> Result<(), &'static str> {
    worker
        .authorize_control_actor(&job.op, job.actor_user_id)
        .await?;
    if let db::ControlOp::SetSystemLogDestination {
        enrollment,
        channel_id: Some(channel_id),
    } = &job.op
    {
        let http = worker
            .control_discord_http()
            .ok_or("Discord channel verification is unavailable.")?;
        let guild = u64::try_from(enrollment.guild_id)
            .ok()
            .filter(|id| *id > 0)
            .ok_or("Invalid Discord server ID.")?;
        let channel = u64::try_from(*channel_id)
            .ok()
            .filter(|id| *id > 0)
            .ok_or("Invalid Discord channel ID.")?;
        let validation = tokio::time::timeout(
            Duration::from_secs(3),
            crate::discord::validate_system_log_channel(
                &http,
                serenity::model::id::GuildId::new(guild),
                serenity::model::id::ChannelId::new(channel),
            ),
        )
        .await;
        match validation {
            Ok(Ok(())) => {}
            Ok(Err(message)) => return Err(message),
            Err(_) => return Err("Discord channel verification timed out."),
        }
        // The live check can cross a role or lease change. Keep the apply
        // fences, and recheck that this signer still has system admin access.
        worker
            .authorize_control_actor(&job.op, job.actor_user_id)
            .await?;
    }
    Ok(())
}

/// `Some` means authorization or Discord validation failed and apply must not run.
fn reject_unauthorized_control(decision: Result<(), &'static str>) -> Option<ControlReply> {
    match decision {
        Err(message) => Some(ControlReply::Failed {
            code: None,
            message: message.to_owned(),
        }),
        Ok(()) => None,
    }
}

fn accept_loop(
    listener: TcpListener,
    key: Vec<u8>,
    tx: tokio::sync::mpsc::Sender<Job>,
    nonces: Arc<Mutex<NonceWindow>>,
    inflight: Arc<AtomicUsize>,
    activation: Arc<crate::activation::Activation>,
    results: Results,
) {
    loop {
        let Ok((stream, _)) = listener.accept() else {
            break;
        };
        if inflight.load(Ordering::Relaxed) >= 32 {
            let _ = reply(stream, &ControlReply::Busy);
            continue;
        }
        inflight.fetch_add(1, Ordering::Relaxed);
        let tx = tx.clone();
        let key = key.clone();
        let nonces = Arc::clone(&nonces);
        let inflight_conn = Arc::clone(&inflight);
        let activation = Arc::clone(&activation);
        let results = Arc::clone(&results);
        if std::thread::Builder::new()
            .name("writer-link-conn".into())
            .stack_size(512 * 1024)
            .spawn(move || {
                handle(stream, &key, &tx, &nonces, &activation, &results);
                inflight_conn.fetch_sub(1, Ordering::Relaxed);
            })
            .is_err()
        {
            inflight.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

fn handle(
    mut stream: std::net::TcpStream,
    key: &[u8],
    tx: &tokio::sync::mpsc::Sender<Job>,
    nonces: &Mutex<NonceWindow>,
    activation: &Arc<crate::activation::Activation>,
    results: &Results,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let body = match control::read_frame(&mut stream) {
        Ok(body) => body,
        Err(_) => return,
    };
    let (op, actor_user_id, expires_ms, request_id) = match control::open_frame(key, &body, nonces)
    {
        Ok(opened) => opened,
        Err(error) => {
            let _ = reply(
                stream,
                &ControlReply::Failed {
                    code: None,
                    message: control::public_error(&error),
                },
            );
            return;
        }
    };
    if matches!(op, db::ControlOp::ServerEnrollmentRemovalSupport) {
        let available = activation.may_record() && !activation.recovery_in_progress();
        let _ = reply(
            stream,
            &ControlReply::Unchanged {
                body: available.into(),
            },
        );
        return;
    }
    if matches!(op, db::ControlOp::LookupResult) {
        let done = lookup_reply(results, &request_id, actor_user_id);
        let _ = reply(stream, &done);
        return;
    }
    if activation.recovery_in_progress() {
        let _ = reply(
            stream,
            &ControlReply::Failed {
                code: None,
                message: control::RECOVERY_IN_PROGRESS.into(),
            },
        );
        return;
    }
    {
        let mut guard = results.lock();
        // Preserve mutation replay lookup before eviction. Lookup-only requests
        // evict first, and never reserve or enqueue missing work.
        let cached = lookup_cached(&guard, &request_id, actor_user_id);
        match cached {
            RequestLookup::Ready(done) => {
                drop(guard);
                let _ = reply(stream, &done);
                return;
            }
            RequestLookup::Pending => {
                drop(guard);
                let _ = reply(stream, &ControlReply::StillWaiting);
                return;
            }
            RequestLookup::Foreign => {
                drop(guard);
                let _ = reply(
                    stream,
                    &ControlReply::Failed {
                        code: None,
                        message: control::OUTCOME_UNKNOWN.into(),
                    },
                );
                return;
            }
            RequestLookup::Unknown => evict_and_insert(
                &mut guard,
                request_id.clone(),
                actor_user_id,
                ReplyState::Pending,
                Instant::now(),
            ),
        }
    }
    let _hold = if crate::backup_control::is_backup_control_op(&op) {
        if !activation.has_writer_authority() {
            forget(results, &request_id);
            let _ = reply(stream, &not_the_writer());
            return;
        }
        None
    } else {
        let Some(hold) = activation.hold_control() else {
            forget(results, &request_id);
            let _ = reply(stream, &not_the_writer());
            return;
        };
        Some(hold)
    };
    let (send, recv) = std::sync::mpsc::channel();
    if tx
        .try_send(Job {
            request_id: request_id.clone(),
            op,
            actor_user_id,
            expires_ms,
            reply: send,
        })
        .is_err()
    {
        forget(results, &request_id);
        let _ = reply(stream, &ControlReply::Busy);
        return;
    }
    let done = match recv.recv_timeout(Duration::from_secs(30)) {
        Ok(done) => done,
        Err(_) => ControlReply::StillWaiting,
    };
    let _ = reply(stream, &done);
}

fn reply(mut stream: std::net::TcpStream, done: &ControlReply) -> anyhow::Result<()> {
    control::write_frame(&mut stream, done)?;
    stream.flush().ok();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejected_actor_is_not_applied() {
        let mut applied = false;
        let reply = match reject_unauthorized_control(Err("actor is not allowed")) {
            Some(reply) => reply,
            None => {
                applied = true;
                ControlReply::Saved {
                    body: serde_json::Value::Null,
                }
            }
        };
        assert!(!applied);
        assert!(
            matches!(reply, ControlReply::Failed { message, .. } if message == "actor is not allowed")
        );
        let mut applied = false;
        let reply = match reject_unauthorized_control(Ok(())) {
            Some(reply) => reply,
            None => {
                applied = true;
                ControlReply::Saved {
                    body: serde_json::Value::Null,
                }
            }
        };
        assert!(applied);
        assert!(matches!(reply, ControlReply::Saved { .. }));
    }

    #[tokio::test(start_paused = true)]
    async fn old_ready_result_is_evicted_and_a_pending_entry_is_kept() {
        let results = Arc::new(Mutex::new(HashMap::new()));
        let now = tokio::time::Instant::now().into_std();
        {
            let mut guard = results.lock();
            guard.insert(
                "old-ready".into(),
                StoredReply {
                    at: now
                        .checked_sub(result_ttl() + Duration::from_secs(1))
                        .unwrap_or(now),
                    actor_user_id: 1,
                    state: ReplyState::Ready(ControlReply::Saved {
                        body: serde_json::Value::Null,
                    }),
                },
            );
            guard.insert(
                "pending".into(),
                StoredReply {
                    at: now,
                    actor_user_id: 1,
                    state: ReplyState::Pending,
                },
            );
        }
        remember(
            &results,
            "new",
            &ControlReply::Unchanged {
                body: serde_json::Value::Null,
            },
            || now,
        );
        let guard = results.lock();
        assert!(
            !guard.contains_key("old-ready"),
            "a finished result older than two frame lifetimes is evicted"
        );
        assert!(matches!(
            guard.get("pending").map(|entry| &entry.state),
            Some(ReplyState::Pending)
        ));
        assert!(matches!(
            guard.get("new").map(|entry| &entry.state),
            Some(ReplyState::Ready(_))
        ));
        drop(guard);

        let mut guard = results.lock();
        guard.clear();
        for index in 0..RESULT_CAP - 1 {
            guard.insert(
                format!("pending-{index}"),
                StoredReply {
                    at: now,
                    actor_user_id: 1,
                    state: ReplyState::Pending,
                },
            );
        }
        guard.insert(
            "oldest-ready".into(),
            StoredReply {
                at: now.checked_sub(Duration::from_secs(5)).unwrap_or(now),
                actor_user_id: 1,
                state: ReplyState::Ready(ControlReply::Waiting),
            },
        );
        evict_and_insert(
            &mut guard,
            "newest-ready".into(),
            1,
            ReplyState::Ready(ControlReply::Busy),
            now,
        );
        assert_eq!(guard.len(), RESULT_CAP);
        assert!(!guard.contains_key("oldest-ready"));
        assert!(guard.contains_key("newest-ready"));
        assert_eq!(
            guard
                .values()
                .filter(|entry| matches!(entry.state, ReplyState::Pending))
                .count(),
            RESULT_CAP - 1
        );
    }

    use crate::config::BotProcessConfig;
    use crate::state::{BotState, ControlMemberFetch};
    use serenity::all::{Cache, Guild, GuildCreateEvent, Member, Permissions, Role};
    use serenity::model::id::{GuildId, RoleId, UserId};
    use std::io::{ErrorKind, Write};
    use std::net::TcpStream;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    fn scope(enrollment: &db::GuildEnrollment) -> db::ScopeWire {
        db::ScopeWire {
            global: false,
            guild_id: enrollment.guild_id,
            enrollment_id: enrollment.id.clone(),
            joined_at_ns: enrollment.joined_at_ns,
        }
    }

    fn patch(enrollment: &db::GuildEnrollment, prefix: &str) -> db::ControlOp {
        db::ControlOp::PatchSettings {
            scope: scope(enrollment),
            prefix: db::FieldPatch::Set(prefix.into()),
            bot_name: db::FieldPatch::Absent,
            reconcile: false,
        }
    }

    async fn writer_bot() -> (Arc<BotState>, std::path::PathBuf) {
        writer_bot_with_owner(0).await
    }

    async fn writer_bot_with_owner(owner: u64) -> (Arc<BotState>, std::path::PathBuf) {
        let path =
            std::env::temp_dir().join(format!("control_actor_{:032x}.db", rand::random::<u128>()));
        let database = db::Db::open(&path, 2).unwrap();
        let mut cfg = BotProcessConfig::default();
        cfg.bot.owner_id = owner;
        cfg.bot.control_bind = "127.0.0.1:0".into();
        cfg.bot.control_secret = jmodguard::config::ControlSecret::new("x".repeat(32));
        let bot = BotState::new(cfg, database).unwrap();
        bot.activation.mark_lock_held(true);
        assert!(
            db::claim_active_bot(
                &bot.db,
                bot.activation.instance(),
                control::now_ms(),
                Arc::new(AtomicBool::new(false)),
            )
            .await
            .unwrap()
        );
        (bot, path)
    }

    fn cleanup(path: &std::path::Path) {
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
        crate::tenant::remove_sidecars(path);
    }

    fn submit(addr: std::net::SocketAddr, frame: Vec<u8>) -> ControlReply {
        let mut stream = TcpStream::connect(addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(8)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(8)))
            .unwrap();
        stream.write_all(&frame).unwrap();
        let body = control::read_frame(&mut stream).unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    async fn submit_during_moderation(
        bot: &Arc<BotState>,
        frame: Vec<u8>,
        wall_time_ms: Option<Arc<std::sync::atomic::AtomicI64>>,
    ) -> tokio::task::JoinHandle<ControlReply> {
        let (waiting, admitted) = tokio::sync::oneshot::channel();
        let bound = spawn_listener(
            Arc::clone(bot),
            ListenerTestHooks {
                waiting_for_moderation: Some(waiting),
                wall_time_ms,
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
        let mut pending = tokio::task::spawn_blocking(move || submit(bound, frame));
        tokio::select! {
            signal = admitted => signal.expect("worker dropped the moderation wait signal"),
            reply = &mut pending => panic!("submission ended before the moderation hold: {reply:?}"),
        }
        pending
    }

    fn key() -> Vec<u8> {
        control::load_writer_key(&"x".repeat(32)).unwrap()
    }

    fn seal(op: &db::ControlOp, actor: i64) -> Vec<u8> {
        control::seal_with_expiry(&key(), op, actor, control::now_ms().saturating_add(60_000))
            .unwrap()
    }

    fn seal_request(op: &db::ControlOp, actor: i64, request_id: &str) -> Vec<u8> {
        control::seal_with_request(
            &key(),
            op,
            actor,
            control::now_ms().saturating_add(60_000),
            request_id,
        )
        .unwrap()
    }

    fn failure_message(reply: &ControlReply) -> &str {
        match reply {
            ControlReply::Failed { message, .. } => message,
            other => panic!("expected a failure reply, got {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn system_admin_writer_authority_is_scoped_and_rechecked_after_removal() {
        let owner = 99;
        let approver = 7;
        let delegate = 8;
        let (bot, path) = writer_bot_with_owner(owner as u64).await;
        allow_actor(&bot);
        let bound = spawn(Arc::clone(&bot)).unwrap().unwrap();
        let request = |actor, op| submit(bound, seal(&op, actor));
        let grant_server = db::ControlOp::GrantServerAdmin { user_id: delegate };
        let grant_approver = db::ControlOp::GrantSystemAdmin { user_id: approver };
        assert_eq!(
            failure_message(&request(approver, grant_server.clone())),
            "enrollment approval authority is required"
        );
        assert!(matches!(
            request(owner, grant_approver.clone()),
            ControlReply::Saved { .. }
        ));
        assert_eq!(
            failure_message(&request(approver, grant_approver)),
            "owner is required"
        );
        assert!(matches!(
            request(approver, grant_server),
            ControlReply::Saved { .. }
        ));
        let (grant, _) = db::server_admin_enrollments(&bot.db, delegate)
            .await
            .unwrap();
        let guild_id = 10;
        db::request_server_enrollment(
            &bot.db,
            delegate,
            grant.grant_id.clone(),
            guild_id,
            "Pending guild".into(),
        )
        .await
        .unwrap();
        let pending = db::pending_server_enrollments(&bot.db).await.unwrap();
        let approve = db::ControlOp::ApproveServerEnrollment {
            guild_id,
            request_id: pending[0].request_id.clone(),
        };
        assert!(matches!(
            request(approver, approve.clone()),
            ControlReply::Saved { .. }
        ));
        assert!(
            db::pending_server_enrollments(&bot.db)
                .await
                .unwrap()
                .is_empty()
        );
        for op in [
            db::ControlOp::RevokeServerAdmin {
                user_id: delegate,
                grant_id: grant.grant_id.clone(),
            },
            db::ControlOp::SetServerAdminLimit {
                user_id: delegate,
                grant_id: grant.grant_id.clone(),
                server_limit: 0,
            },
            db::ControlOp::RevokeServerAdminGuild {
                user_id: delegate,
                grant_id: grant.grant_id,
                guild_id,
                request_id: pending[0].request_id.clone(),
            },
        ] {
            assert_eq!(failure_message(&request(approver, op)), "owner is required");
        }
        let grant_id = db::list_system_admins(&bot.db)
            .await
            .unwrap()
            .remove(0)
            .grant_id;
        let revoke = db::ControlOp::RevokeSystemAdmin {
            user_id: approver,
            grant_id,
        };
        assert_eq!(
            failure_message(&request(approver, revoke.clone())),
            "owner is required"
        );
        assert!(matches!(request(owner, revoke), ControlReply::Saved { .. }));
        assert_eq!(
            failure_message(&request(approver, approve)),
            "enrollment approval authority is required"
        );
        assert_eq!(
            failure_message(&request(
                approver,
                db::ControlOp::GrantServerAdmin { user_id: 10 }
            )),
            "enrollment approval authority is required"
        );
        assert!(!db::has_system_admin_grant(&bot.db, approver).await.unwrap());
        assert_eq!(db::list_server_admins(&bot.db).await.unwrap().len(), 1);
        drop(bot);
        cleanup(&path);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn system_log_writer_requires_current_platform_authority_and_a_channel_in_the_guild() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let (bot, path) = writer_bot_with_owner(99).await;
        allow_actor(&bot);
        let enrollment = db::enroll_test_dashboard_guild(&bot.db, 10, 100)
            .await
            .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&requests);
        let server = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                let route = line.split_whitespace().nth(1).unwrap();
                use serde_json::json;
                let user = json!({"id": "8", "username": "jmodguard", "bot": true});
                let role = |id, name, permissions| {
                    json!({
                        "id": id, "name": name, "permissions": permissions,
                        "color": 0, "colors": {"primary_color": 0},
                        "position": 0, "hoist": false, "managed": false
                    })
                };
                let channel = |id, guild, kind, overwrites| {
                    json!({
                        "id": id, "guild_id": guild, "type": kind,
                        "name": "notice", "permission_overwrites": overwrites
                    })
                };
                let deny_member =
                    |bits| json!([{"id": "8", "type": 1, "allow": "0", "deny": bits}]);
                let body = match route {
                    "/api/v10/users/@me" => user,
                    "/api/v10/guilds/10/members/8" => json!({
                        "user": user, "roles": ["11"], "deaf": false, "mute": false, "flags": 0
                    }),
                    "/api/v10/guilds/10" => json!({
                        "id": "10", "name": "fixture", "owner_id": "9",
                        "verification_level": 0, "default_message_notifications": 0,
                        "explicit_content_filter": 0, "emojis": [], "features": [],
                        "mfa_level": 0, "system_channel_flags": 0, "premium_tier": 0,
                        "preferred_locale": "en-US", "nsfw_level": 0, "stickers": [],
                        "premium_progress_bar_enabled": false,
                        "roles": [role("10", "@everyone", "19456"), role("11", "bot", "0")]
                    }),
                    // A role overwrite restores Send Messages denied by @everyone.
                    "/api/v10/channels/456" => channel(
                        "456",
                        "10",
                        0,
                        json!([
                            {"id": "10", "type": 0, "allow": "0", "deny": "2048"},
                            {"id": "11", "type": 0, "allow": "2048", "deny": "0"}
                        ]),
                    ),
                    "/api/v10/channels/457" => channel("457", "20", 0, json!([])),
                    "/api/v10/channels/458" => channel("458", "10", 4, json!([])),
                    "/api/v10/channels/459" => channel("459", "10", 11, json!([])),
                    "/api/v10/channels/460" => channel("460", "10", 0, deny_member("2048")),
                    "/api/v10/channels/461" => channel("461", "10", 0, deny_member("16384")),
                    "/api/v10/channels/462" => channel("462", "10", 0, deny_member("1024")),
                    "/api/v10/channels/463" => channel("463", "10", 5, json!([])),
                    _ => panic!("unexpected Discord request {line:?}"),
                }
                .to_string();
                loop {
                    line.clear();
                    stream.read_line(&mut line).await.unwrap();
                    if line == "\r\n" || line.is_empty() {
                        break;
                    }
                }
                seen.fetch_add(1, Ordering::SeqCst);
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream
                    .get_mut()
                    .write_all(response.as_bytes())
                    .await
                    .unwrap();
            }
        });
        let http = Arc::new(
            serenity::http::HttpBuilder::new("fixture")
                .proxy(format!("http://{address}"))
                .ratelimiter_disabled(true)
                .build(),
        );
        bot.install_http_member_lookup(http);
        let bound = spawn(Arc::clone(&bot)).unwrap().unwrap();
        let request = |actor, op| submit(bound, seal(&op, actor));
        let change = |channel_id| db::ControlOp::SetSystemLogDestination {
            enrollment: enrollment.clone(),
            channel_id,
        };
        assert!(matches!(
            request(7, change(Some(456))),
            ControlReply::Failed { .. }
        ));
        assert_eq!(requests.load(Ordering::SeqCst), 0);
        assert!(matches!(
            request(99, db::ControlOp::GrantSystemAdmin { user_id: 7 }),
            ControlReply::Saved { .. }
        ));

        assert!(matches!(
            request(7, change(Some(456))),
            ControlReply::Saved { .. }
        ));
        assert_eq!(requests.load(Ordering::SeqCst), 4);
        for invalid in [457, 458, 459] {
            assert_eq!(
                failure_message(&request(7, change(Some(invalid)))),
                "Use a text or announcement channel in the selected server."
            );
        }
        for denied in [460, 461, 462] {
            assert_eq!(
                failure_message(&request(7, change(Some(denied)))),
                "The bot needs View Channel, Send Messages, and Embed Links in the selected channel."
            );
        }
        assert_eq!(
            db::approved_system_log_destination(&bot.db, 10)
                .await
                .unwrap()
                .unwrap()
                .channel_id,
            456,
            "an invalid replacement must preserve the saved destination"
        );
        assert!(matches!(
            request(7, change(Some(463))),
            ControlReply::Saved { .. }
        ));

        let grant_id = db::list_system_admins(&bot.db)
            .await
            .unwrap()
            .remove(0)
            .grant_id;
        assert!(matches!(
            request(
                99,
                db::ControlOp::RevokeSystemAdmin {
                    user_id: 7,
                    grant_id
                }
            ),
            ControlReply::Saved { .. }
        ));
        assert!(matches!(
            request(7, change(None)),
            ControlReply::Failed { .. }
        ));
        assert!(
            db::approved_system_log_destination(&bot.db, 10)
                .await
                .unwrap()
                .is_some()
        );
        assert!(matches!(
            request(99, change(None)),
            ControlReply::Saved { .. }
        ));
        assert!(
            db::approved_system_log_destination(&bot.db, 10)
                .await
                .unwrap()
                .is_none()
        );
        server.abort();
        drop(bot);
        cleanup(&path);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn enrollment_application_writer_requires_identity_and_review_authority() {
        let owner = 99;
        let approver = 7;
        let applicant = 8;
        let guild_id = 10;
        let (bot, path) = writer_bot_with_owner(owner as u64).await;
        allow_actor(&bot);
        let bound = spawn(Arc::clone(&bot)).unwrap().unwrap();
        let request = |actor, op| submit(bound, seal(&op, actor));
        let apply = db::ControlOp::ApplyForServerEnrollment {
            user_id: applicant,
            guild_id,
            guild_name: "New server".into(),
        };
        assert_eq!(
            failure_message(&request(approver, apply.clone())),
            "actor is not allowed"
        );
        assert!(matches!(
            request(applicant, apply),
            ControlReply::Saved { .. }
        ));

        let queue = db::server_enrollment_review_queue(&bot.db).await.unwrap();
        let admin_request = db::ControlOp::ApproveServerAdminRequest {
            user_id: applicant,
            request_id: queue.admin_requests[0].request_id.clone(),
        };
        assert_eq!(
            failure_message(&request(approver, admin_request.clone())),
            "enrollment approval authority is required"
        );
        let grant = db::ControlOp::GrantSystemAdmin { user_id: approver };
        assert!(matches!(request(owner, grant), ControlReply::Saved { .. }));

        let guild_request = queue.requests[0].request_id.clone();
        let approve = db::ControlOp::ApproveServerEnrollment {
            guild_id,
            request_id: guild_request.clone(),
        };
        assert!(matches!(
            request(approver, approve),
            ControlReply::Failed { code: Some(code), .. } if code == "server_admin_approval_required"
        ));
        assert!(matches!(
            request(approver, admin_request),
            ControlReply::Saved { .. }
        ));
        let deny = db::ControlOp::DenyServerEnrollment {
            guild_id,
            request_id: guild_request,
        };
        assert_eq!(
            failure_message(&request(applicant, deny.clone())),
            "enrollment approval authority is required"
        );
        assert!(matches!(
            request(approver, deny),
            ControlReply::Saved { .. }
        ));
        let audit = db::query_events(
            &bot.db,
            guild_id,
            Some("server_enrollment_denied"),
            None,
            10,
        )
        .await
        .unwrap();
        assert_eq!(audit.len(), 1);
        assert_eq!(audit[0].user_id, Some(applicant));
        assert_eq!(audit[0].actor_id, Some(approver));
        drop(bot);
        cleanup(&path);
    }

    fn remember_guild(cache: &Cache, guild_id: u64, member: Option<Member>) {
        remember_guild_with_permissions(cache, guild_id, member, Permissions::MANAGE_GUILD);
    }

    fn remember_guild_with_permissions(
        cache: &Cache,
        guild_id: u64,
        member: Option<Member>,
        permissions: Permissions,
    ) {
        let mut guild = Guild::default();
        guild.id = GuildId::new(guild_id);
        guild.owner_id = UserId::new(1);
        let mut role = Role::default();
        role.id = RoleId::new(20);
        role.guild_id = guild.id;
        role.permissions = permissions;
        guild.roles.insert(role.id, role);
        if let Some(member) = member {
            guild.members.insert(member.user.id, member);
        }
        let mut event: GuildCreateEvent =
            serde_json::from_value(serde_json::to_value(guild).unwrap()).unwrap();
        cache.update(&mut event);
    }

    fn remember_settings_role(cache: &Cache, guild_id: u64) {
        let mut role = Role::default();
        role.id = RoleId::new(30);
        role.guild_id = GuildId::new(guild_id);
        let mut event: serenity::all::GuildRoleCreateEvent =
            serde_json::from_value(serde_json::json!({
                "guild_id": guild_id,
                "role": role,
            }))
            .unwrap();
        cache.update(&mut event);
    }

    fn actor_member(guild_id: u64, allowed: bool) -> Member {
        let mut member = Member::default();
        member.user.id = UserId::new(7);
        member.guild_id = GuildId::new(guild_id);
        if allowed {
            member.roles = vec![RoleId::new(20)];
        }
        member
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn cached_admin_is_allowed_without_a_member_lookup() {
        let (bot, path) = writer_bot().await;
        let enrollment = db::enroll_test_dashboard_guild(&bot.db, 10, 100)
            .await
            .unwrap();
        let cache = Arc::new(Cache::new());
        remember_guild(&cache, 10, Some(actor_member(10, true)));
        bot.install_discord_cache(cache);
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        bot.install_member_lookup(move |_, _| {
            seen.fetch_add(1, Ordering::SeqCst);
            async { ControlMemberFetch::Unavailable }
        });
        let bound = spawn(Arc::clone(&bot)).unwrap().unwrap();
        let reply = submit(bound, seal(&patch(&enrollment, "!saved"), 7));
        assert!(matches!(reply, ControlReply::Saved { .. }), "{reply:?}");
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            db::get_settings(&bot.db, 10).await.unwrap().prefix,
            "!saved"
        );
        drop(bot);
        cleanup(&path);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn ban_members_can_edit_ban_reason_but_cannot_edit_guild_settings() {
        let (bot, path) = writer_bot().await;
        let enrollment = db::enroll_test_dashboard_guild(&bot.db, 10, 100)
            .await
            .unwrap();
        let cache = Arc::new(Cache::new());
        remember_guild_with_permissions(
            &cache,
            10,
            Some(actor_member(10, true)),
            Permissions::BAN_MEMBERS,
        );
        bot.install_discord_cache(cache);
        let bound = spawn(Arc::clone(&bot)).unwrap().unwrap();

        let original_prefix = db::get_settings(&bot.db, 10).await.unwrap().prefix;
        let reply = submit(bound, seal(&patch(&enrollment, "!denied"), 7));
        assert_eq!(failure_message(&reply), "actor is not allowed");
        assert_eq!(
            db::get_settings(&bot.db, 10).await.unwrap().prefix,
            original_prefix
        );

        db::record_ban(&bot.db, 10, 91, Some(7), "original reason")
            .await
            .unwrap();
        let bans = db::list_enrolled_bans(&bot.db, enrollment.clone(), 10)
            .await
            .unwrap();
        let op = db::ControlOp::EditBanReason {
            scope: scope(&enrollment),
            ban_id: bans[0].id,
            actor_id: 7,
            reason: "corrected reason".into(),
        };
        let reply = submit(bound, seal(&op, 7));
        assert!(matches!(reply, ControlReply::Saved { .. }), "{reply:?}");
        let bans = db::list_enrolled_bans(&bot.db, enrollment, 10)
            .await
            .unwrap();
        assert_eq!(bans[0].edited_reason.as_deref(), Some("corrected reason"));
        assert_eq!(bans[0].reason_edited_by, Some(7));
        drop(bot);
        cleanup(&path);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn case_delete_roles_require_administrator_for_a_non_owner() {
        let (bot, path) = writer_bot().await;
        let enrollment = db::enroll_test_dashboard_guild(&bot.db, 10, 100)
            .await
            .unwrap();
        bot.tenant
            .activate(enrollment.clone())
            .await
            .unwrap()
            .unwrap();
        let cache = Arc::new(Cache::new());
        remember_guild(&cache, 10, Some(actor_member(10, true)));
        bot.install_discord_cache(Arc::clone(&cache));
        let bound = spawn(Arc::clone(&bot)).unwrap().unwrap();

        let (store, live) = bot.tenant.live(enrollment.clone()).await.unwrap();
        let before = store.tenant_settings(live.clone()).await.unwrap();
        let op = db::ControlOp::SetCaseDeleteRoles {
            scope: scope(&enrollment),
            revision: before.revision.clone(),
            roles: vec![30],
        };
        let reply = submit(bound, seal(&op, 7));
        assert_eq!(failure_message(&reply), "actor is not allowed");
        assert_eq!(store.tenant_settings(live.clone()).await.unwrap(), before);

        // Serenity expands Administrator to include Manage Guild. Try the
        // same change again with Administrator to distinguish the two gates.
        remember_guild_with_permissions(
            &cache,
            10,
            Some(actor_member(10, true)),
            Permissions::ADMINISTRATOR,
        );

        let reply = submit(bound, seal(&patch(&enrollment, "!admin"), 7));
        assert!(matches!(reply, ControlReply::Saved { .. }), "{reply:?}");
        assert_eq!(
            db::get_settings(&bot.db, 10).await.unwrap().prefix,
            "!admin"
        );

        let reply = submit(bound, seal(&op, 7));
        assert!(matches!(reply, ControlReply::Saved { .. }), "{reply:?}");
        assert_eq!(
            store.tenant_settings(live).await.unwrap().case_delete_roles,
            vec![30]
        );
        drop(bot);
        cleanup(&path);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn case_removal_and_evidence_cleanup_need_administrator_not_a_settings_role() {
        use db::guild_data::{
            AccessLevel, AccessRole, CaseAction, CaseData, CaseEvidence, CaseLimits, CaseOutcome,
            CaseSource, RecordCase,
        };
        let (bot, path) = writer_bot().await;
        let enrollment = db::enroll_test_dashboard_guild(&bot.db, 10, 100)
            .await
            .unwrap();
        bot.tenant
            .activate(enrollment.clone())
            .await
            .unwrap()
            .unwrap();
        let recorded = bot
            .tenant
            .record_selected_case(
                enrollment.clone(),
                CaseData {
                    redacted: Default::default(),
                    ban_attempt_tag: None,
                    source: CaseSource::Application {
                        operation_id: db::guild_data::CaseId::new(),
                    },
                    action: CaseAction::Warning,
                    outcome: CaseOutcome::Succeeded,
                    subject_id: 55,
                    actor_id: Some(7),
                    occurred_at_ms: 1,
                    reason: Some("kept".into()),
                    evidence: CaseEvidence::Unavailable,
                },
            )
            .await
            .unwrap();
        let Some(RecordCase::Created(case_id)) = recorded else {
            panic!("expected a new case, got {recorded:?}");
        };
        let (store, live) = bot.tenant.live(enrollment.clone()).await.unwrap();
        let revision = store.tenant_settings(live.clone()).await.unwrap().revision;
        store
            .set_access_roles(
                live.clone(),
                &revision,
                vec![AccessRole {
                    role_id: 30,
                    level: AccessLevel::Settings,
                }],
            )
            .await
            .unwrap();
        let case_is_live = || {
            let store = store.clone();
            let live = live.clone();
            let case_id = case_id.clone();
            async move {
                store
                    .case(live, case_id, CaseLimits::default())
                    .await
                    .unwrap()
                    .is_some()
            }
        };
        let remove = db::ControlOp::RemoveCase {
            scope: scope(&enrollment),
            case_id: case_id.as_str().to_owned(),
        };
        let clean = db::ControlOp::CleanupEvidence {
            scope: scope(&enrollment),
        };

        // Only a role mapped to settings: configuration edits pass, case work does not.
        let mut member = actor_member(10, false);
        member.roles = vec![RoleId::new(30)];
        let cache = Arc::new(Cache::new());
        remember_guild(&cache, 10, Some(member));
        bot.install_discord_cache(Arc::clone(&cache));
        let bound = spawn(Arc::clone(&bot)).unwrap().unwrap();
        let refuses_case_work = || {
            for op in [&remove, &clean] {
                let reply = submit(bound, seal(op, 7));
                assert!(
                    matches!(&reply, ControlReply::Failed { message, .. } if message == "actor is not allowed"),
                    "{op:?}: {reply:?}"
                );
            }
        };
        let reply = submit(bound, seal(&patch(&enrollment, "!settings"), 7));
        assert!(matches!(reply, ControlReply::Saved { .. }), "{reply:?}");
        refuses_case_work();
        assert!(case_is_live().await);

        // Manage Server passes its own gate but not the administrator one.
        remember_guild(&cache, 10, Some(actor_member(10, true)));
        let reply = submit(bound, seal(&patch(&enrollment, "!manage"), 7));
        assert!(matches!(reply, ControlReply::Saved { .. }), "{reply:?}");
        refuses_case_work();
        assert!(case_is_live().await);

        remember_guild_with_permissions(
            &cache,
            10,
            Some(actor_member(10, true)),
            Permissions::ADMINISTRATOR,
        );
        let reply = submit(bound, seal(&remove, 7));
        assert!(
            matches!(&reply, ControlReply::Saved { body } if body["removed"] == true),
            "{reply:?}"
        );
        assert!(!case_is_live().await);
        let reply = submit(bound, seal(&clean, 7));
        assert!(matches!(reply, ControlReply::Saved { .. }), "{reply:?}");
        drop(bot);
        cleanup(&path);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn uncached_admin_found_by_lookup_is_allowed() {
        let (bot, path) = writer_bot().await;
        let enrollment = db::enroll_test_dashboard_guild(&bot.db, 10, 100)
            .await
            .unwrap();
        let cache = Arc::new(Cache::new());
        remember_guild(&cache, 10, None);
        bot.install_discord_cache(cache);
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        bot.install_member_lookup(move |guild, user| {
            seen.fetch_add(1, Ordering::SeqCst);
            async move {
                assert_eq!((guild, user), (10, 7));
                ControlMemberFetch::Found(Box::new(actor_member(guild, true)))
            }
        });
        let bound = spawn(Arc::clone(&bot)).unwrap().unwrap();
        let reply = submit(bound, seal(&patch(&enrollment, "!saved"), 7));
        assert!(matches!(reply, ControlReply::Saved { .. }), "{reply:?}");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            db::get_settings(&bot.db, 10).await.unwrap().prefix,
            "!saved"
        );
        drop(bot);
        cleanup(&path);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn uncached_settings_actor_uses_fresh_member_get() {
        use db::guild_data::{AccessLevel, AccessRole};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let (bot, path) = writer_bot().await;
        let enrollment = db::enroll_test_dashboard_guild(&bot.db, 10, 100)
            .await
            .unwrap();
        bot.tenant
            .activate(enrollment.clone())
            .await
            .unwrap()
            .unwrap();
        let cache = Arc::new(Cache::new());
        remember_guild(&cache, 10, None);
        remember_settings_role(&cache, 10);
        bot.install_discord_cache(cache);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        let member_leaves = Arc::new(AtomicBool::new(false));
        let departure = Arc::clone(&member_leaves);
        let discord = tokio::spawn(async move {
            let mut member = actor_member(10, false);
            member.roles = vec![RoleId::new(30)];
            let member_body = serde_json::to_string(&member).unwrap();
            while let Ok((stream, _)) = listener.accept().await {
                let mut stream = BufReader::new(stream);
                let mut lines = (&mut stream).lines();
                assert_eq!(
                    lines.next_line().await.unwrap().as_deref(),
                    Some("GET /api/v10/guilds/10/members/7 HTTP/1.1")
                );
                while let Some(header) = lines.next_line().await.unwrap() {
                    if header.is_empty() {
                        break;
                    }
                }
                let attempt = seen.fetch_add(1, Ordering::SeqCst);
                let (status, body) = if departure.load(Ordering::SeqCst) && attempt > 0 {
                    (
                        "404 Not Found",
                        r#"{"code":10007,"message":"Unknown Member"}"#,
                    )
                } else {
                    ("200 OK", member_body.as_str())
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream
                    .get_mut()
                    .write_all(response.as_bytes())
                    .await
                    .unwrap();
            }
        });
        let http = serenity::http::HttpBuilder::new("fixture")
            .proxy(format!("http://{address}"))
            .ratelimiter_disabled(true)
            .build();
        bot.install_http_member_lookup(Arc::new(http));
        let bound = spawn(Arc::clone(&bot)).unwrap().unwrap();

        let reply = submit(bound, seal(&patch(&enrollment, "!unmapped"), 7));
        assert_eq!(failure_message(&reply), "actor is not allowed");
        assert_ne!(
            db::get_settings(&bot.db, 10).await.unwrap().prefix,
            "!unmapped"
        );
        let unmapped_calls = calls.swap(0, Ordering::SeqCst);

        let (store, scope) = bot.tenant.live(enrollment.clone()).await.unwrap();
        let revision = store.tenant_settings(scope.clone()).await.unwrap().revision;
        store
            .set_access_roles(
                scope,
                &revision,
                vec![AccessRole {
                    role_id: 30,
                    level: AccessLevel::Settings,
                }],
            )
            .await
            .unwrap();
        let reply = submit(bound, seal(&patch(&enrollment, "!mapped"), 7));
        assert!(matches!(reply, ControlReply::Saved { .. }), "{reply:?}");
        assert_eq!(
            db::get_settings(&bot.db, 10).await.unwrap().prefix,
            "!mapped"
        );
        let mapped_calls = calls.swap(0, Ordering::SeqCst);

        member_leaves.store(true, Ordering::SeqCst);
        let reply = submit(bound, seal(&patch(&enrollment, "!departed"), 7));
        let prefix_after_departure = db::get_settings(&bot.db, 10).await.unwrap().prefix;
        let departed_calls = calls.load(Ordering::SeqCst);

        discord.abort();
        let _ = discord.await;
        drop(bot);
        cleanup(&path);
        assert_eq!(failure_message(&reply), "actor is not allowed");
        assert_eq!(prefix_after_departure, "!mapped");
        assert_eq!((unmapped_calls, mapped_calls, departed_calls), (2, 2, 2));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn uncached_settings_actor_prefers_newer_gateway_observations() {
        use db::guild_data::{AccessLevel, AccessRole};

        let (bot, path) = writer_bot().await;
        let enrollment = db::enroll_test_dashboard_guild(&bot.db, 10, 100)
            .await
            .unwrap();
        bot.tenant
            .activate(enrollment.clone())
            .await
            .unwrap()
            .unwrap();
        let (store, scope) = bot.tenant.live(enrollment.clone()).await.unwrap();
        let revision = store.tenant_settings(scope.clone()).await.unwrap().revision;
        store
            .set_access_roles(
                scope,
                &revision,
                vec![AccessRole {
                    role_id: 30,
                    level: AccessLevel::Settings,
                }],
            )
            .await
            .unwrap();
        let cache = Arc::new(Cache::new());
        remember_guild(&cache, 10, None);
        bot.install_discord_cache(Arc::clone(&cache));
        let bound = spawn(Arc::clone(&bot)).unwrap().unwrap();

        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        bot.install_member_lookup(move |guild, actor| {
            assert_eq!((guild, actor), (10, 7));
            seen.fetch_add(1, Ordering::SeqCst);
            let mut member = actor_member(guild, false);
            remember_guild(&cache, guild, Some(member.clone()));
            member.roles = vec![RoleId::new(30)];
            async move { ControlMemberFetch::Found(Box::new(member)) }
        });
        let reply = submit(bound, seal(&patch(&enrollment, "!role_removed"), 7));
        assert_eq!(failure_message(&reply), "actor is not allowed");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let prefix = db::get_settings(&bot.db, 10).await.unwrap().prefix;
        assert_ne!(prefix, "!role_removed");
        drop(bot);
        cleanup(&path);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn deletion_requests_are_rechecked_for_a_moderator_at_execution() {
        use db::guild_data::{AccessLevel, AccessRole, DeletionOrigin};
        let (bot, path) = writer_bot().await;
        let enrollment = db::enroll_guild(&bot.db, 10, 100).await.unwrap().unwrap();
        bot.tenant
            .activate(enrollment.clone())
            .await
            .unwrap()
            .unwrap();
        let create = |id: char, origin| db::ControlOp::CreateDeletionRequest {
            scope: scope(&enrollment),
            origin,
            request_id: id.to_string().repeat(32),
            // One account per request; an unfinished request per account is unique.
            subject_id: 4242 + i64::from(u32::from(id)),
            actor_id: 7,
            now: 1,
            recorded_at: None,
        };
        let bound = spawn(Arc::clone(&bot)).unwrap().unwrap();

        let kicker = Arc::new(Cache::new());
        remember_guild_with_permissions(
            &kicker,
            10,
            Some(actor_member(10, true)),
            Permissions::KICK_MEMBERS,
        );
        bot.install_discord_cache(Arc::clone(&kicker));
        let reply = submit(bound, seal(&create('e', DeletionOrigin::Guild), 7));
        assert_eq!(
            failure_message(&reply),
            "actor is not allowed to use this enrollment"
        );
        assert_eq!(
            db::enroll_test_dashboard_guild(&bot.db, 10, 100)
                .await
                .unwrap(),
            enrollment
        );

        // A member with no moderation permission and no mapped role is refused.
        let mut member = actor_member(10, false);
        member.roles = vec![RoleId::new(30)];
        let cache = Arc::new(Cache::new());
        remember_guild(&cache, 10, Some(member.clone()));
        bot.install_discord_cache(Arc::clone(&cache));
        let reply = submit(bound, seal(&create('a', DeletionOrigin::Guild), 7));
        assert_eq!(failure_message(&reply), "actor is not allowed");

        // A role mapped to the moderator level is accepted from the bot's own member data.
        let (store, live) = bot.tenant.live(enrollment.clone()).await.unwrap();
        let revision = store.tenant_settings(live.clone()).await.unwrap().revision;
        store
            .set_access_roles(
                live.clone(),
                &revision,
                vec![AccessRole {
                    role_id: 30,
                    level: AccessLevel::Moderator,
                }],
            )
            .await
            .unwrap();
        let reply = submit(bound, seal(&create('b', DeletionOrigin::Guild), 7));
        assert!(matches!(reply, ControlReply::Saved { .. }), "{reply:?}");
        // The same role never reaches the operator's cross-server workflow.
        let reply = submit(bound, seal(&create('c', DeletionOrigin::Operator), 7));
        assert_eq!(failure_message(&reply), "owner is required");

        // Kick Members alone qualifies; the role mapping is not needed.
        let revision = store.tenant_settings(live.clone()).await.unwrap().revision;
        store
            .set_access_roles(live, &revision, Vec::new())
            .await
            .unwrap();
        let reply = submit(bound, seal(&create('d', DeletionOrigin::Guild), 7));
        assert_eq!(failure_message(&reply), "actor is not allowed");
        bot.install_discord_cache(kicker);
        let reply = submit(bound, seal(&create('d', DeletionOrigin::Guild), 7));
        assert!(matches!(reply, ControlReply::Saved { .. }), "{reply:?}");
        drop(bot);
        cleanup(&path);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn settings_access_role_may_edit_configuration_but_not_manage_server_work() {
        use db::guild_data::{AccessLevel, AccessRole};
        let (bot, path) = writer_bot().await;
        let enrollment = db::enroll_test_dashboard_guild(&bot.db, 10, 100)
            .await
            .unwrap();
        bot.tenant
            .activate(enrollment.clone())
            .await
            .unwrap()
            .unwrap();
        let mut member = actor_member(10, false);
        member.roles = vec![RoleId::new(30)];
        let cache = Arc::new(Cache::new());
        remember_guild(&cache, 10, Some(member));
        bot.install_discord_cache(cache);
        let map = |level| {
            let bot = Arc::clone(&bot);
            let enrollment = enrollment.clone();
            async move {
                let (store, scope) = bot.tenant.live(enrollment).await.unwrap();
                let revision = store.tenant_settings(scope.clone()).await.unwrap().revision;
                store
                    .set_access_roles(scope, &revision, vec![AccessRole { role_id: 30, level }])
                    .await
                    .unwrap();
            }
        };
        let bound = spawn(Arc::clone(&bot)).unwrap().unwrap();

        map(AccessLevel::Dashboard).await;
        let reply = submit(bound, seal(&patch(&enrollment, "!dashboard"), 7));
        assert_eq!(failure_message(&reply), "actor is not allowed");

        map(AccessLevel::Settings).await;
        let reply = submit(bound, seal(&patch(&enrollment, "!settings"), 7));
        assert!(matches!(reply, ControlReply::Saved { .. }), "{reply:?}");
        assert_eq!(
            db::get_settings(&bot.db, 10).await.unwrap().prefix,
            "!settings"
        );
        let (store, live) = bot.tenant.live(enrollment.clone()).await.unwrap();
        let revision = store.tenant_settings(live).await.unwrap().revision;
        let mapping = db::ControlOp::SetAccessRoles {
            scope: scope(&enrollment),
            revision,
            roles: Vec::new(),
        };
        let reply = submit(bound, seal(&mapping, 7));
        assert_eq!(failure_message(&reply), "actor is not allowed");
        // Command plans can grant roles, and granted roles widen who can run a
        // command, so command edits stay Manage Server.
        let command: jmodguard::types::CommandDef = serde_json::from_value(serde_json::json!({
            "name": "grant",
            "permission": "mod",
            "grant_roles": ["30"],
            "behavior": {"kind": "plan", "params": {"steps": [{"type": "add_role", "role_id": "20"}]}},
        }))
        .unwrap();
        let grant = db::ControlOp::UpsertCommand {
            request: scope(&enrollment),
            target: scope(&enrollment),
            name: "grant".into(),
            command,
        };
        let reply = submit(bound, seal(&grant, 7));
        assert_eq!(failure_message(&reply), "actor is not allowed");
        let mut ban = jmodguard::defaults::default_commands()
            .into_iter()
            .find(|cmd| cmd.name == "ban")
            .unwrap();
        ban.grant_roles = vec![31];
        db::upsert_command(&bot.db, 10, "ban", &ban).await.unwrap();
        let mut changed = ban.clone();
        changed.grant_roles = vec![30];
        let mut cleared = ban.clone();
        cleared.grant_roles.clear();
        for op in [
            db::ControlOp::UpsertCommand {
                request: scope(&enrollment),
                target: scope(&enrollment),
                name: "ban".into(),
                command: changed,
            },
            db::ControlOp::UpsertCommand {
                request: scope(&enrollment),
                target: scope(&enrollment),
                name: "ban".into(),
                command: cleared,
            },
            db::ControlOp::DeleteCommand {
                request: scope(&enrollment),
                target: scope(&enrollment),
                name: "ban".into(),
            },
        ] {
            let reply = submit(bound, seal(&op, 7));
            assert_eq!(failure_message(&reply), "actor is not allowed", "{op:?}");
        }
        let kept = db::get_command_row(&bot.db, 10, "ban").await.unwrap();
        assert_eq!(kept.map(|cmd| cmd.grant_roles), Some(vec![31]));

        let id = jmodguard::onboarding_trap::RULE_ID;
        let mut staged = db::get_rule(&bot.db, 0, id).await.unwrap().unwrap();
        staged.params["role_id"] = serde_json::json!("20");
        staged.params["remove_role_ids"] = serde_json::json!(["22"]);
        staged.enabled = true;
        db::upsert_rule(&bot.db, 10, id, &staged).await.unwrap();
        let version = db::get_config_version(&bot.db).await.unwrap();
        let mut live = staged.clone();
        live.dry_run = false;
        let mut different_roles = staged.clone();
        different_roles.params["remove_role_ids"] = serde_json::json!(["23"]);
        for rule in [live.clone(), different_roles] {
            let op = db::ControlOp::SaveOnboardingTrap {
                scope: scope(&enrollment),
                expected: staged.clone(),
                rule,
            };
            let reply = submit(bound, seal(&op, 7));
            assert_eq!(failure_message(&reply), "actor is not allowed");
        }
        let forged = db::ControlOp::SaveOnboardingTrap {
            scope: scope(&enrollment),
            expected: live.clone(),
            rule: live,
        };
        let reply = submit(bound, seal(&forged, 7));
        assert!(
            failure_message(&reply).contains("Reload the rule"),
            "{reply:?}"
        );
        let reset = db::ControlOp::DeleteRule {
            request: scope(&enrollment),
            target: scope(&enrollment),
            id: id.to_owned(),
        };
        let reply = submit(bound, seal(&reset, 7));
        assert_eq!(failure_message(&reply), "actor is not allowed");
        assert_eq!(db::get_config_version(&bot.db).await.unwrap(), version);
        assert_eq!(
            db::get_rule(&bot.db, 10, id).await.unwrap(),
            Some(staged.clone())
        );

        let mut safe = staged.clone();
        safe.params["cleanup_window_minutes"] = serde_json::json!(10);
        let op = db::ControlOp::SaveOnboardingTrap {
            scope: scope(&enrollment),
            expected: staged,
            rule: safe.clone(),
        };
        let reply = submit(bound, seal(&op, 7));
        assert!(matches!(reply, ControlReply::Saved { .. }), "{reply:?}");
        assert_eq!(db::get_rule(&bot.db, 10, id).await.unwrap(), Some(safe));
        drop(bot);
        cleanup(&path);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn revoked_uncached_actor_is_denied_and_not_applied() {
        let (bot, path) = writer_bot().await;
        let enrollment = db::enroll_test_dashboard_guild(&bot.db, 10, 100)
            .await
            .unwrap();
        let cache = Arc::new(Cache::new());
        remember_guild(&cache, 10, None);
        bot.install_discord_cache(cache);
        bot.install_member_lookup(|guild, _| async move {
            ControlMemberFetch::Found(Box::new(actor_member(guild, false)))
        });
        let bound = spawn(Arc::clone(&bot)).unwrap().unwrap();
        let reply = submit(bound, seal(&patch(&enrollment, "!revoked"), 7));
        assert_eq!(failure_message(&reply), "actor is not allowed");
        assert_ne!(
            db::get_settings(&bot.db, 10).await.unwrap().prefix,
            "!revoked"
        );
        drop(bot);
        cleanup(&path);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn member_lookup_timeout_is_not_applied() {
        let (bot, path) = writer_bot().await;
        let enrollment = db::enroll_test_dashboard_guild(&bot.db, 10, 100)
            .await
            .unwrap();
        let cache = Arc::new(Cache::new());
        remember_guild(&cache, 10, None);
        bot.install_discord_cache(cache);
        // The lookup never answers, so only the production lookup deadline ends it.
        bot.install_member_lookup(|_, _| async {
            std::future::pending::<()>().await;
            ControlMemberFetch::Unavailable
        });
        let bound = spawn(Arc::clone(&bot)).unwrap().unwrap();
        let reply = submit(bound, seal(&patch(&enrollment, "!revoked"), 7));
        assert_eq!(
            failure_message(&reply),
            "actor permission could not be confirmed"
        );
        assert_ne!(
            db::get_settings(&bot.db, 10).await.unwrap().prefix,
            "!revoked"
        );
        drop(bot);
        cleanup(&path);
    }

    #[tokio::test]
    async fn copy_does_not_apply_when_the_source_permission_is_revoked() {
        let (bot, path) = writer_bot().await;
        let source = db::enroll_test_dashboard_guild(&bot.db, 10, 100)
            .await
            .unwrap();
        let destination = db::enroll_test_dashboard_guild(&bot.db, 11, 100)
            .await
            .unwrap();
        db::patch_settings(&bot.db, 10, Some(Some("!from".into())), None, None)
            .await
            .unwrap();
        db::patch_settings(&bot.db, 11, Some(Some("!keep".into())), None, None)
            .await
            .unwrap();
        let cache = Arc::new(Cache::new());
        remember_guild(&cache, 10, None);
        remember_guild(&cache, 11, None);
        bot.install_discord_cache(cache);
        let source_allowed = Arc::new(AtomicBool::new(true));
        let allowed = Arc::clone(&source_allowed);
        bot.install_member_lookup(move |guild, _| {
            let permitted = guild != 10 || allowed.load(Ordering::SeqCst);
            async move { ControlMemberFetch::Found(Box::new(actor_member(guild, permitted))) }
        });
        let hold = bot.activation.hold_rule();
        let op = db::ControlOp::CopyGuildConfig {
            source: scope(&source),
            destination: scope(&destination),
            sections: vec!["settings".into()],
        };
        let pending = submit_during_moderation(&bot, seal(&op, 7), None).await;
        source_allowed.store(false, Ordering::SeqCst);
        drop(hold);
        let reply = pending.await.unwrap();
        assert_eq!(failure_message(&reply), "actor is not allowed");
        assert_eq!(db::get_settings(&bot.db, 11).await.unwrap().prefix, "!keep");
        drop(bot);
        cleanup(&path);
    }

    #[tokio::test]
    async fn rule_upsert_does_not_apply_when_the_request_guild_permission_is_revoked() {
        let path =
            std::env::temp_dir().join(format!("control_actor_{:032x}.db", rand::random::<u128>()));
        let database = db::Db::open(&path, 2).unwrap();
        let mut cfg = BotProcessConfig::default();
        cfg.bot.control_bind = "127.0.0.1:0".into();
        cfg.bot.control_secret = jmodguard::config::ControlSecret::new("x".repeat(32));
        cfg.bot.owner_id = 7;
        let bot = BotState::new(cfg, database).unwrap();
        bot.activation.mark_lock_held(true);
        assert!(
            db::claim_active_bot(
                &bot.db,
                bot.activation.instance(),
                control::now_ms(),
                Arc::new(AtomicBool::new(false)),
            )
            .await
            .unwrap()
        );
        let enrollment = db::enroll_test_dashboard_guild(&bot.db, 10, 100)
            .await
            .unwrap();
        let cache = Arc::new(Cache::new());
        remember_guild(&cache, 10, None);
        bot.install_discord_cache(cache);
        let source_allowed = Arc::new(AtomicBool::new(true));
        let allowed = Arc::clone(&source_allowed);
        bot.install_member_lookup(move |guild, _| {
            let permitted = guild != 10 || allowed.load(Ordering::SeqCst);
            async move { ControlMemberFetch::Found(Box::new(actor_member(guild, permitted))) }
        });
        let hold = bot.activation.hold_rule();
        let op = db::ControlOp::UpsertRule {
            clear_guild_override: false,
            replace_velocity_limit: false,
            request: scope(&enrollment),
            target: db::ScopeWire {
                global: true,
                guild_id: 0,
                enrollment_id: String::new(),
                joined_at_ns: 0,
            },
            id: "spam".into(),
            rule: crate::types::RuleDef {
                name: "spam".into(),
                description: String::new(),
                enabled: true,
                dry_run: false,
                params: serde_json::Value::Null,
                actions: Vec::new(),
                whitelist_roles: Vec::new(),
                whitelist_channels: Vec::new(),
                whitelist_users: Vec::new(),
                skip_moderators: false,
                include_channels: Vec::new(),
                log_automod: true,
                open_case: true,
            },
        };
        let pending = submit_during_moderation(&bot, seal(&op, 7), None).await;
        source_allowed.store(false, Ordering::SeqCst);
        drop(hold);
        let reply = pending.await.unwrap();
        assert_eq!(failure_message(&reply), "actor is not allowed");
        assert!(db::get_rule(&bot.db, 0, "spam").await.unwrap().is_none());
        drop(bot);
        cleanup(&path);
    }

    #[tokio::test]
    async fn queued_control_expires_before_apply() {
        let (bot, path) = writer_bot().await;
        let enrollment = db::enroll_test_dashboard_guild(&bot.db, 10, 100)
            .await
            .unwrap();
        bot.install_control_actor_lookup(|actor, _| {
            (actor == 7).then_some(db::CachedGuildActor {
                guild_owner_id: 0,
                permissions: 1 << 5,
            })
        });
        let hold = bot.activation.hold_rule();
        let admitted_at = control::now_ms();
        let expires_at = admitted_at + control::CONTROL_REQUEST_LIFETIME_MS;
        let clock = Arc::new(std::sync::atomic::AtomicI64::new(admitted_at));
        let frame =
            control::seal_with_expiry(&key(), &patch(&enrollment, "!late"), 7, expires_at).unwrap();
        let pending = submit_during_moderation(&bot, frame, Some(Arc::clone(&clock))).await;
        clock.store(expires_at + 1, Ordering::SeqCst);
        drop(hold);
        let reply = pending.await.unwrap();
        assert_eq!(failure_message(&reply), "request expired");
        assert_ne!(db::get_settings(&bot.db, 10).await.unwrap().prefix, "!late");
        drop(bot);
        cleanup(&path);
    }

    fn allow_actor(bot: &BotState) {
        bot.install_control_actor_lookup(|actor, _| {
            (actor == 7).then_some(db::CachedGuildActor {
                guild_owner_id: 0,
                permissions: 1 << 5,
            })
        });
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn bot_without_the_lease_refuses_a_control_job() {
        let (bot, path) = writer_bot().await;
        let enrollment = db::enroll_test_dashboard_guild(&bot.db, 10, 100)
            .await
            .unwrap();
        allow_actor(&bot);
        bot.activation.note_lease_lost();
        let bound = spawn(Arc::clone(&bot)).unwrap().unwrap();
        let reply = submit(bound, seal(&patch(&enrollment, "!taken"), 7));
        assert_eq!(failure_message(&reply), "not the writer");
        assert_ne!(
            db::get_settings(&bot.db, 10).await.unwrap().prefix,
            "!taken"
        );
        drop(bot);
        cleanup(&path);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn queued_control_job_is_not_applied_after_the_lease_is_lost() {
        let (bot, path) = writer_bot().await;
        let enrollment = db::enroll_test_dashboard_guild(&bot.db, 10, 100)
            .await
            .unwrap();
        allow_actor(&bot);
        let hold = bot.activation.hold_rule();
        let pending =
            submit_during_moderation(&bot, seal(&patch(&enrollment, "!queued"), 7), None).await;
        bot.activation.note_lease_lost();
        drop(hold);
        let reply = pending.await.unwrap();
        assert_eq!(failure_message(&reply), "not the writer");
        assert_ne!(
            db::get_settings(&bot.db, 10).await.unwrap().prefix,
            "!queued"
        );
        drop(bot);
        cleanup(&path);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn late_control_result_is_retrievable_and_replay_does_not_apply_twice() {
        let (bot, path) = writer_bot().await;
        let enrollment = db::enroll_test_dashboard_guild(&bot.db, 10, 100)
            .await
            .unwrap();
        allow_actor(&bot);
        let (completion, completed) = tokio::sync::oneshot::channel();
        let bound = spawn_listener(
            Arc::clone(&bot),
            ListenerTestHooks {
                completion: Some(completion),
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
        let hold = bot.activation.hold_rule();
        let scope = scope(&enrollment);
        let op = db::ControlOp::AddBadword {
            request: scope.clone(),
            target: scope,
            pattern: "spam".into(),
            note: None,
        };
        let request_id = control::random_request_id().unwrap();
        let frame = seal_request(&op, 7, &request_id);
        tokio::task::spawn_blocking(move || {
            let mut stream = TcpStream::connect(bound).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_millis(200)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            stream.write_all(&frame).unwrap();
            let error = stream
                .peek(&mut [0])
                .expect_err("the first wait must time out");
            assert!(
                matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut),
                "{error}"
            );
        })
        .await
        .unwrap();
        drop(hold);
        // SQLite can expose the committed row before the writer caches its reply.
        let completed_request = tokio::time::timeout(Duration::from_secs(2), completed)
            .await
            .expect("the writer did not publish the control result")
            .expect("the writer stopped before publishing the control result");
        assert_eq!(completed_request, request_id);

        let saved = submit(
            bound,
            seal_request(&db::ControlOp::LookupResult, 7, &request_id),
        );
        let rows = db::list_badwords(&bot.db, enrollment.guild_id)
            .await
            .unwrap();
        let [row] = rows.as_slice() else {
            panic!("the original request must insert one badwords row");
        };
        assert_eq!(
            saved,
            ControlReply::Saved {
                body: serde_json::json!(row.id),
            }
        );
        let replay = submit(bound, seal_request(&op, 7, &request_id));
        assert_eq!(replay, saved);
        assert_eq!(
            db::list_badwords(&bot.db, enrollment.guild_id)
                .await
                .unwrap()
                .len(),
            1,
            "a replay must not insert a second badwords row"
        );
        drop(bot);
        cleanup(&path);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn maximal_badword_batch_ack_survives_writer_link_lookup_and_replay() {
        let (bot, path) = writer_bot().await;
        let enrollment = db::enroll_test_dashboard_guild(&bot.db, 10, 100)
            .await
            .unwrap();
        allow_actor(&bot);
        let bound = spawn(Arc::clone(&bot)).unwrap().unwrap();
        let words = (0..32)
            .map(|index| format!("entry{index}"))
            .collect::<Vec<_>>()
            .join("\n");
        let first_pattern = crate::normalize::badword_patterns("entry0")
            .unwrap()
            .remove(0);
        let reused_id = db::add_badword(&bot.db, 10, &first_pattern, Some("existing note"))
            .await
            .unwrap();
        // The request fits the real frame limit, but repeating this note across
        // the saved rows used to make the committed reply undeliverable.
        let note = "n".repeat(16 * 1024);
        let scope = scope(&enrollment);
        let op = db::ControlOp::AddBadwords {
            request: scope.clone(),
            target: scope,
            words,
            note: Some(note.clone()),
        };
        let request_id = control::random_request_id().unwrap();
        let mut stream = TcpStream::connect(bound).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(8)))
            .unwrap();
        stream
            .write_all(&seal_request(&op, 7, &request_id))
            .unwrap();
        let delivered = control::read_frame(&mut stream);
        let rows = db::list_badwords(&bot.db, 10).await.unwrap();
        assert_eq!(rows.len(), 32, "the batch committed before acknowledgement");
        for row in &rows {
            let expected = if row.id == reused_id {
                "existing note"
            } else {
                &note
            };
            assert_eq!(row.note.as_deref(), Some(expected));
        }
        let body =
            delivered.expect("a committed maximal batch must have a deliverable acknowledgement");
        let saved: ControlReply = serde_json::from_slice(&body).unwrap();
        assert!(matches!(saved, ControlReply::Saved { .. }), "{saved:?}");
        let version = db::get_config_version(&bot.db).await.unwrap();
        for lookup_op in [&db::ControlOp::LookupResult, &op] {
            let recovered = submit(bound, seal_request(lookup_op, 7, &request_id));
            assert_eq!(
                serde_json::to_value(recovered).unwrap(),
                serde_json::to_value(&saved).unwrap()
            );
        }
        assert_eq!(db::get_config_version(&bot.db).await.unwrap(), version);
        assert_eq!(db::list_badwords(&bot.db, 10).await.unwrap().len(), 32);
        drop(bot);
        cleanup(&path);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn two_identical_requests_both_apply() {
        let (bot, path) = writer_bot().await;
        let enrollment = db::enroll_test_dashboard_guild(&bot.db, 10, 100)
            .await
            .unwrap();
        allow_actor(&bot);
        let bound = spawn(Arc::clone(&bot)).unwrap().unwrap();
        let scope = scope(&enrollment);
        let op = db::ControlOp::AddBadword {
            request: scope.clone(),
            target: scope,
            pattern: "spam".into(),
            note: None,
        };
        let first = submit(bound, seal(&op, 7));
        let second = submit(bound, seal(&op, 7));
        assert!(matches!(first, ControlReply::Saved { .. }), "{first:?}");
        assert!(matches!(second, ControlReply::Saved { .. }), "{second:?}");
        assert_eq!(
            db::list_badwords(&bot.db, enrollment.guild_id)
                .await
                .unwrap()
                .len(),
            2
        );
        drop(bot);
        cleanup(&path);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn recovery_in_progress_refuses_a_control_job() {
        let (bot, path) = writer_bot().await;
        let enrollment = db::enroll_test_dashboard_guild(&bot.db, 10, 100)
            .await
            .unwrap();
        allow_actor(&bot);
        bot.activation.set_recovery_in_progress(true);
        let bound = spawn(Arc::clone(&bot)).unwrap().unwrap();
        let scope = scope(&enrollment);
        let op = db::ControlOp::AddBadword {
            request: scope.clone(),
            target: scope,
            pattern: "spam".into(),
            note: None,
        };
        let refused = submit(bound, seal(&op, 7));
        assert_eq!(failure_message(&refused), "recovery in progress");
        assert!(
            db::list_badwords(&bot.db, enrollment.guild_id)
                .await
                .unwrap()
                .is_empty()
        );
        bot.activation.set_recovery_in_progress(false);
        let saved = submit(bound, seal(&op, 7));
        assert!(matches!(saved, ControlReply::Saved { .. }), "{saved:?}");
        drop(bot);
        cleanup(&path);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_control_bind_disables_the_link_and_the_bot_still_bans() {
        let path =
            std::env::temp_dir().join(format!("control_bind_{:032x}.db", rand::random::<u128>()));
        let database = db::Db::open(&path, 2).unwrap();
        let mut cfg = BotProcessConfig::default();
        cfg.bot.control_bind = "0.0.0.0:9".into();
        cfg.bot.control_secret = jmodguard::config::ControlSecret::new("x".repeat(32));
        let bot = BotState::new(cfg, database).unwrap();
        assert!(spawn(Arc::clone(&bot)).unwrap().is_none());
        let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut cfg = BotProcessConfig::default();
        cfg.db.path = path.clone();
        cfg.bot.control_bind = held.local_addr().unwrap().to_string();
        cfg.bot.control_secret = jmodguard::config::ControlSecret::new("x".repeat(32));
        let database = db::Db::open(&path, 2).unwrap();
        let bot = BotState::new(cfg, database).unwrap();
        assert!(spawn(Arc::clone(&bot)).unwrap().is_none());
        bot.activation.mark_lock_held(true);
        assert!(
            db::claim_active_bot(
                &bot.db,
                bot.activation.instance(),
                control::now_ms(),
                Arc::new(AtomicBool::new(false)),
            )
            .await
            .unwrap()
        );
        let enrollment = db::enroll_test_dashboard_guild(&bot.db, 10, 100)
            .await
            .unwrap();
        let id = db::record_enrolled_ban_if_absent(
            &bot.db,
            Some(enrollment),
            db::EnrolledBanInput {
                user_id: 55,
                user_name: None,
                user_display_name: None,
                moderator_id: Some(1),
                moderator_name: None,
                reason: "spam",
                occurred_at: None,
            },
            db::BanRecord::Fresh,
            None,
        )
        .await
        .unwrap();
        assert!(id.is_some());
        drop(held);
        drop(bot);
        cleanup(&path);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn control_job_during_the_first_recovery_read_is_recovery_in_progress() {
        let _lock = crate::recovery::recovery_test_lock().lock().await;
        let path = std::env::temp_dir().join(format!(
            "control_recovery_{:032x}.db",
            rand::random::<u128>()
        ));
        let database = db::Db::open(&path, 2).unwrap();
        let mut cfg = BotProcessConfig::default();
        cfg.db.path = path.clone();
        cfg.bot.control_bind = "127.0.0.1:0".into();
        cfg.bot.control_secret = jmodguard::config::ControlSecret::new("x".repeat(32));
        let bot = BotState::new(cfg, database).unwrap();
        let (paused, resume) = bot.activation.pause_next_recovery_read();
        // An unrelated recovery can read its empty queue while this pause is armed.
        let other = crate::activation::Activation::new();
        other.mark_lock_held(true);
        tokio::time::timeout(
            Duration::from_secs(2),
            crate::recovery::run(&bot.db, &other),
        )
        .await
        .expect("an unrelated activation must not consume the pause")
        .unwrap();
        crate::recovery::queue(&bot.db, &["mark-api"])
            .await
            .unwrap();
        assert!(
            crate::activation::claim_writer_lease(
                &"x".repeat(32),
                &bot.db,
                &bot.activation,
                Some(&bot.tenant),
            )
            .await
            .unwrap()
        );
        tokio::time::timeout(Duration::from_secs(2), paused)
            .await
            .expect("recovery did not reach its first read")
            .unwrap();
        let enrollment = db::enroll_test_dashboard_guild(&bot.db, 10, 100)
            .await
            .unwrap();
        allow_actor(&bot);
        let bound = spawn(Arc::clone(&bot)).unwrap().unwrap();
        let scope = scope(&enrollment);
        let op = db::ControlOp::AddBadword {
            request: scope.clone(),
            target: scope,
            pattern: "spam".into(),
            note: None,
        };
        let refused = submit(bound, seal(&op, 7));
        assert_eq!(failure_message(&refused), "recovery in progress");
        resume.send(()).unwrap();
        tokio::time::timeout(
            Duration::from_secs(2),
            bot.activation.wait_for_recovery_finish(),
        )
        .await
        .expect("recovery did not finish after the read was released");
        assert!(
            crate::recovery::step_done(&bot.db, "mark-api")
                .await
                .unwrap()
        );
        drop(bot);
        cleanup(&path);
    }

    fn badword(enrollment: &db::GuildEnrollment, pattern: &str) -> db::ControlOp {
        let scope = scope(enrollment);
        db::ControlOp::AddBadword {
            request: scope.clone(),
            target: scope,
            pattern: pattern.into(),
            note: None,
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn lookup_never_applies_and_returns_only_the_same_actors_result() {
        let (bot, path) = writer_bot().await;
        let enrollment = db::enroll_test_dashboard_guild(&bot.db, 10, 100)
            .await
            .unwrap();
        allow_actor(&bot);
        let bound = spawn(Arc::clone(&bot)).unwrap().unwrap();
        let hold = bot.activation.hold_rule();
        let reply = tokio::task::spawn_blocking(move || {
            let unknown = control::random_request_id().unwrap();
            let frame = control::seal_with_request(
                &key(),
                &db::ControlOp::LookupResult,
                7,
                control::now_ms().saturating_add(control::CONTROL_REQUEST_LIFETIME_MS),
                &unknown,
            )
            .unwrap();
            submit(bound, frame)
        })
        .await
        .unwrap();
        assert_eq!(failure_message(&reply), control::OUTCOME_UNKNOWN);
        assert!(
            db::list_badwords(&bot.db, enrollment.guild_id)
                .await
                .unwrap()
                .is_empty()
        );
        drop(hold);

        let request_id = control::random_request_id().unwrap();
        let saved = submit(
            bound,
            control::seal_with_request(
                &key(),
                &badword(&enrollment, "once"),
                7,
                control::now_ms().saturating_add(control::CONTROL_REQUEST_LIFETIME_MS),
                &request_id,
            )
            .unwrap(),
        );
        assert!(matches!(saved, ControlReply::Saved { .. }), "{saved:?}");
        let same = submit(
            bound,
            control::seal_with_request(
                &key(),
                &db::ControlOp::LookupResult,
                7,
                control::now_ms().saturating_add(control::CONTROL_REQUEST_LIFETIME_MS),
                &request_id,
            )
            .unwrap(),
        );
        assert!(matches!(same, ControlReply::Saved { .. }), "{same:?}");
        let other = submit(
            bound,
            control::seal_with_request(
                &key(),
                &db::ControlOp::LookupResult,
                8,
                control::now_ms().saturating_add(control::CONTROL_REQUEST_LIFETIME_MS),
                &request_id,
            )
            .unwrap(),
        );
        assert!(
            matches!(other, ControlReply::Failed { .. }),
            "another actor must not read the stored result: {other:?}"
        );
        assert_eq!(
            db::list_badwords(&bot.db, enrollment.guild_id)
                .await
                .unwrap()
                .len(),
            1
        );
        drop(bot);
        cleanup(&path);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn unknown_lookup_after_expiry_is_outcome_unknown() {
        let (bot, path) = writer_bot().await;
        let enrollment = db::enroll_test_dashboard_guild(&bot.db, 10, 100)
            .await
            .unwrap();
        allow_actor(&bot);
        bot.activation.set_recovery_in_progress(true);
        bot.activation.note_lease_lost();
        let bound = spawn(Arc::clone(&bot)).unwrap().unwrap();
        let frame = control::seal_with_request(
            &key(),
            &db::ControlOp::LookupResult,
            7,
            control::now_ms().saturating_sub(1_000),
            &control::random_request_id().unwrap(),
        )
        .unwrap();
        let reply = submit(bound, frame);
        assert_eq!(failure_message(&reply), control::OUTCOME_UNKNOWN);
        assert!(
            db::list_badwords(&bot.db, enrollment.guild_id)
                .await
                .unwrap()
                .is_empty()
        );
        drop(bot);
        cleanup(&path);
    }
}
