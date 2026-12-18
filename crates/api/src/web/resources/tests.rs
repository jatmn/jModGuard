use super::*;
use axum::body::Body;
use axum::http::HeaderValue;
use axum::http::header::ORIGIN;
use jmodguard::db::{Db, ResourceProcess};
use tower::ServiceExt;
use tower_sessions::Session;

struct Fixture {
    app: Arc<ApiState>,
    path: std::path::PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", self.path.display()));
        }
        jmodguard::tenant::remove_sidecars(&self.path);
    }
}

fn fixture() -> Fixture {
    fixture_with_estimate(HostingEstimateConfig::default())
}

fn fixture_with_estimate(estimate: HostingEstimateConfig) -> Fixture {
    open_fixture(fixture_path(), estimate)
}

fn fixture_path() -> std::path::PathBuf {
    std::env::temp_dir().join(format!(
        "jmodguard_api_resources_{:032x}.db",
        rand::random::<u128>()
    ))
}

fn open_fixture(path: std::path::PathBuf, estimate: HostingEstimateConfig) -> Fixture {
    let db = Db::open(&path, 2).unwrap();
    let mut cfg = jmodguard::config::ApiProcessConfig::default();
    cfg.bot.owner_id = 99;
    cfg.db.path = path.clone();
    cfg.web.hosting_estimate = estimate;
    Fixture {
        app: ApiState::new(cfg, db).unwrap(),
        path,
    }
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

fn origin(app: &ApiState) -> HeaderMap {
    let mut headers = HeaderMap::new();
    let origin = reqwest::Url::parse(&app.cfg.web.base_url)
        .unwrap()
        .origin()
        .ascii_serialization();
    headers.insert(ORIGIN, HeaderValue::from_str(&origin).unwrap());
    headers
}

fn range(raw: &str) -> Query<ResourcesQuery> {
    Query(ResourcesQuery {
        range: Some(raw.into()),
    })
}

async fn response_json(response: Response) -> Value {
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-type"], "application/json");
    let bytes = axum::body::to_bytes(response.into_body(), 1_048_576)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

pub(in crate::web) async fn owner_response_at(app: &Arc<ApiState>, now: DateTime<Utc>) -> Value {
    let owner = signed_in(app, app.cfg.bot.owner_id).await;
    response_json(
        overview_with_clock(app, owner, origin(app), range("1h").0, || now)
            .await
            .unwrap(),
    )
    .await
}

fn minute(start_secs: i64, cpu: u32, requests: u64, started_ms: i64) -> Rollup {
    let mut rollup = Rollup::empty(start_secs, MINUTE_SECS);
    rollup.cpu_avg_tenths = Some(cpu);
    rollup.cpu_max_tenths = Some(cpu);
    rollup.memory_avg_bytes = Some(1000);
    rollup.memory_max_bytes = Some(2000 + u64::from(cpu));
    rollup.data.cpu_samples = 12;
    rollup.data.memory_samples = 12;
    rollup.data.minutes = 1;
    rollup.data.starts = vec![started_ms];
    rollup.data.counters.insert("api_requests".into(), requests);
    rollup
}

#[tokio::test]
async fn resources_are_owner_only_and_reject_unknown_ranges() {
    let f = fixture();
    let headers = origin(&f.app);
    let anonymous = Session::new(None, Arc::new(MemoryStore::default()), None);
    let denied = |result: Reply| result.unwrap_err().0;
    assert_eq!(
        denied(
            overview(
                State(f.app.clone()),
                anonymous,
                headers.clone(),
                range("24h")
            )
            .await
        ),
        StatusCode::UNAUTHORIZED
    );
    let nonowner = signed_in(&f.app, 42).await;
    assert_eq!(
        denied(
            overview(
                State(f.app.clone()),
                nonowner,
                headers.clone(),
                range("24h")
            )
            .await
        ),
        StatusCode::FORBIDDEN
    );
    let owner = signed_in(&f.app, 99).await;
    assert_eq!(
        denied(overview(State(f.app.clone()), owner, headers.clone(), range("90d")).await),
        StatusCode::BAD_REQUEST
    );
    let owner = signed_in(&f.app, 99).await;
    let value = response_json(
        overview(State(f.app.clone()), owner, headers, range("1h"))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(value["range"], "1h");
    assert_eq!(value["history_status"], "available");
    assert_eq!(
        value["processes"]["bot"]["current"]["availability"],
        "unavailable"
    );
    assert_eq!(
        value["processes"]["api"]["history"]["points"]
            .as_array()
            .unwrap()
            .len(),
        60
    );

    // The route is mounted for GET and POST behind the same owner check.
    let router = super::super::router(f.app.clone());
    for method in ["GET", "POST"] {
        let response = router
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method(method)
                    .uri("/api/owner/resources?range=24h")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{method}");
    }
}

#[tokio::test]
async fn memory_billing_returns_rates_only_when_enabled() {
    for enabled in [false, true] {
        let f = fixture_with_estimate(HostingEstimateConfig {
            enabled,
            memory_usd_per_block_hour: 0.001,
            cpu_usd_per_core_hour: 0.04,
            ..HostingEstimateConfig::default()
        });
        let owner = signed_in(&f.app, 99).await;
        let value = response_json(
            overview(State(f.app.clone()), owner, origin(&f.app), range("1h"))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(value["memory_billing"]["block_mib"], 64);
        assert_eq!(
            value["memory_billing"]["rates"],
            if enabled {
                json!({"memory_usd_per_block_hour": 0.001, "cpu_usd_per_core_hour": 0.04})
            } else {
                Value::Null
            }
        );
    }
}

#[tokio::test]
async fn resources_compare_stored_and_live_scopes_without_exposing_identity() {
    let f = fixture();
    let now_secs = resources::unix_ms_now() / 1000;
    let status = |scopes| ProcessStatus {
        sampled_at_ms: Some(now_secs * 1000),
        interval_ms: 60_000,
        cgroup_scopes: serde_json::from_value(scopes).unwrap(),
        ..ProcessStatus::default()
    };
    let bot = status(json!({"memory": [7, 1], "cpu": [8, 2]}));
    db::record_resource_rollups(
        &f.app.db,
        Vec::new(),
        Some((ResourceProcess::Bot, bot)),
        now_secs,
    )
    .await
    .unwrap();
    let (prepared, history_status) = history(&f.app, ResourceRange::Hour, now_secs).await;
    for assume_disjoint_cgroups in [false, true] {
        let estimate = HostingEstimateConfig {
            enabled: true,
            assume_disjoint_cgroups,
            ..HostingEstimateConfig::default()
        };
        let private_relation = if assume_disjoint_cgroups {
            "operator_declared_disjoint"
        } else {
            "unverified"
        };
        for (scopes, memory, cpu) in [
            (json!({"memory": [7], "cpu": [8]}), "shared", "shared"),
            (
                json!({"memory": [3, 1], "cpu": [4, 2]}),
                "disjoint",
                "disjoint",
            ),
            (
                json!({"memory": [3], "cpu": [4]}),
                private_relation,
                private_relation,
            ),
            (json!({"memory": [], "cpu": []}), "unknown", "unknown"),
            (
                json!({"memory": [1], "cpu": [2]}),
                "overlapping",
                "overlapping",
            ),
            (
                json!({"memory": [1], "cpu": [4]}),
                "overlapping",
                private_relation,
            ),
        ] {
            let value = response_json(build_response(
                ResourceRange::Hour,
                now_secs * 1000,
                prepared.as_deref(),
                history_status,
                &status(scopes),
                &estimate,
                Provider::default(),
            ))
            .await;
            assert_eq!(
                value["cgroup_relation"],
                json!({"memory": memory, "cpu": cpu}),
                "assume_disjoint_cgroups={assume_disjoint_cgroups}"
            );
            for role in ["bot", "api"] {
                assert!(
                    value["processes"][role]["current"]
                        .get("cgroup_scopes")
                        .is_none()
                );
            }
        }
    }
}

#[tokio::test]
async fn saved_bot_history_and_status_reach_the_owner_response() {
    let f = fixture();
    let now_secs = resources::unix_ms_now() / 1000;
    let last = now_secs - now_secs.rem_euclid(60) - 60;
    let mut status = ProcessStatus {
        sampled_at_ms: Some(now_secs * 1000),
        interval_ms: 60_000,
        ..ProcessStatus::default()
    };
    status.info.started_at_ms = (now_secs - 600) * 1000;
    status.gauges.insert("guilds".into(), 3);
    db::record_resource_rollups(
        &f.app.db,
        vec![
            (ResourceProcess::Bot, minute(last - 60, 100, 0, 5)),
            (
                ResourceProcess::Bot,
                minute(last, 300, 0, (now_secs - 600) * 1000),
            ),
            (ResourceProcess::Api, minute(last, 50, 30, 7)),
        ],
        Some((ResourceProcess::Bot, status)),
        now_secs,
    )
    .await
    .unwrap();
    let owner = signed_in(&f.app, 99).await;
    let value = response_json(
        overview(State(f.app.clone()), owner, origin(&f.app), range("1h"))
            .await
            .unwrap(),
    )
    .await;
    let bot = &value["processes"]["bot"];
    assert_eq!(bot["current"]["availability"], "available");
    assert_eq!(bot["current"]["stale"], false);
    assert_eq!(bot["current"]["gauges"]["guilds"], 3);
    assert_eq!(bot["history"]["cpu_peak_tenths"], 300);
    assert_eq!(bot["history"]["cpu_avg_tenths"], 200);
    assert_eq!(bot["history"]["memory_peak_bytes"], 2300);
    assert_eq!(
        bot["history"]["restarts"], 1,
        "only the start inside the range"
    );
    let api = &value["processes"]["api"];
    assert_eq!(api["history"]["totals"]["api_requests"], 30);
    assert_eq!(api["history"]["per_minute"]["api_requests"], 30.0);
    assert_eq!(api["current"]["info"]["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(
        value["cgroup_relation"],
        json!({"memory": "unknown", "cpu": "unknown"})
    );
    assert_eq!(
        value["combined_memory_peak"],
        json!({"peak_bytes": 2300 + 2050, "periods": 1, "total_periods": 59}),
        "only the minute both processes recorded"
    );
}

async fn paired_peak_at(f: &Fixture, range: ResourceRange, now_secs: i64) -> Value {
    let (prepared, status) = history(&f.app, range, now_secs).await;
    assert_eq!(status, "available");
    response_json(build_response(
        range,
        now_secs * 1000,
        prepared.as_deref(),
        status,
        &ProcessStatus::default(),
        &HostingEstimateConfig::default(),
        Provider::default(),
    ))
    .await["combined_memory_peak"]
        .clone()
}

#[tokio::test]
async fn paired_minute_coverage_excludes_open_and_future_minutes() {
    let f = fixture();
    let now = 1_800_000_000;
    let rows = [
        (now - 60, 100),
        (now + 60, 200),
        (now + 120, 300),
        (now + 180, 400),
    ]
    .into_iter()
    .flat_map(|(start, cpu)| {
        [ResourceProcess::Bot, ResourceProcess::Api]
            .map(|process| (process, minute(start, cpu, 0, 1)))
    })
    .collect();
    // The store can accept a minute from a writer whose clock is ahead.
    db::record_resource_rollups(&f.app.db, rows, None, now + 150)
        .await
        .unwrap();

    assert_eq!(
        paired_peak_at(&f, ResourceRange::Day, now + 150).await,
        json!({"peak_bytes": 4400, "periods": 2, "total_periods": 1432})
    );
    // Eligibility advances inside the same ten-minute chart bucket.
    assert_eq!(
        paired_peak_at(&f, ResourceRange::Day, now + 180).await,
        json!({"peak_bytes": 4600, "periods": 3, "total_periods": 1433})
    );
}

#[tokio::test]
async fn failed_refresh_keeps_complete_paired_coverage_from_the_cached_snapshot() {
    let f = fixture();
    let range = ResourceRange::Day;
    let now = 1_800_000_150;
    let window = range.window(now);
    let rows: Vec<_> = (window.from_secs..window.eligible_to_secs)
        .step_by(60)
        .map(|start| minute(start, 100, 0, 1))
        .collect();
    let records = ResourceRecords {
        bot: rows.clone(),
        api: rows,
        ..ResourceRecords::default()
    };
    let snapshot = Arc::new(PreparedHistory::new(records, &window).unwrap());
    assert_eq!(history(&f.app, range, now).await.1, "available");
    f.app
        .resource_cache
        .entries
        .lock()
        .await
        .get_mut(&range)
        .unwrap()
        .prepared = Some(snapshot.clone());
    let complete = json!({"peak_bytes": 4200, "periods": 1432, "total_periods": 1432});
    assert_eq!(paired_peak_at(&f, range, now).await, complete);

    f.app
        .db
        .with_conn(|conn| {
            conn.execute_batch_bounded(
                "ALTER TABLE resource_rollups RENAME TO offline_rollups",
                64 * 1024 * 1024,
            )
        })
        .await
        .unwrap();

    // A request can arrive at the cache after a later eligibility cutoff
    // was already attempted. Reuse depends on the successful snapshot.
    for request_secs in [now + 30, now + 90, now + 30] {
        let (prepared, status) = history(&f.app, range, request_secs).await;
        let prepared = prepared.unwrap();
        assert!(Arc::ptr_eq(&snapshot, &prepared));
        let value = response_json(build_response(
            range,
            request_secs * 1000,
            Some(&prepared),
            status,
            &ProcessStatus::default(),
            &HostingEstimateConfig::default(),
            Provider::default(),
        ))
        .await;
        assert_eq!(value["history_status"], "stale");
        assert_eq!(value["generated_at_ms"], request_secs * 1000);
        assert_eq!(value["combined_memory_peak"], complete);
    }
}

#[tokio::test]
async fn paired_hour_coverage_includes_the_open_hour_after_its_first_minute() {
    let f = fixture();
    let now = 1_800_000_000;
    let record_pair = async |start, cpu| {
        let rows = [ResourceProcess::Bot, ResourceProcess::Api]
            .map(|process| (process, minute(start, cpu, 0, 1)));
        db::record_resource_rollups(&f.app.db, rows.into(), None, start + MINUTE_SECS)
            .await
            .unwrap();
    };
    record_pair(now - MINUTE_SECS, 100).await;
    let ranges = [(ResourceRange::Week, 167), (ResourceRange::Month, 716)];
    for (range, closed_hours) in ranges {
        assert_eq!(
            paired_peak_at(&f, range, now + 59).await,
            json!({"peak_bytes": 4200, "periods": 1, "total_periods": closed_hours})
        );
    }
    record_pair(now, 200).await;
    for (range, closed_hours) in ranges {
        assert_eq!(
            paired_peak_at(&f, range, now + 60).await,
            json!({"peak_bytes": 4400, "periods": 2, "total_periods": closed_hours + 1})
        );
    }
}

#[tokio::test]
async fn api_activity_survives_reopening_the_database_in_each_history_range() {
    let path = fixture_path();
    let restart = 1_800_000_000; // Four-hour boundary shared by all three charts.
    let ranges = [("24h", 12), ("7d", 6 * 24), ("30d", 28 * 24)];
    let save = async |db: &Db, row: Rollup| {
        let now = row.start_secs + MINUTE_SECS;
        db::record_resource_rollups(db, vec![(ResourceProcess::Api, row)], None, now)
            .await
            .unwrap();
    };
    {
        let db = Db::open(&path, 2).unwrap();
        let started = (restart - 29 * 86_400) * 1000;
        for (_, hours) in ranges.into_iter().rev() {
            let mut row = minute(restart - hours * HOUR_SECS, 10, 2, started);
            row.data.latency = vec![0, 2];
            save(&db, row).await;
        }
        let mut idle = minute(restart - 8 * HOUR_SECS, 10, 0, started);
        idle.data.counters.clear();
        save(&db, idle).await;
    }

    let f = open_fixture(path, HostingEstimateConfig::default());
    let mut current = minute(restart, 10, 1, restart * 1000);
    current.data.latency = vec![1];
    save(&f.app.db, current).await;
    let now = DateTime::from_timestamp(restart + MINUTE_SECS, 0).unwrap();
    for (label, hours) in ranges {
        let owner = signed_in(&f.app, 99).await;
        let result = overview_with_clock(&f.app, owner, origin(&f.app), range(label).0, || now)
            .await
            .unwrap();
        let response = response_json(result).await;
        let points = response["processes"]["api"]["history"]["points"]
            .as_array()
            .unwrap();
        let point = |age| {
            points
                .iter()
                .find(|p| p["t"] == restart - age * HOUR_SECS)
                .unwrap()
        };
        assert_eq!(point(hours)["rates"]["api_requests"], 2.0, "{label}");
        assert_eq!(point(hours)["p95_ms"], 10, "{label}");
        assert_eq!(point(8)["minutes"], 1, "recorded idle minute");
        assert!(point(8)["p95_ms"].is_null());
        assert_eq!(point(4)["minutes"], 0, "missing bucket");
        assert_eq!(point(0)["rates"]["api_requests"], 1.0, "{label}");
        assert_eq!(point(0)["p95_ms"], 5, "{label}");
    }
}

#[test]
fn history_downsamples_onto_a_fixed_grid_with_gaps_not_zeros() {
    let rows = vec![
        minute(600, 100, 1, 1),
        minute(660, 300, 3, 1),
        minute(1_800, 200, 2, 1),
    ];
    let value = history_json(&rows, 600, 600 + 3_600, 600);
    let points = value["points"].as_array().unwrap();
    assert_eq!(points.len(), 6);
    assert_eq!(points[0]["minutes"], 2);
    assert_eq!(points[0]["cpu_avg_tenths"], 200);
    assert_eq!(points[0]["cpu_max_tenths"], 300);
    assert_eq!(points[0]["rates"]["api_requests"], 2.0);
    assert_eq!(points[1]["minutes"], 0);
    assert!(
        points[1].get("cpu_avg_tenths").is_none(),
        "an empty bucket has no value"
    );
    assert_eq!(points[2]["minutes"], 1);
    assert_eq!(value["minutes"], 3);
    assert_eq!(value["coverage"], 0.05);
    assert_eq!(value["totals"]["api_requests"], 6);
    assert!(
        value["p95_ms"].is_null(),
        "no requests means no latency, not 0 ms"
    );
}

#[test]
fn range_breakdown_ranks_a_late_busy_label_by_count() {
    // Each early minute is full of quiet paths; the busiest path only appears
    // in the last minute of the range.
    let mut rows: Vec<Rollup> = (0..30)
        .map(|m| {
            let mut row = minute(600 + m * 60, 100, 1, 1);
            row.data.labelled.insert(
                "db_primary_paths".into(),
                (0..jmodguard::resources::MAX_LABELS)
                    .map(|i| (format!("quiet{m:02}-{i:02}"), 2))
                    .collect(),
            );
            row
        })
        .collect();
    let mut last = minute(600 + 30 * 60, 100, 1, 1);
    last.data
        .labelled
        .insert("db_primary_paths".into(), [("busy".to_owned(), 90)].into());
    rows.push(last);
    let value = history_json(&rows, 600, 600 + 3_600, 600);
    let paths = value["breakdowns"]["db_primary_paths"].as_array().unwrap();
    assert_eq!(paths[0], serde_json::json!(["busy", 90]));
}

#[test]
fn freshness_marks_missing_status_unavailable_and_old_status_stale() {
    let now = 1_800_000_000_000;
    assert_eq!(current(None, now)["availability"], "unavailable");
    let never = ProcessStatus {
        interval_ms: 5_000,
        ..ProcessStatus::default()
    };
    let value = current(Some(&never), now);
    assert_eq!(value["availability"], "unavailable");
    assert_eq!(value["stale"], true);
    let fresh = ProcessStatus {
        sampled_at_ms: Some(now - 9_000),
        interval_ms: 5_000,
        ..ProcessStatus::default()
    };
    assert_eq!(current(Some(&fresh), now)["stale"], false);
    let old = ProcessStatus {
        sampled_at_ms: Some(now - 16_000),
        ..fresh
    };
    let value = current(Some(&old), now);
    assert_eq!(value["stale"], true);
    assert_eq!(value["stale_after_ms"], 15_000);
    assert!(
        value["cpu_tenths"].is_null(),
        "a missing reading stays null"
    );
}

#[tokio::test]
async fn history_preparation_failure_has_a_distinct_owner_response() {
    let now = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
    let range = ResourceRange::Hour;
    let window = range.window(now.timestamp());
    for reuse_history in [false, true] {
        let f = fixture();
        let previous_history = if reuse_history {
            let before = owner_response_at(&f.app, now).await;
            assert_eq!(before["history_status"], "available");
            before["processes"]["api"]["history"].clone()
        } else {
            Value::Null
        };
        {
            let mut cache = f.app.resource_cache.entries.lock().await;
            let previous = cache.remove(&range);
            // Stored rollups produce JSON with string keys. Use a real
            // serializer error to exercise the failure boundary.
            let error = to_raw_value(&BTreeMap::from([(vec![1], 1)])).unwrap_err();
            let failed =
                CachedHistory::refreshed(window, previous, HistoryRefresh::Preparation(Err(error)));
            cache.insert(range, failed);
        }
        let response = owner_response_at(&f.app, now).await;
        assert_eq!(response["history_status"], "preparation_failed");
        assert_eq!(response["processes"]["api"]["history"], previous_history);
        assert_eq!(
            response["processes"]["api"]["current"]["interval_ms"],
            api_interval_ms()
        );
    }
}

#[tokio::test]
async fn unavailable_history_still_returns_live_api_values() {
    let api = ProcessStatus::current(api_interval_ms());
    let value = response_json(build_response(
        ResourceRange::Week,
        1_800_000_000_000,
        None,
        "unavailable",
        &api,
        &HostingEstimateConfig::default(),
        Provider::default(),
    ))
    .await;
    assert_eq!(value["history_status"], "unavailable");
    assert!(value["processes"]["api"]["history"].is_null());
    assert!(value["processes"]["bot"]["history"].is_null());
    assert_eq!(
        value["processes"]["bot"]["current"]["availability"],
        "unavailable"
    );
    assert_eq!(value["rows_read"]["status"], "unavailable");
    assert_eq!(value["provider"]["status"], "not_configured");
}

#[tokio::test]
async fn owner_response_reports_missing_keys_and_incomplete_bunny_configuration() {
    let f = fixture();
    for (variable, value, status, reason) in [
        ("", "", "not_configured", "no_scoped_read_only_key"),
        (
            "JMODGUARD_BUNNY_MC_APP_ID",
            "placeholder-app",
            "not_configured",
            "no_scoped_read_only_key",
        ),
        (
            "JMODGUARD_BUNNY_MC_STATS_KEY",
            "placeholder-stats-key",
            "unavailable",
            "invalid_collector_configuration",
        ),
        (
            "JMODGUARD_BUNNY_CDN_STATS_KEY",
            "placeholder-cdn-key",
            "unavailable",
            "invalid_collector_configuration",
        ),
        (
            "JMODGUARD_BUNNY_PULL_ZONE_ID",
            "000042",
            "not_configured",
            "no_scoped_read_only_key",
        ),
    ] {
        f.app
            .bunny_costs
            .configure_for_test(|name| (name == variable).then(|| value.to_owned()));
        let owner = signed_in(&f.app, 99).await;
        let body = response_json(
            overview(State(f.app.clone()), owner, origin(&f.app), range("1h"))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(
            body["provider"],
            json!({"status": status, "reason": reason}),
            "{variable}"
        );
    }
}

#[tokio::test]
async fn owner_response_never_contains_bunny_credentials_or_resource_ids() {
    let f = fixture();
    let key = "placeholder-api-only-key";
    let id = "Placeholder-Mixed-App";
    f.app.bunny_costs.configure_for_test(|name| match name {
        "JMODGUARD_BUNNY_MC_STATS_KEY" => Some(key.into()),
        "JMODGUARD_BUNNY_MC_APP_ID" => Some(id.into()),
        _ => None,
    });
    let owner = signed_in(&f.app, 99).await;
    let body = response_json(
        overview(State(f.app.clone()), owner, origin(&f.app), range("1h"))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(body["provider"]["status"], "configured");
    assert_eq!(
        body["provider"]["magic_containers"]["configured_resources"],
        1
    );
    assert_eq!(body["provider"]["storage"]["configured_resources"], 0);
    assert_eq!(body["provider"]["cdn"]["status"], "unavailable");
    assert!(!body.to_string().contains(key));
    assert!(!body.to_string().contains(id));
}

#[tokio::test]
async fn cached_history_reuses_payload_and_refreshes_on_expiry_or_bucket_change() {
    let f = fixture();
    let now = 1_800_000_000;
    let hour = ResourceRange::Hour;
    let mut bot = ProcessStatus {
        sampled_at_ms: Some((now - 30) * 1000),
        interval_ms: 60_000,
        ..ProcessStatus::default()
    };
    bot.info.started_at_ms = (now - 600) * 1000;
    db::record_resource_rollups(
        &f.app.db,
        vec![(ResourceProcess::Api, minute(now - 60, 50, 30, 7))],
        Some((ResourceProcess::Bot, bot)),
        now,
    )
    .await
    .unwrap();

    let request = async |range, now_secs, api_gauge| {
        let (prepared, status) = history(&f.app, range, now_secs).await;
        let mut api = ProcessStatus {
            sampled_at_ms: Some(now_secs * 1000),
            ..ProcessStatus::default()
        };
        api.gauges.insert("api_sessions".into(), api_gauge);
        let value = response_json(build_response(
            range,
            now_secs * 1000,
            prepared.as_deref(),
            status,
            &api,
            &HostingEstimateConfig::default(),
            Provider::default(),
        ))
        .await;
        assert_eq!(value["history_status"], "available");
        (prepared.unwrap(), value)
    };
    let (initial, first) = request(hour, now, 3).await;
    db::record_resource_rollups(
        &f.app.db,
        vec![
            (ResourceProcess::Api, minute(now, 60, 40, 7)),
            (ResourceProcess::Api, minute(now + 60, 70, 50, 7)),
        ],
        None,
        now,
    )
    .await
    .unwrap();

    let (warm, later) = request(hour, now + 15, 5).await;
    assert!(Arc::ptr_eq(&initial, &warm));
    assert_eq!(later["generated_at_ms"], (now + 15) * 1000);
    for role in ["api", "bot"] {
        assert_eq!(
            later["processes"][role]["history"],
            first["processes"][role]["history"],
        );
    }
    assert_eq!(
        later["processes"]["api"]["current"]["gauges"]["api_sessions"],
        5
    );
    assert_eq!(later["processes"]["bot"]["current"]["age_ms"], 45_000);
    assert_eq!(later["processes"]["bot"]["current"]["uptime_ms"], 615_000);

    let (_, day) = request(ResourceRange::Day, now + 15, 5).await;
    assert_eq!(day["bucket_secs"], 600);
    assert_eq!(
        day["processes"]["api"]["history"]["totals"]["api_requests"],
        120
    );
    assert!(Arc::ptr_eq(&warm, &request(hour, now + 15, 5).await.0));

    f.app
        .resource_cache
        .entries
        .lock()
        .await
        .get_mut(&hour)
        .unwrap()
        .checked_at -= HISTORY_TTL;
    let (refreshed, same_bucket) = request(hour, now + 15, 5).await;
    assert!(!Arc::ptr_eq(&warm, &refreshed));
    assert_eq!(same_bucket["to_secs"], now + 60);
    assert_eq!(
        same_bucket["processes"]["api"]["history"]["totals"]["api_requests"],
        70
    );

    let (rolled, new_bucket) = request(hour, now + 60, 5).await;
    assert!(!Arc::ptr_eq(&refreshed, &rolled));
    assert_eq!(new_bucket["to_secs"], now + 120);
    assert_eq!(
        new_bucket["processes"]["api"]["history"]["totals"]["api_requests"],
        120
    );
}

#[tokio::test]
async fn failed_history_reads_are_reused_until_the_next_refresh() {
    let f = fixture();
    let now = 1_800_000_000;
    let warm = ResourceRange::Day;
    let cold = ResourceRange::Week;
    let (snapshot, status) = history(&f.app, warm, now).await;
    assert_eq!(status, "available");
    let snapshot = snapshot.unwrap();
    assert_eq!(
        history(&f.app, ResourceRange::Hour, now).await.1,
        "available"
    );
    f.app
        .resource_cache
        .entries
        .lock()
        .await
        .get_mut(&warm)
        .unwrap()
        .checked_at -= HISTORY_TTL;

    let rename = |sql: &'static str| {
        f.app
            .db
            .with_conn(move |conn| conn.execute_batch_bounded(sql, 64 * 1024 * 1024))
    };
    rename("ALTER TABLE resource_rollups RENAME TO offline_rollups")
        .await
        .unwrap();
    let (fallback, status) = history(&f.app, warm, now).await;
    assert_eq!(status, "stale");
    assert!(Arc::ptr_eq(&snapshot, &fallback.unwrap()));
    assert_eq!(history(&f.app, cold, now).await.1, "unavailable");
    let (snapshot, status) = history(&f.app, ResourceRange::Hour, now + 60).await;
    assert_eq!(status, "unavailable");
    assert!(snapshot.is_none());
    rename("ALTER TABLE offline_rollups RENAME TO resource_rollups")
        .await
        .unwrap();

    // Even with the database healthy, concurrent callers reuse the failed attempt.
    for (range, status, has_snapshot) in [(warm, "stale", true), (cold, "unavailable", false)] {
        let (first, second) =
            tokio::join!(history(&f.app, range, now), history(&f.app, range, now));
        for (records, actual) in [first, second] {
            assert_eq!(actual, status);
            assert_eq!(records.is_some(), has_snapshot);
        }
        f.app
            .resource_cache
            .entries
            .lock()
            .await
            .get_mut(&range)
            .unwrap()
            .checked_at -= HISTORY_TTL;
        assert_eq!(history(&f.app, range, now).await.1, "available");
    }
}

#[tokio::test]
async fn session_load_counts_toward_active_sessions() {
    let inner = MemoryStore::default();
    let store = CountedStore(inner.clone());
    let mut record = tower_sessions::session::Record {
        id: tower_sessions::session::Id::default(),
        data: std::collections::HashMap::new(),
        expiry_date: time::Date::MAX.midnight().assume_utc(),
    };
    inner.create(&mut record).await.unwrap();
    // Other routers in this process also track sessions. Read only this fixture's ID.
    let tracked_expiry = || tracked_sessions().lock().get(&record.id).copied();
    assert_eq!(tracked_expiry(), None);
    assert!(store.load(&record.id).await.unwrap().is_some());
    assert_eq!(tracked_expiry(), Some(record.expiry_date));
    store.delete(&record.id).await.unwrap();
    assert_eq!(tracked_expiry(), None);
}

#[tokio::test]
async fn expired_sessions_are_evicted_atomically_and_renewed_sessions_survive() {
    let store = EvictingSessionStore::new();
    let now = time::OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(1_000_000);
    let mut expired = tower_sessions::session::Record {
        id: tower_sessions::session::Id::default(),
        data: std::collections::HashMap::new(),
        expiry_date: now - time::Duration::seconds(5),
    };
    let mut renewed = tower_sessions::session::Record {
        id: tower_sessions::session::Id::default(),
        data: std::collections::HashMap::new(),
        expiry_date: now - time::Duration::seconds(1),
    };
    let mut active = tower_sessions::session::Record {
        id: tower_sessions::session::Id::default(),
        data: std::collections::HashMap::new(),
        expiry_date: time::Date::MAX.midnight().assume_utc(),
    };
    store.create(&mut expired).await.unwrap();
    store.create(&mut renewed).await.unwrap();
    store.create(&mut active).await.unwrap();

    // Renewing an about-to-be-swept session via `save` updates the single
    // authoritative map so the sweep preserves it.
    renewed.expiry_date = now + time::Duration::seconds(600);
    store.save(&renewed).await.unwrap();

    let evicted = store.evict_expired_at(now);
    assert_eq!(evicted, 1, "only the expired session must be evicted");

    // Re-inserting with the evicted ID succeeds without collision because the
    // expired record was removed from the authoritative map.
    let original_id = expired.id;
    expired.expiry_date = now - time::Duration::seconds(1);
    store.create(&mut expired).await.unwrap();
    assert_eq!(
        expired.id, original_id,
        "evicted ID must no longer occupy the store"
    );

    // Loading an expired row atomically removes it from the map as well.
    assert!(store.load_at(&expired.id, now).is_none());
    let mut reused = tower_sessions::session::Record {
        id: original_id,
        data: std::collections::HashMap::new(),
        expiry_date: now + time::Duration::seconds(600),
    };
    store.create(&mut reused).await.unwrap();
    assert_eq!(reused.id, original_id);

    assert!(store.load_at(&renewed.id, now).is_some());
    assert!(store.load_at(&active.id, now).is_some());
    assert!(active_sessions() >= 1);
    store.delete(&reused.id).await.unwrap();
    store.delete(&renewed.id).await.unwrap();
    store.delete(&active.id).await.unwrap();
}

#[test]
fn request_latency_rounds_up_before_bucketing() {
    for bound in resources::LATENCY_BOUNDS_MS {
        let exact = Duration::from_millis(bound);
        assert_eq!(request_latency_ms(exact), bound);
        assert_eq!(
            request_latency_ms(exact + Duration::from_nanos(1)),
            bound + 1
        );
    }
}

#[tokio::test]
async fn request_counter_skips_probes_and_counts_errors() {
    let router = axum::Router::new()
        .route("/health", axum::routing::get(|| async { "ok" }))
        .route(
            "/missing",
            axum::routing::get(|| async { (StatusCode::NOT_FOUND, "gone") }),
        )
        .layer(axum::middleware::from_fn(count_request));
    let requests = resources::peek_counter("api_requests");
    let client_errors = resources::peek_counter("api_4xx");
    let bytes = resources::peek_counter("api_bytes_out");
    for uri in ["/health", "/missing"] {
        router
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri(uri)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
    }
    // Other tests in this binary also make requests; these only grow.
    assert!(resources::peek_counter("api_requests") > requests);
    assert!(resources::peek_counter("api_4xx") > client_errors);
    assert!(resources::peek_counter("api_bytes_out") >= bytes + 4);
}

#[tokio::test]
async fn http_request_span_records_matched_route_and_status_without_leaking_queries_or_probes() {
    use parking_lot::Mutex;
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use tracing::instrument::WithSubscriber as _;

    #[derive(Default)]
    struct FieldRecorder(BTreeMap<String, String>);
    impl tracing::field::Visit for FieldRecorder {
        fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
            self.0.insert(field.name().to_owned(), value.to_owned());
        }
        fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
            self.0.insert(field.name().to_owned(), value.to_string());
        }
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            self.0.insert(field.name().to_owned(), format!("{value:?}"));
        }
    }

    type CapturedSpans = Arc<Mutex<Vec<(String, BTreeMap<String, String>)>>>;

    #[derive(Clone, Default)]
    struct SpanCollector(CapturedSpans);
    impl<S> tracing_subscriber::Layer<S> for SpanCollector
    where
        S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
    {
        fn on_new_span(
            &self,
            attrs: &tracing::span::Attributes<'_>,
            id: &tracing::span::Id,
            ctx: tracing_subscriber::layer::Context<'_, S>,
        ) {
            let mut rec = FieldRecorder::default();
            attrs.record(&mut rec);
            if let Some(span) = ctx.span(id) {
                span.extensions_mut().insert(rec.0);
            }
        }
        fn on_record(
            &self,
            id: &tracing::span::Id,
            values: &tracing::span::Record<'_>,
            ctx: tracing_subscriber::layer::Context<'_, S>,
        ) {
            let mut rec = FieldRecorder::default();
            values.record(&mut rec);
            if let Some(span) = ctx.span(id) {
                let mut exts = span.extensions_mut();
                if let Some(fields) = exts.get_mut::<BTreeMap<String, String>>() {
                    fields.extend(rec.0);
                }
            }
        }
        fn on_close(&self, id: tracing::span::Id, ctx: tracing_subscriber::layer::Context<'_, S>) {
            if let Some(span) = ctx.span(&id) {
                let fields = span
                    .extensions()
                    .get::<BTreeMap<String, String>>()
                    .cloned()
                    .unwrap_or_default();
                self.0.lock().push((span.name().to_owned(), fields));
            }
        }
    }

    let fx = fixture();
    let router = crate::web::router(Arc::clone(&fx.app));

    let collector = SpanCollector::default();
    let dispatch = tracing::Dispatch::new(tracing_subscriber::layer::SubscriberExt::with(
        tracing_subscriber::Registry::default(),
        collector.clone(),
    ));

    for uri in [
        "/api/guilds/42/cases?code=oauth-secret-canary&state=csrf-canary",
        "/api/guilds/42/config",
        "/unmatched-secret-probe-canary",
    ] {
        router
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri(uri)
                    .body(Body::empty())
                    .unwrap(),
            )
            .with_subscriber(dispatch.clone())
            .await
            .unwrap();
    }

    let spans = collector.0.lock();
    let http_spans: Vec<_> = spans
        .iter()
        .filter(|(name, _)| name == "http.request")
        .collect();
    assert_eq!(http_spans.len(), 3);

    let matched = &http_spans[0].1;
    assert_eq!(matched.get("method").map(String::as_str), Some("GET"));
    assert_eq!(
        matched.get("route").map(String::as_str),
        Some("/api/guilds/{guild_id}/cases")
    );
    assert_eq!(matched.get("status").map(String::as_str), Some("401"));
    assert!(
        matched.values().all(|v| !v.contains("oauth-secret-canary")
            && !v.contains("csrf-canary")
            && !v.contains("/42/")),
        "matched request span leaked raw path or query: {matched:?}"
    );

    let config_http = &http_spans[1].1;
    assert_eq!(
        config_http.get("route").map(String::as_str),
        Some("/api/guilds/{guild_id}/config")
    );

    let (_, cases_span) = spans
        .iter()
        .find(|(name, _)| name == "api.cases.list")
        .expect("expected api.cases.list handler span");
    assert_eq!(
        cases_span.get("guild_id").map(String::as_str),
        Some("42"),
        "handler span must record extracted guild_id: {cases_span:?}"
    );

    let (_, auth_span) = spans
        .iter()
        .find(|(name, _)| name == "api.auth.guild_scope")
        .expect("expected api.auth.guild_scope span");
    assert_eq!(
        auth_span.get("guild_id").map(String::as_str),
        Some("42"),
        "auth span must record guild_id: {auth_span:?}"
    );

    let unmatched = &http_spans[2].1;
    assert_eq!(unmatched.get("method").map(String::as_str), Some("GET"));
    assert_eq!(unmatched.get("route"), None);
    assert_eq!(unmatched.get("status").map(String::as_str), Some("404"));
    assert!(
        unmatched
            .values()
            .all(|v| !v.contains("unmatched-secret-probe-canary")),
        "unmatched 404 span leaked raw probe path: {unmatched:?}"
    );
}
