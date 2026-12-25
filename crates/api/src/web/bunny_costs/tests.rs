use super::*;
use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, Method, StatusCode, Uri},
    response::{IntoResponse as _, Response},
};
use chrono::TimeZone as _;
use jmodguard::config::ApiProcessConfig;
use jmodguard::db::Db;
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::{
    io::{self, Write},
    path::PathBuf,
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
    let (status, delay, cdn_stats) = {
        let mut state = state.lock();
        state.requests.push(uri.clone());
        (state.status, state.delay, state.cdn_stats.clone())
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
            json!({"monthlyCost": 2.50, "unused": KEY, "unusedId": MC})
        }
        path if path == format!("/mc/apps/{MC}/statistics/charts") => json!({
            "cpuUsageSplitChart": {"placeholder-pod": {"chart": {date: 0.5}}},
            "ramUsageSplitChart": {"placeholder-pod": {"chart": {date: 67_108_865}}},
            "trafficSplitChart": {
                "placeholder-pod": {"region": "EU", "chart": {date: 500_000_000}}
            },
            "volumesSplitCapacityChart": {"placeholder-volume": {"chart": {date: 1_000_000_000}}},
            "releases": [{"secret": KEY}],
        }),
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
            let day = NaiveDate::parse_from_str(&from[..10], "%Y-%m-%d").unwrap();
            json!({"StorageUsedChart": {day.to_string(): 30_000_000_000_u64}, "ignored": KEY})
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
    mock.state.lock().cdn_stats = Some(idle);
    let data = collect(&client, &cfg.sources[0], window, false)
        .await
        .unwrap();
    assert_eq!(data.month_to_date, Some(0.0));
    assert_eq!(data.cdn.unwrap().usage.errors[2], None);

    let requests = &mock.state.lock().requests;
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

    let requests = &mock.state.lock().requests;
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

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl Write for Log {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().extend_from_slice(bytes);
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
            mock.state.lock().status = Some(StatusCode::from_u16(code).unwrap());
            let failure = client
                .mc_summary(source, window, &mut MonthData::default())
                .await
                .unwrap_err();
            assert_eq!(failure, Failure::Http(code));
            warn(source.service, failure);
        }
        mock.state.lock().delay = Duration::from_secs(1);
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
    let logs = String::from_utf8(log.0.lock().clone()).unwrap();
    assert!(logs.contains("Http(403)"));
    assert!(logs.contains("Timeout"));
    assert!(!logs.contains(KEY));
    assert!(!logs.contains(MC));
    assert!(!logs.contains("/mc/apps/"));
    assert!(!logs.contains("reflected request"));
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
    assert!(mock.state.lock().requests.is_empty());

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
