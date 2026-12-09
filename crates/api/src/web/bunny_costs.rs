//! Owner-only estimates from Bunny statistics. HTTP and database work run in
//! the background; Bot Resources renders a sanitized, in-memory snapshot.

mod client;

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use chrono::{DateTime, Datelike as _, Days as CalendarDays, Months, NaiveDate, Utc};
use jmodguard::db::bunny_costs::{
    self as db, BunnyCdnUsage, BunnyCostSnapshot, BunnyCpuAverages, BunnyDayCost as Cost,
    BunnyMonthData as MonthData, BunnyService as Service, CostDays as Days,
    EarlierBunnyCostSnapshot, SourceDigest,
};
use jmodguard::db::{ControlOp, ControlReply};
use reqwest::header::HeaderValue;
use serde::Serialize;

use super::state::ApiState;
use client::{Client, McChart};

const REFRESH: Duration = Duration::from_hours(6);
const RETRY: Duration = Duration::from_mins(15);
const DEADLINE: Duration = Duration::from_secs(5);
const HISTORY_MONTHS: Months = Months::new(12);
const MAGIC_HOURLY_FULL_DAYS: CalendarDays = CalendarDays::new(6);

fn retention(service: Service) -> CalendarDays {
    CalendarDays::new(match service {
        Service::CoreDatabase | Service::GuildDatabase => 180,
        Service::MagicContainers | Service::Storage | Service::Cdn => 365,
    })
}

struct Source {
    service: Service,
    // Neither this type nor the outbound client implements Debug.
    id: String,
    key: HeaderValue,
    cdn_standard_pricing: bool,
}

impl Source {
    fn new(service: Service, id: String, key: &str, cdn_standard_pricing: bool) -> Option<Self> {
        if id.is_empty()
            || id.len() > 128
            || !id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
            || key.is_empty()
            || key.len() > 256
        {
            return None;
        }
        let mut key = HeaderValue::from_str(key).ok()?;
        key.set_sensitive(true);
        Some(Self {
            service,
            id,
            key,
            cdn_standard_pricing,
        })
    }

    fn digest(&self) -> SourceDigest {
        digest(&self.id)
    }

    /// Uppercase hex digests of every spelling of the configured resource,
    /// canonical first. Bunny reads a pull zone ID as an integer, so
    /// zero-padded spellings name the same zone.
    fn spellings(&self) -> Vec<String> {
        let hex = |id: &str| {
            digest(id)
                .iter()
                .map(|byte| format!("{byte:02X}"))
                .collect()
        };
        if self.service != Service::Cdn {
            return vec![hex(&self.id)];
        }
        let id = self.id.trim_start_matches('0');
        (0..=128 - id.len())
            .map(|zeros| hex(&format!("{}{id}", "0".repeat(zeros))))
            .collect()
    }

    fn summarize(&self, data: &mut MonthData, month: NaiveDate, observed: DateTime<Utc>) {
        if let Some(cdn) = &data.cdn {
            data.month_to_date = self
                .cdn_standard_pricing
                .then(|| client::standard_cdn_cost(cdn.usage.bandwidth_bytes));
        }
        data.summarize(self.service, month, observed);
    }

    fn apply_stored_cdn_pricing(&self, row: &mut BunnyCostSnapshot) {
        if self.service == Service::Cdn {
            // A row saved before this startup can contain a different pricing
            // assumption. Use its coverage and original observation time.
            row.data.month_to_date = None;
            row.data.projection = None;
            if let Some(observed) = DateTime::from_timestamp(row.fetched_at, 0) {
                self.summarize(&mut row.data, row.month, observed);
            }
        }
    }
}

fn digest(id: &str) -> SourceDigest {
    let digest = ring::digest::digest(&ring::digest::SHA256, id.as_bytes());
    let mut bytes = [0; 32];
    bytes.copy_from_slice(digest.as_ref());
    bytes
}

struct Config {
    sources: Vec<Source>,
    has_scoped_key: bool,
}

impl Config {
    fn load(get: impl Fn(&str) -> Option<String>) -> Self {
        let mc_key = get("JMODGUARD_BUNNY_MC_STATS_KEY");
        let data_key = get("JMODGUARD_BUNNY_DATA_STATS_KEY");
        let cdn_key = get("JMODGUARD_BUNNY_CDN_STATS_KEY");
        let has_scoped_key = [&mc_key, &data_key, &cdn_key]
            .iter()
            .any(|key| key.as_deref().is_some_and(|key| !key.is_empty()));
        let cdn_key = cdn_key.filter(|key| key.bytes().all(|byte| byte.is_ascii_graphic()));
        let mc = get("JMODGUARD_BUNNY_MC_APP_ID");
        let core = get("JMODGUARD_BUNNY_DB_CORE_ID");
        let guild = get("JMODGUARD_BUNNY_DB_GUILD_ID");
        let storage = get("JMODGUARD_BUNNY_STORAGE_ZONE_ID");
        // Bunny's unscoped default is -1. Only a positive numeric ID
        // configures the CDN source.
        let cdn = get("JMODGUARD_BUNNY_PULL_ZONE_ID").filter(|id| {
            id.bytes().all(|byte| byte.is_ascii_digit()) && id.parse::<i64>().is_ok_and(|id| id > 0)
        });
        let cdn_standard_pricing =
            get("JMODGUARD_BUNNY_CDN_PRICING").as_deref() == Some("standard");
        let guild = guild.filter(|id| Some(id) != core.as_ref());
        let sources = [
            (Service::MagicContainers, mc, mc_key.as_deref()),
            (Service::CoreDatabase, core, data_key.as_deref()),
            (Service::GuildDatabase, guild, data_key.as_deref()),
            (Service::Storage, storage, data_key.as_deref()),
            (Service::Cdn, cdn, cdn_key.as_deref()),
        ]
        .into_iter()
        .filter_map(|(service, id, key)| {
            Source::new(
                service,
                id?,
                key?,
                service == Service::Cdn && cdn_standard_pricing,
            )
        })
        .collect();
        Self {
            sources,
            has_scoped_key,
        }
    }
}

/// Only fixed categories and bounded numeric status codes cross the HTTP
/// boundary. In particular, neither the response body nor the request URL
/// can reach logs or the cache.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Failure {
    Configuration,
    Transport,
    Http(u16),
    Timeout,
    Response,
    Persistence,
}

fn warn(service: Service, failure: Failure) {
    tracing::warn!(
        service = service.name(),
        ?failure,
        "Bunny statistics refresh failed"
    );
}

#[derive(Clone, Copy)]
struct Window {
    month: NaiveDate,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
}

impl Window {
    fn query_dates(self) -> (String, String) {
        // Use half-open windows internally and an inclusive upper query bound.
        (
            client::query_time(self.from),
            client::query_time(self.to - chrono::TimeDelta::milliseconds(1)),
        )
    }

    fn day(self, time: DateTime<Utc>) -> Option<NaiveDate> {
        (self.from <= time && time < self.to).then(|| time.date_naive())
    }

    fn month_days(self) -> f64 {
        (shift_month(self.month, 1) - self.month).num_days() as f64
    }
}

fn midnight(date: NaiveDate) -> DateTime<Utc> {
    date.and_time(chrono::NaiveTime::MIN).and_utc()
}

fn month_start(date: NaiveDate) -> NaiveDate {
    date.with_day(1).expect("day one exists in every month")
}

fn shift_month(month: NaiveDate, offset: i32) -> NaiveDate {
    if offset < 0 {
        month - Months::new(offset.unsigned_abs())
    } else {
        month + Months::new(offset.unsigned_abs())
    }
}

fn backfill_windows(service: Service, now: DateTime<Utc>) -> Vec<Window> {
    // Round forward to a full UTC day so every request stays within the
    // provider's retention even when the worker starts late in the day.
    let earliest = midnight(now.date_naive() - retention(service) + CalendarDays::new(1));
    let month = month_start(now.date_naive());
    (1..=12)
        .map(|offset| shift_month(month, -offset))
        .map(|previous| Window {
            month: previous,
            from: midnight(previous).max(earliest),
            to: midnight(shift_month(previous, 1)),
        })
        // Let the provider finish publishing the last UTC day's data.
        .filter(|window| {
            window.from < window.to && (now - window.to).num_seconds() >= REFRESH.as_secs() as i64
        })
        .collect()
}

async fn collect(
    client: &Client,
    source: &Source,
    window: Window,
    historical: bool,
) -> Result<MonthData, Failure> {
    let mut data = MonthData::default();
    match source.service {
        Service::MagicContainers => {
            if historical {
                client
                    .mc_days(source, window, McChart::Daily, &mut data)
                    .await?;
            } else {
                client.mc_summary(source, window, &mut data).await?;
                // Use the most recent six full days plus today's closed hours.
                let recent = midnight(window.to.date_naive() - MAGIC_HOURLY_FULL_DAYS);
                let hourly_from = window.from.max(recent);
                client
                    .mc_days(
                        source,
                        Window {
                            to: hourly_from,
                            ..window
                        },
                        McChart::Daily,
                        &mut data,
                    )
                    .await?;
                client
                    .mc_days(
                        source,
                        Window {
                            from: hourly_from,
                            ..window
                        },
                        McChart::Hourly,
                        &mut data,
                    )
                    .await?;
            }
            data.magic_cpu_from_current_hours = true;
            data.magic_cpu_percent_converted = true;
        }
        Service::CoreDatabase | Service::GuildDatabase => {
            data.days = client.database_days(source, window, !historical).await?;
        }
        Service::Storage => data.days = client.storage_days(source, window).await?,
        Service::Cdn => client.cdn_month(source, window, &mut data).await?,
    }
    // Allow the same publication lag for a day at the end of a live
    // window as for the final day at month rollover.
    let complete_to = if historical {
        window.to
    } else {
        window.to - REFRESH
    };
    for (date, day) in &mut data.days {
        day.complete = *date < complete_to.date_naive();
    }
    source.summarize(&mut data, window.month, window.to);
    Ok(data)
}

#[derive(Clone, Default)]
struct Feed {
    months: BTreeMap<NaiveDate, BunnyCostSnapshot>,
    failed: bool,
    /// Uppercase hex digest of the configured resource's canonical spelling.
    source: String,
    /// Past months saved for previously configured resources.
    earlier: BTreeMap<NaiveDate, Vec<EarlierBunnyCostSnapshot>>,
}

#[derive(Default)]
enum CacheState {
    #[default]
    NotConfigured,
    Unavailable(&'static str),
    Configured(BTreeMap<Service, Feed>),
}

#[derive(Default)]
pub(super) struct Cache(RwLock<CacheState>);

impl Cache {
    fn set_state(&self, new_state: CacheState) {
        if let Ok(mut state) = self.0.write() {
            *state = new_state;
        }
    }

    fn enable(&self, config: &Config) {
        let state = if !config.sources.is_empty() {
            CacheState::Configured(
                config
                    .sources
                    .iter()
                    .map(|source| (source.service, Feed::default()))
                    .collect(),
            )
        } else if config.has_scoped_key {
            CacheState::Unavailable("invalid_collector_configuration")
        } else {
            CacheState::NotConfigured
        };
        self.set_state(state);
    }

    #[cfg(test)]
    pub(super) fn configure_for_test(&self, get: impl Fn(&str) -> Option<String>) {
        self.enable(&Config::load(get));
    }

    fn publish(&self, service: Service, feed: &Feed) {
        if let Ok(mut cache) = self.0.write()
            && let CacheState::Configured(services) = &mut *cache
            && let Some(slot) = services.get_mut(&service)
        {
            *slot = feed.clone();
        }
    }

    pub(super) fn view(&self, now: DateTime<Utc>) -> Provider {
        let Ok(cache) = self.0.read() else {
            return Provider::Unavailable {
                reason: "collector_cache_unavailable",
            };
        };
        let feeds = match &*cache {
            CacheState::NotConfigured => return Provider::default(),
            CacheState::Unavailable(reason) => return Provider::Unavailable { reason },
            CacheState::Configured(feeds) => feeds,
        };
        let month = month_start(now.date_naive());
        let magic: Vec<_> = feeds.get(&Service::MagicContainers).into_iter().collect();
        let storage: Vec<_> = feeds.get(&Service::Storage).into_iter().collect();
        let cdn: Vec<_> = feeds.get(&Service::Cdn).into_iter().collect();
        let databases: Vec<_> = [Service::CoreDatabase, Service::GuildDatabase]
            .iter()
            .filter_map(|service| feeds.get(service))
            .collect();
        // The newest past month with a cost from a resource that is no longer
        // configured marks where the service's configured resource changed.
        let changed = |feeds: &[&Feed]| {
            (1..=12)
                .map(|offset| shift_month(month, -offset))
                .find(|previous| month_rows(feeds, *previous).1)
        };
        let changed = [
            changed(&magic),
            changed(&databases),
            changed(&storage),
            changed(&cdn),
        ];
        let mut history = Vec::new();
        for offset in (1..=12).rev() {
            let previous = shift_month(month, -offset);
            let [
                magic_changed,
                database_changed,
                storage_changed,
                cdn_changed,
            ] = changed.map(|month| month == Some(previous));
            let magic_containers = historic(&magic, previous, magic_changed);
            let database = historic(&databases, previous, database_changed);
            let storage = historic(&storage, previous, storage_changed);
            let cdn = historic(&cdn, previous, cdn_changed);
            if magic_containers.is_some()
                || database.is_some()
                || storage.is_some()
                || cdn.is_some()
            {
                history.push(HistoryMonth {
                    month: previous.format("%Y-%m").to_string(),
                    magic_containers,
                    database,
                    storage,
                    cdn,
                });
            }
        }
        let mc_month = magic.first().and_then(|feed| feed.months.get(&month));
        let breakdown = mc_month.map(|row| {
            let days = row.data.days.values();
            let egress_rate_unknown = row.data.egress_rate_unknown();
            MagicBreakdown {
                cpu: days
                    .clone()
                    .filter_map(|day| day.hourly_cpu_cost)
                    .reduce(|a, b| a + b),
                ram: (!row.data.days.is_empty()).then(|| days.clone().map(|day| day.ram).sum()),
                egress: (!row.data.days.is_empty() && !egress_rate_unknown)
                    .then(|| days.clone().map(|day| day.egress).sum()),
                egress_rate_unknown,
                volume: row.data.allocated_volume_cost,
            }
        });
        Provider::Configured(Box::new(Report {
            month: month.format("%Y-%m").to_string(),
            magic_containers: current(&magic, month),
            magic_breakdown: breakdown,
            magic_cpu_hourly_averages: mc_month.and_then(|row| row.data.cpu_hourly_averages),
            database: current(&databases, month),
            storage: current(&storage, month),
            cdn: current(&cdn, month),
            cdn_usage: cdn
                .first()
                .and_then(|feed| feed.months.get(&month))
                .and_then(|row| row.data.cdn.as_ref())
                .map(|cdn| cdn.usage.clone()),
            history,
        }))
    }
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(super) enum Provider {
    NotConfigured { reason: &'static str },
    Unavailable { reason: &'static str },
    Configured(Box<Report>),
}

impl Default for Provider {
    fn default() -> Self {
        Self::NotConfigured {
            reason: "no_scoped_read_only_key",
        }
    }
}

#[derive(Serialize)]
pub(super) struct Report {
    pub(super) month: String,
    pub(super) magic_containers: Current,
    pub(super) magic_breakdown: Option<MagicBreakdown>,
    pub(super) magic_cpu_hourly_averages: Option<BunnyCpuAverages>,
    pub(super) database: Current,
    pub(super) storage: Current,
    pub(super) cdn: Current,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) cdn_usage: Option<BunnyCdnUsage>,
    pub(super) history: Vec<HistoryMonth>,
}

#[derive(Serialize)]
pub(super) struct MagicBreakdown {
    pub(super) cpu: Option<f64>,
    pub(super) ram: Option<f64>,
    pub(super) egress: Option<f64>,
    pub(super) egress_rate_unknown: bool,
    pub(super) volume: Option<f64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum CurrentStatus {
    Available,
    Partial,
    Unavailable,
}

#[derive(Serialize)]
pub(super) struct Current {
    pub(super) status: CurrentStatus,
    pub(super) configured_resources: usize,
    pub(super) month_to_date_usd: Option<f64>,
    pub(super) projected_usd: Option<f64>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(super) projection_partial: bool,
    pub(super) last_updated_secs: Option<i64>,
    pub(super) partial: bool,
}

impl Default for Current {
    fn default() -> Self {
        Self {
            status: CurrentStatus::Unavailable,
            configured_resources: 0,
            month_to_date_usd: None,
            projected_usd: None,
            projection_partial: false,
            last_updated_secs: None,
            partial: false,
        }
    }
}

fn current(feeds: &[&Feed], month: NaiveDate) -> Current {
    let mut view = Current {
        configured_resources: feeds.len(),
        ..Current::default()
    };
    let rows: Vec<_> = feeds
        .iter()
        .filter_map(|feed| feed.months.get(&month))
        .collect();
    view.month_to_date_usd = rows
        .iter()
        .filter_map(|row| row.data.month_to_date)
        .reduce(|a, b| a + b);
    view.projected_usd = rows
        .iter()
        .filter_map(|row| row.data.projection)
        .reduce(|a, b| a + b);
    view.projection_partial = view.projected_usd.is_some()
        && rows
            .iter()
            .filter(|row| row.data.projection.is_some())
            .count()
            < feeds.len();
    // A combined estimate is dated by its oldest contributing observation.
    view.last_updated_secs = rows
        .iter()
        .filter(|row| {
            feeds.len() == 1
                || row.data.month_to_date.is_some()
                || row.data.projection.is_some()
                || row.data.cdn.is_some()
        })
        .map(|row| row.fetched_at)
        .min();
    let missing_feed_amounts = rows.len() != feeds.len()
        || (feeds.len() > 1
            && rows
                .iter()
                .any(|row| row.data.month_to_date.is_none() || row.data.projection.is_none()));
    let has_values = view.month_to_date_usd.is_some()
        || view.projected_usd.is_some()
        || rows.iter().any(|row| row.data.cdn.is_some());
    view.partial = rows.iter().any(|row| row.data.partial) || (has_values && missing_feed_amounts);
    if has_values && !feeds.iter().any(|feed| feed.failed) {
        view.status = if missing_feed_amounts {
            CurrentStatus::Partial
        } else {
            CurrentStatus::Available
        };
    }
    view
}

#[derive(Serialize)]
pub(super) struct HistoricalCost {
    pub(super) usd: Option<f64>,
    pub(super) partial: bool,
    pub(super) egress_rate_unknown: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(super) resource_changed: bool,
}

#[derive(Serialize)]
pub(super) struct HistoryMonth {
    pub(super) month: String,
    pub(super) magic_containers: Option<HistoricalCost>,
    pub(super) database: Option<HistoricalCost>,
    pub(super) storage: Option<HistoricalCost>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) cdn: Option<HistoricalCost>,
}

fn reported(row: &BunnyCostSnapshot) -> bool {
    row.data.month_to_date.is_some() || row.data.egress_rate_unknown()
}

/// Unpriced CDN traffic still shows that a month's known cost is incomplete.
fn unpriced_traffic(row: &BunnyCostSnapshot) -> bool {
    row.data.month_to_date.is_none()
        && row
            .data
            .cdn
            .as_ref()
            .is_some_and(|cdn| cdn.usage.bandwidth_bytes > 0)
}

/// A month's rows with each resource counted once: the configured resources'
/// rows, then earlier rows with a cost or unpriced traffic. A database whose
/// role was swapped keeps its earlier row when its current role has none.
/// Also reports whether a cost from a resource that is no longer configured
/// contributed.
fn month_rows<'a>(feeds: &[&'a Feed], month: NaiveDate) -> (Vec<&'a BunnyCostSnapshot>, bool) {
    let mut seen = Vec::new();
    let mut rows = Vec::new();
    for feed in feeds {
        if let Some(row) = feed.months.get(&month) {
            // Another spelling of the zone can have saved more of the month
            // than a backfill clipped at the retention boundary. Use the
            // widest saved window that contains the configured one.
            let wider = row.data.cdn.as_ref().and_then(|clipped| {
                feed.earlier
                    .get(&month)
                    .into_iter()
                    .flatten()
                    .filter(|alias| alias.source == feed.source)
                    .filter_map(|alias| Some((alias, alias.snapshot.data.cdn.as_ref()?)))
                    .filter(|(_, saved)| {
                        saved.from <= clipped.from
                            && saved.through >= clipped.through
                            && (saved.from, saved.through) != (clipped.from, clipped.through)
                    })
                    .max_by_key(|(alias, saved)| {
                        (saved.through - saved.from, alias.snapshot.fetched_at)
                    })
                    .map(|(alias, _)| &alias.snapshot)
            });
            seen.push(feed.source.as_str());
            rows.push(wider.unwrap_or(row));
        }
    }
    let mut retired = false;
    for row in feeds
        .iter()
        .filter_map(|feed| feed.earlier.get(&month))
        .flatten()
    {
        let snapshot = &row.snapshot;
        if (reported(snapshot) || unpriced_traffic(snapshot))
            && !seen.contains(&row.source.as_str())
        {
            seen.push(&row.source);
            rows.push(snapshot);
            retired |= reported(snapshot) && !feeds.iter().any(|feed| feed.source == row.source);
        }
    }
    (rows, retired)
}

fn historic(feeds: &[&Feed], month: NaiveDate, resource_changed: bool) -> Option<HistoricalCost> {
    let missing = feeds
        .iter()
        .any(|feed| !feed.months.contains_key(&month) && !feed.earlier.contains_key(&month));
    let (rows, _) = month_rows(feeds, month);
    let egress_rate_unknown = rows.iter().any(|row| row.data.egress_rate_unknown());
    let usd = rows
        .iter()
        .filter_map(|row| row.data.month_to_date)
        .reduce(|a, b| a + b);
    let end = shift_month(month, 1);
    (usd.is_some() || egress_rate_unknown).then(|| HistoricalCost {
        usd,
        partial: missing
            || rows.iter().any(|row| {
                !row.data.covers(month, end) || (rows.len() > 1 && row.data.month_to_date.is_none())
            }),
        egress_rate_unknown,
        resource_changed,
    })
}

async fn save(
    app: &ApiState,
    source: &Source,
    feed: &mut Feed,
    month: NaiveDate,
    fetched_at: i64,
    data: MonthData,
) -> Result<(), Failure> {
    let snapshot = BunnyCostSnapshot {
        month,
        fetched_at,
        data,
    };
    let reply = app
        .commit(ControlOp::StoreBunnyCostSnapshot {
            service: source.service,
            source_digest: source.digest(),
            snapshot,
        })
        .await
        .map_err(|_| Failure::Persistence)?;
    let ControlReply::Saved { body } = reply else {
        return Err(Failure::Persistence);
    };
    let mut stored = serde_json::from_value(body).map_err(|_| Failure::Persistence)?;
    source.apply_stored_cdn_pricing(&mut stored);
    feed.months.insert(month, stored);
    app.bunny_costs.publish(source.service, feed);
    Ok(())
}

async fn refresh_current(
    app: &ApiState,
    client: &Client,
    source: &Source,
    feed: &mut Feed,
    now: DateTime<Utc>,
) -> Result<(), Failure> {
    let month = month_start(now.date_naive());
    let first = month - HISTORY_MONTHS;
    let mut stored =
        db::bunny_cost_snapshots(&app.db, source.service, source.digest(), first, month)
            .await
            .map_err(|_| Failure::Persistence)?;
    for row in &mut stored {
        source.apply_stored_cdn_pricing(row);
    }
    feed.months = stored.into_iter().map(|row| (row.month, row)).collect();
    let earlier = db::earlier_bunny_cost_snapshots(
        &app.db,
        source.service,
        source.digest(),
        first,
        shift_month(month, -1),
    )
    .await
    .map_err(|_| Failure::Persistence)?;
    let spellings = source.spellings();
    feed.source.clone_from(&spellings[0]);
    feed.earlier = BTreeMap::new();
    for mut row in earlier {
        // Another spelling of the configured zone is the same resource and
        // uses its pricing. A different resource keeps its saved estimate.
        if spellings.contains(&row.source) {
            row.source.clone_from(&feed.source);
            source.apply_stored_cdn_pricing(&mut row.snapshot);
        }
        feed.earlier
            .entry(row.snapshot.month)
            .or_default()
            .push(row);
    }
    app.bunny_costs.publish(source.service, feed);

    let from = midnight(month);
    if now <= from {
        return Ok(());
    }
    if !feed.failed
        && feed.months.get(&month).is_some_and(|row| {
            (source.service != Service::MagicContainers || row.data.magic_cpu_from_current_hours)
                && (0..REFRESH.as_secs() as i64).contains(&(now.timestamp() - row.fetched_at))
        })
    {
        return Ok(());
    }

    let data = collect(
        client,
        source,
        Window {
            month,
            from,
            to: now,
        },
        false,
    )
    .await?;
    feed.failed = false;
    save(app, source, feed, month, now.timestamp(), data).await
}

async fn refresh(
    app: &ApiState,
    client: &Client,
    source: &Source,
    feed: &mut Feed,
    now: DateTime<Utc>,
) -> Result<(), Failure> {
    let result = refresh_current(app, client, source, feed, now).await;
    if let Err(failure) = result {
        feed.failed = true;
        app.bunny_costs.publish(source.service, feed);
        warn(source.service, failure);
    }
    result
}

async fn backfill(
    app: &ApiState,
    client: &Client,
    source: &Source,
    feed: &mut Feed,
    now: DateTime<Utc>,
) -> Result<(), Failure> {
    let mut hourly_failure = None;
    for window in backfill_windows(source.service, now) {
        let saved = feed.months.get(&window.month);
        let historical = saved.filter(|row| {
            row.data.magic_cpu_from_current_hours && row.fetched_at >= window.to.timestamp()
        });
        let hourly_from = window
            .from
            .max(midnight(now.date_naive() - MAGIC_HOURLY_FULL_DAYS));
        let fetch_hourly = source.service == Service::MagicContainers
            && hourly_from < window.to
            && historical.is_none_or(|row| !row.data.magic_hourly_history_fetched);
        let covered = saved.filter(|row| {
            (source.service != Service::MagicContainers || historical.is_some())
                && row
                    .data
                    .covers(window.from.date_naive(), window.to.date_naive())
        });
        if !fetch_hourly && covered.is_some() {
            continue;
        }
        // Pace historical requests and prioritize the current cycle.
        tokio::time::sleep(Duration::from_secs(2)).await;
        let mut data = match covered {
            Some(row) => row.data.clone(),
            None => collect(client, source, window, true).await?,
        };
        if fetch_hourly {
            // A failed request or invalid CPU sample cannot alter daily usage.
            let mut hourly = MonthData::default();
            let result = client
                .mc_days(
                    source,
                    Window {
                        from: hourly_from,
                        ..window
                    },
                    McChart::HourlyCpu,
                    &mut hourly,
                )
                .await;
            match result {
                Ok(()) => {
                    data.magic_hourly_history_fetched = true;
                    for (date, cpu) in hourly.days {
                        let day = data.days.entry(date).or_insert_with(|| {
                            // Carry saved usage for older writers. An omitted date
                            // can only inherit daily completion from history.
                            let mut day = saved
                                .and_then(|row| row.data.days.get(&date))
                                .copied()
                                .unwrap_or_default();
                            day.complete &= historical.is_some();
                            day
                        });
                        day.hourly_cpu_cost = if day.complete {
                            day.hourly_cpu_cost.or(cpu.hourly_cpu_cost)
                        } else {
                            cpu.hourly_cpu_cost.or(day.hourly_cpu_cost)
                        };
                    }
                    source.summarize(&mut data, window.month, window.to);
                }
                Err(failure) => {
                    hourly_failure = Some(failure);
                    if covered.is_some() {
                        continue;
                    }
                }
            }
        }
        save(app, source, feed, window.month, now.timestamp(), data).await?;
    }
    // Retry CPU while the lookback still reaches this month, after saving daily
    // usage and letting older windows run.
    hourly_failure.map_or(Ok(()), Err)
}

async fn run(app: Arc<ApiState>, client: Arc<Client>, source: Source) {
    let mut feed = Feed::default();
    let mut retry = RETRY;
    loop {
        let now = Utc::now();
        let current = refresh(&app, &client, &source, &mut feed, now).await;
        let history = if current.is_ok() {
            backfill(&app, &client, &source, &mut feed, now).await
        } else {
            current
        };
        if let Err(failure) = history {
            if current.is_ok() {
                warn(source.service, failure);
            }
            tokio::time::sleep(retry).await;
            retry = (retry * 2).min(REFRESH);
        } else {
            retry = RETRY;
            tokio::time::sleep(REFRESH).await;
        }
    }
}

pub fn spawn(app: &Arc<ApiState>) {
    let config = Config::load(|name| std::env::var(name).ok());
    spawn_with_config(app, config, "https://api.bunny.net");
}

fn spawn_with_config(app: &Arc<ApiState>, config: Config, base: &str) {
    if config.sources.is_empty() {
        app.bunny_costs.enable(&config);
        return;
    }
    let Ok(client) = Client::new(base, DEADLINE) else {
        app.bunny_costs
            .set_state(CacheState::Unavailable("collector_start_failed"));
        tracing::warn!("Bunny statistics client could not start");
        return;
    };
    app.bunny_costs.enable(&config);
    let client = Arc::new(client);
    for source in config.sources {
        tokio::spawn(run(Arc::clone(app), Arc::clone(&client), source));
    }
}

#[cfg(test)]
mod tests;
