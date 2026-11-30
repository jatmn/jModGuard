use std::collections::BTreeMap;
use std::time::Duration;

use chrono::{DateTime, NaiveDate, SecondsFormat, Utc};
use jmodguard::db::bunny_costs::{
    BunnyCdnChart, BunnyCdnMonth, BunnyCdnUsage, MAGIC_CONTAINER_CPU_CORES_PER_PERCENT,
};
use reqwest::header::HeaderValue;
use serde::{Deserialize, de::DeserializeOwned};

use super::{BunnyCpuAverages, Cost, Days, Failure, MonthData, Source, Window};

const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
const GB: f64 = 1_000_000_000.0;
const RAM_BLOCK: f64 = 64.0 * 1024.0 * 1024.0;
// List prices checked 2026-11-26. See docs/CONFIGURATION.md for the sources
// and assumptions, including the Storage tier.
const RAM_BLOCK_HOUR: f64 = 0.0003125;
const CPU_CORE_HOUR: f64 = 0.02;
const VOLUME_GB_MONTH: f64 = 0.10;
const STORAGE_GB_MONTH: f64 = 0.01;
// Lowest Standard Network regional rate (Europe & North America).
// https://bunny.net/pricing/cdn/ checked 2026-11-29.
const CDN_STANDARD_MIN_USD_PER_GB: f64 = 0.01;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum McChart {
    Daily,
    Hourly,
    HourlyCpu,
}

pub(super) struct Client {
    http: reqwest::Client,
    base: reqwest::Url,
}

impl Client {
    pub(super) fn new(base: &str, timeout: Duration) -> Result<Self, Failure> {
        let base = reqwest::Url::parse(base).map_err(|_| Failure::Configuration)?;
        let http = jmodguard_updater::http_client_builder()
            .timeout(timeout)
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .no_proxy()
            .http1_only()
            .build()
            .map_err(|_| Failure::Configuration)?;
        Ok(Self { http, base })
    }

    async fn get<T: DeserializeOwned>(
        &self,
        source: &Source,
        path: &[&str],
        query: &[(&str, &str)],
    ) -> Result<T, Failure> {
        let mut url = self.base.clone();
        url.path_segments_mut()
            .map_err(|_| Failure::Configuration)?
            .extend(path);
        if !query.is_empty() {
            url.query_pairs_mut().extend_pairs(query);
        }
        let key: HeaderValue = source.key.clone();
        // Drop third-party error objects at the boundary. They can contain the
        // URL or response body. HTTP/1 and the default quiet connection keep
        // HTTP/2 frames and raw wire data out of transport trace output.
        let mut response = self
            .http
            .get(url)
            .header("accesskey", key)
            .send()
            .await
            .map_err(transport_failure)?;
        if !response.status().is_success() {
            return Err(Failure::Http(response.status().as_u16()));
        }

        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(transport_failure)? {
            if chunk.len() > MAX_RESPONSE_BYTES - body.len() {
                return Err(Failure::Response);
            }
            body.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&body).map_err(|_| Failure::Response)
    }

    pub(super) async fn mc_summary(
        &self,
        source: &Source,
        window: Window,
        data: &mut MonthData,
    ) -> Result<(), Failure> {
        let summary: McSummary = self
            .get(source, &["mc", "apps", &source.id, "summary"], &[])
            .await?;
        data.projection = Some(nonnegative(summary.monthly_cost)?);
        let elapsed_days =
            (window.to - super::midnight(window.month)).num_seconds() as f64 / 86_400.0;
        data.allocated_volume_cost = summary
            .total_volume_size_in_gb
            .and_then(|gb| nonnegative(gb).ok())
            .map(|gb| gb * VOLUME_GB_MONTH * elapsed_days / window.month_days());
        Ok(())
    }

    pub(super) async fn mc_days(
        &self,
        source: &Source,
        window: Window,
        chart: McChart,
        data: &mut MonthData,
    ) -> Result<(), Failure> {
        let hourly = chart != McChart::Daily;
        let hours = if hourly { 1 } else { 24 };
        let seconds = 3600 * hours;
        // Bunny can return buckets past toDate, including the open bucket.
        // Restrict queries and pricing to complete hours or UTC days.
        let to = DateTime::from_timestamp(window.to.timestamp().div_euclid(seconds) * seconds, 0)
            .ok_or(Failure::Response)?;
        if window.from >= to {
            return Ok(());
        }
        let (from_date, to_date) = Window { to, ..window }.query_dates();
        let granularity = if hourly { "Hourly" } else { "Daily" };
        let charts: McCharts = self
            .get(
                source,
                &["mc", "apps", &source.id, "statistics", "charts"],
                &[
                    ("fromDate", &from_date),
                    ("toDate", &to_date),
                    ("granularity", granularity),
                ],
            )
            .await?;
        let range = window.from..to;
        let hours = hours as f64;
        // The measured CPU chart is a percentage of the pod allocation.
        // Only closed hourly CPU points contribute to the sum of core-hours.
        if hourly {
            for series in charts.cpu.into_values() {
                let mut latest = None;
                for (&time, &percent) in series.chart.range(range.clone()) {
                    let cores = nonnegative(percent)? * MAGIC_CONTAINER_CPU_CORES_PER_PERCENT;
                    let day = data.days.entry(time.date_naive()).or_default();
                    *day.hourly_cpu_cost.get_or_insert(0.0) += cores * CPU_CORE_HOUR;
                    latest = Some((time, cores));
                }
                if chart == McChart::Hourly
                    && let Some((sampled_at, cores)) = latest
                {
                    match &mut data.cpu_hourly_averages {
                        Some(cpu) if sampled_at < cpu.sampled_at => {}
                        Some(cpu) if sampled_at == cpu.sampled_at => {
                            cpu.min = cpu.min.min(cores);
                            cpu.max = cpu.max.max(cores);
                        }
                        _ => {
                            data.cpu_hourly_averages = Some(BunnyCpuAverages {
                                sampled_at,
                                min: cores,
                                max: cores,
                            });
                        }
                    }
                }
            }
        }
        if chart == McChart::HourlyCpu {
            return Ok(());
        }
        // RAM points are sample-weighted means. Traffic points sum bytes
        // for their bucket at either granularity.
        let days = &mut data.days;
        for series in charts.ram.into_values() {
            for (&time, &value) in series.chart.range(range.clone()) {
                let blocks = (nonnegative(value)? / RAM_BLOCK).ceil().max(1.0);
                days.entry(time.date_naive()).or_default().ram += blocks * hours * RAM_BLOCK_HOUR;
            }
        }
        for series in charts.traffic.into_values() {
            let rate = series.region.as_deref().and_then(egress_usd_per_gb);
            for (&time, &value) in series.chart.range(range.clone()) {
                let bytes = nonnegative(value)?;
                let cost = days.entry(time.date_naive()).or_default();
                if let Some(rate) = rate {
                    cost.egress += bytes / GB * rate;
                } else if bytes > 0.0 {
                    cost.egress_rate_unknown = true;
                }
            }
        }
        Ok(())
    }

    pub(super) async fn database_days(
        &self,
        source: &Source,
        window: Window,
        current: bool,
    ) -> Result<Days, Failure> {
        let (from, to) = window.query_dates();
        let query = [("from", from.as_str()), ("to", to.as_str())];
        let mut path = ["database", "v2", "databases", &source.id, "statistics"];
        let stats: DatabaseStats = self.get(source, &path, &query).await?;
        let mut days = Days::new();
        for (time, value) in stats.reads.data.into_iter().chain(stats.writes.data) {
            if let Some(day) = window.day(time) {
                nonnegative(value)?;
                // Bunny does not charge for Database during public preview.
                days.entry(day).or_default();
            }
        }
        if current {
            path[4] = "usage";
            let _: DatabaseUsage = self.get(source, &path, &query).await?;
        }
        Ok(days)
    }

    pub(super) async fn storage_days(
        &self,
        source: &Source,
        window: Window,
    ) -> Result<Days, Failure> {
        let (from, to) = window.query_dates();
        let stats: StorageStats = self
            .get(
                source,
                &["storagezone", &source.id, "statistics"],
                &[("dateFrom", &from), ("dateTo", &to)],
            )
            .await?;
        let mut days = Days::new();
        for (date, bytes) in stats.used {
            let day = parse_storage_date(&date).ok_or(Failure::Response)?;
            let start = super::midnight(day);
            if window.from <= start && start < window.to {
                let fraction = ((window.to - start).num_seconds() as f64 / 86_400.0).min(1.0);
                days.insert(
                    day,
                    Cost {
                        storage: nonnegative(bytes)? / GB * STORAGE_GB_MONTH * fraction
                            / window.month_days(),
                        ..Cost::default()
                    },
                );
            }
        }
        Ok(days)
    }

    pub(super) async fn cdn_month(
        &self,
        source: &Source,
        window: Window,
        data: &mut MonthData,
    ) -> Result<(), Failure> {
        let (from, to) = window.query_dates();
        let stats: CdnStats = self
            .get(
                source,
                &["statistics"],
                &[
                    ("pullZone", &source.id),
                    ("dateFrom", &from),
                    ("dateTo", &to),
                    ("loadBandwidthUsed", "true"),
                    ("loadUserBalanceHistory", "false"),
                    ("loadOriginResponseTimes", "true"),
                    ("loadOriginTraffic", "true"),
                    ("loadRequestsServed", "true"),
                    ("loadOriginShieldBandwidth", "true"),
                    ("loadGeographicTrafficDistribution", "true"),
                    ("loadErrors", "true"),
                ],
            )
            .await?;
        let usage = stats.usage(window)?;
        data.cdn = Some(BunnyCdnMonth {
            from: window.from.date_naive(),
            through: window.to.date_naive(),
            usage,
        });
        Ok(())
    }
}

pub(super) fn standard_cdn_cost(bandwidth_bytes: u64) -> f64 {
    // Geographic traffic describes edge locations. Use the lowest Standard
    // rate because the statistics have no documented billable-region split.
    bandwidth_bytes as f64 / GB * CDN_STANDARD_MIN_USD_PER_GB
}

// Magic Containers list prices in USD/GB, also listed for Standard CDN:
// https://bunny.net/docs/magic-containers/pricing#network-traffic-usage
// https://bunny.net/pricing/
// Match published city names, documented MC CLI IDs, and Bunny's geography codes:
// https://bunny.net/docs/magic-containers/regions
// https://bunny.net/docs/cli/commands/sandbox
// https://bunny.net/docs/api-reference/core/pull-zone/add-pull-zone
fn egress_usd_per_gb(region: &str) -> Option<f64> {
    match region.trim().to_lowercase().as_str() {
        "eu"
        | "europe"
        | "us"
        | "north america"
        | "europe & north america"
        | "ams"
        | "ny"
        | "la"
        | "ashburn"
        | "atlanta"
        | "boston"
        | "chicago"
        | "dallas"
        | "denver"
        | "los angeles"
        | "miami"
        | "new york city"
        | "san jose"
        | "seattle"
        | "toronto"
        | "amsterdam"
        | "athens"
        | "bucharest"
        | "copenhagen"
        | "frankfurt"
        | "london"
        | "madrid"
        | "milan"
        | "paris"
        | "prague"
        | "stockholm"
        | "vienna"
        | "warsaw"
        | "zagreb" => Some(0.01),
        "sa" | "south america" | "bogota" | "bogotá" | "mexico city" | "sao paulo"
        | "são paulo" => Some(0.045),
        "asia" | "oceania" | "asia & oceania" | "bangkok" | "hong kong" | "jakarta"
        | "kuala lumpur" | "manila" | "singapore" | "tokyo" | "sydney" => Some(0.03),
        "af" | "africa" | "middle east" | "middle east & africa" | "johannesburg" | "lagos" => {
            Some(0.06)
        }
        _ => None,
    }
}

fn transport_failure(error: reqwest::Error) -> Failure {
    if error.is_timeout() {
        Failure::Timeout
    } else {
        Failure::Transport
    }
}

fn nonnegative(value: f64) -> Result<f64, Failure> {
    if (0.0..=1e18).contains(&value) {
        Ok(value)
    } else {
        Err(Failure::Response)
    }
}

pub(super) fn query_time(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn parse_storage_date(date: &str) -> Option<NaiveDate> {
    if let Ok(day) = NaiveDate::parse_from_str(date, "%Y-%m-%d") {
        Some(day)
    } else {
        date.parse::<DateTime<Utc>>()
            .ok()
            .map(|time| time.date_naive())
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct McSummary {
    monthly_cost: f64,
    total_volume_size_in_gb: Option<f64>,
}

#[derive(Deserialize)]
struct McCharts {
    #[serde(rename = "cpuUsageSplitChart", default)]
    cpu: BTreeMap<String, McSeries>,
    #[serde(rename = "ramUsageSplitChart")]
    ram: BTreeMap<String, McSeries>,
    #[serde(rename = "trafficSplitChart")]
    traffic: BTreeMap<String, McSeries>,
}

#[derive(Deserialize)]
struct McSeries {
    region: Option<String>,
    chart: BTreeMap<DateTime<Utc>, f64>,
}

#[derive(Deserialize)]
struct DatabaseStats {
    #[serde(rename = "RowReadCount", alias = "rowReadCount")]
    reads: DatabaseChart,
    #[serde(rename = "RowWriteCount", alias = "rowWriteCount")]
    writes: DatabaseChart,
}

#[derive(Deserialize)]
struct DatabaseChart {
    #[serde(rename = "Data", alias = "data")]
    data: Vec<(DateTime<Utc>, f64)>,
}

#[derive(Deserialize)]
struct DatabaseUsage {
    #[serde(rename = "RowsRead", alias = "rowsRead")]
    _rows_read: u64,
    #[serde(rename = "RowsWritten", alias = "rowsWritten")]
    _rows_written: u64,
}

#[derive(Deserialize)]
struct StorageStats {
    #[serde(rename = "StorageUsedChart")]
    used: BTreeMap<String, f64>,
}

type CdnSeries = Option<BTreeMap<DateTime<Utc>, f64>>;

// Deserialize only the metrics we use. Balance history and any other
// unrequested fields have no representation beyond the response parser.
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct CdnStats {
    total_bandwidth_used: u64,
    total_requests_served: u64,
    cache_hit_rate: f64,
    total_origin_traffic: u64,
    average_origin_response_time: u32,
    bandwidth_used_chart: CdnSeries,
    requests_served_chart: CdnSeries,
    cache_hit_rate_chart: CdnSeries,
    origin_traffic_chart: CdnSeries,
    origin_response_time_chart: CdnSeries,
    error3xx_chart: CdnSeries,
    error4xx_chart: CdnSeries,
    error5xx_chart: CdnSeries,
    geo_traffic_distribution: Option<BTreeMap<String, u64>>,
}

impl CdnStats {
    fn usage(self, window: Window) -> Result<BunnyCdnUsage, Failure> {
        let filtered = |series: CdnSeries| {
            series
                .into_iter()
                .flatten()
                .filter_map(|(time, value)| window.day(time).map(|day| (day, value)))
                .map(|(day, value)| Ok((day, nonnegative(value)?)))
                .collect::<Result<BunnyCdnChart, Failure>>()
        };
        let mut errors = [None; 3];
        let mut error_charts = std::array::from_fn(|_| BunnyCdnChart::new());
        for (index, series) in [
            self.error3xx_chart,
            self.error4xx_chart,
            self.error5xx_chart,
        ]
        .into_iter()
        .enumerate()
        {
            let reported = series.is_some();
            let chart = filtered(series)?;
            if reported {
                errors[index] = Some(nonnegative(chart.values().sum())?);
            }
            error_charts[index] = chart;
        }
        let mut countries = BTreeMap::<String, u64>::new();
        for (location, bytes) in self.geo_traffic_distribution.into_iter().flatten() {
            // Location labels can be "region: city, CC". Keep only the
            // country code and combine traffic from multiple edge locations.
            let code = location.rsplit(',').next().unwrap_or_default().trim();
            if bytes > 0 && code.len() == 2 && code.bytes().all(|byte| byte.is_ascii_alphabetic()) {
                let total = countries.entry(code.to_ascii_uppercase()).or_default();
                *total = total.checked_add(bytes).ok_or(Failure::Response)?;
            }
        }
        let mut top_countries: Vec<_> = countries.into_iter().collect();
        top_countries.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        top_countries.truncate(5);
        let cache_hit = filtered(self.cache_hit_rate_chart)?;
        if !(0.0..=100.0).contains(&self.cache_hit_rate)
            || cache_hit.values().any(|value| *value > 100.0)
        {
            return Err(Failure::Response);
        }
        Ok(BunnyCdnUsage {
            bandwidth_bytes: self.total_bandwidth_used,
            requests: self.total_requests_served,
            cache_hit_rate: self.cache_hit_rate,
            origin_bytes: self.total_origin_traffic,
            origin_response_ms: self.average_origin_response_time,
            errors,
            top_countries,
            bandwidth: filtered(self.bandwidth_used_chart)?,
            requests_served: filtered(self.requests_served_chart)?,
            cache_hit,
            origin_traffic: filtered(self.origin_traffic_chart)?,
            origin_response: filtered(self.origin_response_time_chart)?,
            error_charts,
        })
    }
}
