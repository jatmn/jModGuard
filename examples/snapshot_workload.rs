//! Manual measurement of the scoped snapshot store. See docs/DATABASE-CAPACITY.md.
use jmodguard::db::guild_data::{
    GuildDataScope, GuildDataStore, GuildStoreOptions, SnapshotAttachment, SnapshotFields,
    SnapshotObservation, SnapshotOutcome,
};
use jmodguard::db::guild_stores::{StoreId, StorePolicy, assign_initial_placement, register_store};
use jmodguard::db::{Db, GuildEnrollment};

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    fn p(values: &mut [u128], percentile: usize) -> u128 {
        if values.is_empty() {
            return 0;
        }
        values.sort_unstable();
        values[(values.len() - 1) * percentile / 100]
    }
    fn rss_kib() -> Option<u64> {
        std::fs::read_to_string("/proc/self/status")
            .ok()?
            .lines()
            .find_map(|line| line.strip_prefix("VmRSS:"))?
            .split_whitespace()
            .next()?
            .parse()
            .ok()
    }
    fn cpu_ticks() -> Option<u64> {
        let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
        let (_, rest) = stat.rsplit_once(") ")?;
        let mut fields = rest.split_whitespace();
        let user: u64 = fields.nth(11)?.parse().ok()?;
        let system: u64 = fields.next()?.parse().ok()?;
        user.checked_add(system)
    }
    struct ReportMetrics<'a> {
        scope_label: &'a str,
        phase: &'a str,
        elapsed_ms: u128,
        attempted: usize,
        creates: usize,
        edits: usize,
        deletes: usize,
        refused: usize,
        unavailable: usize,
        pressure_evicted: usize,
        timings: &'a mut [u128],
        retention_ages_ms: &'a mut [u128],
        cleanup_rows: usize,
        rss_start: Option<u64>,
        cpu_start: Option<u64>,
    }

    async fn report(store: &GuildDataStore, metrics: ReportMetrics<'_>) -> anyhow::Result<()> {
        let ReportMetrics {
            scope_label,
            phase,
            elapsed_ms,
            attempted,
            creates,
            edits,
            deletes,
            refused,
            unavailable,
            pressure_evicted,
            timings,
            retention_ages_ms,
            cleanup_rows,
            rss_start,
            cpu_start,
        } = metrics;
        let measured_at = std::time::Instant::now();
        let usage = store.measure_usage(true).await?;
        let overview_ms = measured_at.elapsed().as_millis();
        eprintln!(
            "SNAPSHOT_MEASUREMENT {}",
            serde_json::json!({
                "scope": scope_label, "phase": phase,
                "elapsed_ms": elapsed_ms, "attempted_events": attempted,
                "accepted_creates": creates, "accepted_edits": edits, "available_deletes": deletes,
                "capacity_refused": refused, "unavailable": unavailable,
                "pressure_evicted_rows": pressure_evicted,
                "observed_events_per_sec": if elapsed_ms == 0 { 0.0 } else { attempted as f64 * 1000.0 / elapsed_ms as f64 },
                "event_path_latency_ms_p50": p(timings, 50) as f64 / 1000.0,
                "event_path_latency_ms_p95": p(timings, 95) as f64 / 1000.0,
                "event_path_latency_ms_p99": p(timings, 99) as f64 / 1000.0,
                "store_call_samples": timings.len(), "cleanup_rows": cleanup_rows,
                "deleted_message_age_ms_p50": p(retention_ages_ms, 50),
                "deleted_message_age_ms_p95": p(retention_ages_ms, 95),
                "deleted_message_age_samples": retention_ages_ms.len(),
                "allocated_bytes": usage.allocated_bytes, "snapshot_count": usage.snapshot_count,
                "snapshot_logical_bytes": usage.snapshot_logical_bytes,
                "page_count": usage.page_count, "page_size": usage.page_size,
                "freelist_count": usage.freelist_count, "reusable_bytes": usage.reusable_bytes,
                "snapshot_data_bytes": usage.categories.snapshot_data_bytes,
                "index_bytes": usage.categories.index_bytes,
                "detail_query_ms": overview_ms,
                "client_process_rss_kib": rss_kib(), "client_process_rss_start_kib": rss_start,
                "client_process_cpu_ticks": cpu_ticks(), "client_process_cpu_start_ticks": cpu_start,
            })
        );
        Ok(())
    }

    let seconds: usize = std::env::var("JMODGUARD_SNAPSHOT_MEASURE_SECONDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(60)
        .clamp(10, 120);
    let remote_url = std::env::var("JMODGUARD_SNAPSHOT_MEASURE_URL");
    let remote_token = std::env::var("JMODGUARD_SNAPSHOT_MEASURE_TOKEN");
    let (url, token, scope_label) = match (remote_url, remote_token) {
        (Ok(url), Ok(token)) => {
            let parsed = url::Url::parse(&url).expect("valid remote measurement URL");
            assert_eq!(
                parsed.scheme(),
                "http",
                "measurement remote must be loopback HTTP"
            );
            assert!(
                matches!(parsed.host_str(), Some("127.0.0.1" | "localhost" | "::1"))
                    && parsed.port().is_some(),
                "measurement remote must be a localhost container with an explicit port"
            );
            assert!(!token.is_empty(), "remote measurement token is required");
            (url, token, "localhost_hrana_storage_client")
        }
        (Err(_), Err(_)) => (String::new(), String::new(), "local_sqlite_storage_only"),
        _ => panic!("set both remote measurement URL and TOKEN, or neither"),
    };
    let directory = std::env::temp_dir().join(format!(
        "jmodguard_snapshot_{:032x}",
        rand::random::<u128>()
    ));
    std::fs::create_dir(&directory)?;
    struct Scratch(std::path::PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let scratch = Scratch(directory);
    let catalog = Db::open(&scratch.0.join("catalog.db"), 2)?;
    let registration = register_store(&catalog, StoreId::new(), StorePolicy::Shared).await?;
    let store = GuildDataStore::initialize(
        GuildStoreOptions {
            path: scratch.0.join("store.db"),
            url,
            token,
            pool_size: 2,
            read_only: false,
        },
        registration.clone(),
    )?;
    let placement = assign_initial_placement(&catalog, 10, registration.id().clone()).await?;
    store.bind_initial_placement(placement.clone()).await?;
    let scope = GuildDataScope::new(
        placement,
        GuildEnrollment {
            guild_id: 10,
            id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            joined_at_ns: 100,
        },
    )?;
    store.bind_initial_membership(scope.clone()).await?;

    let created_at_ms = chrono::Utc::now().timestamp_millis() - 60_000;
    let observation = |message_id, text: &str, edit_at_ms: Option<i64>| SnapshotObservation {
        channel_id: 20,
        message_id,
        created_at_ms,
        observed_at_ms: edit_at_ms.unwrap_or(created_at_ms + 1),
        edit_at_ms,
        coverage_epoch: 1,
        fields: SnapshotFields {
            content: Some(text.to_owned()),
            author_id: Some(30),
            ..Default::default()
        },
    };
    let mut live = std::collections::VecDeque::new();
    let mut next_id = 1_000_000i64;
    let mut last_event_ms = 0i64;
    let rss_start = rss_kib();
    let cpu_start = cpu_ticks();
    for rate in [10usize, 100] {
        let started = std::time::Instant::now();
        let pace_start = tokio::time::Instant::now();
        let mut timings = Vec::with_capacity(rate * seconds);
        let mut retention_ages_ms = Vec::new();
        let (mut creates, mut edits, mut deletes) = (0, 0, 0);
        let (mut refused, mut unavailable, mut pressure_evicted) = (0, 0, 0);
        for tick in 0..rate * seconds {
            let due = pace_start
                + std::time::Duration::from_nanos(
                    (tick as u64).saturating_mul(1_000_000_000 / rate as u64),
                );
            tokio::time::sleep_until(due).await;
            let event_ms = chrono::Utc::now().timestamp_millis().max(last_event_ms + 1);
            last_event_ms = event_ms;
            let op_started = std::time::Instant::now();
            if tick % 10 == 0
                && let Some(id) = live.pop_front()
            {
                let taken = store
                    .take_snapshot_at_epoch(scope.clone(), 20, id, event_ms, 1)
                    .await?;
                if let Some(row) = taken {
                    retention_ages_ms.push((event_ms - row.created_at_ms).max(0) as u128);
                    deletes += 1;
                } else {
                    unavailable += 1;
                }
            } else if tick % 5 == 0
                && let Some(&id) = live.back()
            {
                let edit = observation(id, "edited synthetic text", Some(event_ms));
                match store
                    .apply_snapshot_edit(scope.clone(), edit)
                    .await?
                    .outcome
                {
                    SnapshotOutcome::Stored => edits += 1,
                    SnapshotOutcome::CapacityRefused => {
                        refused += 1;
                        pressure_evicted += store.evict_snapshots(100, event_ms).await?;
                    }
                    SnapshotOutcome::Missing | SnapshotOutcome::Expired => unavailable += 1,
                    other => panic!("unexpected edit outcome: {other:?}"),
                }
            } else {
                let id = next_id;
                next_id += 1;
                let mut item = observation(id, "synthetic text", None);
                item.observed_at_ms = event_ms;
                match store.observe_snapshot(scope.clone(), item).await? {
                    SnapshotOutcome::Stored => {
                        live.push_back(id);
                        creates += 1;
                    }
                    SnapshotOutcome::CapacityRefused => {
                        refused += 1;
                        pressure_evicted += store.evict_snapshots(100, event_ms).await?;
                    }
                    other => panic!("unexpected create outcome: {other:?}"),
                }
            }
            timings.push(op_started.elapsed().as_micros());
        }
        let elapsed_ms = started.elapsed().as_millis();
        report(
            &store,
            ReportMetrics {
                scope_label,
                phase: &format!("paced_{rate}_events_per_sec"),
                elapsed_ms,
                attempted: rate * seconds,
                creates,
                edits,
                deletes,
                refused,
                unavailable,
                pressure_evicted,
                timings: &mut timings,
                retention_ages_ms: &mut retention_ages_ms,
                cleanup_rows: 0,
                rss_start,
                cpu_start,
            },
        )
        .await?;
    }

    // Large records use the same 32 KiB text limit and bounded attachment metadata.
    let large = "🦀".repeat(8192);
    let burst_start = std::time::Instant::now();
    let mut burst_timings = Vec::new();
    let mut no_retention_ages = Vec::new();
    let (mut burst_accepted, mut burst_refused, mut burst_evicted) = (0, 0, 0);
    for _ in 0..64 {
        let id = next_id;
        next_id += 1;
        let mut item = observation(id, &large, None);
        let event_ms = chrono::Utc::now().timestamp_millis().max(last_event_ms + 1);
        last_event_ms = event_ms;
        item.observed_at_ms = event_ms;
        item.fields.attachments = Some(
            (0..8)
                .map(|index| SnapshotAttachment {
                    description: None,
                    id: index + 1,
                    filename: format!("synthetic-{index}.bin"),
                    size: 1,
                    content_type: Some("application/octet-stream".into()),
                    url: format!("https://example.invalid/{index}/{}", "x".repeat(900)),
                })
                .collect(),
        );
        let op_started = std::time::Instant::now();
        match store.observe_snapshot(scope.clone(), item).await? {
            SnapshotOutcome::Stored => {
                live.push_back(id);
                burst_accepted += 1;
            }
            SnapshotOutcome::CapacityRefused => {
                burst_refused += 1;
                burst_evicted += store.evict_snapshots(100, event_ms).await?;
            }
            other => panic!("unexpected burst outcome: {other:?}"),
        }
        burst_timings.push(op_started.elapsed().as_micros());
    }
    report(
        &store,
        ReportMetrics {
            scope_label,
            phase: "large_record_burst",
            elapsed_ms: burst_start.elapsed().as_millis(),
            attempted: 64,
            creates: burst_accepted,
            edits: 0,
            deletes: 0,
            refused: burst_refused,
            unavailable: 0,
            pressure_evicted: burst_evicted,
            timings: &mut burst_timings,
            retention_ages_ms: &mut no_retention_ages,
            cleanup_rows: 0,
            rss_start,
            cpu_start,
        },
    )
    .await?;

    // Repeated oldest-first eviction followed by replacement observes page reuse.
    let reuse_start = std::time::Instant::now();
    let mut reuse_timings = Vec::new();
    let (mut evicted, mut reuse_accepted, mut reuse_refused, mut reuse_pressure_evicted) =
        (0, 0, 0, 0);
    for _ in 0..10 {
        let op_started = std::time::Instant::now();
        let event_ms = chrono::Utc::now().timestamp_millis().max(last_event_ms + 1);
        last_event_ms = event_ms;
        let n = store.evict_snapshots(100, event_ms).await?;
        reuse_timings.push(op_started.elapsed().as_micros());
        assert!(n <= 100);
        evicted += n;
        for _ in 0..n {
            let id = next_id;
            next_id += 1;
            let op_started = std::time::Instant::now();
            let mut item = observation(id, "replacement synthetic text", None);
            let event_ms = chrono::Utc::now().timestamp_millis().max(last_event_ms + 1);
            last_event_ms = event_ms;
            item.observed_at_ms = event_ms;
            match store.observe_snapshot(scope.clone(), item).await? {
                SnapshotOutcome::Stored => reuse_accepted += 1,
                SnapshotOutcome::CapacityRefused => {
                    reuse_refused += 1;
                    reuse_pressure_evicted += store.evict_snapshots(100, event_ms).await?;
                }
                other => panic!("unexpected replacement outcome: {other:?}"),
            }
            reuse_timings.push(op_started.elapsed().as_micros());
        }
    }
    report(
        &store,
        ReportMetrics {
            scope_label,
            phase: "evict_and_reuse_10x100",
            elapsed_ms: reuse_start.elapsed().as_millis(),
            attempted: evicted * 2,
            creates: reuse_accepted,
            edits: 0,
            deletes: evicted,
            refused: reuse_refused,
            unavailable: 0,
            pressure_evicted: reuse_pressure_evicted,
            timings: &mut reuse_timings,
            retention_ages_ms: &mut no_retention_ages,
            cleanup_rows: evicted,
            rss_start,
            cpu_start,
        },
    )
    .await?;

    // Fast-forward the cleanup API clock across original-creation + 24 hours.
    // Writes still consult actual wall time; this is cleanup-clock simulation only.
    let expiry_start = std::time::Instant::now();
    let mut expiry_timings = Vec::new();
    let mut expired = 0;
    for _ in 0..200 {
        let op_started = std::time::Instant::now();
        let n = store
            .expire_snapshots(100, created_at_ms + 86_400_001)
            .await?;
        expiry_timings.push(op_started.elapsed().as_micros());
        expired += n;
        if n == 0 {
            break;
        }
    }
    let remaining = store.measure_usage(true).await?.snapshot_count;
    assert_eq!(
        remaining,
        Some(0),
        "bounded cleanup should catch up in fixture"
    );
    report(
        &store,
        ReportMetrics {
            scope_label,
            phase: "expiry_clock_plus_24h",
            elapsed_ms: expiry_start.elapsed().as_millis(),
            attempted: 0,
            creates: 0,
            edits: 0,
            deletes: 0,
            refused: 0,
            unavailable: 0,
            pressure_evicted: 0,
            timings: &mut expiry_timings,
            retention_ages_ms: &mut no_retention_ages,
            cleanup_rows: expired,
            rss_start,
            cpu_start,
        },
    )
    .await?;
    Ok(())
}
