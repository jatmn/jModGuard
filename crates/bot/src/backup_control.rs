//! Bot-side owner backup write-pause, maintenance window, and dual-process
//! restore execution over the private writer link.

use crate::state::BotState;
use anyhow::{Context, Result, bail, ensure};
use jmodguard::backup::{
    ExportArtifactSummary, RestoreApplyError, RestoreOptions, RestorePhase,
    apply_restore_to_deployment, base64_decode, base64_encode, deployment_archive_size_cap,
    export_pause_owner, persistent_recovery_dir,
};
use jmodguard::db::{
    self, BackupAuditAction, BackupAuditInsert, BackupAuditOutcome, ControlOp, ControlReply,
};
use parking_lot::Mutex;
use std::collections::{BTreeMap, HashMap};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

const MAX_STAGED_SESSIONS: usize = 4;
const STAGED_SESSION_TTL: Duration = Duration::from_secs(15 * 60);
const MAX_ARTIFACTS: usize = 6;
const MAX_READ_CHUNK: usize = 96 * 1024;
const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
/// An export pause no API resumes by then ends by itself, because the API
/// that paused writes may have died. Its export then fails, so an export
/// still running at the deadline fails rather than publish an archive that
/// may span a write.
const EXPORT_PAUSE_DEADLINE: Duration = Duration::from_secs(30 * 60);
const EXPORT_PAUSE_RETRY: Duration = Duration::from_secs(30);

struct StagedSession {
    path: PathBuf,
    total_bytes: u64,
    received_bytes: u64,
    last_activity: Instant,
}

#[derive(Clone)]
pub struct BotRestoreJob {
    pub id: String,
    pub state: String,
    pub phase: String,
    pub message: String,
    pub error: Option<String>,
    pub pre_restore_artifact_id: Option<String>,
    pub pre_restore_summary: Option<ExportArtifactSummary>,
    pub restored_core_version: Option<i64>,
    pub restored_guild_versions: BTreeMap<String, i64>,
}

struct StoredArtifact {
    path: PathBuf,
    size: u64,
}

pub struct BotBackupState {
    staging_root: PathBuf,
    recovery_root: PathBuf,
    staged: Mutex<HashMap<String, StagedSession>>,
    jobs: Mutex<HashMap<String, BotRestoreJob>>,
    active_restore: Mutex<Option<String>>,
    // Serialize export transitions with restore admission through lease confirmation.
    pause_owner: tokio::sync::Mutex<Option<ExportPause>>,
    artifacts: Mutex<HashMap<String, StoredArtifact>>,
    /// Replaces [`EXPORT_PAUSE_DEADLINE`] (ms) for pauses taken after a change.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) export_pause_deadline_ms: Option<Arc<std::sync::atomic::AtomicU64>>,
}

struct ExportPause {
    owner: String,
    deadline: tokio::time::Instant,
}

impl BotBackupState {
    pub fn for_deployment(db_path: &Path, log_dir: &Path) -> Self {
        let staging_root = std::env::temp_dir().join(format!(
            "jmodguard-bot-backups-{}-{:016x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let _ = std::fs::create_dir_all(&staging_root);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&staging_root, std::fs::Permissions::from_mode(0o700));
        }
        let recovery_root = persistent_recovery_dir(db_path, log_dir);
        Self {
            staging_root,
            recovery_root,
            staged: Mutex::new(HashMap::new()),
            jobs: Mutex::new(HashMap::new()),
            active_restore: Mutex::new(None),
            pause_owner: tokio::sync::Mutex::new(None),
            artifacts: Mutex::new(HashMap::new()),
            #[cfg(any(test, feature = "test-support"))]
            export_pause_deadline_ms: None,
        }
    }

    fn export_pause_deadline(&self) -> Duration {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(ms) = &self.export_pause_deadline_ms {
            return Duration::from_millis(ms.load(std::sync::atomic::Ordering::SeqCst));
        }
        EXPORT_PAUSE_DEADLINE
    }

    fn register_artifact(&self, artifact_id: String, path: PathBuf, size: u64) {
        let mut artifacts = self.artifacts.lock();
        while artifacts.len() >= MAX_ARTIFACTS {
            if let Some(key) = artifacts.keys().next().cloned()
                && let Some(old) = artifacts.remove(&key)
            {
                let _ = std::fs::remove_file(&old.path);
            }
        }
        artifacts.insert(artifact_id, StoredArtifact { path, size });
    }
}

impl Drop for BotBackupState {
    fn drop(&mut self) {
        // Clean up ephemeral staging uploads; keep persistent recovery_root intact across restarts.
        let _ = std::fs::remove_dir_all(&self.staging_root);
    }
}

pub fn is_backup_control_op(op: &ControlOp) -> bool {
    matches!(
        op,
        ControlOp::RecordBackupAudit { .. }
            | ControlOp::BackupPauseWrites { .. }
            | ControlOp::BackupResumeWrites { .. }
            | ControlOp::BackupStageBegin { .. }
            | ControlOp::BackupStageChunk { .. }
            | ControlOp::BackupStageAbort { .. }
            | ControlOp::BackupStageApply { .. }
            | ControlOp::BackupStagePoll { .. }
            | ControlOp::BackupStageReadArtifact { .. }
    )
}

fn valid_id(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= 64
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn export_owner(app: &BotState, pause_id: &str) -> String {
    export_pause_owner(app.activation.instance(), pause_id)
}

async fn drain_bot_inflight(app: &BotState) {
    let deadline = Instant::now() + DRAIN_TIMEOUT;
    while app.activation.moderation_depth() > 0 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn prune_expired_staged(staged: &mut HashMap<String, StagedSession>, now: Instant) {
    let expired: Vec<String> = staged
        .iter()
        .filter(|(_, s)| now.saturating_duration_since(s.last_activity) >= STAGED_SESSION_TTL)
        .map(|(k, _)| k.clone())
        .collect();
    for key in expired {
        if let Some(old) = staged.remove(&key) {
            let _ = std::fs::remove_file(old.path);
        }
    }
}

async fn confirm_writer_lease_after_resume(app: &BotState) -> Result<()> {
    if app.db.leased_generation().is_some() {
        let now_ms = chrono::Utc::now().timestamp_millis();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let renewed = db::renew_active_bot(
            &app.db,
            app.activation.instance(),
            now_ms,
            deadline,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
        .await
        .context("active-bot lease verification failed after backup maintenance")?;
        ensure!(
            renewed,
            "active-bot lease ownership could not be confirmed after backup maintenance"
        );
    }
    app.activation.refresh_authority_after_backup();
    Ok(())
}

/// Clear this pause's fence and confirm the lease before writes resume. A
/// failure keeps the pause, so a retry can clear the fence again.
async fn end_export_pause(app: &BotState, paused: &mut Option<ExportPause>) -> Result<()> {
    if let Some(pause) = paused.as_ref() {
        app.db
            .set_restore_fence(&pause.owner, false)
            .await
            .context("failed to clear core restore_fence on resume")?;
        confirm_writer_lease_after_resume(app).await?;
        *paused = None;
        app.activation.set_backup_paused(false);
    }
    Ok(())
}

/// End this export pause if no API resumed it by its deadline. A later pause
/// has its own owner and deadline.
async fn expire_export_pause(
    app: Arc<BotState>,
    state: Arc<BotBackupState>,
    owner: String,
    deadline: tokio::time::Instant,
) {
    tokio::time::sleep_until(deadline).await;
    let mut logged = false;
    loop {
        let mut paused = state.pause_owner.lock().await;
        if app.activation.is_shutting_down()
            || paused.as_ref().is_none_or(|pause| pause.owner != owner)
        {
            return;
        }
        if !logged {
            logged = true;
            tracing::warn!(
                "no API resumed backup export writes by the pause deadline; the bot resumes them and that export fails"
            );
        }
        match end_export_pause(&app, &mut paused).await {
            Ok(()) => return,
            Err(error) => {
                tracing::error!(
                    "could not end an expired backup export pause; retrying: {error:#}"
                );
            }
        }
        drop(paused);
        tokio::time::sleep(EXPORT_PAUSE_RETRY).await;
    }
}

pub async fn handle_backup_control(
    app: &Arc<BotState>,
    state: &Arc<BotBackupState>,
    op: ControlOp,
) -> Result<ControlReply> {
    match op {
        ControlOp::RecordBackupAudit { entry } => {
            let id = db::record_backup_audit(&app.db, entry).await?;
            Ok(ControlReply::Saved {
                body: serde_json::json!({ "id": id }),
            })
        }
        ControlOp::BackupPauseWrites { pause_id } => {
            ensure!(valid_id(&pause_id), "invalid backup pause id");
            let mut paused = state.pause_owner.lock().await;
            ensure!(
                state.active_restore.lock().is_none(),
                "database restore is active"
            );
            ensure!(
                paused.is_none() && !app.activation.is_backup_paused(),
                "writes are already paused"
            );
            let owner = export_owner(app, &pause_id);
            app.activation.set_backup_paused(true);
            drain_bot_inflight(app).await;
            if let Err(error) = app.db.set_restore_fence(&owner, true).await {
                app.activation.set_backup_paused(false);
                return Err(error);
            }
            let deadline = tokio::time::Instant::now() + state.export_pause_deadline();
            *paused = Some(ExportPause {
                owner: owner.clone(),
                deadline,
            });
            tokio::spawn(expire_export_pause(
                Arc::clone(app),
                Arc::clone(state),
                owner,
                deadline,
            ));
            Ok(ControlReply::Saved {
                body: serde_json::json!({ "paused": true }),
            })
        }
        ControlOp::BackupResumeWrites { pause_id } => {
            let mut paused = state.pause_owner.lock().await;
            ensure!(
                state.active_restore.lock().is_none(),
                "database restore is active"
            );
            let owner = export_owner(app, &pause_id);
            let expired = match paused.as_ref() {
                Some(pause) if pause.owner == owner => {
                    tokio::time::Instant::now() >= pause.deadline
                }
                _ => bail!("backup pause ownership mismatch"),
            };
            end_export_pause(app, &mut paused).await?;
            // Whichever side wins at the deadline, the export fails.
            ensure!(
                !expired,
                "backup write pause passed its deadline; writes resumed, discard this export"
            );
            Ok(ControlReply::Saved {
                body: serde_json::json!({ "paused": false }),
            })
        }
        ControlOp::BackupStageBegin {
            session_id,
            total_bytes,
        } => {
            ensure!(valid_id(&session_id), "invalid backup staging session id");
            let cap = deployment_archive_size_cap(app.tenant.configured_stores().len());
            ensure!(
                total_bytes > 0 && total_bytes <= cap,
                "staged backup exceeds deployment size cap"
            );
            let now = Instant::now();
            let mut staged = state.staged.lock();
            prune_expired_staged(&mut staged, now);
            ensure!(
                staged.len() < MAX_STAGED_SESSIONS || staged.contains_key(&session_id),
                "too many staged backup uploads"
            );
            let path = state
                .staging_root
                .join(format!("stage-{session_id}.jmgbak"));
            let mut opts = OpenOptions::new();
            opts.write(true).create(true).truncate(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let _file = opts.open(&path).context("failed to open staged archive")?;
            staged.insert(
                session_id,
                StagedSession {
                    path,
                    total_bytes,
                    received_bytes: 0,
                    last_activity: now,
                },
            );
            Ok(ControlReply::Saved {
                body: serde_json::json!({ "staged": true }),
            })
        }
        ControlOp::BackupStageChunk {
            session_id,
            offset,
            data_b64,
        } => {
            ensure!(valid_id(&session_id), "invalid backup staging session id");
            let bytes = base64_decode(&data_b64).context("invalid base64 chunk")?;
            let mut staged = state.staged.lock();
            let entry = staged
                .get_mut(&session_id)
                .context("unknown backup staging session")?;
            ensure!(
                offset == entry.received_bytes
                    && offset.saturating_add(bytes.len() as u64) <= entry.total_bytes,
                "staged chunk offset or length mismatch"
            );
            let mut file = OpenOptions::new().write(true).open(&entry.path)?;
            file.seek(SeekFrom::Start(offset))?;
            file.write_all(&bytes)?;
            entry.received_bytes = entry.received_bytes.saturating_add(bytes.len() as u64);
            entry.last_activity = Instant::now();
            Ok(ControlReply::Saved {
                body: serde_json::json!({ "received_bytes": entry.received_bytes }),
            })
        }
        ControlOp::BackupStageAbort { session_id } => {
            ensure!(valid_id(&session_id), "invalid backup staging session id");
            let mut staged = state.staged.lock();
            if let Some(entry) = staged.remove(&session_id) {
                let _ = std::fs::remove_file(entry.path);
            }
            Ok(ControlReply::Saved {
                body: serde_json::json!({ "aborted": true }),
            })
        }
        ControlOp::BackupStageApply {
            session_id,
            password_b64,
            actor_user_id,
        } => {
            ensure!(valid_id(&session_id), "invalid backup staging session id");
            let password = match password_b64 {
                Some(raw) => {
                    let bytes = base64_decode(&raw).context("invalid password encoding")?;
                    Some(String::from_utf8(bytes).context("password must be UTF-8")?)
                }
                None => None,
            };
            let paused = state.pause_owner.lock().await;
            ensure!(
                paused.is_none() && !app.activation.is_backup_paused(),
                "writes are already paused"
            );
            let staged_path = {
                let mut staged = state.staged.lock();
                let entry = staged
                    .remove(&session_id)
                    .context("unknown backup staging session")?;
                if entry.received_bytes != entry.total_bytes {
                    let _ = std::fs::remove_file(&entry.path);
                    bail!("staged backup upload is incomplete");
                }
                entry.path
            };
            // Deterministic job ID from session_id lets the API recover status via
            // BackupStagePoll if the apply response frame itself is lost in transit.
            let job_id = format!("bot-restore-{session_id}");
            {
                let mut active = state.active_restore.lock();
                ensure!(
                    active.is_none(),
                    "another database restore is already running"
                );
                *active = Some(job_id.clone());
            }
            drop(paused);
            {
                let mut jobs = state.jobs.lock();
                jobs.insert(
                    job_id.clone(),
                    BotRestoreJob {
                        id: job_id.clone(),
                        state: "running".to_owned(),
                        phase: "entering_maintenance".to_owned(),
                        message: "Entering bot maintenance and draining writes".to_owned(),
                        error: None,
                        pre_restore_artifact_id: None,
                        pre_restore_summary: None,
                        restored_core_version: None,
                        restored_guild_versions: BTreeMap::new(),
                    },
                );
            }

            let app_bg = Arc::clone(app);
            let state_bg = Arc::clone(state);
            let job_id_bg = job_id.clone();
            tokio::spawn(async move {
                run_bot_restore_job(
                    app_bg,
                    state_bg,
                    job_id_bg,
                    staged_path,
                    password,
                    actor_user_id,
                )
                .await;
            });

            Ok(ControlReply::Saved {
                body: serde_json::json!({ "job_id": job_id }),
            })
        }
        ControlOp::BackupStagePoll { job_id } => {
            ensure!(valid_id(&job_id), "invalid backup job id");
            let jobs = state.jobs.lock();
            if let Some(job) = jobs.get(&job_id) {
                return Ok(ControlReply::Unchanged {
                    body: serde_json::json!({
                        "id": job.id,
                        "state": job.state,
                        "phase": job.phase,
                        "message": job.message,
                        "error": job.error,
                        "pre_restore_artifact_id": job.pre_restore_artifact_id,
                        "pre_restore_summary": job.pre_restore_summary,
                        "restored_core_version": job.restored_core_version,
                        "restored_guild_versions": job.restored_guild_versions,
                    }),
                });
            }
            drop(jobs);
            // Authoritatively report when a deterministic `bot-restore-<session_id>`
            // apply request never reached the writer so the API can safely abort staging
            // and lift maintenance instead of staying gated forever.
            let staged_waiting = job_id
                .strip_prefix("bot-restore-")
                .is_some_and(|sid| state.staged.lock().contains_key(sid));
            Ok(ControlReply::Unchanged {
                body: serde_json::json!({
                    "id": job_id,
                    "state": "not_started",
                    "phase": "not_started",
                    "staged_waiting": staged_waiting,
                    "message": "Restore request was not admitted by the bot writer.",
                }),
            })
        }
        ControlOp::BackupStageReadArtifact {
            artifact_id,
            offset,
            max_bytes,
        } => {
            ensure!(valid_id(&artifact_id), "invalid artifact id");
            let (path, size) = {
                let artifacts = state.artifacts.lock();
                let entry = artifacts
                    .get(&artifact_id)
                    .context("unknown pre-restore backup artifact")?;
                (entry.path.clone(), entry.size)
            };
            let take = max_bytes.min(MAX_READ_CHUNK);
            let mut file = File::open(&path)?;
            file.seek(SeekFrom::Start(offset))?;
            let mut buf = vec![0u8; take];
            let n = file.read(&mut buf)?;
            buf.truncate(n);
            let eof = offset.saturating_add(n as u64) >= size || n == 0;
            Ok(ControlReply::Unchanged {
                body: serde_json::json!({
                    "data_b64": base64_encode(&buf),
                    "total_bytes": size,
                    "eof": eof,
                }),
            })
        }
        _ => bail!("unsupported backup control operation"),
    }
}

struct BotMaintenanceGuard {
    app: Arc<BotState>,
    state: Arc<BotBackupState>,
    keep_maintenance: bool,
}

impl Drop for BotMaintenanceGuard {
    fn drop(&mut self) {
        if !self.keep_maintenance {
            jmodguard::set_process_ready(true);
            self.app.activation.set_backup_paused(false);
        }
        *self.state.active_restore.lock() = None;
    }
}

async fn run_bot_restore_job(
    app: Arc<BotState>,
    state: Arc<BotBackupState>,
    job_id: String,
    staged_path: PathBuf,
    password: Option<String>,
    actor_user_id: i64,
) {
    let mut guard = BotMaintenanceGuard {
        app: Arc::clone(&app),
        state: Arc::clone(&state),
        keep_maintenance: false,
    };
    let artifact_id = format!("pre-restore-{:016x}", rand::random::<u64>());
    let pre_restore_path = state.recovery_root.join(format!("{artifact_id}.jmgbak"));
    let started_at = chrono::Utc::now().timestamp();

    // Enter maintenance: pause bot writes, drain moderation, mark process unready, arm restore_fence.
    app.activation.set_backup_paused(true);
    drain_bot_inflight(&app).await;
    jmodguard::set_process_ready(false);
    let owner = format!("restore:{}:{job_id}", app.activation.instance());
    if let Err(error) = app.db.set_restore_fence(&owner, true).await {
        let _ = std::fs::remove_file(&staged_path);
        if let Some(job) = state.jobs.lock().get_mut(&job_id) {
            job.state = "failed".to_owned();
            job.phase = "failed".to_owned();
            job.message = "Restore refused before modifying the database.".to_owned();
            job.error = Some(format!("could not arm restore fence: {error:#}"));
        }
        return;
    }

    let result = apply_restore_to_deployment(
        &app.db,
        &app.tenant,
        RestoreOptions {
            fence_owner: &owner,
            archive_path: &staged_path,
            pre_restore_path: &pre_restore_path,
            password: password.as_deref(),
            default_prefix: &app.cfg.bot.default_prefix,
            retention_days: app
                .cfg
                .bot
                .retention_days
                .unwrap_or_else(|| jmodguard::types::GuildSettings::default().retention_days),
        },
        |phase, msg| {
            let phase_str = match phase {
                RestorePhase::Validating => "validating",
                RestorePhase::PreRestoreBackup => "pre_restore_backup",
                RestorePhase::ApplyingDatabases => "applying_databases",
                RestorePhase::ApplyingEvidence => "applying_evidence",
                RestorePhase::Bootstrapping => "bootstrapping",
                RestorePhase::RollingBack => "rolling_back",
                RestorePhase::Complete => "complete",
            };
            let mut jobs = state.jobs.lock();
            if let Some(job) = jobs.get_mut(&job_id) {
                job.phase = phase_str.to_owned();
                job.message = msg.to_owned();
            }
        },
    )
    .await;

    let _ = std::fs::remove_file(&staged_path);

    match result {
        Ok(outcome) => {
            // The engine reports success only once it has cleared
            // restore_fence and removed the journal; a failed clear comes back
            // as JournalNotCleared. Clearing it again here could only fail
            // spuriously and strand maintenance.
            app.tenant.clear_handle_cache().await;
            let _ = app.tenant.raise_held_writer_epoch().await;
            app.invalidate_configs();
            state.register_artifact(
                artifact_id.clone(),
                pre_restore_path,
                outcome.pre_restore_backup.archive_bytes,
            );
            if let Err(lease_err) = confirm_writer_lease_after_resume(&app).await {
                guard.keep_maintenance = true;
                let msg = format!("{lease_err:#}");
                let mut jobs = state.jobs.lock();
                if let Some(job) = jobs.get_mut(&job_id) {
                    job.state = "recovery_required".to_owned();
                    job.phase = "recovery_required".to_owned();
                    job.message =
                        "Restore completed, but writer lease authority could not be re-confirmed; bot stays in maintenance."
                            .to_owned();
                    job.error = Some(msg);
                    job.pre_restore_artifact_id = Some(artifact_id);
                    job.pre_restore_summary = Some(outcome.pre_restore_backup);
                }
                return;
            }
            let _ = db::record_backup_audit(
                &app.db,
                BackupAuditInsert {
                    created_at: started_at,
                    actor_user_id,
                    action: BackupAuditAction::RestoreStarted,
                    core_schema_version: Some(outcome.restored_core_version),
                    guild_schema_versions: outcome.restored_guild_versions.clone(),
                    archive_checksum: Some(outcome.archive_sha256.clone()),
                    outcome: BackupAuditOutcome::Success,
                    detail: Some("bot maintenance restore started".to_owned()),
                },
            )
            .await;
            let _ = db::record_backup_audit(
                &app.db,
                BackupAuditInsert {
                    created_at: chrono::Utc::now().timestamp(),
                    actor_user_id,
                    action: BackupAuditAction::RestoreSucceeded,
                    core_schema_version: Some(outcome.restored_core_version),
                    guild_schema_versions: outcome.restored_guild_versions.clone(),
                    archive_checksum: Some(outcome.archive_sha256.clone()),
                    outcome: BackupAuditOutcome::Success,
                    detail: Some(format!(
                        "restored core, {} guild store(s), {} evidence object(s)",
                        outcome.restored_guild_versions.len(),
                        outcome.evidence_restored
                    )),
                },
            )
            .await;
            let mut jobs = state.jobs.lock();
            if let Some(job) = jobs.get_mut(&job_id) {
                job.state = "succeeded".to_owned();
                job.phase = "complete".to_owned();
                job.message = "Restore completed and normal bootstrap verified.".to_owned();
                job.pre_restore_artifact_id = Some(artifact_id);
                job.pre_restore_summary = Some(outcome.pre_restore_backup);
                job.restored_core_version = Some(outcome.restored_core_version);
                job.restored_guild_versions = outcome.restored_guild_versions;
            }
        }
        Err(error) => {
            let msg = error.to_string();
            let recovery_required = error.requires_manual_recovery();
            let pre_summary = error.pre_restore_backup().cloned();
            let pre_id = pre_summary.as_ref().map(|summary| {
                state.register_artifact(
                    artifact_id.clone(),
                    pre_restore_path.clone(),
                    summary.archive_bytes,
                );
                artifact_id.clone()
            });

            if recovery_required {
                // Keep bot in maintenance / unready / restore_fence armed!
                guard.keep_maintenance = true;
                let fence_note = match app.db.set_restore_fence(&owner, true).await {
                    Ok(()) => "",
                    Err(error) => {
                        tracing::error!(
                            "restore needs recovery and restore_fence could not be armed: {error:#}"
                        );
                        " The restore fence could not be armed, so other processes can still write until the bot restarts and recovers."
                    }
                };
                let mut jobs = state.jobs.lock();
                if let Some(job) = jobs.get_mut(&job_id) {
                    job.state = "recovery_required".to_owned();
                    job.phase = "recovery_required".to_owned();
                    job.message = if pre_id.is_some() {
                        "Restore needs manual recovery (see the error). Bot remains in maintenance mode; download the pre-restore backup for manual recovery."
                    } else {
                        // Refused for an earlier restore's pending journal:
                        // this job took no pre-restore backup.
                        "Restore needs manual recovery (see the error). Bot remains in maintenance mode; this job made no pre-restore backup, so recover the earlier restore as the error describes."
                    }
                    .to_owned();
                    job.error = Some(format!("{msg}{fence_note}"));
                    job.pre_restore_artifact_id = pre_id;
                    job.pre_restore_summary = pre_summary;
                }
            } else {
                // Validation/pre-backup refused OR rollback confirmed live DB intact.
                // A rollback reports `RolledBack` only once the engine has
                // cleared restore_fence (a failed clear is JournalNotCleared),
                // so only a refusal leaves the fence for this caller to clear.
                // Clearing it again could only fail spuriously and strand
                // maintenance, as on the success path.
                let fence_cleared = if matches!(error, RestoreApplyError::RolledBack { .. }) {
                    Ok(())
                } else {
                    app.db.set_restore_fence(&owner, false).await
                };
                app.tenant.clear_handle_cache().await;
                let _ = app.tenant.raise_held_writer_epoch().await;
                app.invalidate_configs();
                if let Err(fence_err) = fence_cleared {
                    // Live data is intact, but ordinary writes stay blocked.
                    tracing::error!(
                        "restore did not apply and restore_fence could not be cleared: {fence_err:#}"
                    );
                    guard.keep_maintenance = true;
                    let mut jobs = state.jobs.lock();
                    if let Some(job) = jobs.get_mut(&job_id) {
                        job.state = "recovery_required".to_owned();
                        job.phase = "recovery_required".to_owned();
                        job.message =
                            "Restore did not apply, but the restore fence could not be cleared, so writes stay blocked; bot stays in maintenance."
                                .to_owned();
                        job.error = Some(format!("{msg}; {fence_err:#}"));
                        job.pre_restore_artifact_id = pre_id;
                        job.pre_restore_summary = pre_summary;
                    }
                    return;
                }
                if let Err(lease_err) = confirm_writer_lease_after_resume(&app).await {
                    guard.keep_maintenance = true;
                    let mut jobs = state.jobs.lock();
                    if let Some(job) = jobs.get_mut(&job_id) {
                        job.state = "recovery_required".to_owned();
                        job.phase = "recovery_required".to_owned();
                        job.message =
                            "Restore rolled back, but writer lease authority could not be re-confirmed; bot stays in maintenance."
                                .to_owned();
                        job.error = Some(format!("{msg}; {lease_err:#}"));
                        job.pre_restore_artifact_id = pre_id;
                        job.pre_restore_summary = pre_summary;
                    }
                    return;
                }

                let _ = db::record_backup_audit(
                    &app.db,
                    BackupAuditInsert {
                        created_at: chrono::Utc::now().timestamp(),
                        actor_user_id,
                        action: BackupAuditAction::RestoreFailed,
                        core_schema_version: Some(db::CORE_SCHEMA_VERSION),
                        guild_schema_versions: BTreeMap::new(),
                        archive_checksum: None,
                        outcome: BackupAuditOutcome::Failed,
                        detail: Some(msg.clone()),
                    },
                )
                .await;
                let mut jobs = state.jobs.lock();
                if let Some(job) = jobs.get_mut(&job_id) {
                    job.state = "failed".to_owned();
                    job.phase = "failed".to_owned();
                    job.message =
                        "Restore failed; automatic rollback verified and live database was protected."
                            .to_owned();
                    job.error = Some(msg);
                    job.pre_restore_artifact_id = pre_id;
                    job.pre_restore_summary = pre_summary;
                }
            }
        }
    }
}
