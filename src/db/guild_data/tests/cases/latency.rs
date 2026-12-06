use super::*;

#[tokio::test]
#[ignore = "local case history latency benchmark"]
async fn current_thread() {
    measure_case_page_latency().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "local case history latency benchmark"]
async fn multi_thread() {
    measure_case_page_latency().await;
}

async fn measure_case_page_latency() {
    let total: i64 = std::env::var("CASE_BENCH_ROWS")
        .unwrap_or_else(|_| "24000".into())
        .parse()
        .unwrap();
    assert!(total >= 8 * 41 && total % 8 == 0);
    let f = Fixture::new();
    let reg = f.registration(StoreId::new(), StorePolicy::Shared).await;
    let store = GuildDataStore::initialize(f.options(), reg.clone()).unwrap();
    let scope = scope(&f, &store, &reg, 10).await;
    let raw = Connection::open(&f.store_path).unwrap();
    raw.execute_bounded(
        "WITH RECURSIVE seq(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM seq WHERE n<?3)
         INSERT INTO guild_cases(guild_id,enrollment_id,case_id,source_key,payload,deleted)
         SELECT 10,?1,printf('%032x',n),'discord:'||n,
                json_set(?2,'$.subject_id',CAST(1+n%(?3/8) AS TEXT),
                            '$.source.discord_audit.entry_id',CAST(n AS TEXT),'$.occurred_at_ms',1000+n),0 FROM seq",
        params![scope.enrollment.id.as_str(), serde_json::to_string(&data(1)).unwrap(), total], 400_000_000
    ).unwrap();
    for subject in [Some(41), None] {
        let expected: Vec<_> = if subject.is_some() {
            (0..8).rev().map(|i| 40 + i * (total / 8)).collect()
        } else {
            (total - 24..=total).rev().collect()
        };
        let expected: Vec<_> = expected.iter().map(|id| format!("{id:032x}")).collect();
        let mut samples = Vec::new();
        for run in 0..26 {
            let start = std::time::Instant::now();
            let page = store
                .list_cases(
                    scope.clone(),
                    CaseListQuery {
                        filter: CaseFilter {
                            subject_id: subject,
                            ..Default::default()
                        },
                        sort: CaseSort::Date,
                        descending: true,
                        after: None,
                        search: None,
                        from_ms: None,
                        until_ms: None,
                        include_total: false,
                    },
                    25,
                    CaseLimits::default(),
                )
                .await
                .unwrap();
            let us = start.elapsed().as_secs_f64() * 1e6;
            let ids: Vec<_> = page.entries.iter().map(|(id, _)| id.as_str()).collect();
            assert_eq!(ids, expected);
            assert_eq!(page.next.is_some(), subject.is_none());
            assert_eq!(page.total, None);
            if run > 0 {
                samples.push(us);
            }
        }
        samples.sort_by(f64::total_cmp);
        println!(
            "rows={total} subject={subject:?} median_us={} p95_us={}",
            samples[12], samples[23]
        );
    }
}
