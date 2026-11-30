use super::*;
use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, Method, StatusCode, Uri},
    response::{IntoResponse as _, Response},
};
use chrono::TimeZone as _;
use jmodguard::config::ApiProcessConfig;
use jmodguard::db::{Db, SqlExecutor as _, params};
use serde_json::{Value, json};
use std::{
    io::{self, Write},
    path::PathBuf,
    sync::Mutex,
};
use tracing::instrument::WithSubscriber as _;

const KEY: &str = "placeholder-stats-key";
const MC: &str = "Placeholder-App-MiXeD";
const CORE: &str = "PLACEHOLDER-CORE-DB";
const GUILD: &str = "PLACEHOLDER-GUILD-DB";
const STORAGE: &str = "0000";
const CDN_ZONE: &str = "000042"; // Synthetic, positive pull zone ID.
const CDN_STATS: &str = include_str!("fixtures/cdn_statistics.json");

fn instant() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 11, 17, 12, 30, 0).unwrap()
}

fn config() -> Config {
    Config::load(|name| {
        Some(
            match name {
                "JMODGUARD_BUNNY_MC_STATS_KEY" | "JMODGUARD_BUNNY_DATA_STATS_KEY" => KEY,
                "JMODGUARD_BUNNY_MC_APP_ID" => MC,
                "JMODGUARD_BUNNY_DB_CORE_ID" => CORE,
                "JMODGUARD_BUNNY_DB_GUILD_ID" => GUILD,
                "JMODGUARD_BUNNY_STORAGE_ZONE_ID" => STORAGE,
                _ => return None,
            }
            .into(),
        )
    })
}

fn cdn_config(pricing: Option<&str>) -> Config {
    Config::load(|name| match name {
        "JMODGUARD_BUNNY_CDN_STATS_KEY" => Some(KEY.into()),
        "JMODGUARD_BUNNY_PULL_ZONE_ID" => Some(CDN_ZONE.into()),
        "JMODGUARD_BUNNY_CDN_PRICING" => pricing.map(str::to_owned),
        _ => None,
    })
}

#[derive(Default)]
struct MockData {
    status: Option<StatusCode>,
    delay: Duration,
    requests: Vec<Uri>,
    charts: Option<Value>,
    hourly_charts: Option<Value>,
    hourly_status: Option<StatusCode>,
    daily_status: Option<StatusCode>,
    monthly_cost: Option<f64>,
    allocated_volume_gb: Option<f64>,
    traffic: Option<Value>,
    storage: Option<BTreeMap<NaiveDate, u64>>,
    cdn_stats: Option<Value>,
}

struct Mock {
    state: Arc<Mutex<MockData>>,
    url: String,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for Mock {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Mock {
    async fn start() -> Self {
        let state = Arc::new(Mutex::new(MockData::default()));
        let router = Router::new()
            .fallback(mock_reply)
            .with_state(Arc::clone(&state));
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        Self { state, url, server }
    }

    fn client(&self, timeout: Duration) -> Client {
        Client::new(&self.url, timeout).unwrap()
    }
}

async fn mock_reply(
    State(state): State<Arc<Mutex<MockData>>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    assert_eq!(method, Method::GET);
    assert_eq!(headers.get("accesskey").unwrap(), KEY);
    let hourly = uri
        .query()
        .is_some_and(|query| query.ends_with("granularity=Hourly"));
    let daily = uri
        .query()
        .is_some_and(|query| query.ends_with("granularity=Daily"));
    let (status, delay, charts, monthly_cost, allocated_volume_gb, traffic, storage, cdn_stats) = {
        let mut state = state.lock().unwrap();
        state.requests.push(uri.clone());
        let (status, charts) = if hourly {
            (
                state.hourly_status.or(state.status),
                state.hourly_charts.as_ref().or(state.charts.as_ref()),
            )
        } else {
            (
                state.daily_status.filter(|_| daily).or(state.status),
                state.charts.as_ref(),
            )
        };
        (
            status,
            state.delay,
            charts.cloned(),
            state.monthly_cost.unwrap_or(2.50),
            state.allocated_volume_gb,
            state.traffic.clone(),
            state.storage.clone(),
            state.cdn_stats.clone(),
        )
    };
    tokio::time::sleep(delay).await;
    if let Some(status) = status {
        return (status, format!("reflected request {uri} with {KEY}")).into_response();
    }
    let date = "2026-11-17T00:00:00Z";
    let body = match uri.path() {
        "/statistics" => cdn_stats.unwrap_or_else(|| {
            let mut stats: Value = serde_json::from_str(CDN_STATS).unwrap();
            stats["unusedKey"] = json!(KEY);
            stats["unusedZone"] = json!(CDN_ZONE);
            stats
        }),
        path if path == format!("/mc/apps/{MC}/summary") => {
            let mut summary = json!({"monthlyCost": monthly_cost, "unused": KEY, "unusedId": MC});
            if let Some(gb) = allocated_volume_gb {
                summary["totalVolumeSizeInGb"] = json!(gb);
            }
            summary
        }
        path if path == format!("/mc/apps/{MC}/statistics/charts") => charts.unwrap_or_else(|| json!({
            "cpuUsageSplitChart": {"placeholder-pod": {"chart": {date: 0.5}}},
            "ramUsageSplitChart": {"placeholder-pod": {"chart": {date: 67_108_865}}},
            "trafficSplitChart": traffic.unwrap_or_else(|| json!({
                "placeholder-pod": {"region": "EU", "chart": {date: 500_000_000}}
            })),
            "volumesSplitCapacityChart": {"placeholder-volume": {"chart": {date: 1_000_000_000}}},
            "releases": [{"secret": KEY}],
        })),
        path if [CORE, GUILD]
            .iter()
            .any(|id| path == format!("/database/v2/databases/{id}/statistics")) =>
        {
            json!({"RowReadCount": {"Data": [[date, 42]]}, "RowWriteCount": {"Data": [[date, 2]]}})
        }
        path if [CORE, GUILD]
            .iter()
            .any(|id| path == format!("/database/v2/databases/{id}/usage")) =>
        {
            json!({"RowsRead": 42, "RowsWritten": 2})
        }
        path if path == format!("/storagezone/{STORAGE}/statistics") => {
            let from = reqwest::Url::parse(&format!("http://localhost{uri}"))
                .unwrap()
                .query_pairs()
                .find(|(key, _)| key == "dateFrom")
                .unwrap()
                .1
                .into_owned();
            let storage = storage.unwrap_or_else(|| {
                [(
                    NaiveDate::parse_from_str(&from[..10], "%Y-%m-%d").unwrap(),
                    30_000_000_000,
                )]
                .into()
            });
            json!({"StorageUsedChart": storage, "ignored": KEY})
        }
        _ => panic!("unexpected mock route {uri}"),
    };
    Json(body).into_response()
}

#[test]
fn unset_and_partial_config_only_enable_complete_pairs() {
    let cache = Cache::default();
    cache.enable(&Config::load(|_| None));
    assert!(matches!(
        cache.view(instant()),
        Provider::NotConfigured { .. }
    ));

    for (variable, value) in [
        ("JMODGUARD_BUNNY_MC_APP_ID", MC),
        ("JMODGUARD_BUNNY_MC_STATS_KEY", KEY),
        ("JMODGUARD_BUNNY_CDN_STATS_KEY", KEY),
        ("JMODGUARD_BUNNY_PULL_ZONE_ID", CDN_ZONE),
    ] {
        let cfg = Config::load(|name| (name == variable).then(|| value.to_owned()));
        assert!(cfg.sources.is_empty());
        cache.enable(&cfg);
        assert!(
            !matches!(cache.view(instant()), Provider::Configured(_)),
            "{variable}"
        );
    }

    let cfg = Config::load(|name| match name {
        "JMODGUARD_BUNNY_DATA_STATS_KEY" => Some(KEY.into()),
        "JMODGUARD_BUNNY_DB_GUILD_ID" => Some(GUILD.into()),
        "JMODGUARD_BUNNY_MC_APP_ID" => Some(MC.into()),
        _ => None,
    });
    assert_eq!(cfg.sources.len(), 1);
    assert_eq!(cfg.sources[0].id, GUILD);
    cache.enable(&cfg);
    let view = serde_json::to_value(cache.view(instant())).unwrap();
    assert_eq!(view["database"]["configured_resources"], 1);
    for service in ["magic_containers", "database", "storage", "cdn"] {
        assert_eq!(view[service]["status"], "unavailable");
        assert!(view[service]["month_to_date_usd"].is_null());
    }
    assert!(!view.to_string().contains(KEY));
    assert!(!view.to_string().contains(GUILD));
    assert!(!view.to_string().contains(MC));

    let out_of_range = "9".repeat(21);
    for zone in ["", "-1", "0", " 42", "placeholder-zone", &out_of_range] {
        let cfg = Config::load(|name| match name {
            "JMODGUARD_BUNNY_CDN_STATS_KEY" => Some(KEY.into()),
            "JMODGUARD_BUNNY_PULL_ZONE_ID" => Some(zone.into()),
            _ => None,
        });
        assert!(cfg.sources.is_empty());
    }
    let cfg = Config::load(|name| match name {
        "JMODGUARD_BUNNY_CDN_STATS_KEY" => Some(" ".into()),
        "JMODGUARD_BUNNY_PULL_ZONE_ID" => Some(CDN_ZONE.into()),
        _ => None,
    });
    assert!(cfg.sources.is_empty());
}

#[tokio::test]
async fn cdn_statistics_use_the_exact_scoped_query_and_price_total_bandwidth() {
    let mock = Mock::start().await;
    let client = mock.client(Duration::from_secs(2));
    let cfg = cdn_config(Some("standard"));
    let now = instant();
    let month = month_start(now.date_naive());
    let window = Window {
        month,
        from: midnight(month),
        to: now,
    };
    let data = collect(&client, &cfg.sources[0], window, false)
        .await
        .unwrap();
    let usage = data.cdn.unwrap().usage;
    assert_eq!(usage.bandwidth_bytes, 12_500_000_000);
    assert_eq!(usage.requests, 3200);
    assert_eq!(usage.cache_hit_rate, 72.5);
    assert_eq!(usage.origin_bytes, 3_400_000_000);
    assert_eq!(usage.origin_response_ms, 38);
    assert_eq!(usage.errors, [Some(5.0), Some(7.0), Some(0.0)]);
    assert_eq!(usage.bandwidth.len(), 2, "discard out-of-window dates");
    assert_eq!(usage.bandwidth[&month], 4_500_000_000.0);
    assert_eq!(usage.requests_served[&now.date_naive()], 2200.0);
    assert_eq!(usage.cache_hit[&month], 70.0);
    assert_eq!(usage.origin_traffic[&now.date_naive()], 3_400_000_000.0);
    assert_eq!(usage.origin_response[&now.date_naive()], 38.0);
    assert_eq!(usage.error_charts[1][&now.date_naive()], 7.0);
    assert_eq!(
        usage.top_countries,
        [
            ("SE", 3_500_000_000),
            ("US", 3_000_000_000),
            ("JP", 1_000_000_000),
            ("GB", 900_000_000),
            ("CA", 800_000_000)
        ]
        .map(|(code, bytes)| (code.to_owned(), bytes))
    );
    // 12.5 decimal GB x $0.01, extrapolated over the 30-day UTC month.
    assert_eq!(data.month_to_date, Some(0.125));
    assert!((data.projection.unwrap() - 0.125 * 30.0 / (16.0 + 12.5 / 24.0)).abs() < 1e-12);

    let mut idle: Value = serde_json::from_str(CDN_STATS).unwrap();
    idle["TotalBandwidthUsed"] = json!(0);
    idle["Error5xxChart"] = Value::Null;
    mock.state.lock().unwrap().cdn_stats = Some(idle);
    let data = collect(&client, &cfg.sources[0], window, false)
        .await
        .unwrap();
    assert_eq!(data.month_to_date, Some(0.0));
    assert_eq!(data.cdn.unwrap().usage.errors[2], None);

    let requests = &mock.state.lock().unwrap().requests;
    assert_eq!(requests.len(), 2);
    for request in requests {
        assert_eq!(request.path(), "/statistics");
        assert_eq!(
            request.query().unwrap(),
            concat!(
                "pullZone={ZONE}&dateFrom=2026-11-01T00%3A00%3A00.000Z",
                "&dateTo=2026-11-17T12%3A29%3A59.999Z",
                "&loadBandwidthUsed=true&loadUserBalanceHistory=false",
                "&loadOriginResponseTimes=true&loadOriginTraffic=true",
                "&loadRequestsServed=true&loadOriginShieldBandwidth=true",
                "&loadGeographicTrafficDistribution=true&loadErrors=true"
            )
            .replace("{ZONE}", CDN_ZONE),
        );
    }
}

#[tokio::test]
async fn allowed_routes_keep_identifier_case_and_send_required_query_windows() {
    let mock = Mock::start().await;
    let client = mock.client(Duration::from_secs(2));
    let now = instant();
    let month = month_start(now.date_naive());
    let window = Window {
        month,
        from: midnight(month),
        to: now,
    };
    let cfg = config();
    for source in &cfg.sources {
        let result = collect(&client, source, window, false).await.unwrap();
        match source.service {
            Service::MagicContainers => {
                let expected = 0.0008 + 2.0 * 0.0003125 + 0.005;
                assert!((result.month_to_date.unwrap() - expected).abs() < 1e-10);
                assert_eq!(result.projection, Some(2.50));
            }
            Service::CoreDatabase | Service::GuildDatabase => {
                assert_eq!(result.month_to_date, Some(0.0));
                assert_eq!(result.projection, Some(0.0));
            }
            Service::Storage => {
                assert_eq!(result.month_to_date, Some(0.01));
                let expected = 0.01 * 30.0 / (16.0 + 12.5 / 24.0);
                assert!((result.projection.unwrap() - expected).abs() < 1e-10);
            }
            Service::Cdn => unreachable!("CDN has a separate scoped configuration"),
        }
    }

    let requests = &mock.state.lock().unwrap().requests;
    assert_eq!(requests.len(), 8);
    for uri in requests {
        let url = reqwest::Url::parse(&format!("http://localhost{uri}")).unwrap();
        let query: BTreeMap<_, _> = url.query_pairs().into_owned().collect();
        match uri.path().split('/').next_back().unwrap() {
            "summary" => assert!(query.is_empty()),
            "charts" => {
                let age = query["toDate"].parse::<DateTime<Utc>>().unwrap()
                    - query["fromDate"].parse::<DateTime<Utc>>().unwrap();
                if query["granularity"] == "Hourly" {
                    assert!(age.num_days() < 7);
                } else {
                    assert_eq!(query["granularity"], "Daily");
                    assert_eq!(query["fromDate"], "2026-11-01T00:00:00.000Z");
                }
            }
            _ if uri.path().starts_with("/database/") => {
                assert_eq!(query["from"], "2026-11-01T00:00:00.000Z");
                assert_eq!(query["to"], "2026-11-17T12:29:59.999Z");
            }
            _ => {
                assert_eq!(query["dateFrom"], "2026-11-01T00:00:00.000Z");
                assert_eq!(query["dateTo"], "2026-11-17T12:29:59.999Z");
            }
        }
    }
}

#[tokio::test]
async fn magic_container_chart_fixtures_price_closed_hourly_and_daily_buckets() {
    let mock = Mock::start().await;
    let hourly = include_str!("fixtures/magic_containers_hourly_representative.json");
    {
        let mut state = mock.state.lock().unwrap();
        state.charts = Some(serde_json::from_str(hourly).unwrap());
        state.monthly_cost = Some(2.38);
        state.allocated_volume_gb = Some(6.0);
    }
    let client = mock.client(Duration::from_secs(2));
    let cfg = config();
    let source = &cfg.sources[0];
    let observed = Utc.with_ymd_and_hms(2026, 11, 2, 0, 30, 0).unwrap();
    let month = month_start(observed.date_naive());
    let window = Window {
        month,
        from: midnight(month),
        to: observed,
    };
    let data = collect(&client, source, window, false).await.unwrap();
    assert_eq!(data.days.len(), 1);
    let costs = data.days[&month];

    // 232, 248, 272 and 304 MiB round to 4, 4, 5 and 5 blocks.
    let ram = 0.005625;
    // 4.25 percent-hours of an eight-CPU allocation is 0.34 core-hours.
    let cpu = 0.0068;
    // Traffic sums to 20,000,000 bytes (4.8 + 6.2 + 5.4 + 3.6 MB).
    let egress = 0.0002;
    // The summary's 6 GB are prorated over 24.5 hours of a 30-day month.
    let volume = 0.60 * 24.5 / 720.0;
    // The response also has buckets before fromDate and at/after toDate.
    for (component, actual, expected) in [
        ("CPU", costs.hourly_cpu_cost.unwrap(), cpu),
        ("RAM", costs.ram, ram),
        ("egress", costs.egress, egress),
        ("volume", data.allocated_volume_cost.unwrap(), volume),
    ] {
        assert!(
            (actual - expected).abs() < 1e-12,
            "{component}: {actual} != {expected}"
        );
    }
    let subtotal = cpu + ram + egress + volume;
    assert!((data.month_to_date.unwrap() - subtotal).abs() < 1e-12);
    assert_eq!(data.projection, Some(2.38));

    let cache = Cache::default();
    cache.enable(&cfg);
    let feed = Feed {
        months: [(
            month,
            BunnyCostSnapshot {
                month,
                fetched_at: observed.timestamp(),
                data,
            },
        )]
        .into(),
        ..Feed::default()
    };
    cache.publish(source.service, &feed);
    let report = serde_json::to_value(cache.view(observed)).unwrap();
    let cpu_report = report["magic_breakdown"]["cpu"].as_f64().unwrap();
    assert!((cpu_report - cpu).abs() < 1e-12);
    let volume_report = report["magic_breakdown"]["volume"].as_f64().unwrap();
    assert!((volume_report - volume).abs() < 1e-12);
    assert_eq!(
        report["magic_cpu_hourly_averages"],
        json!({"sampled_at": "2026-11-01T23:00:00Z", "min": 0.1, "max": 0.1})
    );

    let daily = include_str!("fixtures/magic_containers_daily_representative.json");
    mock.state.lock().unwrap().charts = Some(serde_json::from_str(daily).unwrap());
    let daily = collect(&client, source, window, true).await.unwrap();
    assert_eq!(
        daily.days.len(),
        1,
        "drop the partial day and earlier bucket"
    );
    let costs = daily.days[&month];
    assert!(costs.complete);
    // The provider's daily mean is weighted by sample counts (see fixture README).
    // 250 MiB takes 4 blocks, while an unweighted 264 MiB would take 5.
    assert!((costs.ram - 0.03).abs() < 1e-12);
    assert_eq!(costs.hourly_cpu_cost, None);
    assert!((costs.egress - egress).abs() < 1e-12);
    assert!(daily.cpu_hourly_averages.is_none());
    assert!(daily.allocated_volume_cost.is_none());
    assert!((daily.month_to_date.unwrap() - 0.0302).abs() < 1e-12);
    let requests = &mock.state.lock().unwrap().requests;
    let chart_queries: Vec<_> = requests.iter().filter_map(Uri::query).collect();
    assert_eq!(chart_queries.len(), 2);
    for (query, granularity) in chart_queries.iter().zip(["Hourly", "Daily"]) {
        assert!(query.ends_with(granularity));
    }
}

#[tokio::test]
async fn magic_container_reconstructed_total_compares_to_summary_projection() {
    let mock = Mock::start().await;
    {
        let mut state = mock.state.lock().unwrap();
        let hourly = include_str!("fixtures/magic_containers_hourly_representative.json");
        state.charts = Some(serde_json::from_str(hourly).unwrap());
        state.allocated_volume_gb = Some(6.0);
    }
    let client = mock.client(Duration::from_secs(2));
    let cfg = config();
    let to = Utc.with_ymd_and_hms(2026, 11, 2, 0, 30, 0).unwrap();
    let month = month_start(to.date_naive());
    let window = Window {
        month,
        from: midnight(month),
        to,
    };
    // The hourly fixture totals $0.0068 CPU, $0.005625 RAM, $0.0002 egress
    // and $0.60 × 24.5 / 720 of allocated volume.
    let expected_total = 0.033_041_666_666_666_67;
    for (monthly_cost, matches) in [(expected_total, true), (2.38, false)] {
        mock.state.lock().unwrap().monthly_cost = Some(monthly_cost);
        let data = collect(&client, &cfg.sources[0], window, false)
            .await
            .unwrap();
        let total = data.month_to_date.unwrap();
        let projection = data.projection.unwrap();
        assert_eq!(projection, monthly_cost);
        assert!((total - expected_total).abs() < 1e-12);
        assert_eq!((total - projection).abs() < 1e-12, matches);
    }
}

#[tokio::test]
async fn magic_container_cpu_counts_the_utc_midnight_bucket_only_after_it_closes() {
    let mock = Mock::start().await;
    let charts = include_str!("fixtures/magic_containers_hourly_representative.json");
    mock.state.lock().unwrap().charts = Some(serde_json::from_str(charts).unwrap());
    let client = mock.client(Duration::from_secs(2));
    let cfg = config();
    let source = &cfg.sources[0];
    let observed: DateTime<Utc> = "2026-11-01T16:30:00-08:00".parse().unwrap();
    let utc_day = observed.date_naive();
    let month = month_start(utc_day);
    let window = Window {
        month,
        from: midnight(month),
        to: observed,
    };
    let open = collect(&client, source, window, false).await.unwrap();
    assert_eq!(open.days.keys().copied().collect::<Vec<_>>(), [month]);
    let cpu = open.cpu_hourly_averages.unwrap();
    assert_eq!(cpu.sampled_at, midnight(utc_day) - Duration::from_hours(1));
    assert_eq!((cpu.min, cpu.max), (0.1, 0.1));

    let window = Window {
        to: observed + Duration::from_hours(1),
        ..window
    };
    let closed = collect(&client, source, window, false).await.unwrap();
    assert_eq!(
        closed.days.keys().copied().collect::<Vec<_>>(),
        [month, utc_day]
    );
    assert_eq!(
        closed.days[&month].hourly_cpu_cost,
        open.days[&month].hourly_cpu_cost
    );
    // 12.5 percent of eight CPUs is one core, billed for one closed hour.
    assert_eq!(closed.days[&utc_day].hourly_cpu_cost, Some(0.02));
    assert!(!closed.days[&utc_day].complete);
    let cpu = closed.cpu_hourly_averages.unwrap();
    assert_eq!(cpu.sampled_at, midnight(utc_day));
    assert_eq!((cpu.min, cpu.max), (1.0, 1.0));
}

#[tokio::test]
async fn magic_container_cpu_range_uses_pods_from_the_latest_hour() {
    let mock = Mock::start().await;
    let earlier = "2026-11-17T10:00:00Z";
    let latest = "2026-11-17T11:00:00Z";
    mock.state.lock().unwrap().charts = Some(json!({
        "cpuUsageSplitChart": {
            "pod-example-a": {"chart": {earlier: 0.95, latest: 0.98}},
            "pod-example-b": {"chart": {latest: 1.04}},
            "pod-example-c": {"chart": {earlier: 1.09}},
        },
        "ramUsageSplitChart": {},
        "trafficSplitChart": {},
    }));
    let client = mock.client(Duration::from_secs(2));
    let cfg = config();
    let now = instant();
    let month = month_start(now.date_naive());
    let window = Window {
        month,
        from: midnight(now.date_naive()),
        to: now,
    };
    let data = collect(&client, &cfg.sources[0], window, false)
        .await
        .unwrap();
    let cpu = data.cpu_hourly_averages.unwrap();
    assert_eq!(cpu.sampled_at, latest.parse::<DateTime<Utc>>().unwrap());
    assert!((cpu.min - 0.0784).abs() < 1e-12);
    assert!((cpu.max - 0.0832).abs() < 1e-12);
    let cpu_cost = data.days[&now.date_naive()].hourly_cpu_cost.unwrap();
    assert!((cpu_cost - 0.006496).abs() < 1e-12);
}

#[tokio::test]
async fn magic_container_estimates_apply_regional_egress_rates() {
    let mock = Mock::start().await;
    let client = mock.client(Duration::from_secs(2));
    let cfg = config();
    let source = &cfg.sources[0];
    let date = "2026-11-17T00:00:00Z";
    let day = instant().date_naive();
    let month = month_start(day);
    let window = Window {
        month,
        from: midnight(month),
        to: instant(),
    };

    // Each traffic series reports one decimal GB in a single bucket.
    let priced = json!({
        "placeholder-eu": {"region": "AMS", "chart": {date: 1_000_000_000}},
        "placeholder-sa": {"region": "SA", "chart": {date: 1_000_000_000}},
        "placeholder-asia": {"region": "asia", "chart": {date: 1_000_000_000}},
        "placeholder-af": {"region": "Africa", "chart": {date: 1_000_000_000}},
    });
    mock.state.lock().unwrap().traffic = Some(priced.clone());
    let close_enough = |actual: f64, expected: f64| assert!((actual - expected).abs() < 1e-10);
    let current = collect(&client, source, window, false).await.unwrap();
    let costs = current.days[&day];
    let cpu = current.cpu_hourly_averages.unwrap();
    assert_eq!((cpu.min, cpu.max), (0.04, 0.04));
    close_enough(costs.ram, 2.0 * 0.0003125);
    assert_eq!(current.allocated_volume_cost, None);
    close_enough(costs.egress, 0.01 + 0.045 + 0.03 + 0.06);
    assert!(!current.egress_rate_unknown());
    assert_eq!(current.projection, Some(2.50));

    let historical = Window {
        to: midnight(shift_month(month, 1)),
        ..window
    };
    let daily = collect(&client, source, historical, true).await.unwrap();
    assert!(daily.cpu_hourly_averages.is_none());
    close_enough(daily.days[&day].ram, costs.ram * 24.0);
    assert_eq!(daily.allocated_volume_cost, None);
    close_enough(daily.days[&day].egress, costs.egress);

    let mut idle = priced.clone();
    idle["placeholder-unmapped-idle"] =
        json!({"region": "placeholder-unpriced", "chart": {date: 0}});
    idle["placeholder-regionless-idle"] = json!({"chart": {date: 0}});
    mock.state.lock().unwrap().traffic = Some(idle);
    for (window, historical) in [(window, false), (historical, true)] {
        let data = collect(&client, source, window, historical).await.unwrap();
        assert!(!data.egress_rate_unknown());
        assert!(data.month_to_date.is_some());
        close_enough(data.days[&day].egress, costs.egress);
    }

    let mut unpriced = priced;
    unpriced["placeholder-unknown"] =
        json!({"region": "placeholder-unpriced", "chart": {date: 1_000_000_000}});
    {
        let mut state = mock.state.lock().unwrap();
        state.traffic = Some(unpriced);
        state.allocated_volume_gb = Some(6.0);
    }
    let current = collect(&client, source, window, false).await.unwrap();
    assert!(current.egress_rate_unknown());
    assert!(current.allocated_volume_cost.unwrap() > 0.0);
    assert_eq!(current.month_to_date, None);
    assert_eq!(current.projection, Some(2.50));

    let prev = month;
    let cache = Cache::default();
    cache.enable(&cfg);
    let daily = collect(&client, source, historical, true).await.unwrap();
    let feed = Feed {
        months: [(
            prev,
            BunnyCostSnapshot {
                month: prev,
                fetched_at: historical.to.timestamp(),
                data: daily,
            },
        )]
        .into(),
        ..Feed::default()
    };
    cache.publish(source.service, &feed);
    let value = serde_json::to_value(cache.view(historical.to)).unwrap();
    let history = &value["history"][0]["magic_containers"];
    assert_eq!(history["egress_rate_unknown"], true);
    assert!(history["usd"].is_null());
    assert!(!value.to_string().contains("placeholder-unpriced"));
}

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl Write for Log {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn provider_errors_and_timeouts_are_bounded_and_redacted() {
    let mock = Mock::start().await;
    let log = Log::default();
    let output = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .with_writer(move || output.clone())
        .finish();
    async {
        let client = mock.client(Duration::from_secs(2));
        let source = &config().sources[0];
        let now = instant();
        let month = month_start(now.date_naive());
        let window = Window {
            month,
            from: midnight(month),
            to: now,
        };
        assert!(source.key.is_sensitive());
        for code in [301, 400, 401, 403, 404, 429, 500, 503] {
            mock.state.lock().unwrap().status = Some(StatusCode::from_u16(code).unwrap());
            let failure = client
                .mc_summary(source, window, &mut MonthData::default())
                .await
                .unwrap_err();
            assert_eq!(failure, Failure::Http(code));
            warn(source.service, failure);
        }
        mock.state.lock().unwrap().delay = Duration::from_secs(1);
        let short = mock.client(Duration::from_millis(50));
        let failure = short
            .mc_summary(source, window, &mut MonthData::default())
            .await
            .unwrap_err();
        assert_eq!(failure, Failure::Timeout);
        warn(source.service, failure);
    }
    .with_subscriber(subscriber)
    .await;
    let logs = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    assert!(logs.contains("Http(403)"));
    assert!(logs.contains("Timeout"));
    assert!(!logs.contains(KEY));
    assert!(!logs.contains(MC));
    assert!(!logs.contains("/mc/apps/"));
    assert!(!logs.contains("reflected request"));
}

#[test]
fn backfill_windows_respect_retention_and_close_after_publication_lag() {
    let now = instant();
    for (service, days) in [
        (Service::MagicContainers, 365),
        (Service::CoreDatabase, 180),
        (Service::Storage, 365),
    ] {
        let windows = backfill_windows(service, now);
        assert_eq!(windows.len(), if days == 180 { 6 } else { 12 });
        let oldest = windows.last().unwrap();
        assert!((now - oldest.from).num_hours() <= days * 24);
        assert!((now - oldest.from).num_hours() > (days - 2) * 24);
        for window in &windows {
            assert!((window.to - window.from).num_days() <= 31);
            assert!(window.from < window.to);
        }
    }
    let rollover = Utc.with_ymd_and_hms(2026, 11, 1, 2, 0, 0).unwrap();
    assert_eq!(
        backfill_windows(Service::Storage, rollover)[0]
            .month
            .month(),
        9
    );
    assert_eq!(
        backfill_windows(Service::Storage, rollover + chrono::TimeDelta::hours(4))[0]
            .month
            .month(),
        10
    );
}

struct DbFile(PathBuf);

impl Drop for DbFile {
    fn drop(&mut self) {
        for suffix in [
            "",
            "-wal",
            "-shm",
            ".guild.db",
            ".guild.db-wal",
            ".guild.db-shm",
        ] {
            let _ = std::fs::remove_file(format!("{}{suffix}", self.0.display()));
        }
        jmodguard::tenant::remove_sidecars(&self.0);
    }
}

#[tokio::test]
async fn cdn_refresh_persists_scoped_data_and_keeps_last_good_values_on_failure() {
    use super::super::resources::tests::owner_response_at;

    let file = DbFile(std::env::temp_dir().join(format!("bunny_cdn_{}.db", rand::random::<u64>())));
    let mut api_cfg = ApiProcessConfig::default();
    api_cfg.db.path = file.0.clone();
    api_cfg.bot.owner_id = 99;
    let app = ApiState::new(api_cfg, Db::open(&file.0, 2).unwrap()).unwrap();
    let cfg = cdn_config(Some("standard"));
    let source = &cfg.sources[0];
    app.bunny_costs.enable(&cfg);
    let mock = Mock::start().await;
    let now = instant();
    let later = now + Duration::from_hours(7);
    let mut feed = Feed::default();
    let log = Log::default();
    let output = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .with_writer(move || output.clone())
        .finish();
    let assert_clean = |text: &str| {
        for forbidden in [
            KEY,
            CDN_ZONE,
            "UserBalanceHistoryChart",
            "87654.321",
            "Example City",
        ] {
            assert!(
                !text.contains(forbidden),
                "sensitive field crossed its boundary"
            );
        }
    };
    async {
        let client = mock.client(Duration::from_secs(2));
        mock.state.lock().unwrap().status = Some(StatusCode::FORBIDDEN);
        assert_eq!(
            refresh(&app, &client, source, &mut feed, now).await,
            Err(Failure::Http(403))
        );
        let unavailable = owner_response_at(&app, now).await;
        assert_eq!(unavailable["provider"]["cdn"]["status"], "unavailable");
        assert_eq!(unavailable["provider"]["cdn"]["configured_resources"], 1);
        assert!(unavailable["provider"]["cdn"]["last_updated_secs"].is_null());
        assert!(unavailable["provider"].get("cdn_usage").is_none());

        mock.state.lock().unwrap().status = None;
        refresh(&app, &client, source, &mut feed, now)
            .await
            .unwrap();
        let previous = backfill_windows(Service::Cdn, now)[0];
        let historical = collect(&client, source, previous, true).await.unwrap();
        save(
            &app,
            source,
            &mut feed,
            previous.month,
            now.timestamp(),
            historical,
        )
        .await
        .unwrap();
        let stored: String = app
            .db
            .with_conn(|conn| {
                conn.query_row(
                "SELECT json_group_array(json(data)) FROM bunny_cost_snapshots WHERE service=?1",
                params![Service::Cdn.name()],
                |row| Ok(row.get(0)?),
            )
            })
            .await
            .unwrap();
        assert_clean(&stored);
        let stored: Vec<BunnyCostSnapshot> = serde_json::from_str(&stored).unwrap();
        assert_eq!(stored.len(), 2);
        assert!(stored.iter().all(|row| row.data.cdn.is_some()));
        assert!(
            stored
                .iter()
                .all(|row| row.data.month_to_date == Some(0.125))
        );

        {
            let cache = app.bunny_costs.0.read().unwrap();
            let CacheState::Configured(feeds) = &*cache else {
                panic!("CDN collector did not start");
            };
            let cached = &feeds[&Service::Cdn].months;
            assert_eq!(cached.len(), 2);
            assert_clean(&serde_json::to_string(cached).unwrap());
        }
        let available = owner_response_at(&app, now).await;
        assert_clean(&available.to_string());
        let provider = &available["provider"];
        assert_eq!(provider["cdn"]["status"], "available");
        assert_eq!(provider["cdn"]["month_to_date_usd"], 0.125);
        assert_eq!(provider["cdn"]["last_updated_secs"], now.timestamp());
        assert_eq!(provider["cdn_usage"]["requests"], 3200);
        assert_eq!(provider["history"][0]["cdn"]["usd"], 0.125);
        assert_eq!(provider["history"][0]["cdn"]["partial"], false);

        for (status, delay, expected) in [
            (StatusCode::FORBIDDEN, Duration::ZERO, Failure::Http(403)),
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Duration::ZERO,
                Failure::Http(503),
            ),
            (StatusCode::OK, Duration::from_secs(1), Failure::Timeout),
        ] {
            {
                let mut state = mock.state.lock().unwrap();
                state.status = Some(status);
                state.delay = delay;
            }
            let short = mock.client(if expected == Failure::Timeout {
                Duration::from_millis(100)
            } else {
                Duration::from_secs(2)
            });
            assert_eq!(
                refresh(&app, &short, source, &mut feed, later).await,
                Err(expected)
            );
            let stale = owner_response_at(&app, later).await;
            assert_clean(&stale.to_string());
            let stale = &stale["provider"];
            assert_eq!(stale["cdn"]["status"], "unavailable");
            assert_eq!(stale["cdn"]["last_updated_secs"], now.timestamp());
            assert_eq!(stale["cdn"]["month_to_date_usd"], 0.125);
            assert_eq!(stale["cdn_usage"], provider["cdn_usage"]);
            assert_eq!(stale["history"], provider["history"]);
        }
    }
    .with_subscriber(subscriber)
    .await;

    let logs = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    assert_clean(&logs);
    assert!(!logs.contains("pullZone="));
    assert!(!logs.contains("reflected request"));
    for failure in ["Http(403)", "Http(503)", "Timeout"] {
        assert!(logs.contains(failure));
    }

    // A restart with missing or unsupported pricing reuses the saved usage
    // and observation time, but suppresses the cached Standard estimates.
    let client = mock.client(Duration::from_secs(2));
    for pricing in [None, Some("volume")] {
        let cfg = cdn_config(pricing);
        let source = &cfg.sources[0];
        app.bunny_costs.enable(&cfg);
        let mut feed = Feed::default();
        refresh(&app, &client, source, &mut feed, now)
            .await
            .unwrap();
        let report = owner_response_at(&app, now).await;
        let provider = &report["provider"];
        assert_eq!(provider["cdn"]["status"], "available");
        assert!(provider["cdn"]["month_to_date_usd"].is_null());
        assert!(provider["cdn"]["projected_usd"].is_null());
        assert_eq!(provider["cdn"]["last_updated_secs"], now.timestamp());
        assert_eq!(provider["cdn_usage"]["requests"], 3200);
        assert!(provider["history"].as_array().unwrap().is_empty());
    }

    // A successful refresh without pricing still commits usage through the
    // bot writer, including when it replaces an earlier priced snapshot.
    {
        let mut state = mock.state.lock().unwrap();
        state.status = None;
        state.delay = Duration::ZERO;
    }
    let cfg = cdn_config(None);
    let source = &cfg.sources[0];
    app.bunny_costs.enable(&cfg);
    refresh(&app, &client, source, &mut Feed::default(), later)
        .await
        .unwrap();
    let month = month_start(now.date_naive());
    let stored = db::bunny_cost_snapshots(&app.db, source.service, source.digest(), month, month)
        .await
        .unwrap();
    let [stored] = stored.as_slice() else {
        panic!("expected one current CDN snapshot");
    };
    assert_eq!(stored.fetched_at, later.timestamp());
    assert!(stored.data.month_to_date.is_none());
    assert!(stored.data.projection.is_none());
    assert_eq!(stored.data.cdn.as_ref().unwrap().usage.requests, 3200);
}

#[tokio::test]
async fn magic_container_volume_is_a_partial_subtotal_before_the_first_hour_closes() {
    let file =
        DbFile(std::env::temp_dir().join(format!("bunny_costs_{}.db", rand::random::<u64>())));
    let mut api_cfg = ApiProcessConfig::default();
    api_cfg.db.path = file.0.clone();
    let app = ApiState::new(api_cfg, Db::open(&file.0, 2).unwrap()).unwrap();
    let cfg = config();
    let source = &cfg.sources[0];
    app.bunny_costs.enable(&cfg);

    let mock = Mock::start().await;
    {
        let mut state = mock.state.lock().unwrap();
        let hourly = include_str!("fixtures/magic_containers_hourly_representative.json");
        state.charts = Some(serde_json::from_str(hourly).unwrap());
        state.allocated_volume_gb = Some(6.0);
    }
    let client = mock.client(Duration::from_secs(2));
    let now = Utc.with_ymd_and_hms(2026, 11, 1, 0, 30, 0).unwrap();
    let month = now.date_naive();
    let mut feed = Feed::default();
    refresh_current(&app, &client, source, &mut feed, now)
        .await
        .unwrap();
    refresh_current(&app, &client, source, &mut feed, now)
        .await
        .unwrap();
    assert_eq!(mock.state.lock().unwrap().requests.len(), 1);
    let data = &feed.months[&month].data;
    assert!(data.days.is_empty());
    let volume = data.allocated_volume_cost.unwrap();
    assert!((volume - 0.000416666666666667).abs() < 1e-12);
    assert_eq!(data.month_to_date, Some(volume));

    let report = serde_json::to_value(app.bunny_costs.view(now)).unwrap();
    assert_eq!(report["magic_containers"]["partial"], true);
    assert_eq!(report["magic_containers"]["month_to_date_usd"], volume);
    assert_eq!(report["magic_breakdown"]["volume"], volume);
    for component in ["cpu", "ram", "egress"] {
        assert_eq!(report["magic_breakdown"].get(component), Some(&Value::Null));
    }
    assert_eq!(report["magic_breakdown"]["egress_rate_unknown"], false);
}

#[tokio::test]
async fn stored_magic_costs_discard_legacy_charges_and_fill_in_verified_cpu() {
    let file =
        DbFile(std::env::temp_dir().join(format!("bunny_costs_{}.db", rand::random::<u64>())));
    let mut api_cfg = ApiProcessConfig::default();
    api_cfg.db.path = file.0.clone();
    let app = ApiState::new(api_cfg, Db::open(&file.0, 2).unwrap()).unwrap();
    let cfg = config();
    let source = &cfg.sources[0];
    app.bunny_costs.enable(&cfg);
    let now = instant();
    let month = month_start(now.date_naive());
    let prior = shift_month(month, -1);
    let fetched_at = now.timestamp();
    let digest = source.digest();
    app.db
        .with_conn(move |conn| {
            for (date, projection) in [(month, Some(3.50)), (prior, None)] {
                let row = json!({
                    "month": date,
                    "fetched_at": fetched_at,
                    "data": {
                        "days": { (date.to_string()): {
                            "cpu": 1.25, "ram": 0.125, "egress": 0.0625,
                            "volume": 0.0625, "storage": 0.0, "complete": true,
                            "cpu_core_cost": 0.4725
                        }},
                        "magic_cpu_priced": true,
                        "month_to_date": 1.50, "projection": projection,
                        "closed": false, "partial": true
                    }
                });
                conn.execute_bounded(
                    "INSERT INTO bunny_cost_snapshots (service, month, source_digest, fetched_at, data) \
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![
                        Service::MagicContainers.name(),
                        midnight(date).timestamp(),
                        digest.to_vec(),
                        fetched_at,
                        row.to_string(),
                    ],
                    1024 * 1024,
                )?;
            }
            Ok(())
        })
        .await
        .unwrap();

    let mock = Mock::start().await;
    let client = mock.client(Duration::from_secs(2));
    let stored = db::bunny_cost_snapshots(&app.db, source.service, digest, prior, month)
        .await
        .unwrap();
    let mut feed = Feed {
        months: stored.into_iter().map(|row| (row.month, row)).collect(),
        ..Feed::default()
    };
    app.bunny_costs.publish(source.service, &feed);
    let report = serde_json::to_value(app.bunny_costs.view(now)).unwrap();
    assert_eq!(report["magic_containers"]["month_to_date_usd"], 0.1875);
    assert_eq!(report["magic_containers"]["projected_usd"], 3.50);
    assert_eq!(report["magic_breakdown"]["cpu"], Value::Null);
    assert_eq!(report["magic_breakdown"]["volume"], Value::Null);
    assert!(report["magic_cpu_hourly_averages"].is_null());
    assert_eq!(report["history"][0]["magic_containers"]["usd"], 0.1875);
    assert!(mock.state.lock().unwrap().requests.is_empty());

    save(
        &app,
        source,
        &mut feed,
        month,
        fetched_at - 1,
        MonthData::default(),
    )
    .await
    .unwrap();
    assert_eq!(feed.months[&month].data.month_to_date, Some(0.1875));

    let day = "2026-11-01T00:00:00Z";
    let hour = "2026-11-17T00:00:00Z";
    mock.state.lock().unwrap().charts = Some(json!({
        "cpuUsageSplitChart": {"pod-example": {"chart": {day: 0.25, hour: 0.5}}},
        "ramUsageSplitChart": {"pod-example": {"chart": {day: 268_435_456}}},
        "trafficSplitChart": {},
    }));
    // A fresh legacy snapshot normally suppresses polling for six hours.
    // Refresh it now to restore recent hourly CPU while keeping saved RAM.
    refresh_current(&app, &client, source, &mut feed, now)
        .await
        .unwrap();
    refresh_current(&app, &client, source, &mut feed, now)
        .await
        .unwrap();
    assert_eq!(mock.state.lock().unwrap().requests.len(), 3);
    let report = serde_json::to_value(app.bunny_costs.view(now)).unwrap();
    assert_eq!(report["magic_cpu_hourly_averages"]["min"], 0.04);
    assert_eq!(report["magic_cpu_hourly_averages"]["max"], 0.04);
    assert_eq!(report["magic_containers"]["projected_usd"], 2.50);
    let breakdown = &report["magic_breakdown"];
    assert!((breakdown["cpu"].as_f64().unwrap() - 0.0008).abs() < 1e-12);
    assert_eq!(breakdown["ram"], 0.125);
    assert_eq!(breakdown["volume"], Value::Null);
    let subtotal = report["magic_containers"]["month_to_date_usd"]
        .as_f64()
        .unwrap();
    assert!((subtotal - 0.1883).abs() < 1e-12);

    let mut current = feed.months[&month].data.clone();
    current.allocated_volume_cost = Some(0.25);
    let cpu_day = now.date_naive();
    current.days.get_mut(&cpu_day).unwrap().complete = true;
    let next_day = now + CalendarDays::new(1);
    save(
        &app,
        source,
        &mut feed,
        month,
        next_day.timestamp(),
        current,
    )
    .await
    .unwrap();
    let closing = midnight(shift_month(month, 1));
    let window = Window {
        month,
        from: midnight(month),
        to: closing,
    };
    let historical = collect(&client, source, window, true).await.unwrap();
    assert!(!historical.days.contains_key(&cpu_day));
    save(
        &app,
        source,
        &mut feed,
        month,
        closing.timestamp(),
        historical,
    )
    .await
    .unwrap();
    let saved = feed.months[&month].data.days[&cpu_day];
    assert_eq!(saved.hourly_cpu_cost, Some(0.0008));
    assert!(!saved.complete);

    {
        let mut state = mock.state.lock().unwrap();
        state.charts.as_mut().unwrap()["ramUsageSplitChart"]["pod-example"]["chart"][hour] =
            json!(67_108_864);
    }
    let historical = collect(&client, source, window, true).await.unwrap();
    assert!(historical.allocated_volume_cost.is_none());
    assert_eq!(historical.days[&month].hourly_cpu_cost, None);
    save(
        &app,
        source,
        &mut feed,
        month,
        closing.timestamp() + 1,
        historical,
    )
    .await
    .unwrap();
    let closed = &feed.months[&month].data;
    assert_eq!(closed.allocated_volume_cost, Some(0.25));
    assert_eq!(closed.days[&month].hourly_cpu_cost, None);
    assert_eq!(closed.days[&cpu_day].hourly_cpu_cost, Some(0.0008));
    assert!(closed.days[&cpu_day].complete);
    assert!((closed.month_to_date.unwrap() - 0.4458).abs() < 1e-12);
    let requests = &mock.state.lock().unwrap().requests;
    assert_eq!(requests.len(), 5);
    assert!(requests[3..].iter().all(|request| {
        request
            .query()
            .is_some_and(|query| query.ends_with("granularity=Daily"))
    }));
}

#[test]
fn bunny_cache_failure_does_not_claim_missing_credentials() {
    let cache = Cache::default();
    let result = std::panic::catch_unwind(|| {
        let _write = cache.0.write().unwrap();
        panic!("fixture cache failure");
    });
    assert!(result.is_err());
    assert_eq!(
        serde_json::to_value(cache.view(instant())).unwrap(),
        json!({"status": "unavailable", "reason": "collector_cache_unavailable"})
    );
}

#[tokio::test]
async fn bunny_startup_failure_is_reported_to_the_owner() {
    use super::super::resources::tests::owner_response_at;

    let file =
        DbFile(std::env::temp_dir().join(format!("bunny_costs_{}.db", rand::random::<u64>())));
    let mut api_cfg = ApiProcessConfig::default();
    api_cfg.db.path = file.0.clone();
    api_cfg.bot.owner_id = 99;
    let app = ApiState::new(api_cfg, Db::open(&file.0, 2).unwrap()).unwrap();

    spawn_with_config(&app, config(), "invalid-url");

    let body = owner_response_at(&app, instant()).await;
    assert_eq!(
        body["provider"],
        json!({"status": "unavailable", "reason": "collector_start_failed"})
    );
}

#[test]
fn bunny_database_costs_keep_known_amounts_if_a_configured_feed_lacks_values() {
    let cache = Cache::default();
    cache.enable(&config());
    let now = instant();
    let month = month_start(now.date_naive());
    let previous = shift_month(month, -1);
    let now_secs = now.timestamp();
    let snapshot = |month: NaiveDate, fetched_at, month_to_date, projection| BunnyCostSnapshot {
        month,
        fetched_at,
        data: MonthData {
            days: month
                .iter_days()
                .take_while(|day| *day < shift_month(month, 1))
                .map(|day| {
                    (
                        day,
                        Cost {
                            complete: true,
                            ..Cost::default()
                        },
                    )
                })
                .collect(),
            month_to_date,
            projection,
            ..MonthData::default()
        },
    };
    let core = Feed {
        months: [
            (month, snapshot(month, now_secs, Some(0.0), Some(1.0))),
            (previous, snapshot(previous, now_secs, Some(1.5), None)),
        ]
        .into(),
        ..Feed::default()
    };
    cache.publish(Service::CoreDatabase, &core);

    for guild in [
        Feed::default(),
        Feed {
            months: [
                (month, snapshot(month, now_secs - 1, None, None)),
                (previous, snapshot(previous, now_secs - 1, None, None)),
            ]
            .into(),
            ..Feed::default()
        },
    ] {
        cache.publish(Service::GuildDatabase, &guild);
        let value = serde_json::to_value(cache.view(now)).unwrap();
        assert_eq!(
            value["database"],
            json!({
                "configured_resources": 2,
                "status": "partial",
                "month_to_date_usd": 0.0,
                "projected_usd": 1.0,
                "projection_partial": true,
                "last_updated_secs": now_secs,
                "partial": true,
            })
        );
        assert_eq!(
            value["history"][0]["database"],
            json!({"usd": 1.5, "partial": true, "egress_rate_unknown": false})
        );
    }

    let mut guild = Feed {
        months: [
            (month, snapshot(month, now_secs - 2, Some(2.0), Some(3.0))),
            (previous, snapshot(previous, now_secs - 3, Some(2.5), None)),
        ]
        .into(),
        ..Feed::default()
    };
    cache.publish(Service::GuildDatabase, &guild);
    let value = serde_json::to_value(cache.view(now)).unwrap();
    assert_eq!(
        value["database"],
        json!({
            "configured_resources": 2,
            "status": "available",
            "month_to_date_usd": 2.0,
            "projected_usd": 4.0,
            "last_updated_secs": now_secs - 2,
            "partial": false,
        })
    );
    assert_eq!(
        value["history"][0]["database"],
        json!({"usd": 4.0, "partial": false, "egress_rate_unknown": false})
    );

    guild.failed = true;
    cache.publish(Service::GuildDatabase, &guild);
    let value = serde_json::to_value(cache.view(now)).unwrap();
    assert_eq!(value["database"]["status"], "unavailable");
    assert_eq!(value["database"]["last_updated_secs"], now_secs - 2);
    assert_eq!(value["database"]["month_to_date_usd"], 2.0);

    let guild_today = &mut guild.months.get_mut(&month).unwrap().data;
    guild_today.month_to_date = None;
    guild.failed = false;
    cache.publish(Service::GuildDatabase, &guild);
    let view = serde_json::to_value(cache.view(now)).unwrap();
    let database = &view["database"];
    assert_eq!(database["partial"], true);
    assert_eq!(database["projected_usd"], 4.0);
    assert!(database.get("projection_partial").is_none());
}

#[test]
fn history_stays_partial_until_each_resource_covers_the_final_day() {
    let cfg = config();
    let cache = Cache::default();
    cache.enable(&cfg);
    let month = month_start(instant().date_naive());
    let end = shift_month(month, 1);
    let last_day = end.pred_opt().unwrap();
    let late_snapshot = midnight(last_day) + chrono::TimeDelta::hours(12);
    let after_rollover = midnight(end) + chrono::TimeDelta::hours(2);
    let after_close_out = midnight(end) + chrono::TimeDelta::hours(6);
    let completed_day = Cost {
        complete: true,
        ..Cost::default()
    };
    let mut data = MonthData {
        days: month
            .iter_days()
            .take_while(|day| *day < last_day)
            .map(|day| (day, completed_day))
            .collect(),
        ..MonthData::default()
    };
    let mut core_data = data.clone();
    core_data.days.insert(last_day, completed_day);
    core_data.summarize(Service::CoreDatabase, month, after_close_out);
    let closed_core = BunnyCostSnapshot {
        month,
        fetched_at: after_close_out.timestamp(),
        data: core_data,
    };
    for final_day in [None, Some(Cost::default()), Some(completed_day)] {
        let complete = final_day.is_some_and(|cost| cost.complete);
        let observed = if complete {
            after_close_out
        } else {
            late_snapshot
        };
        if let Some(cost) = final_day {
            data.days.insert(last_day, cost);
        }
        data.summarize(Service::GuildDatabase, month, observed);
        assert!(!data.partial, "the snapshot covers all its elapsed days");
        let guild = BunnyCostSnapshot {
            month,
            fetched_at: observed.timestamp(),
            data: data.clone(),
        };
        let (core, viewed_at) = if final_day.is_none() {
            (guild.clone(), after_rollover)
        } else {
            (closed_core.clone(), after_close_out)
        };
        cache.publish(
            Service::CoreDatabase,
            &Feed {
                months: [(month, core)].into(),
                ..Feed::default()
            },
        );
        cache.publish(
            Service::GuildDatabase,
            &Feed {
                months: [(month, guild)].into(),
                ..Feed::default()
            },
        );
        let Provider::Configured(report) = cache.view(viewed_at) else {
            panic!("Database collectors did not start");
        };
        let database = report.history[0].database.as_ref().unwrap();
        assert_eq!(database.usd, Some(0.0));
        assert_eq!(database.partial, !complete);
    }
}

#[tokio::test]
async fn changed_resource_id_keeps_earlier_months_and_marks_the_switch() {
    use super::super::resources::tests::owner_response_at;

    let file =
        DbFile(std::env::temp_dir().join(format!("bunny_switch_{}.db", rand::random::<u64>())));
    let mut api_cfg = ApiProcessConfig::default();
    api_cfg.db.path = file.0.clone();
    api_cfg.bot.owner_id = 99;
    let app = ApiState::new(api_cfg, Db::open(&file.0, 2).unwrap()).unwrap();
    let storage = |zone: &'static str| {
        Config::load(move |name| match name {
            "JMODGUARD_BUNNY_DATA_STATS_KEY" => Some(KEY.into()),
            "JMODGUARD_BUNNY_STORAGE_ZONE_ID" => Some(zone.into()),
            _ => None,
        })
    };
    // Each complete day costs $0.25; `through` is the observation date.
    let days = |month: NaiveDate, through: NaiveDate| MonthData {
        days: month
            .iter_days()
            .take_while(|day| *day < through)
            .map(|day| {
                let cost = Cost {
                    storage: 0.25,
                    complete: true,
                    ..Cost::default()
                };
                (day, cost)
            })
            .collect(),
        ..MonthData::default()
    };
    let now = instant();
    let month = month_start(now.date_naive());
    let [august, september, october] = [-3, -2, -1].map(|offset| shift_month(month, offset));
    let switched = october + CalendarDays::new(10);

    let old = storage(STORAGE);
    let old = &old.sources[0];
    let mut feed = Feed::default();
    for (start, through) in [
        (august, september),
        (september, october),
        (october, switched),
    ] {
        let fetched_at = midnight(through).timestamp();
        save(
            &app,
            old,
            &mut feed,
            start,
            fetched_at,
            days(start, through),
        )
        .await
        .unwrap();
    }

    let cfg = storage("0001");
    let new = &cfg.sources[0];
    app.bunny_costs.enable(&cfg);
    let mut feed = Feed::default();
    save(
        &app,
        new,
        &mut feed,
        october,
        midnight(month).timestamp(),
        days(october, month),
    )
    .await
    .unwrap();
    save(
        &app,
        new,
        &mut feed,
        month,
        now.timestamp(),
        days(month, now.date_naive()),
    )
    .await
    .unwrap();
    let mock = Mock::start().await;
    refresh(
        &app,
        &mock.client(Duration::from_secs(2)),
        new,
        &mut Feed::default(),
        now,
    )
    .await
    .unwrap();
    assert!(mock.state.lock().unwrap().requests.is_empty());

    let report = owner_response_at(&app, now).await;
    let provider = &report["provider"];
    assert_eq!(provider["storage"]["month_to_date_usd"], 4.0);
    assert_eq!(
        provider["history"],
        json!([
            {"month": "2026-08", "magic_containers": null, "database": null,
             "storage": {"usd": 7.75, "partial": false, "egress_rate_unknown": false}},
            {"month": "2026-09", "magic_containers": null, "database": null,
             "storage": {"usd": 7.5, "partial": false, "egress_rate_unknown": false}},
            // The earlier zone's final, partial observation adds to the new zone's month.
            {"month": "2026-10", "magic_containers": null, "database": null,
             "storage": {"usd": 10.25, "partial": true, "egress_rate_unknown": false,
                         "resource_changed": true}},
        ])
    );
}

/// A closed month with an amount, or a saved month whose chart was empty.
fn closed_month(month: NaiveDate, usd: Option<f64>) -> BunnyCostSnapshot {
    let complete = Cost {
        complete: true,
        ..Cost::default()
    };
    let end = shift_month(month, 1);
    BunnyCostSnapshot {
        month,
        fetched_at: midnight(end).timestamp(),
        data: MonthData {
            days: month
                .iter_days()
                .take_while(|day| usd.is_some() && *day < end)
                .map(|day| (day, complete))
                .collect(),
            month_to_date: usd,
            ..MonthData::default()
        },
    }
}

fn earlier_rows(
    rows: &[(NaiveDate, &str, Option<f64>)],
) -> BTreeMap<NaiveDate, Vec<EarlierBunnyCostSnapshot>> {
    let mut earlier = BTreeMap::<_, Vec<_>>::new();
    for (month, source, usd) in rows {
        earlier
            .entry(*month)
            .or_default()
            .push(EarlierBunnyCostSnapshot {
                source: (*source).into(),
                snapshot: closed_month(*month, *usd),
            });
    }
    earlier
}

#[test]
fn swapped_database_ids_count_each_database_once_per_month() {
    let cfg = config();
    let cache = Cache::default();
    cache.enable(&cfg);
    let now = instant();
    let month = month_start(now.date_naive());
    let [older, prior] = [-2, -1].map(|offset| shift_month(month, offset));
    // Core and guild IDs were swapped: A was core and B was guild. Only the
    // original roles saved `older`. Both current roles saved `prior`, which
    // a retired database also reported.
    let feed = |source: &str, other: &str, usd: f64| Feed {
        months: [(prior, closed_month(prior, Some(usd)))].into(),
        source: source.into(),
        earlier: earlier_rows(&[
            (older, other, Some(usd * 10.0)),
            (prior, other, Some(usd * 10.0)),
            (prior, "RETIRED", Some(100.0)),
        ]),
        ..Feed::default()
    };
    cache.publish(Service::CoreDatabase, &feed("B", "A", 1.0));
    cache.publish(Service::GuildDatabase, &feed("A", "B", 2.0));
    let Provider::Configured(report) = cache.view(now) else {
        panic!("Database collectors did not start");
    };
    let [older_cost, prior_cost] = [0, 1].map(|index| {
        let month = &report.history[index];
        let cost = month.database.as_ref().unwrap();
        (
            month.month.clone(),
            cost.usd,
            cost.partial,
            cost.resource_changed,
        )
    });
    // A and B count once each per month: their original-role rows in the
    // older month, and their current-role rows plus the retired database later.
    assert_eq!(older_cost, ("2026-09".into(), Some(30.0), false, false));
    assert_eq!(prior_cost, ("2026-10".into(), Some(103.0), false, true));
}

#[test]
fn resource_change_marker_skips_saved_months_without_a_cost() {
    let cfg = config();
    let cache = Cache::default();
    cache.enable(&cfg);
    let now = instant();
    let month = month_start(now.date_naive());
    let [older, prior] = [-2, -1].map(|offset| shift_month(month, offset));
    cache.publish(
        Service::Storage,
        &Feed {
            months: [(prior, closed_month(prior, Some(1.0)))].into(),
            source: "NEW".into(),
            earlier: earlier_rows(&[(older, "OLD", Some(2.0)), (prior, "OLD", None)]),
            ..Feed::default()
        },
    );
    let Provider::Configured(report) = cache.view(now) else {
        panic!("Storage collector did not start");
    };
    let storage: Vec<_> = report
        .history
        .iter()
        .map(|month| {
            let cost = month.storage.as_ref().unwrap();
            (
                month.month.as_str(),
                cost.usd,
                cost.partial,
                cost.resource_changed,
            )
        })
        .collect();
    assert_eq!(
        storage,
        [
            ("2026-09", Some(2.0), false, true),
            ("2026-10", Some(1.0), false, false),
        ]
    );
}

#[tokio::test]
async fn cdn_zone_changes_keep_saved_pricing_and_count_respelled_ids_once() {
    use super::super::resources::tests::owner_response_at;

    let zone = |id: &'static str, pricing: Option<&'static str>| {
        Config::load(move |name| match name {
            "JMODGUARD_BUNNY_CDN_STATS_KEY" => Some(KEY.into()),
            "JMODGUARD_BUNNY_PULL_ZONE_ID" => Some(id.into()),
            "JMODGUARD_BUNNY_CDN_PRICING" => pricing.map(str::to_owned),
            _ => None,
        })
    };
    let fresh_app = || {
        let file =
            DbFile(std::env::temp_dir().join(format!("bunny_zone_{}.db", rand::random::<u64>())));
        let mut api_cfg = ApiProcessConfig::default();
        api_cfg.db.path = file.0.clone();
        api_cfg.bot.owner_id = 99;
        let app = ApiState::new(api_cfg, Db::open(&file.0, 2).unwrap()).unwrap();
        (file, app)
    };
    let mock = Mock::start().await;
    let client = mock.client(Duration::from_secs(2));
    let now = instant();
    let previous = backfill_windows(Service::Cdn, now)[0];
    let save_month = async |app: &Arc<ApiState>, source: &Source, window: Window| {
        let data = collect(&client, source, window, true).await.unwrap();
        save(
            app,
            source,
            &mut Feed::default(),
            previous.month,
            now.timestamp(),
            data,
        )
        .await
        .unwrap();
    };
    let history = async |app: &Arc<ApiState>, cfg: &Config| {
        app.bunny_costs.enable(cfg);
        refresh(app, &client, &cfg.sources[0], &mut Feed::default(), now)
            .await
            .unwrap();
        owner_response_at(app, now).await["provider"]["history"].clone()
    };
    let month = previous.month.format("%Y-%m").to_string();
    let priced = |changed: bool, partial: bool| {
        let mut cdn = json!({"usd": 0.125, "partial": partial, "egress_rate_unknown": false});
        if changed {
            cdn["resource_changed"] = json!(true);
        }
        json!([{"month": month, "magic_containers": null, "database": null,
                "storage": null, "cdn": cdn}])
    };

    // A different zone keeps the estimate saved under its own pricing.
    for (old_pricing, new_pricing, expected) in [
        (Some("standard"), None, priced(true, false)),
        (None, Some("standard"), json!([])),
    ] {
        let (_file, app) = fresh_app();
        save_month(&app, &zone("000043", old_pricing).sources[0], previous).await;
        assert_eq!(history(&app, &zone("000044", new_pricing)).await, expected);
    }

    // A retired zone's unpriced traffic leaves the new zone's estimate for
    // the same month partial. A retired zone without traffic does not.
    for (bandwidth, partial) in [(None, true), (Some(0), false)] {
        let (_file, app) = fresh_app();
        mock.state.lock().unwrap().cdn_stats = bandwidth.map(|bytes| {
            let mut stats: Value = serde_json::from_str(CDN_STATS).unwrap();
            stats["TotalBandwidthUsed"] = json!(bytes);
            stats
        });
        save_month(&app, &zone("000043", None).sources[0], previous).await;
        mock.state.lock().unwrap().cdn_stats = None;
        let priced_zone = zone("000044", Some("standard"));
        save_month(&app, &priced_zone.sources[0], previous).await;
        assert_eq!(history(&app, &priced_zone).await, priced(false, partial));
    }

    // Bunny reads the zone ID as an integer, so a new spelling is the same zone.
    let (_file, app) = fresh_app();
    save_month(&app, &zone(CDN_ZONE, Some("standard")).sources[0], previous).await;
    let canonical = zone("42", Some("standard"));
    assert_eq!(history(&app, &canonical).await, priced(false, false));
    // A backfill clipped at the retention boundary saves a narrower window
    // under the new spelling. The wider saved window still counts once.
    let clipped = Window {
        from: previous.from + CalendarDays::new(10),
        ..previous
    };
    save_month(&app, &canonical.sources[0], clipped).await;
    assert_eq!(history(&app, &canonical).await, priced(false, false));
    save_month(&app, &canonical.sources[0], previous).await;
    assert_eq!(history(&app, &canonical).await, priced(false, false));

    // The widest saved spelling wins regardless of fetch order or which end
    // of the configured window is short.
    let short_end = Window {
        to: previous.to - CalendarDays::new(5),
        ..previous
    };
    let saves: [&[(&'static str, Window)]; 3] = [
        &[
            (CDN_ZONE, previous),
            ("0042", clipped),
            (
                "42",
                Window {
                    from: previous.from + CalendarDays::new(20),
                    ..previous
                },
            ),
        ],
        &[(CDN_ZONE, previous), ("42", short_end)],
        // Equal coverage keeps the newer estimate; the older one doubles traffic.
        &[(CDN_ZONE, previous), ("0042", previous), ("42", clipped)],
    ];
    for (case, saves) in saves.into_iter().enumerate() {
        let (_file, app) = fresh_app();
        for (fetched, (id, window)) in (0..).zip(saves) {
            let source = &zone(id, Some("standard")).sources[0];
            mock.state.lock().unwrap().cdn_stats = (case == 2 && *id == CDN_ZONE).then(|| {
                let mut stats: Value = serde_json::from_str(CDN_STATS).unwrap();
                stats["TotalBandwidthUsed"] =
                    json!(stats["TotalBandwidthUsed"].as_u64().unwrap() * 2);
                stats
            });
            let data = collect(&client, source, *window, true).await.unwrap();
            mock.state.lock().unwrap().cdn_stats = None;
            save(
                &app,
                source,
                &mut Feed::default(),
                previous.month,
                now.timestamp() - 10 + fetched,
                data,
            )
            .await
            .unwrap();
        }
        assert_eq!(
            history(&app, &canonical).await,
            priced(false, false),
            "case {case}"
        );
    }
}

#[tokio::test]
async fn merged_snapshot_uses_pricing_status_of_the_selected_day() {
    let file =
        DbFile(std::env::temp_dir().join(format!("bunny_costs_{}.db", rand::random::<u64>())));
    let mut api_cfg = ApiProcessConfig::default();
    api_cfg.db.path = file.0.clone();
    let app = ApiState::new(api_cfg, Db::open(&file.0, 2).unwrap()).unwrap();
    let cfg = config();
    let source = &cfg.sources[0];
    let mut feed = Feed::default();
    let month = month_start(instant().date_naive());
    let closing = midnight(shift_month(month, 1));
    let final_day = closing.date_naive().pred_opt().unwrap();
    let other_day = final_day.pred_opt().unwrap();
    let priced = Cost {
        egress: 0.25,
        complete: true,
        ..Cost::default()
    };
    let unpriced = Cost {
        egress_rate_unknown: true,
        ..Cost::default()
    };
    let complete_unpriced = Cost {
        complete: true,
        ..unpriced
    };

    for (offset, date, cost, expected) in [
        (-1, final_day, unpriced, None),
        (0, final_day, priced, Some(0.25)),
        (1, final_day, complete_unpriced, Some(0.25)),
        (2, other_day, complete_unpriced, None),
        (3, final_day, priced, None),
    ] {
        save(
            &app,
            source,
            &mut feed,
            month,
            closing.timestamp() + offset,
            MonthData {
                days: [(date, cost)].into(),
                ..MonthData::default()
            },
        )
        .await
        .unwrap();
        let stored =
            db::bunny_cost_snapshots(&app.db, source.service, source.digest(), month, month)
                .await
                .unwrap();
        assert_eq!(stored[0].data.month_to_date, expected, "refresh {offset}");
        assert_eq!(stored[0].data.egress_rate_unknown(), expected.is_none());
    }
}

#[tokio::test]
async fn magic_close_out_and_backfill_preserve_completed_usage_days() {
    let file =
        DbFile(std::env::temp_dir().join(format!("bunny_costs_{}.db", rand::random::<u64>())));
    let mut api_cfg = ApiProcessConfig::default();
    api_cfg.db.path = file.0.clone();
    let app = ApiState::new(api_cfg, Db::open(&file.0, 2).unwrap()).unwrap();
    let cfg = config();
    let source = &cfg.sources[0];
    let mut feed = Feed::default();
    let month = month_start(instant().date_naive());
    let provisional_day = month.succ_opt().unwrap();
    let closing = midnight(shift_month(month, 1));
    let saved = Cost {
        hourly_cpu_cost: Some(0.03125),
        ram: 0.125,
        egress: 0.0625,
        complete: true,
        ..Cost::default()
    };
    let current = MonthData {
        days: [(month, saved), (provisional_day, saved)].into(),
        magic_cpu_from_current_hours: true,
        ..MonthData::default()
    };
    save(
        &app,
        source,
        &mut feed,
        month,
        instant().timestamp(),
        current,
    )
    .await
    .unwrap();

    // Close-out omits the first day and reports the second as provisional.
    let close_out = MonthData {
        days: [(
            provisional_day,
            Cost {
                ram: 0.03125,
                ..Cost::default()
            },
        )]
        .into(),
        magic_cpu_from_current_hours: true,
        ..MonthData::default()
    };
    save(
        &app,
        source,
        &mut feed,
        month,
        closing.timestamp(),
        close_out,
    )
    .await
    .unwrap();
    let closed = feed.months[&month].data.clone();

    // A later daily chart covers both dates, with lower RAM and no egress.
    let mock = Mock::start().await;
    mock.state.lock().unwrap().charts = Some(json!({
        "ramUsageSplitChart": {"placeholder-pod": {"chart": {
            (midnight(month).to_rfc3339()): 67_108_864,
            (midnight(provisional_day).to_rfc3339()): 67_108_864
        }}},
        "trafficSplitChart": {}
    }));
    let client = mock.client(Duration::from_secs(2));
    let window = Window {
        month,
        from: midnight(month),
        to: closing,
    };
    let retry = collect(&client, source, window, true).await.unwrap();
    for date in [month, provisional_day] {
        assert!(retry.days[&date].complete);
        assert!(retry.days[&date].ram < saved.ram);
        assert_eq!(retry.days[&date].egress, 0.0);
    }
    save(
        &app,
        source,
        &mut feed,
        month,
        closing.timestamp() + 1,
        retry,
    )
    .await
    .unwrap();
    let stored = db::bunny_cost_snapshots(&app.db, source.service, source.digest(), month, month)
        .await
        .unwrap();
    let usage = |data: &MonthData| {
        [month, provisional_day].map(|date| {
            let day = data.days[&date];
            (day.complete, day.ram, day.egress, day.hourly_cpu_cost)
        })
    };
    let expected = [(true, saved.ram, saved.egress, Some(0.0025)); 2];
    assert_eq!([usage(&closed), usage(&stored[0].data)], [expected; 2]);
}

fn settled_magic_windows(now: DateTime<Utc>, pending: usize) -> Feed {
    let months = backfill_windows(Service::MagicContainers, now)
        .into_iter()
        .skip(pending)
        .map(|window| {
            let data = MonthData {
                days: window
                    .from
                    .date_naive()
                    .iter_days()
                    .take_while(|day| *day < window.to.date_naive())
                    .map(|day| {
                        (
                            day,
                            Cost {
                                complete: true,
                                ..Cost::default()
                            },
                        )
                    })
                    .collect(),
                magic_cpu_from_current_hours: true,
                ..MonthData::default()
            };
            (
                window.month,
                BunnyCostSnapshot {
                    month: window.month,
                    fetched_at: now.timestamp(),
                    data,
                },
            )
        })
        .collect();
    Feed {
        months,
        ..Feed::default()
    }
}

fn magic_daily_charts(from: NaiveDate, through: NaiveDate) -> Value {
    let ram: BTreeMap<_, _> = from
        .iter_days()
        .take_while(|day| *day <= through)
        .map(|day| (client::query_time(midnight(day)), 64 * 1024 * 1024))
        .collect();
    json!({
        "ramUsageSplitChart": {"daily-pod": {"chart": ram}},
        "trafficSplitChart": {"daily-pod": {
            "region": "EU",
            "chart": {"2026-10-30T00:00:00Z": 1_000_000_000},
        }},
    })
}

fn magic_hourly_history_charts() -> Value {
    json!({
        "cpuUsageSplitChart": {"hourly-pod": {"chart": {
            "2026-10-15T00:00:00Z": 100.0,
            "2026-10-29T15:00:00Z": 25.0,
            "2026-10-31T15:00:00Z": 12.5,
            "2026-11-01T00:00:00Z": 100.0,
        }}},
        "ramUsageSplitChart": {"hourly-pod": {"chart": {
            "2026-10-31T15:00:00Z": 128 * 1024 * 1024,
        }}},
        "trafficSplitChart": {"hourly-pod": {"region": "EU", "chart": {
            "2026-10-31T15:00:00Z": 800_000_000,
        }}},
    })
}

#[tokio::test]
async fn magic_backfill_leaves_cpu_only_day_incomplete_until_daily_observed() {
    let file =
        DbFile(std::env::temp_dir().join(format!("bunny_costs_{}.db", rand::random::<u64>())));
    let mut api_cfg = ApiProcessConfig::default();
    api_cfg.db.path = file.0.clone();
    let app = ApiState::new(api_cfg, Db::open(&file.0, 2).unwrap()).unwrap();
    let cfg = config();
    app.bunny_costs.enable(&cfg);
    let source = &cfg.sources[0];
    let now = Utc.with_ymd_and_hms(2026, 11, 2, 12, 0, 0).unwrap();
    let month = NaiveDate::from_ymd_opt(2026, 10, 1).unwrap();
    let gap = month.with_day(31).unwrap();
    let mut feed = settled_magic_windows(now, 1);
    let no_saved_usage = month.with_day(29).unwrap();
    let provisional = MonthData {
        days: [(
            gap,
            Cost {
                hourly_cpu_cost: Some(0.01),
                ram: 0.125,
                egress: 0.0625,
                egress_rate_unknown: true,
                ..Cost::default()
            },
        )]
        .into(),
        magic_cpu_from_current_hours: true,
        magic_cpu_percent_converted: true,
        ..MonthData::default()
    };
    save(
        &app,
        source,
        &mut feed,
        month,
        (midnight(gap) + chrono::TimeDelta::hours(12)).timestamp(),
        provisional,
    )
    .await
    .unwrap();
    // The writer's saved usage takes precedence over the collector's older copy.
    let cached = feed
        .months
        .get_mut(&month)
        .unwrap()
        .data
        .days
        .get_mut(&gap)
        .unwrap();
    cached.ram = 0.0625;
    cached.egress_rate_unknown = false;

    let mock = Mock::start().await;
    let client = mock.client(Duration::from_secs(2));
    {
        let mut state = mock.state.lock().unwrap();
        let mut daily = magic_daily_charts(month, gap.pred_opt().unwrap());
        daily["ramUsageSplitChart"]["daily-pod"]["chart"]
            .as_object_mut()
            .unwrap()
            .remove(&client::query_time(midnight(no_saved_usage)));
        state.charts = Some(daily);
        state.hourly_charts = Some(magic_hourly_history_charts());
    }

    backfill(&app, &client, source, &mut feed, now)
        .await
        .unwrap();
    let mut persisted =
        db::bunny_cost_snapshots(&app.db, source.service, source.digest(), month, month)
            .await
            .unwrap();
    let row = persisted.pop().unwrap();
    let day = row.data.days.get(&gap).expect("historical CPU is retained");
    assert_eq!(day.hourly_cpu_cost, Some(0.02));
    assert!(!day.complete, "hourly CPU alone is not daily coverage");
    assert_eq!((day.ram, day.egress), (0.125, 0.0625));
    assert!(day.egress_rate_unknown);
    let cpu_only = &row.data.days[&no_saved_usage];
    assert_eq!(cpu_only.hourly_cpu_cost, Some(0.04));
    assert_eq!((cpu_only.ram, cpu_only.egress), (0.0, 0.0));
    assert!(!cpu_only.complete);
    assert!(row.data.partial && !row.data.closed);
    assert_eq!(
        row.data.days[&month.with_day(15).unwrap()].hourly_cpu_cost,
        None
    );
    assert_eq!(row.data.days.len(), 31);
    assert!(row.data.cpu_hourly_averages.is_none());
    {
        let mut state = mock.state.lock().unwrap();
        let hourly = state.requests[1].query().unwrap();
        assert!(hourly.contains("fromDate=2026-10-27T00%3A00%3A00"));
        assert!(hourly.ends_with("granularity=Hourly"));
        assert_eq!(state.requests.len(), 2);
        state.charts = Some(magic_daily_charts(month, gap));
    }
    // Start the next pass from the stored row, as after a collector restart.
    feed.months.insert(month, row);
    let later = now + chrono::TimeDelta::minutes(15);
    backfill(&app, &client, source, &mut feed, later)
        .await
        .unwrap();
    let row = &feed.months[&month].data;
    assert!(row.closed && !row.partial);
    let day = row.days[&gap];
    assert_eq!(day.hourly_cpu_cost, Some(0.02));
    assert_eq!(day.ram, 0.0075);
    assert!(day.complete);
    assert!(!day.egress_rate_unknown);
    assert_eq!(row.days[&no_saved_usage].hourly_cpu_cost, Some(0.04));
    assert!(row.days[&no_saved_usage].complete);
    backfill(&app, &client, source, &mut feed, later)
        .await
        .unwrap();
    assert_eq!(mock.state.lock().unwrap().requests.len(), 3);
}

#[tokio::test]
async fn magic_backfill_saves_daily_history_and_retries_hourly_after_rate_limit() {
    let file =
        DbFile(std::env::temp_dir().join(format!("bunny_costs_{}.db", rand::random::<u64>())));
    let mut api_cfg = ApiProcessConfig::default();
    api_cfg.db.path = file.0.clone();
    let app = ApiState::new(api_cfg, Db::open(&file.0, 2).unwrap()).unwrap();
    let cfg = config();
    app.bunny_costs.enable(&cfg);
    let source = &cfg.sources[0];
    let now = Utc.with_ymd_and_hms(2026, 11, 2, 12, 0, 0).unwrap();
    let month = NaiveDate::from_ymd_opt(2026, 10, 1).unwrap();
    let older = shift_month(month, -1);
    let last = month.with_day(31).unwrap();
    let mut feed = settled_magic_windows(now, 2);
    let retained = month.with_day(29).unwrap();
    let current = MonthData {
        days: [(
            retained,
            Cost {
                hourly_cpu_cost: Some(0.03),
                ram: 0.125,
                egress: 0.0625,
                complete: true,
                ..Cost::default()
            },
        )]
        .into(),
        magic_cpu_from_current_hours: true,
        magic_cpu_percent_converted: true,
        ..MonthData::default()
    };
    save(
        &app,
        source,
        &mut feed,
        month,
        (midnight(last) + chrono::TimeDelta::hours(12)).timestamp(),
        current,
    )
    .await
    .unwrap();
    let mock = Mock::start().await;
    let client = mock.client(Duration::from_secs(2));
    {
        let mut state = mock.state.lock().unwrap();
        state.charts = Some(magic_daily_charts(older, last));
        state.hourly_status = Some(StatusCode::TOO_MANY_REQUESTS);
    }

    assert_eq!(
        backfill(&app, &client, source, &mut feed, now).await,
        Err(Failure::Http(429))
    );
    let persisted =
        db::bunny_cost_snapshots(&app.db, source.service, source.digest(), older, month)
            .await
            .unwrap();
    assert_eq!(persisted.len(), 2, "the older window was also persisted");
    assert!(
        persisted
            .iter()
            .all(|row| row.data.closed && !row.data.partial)
    );
    let row = &persisted
        .iter()
        .find(|row| row.month == month)
        .unwrap()
        .data;
    let day = row.days[&last];
    assert!(day.complete);
    assert_eq!((day.ram, day.hourly_cpu_cost), (0.0075, None));
    assert_eq!(row.days[&month.with_day(30).unwrap()].egress, 0.01);
    {
        let mut state = mock.state.lock().unwrap();
        assert_eq!(state.requests.len(), 3);
        state.hourly_status = None;
        state.hourly_charts = Some(magic_hourly_history_charts());
        // The previous daily request already persisted this entire window.
        state.daily_status = Some(StatusCode::SERVICE_UNAVAILABLE);
    }
    feed.months
        .extend(persisted.into_iter().map(|row| (row.month, row)));
    let later = now + chrono::TimeDelta::minutes(15);
    backfill(&app, &client, source, &mut feed, later)
        .await
        .unwrap();
    let row = &feed.months[&month].data;
    let day = row.days[&last];
    assert!(day.complete && row.closed);
    assert_eq!((day.ram, day.hourly_cpu_cost), (0.0075, Some(0.02)));
    let saved = row.days[&retained];
    assert_eq!(
        (saved.ram, saved.egress, saved.hourly_cpu_cost),
        (0.125, 0.0625, Some(0.03))
    );
    let persisted =
        db::bunny_cost_snapshots(&app.db, source.service, source.digest(), month, month)
            .await
            .unwrap();
    assert_eq!(persisted[0].data.days[&last].hourly_cpu_cost, Some(0.02));
    let state = mock.state.lock().unwrap();
    assert_eq!(state.requests.len(), 4);
    assert!(
        state.requests[3]
            .query()
            .unwrap()
            .ends_with("granularity=Hourly")
    );
}

#[tokio::test]
async fn close_out_preserves_saved_days_and_retries_gaps_after_restart() {
    let file =
        DbFile(std::env::temp_dir().join(format!("bunny_costs_{}.db", rand::random::<u64>())));
    let mut api_cfg = ApiProcessConfig::default();
    api_cfg.db.path = file.0.clone();
    let open = || {
        // The production read-only pool and private writer are covered in
        // tests/writer_link.rs. Here we exercise the same typed control op
        // and persistence against a fresh file using the in-process writer.
        let db = Db::open(&file.0, 2).unwrap();
        ApiState::new(api_cfg.clone(), db).unwrap()
    };
    let cfg = Config::load(|name| match name {
        "JMODGUARD_BUNNY_DATA_STATS_KEY" => Some(KEY.into()),
        "JMODGUARD_BUNNY_STORAGE_ZONE_ID" => Some(STORAGE.into()),
        _ => None,
    });
    let source = &cfg.sources[0];
    let now = instant();
    let app = open();
    app.bunny_costs.enable(&cfg);
    let mock = Mock::start().await;
    let client = mock.client(Duration::from_secs(2));
    let mut feed = Feed::default();

    let windows = backfill_windows(source.service, now);
    let last_month = windows[0].month;
    let last_day = windows[0].to.date_naive().pred_opt().unwrap();
    refresh_current(&app, &client, source, &mut feed, now)
        .await
        .unwrap();

    // Roll over with a full day and a provisional last day from a previous
    // current-month refresh. Seed older months with the days still retained.
    let prior = MonthData {
        days: [
            (
                last_month,
                Cost {
                    storage: 0.25,
                    complete: true,
                    ..Cost::default()
                },
            ),
            (
                last_day,
                Cost {
                    storage: 0.125,
                    ..Cost::default()
                },
            ),
        ]
        .into(),
        ..MonthData::default()
    };
    let before_rollover = midnight(last_day) + chrono::TimeDelta::hours(12);
    save(
        &app,
        source,
        &mut feed,
        last_month,
        before_rollover.timestamp(),
        prior,
    )
    .await
    .unwrap();
    for window in &windows[1..] {
        let days = window
            .from
            .date_naive()
            .iter_days()
            .take_while(|day| *day < window.to.date_naive())
            .map(|day| {
                (
                    day,
                    Cost {
                        complete: true,
                        ..Cost::default()
                    },
                )
            })
            .collect();
        let data = MonthData {
            days,
            ..MonthData::default()
        };
        save(&app, source, &mut feed, window.month, now.timestamp(), data)
            .await
            .unwrap();
    }

    // Older snapshots could be marked closed even with missing days.
    feed.months.get_mut(&last_month).unwrap().data.closed = true;
    // The response omits the already recorded first and last days.
    let new_day = last_month.succ_opt().unwrap();
    let bytes = 31_000_000_000;
    mock.state.lock().unwrap().storage = Some([(new_day, bytes)].into());
    backfill(&app, &client, source, &mut feed, now)
        .await
        .unwrap();
    assert_eq!(mock.state.lock().unwrap().requests.len(), 2);
    let partial = &feed.months[&last_month].data;
    assert!(!partial.closed && partial.partial);
    assert!((partial.month_to_date.unwrap() - 0.385).abs() < 1e-10);
    assert!(!partial.days[&last_day].complete);
    let expected = serde_json::to_value(app.bunny_costs.view(now)).unwrap();
    assert_eq!(
        expected["history"].as_array().unwrap().last().unwrap()["storage"]["partial"],
        true
    );
    assert_eq!(expected["cdn"]["status"], "unavailable");
    assert!(!expected.to_string().contains(KEY));
    drop(app);

    let restarted = open();
    restarted.bunny_costs.enable(&cfg);
    let mut feed = Feed::default();
    refresh_current(&restarted, &client, source, &mut feed, now)
        .await
        .unwrap();
    assert_eq!(
        serde_json::to_value(restarted.bunny_costs.view(now)).unwrap(),
        expected
    );
    assert_eq!(mock.state.lock().unwrap().requests.len(), 2);

    // A later result covers the remaining days, including the previously
    // provisional last day, and tries to replace the already completed first day.
    mock.state.lock().unwrap().storage = Some(
        last_month
            .iter_days()
            .take_while(|day| *day <= last_day)
            .map(|day| (day, bytes))
            .collect(),
    );
    backfill(&restarted, &client, source, &mut feed, now)
        .await
        .unwrap();
    let complete = &feed.months[&last_month].data;
    assert!(complete.closed && !complete.partial);
    assert!((complete.month_to_date.unwrap() - 0.55).abs() < 1e-10);
    assert!(complete.days[&last_day].complete);
    backfill(&restarted, &client, source, &mut feed, now)
        .await
        .unwrap();
    assert_eq!(
        mock.state.lock().unwrap().requests.len(),
        3,
        "completed and retention-truncated months are settled"
    );
    let complete_view = serde_json::to_value(restarted.bunny_costs.view(now)).unwrap();
    assert_eq!(
        complete_view["history"].as_array().unwrap().last().unwrap()["storage"]["partial"],
        false
    );

    mock.state.lock().unwrap().status = Some(StatusCode::FORBIDDEN);
    let later = now + chrono::TimeDelta::hours(7);
    let error = refresh_current(&restarted, &client, source, &mut feed, later)
        .await
        .unwrap_err();
    assert_eq!(error, Failure::Http(403));
    feed.failed = true;
    restarted.bunny_costs.publish(source.service, &feed);
    let stale = serde_json::to_value(restarted.bunny_costs.view(later)).unwrap();
    assert_eq!(stale["storage"]["status"], "unavailable");
    assert_eq!(stale["storage"]["last_updated_secs"], now.timestamp());
    assert_eq!(stale["history"], complete_view["history"]);
}
