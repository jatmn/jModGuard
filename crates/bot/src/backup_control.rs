//! Bot-side owner backup write-pause, maintenance window, and dual-process
//! restore execution over the private writer link.

use crate::state::BotState;
use anyhow::{Context, Result, bail, ensure};
use jmodguard::backup::{
    ExportArtifactSummary, RestorePhase, apply_restore_to_deployment, base64_decode, base64_encode,
    deployment_archive_size_cap,
};
use jmodguard::db::{
    self, BackupAuditAction, BackupAuditInsert, BackupAuditOutcome, ControlOp, ControlReply,
};
use std::collections::{BTreeMap, HashMap};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const MAX_STAGED_SESSIONS: usize = 4;
const MAX_ARTIFACTS: usize = 6;
const MAX_READ_CHUNK: usize = 96 * 1024;
const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

struct StagedSession {
    path: PathBuf,
    total_bytes: u64,
    received_bytes: u64,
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
    root: PathBuf,
    staged: Mutex<HashMap<String, StagedSession>>,
    jobs: Mutex<HashMap<String, BotRestoreJob>>,
    active_restore: Mutex<Option<String>>,
    artifacts: Mutex<HashMap<String, StoredArtifact>>,
}

impl Default for BotBackupState {
    fn default() -> Self {
        let root = std::env::temp_dir().join(format!(
            "jmodguard-bot-backups-{}-{:016x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let _ = std::fs::create_dir_all(&root);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700));
        }
        Self {
            root,
            staged: Mutex::new(HashMap::new()),
            jobs: Mutex::new(HashMap::new()),
            active_restore: Mutex::new(None),
            artifacts: Mutex::new(HashMap::new()),
        }
    }
}

impl Drop for BotBackupState {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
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

async fn drain_bot_inflight(app: &BotState) {
    let deadline = Instant::now() + DRAIN_TIMEOUT;
    while app.activation.moderation_depth() > 0 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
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
        ControlOp::BackupPauseWrites { for_restore } => {
            app.activation.set_backup_paused(true);
            drain_bot_inflight(app).await;
            if for_restore {
                jmodguard::set_process_ready(false);
            }
            if let Err(error) = app.db.set_restore_fence(true).await {
                app.activation.set_backup_paused(false);
                if for_restore {
                    jmodguard::set_process_ready(true);
                }
                return Err(error);
            }
            Ok(ControlReply::Saved {
                body: serde_json::json!({ "paused": true, "for_restore": for_restore }),
            })
        }
        ControlOp::BackupResumeWrites {
            reload_after_restore,
        } => {
            let _ = app.db.set_restore_fence(false).await;
            if reload_after_restore {
                app.tenant.clear_handle_cache().await;
                let _ = app.tenant.raise_held_writer_epoch().await;
                app.invalidate_configs();
                jmodguard::set_process_ready(true);
            }
            app.activation.set_backup_paused(false);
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
            let mut staged = state.staged.lock().unwrap_or_else(|e| e.into_inner());
            ensure!(
                staged.len() < MAX_STAGED_SESSIONS || staged.contains_key(&session_id),
                "too many staged backup uploads"
            );
            let path = state.root.join(format!("stage-{session_id}.jmgbak"));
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
            let mut staged = state.staged.lock().unwrap_or_else(|e| e.into_inner());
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
            Ok(ControlReply::Saved {
                body: serde_json::json!({ "received_bytes": entry.received_bytes }),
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
            let staged_path = {
                let mut staged = state.staged.lock().unwrap_or_else(|e| e.into_inner());
                let entry = staged
                    .remove(&session_id)
                    .context("unknown backup staging session")?;
                if entry.received_bytes != entry.total_bytes {
                    let _ = std::fs::remove_file(&entry.path);
                    bail!("staged backup upload is incomplete");
                }
                entry.path
            };
            let job_id = format!("bot-restore-{:016x}", rand::random::<u64>());
            {
                let mut active = state
                    .active_restore
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                ensure!(
                    active.is_none(),
                    "another database restore is already running"
                );
                *active = Some(job_id.clone());
            }
            {
                let mut jobs = state.jobs.lock().unwrap_or_else(|e| e.into_inner());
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
            let jobs = state.jobs.lock().unwrap_or_else(|e| e.into_inner());
            let job = jobs.get(&job_id).context("unknown backup restore job")?;
            Ok(ControlReply::Unchanged {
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
            })
        }
        ControlOp::BackupStageReadArtifact {
            artifact_id,
            offset,
            max_bytes,
        } => {
            ensure!(valid_id(&artifact_id), "invalid artifact id");
            let (path, size) = {
                let artifacts = state.artifacts.lock().unwrap_or_else(|e| e.into_inner());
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
}

impl Drop for BotMaintenanceGuard {
    fn drop(&mut self) {
        jmodguard::set_process_ready(true);
        self.app.activation.set_backup_paused(false);
        *self
            .state
            .active_restore
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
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
    let _guard = BotMaintenanceGuard {
        app: Arc::clone(&app),
        state: Arc::clone(&state),
    };
    let artifact_id = format!("pre-restore-{:016x}", rand::random::<u64>());
    let pre_restore_path = state.root.join(format!("{artifact_id}.jmgbak"));
    let started_at = chrono::Utc::now().timestamp();

    // Enter maintenance: pause bot writes, drain moderation, mark process unready, arm restore_fence.
    app.activation.set_backup_paused(true);
    drain_bot_inflight(&app).await;
    jmodguard::set_process_ready(false);
    let _ = app.db.set_restore_fence(true).await;

    let result = apply_restore_to_deployment(
        &app.db,
        &app.tenant,
        &staged_path,
        &pre_restore_path,
        password.as_deref(),
        &app.cfg.bot.default_prefix,
        app.cfg
            .bot
            .retention_days
            .unwrap_or_else(|| jmodguard::types::GuildSettings::default().retention_days),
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
            let mut jobs = state.jobs.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(job) = jobs.get_mut(&job_id) {
                job.phase = phase_str.to_owned();
                job.message = msg.to_owned();
            }
        },
    )
    .await;

    let _ = std::fs::remove_file(&staged_path);

    // Ensure restore_fence is cleared and bot state is refreshed before resuming!
    let _ = app.db.set_restore_fence(false).await;
    app.tenant.clear_handle_cache().await;
    let _ = app.tenant.raise_held_writer_epoch().await;
    app.invalidate_configs();
    jmodguard::set_process_ready(true);
    app.activation.set_backup_paused(false);

    match result {
        Ok(outcome) => {
            // Register verified pre-restore backup for owner download.
            {
                let mut artifacts = state.artifacts.lock().unwrap_or_else(|e| e.into_inner());
                while artifacts.len() >= MAX_ARTIFACTS {
                    if let Some(key) = artifacts.keys().next().cloned()
                        && let Some(old) = artifacts.remove(&key)
                    {
                        let _ = std::fs::remove_file(&old.path);
                    }
                }
                artifacts.insert(
                    artifact_id.clone(),
                    StoredArtifact {
                        path: pre_restore_path,
                        size: outcome.pre_restore_backup.archive_bytes,
                    },
                );
            }
            // Record durable restore_started + restore_succeeded audit entries in the restored DB.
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
            let mut jobs = state.jobs.lock().unwrap_or_else(|e| e.into_inner());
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
            let msg = format!("{error:#}");
            let pre_exists = pre_restore_path.exists();
            let pre_id = if pre_exists {
                let size = std::fs::metadata(&pre_restore_path)
                    .map(|m| m.len())
                    .unwrap_or(0);
                let mut artifacts = state.artifacts.lock().unwrap_or_else(|e| e.into_inner());
                artifacts.insert(
                    artifact_id.clone(),
                    StoredArtifact {
                        path: pre_restore_path,
                        size,
                    },
                );
                Some(artifact_id)
            } else {
                None
            };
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
            let mut jobs = state.jobs.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(job) = jobs.get_mut(&job_id) {
                job.state = "failed".to_owned();
                job.phase = "failed".to_owned();
                job.message = "Restore failed; live database was protected.".to_owned();
                job.error = Some(msg);
                job.pre_restore_artifact_id = pre_id;
            }
        }
    }

    *state
        .active_restore
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = None;
}
