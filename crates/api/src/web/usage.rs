//! Owner-only physical database usage. Cache lives after authorization and
//! coalesces concurrent browsers so inspection does not amplify remote reads.
use super::state::ApiState;
use super::{session_owner, trusted_web_origin};
use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use dashmap::DashMap;
use jmodguard::capacity::{
    DATABASE_LIMIT_BYTES, GROWTH_STOP_BYTES, PRESSURE_BYTES, SNAPSHOT_BUDGET_BYTES,
    SNAPSHOT_PAUSE_BYTES,
};
use jmodguard::db::guild_stores::{StorePolicy, StoreRegistration};
use jmodguard::db::usage::{DatabaseUsage, measure_database_usage};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tower_sessions::Session;

const OVERVIEW_TTL: Duration = Duration::from_secs(60);
const DETAIL_TTL: Duration = Duration::from_secs(300);
const MAX_ALLOCATION_SAMPLES: usize = 60;

pub struct UsageCache {
    pub state: tokio::sync::Mutex<CacheState>,
    overview_gate: tokio::sync::Mutex<()>,
    detail_gates: DashMap<String, Arc<tokio::sync::Mutex<()>>>,
    probes: Arc<tokio::sync::Semaphore>,
}

impl Default for UsageCache {
    fn default() -> Self {
        Self {
            state: tokio::sync::Mutex::new(CacheState::default()),
            overview_gate: tokio::sync::Mutex::new(()),
            detail_gates: DashMap::with_shard_amount(8),
            probes: Arc::new(tokio::sync::Semaphore::new(2)),
        }
    }
}

impl UsageCache {
    /// Reclaim idle per-store probe gates without dropping bounded last-known
    /// `overview` / `detail` snapshots, which serve as stale fallbacks when a
    /// subsequent refresh hits a catalog or probe failure.
    pub(super) async fn prune(&self) {
        self.detail_gates
            .retain(|_, gate| Arc::strong_count(gate) > 1);
        if self.detail_gates.capacity() > self.detail_gates.len().saturating_mul(4).max(32) {
            self.detail_gates.shrink_to_fit();
        }
    }
}

#[derive(Default)]
pub struct CacheState {
    overview: Option<UsageSnapshot<UsageOverviewResponse>>,
    detail: HashMap<String, UsageSnapshot<UsageRecord>>,
}

struct UsageSnapshot<T> {
    cached_at: Option<Instant>,
    value: T,
}

enum CachedUsage<'a, T> {
    Missing,
    Fresh(&'a T),
    Expired,
}

impl<T> UsageSnapshot<T> {
    fn new(value: T) -> Self {
        Self {
            cached_at: Some(Instant::now()),
            value,
        }
    }

    #[cfg(test)]
    fn expired(value: T) -> Self {
        Self {
            cached_at: None,
            value,
        }
    }

    // Cache age is separate from measurement quality: a newly cached fallback
    // still contains stale/unavailable measurements and never grants capacity.
    fn lookup(sample: Option<&Self>, ttl: Duration) -> CachedUsage<'_, T> {
        match sample {
            None => CachedUsage::Missing,
            Some(sample) if sample.cached_at.is_some_and(|at| at.elapsed() < ttl) => {
                CachedUsage::Fresh(&sample.value)
            }
            Some(_) => CachedUsage::Expired,
        }
    }
}

fn error(status: StatusCode, message: &'static str) -> (StatusCode, Json<Value>) {
    (status, Json(json!({"error":message})))
}

type Reply<T> = Result<Json<T>, (StatusCode, Json<Value>)>;

pub(super) async fn authorize(
    app: &Arc<ApiState>,
    session: &Session,
    headers: &HeaderMap,
) -> Result<(), (StatusCode, Json<Value>)> {
    match session_owner(app, session).await {
        Ok(_) => {}
        Err(failure) if failure.0.is::<super::SessionStoreUnavailable>() => {
            return Err(error(
                StatusCode::SERVICE_UNAVAILABLE,
                "session store unavailable",
            ));
        }
        Err(failure) if failure.0.is::<super::AuthLost>() => {
            return Err((
                StatusCode::UNAUTHORIZED,
                Json(json!({"error":"discord authorization failed", "code":"auth_lost"})),
            ));
        }
        Err(failure) if failure.0.is::<super::NotAuthenticated>() => {
            return Err(error(StatusCode::UNAUTHORIZED, "sign in required"));
        }
        Err(_) => return Err(error(StatusCode::FORBIDDEN, "bot owner required")),
    }
    if !trusted_web_origin(&app.cfg, headers) {
        return Err(error(StatusCode::FORBIDDEN, "untrusted request origin"));
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DatabaseKind {
    Core,
    Guild,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageHealthStatus {
    Normal,
    Pressure,
    CapturePaused,
    GrowthStopped,
    ApplicationPaused,
    Stale,
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StorePolicyWire {
    Shared,
    Dedicated { guild_id: String },
}

pub(super) fn policy(policy: StorePolicy) -> StorePolicyWire {
    match policy {
        StorePolicy::Shared => StorePolicyWire::Shared,
        StorePolicy::Dedicated { guild_id } => StorePolicyWire::Dedicated {
            guild_id: guild_id.to_string(),
        },
    }
}

pub(super) struct UsageTarget {
    pub(super) id: String,
    pub(super) kind: DatabaseKind,
    pub(super) policy: Option<StorePolicyWire>,
}

#[derive(Debug, Clone, Serialize)]
pub struct UsageMeasurementWire {
    pub source: &'static str,
    pub sampled_at: Option<i64>,
    pub last_success_at: Option<i64>,
    pub stale: bool,
    pub capability: &'static str,
    pub error_code: Option<&'static str>,
}

#[derive(Debug, Clone, Serialize)]
pub struct UsageExternalStorageWire {
    pub bytes: Option<u64>,
    pub sampled_at: Option<i64>,
    pub source: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub struct UsagePolicyLimitsWire {
    pub provider_hard_limit_bytes: u64,
    pub pressure_bytes: u64,
    pub capture_pause_bytes: u64,
    pub growth_stop_bytes: u64,
    pub snapshot_budget_bytes: u64,
    pub effective_snapshot_allowance_bytes: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct UsageApplicationAdmissionWire {
    pub api_process_growth_paused: Option<bool>,
    pub api_startup_deferred: Option<bool>,
    pub api_reason: Option<&'static str>,
    pub bot_cross_process_guard: &'static str,
    pub last_successful_check_at: Option<i64>,
    pub last_primary_sample_at: Option<i64>,
    pub source: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub struct UsageCaptureWire {
    pub status: String,
    pub reason: Option<String>,
    pub heartbeat_age_ms: Option<i64>,
    pub configured_retention_hours: u64,
    pub oldest_available_snapshot_at_ms: Option<i64>,
    pub cleanup_status: &'static str,
    pub epoch: Option<u64>,
    pub counters_reset_at_ms: Option<i64>,
    pub retained_count: Option<u64>,
    pub lost_count: Option<u64>,
    pub expired_count: Option<u64>,
    pub evicted_count: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
struct AllocationSample {
    sampled_at: i64,
    allocated_bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct UsageRecord {
    pub id: String,
    pub kind: DatabaseKind,
    pub role: DatabaseKind,
    pub label: &'static str,
    pub policy: Option<StorePolicyWire>,
    pub availability: &'static str,
    pub status: UsageHealthStatus,
    pub stale: bool,
    pub measurement: UsageMeasurementWire,
    pub provider_usage: UsageExternalStorageWire,
    pub limit_bytes: u64,
    pub policy_limits: UsagePolicyLimitsWire,
    pub application_admission: UsageApplicationAdmissionWire,
    pub snapshot_budget_bytes: u64,
    pub snapshot_usage_estimate_bytes: Option<u64>,
    pub headroom_bytes: Option<u64>,
    pub percent_of_limit: Option<f64>,
    pub usage: Option<DatabaseUsage>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    allocation_history: Vec<AllocationSample>,
    pub capture_status: String,
    pub cleanup_status: &'static str,
    pub capture: UsageCaptureWire,
    pub external_evidence_storage: UsageExternalStorageWire,
}

#[derive(Debug, Clone, Serialize)]
pub struct UsageOverviewResponse {
    pub databases: Vec<UsageRecord>,
    pub catalog_status: &'static str,
    pub generated_at: i64,
}

fn measured(
    id: String,
    kind: DatabaseKind,
    policy: Option<StorePolicyWire>,
    usage: Option<DatabaseUsage>,
    stale: bool,
    error_code: Option<&'static str>,
    runtime: Option<jmodguard::db::CapacityRuntimeStatus>,
) -> UsageRecord {
    measured_at(
        UsageTarget { id, kind, policy },
        usage,
        stale,
        error_code,
        runtime,
        chrono::Utc::now().timestamp_millis(),
    )
}

pub(super) fn measured_at(
    target: UsageTarget,
    usage: Option<DatabaseUsage>,
    stale: bool,
    error_code: Option<&'static str>,
    runtime: Option<jmodguard::db::CapacityRuntimeStatus>,
    now_ms: i64,
) -> UsageRecord {
    let UsageTarget { id, kind, policy } = target;
    let allocated = usage.as_ref().map(|u| u.allocated_bytes);
    let status = match allocated {
        None => UsageHealthStatus::Unavailable,
        Some(n) if n >= GROWTH_STOP_BYTES => UsageHealthStatus::GrowthStopped,
        Some(n) if n >= SNAPSHOT_PAUSE_BYTES => UsageHealthStatus::CapturePaused,
        Some(n) if n >= PRESSURE_BYTES => UsageHealthStatus::Pressure,
        Some(_) => UsageHealthStatus::Normal,
    };
    let status = if stale {
        UsageHealthStatus::Stale
    } else if runtime.as_ref().is_some_and(|r| r.growth_paused) {
        UsageHealthStatus::ApplicationPaused
    } else {
        status
    };
    let health = usage.as_ref().and_then(|u| u.snapshot_health.as_ref());
    let heartbeat_age_ms = health
        .and_then(|h| h.updated_at_ms)
        .and_then(|at| (at <= now_ms).then_some(now_ms - at));
    let capture_status = match health {
        Some(h)
            if h.updated_at_ms
                .is_some_and(|at| at <= now_ms && now_ms - at <= 300_000) =>
        {
            if h.capacity_paused {
                "paused".to_owned()
            } else {
                h.state.clone()
            }
        }
        Some(_) => "stale".to_owned(),
        None => "unavailable".to_owned(),
    };
    let cleanup_status = match health {
        Some(h)
            if !h
                .updated_at_ms
                .is_some_and(|at| at <= now_ms && now_ms - at <= 300_000) =>
        {
            "stale"
        }
        Some(h) if h.reason.as_deref() == Some("cleanup_failed") => "failed",
        Some(h)
            if h.last_cleanup_at_ms
                .is_some_and(|at| at <= now_ms && now_ms - at <= 900_000) =>
        {
            "recent"
        }
        Some(h) if h.last_cleanup_at_ms.is_some() => "stale",
        _ => "unavailable",
    };
    let last_success_at = usage.as_ref().map(|u| u.sampled_at);
    let allocated_percent = allocated.map(|n| n as f64 * 100.0 / DATABASE_LIMIT_BYTES as f64);
    // Bot admission considers physical attribution and debt that this API
    // cannot verify across processes. Do not present a derived estimate as a
    // checked write allowance.
    let effective_allowance: Option<u64> = None;
    let label = if kind == DatabaseKind::Core {
        "Core database"
    } else if matches!(policy, Some(StorePolicyWire::Shared)) {
        "Shared guild database"
    } else {
        "Dedicated guild database"
    };
    let availability = if usage.is_some() {
        "available"
    } else {
        "unavailable"
    };
    let snapshot_usage_estimate_bytes = health.map(|h| h.estimated_snapshot_bytes);
    let capture = UsageCaptureWire {
        status: capture_status.clone(),
        reason: health.and_then(|h| h.reason.clone()),
        heartbeat_age_ms,
        configured_retention_hours: 24,
        oldest_available_snapshot_at_ms: usage.as_ref().and_then(|u| u.oldest_snapshot_at_ms),
        cleanup_status,
        epoch: health.map(|h| h.epoch),
        counters_reset_at_ms: health.and_then(|h| h.counters_reset_at_ms),
        retained_count: usage.as_ref().and_then(|u| u.snapshot_count),
        lost_count: health.map(|h| h.lost_count),
        expired_count: health.map(|h| h.expired_count),
        evicted_count: health.map(|h| h.evicted_count),
    };
    UsageRecord {
        id,
        kind,
        role: kind,
        label,
        policy,
        availability,
        status,
        stale,
        measurement: UsageMeasurementWire {
            source: "sqlite_primary_pragma",
            sampled_at: last_success_at,
            last_success_at,
            stale,
            capability: availability,
            error_code,
        },
        provider_usage: UsageExternalStorageWire {
            bytes: None,
            sampled_at: None,
            source: "unavailable",
        },
        limit_bytes: DATABASE_LIMIT_BYTES,
        policy_limits: UsagePolicyLimitsWire {
            provider_hard_limit_bytes: DATABASE_LIMIT_BYTES,
            pressure_bytes: PRESSURE_BYTES,
            capture_pause_bytes: SNAPSHOT_PAUSE_BYTES,
            growth_stop_bytes: GROWTH_STOP_BYTES,
            snapshot_budget_bytes: SNAPSHOT_BUDGET_BYTES,
            effective_snapshot_allowance_bytes: effective_allowance,
        },
        application_admission: UsageApplicationAdmissionWire {
            api_process_growth_paused: runtime.as_ref().map(|r| r.growth_paused),
            api_startup_deferred: runtime.as_ref().map(|r| r.startup_deferred),
            api_reason: runtime.as_ref().and_then(|r| r.reason),
            bot_cross_process_guard: "unknown",
            last_successful_check_at: None,
            last_primary_sample_at: last_success_at,
            source: "api_process_runtime_state",
        },
        snapshot_budget_bytes: SNAPSHOT_BUDGET_BYTES,
        snapshot_usage_estimate_bytes,
        headroom_bytes: allocated.map(|n| DATABASE_LIMIT_BYTES.saturating_sub(n)),
        percent_of_limit: allocated_percent,
        usage,
        allocation_history: Vec::new(),
        capture_status,
        cleanup_status,
        capture,
        external_evidence_storage: UsageExternalStorageWire {
            bytes: None,
            sampled_at: None,
            source: "unavailable",
        },
    }
}

const PROBE_DEADLINE: Duration = Duration::from_secs(8);
const FLEET_DEADLINE: Duration = Duration::from_secs(25);

async fn probe_core(app: &Arc<ApiState>, details: bool) -> UsageRecord {
    let db = app.db.clone();
    let runtime = db.capacity_runtime_status();
    let slots = app.usage_cache.probes.clone();
    let work = tokio::spawn(async move {
        let _permit = tokio::time::timeout(PROBE_DEADLINE, slots.acquire_owned())
            .await
            .map_err(|_| ())?
            .map_err(|_| ())?;
        measure_database_usage(&db, details, None)
            .await
            .map_err(|_| ())
    });
    let result = tokio::time::timeout(PROBE_DEADLINE, work).await;
    let code = match &result {
        Err(_) => Some("timeout"),
        Ok(Ok(Err(_))) => Some("measurement_failed"),
        Ok(Err(_)) => Some("probe_failed"),
        _ => None,
    };
    measured(
        "core".into(),
        DatabaseKind::Core,
        None,
        result.ok().and_then(Result::ok).and_then(Result::ok),
        false,
        code,
        Some(runtime),
    )
}

async fn probe_guild(
    app: &Arc<ApiState>,
    id: &str,
    details: bool,
) -> Result<Option<UsageRecord>, ()> {
    // The selected ID is validated in the primary catalog before any handle opens.
    let tenant = app.tenant.clone();
    let slots = app.usage_cache.probes.clone();
    let selected = id.to_owned();
    let work = tokio::spawn(async move {
        let _permit = tokio::time::timeout(PROBE_DEADLINE, slots.acquire_owned())
            .await
            .map_err(|_| ())?
            .map_err(|_| ())?;
        let store = tenant.usage_store(&selected).await.map_err(|_| ())?;
        let Some(store) = store else { return Ok(None) };
        let registration = store.registration;
        let (usage, runtime, error_code) = match store.handle {
            Some(handle) => {
                let runtime = handle.capacity_runtime_status();
                match handle.measure_usage(details).await {
                    Ok(usage) => (Some(usage), Some(runtime), None),
                    Err(_) => (None, Some(runtime), Some("measurement_failed")),
                }
            }
            None => (None, None, Some("store_unconfigured_or_unavailable")),
        };
        Ok::<_, ()>(Some((registration, usage, runtime, error_code)))
    });
    let store = tokio::time::timeout(PROBE_DEADLINE, work)
        .await
        .map_err(|_| ())?
        .map_err(|_| ())?
        .map_err(|_| ())?;
    let Some(store) = store else { return Ok(None) };
    Ok(Some(measured(
        id.to_owned(),
        DatabaseKind::Guild,
        Some(policy(store.0.policy())),
        store.1,
        false,
        store.3,
        store.2,
    )))
}

async fn catalog(app: &Arc<ApiState>) -> Result<Vec<StoreRegistration>, ()> {
    let tenant = app.tenant.clone();
    let slots = app.usage_cache.probes.clone();
    let work = tokio::spawn(async move {
        let _permit = tokio::time::timeout(PROBE_DEADLINE, slots.acquire_owned())
            .await
            .map_err(|_| ())?
            .map_err(|_| ())?;
        tenant.usage_catalog().await.map_err(|_| ())
    });
    tokio::time::timeout(PROBE_DEADLINE, work)
        .await
        .map_err(|_| ())?
        .map_err(|_| ())?
        .map_err(|_| ())
}

async fn records(
    app: &Arc<ApiState>,
    details: bool,
    only: Option<&str>,
) -> Result<Vec<UsageRecord>, ()> {
    let began = Instant::now();
    if only == Some("core") {
        return Ok(vec![probe_core(app, details).await]);
    }
    if let Some(id) = only {
        return Ok(probe_guild(app, id, details).await?.into_iter().collect());
    }
    let catalog = catalog(app).await?;
    let mut rows = vec![probe_core(app, false).await];
    // At most two physical stores are in flight. The core entry remains usable
    // even when a guild endpoint times out.
    let mut next = 0;
    while next < catalog.len() {
        if began.elapsed() >= FLEET_DEADLINE {
            for registration in &catalog[next..] {
                rows.push(measured(
                    registration.id().as_str().to_owned(),
                    DatabaseKind::Guild,
                    Some(policy(registration.policy())),
                    None,
                    false,
                    Some("fleet_deadline"),
                    None,
                ));
            }
            break;
        }
        let left = catalog[next].id().as_str().to_owned();
        let right = catalog.get(next + 1).map(|r| r.id().as_str().to_owned());
        let remaining = FLEET_DEADLINE.saturating_sub(began.elapsed());
        let work = async {
            if let Some(right) = right.as_deref() {
                let (a, b) = tokio::join!(
                    probe_guild(app, &left, false),
                    probe_guild(app, right, false)
                );
                (a, Some(b))
            } else {
                (probe_guild(app, &left, false).await, None)
            }
        };
        match tokio::time::timeout(remaining, work).await {
            Ok((a, b)) => {
                rows.push(a.ok().flatten().unwrap_or_else(|| {
                    measured(
                        left,
                        DatabaseKind::Guild,
                        Some(policy(catalog[next].policy())),
                        None,
                        false,
                        Some("catalog_or_probe_failed"),
                        None,
                    )
                }));
                if let (Some(b), Some(right)) = (b, right) {
                    rows.push(b.ok().flatten().unwrap_or_else(|| {
                        measured(
                            right,
                            DatabaseKind::Guild,
                            Some(policy(catalog[next + 1].policy())),
                            None,
                            false,
                            Some("catalog_or_probe_failed"),
                            None,
                        )
                    }));
                }
            }
            Err(_) => {
                rows.push(measured(
                    left,
                    DatabaseKind::Guild,
                    Some(policy(catalog[next].policy())),
                    None,
                    false,
                    Some("fleet_deadline"),
                    None,
                ));
                if let Some(right) = right {
                    rows.push(measured(
                        right,
                        DatabaseKind::Guild,
                        Some(policy(catalog[next + 1].policy())),
                        None,
                        false,
                        Some("fleet_deadline"),
                        None,
                    ));
                }
            }
        }
        next += 2;
    }
    Ok(rows)
}

fn stale(mut prior: UsageRecord) -> UsageRecord {
    let now_ms = chrono::Utc::now().timestamp_millis();
    prior.stale = true;
    prior.status = UsageHealthStatus::Stale;
    prior.capture_status = "stale".to_owned();
    prior.cleanup_status = "stale";
    prior.availability = "unavailable";
    prior.measurement.stale = true;
    prior.measurement.error_code = Some("latest_probe_failed");
    prior.capture.status = "unknown".to_owned();
    prior.capture.cleanup_status = "unknown";
    prior.capture.heartbeat_age_ms = prior
        .usage
        .as_ref()
        .and_then(|u| u.snapshot_health.as_ref())
        .and_then(|h| h.updated_at_ms)
        .and_then(|at| (at <= now_ms).then_some(now_ms - at));
    prior.application_admission.bot_cross_process_guard = "unknown";
    prior.application_admission.api_process_growth_paused = None;
    prior.application_admission.api_startup_deferred = None;
    prior
}

// Only new overview probes contribute points. Cached replies and failed probes
// reuse the original readings without inventing another measurement time.
pub(super) fn merge_overview_samples(current: &mut [UsageRecord], prior: &[UsageRecord]) {
    let prior: HashMap<_, _> = prior.iter().map(|row| (&row.id, row)).collect();
    for record in current {
        let previous = prior
            .get(&record.id)
            .copied()
            .filter(|row| row.kind == record.kind && row.policy == record.policy);
        let Some(usage) = &record.usage else {
            if let Some(previous) = previous.filter(|row| row.usage.is_some()) {
                *record = stale(previous.clone());
            }
            continue;
        };
        if let Some(previous) = previous {
            let history = &previous.allocation_history;
            // Replace equal timestamps and discard future points after clock rollback.
            let end = history.partition_point(|sample| sample.sampled_at < usage.sampled_at);
            let start = end.saturating_sub(MAX_ALLOCATION_SAMPLES - 1);
            record
                .allocation_history
                .extend_from_slice(&history[start..end]);
        }
        record.allocation_history.push(AllocationSample {
            sampled_at: usage.sampled_at,
            allocated_bytes: usage.allocated_bytes,
        });
    }
}

/// POST is used for private owner reads, matching the Administration fetch
/// conventions. Origin is checked before the cache, on every request.
pub async fn overview(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: HeaderMap,
) -> Reply<UsageOverviewResponse> {
    authorize(&app, &session, &headers).await?;
    {
        let cache = app.usage_cache.state.lock().await;
        if let CachedUsage::Fresh(value) =
            UsageSnapshot::lookup(cache.overview.as_ref(), OVERVIEW_TTL)
        {
            return Ok(Json(value.clone()));
        }
    }
    let _gate = tokio::time::timeout(
        FLEET_DEADLINE + Duration::from_secs(1),
        app.usage_cache.overview_gate.lock(),
    )
    .await
    .map_err(|_| error(StatusCode::SERVICE_UNAVAILABLE, "database overview busy"))?;
    {
        let cache = app.usage_cache.state.lock().await;
        if let CachedUsage::Fresh(value) =
            UsageSnapshot::lookup(cache.overview.as_ref(), OVERVIEW_TTL)
        {
            return Ok(Json(value.clone()));
        }
    }
    let (mut databases, catalog_status) = match records(&app, false, None).await {
        Ok(rows) => (rows, "available"),
        Err(()) => {
            let mut cache = app.usage_cache.state.lock().await;
            // Preserve a prior fleet as stale. A core-only fallback from a
            // cold start can still be measured without the guild catalog.
            if let Some(sample) = cache.overview.as_ref().filter(|sample| {
                sample.value.catalog_status == "available"
                    || sample
                        .value
                        .databases
                        .iter()
                        .any(|row| row.kind == DatabaseKind::Guild)
            }) {
                let mut value = sample.value.clone();
                value.databases = value.databases.into_iter().map(stale).collect();
                value.catalog_status = "unavailable";
                cache.overview = Some(UsageSnapshot::new(value.clone()));
                return Ok(Json(value));
            }
            drop(cache);
            (vec![probe_core(&app, false).await], "unavailable")
        }
    };
    let mut cache = app.usage_cache.state.lock().await;
    let prior = cache
        .overview
        .as_ref()
        .map_or(&[][..], |snapshot| snapshot.value.databases.as_slice());
    merge_overview_samples(&mut databases, prior);
    let response = UsageOverviewResponse {
        databases,
        catalog_status,
        generated_at: chrono::Utc::now().timestamp(),
    };
    cache.overview = Some(UsageSnapshot::new(response.clone()));
    Ok(Json(response))
}

pub async fn detail(
    State(app): State<Arc<ApiState>>,
    Path(id): Path<String>,
    session: Session,
    headers: HeaderMap,
) -> Reply<UsageRecord> {
    authorize(&app, &session, &headers).await?;
    if id != "core"
        && (id.len() != 32
            || !id
                .bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)))
    {
        return Err(error(StatusCode::NOT_FOUND, "database not found"));
    }
    {
        let cache = app.usage_cache.state.lock().await;
        if let CachedUsage::Fresh(value) = UsageSnapshot::lookup(cache.detail.get(&id), DETAIL_TTL)
        {
            return Ok(Json(value.clone()));
        }
    }
    let gate = if app.usage_cache.detail_gates.len() < 128
        || app.usage_cache.detail_gates.contains_key(&id)
    {
        app.usage_cache
            .detail_gates
            .entry(id.clone())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    } else {
        Arc::new(tokio::sync::Mutex::new(()))
    };
    let _gate = tokio::time::timeout(PROBE_DEADLINE + Duration::from_secs(1), gate.lock())
        .await
        .map_err(|_| error(StatusCode::SERVICE_UNAVAILABLE, "database detail busy"))?;
    {
        let cache = app.usage_cache.state.lock().await;
        if let CachedUsage::Fresh(value) = UsageSnapshot::lookup(cache.detail.get(&id), DETAIL_TTL)
        {
            return Ok(Json(value.clone()));
        }
    }
    let mut found = match records(&app, true, Some(&id)).await {
        Ok(rows) => rows,
        Err(()) => {
            let mut cache = app.usage_cache.state.lock().await;
            if let Some(previous) = cache.detail.get(&id) {
                let value = stale(previous.value.clone());
                cache.detail.insert(id, UsageSnapshot::new(value.clone()));
                return Ok(Json(value));
            }
            return Err(error(
                StatusCode::SERVICE_UNAVAILABLE,
                "database catalog unavailable",
            ));
        }
    };
    let Some(response) = found.pop() else {
        return Err(error(StatusCode::NOT_FOUND, "database not found"));
    };
    let mut cache = app.usage_cache.state.lock().await;
    let response = if response.usage.is_none() {
        cache
            .detail
            .get(&id)
            .map(|sample| stale(sample.value.clone()))
            .unwrap_or(response)
    } else {
        response
    };
    if cache.detail.len() >= 128 {
        cache.detail.clear();
    }
    cache
        .detail
        .insert(id, UsageSnapshot::new(response.clone()));
    Ok(Json(response))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;
    use axum::http::header::ORIGIN;
    use jmodguard::db::Db;
    use tower_sessions::MemoryStore;

    fn sample_database_usage(allocated_bytes: u64) -> DatabaseUsage {
        DatabaseUsage {
            sampled_at: 1,
            allocated_bytes,
            page_count: allocated_bytes / 4096,
            page_size: 4096,
            freelist_count: 0,
            reusable_bytes: 0,
            snapshot_count: None,
            snapshot_logical_bytes: None,
            snapshot_health: None,
            oldest_snapshot_at_ms: None,
            breakdown_quality: jmodguard::db::usage::BreakdownQuality::Unavailable,
            breakdown_error_code: None,
            category_sampled_at: None,
            categories: jmodguard::db::usage::UsageCategories {
                snapshot_data_bytes: None,
                moderation_evidence_data_bytes: None,
                configuration_data_bytes: None,
                operational_data_bytes: None,
                index_bytes: None,
                reusable_bytes: 0,
                system_unattributed_bytes: None,
            },
        }
    }

    fn sample_record(id: &str, allocated_bytes: Option<u64>) -> UsageRecord {
        let kind = if id == "core" {
            DatabaseKind::Core
        } else {
            DatabaseKind::Guild
        };
        let policy = (kind == DatabaseKind::Guild).then_some(StorePolicyWire::Shared);
        measured_at(
            UsageTarget {
                id: id.to_owned(),
                kind,
                policy,
            },
            allocated_bytes.map(sample_database_usage),
            false,
            None,
            None,
            1_000,
        )
    }

    #[test]
    fn failed_probe_keeps_previous_measurement_but_marks_it_stale() {
        let mut old = vec![
            sample_record("core", Some(8192)),
            sample_record("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", Some(4096)),
        ];
        merge_overview_samples(&mut old, &[]);
        let mut current = vec![
            sample_record("core", None),
            sample_record("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", None),
        ];
        merge_overview_samples(&mut current, &old);
        assert_eq!(current[0].allocation_history.len(), 1);
        assert_eq!(current[0].allocation_history[0].sampled_at, 1);
        assert!(current[1].allocation_history.is_empty());
        assert_eq!(current[0].usage.as_ref().unwrap().allocated_bytes, 8192);
        assert_eq!(current[0].status, UsageHealthStatus::Stale);
        assert_eq!(current[0].capture_status, "stale");
        assert!(current[0].measurement.stale);
        assert_eq!(
            current[0].measurement.error_code,
            Some("latest_probe_failed")
        );
        assert_eq!(current[1].status, UsageHealthStatus::Unavailable);
    }

    #[test]
    fn overview_history_is_bounded_and_follows_each_database_across_reordering() {
        let mut prior = vec![];
        for time in 1..=MAX_ALLOCATION_SAMPLES + 1 {
            let mut current = vec![
                sample_record("core", Some(8192)),
                sample_record("shared", Some(4096)),
            ];
            if time % 2 == 0 {
                current.reverse();
            }
            for row in &mut current {
                row.usage.as_mut().unwrap().sampled_at = time as i64;
            }
            merge_overview_samples(&mut current, &prior);
            prior = current;
        }
        for row in &prior {
            assert_eq!(row.allocation_history.len(), MAX_ALLOCATION_SAMPLES);
            assert_eq!(row.allocation_history[0].sampled_at, 2);
            assert!(row.allocation_history.iter().all(|sample| {
                sample.allocated_bytes == row.usage.as_ref().unwrap().allocated_bytes
            }));
        }

        let mut changed = sample_record("shared", Some(12288));
        changed.policy = Some(StorePolicyWire::Dedicated {
            guild_id: "42".into(),
        });
        changed.usage.as_mut().unwrap().sampled_at = 100;
        merge_overview_samples(std::slice::from_mut(&mut changed), &prior);
        assert_eq!(changed.allocation_history.len(), 1);
    }

    fn fixture() -> (Arc<ApiState>, std::path::PathBuf) {
        let path = std::env::temp_dir().join(format!(
            "jmodguard_api_usage_{:032x}.db",
            rand::random::<u128>()
        ));
        let db = Db::open(&path, 2).unwrap();
        let mut cfg = jmodguard::config::ApiProcessConfig::default();
        cfg.bot.owner_id = 99;
        cfg.db.path = path.clone();
        (ApiState::new(cfg, db).unwrap(), path)
    }

    async fn signed_in(app: &ApiState, user_id: u64) -> Session {
        let session = Session::new(None, Arc::new(MemoryStore::default()), None);
        session
            .insert(super::super::SESSION_USER, user_id)
            .await
            .unwrap();
        session
            .insert(super::super::SESSION_TOKEN, "test-token")
            .await
            .unwrap();
        let now = Instant::now();
        app.user_cache.insert(
            user_id,
            (
                now,
                super::super::oauth::DiscordUser {
                    id: user_id.to_string(),
                    username: "tester".into(),
                    global_name: None,
                    avatar: None,
                },
            ),
        );
        app.guild_cache.insert(user_id, (now, Arc::from([])));
        session
    }

    #[tokio::test]
    async fn owner_read_rejects_anonymous_nonowner_and_untrusted_origin() {
        let (app, path) = fixture();
        let mut headers = HeaderMap::new();
        let origin = reqwest::Url::parse(&app.cfg.web.base_url)
            .unwrap()
            .origin()
            .ascii_serialization();
        headers.insert(ORIGIN, HeaderValue::from_str(&origin).unwrap());
        let anonymous = Session::new(None, Arc::new(MemoryStore::default()), None);
        assert_eq!(
            authorize(&app, &anonymous, &headers).await.unwrap_err().0,
            StatusCode::UNAUTHORIZED
        );
        let nonowner = signed_in(&app, 42).await;
        assert_eq!(
            authorize(&app, &nonowner, &headers).await.unwrap_err().0,
            StatusCode::FORBIDDEN
        );
        let owner = signed_in(&app, 99).await;
        assert!(authorize(&app, &owner, &headers).await.is_ok());
        assert_eq!(
            authorize(&app, &owner, &HeaderMap::new())
                .await
                .unwrap_err()
                .0,
            StatusCode::FORBIDDEN
        );
        drop((owner, nonowner, anonymous, app));
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
        jmodguard::tenant::remove_sidecars(&path);
    }

    #[tokio::test]
    async fn authorization_runs_before_cached_owner_data() {
        let (app, path) = fixture();
        app.usage_cache.state.lock().await.overview =
            Some(UsageSnapshot::new(UsageOverviewResponse {
                databases: vec![sample_record("core", Some(4096))],
                catalog_status: "available",
                generated_at: 1,
            }));
        let session = signed_in(&app, 42).await;
        let mut headers = HeaderMap::new();
        let origin = reqwest::Url::parse(&app.cfg.web.base_url)
            .unwrap()
            .origin()
            .ascii_serialization();
        headers.insert(ORIGIN, HeaderValue::from_str(&origin).unwrap());
        assert_eq!(
            overview(State(app.clone()), session, headers)
                .await
                .unwrap_err()
                .0,
            StatusCode::FORBIDDEN
        );
        drop(app);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
        jmodguard::tenant::remove_sidecars(&path);
    }

    #[tokio::test]
    async fn selected_core_detail_does_not_require_guild_catalog() {
        let (app, path) = fixture();
        app.db
            .with_conn(|conn| {
                conn.execute_batch_bounded("DROP TABLE guild_store_catalog", 64_000_000)?;
                Ok(())
            })
            .await
            .unwrap();
        let core = records(&app, true, Some("core")).await.unwrap();
        assert_eq!(core.len(), 1);
        assert_eq!(core[0].id, "core");
        assert_eq!(core[0].availability, "available");
        assert!(records(&app, false, None).await.is_err());
        drop(app);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
        jmodguard::tenant::remove_sidecars(&path);
    }

    #[tokio::test]
    async fn cold_catalog_outage_retains_real_core_overview_samples() {
        let (app, path) = fixture();
        app.db
            .with_conn(|conn| {
                conn.execute_batch_bounded("DROP TABLE guild_store_catalog", 64_000_000)?;
                Ok(())
            })
            .await
            .unwrap();
        let session = signed_in(&app, 99).await;
        let mut headers = HeaderMap::new();
        let origin = reqwest::Url::parse(&app.cfg.web.base_url)
            .unwrap()
            .origin()
            .ascii_serialization();
        headers.insert(ORIGIN, HeaderValue::from_str(&origin).unwrap());
        let read = || overview(State(app.clone()), session.clone(), headers.clone());
        let initial = read().await.unwrap().0;
        assert_eq!(initial.catalog_status, "unavailable");
        assert_eq!(initial.databases.len(), 1);
        let core = &initial.databases[0];
        assert_eq!(core.id, "core");
        assert_eq!(core.allocation_history.len(), 1);
        assert_eq!(
            core.allocation_history[0].allocated_bytes,
            core.usage.as_ref().unwrap().allocated_bytes
        );
        assert_eq!(
            read().await.unwrap().0.databases[0]
                .allocation_history
                .len(),
            1
        );
        // Simulate the previous poll without waiting for a minute of wall time.
        let previous = initial.generated_at - 60;
        {
            let mut cache = app.usage_cache.state.lock().await;
            let sample = cache.overview.as_mut().unwrap();
            sample.cached_at = None;
            sample.value.databases[0].allocation_history[0].sampled_at = previous;
        }
        let next = read().await.unwrap().0;
        assert_eq!(next.catalog_status, "unavailable");
        let core = &next.databases[0];
        assert!(!core.stale);
        assert_eq!(core.allocation_history.len(), 2);
        assert_eq!(core.allocation_history[0].sampled_at, previous);
        assert_eq!(
            core.allocation_history[1].sampled_at,
            core.usage.as_ref().unwrap().sampled_at
        );
        drop(app);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
        jmodguard::tenant::remove_sidecars(&path);
    }

    #[tokio::test]
    async fn selected_guild_detail_returns_only_its_catalog_entry() {
        use jmodguard::db::guild_stores::{StoreId, register_store};
        let (app, path) = fixture();
        let selected = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let unrelated = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        register_store(
            &app.db,
            StoreId::parse(selected).unwrap(),
            StorePolicy::Shared,
        )
        .await
        .unwrap();
        register_store(
            &app.db,
            StoreId::parse(unrelated).unwrap(),
            StorePolicy::Shared,
        )
        .await
        .unwrap();
        let rows = records(&app, true, Some(selected)).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, selected);
        assert_eq!(rows[0].availability, "unavailable");
        assert_eq!(
            rows[0].measurement.error_code,
            Some("store_unconfigured_or_unavailable")
        );
        drop(app);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
        jmodguard::tenant::remove_sidecars(&path);
    }

    #[tokio::test]
    async fn cached_overview_stays_available_when_probe_slots_are_busy() {
        let (app, path) = fixture();
        let session = signed_in(&app, 99).await;
        let mut headers = HeaderMap::new();
        let origin = reqwest::Url::parse(&app.cfg.web.base_url)
            .unwrap()
            .origin()
            .ascii_serialization();
        headers.insert(ORIGIN, HeaderValue::from_str(&origin).unwrap());
        let mut databases = vec![sample_record("core", Some(4096))];
        merge_overview_samples(&mut databases, &[]);
        app.usage_cache.state.lock().await.overview =
            Some(UsageSnapshot::expired(UsageOverviewResponse {
                databases,
                catalog_status: "available",
                generated_at: 1,
            }));
        let fresh = overview(State(app.clone()), session.clone(), headers.clone())
            .await
            .unwrap();
        let core = &fresh.0.databases[0];
        let history = &core.allocation_history;
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].allocated_bytes, 4096);
        assert_eq!(
            history[1].sampled_at,
            core.usage.as_ref().unwrap().sampled_at
        );
        assert_eq!(
            history[1].allocated_bytes,
            core.usage.as_ref().unwrap().allocated_bytes
        );

        let _one = app
            .usage_cache
            .probes
            .clone()
            .acquire_owned()
            .await
            .unwrap();
        let _two = app
            .usage_cache
            .probes
            .clone()
            .acquire_owned()
            .await
            .unwrap();
        let response = tokio::time::timeout(
            Duration::from_millis(200),
            overview(State(app.clone()), session, headers),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(response.0.databases[0].id, "core");
        assert_eq!(response.0.databases[0].allocation_history.len(), 2);
        drop(app);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
        jmodguard::tenant::remove_sidecars(&path);
    }

    #[tokio::test]
    async fn prune_preserves_stale_usage_fallbacks_past_refresh_ttl_and_cleans_idle_gates() {
        let (app, path) = fixture();
        let store_id = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        {
            let mut cache = app.usage_cache.state.lock().await;
            cache.overview = Some(UsageSnapshot::expired(UsageOverviewResponse {
                databases: vec![sample_record("core", Some(16384))],
                catalog_status: "available",
                generated_at: 1,
            }));
            cache.detail.insert(
                store_id.to_owned(),
                UsageSnapshot::expired(sample_record(store_id, Some(8192))),
            );
        }
        app.usage_cache
            .detail_gates
            .insert(store_id.to_owned(), Arc::new(tokio::sync::Mutex::new(())));
        // Sweep after refresh deadlines have passed: idle gate is reclaimed,
        // while bounded last-known overview and detail snapshots survive.
        app.usage_cache.prune().await;
        assert!(
            app.usage_cache.detail_gates.is_empty(),
            "idle detail gate must be reclaimed"
        );

        // Break the catalog so both refreshes fail and must fall back to stale.
        app.db
            .with_conn(|conn| {
                conn.execute_batch_bounded("DROP TABLE guild_store_catalog", 64_000_000)?;
                Ok(())
            })
            .await
            .unwrap();
        let session = signed_in(&app, 99).await;
        let mut headers = HeaderMap::new();
        let origin = reqwest::Url::parse(&app.cfg.web.base_url)
            .unwrap()
            .origin()
            .ascii_serialization();
        headers.insert(ORIGIN, HeaderValue::from_str(&origin).unwrap());

        let overview_reply = overview(State(app.clone()), session.clone(), headers.clone())
            .await
            .expect("overview must fall back to stale measurements after sweep");
        assert_eq!(overview_reply.0.catalog_status, "unavailable");
        assert_eq!(
            overview_reply.0.databases[0]
                .usage
                .as_ref()
                .unwrap()
                .allocated_bytes,
            16384
        );
        assert_eq!(
            overview_reply.0.databases[0].status,
            UsageHealthStatus::Stale
        );
        assert!(overview_reply.0.databases[0].measurement.stale);

        let detail_reply = detail(
            State(app.clone()),
            Path(store_id.to_owned()),
            session,
            headers,
        )
        .await
        .expect("detail must fall back to stale measurements after sweep");
        assert_eq!(detail_reply.0.usage.as_ref().unwrap().allocated_bytes, 8192);
        assert_eq!(detail_reply.0.status, UsageHealthStatus::Stale);
        assert!(detail_reply.0.measurement.stale);

        drop(app);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
        jmodguard::tenant::remove_sidecars(&path);
    }
}
