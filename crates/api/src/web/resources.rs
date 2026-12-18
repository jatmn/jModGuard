//! Owner-only Bot Resources: current samples for the bot and API plus their
//! rolled-up history. The API's current values are read live from this
//! process; the bot's come from the status row it saves each minute. History
//! reads are cached briefly so refreshing the page cannot multiply database
//! reads. The optional Bunny estimates come from the background collector.
use super::bunny_costs::Provider;
use super::state::ApiState;
use super::usage::authorize;
use axum::Json;
use axum::extract::{Query, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use jmodguard::cgroup::CgroupRelation;
use jmodguard::config::HostingEstimateConfig;
use jmodguard::db::{self, ResourceRecords};
use jmodguard::resources::{
    self, HOUR_SECS, MINUTE_SECS, ProcessStatus, Rollup, RollupBuilder, latency_quantile_ms,
};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::value::{RawValue, to_raw_value};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tower_sessions::cookie::time;
use tower_sessions::session::{Id, Record};
use tower_sessions::{MemoryStore, SessionStore, session_store};

type Reply = Result<Response, (StatusCode, Json<Value>)>;

/// History reads are reused this long; the bot saves one minute at a time.
const HISTORY_TTL: Duration = Duration::from_secs(20);
/// A database read slower than this serves the last history, marked stale.
const HISTORY_DEADLINE: Duration = Duration::from_secs(8);
/// Grace past two sampler intervals before a value is marked stale.
const STALE_GRACE_MS: u64 = 5_000;
/// Label breakdown rows returned per family.
const TOP_LABELS: usize = 12;
/// Sessions tracked for the active-session gauge; matches the store's own growth.
const MAX_TRACKED_SESSIONS: usize = 100_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ResourceRange {
    Hour,
    Day,
    Week,
    Month,
}

impl ResourceRange {
    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "1h" => Some(Self::Hour),
            "24h" => Some(Self::Day),
            "7d" => Some(Self::Week),
            "30d" => Some(Self::Month),
            _ => None,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Hour => "1h",
            Self::Day => "24h",
            Self::Week => "7d",
            Self::Month => "30d",
        }
    }

    /// Every range draws at most 180 points per process.
    fn window(self, now_secs: i64) -> ResourceWindow {
        let (span_secs, duration, bucket_secs) = match self {
            Self::Hour => (MINUTE_SECS, 3_600, 60),
            Self::Day => (MINUTE_SECS, 86_400, 600),
            Self::Week => (HOUR_SECS, 7 * 86_400, HOUR_SECS),
            Self::Month => (HOUR_SECS, 30 * 86_400, 4 * HOUR_SECS),
        };
        let to_secs = now_secs - now_secs.rem_euclid(bucket_secs) + bucket_secs;
        // A rollup is eligible once it can contain a completed minute. An
        // open hour becomes eligible when its first minute completes.
        let last_minute = now_secs - now_secs.rem_euclid(MINUTE_SECS) - MINUTE_SECS;
        let eligible_to_secs = last_minute - last_minute.rem_euclid(span_secs) + span_secs;
        ResourceWindow {
            span_secs,
            bucket_secs,
            from_secs: to_secs - duration,
            to_secs,
            eligible_to_secs,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ResourceWindow {
    span_secs: i64,
    bucket_secs: i64,
    from_secs: i64,
    to_secs: i64,
    eligible_to_secs: i64,
}

struct CachedHistory {
    /// Completion time of the last refresh attempt, including failures.
    checked_at: Instant,
    /// The last attempt's window, which can differ from the prepared data.
    window: ResourceWindow,
    prepared: Option<Arc<PreparedHistory>>,
    status: &'static str,
}

enum HistoryRefresh {
    ReadFailed,
    Preparation(serde_json::Result<Arc<PreparedHistory>>),
}

impl CachedHistory {
    fn refreshed(window: ResourceWindow, previous: Option<Self>, refresh: HistoryRefresh) -> Self {
        let last = || {
            previous.and_then(|entry| entry.prepared).filter(|history| {
                history.window.to_secs == window.to_secs
                    && history.window.eligible_to_secs <= window.eligible_to_secs
            })
        };
        let (prepared, status) = match refresh {
            HistoryRefresh::Preparation(Ok(history)) => (Some(history), "available"),
            HistoryRefresh::Preparation(Err(error)) => {
                tracing::warn!(%error, "Bot Resources history preparation failed");
                (last(), "preparation_failed")
            }
            HistoryRefresh::ReadFailed => {
                let prepared = last();
                let status = if prepared.is_some() {
                    "stale"
                } else {
                    "unavailable"
                };
                (prepared, status)
            }
        };
        Self {
            checked_at: Instant::now(),
            window,
            prepared,
            status,
        }
    }

    fn result(&self) -> (Option<Arc<PreparedHistory>>, &'static str) {
        (self.prepared.clone(), self.status)
    }
}

/// Encoded history and saved bot status from one database snapshot.
struct PreparedHistory {
    window: ResourceWindow,
    bot: Box<RawValue>,
    api: Box<RawValue>,
    combined_memory_peak: PairedMemoryPeak,
    bot_status: Option<ProcessStatus>,
}

impl PreparedHistory {
    fn new(records: ResourceRecords, window: &ResourceWindow) -> serde_json::Result<Self> {
        let ResourceWindow {
            from_secs,
            to_secs,
            bucket_secs,
            ..
        } = *window;
        Ok(Self {
            window: *window,
            bot: to_raw_value(&history_json(&records.bot, from_secs, to_secs, bucket_secs))?,
            api: to_raw_value(&history_json(&records.api, from_secs, to_secs, bucket_secs))?,
            combined_memory_peak: combined_memory_peak(&records.bot, &records.api, window),
            bot_status: records
                .statuses
                .into_iter()
                .find(|(process, _, _)| process == "bot")
                .map(|(_, _, status)| status),
        })
    }
}

#[derive(Default)]
pub struct ResourceCache {
    entries: tokio::sync::Mutex<HashMap<ResourceRange, CachedHistory>>,
    gate: tokio::sync::Mutex<()>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResourcesQuery {
    range: Option<String>,
}

fn error(status: StatusCode, message: &'static str) -> (StatusCode, Json<Value>) {
    (status, Json(json!({"error": message})))
}

/// `GET` or `POST /api/owner/resources?range=1h|24h|7d|30d` (default 24h).
pub async fn overview(
    State(app): State<Arc<ApiState>>,
    session: tower_sessions::Session,
    headers: HeaderMap,
    Query(query): Query<ResourcesQuery>,
) -> Reply {
    overview_with_clock(&app, session, headers, query, Utc::now).await
}

async fn overview_with_clock(
    app: &Arc<ApiState>,
    session: tower_sessions::Session,
    headers: HeaderMap,
    query: ResourcesQuery,
    clock: impl FnOnce() -> DateTime<Utc>,
) -> Reply {
    authorize(app, &session, &headers).await?;
    let range = ResourceRange::parse(query.range.as_deref().unwrap_or("24h"))
        .ok_or_else(|| error(StatusCode::BAD_REQUEST, "range must be 1h, 24h, 7d or 30d"))?;
    let now = clock();
    let now_ms = now.timestamp_millis();
    let (prepared, history_status) = history(app, range, now_ms / 1000).await;
    let api_status = ProcessStatus::current(api_interval_ms());
    Ok(build_response(
        range,
        now_ms,
        prepared.as_deref(),
        history_status,
        &api_status,
        &app.cfg.web.hosting_estimate,
        app.bunny_costs.view(now),
    ))
}

fn memory_billing(config: &HostingEstimateConfig) -> Value {
    let rates = config.enabled.then(|| {
        json!({
            "memory_usd_per_block_hour": config.memory_usd_per_block_hour,
            "cpu_usd_per_core_hour": config.cpu_usd_per_core_hour,
        })
    });
    json!({
        "block_mib": HostingEstimateConfig::MEMORY_BLOCK_MIB,
        "rates": rates,
    })
}

fn api_interval_ms() -> u64 {
    u64::try_from(jmodguard::cgroup::SAMPLE_INTERVAL.as_millis()).unwrap_or(5_000)
}

async fn history(
    app: &Arc<ApiState>,
    range: ResourceRange,
    now_secs: i64,
) -> (Option<Arc<PreparedHistory>>, &'static str) {
    let window = range.window(now_secs);
    {
        let cache = app.resource_cache.entries.lock().await;
        if let Some(entry) = cache.get(&range)
            && entry.checked_at.elapsed() < HISTORY_TTL
            && entry.window == window
        {
            return entry.result();
        }
    }
    // One history refresh at a time; a waiting reader reuses its result.
    let _gate = app.resource_cache.gate.lock().await;
    {
        let cache = app.resource_cache.entries.lock().await;
        if let Some(entry) = cache.get(&range)
            && entry.checked_at.elapsed() < HISTORY_TTL
            && entry.window == window
        {
            return entry.result();
        }
    }
    let read = tokio::time::timeout(
        HISTORY_DEADLINE,
        db::resource_records(&app.db, window.span_secs, window.from_secs, window.to_secs),
    )
    .await;
    let refresh = match read {
        Ok(Ok(records)) => {
            HistoryRefresh::Preparation(PreparedHistory::new(records, &window).map(Arc::new))
        }
        _ => HistoryRefresh::ReadFailed,
    };
    let mut cache = app.resource_cache.entries.lock().await;
    let previous = cache.remove(&range);
    let entry = CachedHistory::refreshed(window, previous, refresh);
    let result = entry.result();
    cache.insert(range, entry);
    result
}

#[derive(Serialize)]
struct ResourcesOverview<'a> {
    bucket_secs: i64,
    cgroup_relation: Value,
    combined_memory_peak: Option<&'a PairedMemoryPeak>,
    from_secs: i64,
    generated_at_ms: i64,
    history_status: &'static str,
    memory_billing: Value,
    processes: ResourceProcesses<'a>,
    provider: Provider,
    range: &'static str,
    rows_read: Value,
    span_secs: i64,
    to_secs: i64,
}

#[derive(Serialize)]
struct ResourceProcesses<'a> {
    api: ResourceProcessView<'a>,
    bot: ResourceProcessView<'a>,
}

#[derive(Serialize)]
struct ResourceProcessView<'a> {
    current: Value,
    history: Option<&'a RawValue>,
}

fn build_response(
    range: ResourceRange,
    now_ms: i64,
    prepared: Option<&PreparedHistory>,
    history_status: &'static str,
    api_status: &ProcessStatus,
    estimate: &HostingEstimateConfig,
    provider: Provider,
) -> Response {
    let ResourceWindow {
        span_secs,
        bucket_secs,
        from_secs,
        to_secs,
        ..
    } = prepared.map_or_else(|| range.window(now_ms / 1000), |history| history.window);
    let bot_status = prepared.and_then(|history| history.bot_status.as_ref());
    let (memory_relation, cpu_relation) =
        bot_status.map_or((CgroupRelation::Unknown, CgroupRelation::Unknown), |bot| {
            (
                bot.cgroup_scopes.memory_relation(&api_status.cgroup_scopes),
                bot.cgroup_scopes.cpu_relation(&api_status.cgroup_scopes),
            )
        });
    let estimate_relation = |relation| match relation {
        CgroupRelation::Unverified if estimate.assume_disjoint_cgroups => {
            json!("operator_declared_disjoint")
        }
        _ => json!(relation),
    };
    Json(ResourcesOverview {
        bucket_secs,
        cgroup_relation: json!({
            "memory": estimate_relation(memory_relation),
            "cpu": estimate_relation(cpu_relation),
        }),
        combined_memory_peak: prepared.map(|history| &history.combined_memory_peak),
        from_secs,
        generated_at_ms: now_ms,
        history_status,
        memory_billing: memory_billing(estimate),
        processes: ResourceProcesses {
            api: ResourceProcessView {
                current: current(Some(api_status), now_ms),
                history: prepared.map(|history| history.api.as_ref()),
            },
            bot: ResourceProcessView {
                current: current(bot_status, now_ms),
                history: prepared.map(|history| history.bot.as_ref()),
            },
        },
        provider,
        range: range.label(),
        rows_read: json!({"status": "unavailable", "reason": "not_reported_by_database_client"}),
        span_secs,
        to_secs,
    })
    .into_response()
}

/// The current view with its freshness. A missing status is unavailable;
/// a status older than two refresh intervals is stale.
pub(super) fn current(status: Option<&ProcessStatus>, now_ms: i64) -> Value {
    let Some(status) = status else {
        return json!({"availability": "unavailable", "stale": false});
    };
    let stale_after_ms = status.interval_ms.saturating_mul(2) + STALE_GRACE_MS;
    let age_ms = status
        .sampled_at_ms
        .map(|at| u64::try_from(now_ms.saturating_sub(at)).unwrap_or(0));
    json!({
        "sampled_at_ms": status.sampled_at_ms,
        "interval_ms": status.interval_ms,
        "info": status.info,
        "cpu_tenths": status.cpu_tenths,
        "memory": status.memory,
        "disk": status.disk,
        "gauges": status.gauges,
        "availability": if status.sampled_at_ms.is_some() { "available" } else { "unavailable" },
        "age_ms": age_ms,
        "stale_after_ms": stale_after_ms,
        "stale": age_ms.is_none_or(|age| age > stale_after_ms),
        "uptime_ms": (status.info.started_at_ms > 0).then(|| now_ms.saturating_sub(status.info.started_at_ms)),
    })
}

#[derive(Serialize)]
struct PairedMemoryPeak {
    peak_bytes: Option<u64>,
    periods: u64,
    total_periods: i64,
}

/// The largest bot plus API memory peak over eligible periods that both
/// processes recorded. Each process's peak can come at a different moment of
/// the period, so the sum is an upper bound within those paired periods.
fn combined_memory_peak(
    bot: &[Rollup],
    api: &[Rollup],
    window: &ResourceWindow,
) -> PairedMemoryPeak {
    let in_range = |row: &&Rollup| {
        row.start_secs >= window.from_secs && row.start_secs < window.eligible_to_secs
    };
    let api: HashMap<i64, u64> = api
        .iter()
        .filter(in_range)
        .filter_map(|row| Some((row.start_secs, row.memory_max_bytes?)))
        .collect();
    let mut periods = 0_u64;
    let mut peak = None;
    for row in bot.iter().filter(in_range) {
        let (Some(bot_bytes), Some(api_bytes)) = (row.memory_max_bytes, api.get(&row.start_secs))
        else {
            continue;
        };
        periods += 1;
        peak = peak.max(Some(bot_bytes.saturating_add(*api_bytes)));
    }
    PairedMemoryPeak {
        peak_bytes: peak,
        periods,
        total_periods: (window.eligible_to_secs - window.from_secs) / window.span_secs,
    }
}

/// Downsamples stored rollups onto a fixed grid of `bucket`-second points.
/// A bucket without rows has null values (drawn as a gap, never as zero).
fn history_json(rows: &[Rollup], from_secs: i64, to_secs: i64, bucket: i64) -> Value {
    let mut points = Vec::new();
    let mut total = Rollup::empty(from_secs, to_secs - from_secs);
    let mut rows = rows
        .iter()
        .filter(|row| row.start_secs >= from_secs && row.start_secs < to_secs)
        .peekable();
    let mut start = from_secs;
    while start < to_secs {
        let mut merged = Rollup::empty(start, bucket);
        while let Some(row) = rows.next_if(|row| row.start_secs < start + bucket) {
            merged.absorb(row);
            total.absorb(row);
        }
        points.push(point_json(&merged));
        start += bucket;
    }
    let restarts = total
        .data
        .starts
        .iter()
        .filter(|at| **at >= from_secs * 1000)
        .count();
    let window_minutes = (to_secs - from_secs) / 60;
    json!({
        "points": points,
        "minutes": total.data.minutes,
        "coverage": if window_minutes > 0 { f64::from(total.data.minutes) / window_minutes as f64 } else { 0.0 },
        "cpu_avg_tenths": total.cpu_avg_tenths,
        "cpu_peak_tenths": total.cpu_max_tenths,
        "memory_avg_bytes": total.memory_avg_bytes,
        "memory_peak_bytes": total.memory_max_bytes,
        "totals": total.data.counters,
        "per_minute": per_minute(&total),
        "p50_ms": latency_quantile_ms(&total.data.latency, 0.5),
        "p95_ms": latency_quantile_ms(&total.data.latency, 0.95),
        "latency_requests": total.data.latency.iter().sum::<u64>(),
        "breakdowns": breakdowns(&total.data.labelled),
        "gauges_peak": total.data.gauges,
        "restarts": (total.data.minutes > 0).then_some(restarts),
        "starts": total.data.starts,
    })
}

fn per_minute(rollup: &Rollup) -> Map<String, Value> {
    let minutes = f64::from(rollup.data.minutes);
    if minutes == 0.0 {
        return Map::new();
    }
    rollup
        .data
        .counters
        .iter()
        .map(|(name, value)| (name.clone(), json!(*value as f64 / minutes)))
        .collect()
}

fn point_json(rollup: &Rollup) -> Value {
    if rollup.data.minutes == 0 {
        return json!({"t": rollup.start_secs, "minutes": 0});
    }
    json!({
        "t": rollup.start_secs,
        "minutes": rollup.data.minutes,
        "cpu_avg_tenths": rollup.cpu_avg_tenths,
        "cpu_max_tenths": rollup.cpu_max_tenths,
        "memory_avg_bytes": rollup.memory_avg_bytes,
        "memory_max_bytes": rollup.memory_max_bytes,
        "rates": per_minute(rollup),
        "p95_ms": latency_quantile_ms(&rollup.data.latency, 0.95),
        "gauges": rollup.data.gauges,
    })
}

fn breakdowns(labelled: &BTreeMap<String, BTreeMap<String, u64>>) -> Value {
    labelled
        .iter()
        .map(|(family, labels)| {
            let mut rows: Vec<(&String, &u64)> = labels.iter().collect();
            rows.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
            rows.truncate(TOP_LABELS);
            (family.clone(), json!(rows))
        })
        .collect::<Map<String, Value>>()
        .into()
}

/// Records the matched Axum route template on the active `http.request` span.
/// Keeping only the route template avoids unbounded cardinality and never logs
/// user-supplied path segments or query strings.
pub async fn record_matched_route(request: Request, next: Next) -> Response {
    if let Some(matched) = request.extensions().get::<axum::extract::MatchedPath>() {
        tracing::Span::current().record("route", matched.as_str());
    }
    next.run(request).await
}

fn request_latency_ms(elapsed: Duration) -> u64 {
    // A duration even slightly above an inclusive bound belongs in the next bucket.
    u64::try_from(elapsed.as_nanos().div_ceil(1_000_000)).unwrap_or(u64::MAX)
}

/// Counts this API's requests: total, 4xx and 5xx, latency to response
/// headers, and response bytes when the length is known. Liveness and
/// readiness probes are not counted.
#[tracing::instrument(
    name = "http.request",
    skip_all,
    fields(
        method = %request.method(),
        route = tracing::field::Empty,
        status = tracing::field::Empty,
    )
)]
pub async fn count_request(request: Request, next: Next) -> Response {
    let probe = matches!(
        request.uri().path(),
        "/health" | "/health/" | "/ready" | "/ready/"
    );
    let started = Instant::now();
    let response = next.run(request).await;
    tracing::Span::current().record("status", response.status().as_u16());
    if probe {
        return response;
    }
    resources::count("api_requests", 1);
    match response.status().as_u16() {
        400..=499 => resources::count("api_4xx", 1),
        500..=599 => resources::count("api_5xx", 1),
        _ => {}
    }
    resources::observe_latency_ms(request_latency_ms(started.elapsed()));
    let length = response
        .headers()
        .get(axum::http::header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok()?.parse::<u64>().ok())
        .or_else(|| axum::body::HttpBody::size_hint(response.body()).exact());
    if let Some(length) = length {
        resources::count("api_bytes_out", length);
    }
    response
}

fn tracked_sessions() -> &'static Mutex<HashMap<Id, time::OffsetDateTime>> {
    static SESSIONS: std::sync::OnceLock<Mutex<HashMap<Id, time::OffsetDateTime>>> =
        std::sync::OnceLock::new();
    SESSIONS.get_or_init(|| Mutex::new(HashMap::new()))
}

type SessionMap = Mutex<HashMap<Id, Record>>;

fn native_session_stores() -> &'static Mutex<Vec<std::sync::Weak<SessionMap>>> {
    static STORES: std::sync::OnceLock<Mutex<Vec<std::sync::Weak<SessionMap>>>> =
        std::sync::OnceLock::new();
    STORES.get_or_init(|| Mutex::new(Vec::new()))
}

/// Authoritative in-memory session store for production API instances.
/// Unlike `tower_sessions::MemoryStore`, expiry checks and reclamation operate
/// atomically under the single store mutex so every expired row is reclaimed
/// without a secondary index cap and concurrent renewals (`save`) never race
/// with periodic eviction.
#[derive(Clone, Debug)]
pub struct EvictingSessionStore {
    sessions: Arc<SessionMap>,
}

impl Default for EvictingSessionStore {
    fn default() -> Self {
        Self::new()
    }
}

impl EvictingSessionStore {
    pub fn new() -> Self {
        let sessions = Arc::new(Mutex::new(HashMap::new()));
        let mut stores = native_session_stores().lock();
        stores.retain(|weak| weak.strong_count() > 0);
        stores.push(Arc::downgrade(&sessions));
        Self { sessions }
    }

    pub fn evict_expired(&self) -> usize {
        self.evict_expired_at(time::OffsetDateTime::now_utc())
    }

    pub(crate) fn evict_expired_at(&self, now: time::OffsetDateTime) -> usize {
        let mut sessions = self.sessions.lock();
        let before = sessions.len();
        sessions.retain(|_, record| record.expiry_date > now);
        let removed = before.saturating_sub(sessions.len());
        if sessions.capacity() > sessions.len().saturating_mul(4).max(64) {
            sessions.shrink_to_fit();
        }
        removed
    }

    pub(crate) fn load_at(&self, id: &Id, now: time::OffsetDateTime) -> Option<Record> {
        let mut sessions = self.sessions.lock();
        match sessions.get(id) {
            Some(record) if record.expiry_date > now => Some(record.clone()),
            Some(_) => {
                sessions.remove(id);
                None
            }
            None => None,
        }
    }
}

#[async_trait::async_trait]
impl SessionStore for EvictingSessionStore {
    async fn create(&self, record: &mut Record) -> session_store::Result<()> {
        let mut sessions = self.sessions.lock();
        while sessions.contains_key(&record.id) {
            record.id = Id::default();
        }
        sessions.insert(record.id, record.clone());
        Ok(())
    }

    async fn save(&self, record: &Record) -> session_store::Result<()> {
        let mut sessions = self.sessions.lock();
        sessions.insert(record.id, record.clone());
        Ok(())
    }

    async fn load(&self, id: &Id) -> session_store::Result<Option<Record>> {
        Ok(self.load_at(id, time::OffsetDateTime::now_utc()))
    }

    async fn delete(&self, id: &Id) -> session_store::Result<()> {
        let mut sessions = self.sessions.lock();
        sessions.remove(id);
        Ok(())
    }
}

/// Unexpired sessions this process has stored.
fn active_sessions() -> usize {
    let now = time::OffsetDateTime::now_utc();
    let native_count = {
        let mut stores = native_session_stores().lock();
        let mut count = 0usize;
        stores.retain(|weak| {
            let Some(store) = weak.upgrade() else {
                return false;
            };
            let sessions = store.lock();
            count = count.saturating_add(
                sessions
                    .values()
                    .filter(|record| record.expiry_date > now)
                    .count(),
            );
            true
        });
        count
    };
    let tracked = tracked_sessions().lock();
    native_count.saturating_add(tracked.values().filter(|expiry| **expiry > now).count())
}

fn track_session(record: &Record) {
    let mut sessions = tracked_sessions().lock();
    if sessions.len() >= MAX_TRACKED_SESSIONS {
        let now = time::OffsetDateTime::now_utc();
        sessions.retain(|_, expiry| *expiry > now);
    }
    if sessions.len() < MAX_TRACKED_SESSIONS || sessions.contains_key(&record.id) {
        sessions.insert(record.id, record.expiry_date);
    }
}

fn forget_session(id: &Id) {
    tracked_sessions().lock().remove(id);
}

/// Wrapper for externally supplied `MemoryStore` instances (used by test
/// fixtures that inspect or seed `MemoryStore` directly), observed for the
/// active-session count.
#[derive(Clone, Debug)]
pub struct CountedStore(pub MemoryStore);

#[async_trait::async_trait]
impl SessionStore for CountedStore {
    async fn create(&self, record: &mut Record) -> session_store::Result<()> {
        self.0.create(record).await?;
        track_session(record);
        Ok(())
    }

    async fn save(&self, record: &Record) -> session_store::Result<()> {
        self.0.save(record).await?;
        track_session(record);
        Ok(())
    }

    async fn load(&self, id: &Id) -> session_store::Result<Option<Record>> {
        let record = self.0.load(id).await?;
        match &record {
            None => forget_session(id),
            Some(record) => track_session(record),
        }
        Ok(record)
    }

    async fn delete(&self, id: &Id) -> session_store::Result<()> {
        self.0.delete(id).await?;
        forget_session(id);
        Ok(())
    }
}

/// Folds this API's samples into minutes kept for the bot to collect.
pub async fn run_rollups(log_dir: Option<std::path::PathBuf>, poll_start: tokio::time::Instant) {
    let mut builder = RollupBuilder::default();
    let mut tick = jmodguard::idle_poll::IdlePoll::ApiResources
        .interval(poll_start, jmodguard::cgroup::SAMPLE_INTERVAL);
    loop {
        tokio::select! {
            _ = jmodguard::shutdown_signal() => break,
            _ = tick.tick() => {}
        }
        resources::set_gauge(
            "sessions_active",
            i64::try_from(active_sessions()).unwrap_or(i64::MAX),
        );
        let now_secs = resources::unix_ms_now() / 1000;
        let Some(minute) = builder.observe(now_secs, jmodguard::cgroup::latest_container_sample())
        else {
            continue;
        };
        resources::publish_recent(minute);
        let dir = log_dir.clone();
        if let Ok(disk) =
            tokio::task::spawn_blocking(move || resources::measure_disk(dir.as_deref())).await
        {
            resources::set_disk(disk);
        }
    }
}

#[cfg(test)]
pub(super) mod tests;
