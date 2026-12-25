use super::*;
use crate::db::Db;

struct Fixture {
    db: Db,
    path: std::path::PathBuf,
}

impl Fixture {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "jmodguard_resources_{label}_{:032x}.db",
            rand::random::<u128>()
        ));
        Self {
            db: Db::open(&path, 2).unwrap(),
            path,
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", self.path.display()));
        }
        crate::tenant::remove_sidecars(&self.path);
    }
}

const HOUR: i64 = 1_800_000_000 - 1_800_000_000 % HOUR_SECS;

fn minute(start_secs: i64, cpu: u32, requests: u64) -> Rollup {
    let mut rollup = Rollup::empty(start_secs, MINUTE_SECS);
    rollup.cpu_avg_tenths = Some(cpu);
    rollup.cpu_max_tenths = Some(cpu);
    rollup.data.cpu_samples = 12;
    rollup.data.minutes = 1;
    rollup.data.starts = vec![1_000];
    rollup.data.counters.insert("api_requests".into(), requests);
    rollup
}

#[tokio::test]
async fn an_ended_hour_ranks_labels_on_all_its_minutes() {
    let f = Fixture::new("hour_rank");
    let with_paths = |start: i64, paths: Vec<(String, u64)>| {
        let mut rollup = minute(start, 100, 1);
        rollup
            .data
            .labelled
            .insert("db_primary_paths".into(), paths.into_iter().collect());
        rollup
    };
    let quiet = |n: u64| (0..23).map(move |i| (format!("quiet{i:02}"), n));
    let burst = |n: u64| (0..23).map(move |i| (format!("burst{i:02}"), n));
    // A steady path is kept by name in every minute. One minute of bursts
    // displaces it from the open hour, and each later minute alone cannot
    // beat the hour-to-date totals it then competes with.
    for process in [ResourceProcess::Bot, ResourceProcess::Api] {
        let mut minutes = vec![(
            process,
            with_paths(HOUR, quiet(50).chain([("steady".into(), 20)]).collect()),
        )];
        minutes.push((
            process,
            with_paths(
                HOUR + 60,
                burst(100).chain([("steady".into(), 20)]).collect(),
            ),
        ));
        for m in 2..60 {
            minutes.push((
                process,
                with_paths(HOUR + m * 60, vec![("steady".into(), 20)]),
            ));
        }
        record_resource_rollups(&f.db, minutes, None, HOUR + HOUR_SECS - 1)
            .await
            .unwrap();
    }
    let open = resource_records(&f.db, HOUR_SECS, HOUR, HOUR + HOUR_SECS)
        .await
        .unwrap();
    for hour in [&open.bot[0], &open.api[0]] {
        assert!(
            !hour.data.labelled["db_primary_paths"].contains_key("steady"),
            "the open hour trims as it goes"
        );
    }

    // The bot's next hour starts at once; the API's only after a gap longer
    // than minute retention. That write ranks the hour before it prunes the
    // hour's minutes.
    let resumed = HOUR + HOUR_SECS + RESOURCE_MINUTE_RETENTION_SECS + 2 * HOUR_SECS;
    for (process, start) in [
        (ResourceProcess::Bot, HOUR + HOUR_SECS),
        (ResourceProcess::Api, resumed),
    ] {
        record_resource_rollups(
            &f.db,
            vec![(process, minute(start, 100, 1))],
            None,
            start + 60,
        )
        .await
        .unwrap();
    }
    let minutes = resource_records(&f.db, MINUTE_SECS, HOUR, HOUR + HOUR_SECS)
        .await
        .unwrap();
    assert!(
        minutes.api.is_empty(),
        "the gap write pruned the old minutes"
    );
    let hours = resource_records(&f.db, HOUR_SECS, HOUR, HOUR + HOUR_SECS)
        .await
        .unwrap();
    for hour in [&hours.bot[0], &hours.api[0]] {
        let paths = &hour.data.labelled["db_primary_paths"];
        assert_eq!(paths["steady"], 20 * 60);
        assert_eq!(paths.len(), crate::resources::MAX_LABELS + 1);
        assert_eq!(paths["other"], 23 * 50, "the quietest paths fall to other");
        assert_eq!(paths.values().sum::<u64>(), 20 * 60 + 23 * 100 + 23 * 50);
        assert_eq!(hour.data.minutes, 60);
        assert_eq!(hour.data.counters["api_requests"], 60);
    }
}
