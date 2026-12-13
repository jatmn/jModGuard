//! Owner-only Administration database backup export and restore routes.
//!
//! All routes require the configured bot owner (`session_owner`) and a trusted
//! web origin (`trusted_web_origin`), rejecting non-owners, system admins,
//! Discord server admins, and View as… preview sessions. Uploads and downloads
//! are streamed with bounded memory and explicit size caps.

use super::state::ApiState;
use super::{session_owner, trusted_web_origin};
use axum::Json;
use axum::body::{Body, Bytes, HttpBody};
use axum::extract::{Path, State};
use axum::http::header::{
    CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_TYPE, RETRY_AFTER, VARY,
};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use http_body::Frame;
use jmodguard::backup::{
    BackupPreview, ExportArtifactSummary, ExportOptions, RestorePhase, apply_restore_to_deployment,
    base64_decode, base64_encode, deployment_archive_size_cap, export_deployment_to_file,
    peek_archive_encryption, preview_restore_archive, sha256_file_hex,
};
use jmodguard::db::{
    self, BackupAuditAction, BackupAuditInsert, BackupAuditOutcome, ControlOp, ControlReply,
    DEFAULT_BACKUP_AUDIT_LIMIT, UpdateControl,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context as TaskContext, Poll};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tower_sessions::Session;

const STREAM_CHUNK_BYTES: usize = 64 * 1024;
const PREVIEW_TTL: Duration = Duration::from_secs(30 * 60);
const MAX_ARTIFACTS: usize = 8;
const MAX_PREVIEWS: usize = 4;
const MAX_JOBS: usize = 16;

// Sliding-window rate limits per owner action category.
const EXPORT_WINDOW: Duration = Duration::from_secs(600);
const EXPORT_MAX_PER_WINDOW: usize = 6;
const DOWNLOAD_WINDOW: Duration = Duration::from_secs(600);
const DOWNLOAD_MAX_PER_WINDOW: usize = 20;
const RESTORE_PREVIEW_WINDOW: Duration = Duration::from_secs(600);
const RESTORE_PREVIEW_MAX_PER_WINDOW: usize = 10;
const RESTORE_APPLY_WINDOW: Duration = Duration::from_secs(900);
const RESTORE_APPLY_MAX_PER_WINDOW: usize = 3;

const X_BACKUP_SHA256: HeaderName = HeaderName::from_static("x-backup-sha256");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RateBucket {
    Export,
    Download,
    RestorePreview,
    RestoreApply,
}

#[derive(Default)]
struct RateLimiter {
    export: VecDeque<Instant>,
    download: VecDeque<Instant>,
    preview: VecDeque<Instant>,
    apply: VecDeque<Instant>,
}

impl RateLimiter {
    fn check(&mut self, bucket: RateBucket, now: Instant) -> Result<(), u64> {
        let (queue, window, limit) = match bucket {
            RateBucket::Export => (&mut self.export, EXPORT_WINDOW, EXPORT_MAX_PER_WINDOW),
            RateBucket::Download => (&mut self.download, DOWNLOAD_WINDOW, DOWNLOAD_MAX_PER_WINDOW),
            RateBucket::RestorePreview => (
                &mut self.preview,
                RESTORE_PREVIEW_WINDOW,
                RESTORE_PREVIEW_MAX_PER_WINDOW,
            ),
            RateBucket::RestoreApply => (
                &mut self.apply,
                RESTORE_APPLY_WINDOW,
                RESTORE_APPLY_MAX_PER_WINDOW,
            ),
        };
        while queue
            .front()
            .is_some_and(|at| now.saturating_duration_since(*at) >= window)
        {
            queue.pop_front();
        }
        if queue.len() >= limit {
            let retry_after = queue
                .front()
                .map(|oldest| {
                    window
                        .saturating_sub(now.saturating_duration_since(*oldest))
                        .as_secs()
                        .max(1)
                })
                .unwrap_or(60);
            return Err(retry_after);
        }
        queue.push_back(now);
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct BackupArtifactRecord {
    pub id: String,
    pub kind: String,
    pub filename: String,
    pub created_at: String,
    pub created_at_unix: i64,
    pub archive_bytes: u64,
    pub archive_sha256: String,
    pub encrypted: bool,
    pub core_schema_version: i64,
    pub guild_schema_versions: BTreeMap<String, i64>,
    pub evidence_included: bool,
    pub evidence_objects: u64,
}

#[derive(Clone)]
enum ArtifactStorage {
    LocalFile(PathBuf),
    BotRemote { artifact_id: String },
}

struct StoredArtifact {
    record: BackupArtifactRecord,
    storage: ArtifactStorage,
}

#[derive(Debug, Clone, Serialize)]
pub struct BackupJobSnapshot {
    pub id: String,
    pub kind: String,
    pub state: String,
    pub phase: String,
    pub message: String,
    pub started_at: i64,
    pub finished_at: Option<i64>,
    pub error: Option<String>,
    pub artifact: Option<BackupArtifactRecord>,
    pub pre_restore_artifact: Option<BackupArtifactRecord>,
}

struct StagedPreview {
    actor_user_id: u64,
    created_at: Instant,
    path: PathBuf,
    archive_sha256: String,
    archive_bytes: u64,
    encrypted: bool,
    /// Held strictly in server memory while staged; never serialized, persisted, or logged.
    password: Option<String>,
    preview: Option<BackupPreview>,
}

#[derive(Default)]
struct ManagerInner {
    active_job: Option<String>,
    /// Tracks `(api_job_id, bot_job_id, actor_i64)` whenever a read-only API
    /// loses contact with the bot writer during restore so subsequent overview
    /// or poll requests reconcile terminal status once the link recovers.
    pending_bot_restore: Option<(String, String, i64)>,
    jobs: HashMap<String, BackupJobSnapshot>,
    job_order: VecDeque<String>,
    artifacts: HashMap<String, StoredArtifact>,
    artifact_order: VecDeque<String>,
    previews: HashMap<String, StagedPreview>,
    rates: RateLimiter,
}

pub struct BackupManager {
    root: PathBuf,
    maintenance_active: AtomicBool,
    size_cap_override: parking_lot::Mutex<Option<u64>>,
    inner: parking_lot::Mutex<ManagerInner>,
    reconcile_lock: tokio::sync::Mutex<()>,
    job_notify: tokio::sync::Notify,
}

impl Default for BackupManager {
    fn default() -> Self {
        let root = std::env::temp_dir().join(format!(
            "jmodguard-api-backups-{}-{:016x}",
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
            maintenance_active: AtomicBool::new(false),
            size_cap_override: parking_lot::Mutex::new(None),
            inner: parking_lot::Mutex::new(ManagerInner::default()),
            reconcile_lock: tokio::sync::Mutex::new(()),
            job_notify: tokio::sync::Notify::new(),
        }
    }
}

impl Drop for BackupManager {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl BackupManager {
    pub fn is_maintenance_active(&self) -> bool {
        self.maintenance_active.load(Ordering::Acquire)
    }

    pub fn set_maintenance_active(&self, active: bool) {
        self.maintenance_active.store(active, Ordering::Release);
    }

    #[cfg(test)]
    pub fn set_size_cap_override_for_test(&self, cap: Option<u64>) {
        *self.size_cap_override.lock() = cap;
    }

    fn effective_size_cap(&self, configured_stores: usize) -> u64 {
        self.size_cap_override
            .lock()
            .unwrap_or_else(|| deployment_archive_size_cap(configured_stores))
    }

    fn register_artifact(&self, record: BackupArtifactRecord, storage: ArtifactStorage) {
        let mut inner = self.inner.lock();
        let id = record.id.clone();
        while inner.artifact_order.len() >= MAX_ARTIFACTS {
            // Prefer evicting oldest manual exports before pre-restore backups.
            let evict_idx = inner
                .artifact_order
                .iter()
                .position(|candidate| {
                    inner
                        .artifacts
                        .get(candidate)
                        .is_some_and(|a| a.record.kind != "pre_restore")
                })
                .unwrap_or(0);
            if let Some(old_id) = inner.artifact_order.remove(evict_idx)
                && let Some(old) = inner.artifacts.remove(&old_id)
                && let ArtifactStorage::LocalFile(path) = old.storage
            {
                let _ = std::fs::remove_file(path);
            }
        }
        inner.artifact_order.push_back(id.clone());
        inner
            .artifacts
            .insert(id, StoredArtifact { record, storage });
    }

    fn record_job(&self, job: BackupJobSnapshot) {
        let mut inner = self.inner.lock();
        let id = job.id.clone();
        if !inner.jobs.contains_key(&id) {
            while inner.job_order.len() >= MAX_JOBS {
                if let Some(old) = inner.job_order.pop_front() {
                    inner.jobs.remove(&old);
                }
            }
            inner.job_order.push_back(id.clone());
        }
        inner.jobs.insert(id, job);
    }

    fn update_job(&self, id: &str, update: impl FnOnce(&mut BackupJobSnapshot)) {
        let mut inner = self.inner.lock();
        if let Some(job) = inner.jobs.get_mut(id) {
            update(job);
        }
        drop(inner);
        self.job_notify.notify_waiters();
    }

    /// Wait without sleep polling until a background backup/restore job reaches
    /// a terminal state (`succeeded` or `failed`).
    pub async fn wait_for_job_finished(&self, id: &str) -> Option<BackupJobSnapshot> {
        loop {
            let notified = self.job_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let current = self.inner.lock().jobs.get(id).cloned();
            match current {
                Some(job) if job.state != "running" => return Some(job),
                None => return None,
                Some(_) => notified.await,
            }
        }
    }

    fn prune_expired_previews(inner: &mut ManagerInner, now: Instant) {
        let expired: Vec<String> = inner
            .previews
            .iter()
            .filter(|(_, p)| now.saturating_duration_since(p.created_at) >= PREVIEW_TTL)
            .map(|(k, _)| k.clone())
            .collect();
        for key in expired {
            if let Some(old) = inner.previews.remove(&key) {
                let _ = std::fs::remove_file(old.path);
            }
        }
    }
}

/// Middleware that refuses ready traffic on non-backup `/api/*` routes while a
/// destructive database restore maintenance window is active.
pub async fn maintenance_middleware(
    State(app): State<Arc<ApiState>>,
    request: axum::http::Request<Body>,
    next: axum::middleware::Next,
) -> Response {
    if app.backups.is_maintenance_active() {
        let path = request.uri().path();
        let allowed_during_maintenance = path == "/health"
            || path == "/health/"
            || path.starts_with("/api/owner/backups")
            || path.starts_with("/api/legal")
            || path == "/login"
            || path == "/oauth/callback"
            || path == "/administration"
            || path == "/administration/index.html"
            || path == "/administration.js"
            || path == "/webui-runtime.js"
            || path == "/style.css";
        if !allowed_during_maintenance && path.starts_with("/api/") {
            let mut response = (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({
                    "error": "maintenance in progress: database restore is running",
                    "code": "restore_maintenance",
                })),
            )
                .into_response();
            response
                .headers_mut()
                .insert(RETRY_AFTER, HeaderValue::from_static("5"));
            return response;
        }
    }
    next.run(request).await
}

pub struct BackupErrorResponse(Box<Response>);

impl IntoResponse for BackupErrorResponse {
    fn into_response(self) -> Response {
        *self.0
    }
}

type JsonReply<T> = Result<Json<T>, BackupErrorResponse>;

fn json_error(status: StatusCode, message: impl Into<String>) -> BackupErrorResponse {
    BackupErrorResponse(Box::new(
        (status, Json(json!({ "error": message.into() }))).into_response(),
    ))
}

fn rate_limited(retry_after: u64) -> BackupErrorResponse {
    let mut response = (
        StatusCode::TOO_MANY_REQUESTS,
        Json(json!({
            "error": format!("too many backup requests; retry after {retry_after} seconds"),
            "code": "backup_rate_limited",
            "retry_after": retry_after,
        })),
    )
        .into_response();
    if let Ok(val) = HeaderValue::from_str(&retry_after.to_string()) {
        response.headers_mut().insert(RETRY_AFTER, val);
    }
    BackupErrorResponse(Box::new(response))
}

async fn authorize(
    app: &Arc<ApiState>,
    session: &Session,
    headers: &HeaderMap,
) -> Result<u64, BackupErrorResponse> {
    let auth = match session_owner(app, session).await {
        Ok(auth) => auth,
        Err(failure) if failure.0.is::<super::SessionStoreUnavailable>() => {
            return Err(json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "session store unavailable",
            ));
        }
        Err(failure) if failure.0.is::<super::AuthLost>() => {
            return Err(BackupErrorResponse(Box::new(
                (
                    StatusCode::UNAUTHORIZED,
                    Json(json!({"error": "discord authorization failed", "code": "auth_lost"})),
                )
                    .into_response(),
            )));
        }
        Err(failure) if failure.0.is::<super::NotAuthenticated>() => {
            return Err(json_error(StatusCode::UNAUTHORIZED, "sign in required"));
        }
        Err(_) => return Err(json_error(StatusCode::FORBIDDEN, "bot owner required")),
    };
    if !trusted_web_origin(&app.cfg, headers) {
        return Err(json_error(
            StatusCode::FORBIDDEN,
            "untrusted request origin",
        ));
    }
    Ok(auth.discord_user_id())
}

async fn write_audit(app: &Arc<ApiState>, actor_user_id: u64, entry: BackupAuditInsert) {
    let actor_i64 = i64::try_from(actor_user_id).unwrap_or(0);
    let result = if app.db.is_read_only() {
        app.commit_actor(actor_i64, ControlOp::RecordBackupAudit { entry })
            .await
            .map(|_| ())
    } else {
        db::record_backup_audit(&app.db, entry).await.map(|_| ())
    };
    if let Err(error) = result {
        tracing::warn!("backup audit row could not be persisted: {error:#}");
    }
}

async fn active_upgrade_in_progress(app: &ApiState) -> bool {
    match UpdateControl::from_application(&app.db).upgrade().await {
        Ok(Some(op)) => !matches!(
            op.phase,
            db::UpgradePhase::Complete | db::UpgradePhase::Aborted
        ),
        _ => false,
    }
}

fn format_artifact_record(
    id: String,
    kind: &str,
    summary: &ExportArtifactSummary,
) -> BackupArtifactRecord {
    let short_sha = summary
        .archive_sha256
        .get(..12)
        .unwrap_or(&summary.archive_sha256);
    let prefix = if kind == "pre_restore" {
        "jmodguard-pre-restore"
    } else {
        "jmodguard-backup"
    };
    let filename = format!("{prefix}-{}-{short_sha}.jmgbak", summary.created_at_unix);
    BackupArtifactRecord {
        id,
        kind: kind.to_owned(),
        filename,
        created_at: summary.created_at.clone(),
        created_at_unix: summary.created_at_unix,
        archive_bytes: summary.archive_bytes,
        archive_sha256: summary.archive_sha256.clone(),
        encrypted: summary.encrypted,
        core_schema_version: summary.core_schema_version,
        guild_schema_versions: summary.guild_schema_versions.clone(),
        evidence_included: summary.evidence_included,
        evidence_objects: summary.evidence_objects,
    }
}

fn register_pre_restore_from_poll(
    app: &ApiState,
    poll: &serde_json::Value,
) -> Option<BackupArtifactRecord> {
    poll["pre_restore_artifact_id"]
        .as_str()
        .and_then(|bot_art_id| {
            let summary: ExportArtifactSummary =
                serde_json::from_value(poll["pre_restore_summary"].clone()).ok()?;
            let local_id = format!("pre-{:016x}", rand::random::<u64>());
            let rec = format_artifact_record(local_id, "pre_restore", &summary);
            app.backups.register_artifact(
                rec.clone(),
                ArtifactStorage::BotRemote {
                    artifact_id: bot_art_id.to_owned(),
                },
            );
            Some(rec)
        })
}

async fn fail_restore_preview(
    app: &Arc<ApiState>,
    actor: u64,
    staged_path: &std::path::Path,
    archive_sha256: String,
    error: anyhow::Error,
) -> BackupErrorResponse {
    let _ = std::fs::remove_file(staged_path);
    write_audit(
        app,
        actor,
        BackupAuditInsert {
            created_at: chrono::Utc::now().timestamp(),
            actor_user_id: i64::try_from(actor).unwrap_or(0),
            action: BackupAuditAction::RestorePreviewed,
            core_schema_version: None,
            guild_schema_versions: BTreeMap::new(),
            archive_checksum: Some(archive_sha256),
            outcome: BackupAuditOutcome::Failed,
            detail: Some(format!("{error:#}")),
        },
    )
    .await;
    json_error(StatusCode::BAD_REQUEST, format!("{error:#}"))
}

/// Reconcile a previously `unknown` bot restore job once the writer link recovers.
/// Serialized by `reconcile_lock` and matched strictly against the exact job ID so
/// a delayed status response can never clear maintenance for a newer restore.
async fn reconcile_pending_bot_restore(app: &Arc<ApiState>) {
    let _reconcile_guard = app.backups.reconcile_lock.lock().await;
    let pending = app.backups.inner.lock().pending_bot_restore.clone();
    let Some((api_job_id, bot_job_id, actor_i64)) = pending else {
        return;
    };
    let Ok((_, poll)) = app
        .commit_json_actor(
            actor_i64,
            ControlOp::BackupStagePoll {
                job_id: bot_job_id.clone(),
            },
        )
        .await
    else {
        return;
    };
    let still_current = app
        .backups
        .inner
        .lock()
        .pending_bot_restore
        .as_ref()
        .is_some_and(|(cur_api, cur_bot, _)| cur_api == &api_job_id && cur_bot == &bot_job_id);
    if !still_current {
        return;
    }
    let state = poll["state"].as_str().unwrap_or("running");
    let phase = poll["phase"].as_str().unwrap_or("running");
    let message = poll["message"].as_str().unwrap_or("Restoring database");
    if state == "running" {
        app.backups.update_job(&api_job_id, |job| {
            job.state = "running".to_owned();
            job.phase = phase.to_owned();
            job.message = message.to_owned();
        });
        return;
    }
    if state == "not_started" {
        if let Some(session_id) = bot_job_id.strip_prefix("bot-restore-") {
            let _ = app
                .commit_actor(
                    actor_i64,
                    ControlOp::BackupStageAbort {
                        session_id: session_id.to_owned(),
                    },
                )
                .await;
        }
        let finished_at = chrono::Utc::now().timestamp();
        app.backups.inner.lock().pending_bot_restore = None;
        app.backups.set_maintenance_active(false);
        app.backups.update_job(&api_job_id, |job| {
            job.state = "failed".to_owned();
            job.phase = "failed".to_owned();
            job.message =
                "Restore did not start on the bot writer; live database was not modified."
                    .to_owned();
            job.finished_at = Some(finished_at);
            job.error = Some("apply request was not received by the bot writer".to_owned());
        });
        return;
    }
    if matches!(state, "succeeded" | "failed" | "recovery_required") {
        let pre_record = register_pre_restore_from_poll(app, &poll);
        let finished_at = chrono::Utc::now().timestamp();
        app.backups.inner.lock().pending_bot_restore = None;
        match state {
            "succeeded" => {
                app.tenant.clear_handle_cache().await;
                let _ = app.poll_config_version().await;
                app.backups.set_maintenance_active(false);
                app.backups.update_job(&api_job_id, |job| {
                    job.state = "succeeded".to_owned();
                    job.phase = "complete".to_owned();
                    job.message =
                        "Database restore and post-restore bootstrap completed successfully."
                            .to_owned();
                    job.finished_at = Some(finished_at);
                    job.error = None;
                    job.pre_restore_artifact = pre_record;
                });
            }
            "failed" => {
                app.tenant.clear_handle_cache().await;
                let _ = app.poll_config_version().await;
                app.backups.set_maintenance_active(false);
                let err_msg = poll["error"]
                    .as_str()
                    .unwrap_or("bot restore failed")
                    .to_owned();
                app.backups.update_job(&api_job_id, |job| {
                    job.state = "failed".to_owned();
                    job.phase = "failed".to_owned();
                    job.message =
                        "Database restore failed; live data was verified intact.".to_owned();
                    job.finished_at = Some(finished_at);
                    job.error = Some(err_msg);
                    job.pre_restore_artifact = pre_record;
                });
            }
            _ => {
                let err_msg = poll["error"]
                    .as_str()
                    .unwrap_or("bot restore and rollback failed")
                    .to_owned();
                app.backups.update_job(&api_job_id, |job| {
                    job.state = "recovery_required".to_owned();
                    job.phase = "recovery_required".to_owned();
                    job.message = recovery_required_message(pre_record.is_some()).to_owned();
                    job.finished_at = Some(finished_at);
                    job.error = Some(err_msg);
                    job.pre_restore_artifact = pre_record;
                });
            }
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct BackupConfiguredStore {
    pub store_id: String,
    pub policy: jmodguard::backup::StorePolicyWire,
    pub schema_version: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct BackupDeploymentInfo {
    pub core_schema_family: &'static str,
    pub core_schema_version: i64,
    pub guild_schema_family: &'static str,
    pub guild_schema_version: i64,
    pub remote_database: bool,
    pub evidence_backend: &'static str,
    pub evidence_enabled: bool,
    pub configured_stores: Vec<BackupConfiguredStore>,
    pub size_cap_bytes: u64,
    pub maintenance_active: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct BackupsOverview {
    pub deployment: BackupDeploymentInfo,
    pub active_job: Option<BackupJobSnapshot>,
    pub jobs: Vec<BackupJobSnapshot>,
    pub artifacts: Vec<BackupArtifactRecord>,
    pub audit: Vec<db::BackupAuditEntry>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BackupJobResponse {
    pub job: BackupJobSnapshot,
}

#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum BackupRestorePreviewResponse {
    Encrypted {
        preview_id: String,
        encrypted: bool,
        needs_password: bool,
        archive_sha256: String,
        archive_bytes: u64,
    },
    Plain {
        preview_id: String,
        encrypted: bool,
        needs_password: bool,
        preview: Box<BackupPreview>,
    },
}

#[derive(Debug, Clone, Serialize)]
pub struct BackupRestoreUnlockResponse {
    pub preview_id: String,
    pub encrypted: bool,
    pub needs_password: bool,
    pub preview: BackupPreview,
}

#[derive(Debug, Clone, Serialize)]
pub struct BackupRestoreCancelResponse {
    pub cancelled: bool,
}

/// `POST /api/owner/backups` — Owner backup overview, active job, downloadable
/// archives (including automatic pre-restore backups), and durable audit log.
pub async fn overview(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
) -> JsonReply<BackupsOverview> {
    let _actor = authorize(&app, &session, &headers).await?;
    reconcile_pending_bot_restore(&app).await;
    let stores = app.tenant.configured_stores();
    let size_cap = app.backups.effective_size_cap(stores.len());
    let audit = db::list_backup_audit(&app.db, DEFAULT_BACKUP_AUDIT_LIMIT)
        .await
        .unwrap_or_default();
    let (active_job, recent_jobs, artifacts) = {
        let mut inner = app.backups.inner.lock();
        BackupManager::prune_expired_previews(&mut inner, Instant::now());
        let active = inner
            .active_job
            .as_ref()
            .and_then(|id| inner.jobs.get(id).cloned());
        let jobs: Vec<BackupJobSnapshot> = inner
            .job_order
            .iter()
            .rev()
            .filter_map(|id| inner.jobs.get(id).cloned())
            .take(10)
            .collect();
        let artifacts: Vec<BackupArtifactRecord> = inner
            .artifact_order
            .iter()
            .rev()
            .filter_map(|id| inner.artifacts.get(id).map(|a| a.record.clone()))
            .collect();
        (active, jobs, artifacts)
    };
    let configured_stores: Vec<BackupConfiguredStore> = stores
        .iter()
        .map(|s| BackupConfiguredStore {
            store_id: s.id().as_str().to_owned(),
            policy: s.policy().into(),
            schema_version: db::guild_data::SCHEMA_VERSION,
        })
        .collect();
    let overview = BackupsOverview {
        deployment: BackupDeploymentInfo {
            core_schema_family: db::CORE_SCHEMA_FAMILY,
            core_schema_version: db::CORE_SCHEMA_VERSION,
            guild_schema_family: db::guild_data::GUILD_SCHEMA_FAMILY,
            guild_schema_version: db::guild_data::SCHEMA_VERSION,
            remote_database: app.db.is_remote(),
            evidence_backend: app.tenant.evidence_backend_kind(),
            evidence_enabled: app.tenant.evidence_enabled(),
            configured_stores,
            size_cap_bytes: size_cap,
            maintenance_active: app.backups.is_maintenance_active(),
        },
        active_job,
        jobs: recent_jobs,
        artifacts,
        audit,
    };
    Ok(Json(overview))
}

#[derive(Deserialize, Default)]
pub struct ExportRequest {
    #[serde(default = "default_true")]
    pub include_evidence: bool,
    #[serde(default)]
    pub password: Option<String>,
}

fn default_true() -> bool {
    true
}

/// `POST /api/owner/backups/export` — Pause writes, create a complete logical
/// backup archive on disk, resume writes, and return the job snapshot.
pub async fn start_export(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
    Json(input): Json<ExportRequest>,
) -> JsonReply<BackupJobResponse> {
    let actor = authorize(&app, &session, &headers).await?;
    if let Err(retry) = app
        .backups
        .inner
        .lock()
        .rates
        .check(RateBucket::Export, Instant::now())
    {
        return Err(rate_limited(retry));
    }
    if app.backups.is_maintenance_active() || active_upgrade_in_progress(&app).await {
        return Err(json_error(
            StatusCode::CONFLICT,
            "cannot export while a restore or database migration/upgrade is in progress",
        ));
    }
    if app.db.is_restore_fenced().await.unwrap_or(false) {
        return Err(json_error(
            StatusCode::CONFLICT,
            "cannot export while the database restore fence is active",
        ));
    }

    let password = input
        .password
        .map(|p| p.trim_end_matches(['\r', '\n']).to_owned())
        .filter(|p| !p.is_empty());

    let job_id = format!("export-{:016x}", rand::random::<u64>());
    let now_unix = chrono::Utc::now().timestamp();
    {
        let mut inner = app.backups.inner.lock();
        if inner.active_job.is_some() {
            return Err(json_error(
                StatusCode::CONFLICT,
                "another backup or restore job is already running",
            ));
        }
        inner.active_job = Some(job_id.clone());
    }
    let initial = BackupJobSnapshot {
        id: job_id.clone(),
        kind: "export".to_owned(),
        state: "running".to_owned(),
        phase: "pausing_writes".to_owned(),
        message: "Pausing writes to export a consistent backup snapshot".to_owned(),
        started_at: now_unix,
        finished_at: None,
        error: None,
        artifact: None,
        pre_restore_artifact: None,
    };
    app.backups.record_job(initial.clone());

    let app_bg = Arc::clone(&app);
    let job_id_bg = job_id.clone();
    let include_evidence = input.include_evidence;
    tokio::spawn(async move {
        run_export_job(app_bg, job_id_bg, actor, include_evidence, password).await;
    });

    Ok(Json(BackupJobResponse { job: initial }))
}

struct ActiveJobGuard {
    app: Arc<ApiState>,
    clear_maintenance: bool,
}

impl Drop for ActiveJobGuard {
    fn drop(&mut self) {
        if self.clear_maintenance {
            self.app.backups.set_maintenance_active(false);
        }
        self.app.backups.inner.lock().active_job = None;
    }
}

async fn run_export_job(
    app: Arc<ApiState>,
    job_id: String,
    actor: u64,
    include_evidence: bool,
    password: Option<String>,
) {
    let _guard = ActiveJobGuard {
        app: Arc::clone(&app),
        clear_maintenance: false,
    };
    let actor_i64 = i64::try_from(actor).unwrap_or(0);
    let artifact_id = format!("bak-{:016x}", rand::random::<u64>());
    let dest_path = app.backups.root.join(format!("{artifact_id}.jmgbak"));

    // Pause writes while exporting so core, guild stores, and evidence are consistent,
    // without setting maintenance_active (ordinary dashboard read traffic stays open).
    // Require a confirmed pause before snapshotting.
    let mut paused_via_bot = false;
    let mut fenced_locally = false;
    let pause_result: Result<(), String> = if app.has_writer() {
        match app
            .commit_actor(
                actor_i64,
                ControlOp::BackupPauseWrites { for_restore: false },
            )
            .await
        {
            Ok(ControlReply::Saved { .. }) => {
                paused_via_bot = true;
                Ok(())
            }
            Ok(ControlReply::Failed { message, .. }) => {
                Err(format!("bot writer refused backup write pause: {message}"))
            }
            Ok(_) => Err("bot writer did not confirm backup write pause".to_owned()),
            Err(error) => Err(format!("could not pause bot writes for export: {error:#}")),
        }
    } else if !app.db.is_read_only() {
        match app.db.set_restore_fence(true).await {
            Ok(()) => {
                fenced_locally = true;
                Ok(())
            }
            Err(error) => Err(format!(
                "could not pause local writes for export: {error:#}"
            )),
        }
    } else {
        Err(
            "read-only API requires an active bot writer link to pause writes for export"
                .to_owned(),
        )
    };

    if let Err(pause_error) = pause_result {
        let finished_at = chrono::Utc::now().timestamp();
        write_audit(
            &app,
            actor,
            BackupAuditInsert {
                created_at: finished_at,
                actor_user_id: actor_i64,
                action: BackupAuditAction::ExportCreated,
                core_schema_version: Some(db::CORE_SCHEMA_VERSION),
                guild_schema_versions: BTreeMap::new(),
                archive_checksum: None,
                outcome: BackupAuditOutcome::Failed,
                detail: Some(pause_error.clone()),
            },
        )
        .await;
        app.backups.update_job(&job_id, |job| {
            job.state = "failed".to_owned();
            job.phase = "failed".to_owned();
            job.message = "Backup export aborted because writes could not be paused.".to_owned();
            job.finished_at = Some(finished_at);
            job.error = Some(pause_error);
        });
        return;
    }

    app.backups.update_job(&job_id, |job| {
        job.phase = "exporting".to_owned();
        job.message = "Exporting core database, guild stores, and evidence".to_owned();
    });

    let export_result = export_deployment_to_file(
        &app.db,
        &app.tenant,
        &dest_path,
        ExportOptions {
            include_evidence,
            password,
        },
    )
    .await;

    // Always resume writes before finishing and record/surface any resume failure.
    let mut resume_warning: Option<String> = None;
    if paused_via_bot {
        match app
            .commit_actor(
                actor_i64,
                ControlOp::BackupResumeWrites {
                    reload_after_restore: false,
                },
            )
            .await
        {
            Ok(ControlReply::Saved { .. }) => {}
            Ok(ControlReply::Failed { message, .. }) => {
                tracing::error!("bot writer failed to resume writes after export: {message}");
                resume_warning = Some(format!("write resume failed: {message}"));
            }
            Ok(_) => {
                tracing::error!("bot writer did not confirm write resume after export");
                resume_warning = Some("write resume was not confirmed by bot writer".to_owned());
            }
            Err(error) => {
                tracing::error!("failed to resume bot writes after export: {error:#}");
                resume_warning = Some(format!("write resume error: {error:#}"));
            }
        }
    } else if fenced_locally && let Err(error) = app.db.set_restore_fence(false).await {
        tracing::error!("failed to clear local restore fence after export: {error:#}");
        resume_warning = Some(format!("failed to clear restore fence: {error:#}"));
    }

    let finished_at = chrono::Utc::now().timestamp();
    match export_result {
        Ok(summary) => {
            let record = format_artifact_record(artifact_id, "export", &summary);
            app.backups
                .register_artifact(record.clone(), ArtifactStorage::LocalFile(dest_path));
            let detail = match &resume_warning {
                Some(warn) => format!(
                    "size={} bytes, encrypted={}, evidence_included={}, evidence_objects={} ({warn})",
                    summary.archive_bytes,
                    summary.encrypted,
                    summary.evidence_included,
                    summary.evidence_objects
                ),
                None => format!(
                    "size={} bytes, encrypted={}, evidence_included={}, evidence_objects={}",
                    summary.archive_bytes,
                    summary.encrypted,
                    summary.evidence_included,
                    summary.evidence_objects
                ),
            };
            write_audit(
                &app,
                actor,
                BackupAuditInsert {
                    created_at: finished_at,
                    actor_user_id: actor_i64,
                    action: BackupAuditAction::ExportCreated,
                    core_schema_version: Some(summary.core_schema_version),
                    guild_schema_versions: summary.guild_schema_versions.clone(),
                    archive_checksum: Some(summary.archive_sha256.clone()),
                    outcome: BackupAuditOutcome::Success,
                    detail: Some(detail),
                },
            )
            .await;
            app.backups.update_job(&job_id, |job| {
                job.state = "succeeded".to_owned();
                job.phase = "complete".to_owned();
                job.message = match &resume_warning {
                    Some(warn) => {
                        format!(
                            "Backup archive is ready, but write resume reported an error: {warn}"
                        )
                    }
                    None => "Backup archive is ready to download.".to_owned(),
                };
                job.finished_at = Some(finished_at);
                job.artifact = Some(record);
            });
        }
        Err(error) => {
            let msg = format!("{error:#}");
            let _ = std::fs::remove_file(&dest_path);
            write_audit(
                &app,
                actor,
                BackupAuditInsert {
                    created_at: finished_at,
                    actor_user_id: actor_i64,
                    action: BackupAuditAction::ExportCreated,
                    core_schema_version: Some(db::CORE_SCHEMA_VERSION),
                    guild_schema_versions: BTreeMap::new(),
                    archive_checksum: None,
                    outcome: BackupAuditOutcome::Failed,
                    detail: Some(msg.clone()),
                },
            )
            .await;
            app.backups.update_job(&job_id, |job| {
                job.state = "failed".to_owned();
                job.phase = "failed".to_owned();
                job.message = "Backup export failed.".to_owned();
                job.finished_at = Some(finished_at);
                job.error = Some(msg);
            });
        }
    }

    app.backups.inner.lock().active_job = None;
}

/// `POST /api/owner/backups/jobs/{id}` — Poll an export or restore job.
pub async fn poll_job(
    State(app): State<Arc<ApiState>>,
    Path(id): Path<String>,
    session: Session,
    headers: HeaderMap,
) -> JsonReply<BackupJobResponse> {
    let _actor = authorize(&app, &session, &headers).await?;
    reconcile_pending_bot_restore(&app).await;
    let job = app
        .backups
        .inner
        .lock()
        .jobs
        .get(&id)
        .cloned()
        .ok_or_else(|| json_error(StatusCode::NOT_FOUND, "backup job not found"))?;
    Ok(Json(BackupJobResponse { job }))
}

struct ChannelStreamBody {
    rx: mpsc::Receiver<std::io::Result<Bytes>>,
}

impl ChannelStreamBody {
    fn new(rx: mpsc::Receiver<std::io::Result<Bytes>>) -> Self {
        Self { rx }
    }
}

impl HttpBody for ChannelStreamBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        match self.rx.poll_recv(cx) {
            Poll::Ready(Some(Ok(bytes))) => Poll::Ready(Some(Ok(Frame::data(bytes)))),
            Poll::Ready(Some(Err(err))) => Poll::Ready(Some(Err(axum::Error::new(err)))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }
}

/// `POST /api/owner/backups/{id}/download` — Stream a created backup or automatic
/// pre-restore backup archive directly from disk without buffering in memory.
pub async fn download(
    State(app): State<Arc<ApiState>>,
    Path(id): Path<String>,
    session: Session,
    headers: HeaderMap,
) -> Result<Response, BackupErrorResponse> {
    let actor = authorize(&app, &session, &headers).await?;
    if let Err(retry) = app
        .backups
        .inner
        .lock()
        .rates
        .check(RateBucket::Download, Instant::now())
    {
        return Err(rate_limited(retry));
    }
    let (record, storage) = {
        let inner = app.backups.inner.lock();
        let entry = inner
            .artifacts
            .get(&id)
            .ok_or_else(|| json_error(StatusCode::NOT_FOUND, "backup archive not found"))?;
        (entry.record.clone(), entry.storage.clone())
    };

    let (tx, rx) = mpsc::channel::<std::io::Result<Bytes>>(4);
    match storage {
        ArtifactStorage::LocalFile(path) => {
            if !path.exists() {
                return Err(json_error(
                    StatusCode::NOT_FOUND,
                    "backup archive file is no longer available",
                ));
            }
            tokio::task::spawn_blocking(move || {
                let mut file = match File::open(&path) {
                    Ok(f) => f,
                    Err(err) => {
                        let _ = tx.blocking_send(Err(err));
                        return;
                    }
                };
                let mut buf = vec![0u8; STREAM_CHUNK_BYTES];
                loop {
                    match file.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            if tx
                                .blocking_send(Ok(Bytes::copy_from_slice(&buf[..n])))
                                .is_err()
                            {
                                break;
                            }
                        }
                        Err(err) => {
                            let _ = tx.blocking_send(Err(err));
                            break;
                        }
                    }
                }
            });
        }
        ArtifactStorage::BotRemote { artifact_id } => {
            let app_stream = Arc::clone(&app);
            let actor_i64 = i64::try_from(actor).unwrap_or(0);
            tokio::spawn(async move {
                let mut offset = 0u64;
                loop {
                    let reply = app_stream
                        .commit_actor(
                            actor_i64,
                            ControlOp::BackupStageReadArtifact {
                                artifact_id: artifact_id.clone(),
                                offset,
                                max_bytes: STREAM_CHUNK_BYTES,
                            },
                        )
                        .await;
                    match reply {
                        Ok(ControlReply::Unchanged { body }) | Ok(ControlReply::Saved { body }) => {
                            let b64 = body["data_b64"].as_str().unwrap_or("");
                            let eof = body["eof"].as_bool().unwrap_or(true);
                            match base64_decode(b64) {
                                Ok(chunk) => {
                                    let len = chunk.len() as u64;
                                    if !chunk.is_empty()
                                        && tx.send(Ok(Bytes::from(chunk))).await.is_err()
                                    {
                                        break;
                                    }
                                    offset = offset.saturating_add(len);
                                    if eof || len == 0 {
                                        break;
                                    }
                                }
                                Err(err) => {
                                    let _ = tx
                                        .send(Err(std::io::Error::other(format!("{err:#}"))))
                                        .await;
                                    break;
                                }
                            }
                        }
                        Ok(ControlReply::Failed { message, .. }) => {
                            let _ = tx.send(Err(std::io::Error::other(message))).await;
                            break;
                        }
                        Err(err) => {
                            let _ = tx
                                .send(Err(std::io::Error::other(format!("{err:#}"))))
                                .await;
                            break;
                        }
                        _ => break,
                    }
                }
            });
        }
    }

    write_audit(
        &app,
        actor,
        BackupAuditInsert {
            created_at: chrono::Utc::now().timestamp(),
            actor_user_id: i64::try_from(actor).unwrap_or(0),
            action: BackupAuditAction::ExportDownloaded,
            core_schema_version: Some(record.core_schema_version),
            guild_schema_versions: record.guild_schema_versions.clone(),
            archive_checksum: Some(record.archive_sha256.clone()),
            outcome: BackupAuditOutcome::Success,
            detail: Some(format!("downloaded {} archive {}", record.kind, record.id)),
        },
    )
    .await;

    let mut response = Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "application/octet-stream")
        .header(
            CONTENT_DISPOSITION,
            format!("attachment; filename=\"{}\"", record.filename),
        )
        .header(CONTENT_LENGTH, record.archive_bytes.to_string())
        .header(X_BACKUP_SHA256, &record.archive_sha256)
        .header(CACHE_CONTROL, "private, no-store")
        .header(HeaderName::from_static("cdn-cache-control"), "no-store")
        .header(VARY, "Cookie")
        .body(Body::new(ChannelStreamBody::new(rx)))
        .map_err(|_| {
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "download response failed",
            )
        })?;
    // Ensure consistent no-store headers on streaming responses.
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
    Ok(response)
}

/// `POST /api/owner/backups/restore/preview` — Stream-upload an archive file
/// with explicit size-cap enforcement, verify integrity & schema compatibility,
/// and return a dry-run preview (or request password unlock if encrypted).
pub async fn restore_preview(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
    mut body: Body,
) -> JsonReply<BackupRestorePreviewResponse> {
    let actor = authorize(&app, &session, &headers).await?;
    if let Err(retry) = app
        .backups
        .inner
        .lock()
        .rates
        .check(RateBucket::RestorePreview, Instant::now())
    {
        return Err(rate_limited(retry));
    }

    let size_cap = app
        .backups
        .effective_size_cap(app.tenant.configured_stores().len());
    let preview_id = format!("prev-{:016x}", rand::random::<u64>());
    let staged_path = app.backups.root.join(format!("{preview_id}.upload"));

    // Stream request body directly to a private file while enforcing the size cap.
    let mut file = {
        let mut opts = OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        opts.open(&staged_path).map_err(|_| {
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "failed to stage backup upload",
            )
        })?
    };

    let mut total_bytes = 0u64;
    while let Some(frame_res) =
        std::future::poll_fn(|cx| HttpBody::poll_frame(Pin::new(&mut body), cx)).await
    {
        let frame = match frame_res {
            Ok(frame) => frame,
            Err(_) => {
                let _ = std::fs::remove_file(&staged_path);
                return Err(json_error(
                    StatusCode::BAD_REQUEST,
                    "backup upload stream was interrupted",
                ));
            }
        };
        if let Ok(chunk) = frame.into_data() {
            total_bytes = total_bytes.saturating_add(chunk.len() as u64);
            if total_bytes > size_cap {
                let _ = std::fs::remove_file(&staged_path);
                return Err(json_error(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    format!("uploaded backup exceeds deployment size cap ({size_cap} bytes)"),
                ));
            }
            if file.write_all(&chunk).is_err() {
                let _ = std::fs::remove_file(&staged_path);
                return Err(json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "failed writing uploaded backup",
                ));
            }
        }
    }
    if total_bytes == 0 {
        let _ = std::fs::remove_file(&staged_path);
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "uploaded backup is empty",
        ));
    }
    let _ = file.flush();
    drop(file);

    let (archive_sha256, archive_bytes) = match sha256_file_hex(&staged_path) {
        Ok(res) => res,
        Err(error) => {
            let _ = std::fs::remove_file(&staged_path);
            return Err(json_error(StatusCode::BAD_REQUEST, format!("{error:#}")));
        }
    };

    let encrypted = match peek_archive_encryption(&staged_path) {
        Ok(enc) => enc,
        Err(error) => {
            return Err(
                fail_restore_preview(&app, actor, &staged_path, archive_sha256, error).await,
            );
        }
    };

    let preview = if encrypted {
        None
    } else {
        match preview_restore_archive(&app.db, &app.tenant, &staged_path, None).await {
            Ok(p) => Some(p),
            Err(error) => {
                return Err(
                    fail_restore_preview(&app, actor, &staged_path, archive_sha256, error).await,
                );
            }
        }
    };

    if let Some(p) = &preview {
        let mut guild_vers = BTreeMap::new();
        for s in &p.guild_stores {
            guild_vers.insert(s.store_id.clone(), s.archive_version);
        }
        write_audit(
            &app,
            actor,
            BackupAuditInsert {
                created_at: chrono::Utc::now().timestamp(),
                actor_user_id: i64::try_from(actor).unwrap_or(0),
                action: BackupAuditAction::RestorePreviewed,
                core_schema_version: Some(p.core.archive_version),
                guild_schema_versions: guild_vers,
                archive_checksum: Some(p.archive_sha256.clone()),
                outcome: if p.compatible {
                    BackupAuditOutcome::Success
                } else {
                    BackupAuditOutcome::Failed
                },
                detail: p.refusal_reason.clone().or_else(|| {
                    Some(format!(
                        "compatible preview: core v{}, {} store(s), {} evidence object(s)",
                        p.core.archive_version,
                        p.guild_stores.len(),
                        p.evidence.object_count
                    ))
                }),
            },
        )
        .await;
    }

    {
        let mut inner = app.backups.inner.lock();
        BackupManager::prune_expired_previews(&mut inner, Instant::now());
        while inner.previews.len() >= MAX_PREVIEWS {
            if let Some(oldest) = inner
                .previews
                .iter()
                .min_by_key(|(_, p)| p.created_at)
                .map(|(k, _)| k.clone())
                && let Some(old) = inner.previews.remove(&oldest)
            {
                let _ = std::fs::remove_file(old.path);
            }
        }
        inner.previews.insert(
            preview_id.clone(),
            StagedPreview {
                actor_user_id: actor,
                created_at: Instant::now(),
                path: staged_path,
                archive_sha256: archive_sha256.clone(),
                archive_bytes,
                encrypted,
                password: None,
                preview: preview.clone(),
            },
        );
    }

    if let Some(preview) = preview {
        Ok(Json(BackupRestorePreviewResponse::Plain {
            preview_id,
            encrypted: false,
            needs_password: false,
            preview: Box::new(preview),
        }))
    } else {
        Ok(Json(BackupRestorePreviewResponse::Encrypted {
            preview_id,
            encrypted: true,
            needs_password: true,
            archive_sha256,
            archive_bytes,
        }))
    }
}

#[derive(Deserialize)]
pub struct UnlockRequest {
    pub preview_id: String,
    pub password: String,
}

/// `POST /api/owner/backups/restore/unlock` — Decrypt and validate a staged
/// encrypted backup upload without placing the password in headers, URLs, or logs.
pub async fn restore_unlock(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
    Json(input): Json<UnlockRequest>,
) -> JsonReply<BackupRestoreUnlockResponse> {
    let actor = authorize(&app, &session, &headers).await?;
    if let Err(retry) = app
        .backups
        .inner
        .lock()
        .rates
        .check(RateBucket::RestorePreview, Instant::now())
    {
        return Err(rate_limited(retry));
    }
    let (staged_path, archive_sha256) = {
        let mut inner = app.backups.inner.lock();
        BackupManager::prune_expired_previews(&mut inner, Instant::now());
        let entry = inner
            .previews
            .get(&input.preview_id)
            .filter(|p| p.actor_user_id == actor)
            .ok_or_else(|| {
                json_error(
                    StatusCode::NOT_FOUND,
                    "staged backup preview not found or expired",
                )
            })?;
        if !entry.encrypted {
            return Err(json_error(
                StatusCode::BAD_REQUEST,
                "staged backup archive is not encrypted",
            ));
        }
        (entry.path.clone(), entry.archive_sha256.clone())
    };

    let password = input.password.trim_end_matches(['\r', '\n']).to_owned();
    if password.is_empty() {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "archive password is required",
        ));
    }

    let preview =
        match preview_restore_archive(&app.db, &app.tenant, &staged_path, Some(&password)).await {
            Ok(p) => p,
            Err(error) => {
                write_audit(
                    &app,
                    actor,
                    BackupAuditInsert {
                        created_at: chrono::Utc::now().timestamp(),
                        actor_user_id: i64::try_from(actor).unwrap_or(0),
                        action: BackupAuditAction::RestorePreviewed,
                        core_schema_version: None,
                        guild_schema_versions: BTreeMap::new(),
                        archive_checksum: Some(archive_sha256),
                        outcome: BackupAuditOutcome::Failed,
                        detail: Some("encrypted backup unlock/validation failed".to_owned()),
                    },
                )
                .await;
                return Err(json_error(StatusCode::BAD_REQUEST, format!("{error:#}")));
            }
        };

    let mut guild_vers = BTreeMap::new();
    for s in &preview.guild_stores {
        guild_vers.insert(s.store_id.clone(), s.archive_version);
    }
    write_audit(
        &app,
        actor,
        BackupAuditInsert {
            created_at: chrono::Utc::now().timestamp(),
            actor_user_id: i64::try_from(actor).unwrap_or(0),
            action: BackupAuditAction::RestorePreviewed,
            core_schema_version: Some(preview.core.archive_version),
            guild_schema_versions: guild_vers,
            archive_checksum: Some(preview.archive_sha256.clone()),
            outcome: if preview.compatible {
                BackupAuditOutcome::Success
            } else {
                BackupAuditOutcome::Failed
            },
            detail: preview
                .refusal_reason
                .clone()
                .or_else(|| Some("encrypted archive unlocked and validated".to_owned())),
        },
    )
    .await;

    {
        let mut inner = app.backups.inner.lock();
        if let Some(entry) = inner.previews.get_mut(&input.preview_id) {
            entry.password = Some(password);
            entry.preview = Some(preview.clone());
        }
    }

    Ok(Json(BackupRestoreUnlockResponse {
        preview_id: input.preview_id,
        encrypted: true,
        needs_password: false,
        preview,
    }))
}

#[derive(Deserialize)]
pub struct CancelRestoreRequest {
    pub preview_id: String,
}

/// `POST /api/owner/backups/restore/cancel` — Discard a staged preview and
/// record a `restore_cancelled` audit row.
pub async fn restore_cancel(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
    Json(input): Json<CancelRestoreRequest>,
) -> JsonReply<BackupRestoreCancelResponse> {
    let actor = authorize(&app, &session, &headers).await?;
    let removed = {
        let mut inner = app.backups.inner.lock();
        let owned = inner
            .previews
            .get(&input.preview_id)
            .is_some_and(|p| p.actor_user_id == actor);
        if owned {
            inner.previews.remove(&input.preview_id)
        } else {
            None
        }
    };
    let Some(staged) = removed else {
        return Err(json_error(
            StatusCode::NOT_FOUND,
            "staged backup preview not found",
        ));
    };
    let _ = std::fs::remove_file(&staged.path);
    write_audit(
        &app,
        actor,
        BackupAuditInsert {
            created_at: chrono::Utc::now().timestamp(),
            actor_user_id: i64::try_from(actor).unwrap_or(0),
            action: BackupAuditAction::RestoreCancelled,
            core_schema_version: staged.preview.as_ref().map(|p| p.core.archive_version),
            guild_schema_versions: staged
                .preview
                .as_ref()
                .map(|p| {
                    p.guild_stores
                        .iter()
                        .map(|s| (s.store_id.clone(), s.archive_version))
                        .collect()
                })
                .unwrap_or_default(),
            archive_checksum: Some(staged.archive_sha256),
            outcome: BackupAuditOutcome::Cancelled,
            detail: Some("owner cancelled staged restore preview".to_owned()),
        },
    )
    .await;
    Ok(Json(BackupRestoreCancelResponse { cancelled: true }))
}

#[derive(Deserialize)]
pub struct ApplyRestoreRequest {
    pub preview_id: String,
    pub confirmation: String,
}

/// `POST /api/owner/backups/restore/apply` — Require exact typed confirmation,
/// enter maintenance, create an automatic pre-restore backup, apply the restore
/// with rollback protection, run normal bootstrap/migration, and exit maintenance.
pub async fn restore_apply(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
    Json(input): Json<ApplyRestoreRequest>,
) -> JsonReply<BackupJobResponse> {
    let actor = authorize(&app, &session, &headers).await?;
    if let Err(retry) = app
        .backups
        .inner
        .lock()
        .rates
        .check(RateBucket::RestoreApply, Instant::now())
    {
        return Err(rate_limited(retry));
    }
    if active_upgrade_in_progress(&app).await {
        return Err(json_error(
            StatusCode::CONFLICT,
            "cannot restore while a coordinated service upgrade is active",
        ));
    }

    let staged = {
        let mut inner = app.backups.inner.lock();
        BackupManager::prune_expired_previews(&mut inner, Instant::now());
        if inner.active_job.is_some() {
            return Err(json_error(
                StatusCode::CONFLICT,
                "another backup or restore operation is already in progress",
            ));
        }
        let Some(entry) = inner.previews.get(&input.preview_id) else {
            return Err(json_error(
                StatusCode::NOT_FOUND,
                "staged backup preview not found or expired; preview the archive again",
            ));
        };
        if entry.actor_user_id != actor {
            return Err(json_error(
                StatusCode::NOT_FOUND,
                "staged backup preview not found",
            ));
        }
        let Some(preview) = &entry.preview else {
            return Err(json_error(
                StatusCode::BAD_REQUEST,
                "unlock and preview the encrypted archive before applying restore",
            ));
        };
        if !preview.compatible {
            return Err(json_error(
                StatusCode::BAD_REQUEST,
                preview.refusal_reason.clone().unwrap_or_else(|| {
                    "backup archive is incompatible with this deployment".to_owned()
                }),
            ));
        }
        if input.confirmation.trim() != preview.confirmation_phrase {
            return Err(json_error(
                StatusCode::BAD_REQUEST,
                format!(
                    "typed confirmation mismatch; type '{}' exactly to confirm restore",
                    preview.confirmation_phrase
                ),
            ));
        }
        let staged = inner
            .previews
            .remove(&input.preview_id)
            .expect("verified staged preview exists");
        let job_id = format!("restore-{:016x}", rand::random::<u64>());
        inner.active_job = Some(job_id.clone());
        (staged, job_id)
    };
    let (staged, job_id) = staged;

    // Enter API maintenance immediately before returning 200 so no ready traffic
    // observes a half-restored state!
    app.backups.set_maintenance_active(true);

    let now_unix = chrono::Utc::now().timestamp();
    let initial = BackupJobSnapshot {
        id: job_id.clone(),
        kind: "restore".to_owned(),
        state: "running".to_owned(),
        phase: "entering_maintenance".to_owned(),
        message: "Entering maintenance window and pausing writes".to_owned(),
        started_at: now_unix,
        finished_at: None,
        error: None,
        artifact: None,
        pre_restore_artifact: None,
    };
    app.backups.record_job(initial.clone());

    let app_bg = Arc::clone(&app);
    let job_id_bg = job_id.clone();
    tokio::spawn(async move {
        run_restore_job(app_bg, job_id_bg, actor, staged).await;
    });

    Ok(Json(BackupJobResponse { job: initial }))
}

enum RestoreJobOutcome {
    Succeeded {
        pre_restore: Option<BackupArtifactRecord>,
    },
    RolledBack {
        message: String,
        pre_restore: Option<BackupArtifactRecord>,
    },
    RecoveryRequired {
        message: String,
        pre_restore: Option<BackupArtifactRecord>,
    },
    Unknown {
        message: String,
        pre_restore: Option<BackupArtifactRecord>,
    },
}

async fn run_restore_job(app: Arc<ApiState>, job_id: String, actor: u64, staged: StagedPreview) {
    let mut guard = ActiveJobGuard {
        app: Arc::clone(&app),
        clear_maintenance: true,
    };
    let actor_i64 = i64::try_from(actor).unwrap_or(0);
    let started_at = chrono::Utc::now().timestamp();

    let outcome = if app.db.is_read_only() {
        run_restore_via_bot_writer(&app, &job_id, actor_i64, &staged).await
    } else {
        run_restore_directly(&app, &job_id, actor, started_at, &staged).await
    };

    let _ = std::fs::remove_file(&staged.path);

    let finished_at = chrono::Utc::now().timestamp();
    match outcome {
        RestoreJobOutcome::Succeeded { pre_restore } => {
            // Refresh API caches & read floors after confirmed success before lifting maintenance.
            app.tenant.clear_handle_cache().await;
            let _ = app.poll_config_version().await;
            app.backups.set_maintenance_active(false);
            app.backups.update_job(&job_id, |job| {
                job.state = "succeeded".to_owned();
                job.phase = "complete".to_owned();
                job.message = "Database restore and post-restore bootstrap completed successfully."
                    .to_owned();
                job.finished_at = Some(finished_at);
                job.pre_restore_artifact = pre_restore;
            });
        }
        RestoreJobOutcome::RolledBack {
            message,
            pre_restore,
        } => {
            app.tenant.clear_handle_cache().await;
            let _ = app.poll_config_version().await;
            app.backups.set_maintenance_active(false);
            app.backups.update_job(&job_id, |job| {
                job.state = "failed".to_owned();
                job.phase = "failed".to_owned();
                job.message = "Database restore failed; live data was verified intact.".to_owned();
                job.finished_at = Some(finished_at);
                job.error = Some(message);
                job.pre_restore_artifact = pre_restore;
            });
        }
        RestoreJobOutcome::RecoveryRequired {
            message,
            pre_restore,
        } => {
            // Keep API maintenance active so ordinary traffic remains 503 while
            // the owner downloads the verified pre-restore backup for recovery.
            guard.clear_maintenance = false;
            app.backups.update_job(&job_id, |job| {
                job.state = "recovery_required".to_owned();
                job.phase = "recovery_required".to_owned();
                job.message = recovery_required_message(pre_restore.is_some()).to_owned();
                job.finished_at = Some(finished_at);
                job.error = Some(message);
                job.pre_restore_artifact = pre_restore;
            });
        }
        RestoreJobOutcome::Unknown {
            message,
            pre_restore,
        } => {
            // Never clear maintenance while the bot writer's restore status is unconfirmed.
            guard.clear_maintenance = false;
            app.backups.update_job(&job_id, |job| {
                job.state = "unknown".to_owned();
                job.phase = "unknown".to_owned();
                job.message = "Lost contact with bot writer during restore. Maintenance mode remains active until writer status is confirmed.".to_owned();
                job.finished_at = Some(finished_at);
                job.error = Some(message);
                job.pre_restore_artifact = pre_restore;
            });
        }
    }
}

/// The job message for a restore that needs manual recovery. A job without a
/// pre-restore backup (refused for an earlier restore's pending journal, or
/// refused and then unable to resume writes) must not point at one; the
/// error says what to recover.
fn recovery_required_message(has_pre_restore: bool) -> &'static str {
    if has_pre_restore {
        "Restore needs manual recovery (see the error). Maintenance mode remains active; download the pre-restore backup for manual recovery."
    } else {
        "Restore needs manual recovery (see the error). Maintenance mode remains active; this job made no pre-restore backup, so follow the error to recover."
    }
}

/// Clear `restore_fence` and resume the bot once a direct restore has left
/// the database consistent (applied, refused or rolled back). Returns why
/// writes stay blocked, if they do. The bot's resume clears the fence itself
/// before it leaves its pause, so only a `Saved` resume settles an earlier
/// clear error here; any other reply leaves the bot paused.
async fn resume_writes_after_restore(
    app: &Arc<ApiState>,
    actor_i64: i64,
    pause_sent: bool,
) -> Vec<String> {
    let mut fence_error = app
        .db
        .set_restore_fence(false)
        .await
        .err()
        .map(|error| format!("the restore fence could not be cleared: {error:#}"));
    let mut resume_error = None;
    if pause_sent {
        match app
            .commit_actor(
                actor_i64,
                ControlOp::BackupResumeWrites {
                    reload_after_restore: true,
                },
            )
            .await
        {
            Ok(ControlReply::Saved { .. }) => fence_error = None,
            Ok(reply) => {
                resume_error = Some(format!("the bot did not resume writes: {reply:?}"));
            }
            Err(error) => {
                resume_error = Some(format!("the bot did not resume writes: {error:#}"));
            }
        }
    }
    fence_error.into_iter().chain(resume_error).collect()
}

async fn run_restore_directly(
    app: &Arc<ApiState>,
    job_id: &str,
    actor: u64,
    started_at: i64,
    staged: &StagedPreview,
) -> RestoreJobOutcome {
    let actor_i64 = i64::try_from(actor).unwrap_or(0);
    let pre_id = format!("pre-{:016x}", rand::random::<u64>());
    let pre_path = app.backups.root.join(format!("{pre_id}.jmgbak"));

    // Pause bot writer if connected, and arm durable restore_fence. A pause
    // whose reply is lost or not `Saved` may still have landed, so the bot
    // is resumed afterwards whenever a pause was sent.
    let pause_sent = app.has_writer();
    if pause_sent {
        match app
            .commit_actor(
                actor_i64,
                ControlOp::BackupPauseWrites { for_restore: true },
            )
            .await
        {
            Ok(ControlReply::Saved { .. }) => {}
            Ok(reply) => tracing::warn!("bot pause before a direct restore replied {reply:?}"),
            Err(error) => {
                tracing::warn!("bot pause before a direct restore failed: {error:#}");
            }
        }
    }
    let _ = app.db.set_restore_fence(true).await;

    let terminal_defaults = app.db.read_terminal_defaults().unwrap_or_default();
    let res = apply_restore_to_deployment(
        &app.db,
        &app.tenant,
        jmodguard::backup::RestoreOptions {
            archive_path: &staged.path,
            pre_restore_path: &pre_path,
            password: staged.password.as_deref(),
            default_prefix: &terminal_defaults.prefix,
            retention_days: terminal_defaults.retention_days,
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
            app.backups.update_job(job_id, |job| {
                job.phase = phase_str.to_owned();
                job.message = msg.to_owned();
            });
        },
    )
    .await;

    match res {
        Ok(outcome) => {
            let resume_errors = resume_writes_after_restore(app, actor_i64, pause_sent).await;
            let pre_record =
                format_artifact_record(pre_id, "pre_restore", &outcome.pre_restore_backup);
            app.backups
                .register_artifact(pre_record.clone(), ArtifactStorage::LocalFile(pre_path));
            write_audit(
                app,
                actor,
                BackupAuditInsert {
                    created_at: started_at,
                    actor_user_id: actor_i64,
                    action: BackupAuditAction::RestoreStarted,
                    core_schema_version: Some(outcome.restored_core_version),
                    guild_schema_versions: outcome.restored_guild_versions.clone(),
                    archive_checksum: Some(outcome.archive_sha256.clone()),
                    outcome: BackupAuditOutcome::Success,
                    detail: Some("maintenance restore started".to_owned()),
                },
            )
            .await;
            write_audit(
                app,
                actor,
                BackupAuditInsert {
                    created_at: chrono::Utc::now().timestamp(),
                    actor_user_id: actor_i64,
                    // A restore whose writes could not be resumed did not finish.
                    action: if resume_errors.is_empty() {
                        BackupAuditAction::RestoreSucceeded
                    } else {
                        BackupAuditAction::RestoreFailed
                    },
                    core_schema_version: Some(outcome.restored_core_version),
                    guild_schema_versions: outcome.restored_guild_versions.clone(),
                    archive_checksum: Some(outcome.archive_sha256),
                    outcome: if resume_errors.is_empty() {
                        BackupAuditOutcome::Success
                    } else {
                        BackupAuditOutcome::Failed
                    },
                    detail: Some(if resume_errors.is_empty() {
                        format!(
                            "restored core, {} store(s), {} evidence object(s)",
                            outcome.restored_guild_versions.len(),
                            outcome.evidence_restored
                        )
                    } else {
                        format!(
                            "restore applied, but writes could not be resumed: {}",
                            resume_errors.join("; ")
                        )
                    }),
                },
            )
            .await;
            if !resume_errors.is_empty() {
                // The restore landed, but writes stay blocked: keep
                // maintenance and say why instead of reporting a success.
                let message = format!(
                    "The restore was applied, but writes could not be resumed: {}.",
                    resume_errors.join("; ")
                );
                tracing::error!("{message}");
                return RestoreJobOutcome::RecoveryRequired {
                    message,
                    pre_restore: Some(pre_record),
                };
            }
            RestoreJobOutcome::Succeeded {
                pre_restore: Some(pre_record),
            }
        }
        Err(error) => {
            let msg = error.to_string();
            let recovery_required = error.requires_manual_recovery();
            let pre_record = error.pre_restore_backup().map(|summary| {
                let rec = format_artifact_record(pre_id, "pre_restore", summary);
                app.backups
                    .register_artifact(rec.clone(), ArtifactStorage::LocalFile(pre_path));
                rec
            });
            if recovery_required {
                let message = match app.db.set_restore_fence(true).await {
                    Ok(()) => msg,
                    Err(error) => {
                        tracing::error!(
                            "restore needs recovery and restore_fence could not be armed: {error:#}"
                        );
                        format!(
                            "{msg} The restore fence could not be armed, so other processes can still write. This restore's recovery journal is in the API's temporary backup directory, which startup recovery does not scan, so a restart does not recover it: restore the downloadable pre-restore backup."
                        )
                    }
                };
                RestoreJobOutcome::RecoveryRequired {
                    message,
                    pre_restore: pre_record,
                }
            } else {
                let resume_errors = resume_writes_after_restore(app, actor_i64, pause_sent).await;
                write_audit(
                    app,
                    actor,
                    BackupAuditInsert {
                        created_at: chrono::Utc::now().timestamp(),
                        actor_user_id: actor_i64,
                        action: BackupAuditAction::RestoreFailed,
                        core_schema_version: Some(db::CORE_SCHEMA_VERSION),
                        guild_schema_versions: BTreeMap::new(),
                        archive_checksum: Some(staged.archive_sha256.clone()),
                        outcome: BackupAuditOutcome::Failed,
                        detail: Some(msg.clone()),
                    },
                )
                .await;
                if !resume_errors.is_empty() {
                    // Live data is intact, but writes stay blocked: keep
                    // maintenance and say why instead of a plain failure.
                    let message = format!(
                        "{msg} Writes could not be resumed afterwards: {}.",
                        resume_errors.join("; ")
                    );
                    tracing::error!("{message}");
                    return RestoreJobOutcome::RecoveryRequired {
                        message,
                        pre_restore: pre_record,
                    };
                }
                RestoreJobOutcome::RolledBack {
                    message: msg,
                    pre_restore: pre_record,
                }
            }
        }
    }
}

async fn run_restore_via_bot_writer(
    app: &Arc<ApiState>,
    job_id: &str,
    actor_i64: i64,
    staged: &StagedPreview,
) -> RestoreJobOutcome {
    let session_id = format!("stg-{:016x}", rand::random::<u64>());
    app.backups.update_job(job_id, |job| {
        job.phase = "staging_to_bot".to_owned();
        job.message = "Streaming verified backup archive to bot writer process".to_owned();
    });

    if let Err(err) = app
        .commit_json_actor(
            actor_i64,
            ControlOp::BackupStageBegin {
                session_id: session_id.clone(),
                total_bytes: staged.archive_bytes,
            },
        )
        .await
    {
        return RestoreJobOutcome::RolledBack {
            message: format!("failed to start bot restore staging: {err:#}"),
            pre_restore: None,
        };
    }

    let mut file = match File::open(&staged.path) {
        Ok(f) => f,
        Err(e) => {
            let _ = app
                .commit_actor(actor_i64, ControlOp::BackupStageAbort { session_id })
                .await;
            return RestoreJobOutcome::RolledBack {
                message: format!("failed reading staged archive: {e}"),
                pre_restore: None,
            };
        }
    };
    let mut offset = 0u64;
    let mut buf = vec![0u8; STREAM_CHUNK_BYTES];
    loop {
        let n = match file.read(&mut buf) {
            Ok(n) => n,
            Err(e) => {
                let _ = app
                    .commit_actor(actor_i64, ControlOp::BackupStageAbort { session_id })
                    .await;
                return RestoreJobOutcome::RolledBack {
                    message: format!("failed reading staged archive: {e}"),
                    pre_restore: None,
                };
            }
        };
        if n == 0 {
            break;
        }
        let data_b64 = base64_encode(&buf[..n]);
        if let Err(err) = app
            .commit_json_actor(
                actor_i64,
                ControlOp::BackupStageChunk {
                    session_id: session_id.clone(),
                    offset,
                    data_b64,
                },
            )
            .await
        {
            let _ = app
                .commit_actor(actor_i64, ControlOp::BackupStageAbort { session_id })
                .await;
            return RestoreJobOutcome::RolledBack {
                message: format!("failed streaming backup chunk to bot: {err:#}"),
                pre_restore: None,
            };
        }
        offset = offset.saturating_add(n as u64);
    }

    let password_b64 = staged
        .password
        .as_deref()
        .map(|p| base64_encode(p.as_bytes()));
    let deterministic_bot_job_id = format!("bot-restore-{session_id}");
    let apply_reply = app
        .commit_actor(
            actor_i64,
            ControlOp::BackupStageApply {
                session_id: session_id.clone(),
                password_b64,
                actor_user_id: actor_i64,
            },
        )
        .await;
    let bot_job_id = match apply_reply {
        Ok(ControlReply::Saved { body }) | Ok(ControlReply::Unchanged { body }) => body["job_id"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or(deterministic_bot_job_id),
        Ok(ControlReply::Failed { message, .. }) => {
            // Explicit bot refusal before replay started: safe to release staging and lift maintenance.
            let _ = app
                .commit_actor(actor_i64, ControlOp::BackupStageAbort { session_id })
                .await;
            return RestoreJobOutcome::RolledBack {
                message: format!("bot writer refused restore start: {message}"),
                pre_restore: None,
            };
        }
        Ok(_) | Err(_) => {
            // Ambiguous/transport outcome: the bot may have already spawned replay
            // using the deterministic job ID. Keep maintenance active and poll it!
            deterministic_bot_job_id
        }
    };

    // Register pending bot restore so if polling times out, later status/overview
    // calls reconcile terminal completion once the writer link recovers.
    app.backups.inner.lock().pending_bot_restore =
        Some((job_id.to_owned(), bot_job_id.clone(), actor_i64));

    // Poll bot writer job until confirmed terminal state. Retry transient poll
    // failures rather than lifting maintenance while the bot is still applying.
    let mut consecutive_poll_errors = 0u32;
    const MAX_POLL_ERRORS: u32 = 20;
    loop {
        tokio::time::sleep(Duration::from_millis(250)).await;
        let (_, poll) = match app
            .commit_json_actor(
                actor_i64,
                ControlOp::BackupStagePoll {
                    job_id: bot_job_id.clone(),
                },
            )
            .await
        {
            Ok(res) => {
                consecutive_poll_errors = 0;
                res
            }
            Err(err) => {
                consecutive_poll_errors += 1;
                if consecutive_poll_errors >= MAX_POLL_ERRORS {
                    return RestoreJobOutcome::Unknown {
                        message: format!("lost contact with bot restore job: {err:#}"),
                        pre_restore: None,
                    };
                }
                continue;
            }
        };
        let state = poll["state"].as_str().unwrap_or("running");
        let phase = poll["phase"].as_str().unwrap_or("running");
        let message = poll["message"].as_str().unwrap_or("Restoring database");
        app.backups.update_job(job_id, |job| {
            job.phase = phase.to_owned();
            job.message = message.to_owned();
        });

        if state == "not_started" {
            // Writer authoritatively confirmed the apply request never reached it.
            app.backups.inner.lock().pending_bot_restore = None;
            let _ = app
                .commit_actor(actor_i64, ControlOp::BackupStageAbort { session_id })
                .await;
            return RestoreJobOutcome::RolledBack {
                message:
                    "restore request did not reach the bot writer; live database was not modified"
                        .to_owned(),
                pre_restore: None,
            };
        }

        if matches!(state, "succeeded" | "failed" | "recovery_required") {
            app.backups.inner.lock().pending_bot_restore = None;
            let pre_record = register_pre_restore_from_poll(app, &poll);
            let err_msg = poll["error"]
                .as_str()
                .unwrap_or("bot restore failed")
                .to_owned();
            return match state {
                "succeeded" => RestoreJobOutcome::Succeeded {
                    pre_restore: pre_record,
                },
                "recovery_required" => RestoreJobOutcome::RecoveryRequired {
                    message: err_msg,
                    pre_restore: pre_record,
                },
                _ => RestoreJobOutcome::RolledBack {
                    message: err_msg,
                    pre_restore: pre_record,
                },
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ApiProcessConfig;
    use crate::web::preview::PREVIEW_HEADER;
    use crate::web::{SESSION_REFRESH, SESSION_TOKEN, SESSION_USER};
    use axum::http::Request;
    use jmodguard::db::SqlExecutor;
    use serde_json::Value;
    use tower::ServiceExt;
    use tower_sessions::{MemoryStore, Session};

    struct TestApi {
        app: Arc<ApiState>,
        router: axum::Router,
        owner_cookie: String,
        non_owner_cookie: String,
        sysadmin_cookie: String,
        dir: PathBuf,
    }

    impl Drop for TestApi {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    async fn make_cookie(store: &Arc<MemoryStore>, user_id: u64) -> String {
        let session = Session::new(None, store.clone(), None);
        session.insert(SESSION_USER, user_id).await.unwrap();
        session.insert(SESSION_TOKEN, "tok").await.unwrap();
        session.insert(SESSION_REFRESH, "ref").await.unwrap();
        session.save().await.unwrap();
        format!("jmodguard_session={}", session.id().unwrap())
    }

    async fn setup_test_api() -> TestApi {
        let dir = std::env::temp_dir().join(format!(
            "jmg-api-backups-test-{:016x}",
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("core.db");
        let db = db::Db::open(&db_path, 4).unwrap();
        // Grant system admin to user 77 to prove system admins are still rejected on owner backups.
        let _ = db::apply_control(&db, None, ControlOp::GrantSystemAdmin { user_id: 77 }, None)
            .await
            .unwrap();

        let mut cfg = ApiProcessConfig::default();
        cfg.bot.owner_id = 42;
        cfg.db.path = db_path;
        cfg.web.base_url = "https://panel.example.test".to_owned();
        cfg.evidence.backend = "none".to_owned();

        let app = ApiState::new(cfg, db).unwrap();
        let store = Arc::new(MemoryStore::default());
        let owner_cookie = make_cookie(&store, 42).await;
        let non_owner_cookie = make_cookie(&store, 99).await;
        let sysadmin_cookie = make_cookie(&store, 77).await;
        app.install_session_store((*store).clone());
        let router = crate::web::router(Arc::clone(&app));
        TestApi {
            app,
            router,
            owner_cookie,
            non_owner_cookie,
            sysadmin_cookie,
            dir,
        }
    }

    #[derive(Default)]
    struct TestRequest<'a> {
        method: &'a str,
        uri: &'a str,
        cookie: Option<&'a str>,
        origin: Option<&'a str>,
        preview_token: Option<&'a str>,
        content_type: &'a str,
        body: Vec<u8>,
    }

    async fn send_req(
        router: &axum::Router,
        req: TestRequest<'_>,
    ) -> (StatusCode, HeaderMap, Vec<u8>) {
        let mut builder = Request::builder().method(req.method).uri(req.uri);
        if let Some(c) = req.cookie {
            builder = builder.header("cookie", c);
        }
        if let Some(o) = req.origin {
            builder = builder.header("origin", o);
        }
        if let Some(p) = req.preview_token {
            builder = builder.header(PREVIEW_HEADER, p);
        }
        if !req.content_type.is_empty() {
            builder = builder.header("content-type", req.content_type);
        }
        let req = builder.body(Body::from(req.body)).unwrap();
        let resp = router.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = axum::body::to_bytes(resp.into_body(), 16 * 1024 * 1024)
            .await
            .unwrap()
            .to_vec();
        (status, headers, bytes)
    }

    #[tokio::test(start_paused = true)]
    async fn backup_routes_enforce_owner_origin_and_preview_denial() {
        let t = setup_test_api().await;
        let origin = "https://panel.example.test";
        let routes = [
            ("/api/owner/backups", "application/json", b"{}".to_vec()),
            (
                "/api/owner/backups/export",
                "application/json",
                b"{}".to_vec(),
            ),
            ("/api/owner/backups/missing/download", "", Vec::new()),
            ("/api/owner/backups/jobs/missing", "", Vec::new()),
            (
                "/api/owner/backups/restore/preview",
                "application/octet-stream",
                b"dummy".to_vec(),
            ),
            (
                "/api/owner/backups/restore/unlock",
                "application/json",
                br#"{"preview_id":"x","password":"p"}"#.to_vec(),
            ),
            (
                "/api/owner/backups/restore/apply",
                "application/json",
                br#"{"preview_id":"x","confirmation":"RESTORE 00000000"}"#.to_vec(),
            ),
            (
                "/api/owner/backups/restore/cancel",
                "application/json",
                br#"{"preview_id":"x"}"#.to_vec(),
            ),
        ];

        for (path, ct, body) in &routes {
            // Anonymous -> 401
            let (st, _, _) = send_req(
                &t.router,
                TestRequest {
                    method: "POST",
                    uri: path,
                    origin: Some(origin),
                    content_type: ct,
                    body: body.clone(),
                    ..Default::default()
                },
            )
            .await;
            assert_eq!(st, StatusCode::UNAUTHORIZED, "anon {path}");

            // Non-owner -> 403
            let (st, _, _) = send_req(
                &t.router,
                TestRequest {
                    method: "POST",
                    uri: path,
                    cookie: Some(&t.non_owner_cookie),
                    origin: Some(origin),
                    content_type: ct,
                    body: body.clone(),
                    ..Default::default()
                },
            )
            .await;
            assert_eq!(st, StatusCode::FORBIDDEN, "non-owner {path}");

            // System admin (non-owner) -> 403
            let (st, _, _) = send_req(
                &t.router,
                TestRequest {
                    method: "POST",
                    uri: path,
                    cookie: Some(&t.sysadmin_cookie),
                    origin: Some(origin),
                    content_type: ct,
                    body: body.clone(),
                    ..Default::default()
                },
            )
            .await;
            assert_eq!(st, StatusCode::FORBIDDEN, "sysadmin {path}");

            // Owner with untrusted origin -> 403
            let (st, _, _) = send_req(
                &t.router,
                TestRequest {
                    method: "POST",
                    uri: path,
                    cookie: Some(&t.owner_cookie),
                    origin: Some("https://evil.example"),
                    content_type: ct,
                    body: body.clone(),
                    ..Default::default()
                },
            )
            .await;
            assert_eq!(st, StatusCode::FORBIDDEN, "untrusted origin {path}");
        }

        // Owner with active View as… preview session -> 403
        let token = "a".repeat(32);
        t.app.preview.insert(
            token.clone(),
            crate::web::preview::PreviewGrant {
                token: token.clone(),
                actor_id: 42,
                guild_id: 10,
                profile: crate::web::preview::PreviewProfile::Administrator,
                expires: tokio::time::Instant::now().into_std() + Duration::from_secs(300),
            },
        );
        let (st, _, _) = send_req(
            &t.router,
            TestRequest {
                method: "POST",
                uri: "/api/owner/backups",
                cookie: Some(&t.owner_cookie),
                origin: Some(origin),
                preview_token: Some(&token),
                content_type: "application/json",
                body: b"{}".to_vec(),
            },
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn owner_http_export_download_preview_confirm_restore_and_audit_flow() {
        let t = setup_test_api().await;
        let origin = "https://panel.example.test";

        // Seed a distinctive event row in core.
        t.app
            .db
            .with_conn(|conn| {
                let tx = conn.transaction_immediate()?;
                tx.execute_batch_bounded(
                    "INSERT INTO events (guild_id, event_type, data, created_at)
                     VALUES (1234, 'warn', '{\"tag\":\"before-export\"}', '2026-12-03 10:00:00')",
                    64 * 1024,
                )?;
                tx.commit()?;
                Ok(())
            })
            .await
            .unwrap();

        // 1. Start export.
        let (st, _, body) = send_req(
            &t.router,
            TestRequest {
                method: "POST",
                uri: "/api/owner/backups/export",
                cookie: Some(&t.owner_cookie),
                origin: Some(origin),
                content_type: "application/json",
                body: br#"{"include_evidence":true}"#.to_vec(),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(
            st,
            StatusCode::OK,
            "export start: {}",
            String::from_utf8_lossy(&body)
        );
        let start_json: Value = serde_json::from_slice(&body).unwrap();
        let job_id = start_json["job"]["id"].as_str().unwrap().to_owned();

        // Wait on job completion signal, then verify HTTP poll route returns succeeded.
        let done_export = t.app.backups.wait_for_job_finished(&job_id).await.unwrap();
        assert_eq!(
            done_export.state, "succeeded",
            "export failed: {done_export:?}"
        );
        let (st, _, b) = send_req(
            &t.router,
            TestRequest {
                method: "POST",
                uri: &format!("/api/owner/backups/jobs/{job_id}"),
                cookie: Some(&t.owner_cookie),
                origin: Some(origin),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let j: Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(j["job"]["state"], "succeeded");
        let artifact_id = j["job"]["artifact"]["id"].as_str().unwrap().to_owned();

        // 2. Stream download & verify checksum header + uncacheable headers.
        let (st, headers, archive_bytes) = send_req(
            &t.router,
            TestRequest {
                method: "POST",
                uri: &format!("/api/owner/backups/{artifact_id}/download"),
                cookie: Some(&t.owner_cookie),
                origin: Some(origin),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(headers[CONTENT_TYPE], "application/octet-stream");
        assert_eq!(headers[CACHE_CONTROL], "private, no-store");
        assert_eq!(
            headers[HeaderName::from_static("cdn-cache-control")],
            "no-store"
        );
        assert_eq!(
            headers[X_BACKUP_SHA256].to_str().unwrap(),
            jmodguard::backup::sha256_hex(&archive_bytes)
        );

        // 3. Mutate DB after export so restore must revert it.
        t.app
            .db
            .with_conn(|conn| {
                let tx = conn.transaction_immediate()?;
                tx.execute_batch_bounded("DELETE FROM events WHERE guild_id = 1234", 64 * 1024)?;
                tx.commit()?;
                Ok(())
            })
            .await
            .unwrap();

        // 4. Upload for dry-run preview.
        let (st, _, body) = send_req(
            &t.router,
            TestRequest {
                method: "POST",
                uri: "/api/owner/backups/restore/preview",
                cookie: Some(&t.owner_cookie),
                origin: Some(origin),
                content_type: "application/octet-stream",
                body: archive_bytes,
                ..Default::default()
            },
        )
        .await;
        assert_eq!(
            st,
            StatusCode::OK,
            "preview: {}",
            String::from_utf8_lossy(&body)
        );
        let prev_json: Value = serde_json::from_slice(&body).unwrap();
        let preview_id = prev_json["preview_id"].as_str().unwrap().to_owned();
        let phrase = prev_json["preview"]["confirmation_phrase"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(prev_json["preview"]["compatible"], true);

        // 5. Wrong typed confirmation must be refused.
        let (st, _, _) = send_req(
            &t.router,
            TestRequest {
                method: "POST",
                uri: "/api/owner/backups/restore/apply",
                cookie: Some(&t.owner_cookie),
                origin: Some(origin),
                content_type: "application/json",
                body: serde_json::to_vec(
                    &json!({ "preview_id": preview_id, "confirmation": "WRONG" }),
                )
                .unwrap(),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);

        // 6. Exact typed confirmation applies restore + creates downloadable pre-restore backup!
        let (st, _, body) = send_req(
            &t.router,
            TestRequest {
                method: "POST",
                uri: "/api/owner/backups/restore/apply",
                cookie: Some(&t.owner_cookie),
                origin: Some(origin),
                content_type: "application/json",
                body: serde_json::to_vec(
                    &json!({ "preview_id": preview_id, "confirmation": phrase }),
                )
                .unwrap(),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(
            st,
            StatusCode::OK,
            "apply: {}",
            String::from_utf8_lossy(&body)
        );
        let apply_json: Value = serde_json::from_slice(&body).unwrap();
        let restore_job_id = apply_json["job"]["id"].as_str().unwrap().to_owned();

        let done_restore = t
            .app
            .backups
            .wait_for_job_finished(&restore_job_id)
            .await
            .unwrap();
        assert_eq!(
            done_restore.state, "succeeded",
            "restore failed: {done_restore:?}"
        );
        let (st, _, b) = send_req(
            &t.router,
            TestRequest {
                method: "POST",
                uri: &format!("/api/owner/backups/jobs/{restore_job_id}"),
                cookie: Some(&t.owner_cookie),
                origin: Some(origin),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let j: Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(j["job"]["state"], "succeeded");
        let pre_restore_id = j["job"]["pre_restore_artifact"]["id"]
            .as_str()
            .unwrap()
            .to_owned();

        // Pre-restore backup is downloadable.
        let (st, _, pre_bytes) = send_req(
            &t.router,
            TestRequest {
                method: "POST",
                uri: &format!("/api/owner/backups/{pre_restore_id}/download"),
                cookie: Some(&t.owner_cookie),
                origin: Some(origin),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert!(pre_bytes.starts_with(b"JMGBAK01"));

        // Restored row is back in core!
        let count: i64 = t
            .app
            .db
            .with_conn(|conn| {
                let tx = conn.transaction_primary_snapshot()?;
                let n: i64 = tx.query_row(
                    "SELECT COUNT(*) FROM events WHERE guild_id = 1234",
                    (),
                    |r| Ok(r.get(0)?),
                )?;
                tx.finish_read()?;
                Ok(n)
            })
            .await
            .unwrap();
        assert_eq!(count, 1);

        // Audit log contains restore_started, restore_succeeded, and export_downloaded!
        let (st, _, overview_bytes) = send_req(
            &t.router,
            TestRequest {
                method: "POST",
                uri: "/api/owner/backups",
                cookie: Some(&t.owner_cookie),
                origin: Some(origin),
                content_type: "application/json",
                body: b"{}".to_vec(),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let overview_json: Value = serde_json::from_slice(&overview_bytes).unwrap();
        let actions: Vec<&str> = overview_json["audit"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|e| e["action"].as_str())
            .collect();
        assert!(actions.contains(&"restore_started"), "audit: {actions:?}");
        assert!(actions.contains(&"restore_succeeded"), "audit: {actions:?}");
        assert!(actions.contains(&"export_downloaded"), "audit: {actions:?}");
    }

    #[tokio::test]
    async fn encrypted_unlock_cancel_size_cap_and_maintenance_gate() {
        let t = setup_test_api().await;
        let origin = "https://panel.example.test";

        // Maintenance gate blocks /ready and non-backup API routes, but allows /health and /api/owner/backups!
        crate::set_process_ready(true);
        t.app.backups.set_maintenance_active(true);
        let (st, _, _) = send_req(
            &t.router,
            TestRequest {
                method: "GET",
                uri: "/ready",
                ..Default::default()
            },
        )
        .await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
        let (st, _, _) = send_req(
            &t.router,
            TestRequest {
                method: "GET",
                uri: "/health",
                ..Default::default()
            },
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let (st, _, _) = send_req(
            &t.router,
            TestRequest {
                method: "POST",
                uri: "/api/updates",
                cookie: Some(&t.owner_cookie),
                origin: Some(origin),
                content_type: "application/json",
                body: b"{}".to_vec(),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
        let (st, _, _) = send_req(
            &t.router,
            TestRequest {
                method: "POST",
                uri: "/api/owner/backups",
                cookie: Some(&t.owner_cookie),
                origin: Some(origin),
                content_type: "application/json",
                body: b"{}".to_vec(),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        t.app.backups.set_maintenance_active(false);

        // Size cap enforcement on streaming upload -> 413 Payload Too Large!
        t.app.backups.set_size_cap_override_for_test(Some(32));
        let (st, _, _) = send_req(
            &t.router,
            TestRequest {
                method: "POST",
                uri: "/api/owner/backups/restore/preview",
                cookie: Some(&t.owner_cookie),
                origin: Some(origin),
                content_type: "application/octet-stream",
                body: vec![b'x'; 64],
                ..Default::default()
            },
        )
        .await;
        assert_eq!(st, StatusCode::PAYLOAD_TOO_LARGE);
        t.app.backups.set_size_cap_override_for_test(None);

        // Create encrypted backup, upload -> needs_password -> wrong password 400 -> right password 200 -> cancel!
        let enc_path = t.dir.join("enc.jmgbak");
        let secret_pass = "super-secret-backup-pass-999";
        export_deployment_to_file(
            &t.app.db,
            &t.app.tenant,
            &enc_path,
            ExportOptions {
                include_evidence: false,
                password: Some(secret_pass.to_owned()),
            },
        )
        .await
        .unwrap();
        let enc_bytes = std::fs::read(&enc_path).unwrap();

        let (st, _, body) = send_req(
            &t.router,
            TestRequest {
                method: "POST",
                uri: "/api/owner/backups/restore/preview",
                cookie: Some(&t.owner_cookie),
                origin: Some(origin),
                content_type: "application/octet-stream",
                body: enc_bytes,
                ..Default::default()
            },
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let j: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(j["encrypted"], true);
        assert_eq!(j["needs_password"], true);
        let pid = j["preview_id"].as_str().unwrap().to_owned();

        // Wrong password fails.
        let (st, _, _) = send_req(
            &t.router,
            TestRequest {
                method: "POST",
                uri: "/api/owner/backups/restore/unlock",
                cookie: Some(&t.owner_cookie),
                origin: Some(origin),
                content_type: "application/json",
                body: serde_json::to_vec(&json!({ "preview_id": pid, "password": "wrong" }))
                    .unwrap(),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);

        // Right password unlocks preview.
        let (st, _, body) = send_req(
            &t.router,
            TestRequest {
                method: "POST",
                uri: "/api/owner/backups/restore/unlock",
                cookie: Some(&t.owner_cookie),
                origin: Some(origin),
                content_type: "application/json",
                body: serde_json::to_vec(&json!({ "preview_id": pid, "password": secret_pass }))
                    .unwrap(),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let unlocked: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(unlocked["needs_password"], false);
        assert_eq!(unlocked["preview"]["compatible"], true);

        // Cancel records restore_cancelled and never leaks the password into audit rows.
        let (st, _, _) = send_req(
            &t.router,
            TestRequest {
                method: "POST",
                uri: "/api/owner/backups/restore/cancel",
                cookie: Some(&t.owner_cookie),
                origin: Some(origin),
                content_type: "application/json",
                body: serde_json::to_vec(&json!({ "preview_id": pid })).unwrap(),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(st, StatusCode::OK);

        let audit = db::list_backup_audit(&t.app.db, 20).await.unwrap();
        assert!(
            audit
                .iter()
                .any(|e| e.action == BackupAuditAction::RestoreCancelled)
        );
        for entry in &audit {
            assert!(
                !entry.detail.as_deref().unwrap_or("").contains(secret_pass),
                "password must never appear in audit rows"
            );
        }
    }

    #[tokio::test]
    async fn rate_limits_return_429_with_retry_after() {
        let t = setup_test_api().await;
        let origin = "https://panel.example.test";
        // Exhaust RESTORE_PREVIEW_MAX_PER_WINDOW (10) attempts with invalid payloads.
        for _ in 0..RESTORE_PREVIEW_MAX_PER_WINDOW {
            let (st, _, _) = send_req(
                &t.router,
                TestRequest {
                    method: "POST",
                    uri: "/api/owner/backups/restore/preview",
                    cookie: Some(&t.owner_cookie),
                    origin: Some(origin),
                    content_type: "application/octet-stream",
                    body: b"not-a-backup".to_vec(),
                    ..Default::default()
                },
            )
            .await;
            assert_eq!(st, StatusCode::BAD_REQUEST);
        }
        let (st, headers, _) = send_req(
            &t.router,
            TestRequest {
                method: "POST",
                uri: "/api/owner/backups/restore/preview",
                cookie: Some(&t.owner_cookie),
                origin: Some(origin),
                content_type: "application/octet-stream",
                body: b"not-a-backup".to_vec(),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(st, StatusCode::TOO_MANY_REQUESTS);
        assert!(headers.contains_key(RETRY_AFTER));
    }
}
