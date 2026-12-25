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

    use crate::config::BotProcessConfig;
    use crate::state::{BotState, ControlMemberFetch};
    use serenity::all::{Cache, Guild, GuildCreateEvent, Member, Permissions, Role};
    use serenity::model::id::{GuildId, RoleId, UserId};
    use std::io::Write;
    use std::net::TcpStream;
    use std::sync::atomic::{AtomicBool, Ordering};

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

    fn remember_guild(cache: &Cache, guild_id: u64) {
        let mut guild = Guild::default();
        guild.id = GuildId::new(guild_id);
        guild.owner_id = UserId::new(1);
        let mut role = Role::default();
        role.id = RoleId::new(20);
        role.guild_id = guild.id;
        role.permissions = Permissions::MANAGE_GUILD;
        guild.roles.insert(role.id, role);
        let mut event: GuildCreateEvent =
            serde_json::from_value(serde_json::to_value(guild).unwrap()).unwrap();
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
        remember_guild(&cache, 10);
        remember_guild(&cache, 11);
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

    fn allow_actor(bot: &BotState) {
        bot.install_control_actor_lookup(|actor, _| {
            (actor == 7).then_some(db::CachedGuildActor {
                guild_owner_id: 0,
                permissions: 1 << 5,
            })
        });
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
        let foreign = submit(
            bound,
            seal_request(&db::ControlOp::LookupResult, 8, &request_id),
        );
        assert!(
            matches!(&foreign, ControlReply::Failed { code: Some(code), .. } if code == "save_unknown"),
            "another actor must not read the result: {foreign:?}"
        );
        assert_eq!(db::get_config_version(&bot.db).await.unwrap(), version);
        assert_eq!(db::list_badwords(&bot.db, 10).await.unwrap().len(), 32);
        drop(bot);
        cleanup(&path);
    }
}
