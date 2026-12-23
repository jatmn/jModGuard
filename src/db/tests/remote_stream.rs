//! Loopback Hrana checks for the pooled remote connection lifecycle.
//! Requests traverse libSQL's actual HTTP client and cursor implementation.

use super::super::*;
use crate::db_compat::ManualClock;
use hyper::service::{make_service_fn, service_fn};
use hyper::{Body, Request, Response, Server, StatusCode};
use serde_json::{Value as Json, json};
use std::collections::HashSet;
use std::convert::Infallible;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tokio::sync::Notify;

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReadRoute {
    Primary,
    ReplicaRoutable,
}

#[derive(Default)]
struct HranaState {
    next_baton: usize,
    latest_baton: Option<String>,
    expired: HashSet<String>,
    expire_next_cursor: bool,
    expired_requests: usize,
    fail_next_commit: bool,
    drop_next_commit_response: bool,
    fail_next_cas: bool,
    fail_next_meta_probe: bool,
    reset_next_request: bool,
    fail_next_request: Option<&'static str>,
    /// Rejects the next pipeline request that carries a multi-step batch.
    reject_next_multi_step_batch: Option<&'static str>,
    /// Fails step 0 of the next multi-step batch with `(code, message)`; the
    /// flag also ends the transaction, as SQLite does after some errors.
    fail_next_batch_step: Option<(&'static str, &'static str, bool)>,
    fail_next_status: Option<StatusCode>,
    commit_timeouts: usize,
    rollback_requests: usize,
    in_transaction: bool,
    begin_sql: Vec<String>,
    next_cursor_error: Option<(&'static str, &'static str)>,
    timeout_cursor_sql: Option<&'static str>,
    hang_next_commit: bool,
    hang_next_statement: bool,
    hang_next_begin: bool,
    stall_reads: &'static [ReadRoute],
    stall_clock: Option<(Arc<ManualClock>, DbRuntime, usize, usize)>,
    stall_handshake_failed: bool,
    stall_abort: Arc<Notify>,
    read_begins: usize,
    begin_released: bool,
    begin_release: Arc<Notify>,
    skip_immediate_lock: bool,
    hang_rollback: bool,
    write_locked: bool,
    closes: usize,
    commit_hung: bool,
    statement_hung: bool,
    blocked_lease_requests: usize,
    begin_hung: bool,
    rollback_started: bool,
    progress: Arc<Notify>,
    // Optional real SQLite backing for configuration transaction/transport tests.
    backing: Option<(DbRuntime, libsql::Connection)>,
    provider: Option<Arc<ProviderModel>>,
    before_next_receipt: Option<Box<dyn FnOnce() + Send>>,
    client_delays: Option<ClientDelays>,
    requests: usize,
    statements: Vec<String>,
}

struct ClientDelays {
    clock: Arc<crate::db_compat::ManualClock>,
    requests: Vec<(&'static str, Duration)>,
}

// A scaled provider: one core writer, per-request latency, and an interactive
// transaction lifetime. The actual statements still execute on real SQLite.
struct ProviderModel {
    writer: Arc<tokio::sync::Semaphore>,
    transactions:
        Mutex<std::collections::HashMap<String, (tokio::sync::OwnedSemaphorePermit, Duration)>>,
    timed_out: Mutex<HashSet<String>>,
    delay: Duration,
    limit: Duration,
    clock: ProviderClock,
    timeouts: AtomicUsize,
    committed_durations: Mutex<Vec<Duration>>,
    stall_select_cursor: AtomicBool,
}

enum ProviderClock {
    Wall(std::time::Instant),
    Modeled(Arc<Mutex<Duration>>),
    Manual(Arc<ManualClock>),
}

impl ProviderModel {
    fn new(delay: Duration, limit: Duration) -> Arc<Self> {
        Self::with_clock(delay, limit, ProviderClock::Wall(std::time::Instant::now()))
    }

    fn with_clock(delay: Duration, limit: Duration, clock: ProviderClock) -> Arc<Self> {
        Arc::new(Self {
            writer: Arc::new(tokio::sync::Semaphore::new(1)),
            transactions: Mutex::new(std::collections::HashMap::new()),
            timed_out: Mutex::new(HashSet::new()),
            delay,
            limit,
            clock,
            timeouts: AtomicUsize::new(0),
            committed_durations: Mutex::new(Vec::new()),
            stall_select_cursor: AtomicBool::new(false),
        })
    }

    fn now(&self) -> Duration {
        match &self.clock {
            ProviderClock::Wall(started) => started.elapsed(),
            ProviderClock::Manual(clock) => clock.elapsed(),
            ProviderClock::Modeled(elapsed) => *elapsed.lock(),
        }
    }

    async fn charge_request_latency(&self) {
        match &self.clock {
            ProviderClock::Wall(_) => tokio::time::sleep(self.delay).await,
            ProviderClock::Manual(clock) => clock.advance(self.delay),
            ProviderClock::Modeled(elapsed) => *elapsed.lock() += self.delay,
        }
    }
}

fn next_baton(state: &mut HranaState, prefix: &str, supplied: Option<&str>) -> String {
    match supplied {
        Some(baton) => baton.to_owned(),
        None => {
            state.next_baton += 1;
            format!("{prefix}-baton-{}", state.next_baton)
        }
    }
}

fn ok_result() -> Json {
    json!({"cols": [], "rows": [], "affected_row_count": 0, "last_insert_rowid": null})
}

fn describe_resp() -> Json {
    json!({
        "type": "describe",
        "result": {
            "params": [],
            "cols": [{"name": "value", "decltype": "INTEGER"}],
            "is_explain": false,
            "is_readonly": true
        }
    })
}

fn batch_resp(results: Vec<Json>, errors: Vec<Json>) -> Json {
    json!({"type": "batch", "result": {"step_results": results, "step_errors": errors}})
}

fn batch_err(code: &str, message: &str) -> Json {
    batch_resp(
        vec![Json::Null],
        vec![json!({"message": message, "code": code})],
    )
}

fn stream_expired_resp() -> Response<Body> {
    body(
        StatusCode::BAD_REQUEST,
        json!({"message": "The stream has expired due to inactivity", "code": "STREAM_EXPIRED"})
            .to_string(),
    )
}

fn aborted_commit_resp() -> Response<Body> {
    let (sender, response) = Body::channel();
    sender.abort();
    body(StatusCode::OK, response)
}

fn cursor_resp(baton: &str, results: &[Json], errors: &[Json]) -> Response<Body> {
    let mut lines = vec![json!({"baton": baton}).to_string()];
    for (index, result) in results.iter().enumerate() {
        if !errors[index].is_null() {
            lines.push(
                json!({"type": "step_error", "step": index, "error": errors[index]}).to_string(),
            );
        } else if !result.is_null() {
            lines.push(
                json!({"type": "step_begin", "step": index, "cols": result["cols"]}).to_string(),
            );
            for row in result["rows"].as_array().unwrap() {
                lines.push(json!({"type": "row", "row": row}).to_string());
            }
            lines.push(json!({"type": "step_end", "step": index, "affected_row_count": result["affected_row_count"]}).to_string());
        }
    }
    body(StatusCode::OK, format!("{}\n", lines.join("\n")))
}

fn rollback_backing(state: &mut HranaState) {
    if let Some((runtime, conn)) = &state.backing {
        runtime.block_on(conn.execute("ROLLBACK", ())).unwrap();
    }
    state.in_transaction = false;
    state.write_locked = false;
}

fn open_backing(path: &Path) -> (DbRuntime, libsql::Connection) {
    let runtime = DbRuntime::new().unwrap();
    let backing = runtime
        .block_on(libsql::Builder::new_local(path).build())
        .unwrap()
        .connect()
        .unwrap();
    (runtime, backing)
}

fn execute_steps(
    steps: &[Json],
    state: &mut HranaState,
    strict_cond: bool,
) -> (Vec<Json>, Vec<Json>) {
    let (mut results, mut errors) = (Vec::<Json>::new(), Vec::new());
    for (index, step) in steps.iter().enumerate() {
        let runs = match step["condition"]["type"].as_str() {
            None => true,
            Some("ok") => {
                let prev = usize::try_from(step["condition"]["step"].as_u64().unwrap()).unwrap();
                if strict_cond {
                    assert!(index > 0 && prev == index - 1);
                }
                !results[prev].is_null()
            }
            Some(other) => panic!("unsupported batch condition: {other}"),
        };
        if !runs {
            results.push(Json::Null);
            errors.push(Json::Null);
            continue;
        }
        if state.backing.is_none() {
            results.push(ok_result());
            errors.push(Json::Null);
            continue;
        }
        let single = json!({"batch": {"steps": [step]}});
        match try_backed_statement_result(&single, state) {
            Ok(result) => {
                results.push(result);
                errors.push(Json::Null);
            }
            Err(error) => {
                let code = if strict_cond
                    && matches!(&error, libsql::Error::SqliteFailure(c, _) if c & 0xff == 5)
                {
                    "SQLITE_BUSY"
                } else {
                    "SQLITE_ERROR"
                };
                results.push(Json::Null);
                errors.push(json!({"message": error.to_string(), "code": code}));
            }
        }
    }
    (results, errors)
}

async fn provider_response(
    path: &str,
    input: &Json,
    state: &Arc<Mutex<HranaState>>,
    model: &ProviderModel,
) -> Response<Body> {
    let baton = {
        let mut state = state.lock();
        state.requests += 1;
        next_baton(&mut state, "provider", input["baton"].as_str())
    };
    let requests = if path == "/v3/pipeline" {
        input["requests"].as_array().unwrap().clone()
    } else {
        vec![input.clone()]
    };
    let first_sql = requests.first().map(statement_sql).unwrap_or_default();
    if let Some(delays) = &mut state.lock().client_delays {
        let sql = requests[0]["sql"]
            .as_str()
            .unwrap_or(&first_sql)
            .to_ascii_uppercase();
        if let Some(index) = delays.requests.iter().position(|(p, _)| sql.starts_with(p)) {
            let (_, delay) = delays.requests.remove(index);
            delays.clock.advance(delay);
            if let ProviderClock::Modeled(elapsed) = &model.clock {
                *elapsed.lock() += delay;
            }
        }
    }
    if first_sql.starts_with("INSERT INTO MUTATION_RECEIPTS") {
        let write = state.lock().before_next_receipt.take();
        if let Some(write) = write {
            tokio::task::spawn_blocking(write).await.unwrap();
        }
    }
    {
        if model.transactions.lock().contains_key(&baton)
            && path == "/v3/cursor"
            && first_sql.trim_end_matches(';') == "SELECT 1"
            && model.stall_select_cursor.swap(false, Ordering::SeqCst)
        {
            {
                let mut guard = state.lock();
                guard.statement_hung = true;
                guard.progress.notify_waiters();
            }
            std::future::pending::<()>().await;
        }
    }
    model.charge_request_latency().await;
    let mut responses = Vec::new();
    let mut closed = false;
    for request in &requests {
        let sql = statement_sql(request);
        if request["type"] == "close" {
            let owned = model.transactions.lock().remove(&baton);
            if owned.is_some() {
                rollback_backing(&mut state.lock());
            }
            drop(owned);
            closed = true;
            responses.push(json!({"type": "ok", "response": {"type": "close"}}));
            continue;
        }
        if request["type"] == "describe" {
            responses.push(json!({"type": "ok", "response": describe_resp()}));
            continue;
        }
        if sql.is_empty() {
            let owns = model.transactions.lock().contains_key(&baton);
            responses.push(
                json!({"type": "ok", "response": {"type": "get_autocommit", "is_autocommit": !owns}}),
            );
            continue;
        }
        let expired = model
            .transactions
            .lock()
            .get(&baton)
            .is_some_and(|(_, start)| model.now() - *start > model.limit);
        if expired {
            let owned = model.transactions.lock().remove(&baton);
            rollback_backing(&mut state.lock());
            model.timed_out.lock().insert(baton.clone());
            model.timeouts.fetch_add(1, Ordering::SeqCst);
            drop(owned);
        }
        if model.timed_out.lock().contains(&baton) {
            let err = json!({"message": "Transaction timed out", "code": "TRANSACTION_TIMEOUT"});
            if path == "/v3/cursor" {
                return cursor_resp(&baton, &[Json::Null], &[err]);
            }
            responses
                .push(json!({"type": "ok", "response": batch_resp(vec![Json::Null], vec![err])}));
            continue;
        }
        let owns = model.transactions.lock().contains_key(&baton);
        // Autocommit statements hold the writer for just their execution. BEGIN
        // retains it on that stream; a competing writer waits for the permit.
        let permit = if owns {
            None
        } else {
            let mut waiting = std::pin::pin!(Arc::clone(&model.writer).acquire_owned());
            let permit = tokio::select! {
                biased;
                permit = &mut waiting => permit,
                () = std::future::ready(()), if sql.starts_with("UPDATE META") && sql.contains("'ACTIVE_BOT_LEASE'") => {
                    {
                        let mut guard = state.lock();
                        guard.blocked_lease_requests += 1;
                        guard.progress.notify_waiters();
                    }
                    waiting.await
                }
            };
            Some(permit.unwrap())
        };
        let (results, errors) = {
            let mut state = state.lock();
            state.in_transaction = owns;
            state.write_locked = owns;
            let single = vec![request.clone()];
            let steps = request["batch"]["steps"].as_array().unwrap_or(&single);
            execute_steps(steps, &mut state, true)
        };
        if sql.starts_with("BEGIN") && !results[0].is_null() {
            state.lock().begin_sql.push(sql.clone());
            model
                .transactions
                .lock()
                .insert(baton.clone(), (permit.unwrap(), model.now()));
        } else if (sql.starts_with("COMMIT") || sql.starts_with("ROLLBACK"))
            && !results[0].is_null()
        {
            let owned = model.transactions.lock().remove(&baton);
            if sql.starts_with("COMMIT") {
                let (_, start) = owned.as_ref().expect("COMMIT must own a transaction");
                model.committed_durations.lock().push(model.now() - *start);
                if std::mem::take(&mut state.lock().drop_next_commit_response) {
                    return aborted_commit_resp();
                }
            }
        }
        if path == "/v3/cursor" {
            return cursor_resp(&baton, &results, &errors);
        }
        responses.push(json!({"type": "ok", "response": batch_resp(results, errors)}));
    }
    body(
        StatusCode::OK,
        json!({"baton": if closed { None } else { Some(baton) }, "results": responses}).to_string(),
    )
}

pub(in crate::db) struct HranaFixture {
    address: std::net::SocketAddr,
    state: Arc<Mutex<HranaState>>,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
}

impl HranaFixture {
    pub(in crate::db) fn url(&self) -> String {
        format!("http://{}", self.address)
    }

    async fn start() -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let state = Arc::new(Mutex::new(HranaState::default()));
        let service_state = Arc::clone(&state);
        let make_service = make_service_fn(move |_| {
            let state = Arc::clone(&service_state);
            async move {
                Ok::<_, Infallible>(service_fn(move |request| {
                    let state = Arc::clone(&state);
                    async move {
                        if std::mem::take(&mut state.lock().reset_next_request) {
                            Err(std::io::Error::new(
                                std::io::ErrorKind::ConnectionReset,
                                "connection reset",
                            ))
                        } else {
                            Ok::<_, std::io::Error>(respond(request, state).await)
                        }
                    }
                }))
            }
        });
        let (shutdown, receive) = tokio::sync::oneshot::channel();
        let server = Server::from_tcp(listener)
            .unwrap()
            .serve(make_service)
            .with_graceful_shutdown(async move {
                let _ = receive.await;
            });
        tokio::spawn(async move { server.await.unwrap() });
        Self {
            address,
            state,
            shutdown: Some(shutdown),
        }
    }

    pub(in crate::db) async fn delayed_database(
        path: &std::path::Path,
        delay: Duration,
        limit: Duration,
    ) -> (Self, Db) {
        Self::backed_database(path, Some(ProviderModel::new(delay, limit)), None).await
    }

    /// Account for each Hrana round trip without charging host scheduling to
    /// the provider lifetime. Paired databases can share one elapsed clock.
    pub(in crate::db) async fn modeled_latency_database(
        path: &std::path::Path,
        delay: Duration,
        limit: Duration,
        elapsed: Arc<Mutex<Duration>>,
    ) -> (Self, Db) {
        Self::backed_database(
            path,
            Some(ProviderModel::with_clock(
                delay,
                limit,
                ProviderClock::Modeled(elapsed),
            )),
            None,
        )
        .await
    }

    pub(in crate::db) async fn sqlite_backed_database(path: &std::path::Path) -> (Self, Db) {
        Self::backed_database(path, None, None).await
    }

    async fn backed_database(
        path: &std::path::Path,
        provider: Option<Arc<ProviderModel>>,
        timeout: Option<Duration>,
    ) -> (Self, Db) {
        let fixture = Self::start().await;
        {
            let mut state = fixture.state.lock();
            state.backing = Some(open_backing(path));
            state.provider = provider;
        }
        let db = match timeout {
            Some(timeout) => fixture.db_with_operation_timeout(timeout),
            None => fixture.db(),
        };
        (fixture, db)
    }

    pub(in crate::db) fn assert_committed_within_lifetime(&self, expected: usize) {
        let state = self.state.lock();
        let model = state.provider.as_ref().unwrap();
        assert_eq!(model.timeouts.load(Ordering::SeqCst), 0);
        assert!(model.transactions.lock().is_empty());
        let durations = model.committed_durations.lock();
        assert_eq!(durations.len(), expected);
        for duration in durations.iter() {
            assert!(
                *duration >= model.delay,
                "latency must actually be injected"
            );
            assert!(*duration < model.limit, "transaction took {duration:?}");
        }
    }

    fn db(&self) -> Db {
        self.db_with_operation_timeout(Duration::from_secs(3))
    }

    pub(in crate::db) fn delay_client_requests(
        &self,
        db: &Db,
        requests: Vec<(&'static str, Duration)>,
    ) -> Arc<crate::db_compat::ManualClock> {
        let clock = install_clock(db);
        self.state.lock().client_delays = Some(ClientDelays {
            clock: Arc::clone(&clock),
            requests,
        });
        clock
    }

    pub(in crate::db) fn assert_client_delays_used(&self) {
        let guard = self.state.lock();
        let pending = &guard.client_delays.as_ref().unwrap().requests;
        assert!(pending.is_empty(), "unused client delays: {pending:?}");
    }

    pub(in crate::db) fn before_next_receipt(&self, write: impl FnOnce() + Send + 'static) {
        self.state.lock().before_next_receipt = Some(Box::new(write));
    }

    pub(in crate::db) fn drop_next_commit_response(&self) {
        self.state.lock().drop_next_commit_response = true;
    }

    pub(in crate::db) fn db_with_operation_timeout(&self, timeout: Duration) -> Db {
        let runtime = DbRuntime::with_operation_timeout(Some(timeout)).unwrap();
        let lease_runtime =
            DbRuntime::with_operation_timeout(Some(crate::db_compat::INTERACTIVE_READ_BUDGET))
                .unwrap();
        let database = Arc::new(
            runtime
                .block_on_database(
                    "connect",
                    libsql::Builder::new_remote(self.url(), "test".into())
                        .connector(crate::remote_https::https_connector())
                        .build(),
                )
                .unwrap(),
        );
        let connections = (0..2)
            .map(|_| Connection::from_database(Arc::clone(&database), runtime.clone()).unwrap())
            .collect();
        let lease_state = Arc::new(Mutex::new(crate::db::ActiveLease {
            owner: None,
            generation: None,
        }));
        let launcher_fence = Arc::new(Mutex::new(None));
        Db {
            path: PathBuf::new(),
            remote: true,
            read_only: false,
            _database: Arc::clone(&database),
            runtime: runtime.clone(),
            lease_runtime: Some(lease_runtime.clone()),
            bootstrap_work: crate::db::BootstrapWork::Complete,
            connections: Arc::new(ConnectionPool {
                idle: Mutex::new(connections),
                database: Arc::clone(&database),
                runtime: runtime.clone(),
                remote: true,
                read_only: false,
                busy_timeout_ms: 5_000,
                lease_state: Arc::clone(&lease_state),
                generation_source: Mutex::new(None),
                launcher_fence: Arc::clone(&launcher_fence),
                commit_lease_probe: Arc::new(Mutex::new(None)),
                guild_store: false,
                outage: PrimaryOutageGate::default(),
            }),
            lease_connection: Arc::new(Mutex::new(Some(
                Connection::from_database(Arc::clone(&database), lease_runtime).unwrap(),
            ))),
            permits: Arc::new(tokio::sync::Semaphore::new(2)),
            permit_timeout: Some(Duration::from_secs(3)),
            required_config_version: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            config_write_generation: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            config_floor_lock: Arc::new(parking_lot::Mutex::new(())),
            settings_write_lock: Arc::new(tokio::sync::Mutex::new(())),
            lease_state,
            launcher_fence,
            #[cfg(test)]
            before_final_lease_reread: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            during_leased_guild_commit: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            after_advised_due_read: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            after_advised_busy: Arc::new(Mutex::new(None)),
            #[cfg(debug_assertions)]
            test_config_snapshot: Arc::new(Mutex::new(None)),
        }
    }

    fn expire_latest(&self) {
        let mut state = self.state.lock();
        let baton = state
            .latest_baton
            .clone()
            .expect("read must retain a baton");
        state.expired.insert(baton);
    }

    fn rollback_requests(&self) -> usize {
        self.state.lock().rollback_requests
    }

    fn begin_sql(&self) -> Vec<String> {
        self.state.lock().begin_sql.clone()
    }

    pub(in crate::db) fn immediate_begins(&self) -> usize {
        self.begin_sql()
            .iter()
            .filter(|sql| sql.contains("IMMEDIATE"))
            .count()
    }

    /// The next request whose SQL probes `sqlite_master` for `meta` returns 429.
    pub(in crate::db) fn fail_next_meta_probe(&self) {
        self.state.lock().fail_next_meta_probe = true;
    }

    fn timeout_next_cursor(&self) {
        self.state.lock().next_cursor_error =
            Some(("TRANSACTION_TIMEOUT", "Transaction timed out"));
    }

    pub(in crate::db) fn timeout_next_matching_cursor(&self, sql: &'static str) {
        self.state.lock().timeout_cursor_sql = Some(sql);
    }

    /// SQL sent since the previous call, without transaction edges.
    pub(in crate::db) fn take_data_statements(&self) -> Vec<String> {
        self.take_statements()
            .into_iter()
            .filter(|sql| !is_transaction_edge(&sql.trim().to_ascii_uppercase()))
            .collect()
    }

    pub(in crate::db) async fn assert_checkout_deadline<T: std::fmt::Debug>(
        &self,
        db: &Db,
        limit: Duration,
        operation: impl std::future::Future<Output = Result<T>>,
    ) {
        let clock = install_clock(db);
        let _held = Arc::clone(&db.permits).try_acquire_many_owned(2).unwrap();
        tokio::pin!(operation);
        for elapsed in [Duration::ZERO, limit - Duration::from_millis(1)] {
            clock.advance(elapsed);
            tokio::select! {
                biased;
                result = &mut operation => panic!("checkout returned early: {result:?}"),
                () = std::future::ready(()) => {}
            }
        }
        clock.advance(Duration::from_millis(1));
        let error = tokio::select! {
            biased;
            result = &mut operation => result.expect_err("checkout succeeded at expiry"),
            () = std::future::ready(()) => panic!("checkout still waiting at its deadline"),
        };
        assert_eq!(
            local_database_timeout_operation(&error),
            Some(WAIT_FOR_CONNECTION),
            "{error:#}"
        );
        assert_eq!(db.connections.outage.failure_count(), 0);
        assert!(self.take_statements().is_empty(), "checkout started SQL");
        assert_eq!(db.permits.available_permits(), 0);
    }

    /// Hrana HTTP requests served so far; one request is one round trip.
    pub(in crate::db) fn requests(&self) -> usize {
        self.state.lock().requests
    }

    pub(in crate::db) fn take_statements(&self) -> Vec<String> {
        std::mem::take(&mut self.state.lock().statements)
    }

    pub(in crate::db) fn read_begins(&self) -> usize {
        self.state.lock().read_begins
    }

    fn release_begin(&self) {
        let mut state = self.state.lock();
        state.begin_released = true;
        state.begin_release.notify_waiters();
    }

    async fn wait_until(&self, flag: impl Fn(&HranaState) -> bool) {
        loop {
            let progress = Arc::clone(&self.state.lock().progress);
            let notified = progress.notified();
            if flag(&self.state.lock()) {
                return;
            }
            notified.await;
        }
    }
}

impl Drop for HranaFixture {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
    }
}

fn body(status: StatusCode, value: impl Into<Body>) -> Response<Body> {
    Response::builder()
        .status(status)
        .body(value.into())
        .unwrap()
}

fn is_transaction_edge(sql: &str) -> bool {
    sql.starts_with("BEGIN") || sql.starts_with("COMMIT") || sql.starts_with("ROLLBACK")
}

/// Park this HTTP request forever after publishing the flag the test waits on.
/// The mutex is released before the park so a later ROLLBACK can still arrive.
fn park_request(path: &str, input: &Json, state: &Arc<Mutex<HranaState>>) -> bool {
    let mut guard = state.lock();
    let sqls: Vec<String> = match path {
        "/v3/pipeline" => input["requests"]
            .as_array()
            .map(|reqs| reqs.iter().map(statement_sql).collect())
            .unwrap_or_default(),
        "/v3/cursor" => vec![statement_sql(input)],
        _ => return false,
    };
    for sql in sqls {
        if sql.is_empty() {
            continue;
        }
        if path == "/v3/pipeline" && sql.starts_with("COMMIT") && guard.hang_next_commit {
            guard.hang_next_commit = false;
            guard.commit_hung = true;
        } else if path == "/v3/pipeline" && sql.starts_with("ROLLBACK") && guard.hang_rollback {
            guard.rollback_requests += 1;
            guard.rollback_started = true;
        } else if guard.hang_next_statement && !is_transaction_edge(&sql) {
            guard.hang_next_statement = false;
            guard.statement_hung = true;
        } else {
            continue;
        }
        guard.progress.notify_waiters();
        return true;
    }
    false
}

async fn hold_immediate_begin(path: &str, input: &Json, state: &Arc<Mutex<HranaState>>) -> bool {
    let release = {
        let mut guard = state.lock();
        if path != "/v3/pipeline"
            || !guard.hang_next_begin
            || !input["requests"].as_array().is_some_and(|reqs| {
                reqs.iter().any(|r| {
                    let sql = statement_sql(r);
                    sql.contains("BEGIN") && sql.contains("IMMEDIATE")
                })
            })
        {
            return false;
        }
        guard.hang_next_begin = false;
        if guard.provider.is_none() {
            guard.write_locked = true;
            guard.in_transaction = true;
        }
        guard.begin_hung = true;
        guard.progress.notify_waiters();
        Arc::clone(&guard.begin_release)
    };
    loop {
        let notified = release.notified();
        if state.lock().begin_released {
            return true;
        }
        notified.await;
    }
}

async fn respond(request: Request<Body>, state: Arc<Mutex<HranaState>>) -> Response<Body> {
    let path = request.uri().path().to_owned();
    let bytes = hyper::body::to_bytes(request.into_body()).await.unwrap();
    let input: Json = serde_json::from_slice(&bytes).unwrap();
    {
        let mut guard = state.lock();
        if guard.fail_next_meta_probe
            && input
                .to_string()
                .to_ascii_lowercase()
                .contains("select value from meta where key='restore_fence'")
        {
            guard.fail_next_meta_probe = false;
            return body(
                StatusCode::TOO_MANY_REQUESTS,
                json!({"message": "rate limited", "code": "HTTP_429"}).to_string(),
            );
        }
    }
    if path == "/v3/pipeline"
        && let Some(route) = input["requests"].as_array().and_then(|requests| {
            requests.iter().find_map(|request| {
                let sql = statement_sql(request);
                if !sql.starts_with("BEGIN") {
                    None
                } else if sql.contains("DEFERRED") {
                    Some(ReadRoute::Primary)
                } else if sql.contains("READONLY") {
                    Some(ReadRoute::ReplicaRoutable)
                } else {
                    None
                }
            })
        })
    {
        let (stall, status, advance_clock) = {
            let mut state = state.lock();
            state.read_begins += 1;
            let stall = state.stall_reads.contains(&route);
            let advance = if stall {
                state
                    .stall_clock
                    .as_ref()
                    .filter(|(_, _, threshold, _)| state.read_begins >= *threshold)
                    .map(|(clock, runtime, threshold, clear_at)| {
                        (
                            Arc::clone(clock),
                            runtime.clone(),
                            *threshold,
                            *clear_at == state.read_begins,
                        )
                    })
            } else {
                None
            };
            if advance.as_ref().is_some_and(|(_, _, _, clear)| *clear) {
                state.stall_clock = None;
            }
            (stall, state.fail_next_status.take(), advance)
        };
        if let Some(status) = status {
            return body(status, "fixture HTTP fault");
        }
        if stall {
            let abort = Arc::clone(&state.lock().stall_abort);
            let notified = abort.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some((clock, runtime, batch, clear_after)) = advance_clock {
                let target = runtime.open_release_count() + u64::try_from(batch).unwrap();
                clock.advance(crate::db_compat::INTERACTIVE_READ_BUDGET);
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                let mut timed_out = false;
                while runtime.open_release_count() < target {
                    if std::time::Instant::now() >= deadline {
                        timed_out = true;
                        break;
                    }
                    tokio::task::yield_now().await;
                }
                if timed_out {
                    {
                        let mut guard = state.lock();
                        guard.stall_handshake_failed = true;
                        guard.stall_reads = &[];
                        guard.stall_clock = None;
                    }
                    clock.advance(Duration::from_secs(60));
                    runtime.install_manual_clock(None);
                    abort.notify_waiters();
                    return body(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "stalled read never entered short release",
                    );
                }
                clock.advance(Duration::from_secs(1));
                if clear_after {
                    runtime.install_manual_clock(None);
                }
            }
            if !state.lock().stall_handshake_failed {
                notified.await;
            }
            return body(StatusCode::INTERNAL_SERVER_ERROR, "stalled read aborted");
        }
    }
    let held_begin = hold_immediate_begin(&path, &input, &state).await;
    let provider = state.lock().provider.clone();
    if let Some(provider) = provider {
        return provider_response(&path, &input, &state, &provider).await;
    }
    if held_begin {
        state.lock().skip_immediate_lock = true;
    } else if park_request(&path, &input, &state) {
        std::future::pending::<()>().await;
    }
    if let Some(message) = state.lock().fail_next_request.take() {
        return body(StatusCode::BAD_REQUEST, message.to_owned());
    }
    let multi_step = input["requests"].as_array().is_some_and(|reqs| {
        reqs.iter()
            .any(|r| r["batch"]["steps"].as_array().is_some_and(|s| s.len() > 1))
    });
    if multi_step && let Some(message) = state.lock().reject_next_multi_step_batch.take() {
        return body(StatusCode::BAD_REQUEST, message.to_owned());
    }
    let supplied_baton = input["baton"].as_str();
    let mut state = state.lock();
    state.requests += 1;
    if supplied_baton.is_some_and(|baton| state.expired.contains(baton)) {
        state.expired_requests += 1;
        return stream_expired_resp();
    }
    let baton = next_baton(&mut state, "test", supplied_baton);
    state.latest_baton = Some(baton.clone());

    match path.as_str() {
        "/v3/pipeline" => {
            let requests = input["requests"].as_array().expect("pipeline requests");
            let drop_commit = state.drop_next_commit_response
                && requests
                    .iter()
                    .any(|r| statement_sql(r).starts_with("COMMIT"));
            let mut closed = false;
            let results: Vec<Json> = requests
                .iter()
                .map(|request| {
                    let response = match request["type"].as_str().expect("request type") {
                        "describe" => describe_resp(),
                        "get_autocommit" => {
                            json!({"type": "get_autocommit", "is_autocommit": !state.in_transaction})
                        }
                        "batch" | "execute" => pipeline_batch_response(request, &mut state),
                        "close" => {
                            closed = true;
                            state.closes += 1;
                            state.write_locked = false;
                            state.in_transaction = false;
                            json!({"type": "close"})
                        }
                        other => panic!("unexpected Hrana pipeline operation: {other}"),
                    };
                    json!({"type": "ok", "response": response})
                })
                .collect();
            if drop_commit {
                state.drop_next_commit_response = false;
                state.expired.insert(baton);
                return aborted_commit_resp();
            }
            body(
                StatusCode::OK,
                json!({"baton": if closed { None } else { Some(baton) }, "results": results})
                    .to_string(),
            )
        }
        "/v3/cursor" => {
            if state
                .timeout_cursor_sql
                .is_some_and(|sql| statement_sql(&input).contains(&sql.to_ascii_uppercase()))
            {
                state.timeout_cursor_sql = None;
                state.next_cursor_error = Some(("TRANSACTION_TIMEOUT", "Transaction timed out"));
            }
            if let Some((code, message)) = state.next_cursor_error.take() {
                if code == "TRANSACTION_TIMEOUT"
                    && state
                        .backing
                        .as_ref()
                        .is_some_and(|(_, c)| !c.is_autocommit())
                {
                    rollback_backing(&mut state);
                }
                return cursor_resp(
                    &baton,
                    &[Json::Null],
                    &[json!({"message": message, "code": code})],
                );
            }
            if state.expire_next_cursor {
                state.expire_next_cursor = false;
                state.expired_requests += 1;
                return stream_expired_resp();
            }
            assert_eq!(input["batch"]["steps"].as_array().unwrap().len(), 1);
            let result = if state.backing.is_some() {
                try_backed_statement_result(&input, &mut state).unwrap()
            } else {
                json!({
                    "cols": [{"name": "value", "decltype": "INTEGER"}],
                    "rows": [[{"type": "integer", "value": "1"}]],
                    "affected_row_count": 0
                })
            };
            cursor_resp(&baton, &[result], &[Json::Null])
        }
        other => panic!("unexpected Hrana route: {other}"),
    }
}

fn statement_sql(request: &Json) -> String {
    request["batch"]["steps"]
        .as_array()
        .and_then(|steps| steps.first())
        .and_then(|step| step["stmt"]["sql"].as_str())
        .or_else(|| request["stmt"]["sql"].as_str())
        .unwrap_or("")
        .trim()
        .to_ascii_uppercase()
}

fn pipeline_batch_response(request: &Json, state: &mut HranaState) -> Json {
    if let Some(steps) = request["batch"]["steps"].as_array()
        && steps.len() > 1
    {
        if let Some((code, message, ends_transaction)) = state.fail_next_batch_step.take() {
            if ends_transaction {
                rollback_backing(state);
            }
            let mut errors = vec![Json::Null; steps.len()];
            errors[0] = json!({"message": message, "code": code});
            return batch_resp(vec![Json::Null; steps.len()], errors);
        }
        let (results, errors) = execute_steps(steps, state, false);
        return batch_resp(results, errors);
    }
    let sql = statement_sql(request);
    if sql.starts_with("UPDATE META") && state.fail_next_cas {
        state.fail_next_cas = false;
        return batch_err("TRANSACTION_TIMEOUT", "Transaction timed out");
    }
    if sql.starts_with("ROLLBACK")
        && state
            .backing
            .as_ref()
            .is_some_and(|(_, c)| c.is_autocommit())
    {
        state.rollback_requests += 1;
        return batch_err("SQLITE_ERROR", "cannot rollback - no transaction is active");
    }
    if sql.starts_with("ROLLBACK") {
        state.rollback_requests += 1;
        state.in_transaction = false;
        state.write_locked = false;
        state.progress.notify_waiters();
    } else if sql.starts_with("COMMIT") && state.fail_next_commit {
        state.fail_next_commit = false;
        state.commit_timeouts += 1;
        rollback_backing(state);
        return batch_err("TRANSACTION_TIMEOUT", "Transaction timed out");
    } else if sql.starts_with("BEGIN") {
        if sql.contains("IMMEDIATE") && state.write_locked && !state.skip_immediate_lock {
            return batch_err("SQLITE_BUSY", "database is locked");
        }
        if sql.contains("IMMEDIATE") {
            state.skip_immediate_lock = false;
            state.write_locked = true;
        }
        state.begin_sql.push(sql);
        state.in_transaction = true;
    } else if sql.starts_with("COMMIT") {
        state.in_transaction = false;
        state.write_locked = false;
    }
    let result = if state.backing.is_some() {
        try_backed_statement_result(request, state).unwrap()
    } else {
        ok_result()
    };
    batch_resp(vec![result], vec![Json::Null])
}

fn try_backed_statement_result(request: &Json, state: &mut HranaState) -> libsql::Result<Json> {
    let stmt = request["batch"]["steps"]
        .as_array()
        .and_then(|steps| steps.first())
        .map(|step| &step["stmt"])
        .unwrap_or(&request["stmt"]);
    let sql = stmt["sql"].as_str().unwrap();
    state.statements.push(sql.to_owned());
    let args = stmt["args"]
        .as_array()
        .map(|args| {
            args.iter()
                .map(|arg| match arg["type"].as_str().unwrap() {
                    "integer" => {
                        libsql::Value::Integer(arg["value"].as_str().unwrap().parse().unwrap())
                    }
                    "text" => libsql::Value::Text(arg["value"].as_str().unwrap().to_owned()),
                    "null" => libsql::Value::Null,
                    other => panic!("unsupported copy fixture parameter: {other}"),
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let (runtime, conn) = state.backing.as_ref().unwrap();
    runtime.block_on(async {
        let prepared = conn.prepare(sql).await?;
        let cols: Vec<_> = prepared
            .columns()
            .into_iter()
            .map(|col| json!({"name": col.name(), "decltype": col.decl_type()}))
            .collect();
        let mut values = Vec::new();
        let affected = if prepared.column_count() > 0 {
            let mut rows = prepared.query(args).await?;
            while let Some(row) = rows.next().await? {
                values.push(
                    (0..row.column_count())
                        .map(|i| match row.get_value(i).unwrap() {
                            libsql::Value::Integer(n) => {
                                json!({"type": "integer", "value": n.to_string()})
                            }
                            libsql::Value::Text(v) => json!({"type": "text", "value": v}),
                            libsql::Value::Null => json!({"type": "null"}),
                            other => panic!("unsupported copy fixture value: {other:?}"),
                        })
                        .collect::<Vec<_>>(),
                );
            }
            0
        } else {
            prepared.execute(args).await?
        };
        Ok(json!({"cols": cols, "rows": values, "affected_row_count": affected, "last_insert_rowid": null}))
    })
}

const OWNER_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const OWNER_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

struct CleanupPath(PathBuf);
impl Drop for CleanupPath {
    fn drop(&mut self) {
        super::cleanup_db(&self.0);
    }
}

struct TmpRemote {
    remote: Db,
    fixture: HranaFixture,
    local: Db,
    cleanup: CleanupPath,
}

impl TmpRemote {
    async fn sqlite(label: &str) -> Self {
        Self::sqlite_with_timeout(label, None).await
    }

    async fn sqlite_timeout(label: &str, timeout: Duration) -> Self {
        Self::sqlite_with_timeout(label, Some(timeout)).await
    }

    async fn sqlite_with_timeout(label: &str, timeout: Option<Duration>) -> Self {
        let (path, local) = super::open_tmp_db(label);
        let (fixture, remote) = HranaFixture::backed_database(&path, None, timeout).await;
        Self {
            remote,
            fixture,
            local,
            cleanup: CleanupPath(path),
        }
    }

    async fn modeled(label: &str, delay: Duration, limit: Duration) -> Self {
        Self::modeled_with_elapsed(label, delay, limit, Arc::default()).await
    }

    async fn modeled_with_elapsed(
        label: &str,
        delay: Duration,
        limit: Duration,
        elapsed: Arc<Mutex<Duration>>,
    ) -> Self {
        let (path, local) = super::open_tmp_db(label);
        let (fixture, remote) =
            HranaFixture::modeled_latency_database(&path, delay, limit, elapsed).await;
        Self {
            remote,
            fixture,
            local,
            cleanup: CleanupPath(path),
        }
    }

    async fn manual_provider(
        label: &str,
        delay: Duration,
        limit: Duration,
        timeout: Duration,
        share_pool_clock: bool,
    ) -> (Self, Arc<ManualClock>, Arc<ProviderModel>) {
        let (path, local) = super::open_tmp_db(label);
        let fixture = HranaFixture::start().await;
        let remote = fixture.db_with_operation_timeout(timeout);
        let clock = install_lease_clock(&remote);
        if share_pool_clock {
            remote
                .runtime
                .install_manual_clock(Some(Arc::clone(&clock)));
        }
        let model =
            ProviderModel::with_clock(delay, limit, ProviderClock::Manual(Arc::clone(&clock)));
        {
            let mut state = fixture.state.lock();
            state.backing = Some(open_backing(&path));
            state.provider = Some(Arc::clone(&model));
        }
        (
            Self {
                remote,
                fixture,
                local,
                cleanup: CleanupPath(path),
            },
            clock,
            model,
        )
    }

    fn path(&self) -> &Path {
        &self.cleanup.0
    }
}

async fn receipt_count(db: &Db) -> i64 {
    db.with_conn(|conn| {
        conn.query_row("SELECT COUNT(*) FROM mutation_receipts", (), |row| {
            Ok(row.get::<i64>(0)?)
        })
    })
    .await
    .unwrap()
}

fn meta_val(db: &Db, key: &str) -> Option<String> {
    let key = key.to_owned();
    db.with_conn_sync(move |conn| meta_string_conn(conn, &key))
        .unwrap()
}

async fn write_meta(db: &Db, key: &str, value: &str) {
    let (key, value) = (key.to_owned(), value.to_owned());
    db.with_conn(move |conn| {
        conn.set_expected_lease_owner(None);
        conn.set_expected_launcher(None);
        let tx = conn.transaction_immediate()?;
        write_meta_string_conn(&tx, &key, &value)?;
        tx.commit()
    })
    .await
    .unwrap();
}

async fn renew_with_clock(
    db: &Db,
    clock: &ManualClock,
    owner: &str,
    now_ms: i64,
    refuse: &Arc<AtomicBool>,
) -> Result<bool> {
    renew_active_bot(
        db,
        owner,
        now_ms,
        clock.now().into_std() + Duration::from_secs(10),
        Arc::clone(refuse),
    )
    .await
}

async fn wait_for_closes(fixture: &HranaFixture) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while fixture.state.lock().closes == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("discarded stream must close on its owner");
}

async fn wait_open_release(db: &Db) -> std::result::Result<(), tokio::time::error::Elapsed> {
    tokio::time::timeout(Duration::from_secs(2), async {
        while db.runtime.open_release_count() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
}

fn assert_next_writer_commits(db: Db, fixture: &HranaFixture) {
    let next = spawn_write(db, |conn| conn.transaction_primary_write()?.commit());
    next.recv_timeout(Duration::from_secs(2))
        .expect("next writer stuck behind abandoned lock")
        .expect("next writer must commit");
    assert!(!fixture.state.lock().write_locked);
}

fn run_snapshot_id(db: &Db) -> Result<usize> {
    let mut id = 0usize;
    db.with_conn_sync(|conn| {
        id = conn.pool_identity();
        let tx = conn.transaction_primary_snapshot()?;
        tx.query_row("SELECT 1", (), |_| Ok(()))?;
        tx.finish_read()
    })?;
    Ok(id)
}

fn assert_op_timeout(error: &anyhow::Error, needle: &str) {
    assert!(is_database_operation_timeout(error), "{error:#}");
    assert!(error.to_string().contains(needle), "{error:#}");
}

fn assert_err_contains(error: &anyhow::Error, needle: &str) {
    assert!(format!("{error:#}").contains(needle), "{error:#}");
}

fn is_lease_read(sql: &str) -> bool {
    sql.starts_with("SELECT value FROM meta") && sql.contains("active_bot_lease")
}

fn has_lease_read(statements: &[String]) -> bool {
    statements.iter().any(|sql| is_lease_read(sql))
}

async fn open_local_or_remote(
    label: &str,
    use_remote: bool,
) -> (PathBuf, CleanupPath, Db, Option<HranaFixture>, Db) {
    let (path, local) = super::open_tmp_db(label);
    let cleanup = CleanupPath(path.clone());
    let (fixture, db) = if use_remote {
        let (f, r) = HranaFixture::sqlite_backed_database(&path).await;
        (Some(f), r)
    } else {
        (None, local.clone())
    };
    (path, cleanup, local, fixture, db)
}

async fn wait_busy_fallback_queued<F: std::future::Future<Output = Result<Option<BotAction>>>>(
    mut claim: std::pin::Pin<&mut F>,
    held: tokio::sync::oneshot::Receiver<tokio::sync::OwnedSemaphorePermit>,
) -> tokio::sync::OwnedSemaphorePermit {
    tokio::time::timeout(Duration::from_secs(2), async {
        tokio::select! {
            biased;
            result = &mut claim => panic!("claim returned before fallback queued: {result:?}"),
            held = held => held.unwrap(),
        }
    })
    .await
    .expect("promotion did not reach the busy fallback")
}

#[tokio::test(flavor = "multi_thread")]
async fn full_custom_rule_copy_uses_one_hrana_insert_request() {
    let h = TmpRemote::sqlite("remote_custom_copy").await;
    let source = ConfigurationScope::Guild(enroll_guild(&h.local, 10, 100).await.unwrap().unwrap());
    let dest = ConfigurationScope::Guild(enroll_guild(&h.local, 20, 100).await.unwrap().unwrap());
    let mut expected = Vec::new();
    for n in 0..crate::custom_rules::MAX_CUSTOM_RULES_PER_GUILD {
        let id = format!("custom:{n:016x}");
        let mut rule = crate::defaults::default_rules()[0].clone();
        rule.params = json!({"kind": "word", "words": [format!("word{n}")]});
        rule.dry_run = false;
        upsert_rule(&h.local, 10, &id, &rule).await.unwrap();
        rule.dry_run = true;
        expected.push((id, rule));
    }
    for (id, rule) in crate::types::RULE_IDS
        .iter()
        .zip(crate::defaults::default_rules())
    {
        upsert_rule(&h.local, 10, id, &rule).await.unwrap();
        expected.push((id.to_string(), rule));
    }
    let mut stale = crate::defaults::default_rules()[0].clone();
    stale.description = "destination only".into();
    upsert_rule(&h.local, 20, "old", &stale).await.unwrap();

    copy_enrolled_guild_config(&h.remote, source, dest, vec!["rules".into()])
        .await
        .unwrap();
    {
        let state = h.fixture.state.lock();
        let inserts = state
            .statements
            .iter()
            .filter(|sql| sql.starts_with("INSERT INTO rules "))
            .count();
        assert_eq!(inserts, 1, "full copy must send one rules INSERT request");
        assert!(
            state.requests <= 30,
            "copy HTTP requests: {}",
            state.requests
        );
        assert!(
            state
                .statements
                .iter()
                .any(|sql| sql.starts_with("BEGIN IMMEDIATE"))
        );
        assert!(state.statements.iter().any(|sql| sql.starts_with("COMMIT")));
    }
    assert_eq!(
        list_rules(&h.local, 20).await.unwrap().len(),
        expected.len()
    );
    assert!(get_rule(&h.local, 20, "old").await.unwrap().is_none());
    for (id, rule) in expected {
        let actual = get_rule(&h.local, 20, &id).await.unwrap().unwrap();
        if crate::custom_rules::is_custom_id(&id) {
            assert!(actual.dry_run, "copied {id} must be dry-run");
        }
        assert_eq!(
            serde_json::to_value(actual).unwrap(),
            serde_json::to_value(rule).unwrap(),
            "{id}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn maximal_badword_batch_commits_within_remote_transaction_lifetime() {
    let h = TmpRemote::modeled(
        "remote_badword_batch",
        Duration::from_millis(80),
        Duration::from_secs(5),
    )
    .await;
    let request =
        ConfigurationScope::Guild(enroll_guild(&h.local, 10, 100).await.unwrap().unwrap());
    let scope = ConfigurationWriteScope::new(request.clone(), request).unwrap();
    let words: Vec<_> = (0..32).map(|n| format!("word{n}")).collect();
    let patterns = crate::normalize::badword_patterns(&words.join(", ")).unwrap();
    assert_eq!(patterns.len(), 32);
    let original = add_enrolled_badwords(&h.local, scope.clone(), "word0, word1", Some("original"))
        .await
        .unwrap();
    add_badword(&h.local, 10, &patterns[0], Some("later"))
        .await
        .unwrap();
    let before = get_primary_versions(&h.local).await.unwrap();

    let saved = add_enrolled_badwords(&h.remote, scope.clone(), &words.join("\n"), Some("batch"))
        .await
        .expect("a maximal batch must commit inside the provider lifetime");
    h.fixture.assert_committed_within_lifetime(1);
    assert_eq!(
        saved.iter().map(|w| w.pattern.as_str()).collect::<Vec<_>>(),
        patterns.iter().map(String::as_str).collect::<Vec<_>>()
    );
    assert_eq!((saved[0].id, saved[1].id), (original[0].id, original[1].id));
    for (index, word) in saved.iter().enumerate() {
        assert_eq!(
            word.note.as_deref(),
            Some(if index < 2 { "original" } else { "batch" }),
            "{}",
            word.pattern
        );
        assert_eq!(word.guild_id, 10);
    }
    let stored = list_badwords(&h.local, 10).await.unwrap();
    assert_eq!(stored.len(), 33);
    for word in &saved {
        let row = stored.iter().find(|r| r.id == word.id).unwrap();
        assert_eq!((&row.pattern, &row.note), (&word.pattern, &word.note));
    }
    let changed = get_primary_versions(&h.local).await.unwrap();
    assert_eq!(changed.config, before.config + 1);

    let repeated = add_enrolled_badwords(&h.remote, scope, &words.join(", "), Some("again"))
        .await
        .unwrap();
    h.fixture.assert_committed_within_lifetime(2);
    assert_eq!(
        repeated.iter().map(|w| w.id).collect::<Vec<_>>(),
        saved.iter().map(|w| w.id).collect::<Vec<_>>()
    );
    assert_eq!(list_badwords(&h.local, 10).await.unwrap().len(), 33);
    assert_eq!(get_primary_versions(&h.local).await.unwrap(), changed);
}

#[tokio::test(flavor = "multi_thread")]
async fn bot_config_proof_miss_keeps_the_full_snapshot_request_budget() {
    let h = TmpRemote::modeled(
        "remote_bot_config_proof",
        Duration::from_millis(80),
        Duration::from_secs(5),
    )
    .await;
    add_badword(&h.local, 10, "original", None).await.unwrap();
    let reqs = || h.fixture.requests();

    let before_cold = reqs();
    let cold = read_bot_config(&h.remote, 10, false, None).await.unwrap();
    assert_eq!(cold.parts.unwrap().badwords, ["original"]);
    let full_budget = reqs() - before_cold;
    let proof = cold.proof.unwrap();

    let before_hit = reqs();
    let hit = read_bot_config(&h.remote, 10, false, Some(proof.clone()))
        .await
        .unwrap();
    assert!(hit.parts.is_none());
    assert_eq!((hit.version, hit.revision), (cold.version, cold.revision));
    assert_eq!(reqs() - before_hit, full_budget);

    add_badword(&h.local, 10, "changed", None).await.unwrap();
    let before_miss = reqs();
    let miss = read_bot_config(&h.remote, 10, false, Some(proof))
        .await
        .unwrap();
    assert_eq!(miss.version, cold.version + 1);
    assert_eq!(miss.parts.unwrap().badwords, ["original", "changed"]);
    assert_eq!(reqs() - before_miss, full_budget);
}

async fn enqueue_test_action(db: &Db, now: i64, user_id: i64) -> BotAction {
    enqueue_bot_action(
        db,
        10,
        42,
        &format!("{now}_queued"),
        crate::bot_actions::Action::Unban {
            user_id,
            reason: "queued".into(),
        },
        now,
        crate::bot_actions::Limits::default(),
    )
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn advised_bot_action_claim_request_budget() {
    let delay = Duration::from_millis(50);
    for (name, advised, due, budget) in [
        ("no hint", false, true, 19),
        ("stale hint", true, false, 4),
        ("valid hint", true, true, 19),
    ] {
        let elapsed = Arc::new(Mutex::new(Duration::ZERO));
        let h = TmpRemote::modeled_with_elapsed(
            "remote_action_claim",
            delay,
            Duration::from_secs(5),
            Arc::clone(&elapsed),
        )
        .await;
        let now = 100;
        let action = if due {
            enroll_guild(&h.local, 10, 1).await.unwrap();
            Some(enqueue_test_action(&h.local, now, 20).await)
        } else {
            None
        };
        let result = if advised {
            claim_advised_bot_action(&h.remote, now).await
        } else {
            claim_bot_action(&h.remote, now).await
        }
        .unwrap();
        let requests = h.fixture.requests();
        let statements = h.fixture.take_data_statements();
        let prunes = statements
            .iter()
            .filter(|sql| sql.starts_with("DELETE FROM mutation_receipts"))
            .count();
        assert_eq!(*elapsed.lock(), delay * u32::try_from(requests).unwrap());
        assert_eq!(requests - prunes, budget, "{name} request budget");
        assert_eq!(h.fixture.read_begins(), usize::from(advised));
        assert_eq!(h.fixture.immediate_begins(), usize::from(!advised));
        assert_eq!(
            statements
                .iter()
                .filter(|sql| sql.contains("INSERT INTO mutation_receipts"))
                .count(),
            usize::from(due)
        );
        assert_eq!(
            result.as_ref().map(|j| &j.id),
            action.as_ref().map(|j| &j.id)
        );
        if let Some(result) = result {
            assert_eq!(
                bot_action(&h.local, 10, &result.id)
                    .await
                    .unwrap()
                    .unwrap()
                    .state,
                "claimed"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn advised_bot_action_claim_revalidates_after_busy_promotion() {
    for more_work in [false, true] {
        let h = TmpRemote::modeled(
            "remote_action_claim_busy",
            Duration::from_millis(50),
            Duration::from_secs(5),
        )
        .await;
        let now = 100;
        enroll_guild(&h.local, 10, 1).await.unwrap();
        let first = enqueue_test_action(&h.local, now - 1, 20).await;
        let next = if more_work {
            Some(enqueue_test_action(&h.local, now, 21).await)
        } else {
            None
        };
        let writer_path = h.path().to_owned();
        let first_id = first.id.clone();
        h.fixture.before_next_receipt(move || {
            let writer = Connection::open(&writer_path).unwrap();
            assert_eq!(
                writer
                    .execute_bounded(
                        "UPDATE bot_actions SET state='cancelled' WHERE id=?1 AND state='pending'",
                        params![first_id],
                        4096,
                    )
                    .unwrap(),
                1
            );
        });
        let result = claim_advised_bot_action(&h.remote, now).await.unwrap();
        assert_eq!(h.fixture.read_begins(), 2);
        assert_eq!(h.fixture.immediate_begins(), usize::from(more_work));
        assert_eq!(result.as_ref().map(|j| &j.id), next.as_ref().map(|j| &j.id));
        assert_eq!(receipt_count(&h.local).await, i64::from(more_work));
    }
}

async fn advised_claim_fallback_fixture(label: &str) -> (TmpRemote, BotAction) {
    let mut h = TmpRemote::modeled(label, Duration::ZERO, Duration::from_secs(10)).await;
    h.remote = h.fixture.db_with_operation_timeout(Duration::from_secs(5));
    enroll_guild(&h.local, 10, 1).await.unwrap();
    let action = enqueue_test_action(&h.local, 100, 20).await;
    (h, action)
}

fn invalidate_advised_claim_snapshot(h: &TmpRemote, id: &str) {
    let path = h.path().to_owned();
    let id = id.to_owned();
    h.fixture.before_next_receipt(move || {
        let writer = Connection::open(&path).unwrap();
        assert_eq!(
            writer
                .execute_bounded(
                    "UPDATE bot_actions SET expires_at=expires_at+1 WHERE id=?1",
                    params![id],
                    4096,
                )
                .unwrap(),
            1
        );
    });
}

async fn assert_advised_action_pending(local: &Db, action: &BotAction) {
    let stored = bot_action(local, 10, &action.id).await.unwrap().unwrap();
    assert_eq!(stored.state, "pending");
    assert_eq!(stored.claim, None);
}

fn hold_advised_fallback_permits(
    remote: &Db,
    clock: &Arc<ManualClock>,
    spent: Duration,
) -> tokio::sync::oneshot::Receiver<tokio::sync::OwnedSemaphorePermit> {
    let (permits, clock) = (Arc::clone(&remote.permits), Arc::clone(clock));
    let (send, receive) = tokio::sync::oneshot::channel();
    *remote.after_advised_busy.lock() = Some(Box::new(move || {
        let held = permits.try_acquire_many_owned(2).unwrap();
        clock.advance(spent);
        send.send(held).unwrap();
    }));
    receive
}

async fn assert_advised_fallback_checkout_timeout(
    error: anyhow::Error,
    h: &TmpRemote,
    action: &BotAction,
) {
    assert_op_timeout(&error, "waiting for connection");
    assert_eq!(crate::db_compat::remote_unavailable_operation(&error), None);
    assert_eq!(h.remote.connections.outage.failure_count(), 0);
    assert_eq!(h.fixture.read_begins(), 1);
    assert_eq!(h.fixture.immediate_begins(), 0);
    h.fixture.assert_committed_within_lifetime(0);
    assert_advised_action_pending(&h.local, action).await;
}

#[tokio::test(start_paused = true)]
async fn advised_claim_promote_permit_wait_uses_the_captured_write_deadline() {
    let fixture = HranaFixture::start().await;
    for millis in [2, 100, 251] {
        let write_limit = Duration::from_millis(millis);
        let remote = fixture.db_with_operation_timeout(write_limit);
        fixture
            .assert_checkout_deadline(&remote, write_limit, claim_advised_bot_action(&remote, 100))
            .await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn advised_claim_busy_fallback_permit_wait_honors_remaining_budget() {
    for remaining in [Duration::ZERO, Duration::from_secs(1)] {
        let (h, action) =
            advised_claim_fallback_fixture("remote_action_claim_checkout_deadline").await;
        invalidate_advised_claim_snapshot(&h, &action.id);
        let clock = install_clock(&h.remote);
        let write_limit = h.remote.connections.runtime.operation_limit().unwrap();
        let held = hold_advised_fallback_permits(&h.remote, &clock, write_limit - remaining);
        if remaining.is_zero() {
            let error = tokio::time::timeout(
                Duration::from_secs(2),
                claim_advised_bot_action(&h.remote, 100),
            )
            .await
            .expect("expired fallback waited for a pool permit")
            .expect_err("expired fallback claimed work");
            let held = held.await.unwrap();
            assert_eq!(h.remote.permits.available_permits(), 0);
            assert_advised_fallback_checkout_timeout(error, &h, &action).await;
            drop(held);
        } else {
            let claim = claim_advised_bot_action(&h.remote, 100);
            tokio::pin!(claim);
            let held = wait_busy_fallback_queued(claim.as_mut(), held).await;
            clock.advance(remaining - Duration::from_millis(1));
            tokio::select! {
                biased;
                result = &mut claim => panic!("checkout returned before deadline: {result:?}"),
                () = std::future::ready(()) => {}
            }
            clock.advance(Duration::from_millis(1));
            let error = tokio::time::timeout(Duration::from_secs(2), claim)
                .await
                .expect("queued fallback outlived the remaining write budget")
                .expect_err("fallback claimed work at the deadline");
            assert_advised_fallback_checkout_timeout(error, &h, &action).await;
            drop(held);
        }
        read_primary_fixture(&h.remote).await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn advised_claim_busy_fallback_expiry_releases_primary_probe() {
    let (h, action) = advised_claim_fallback_fixture("remote_action_claim_expired_probe").await;
    h.fixture.state.lock().fail_next_status = Some(StatusCode::SERVICE_UNAVAILABLE);
    let failure = h
        .remote
        .with_ungated_conn(|conn| conn.transaction_primary_snapshot()?.finish_read())
        .await
        .unwrap_err();
    assert_err_contains(&failure, "status=503");
    let read_begins = h.fixture.read_begins();
    let Admission::Work(generation) = h.remote.connections.outage.admit().unwrap() else {
        panic!("the gate must be closed for the promotion");
    };
    invalidate_advised_claim_snapshot(&h, &action.id);

    let clock = install_clock(&h.remote);
    let write_limit = h.remote.connections.runtime.operation_limit().unwrap();
    let remaining = Duration::from_secs(1);
    let held = hold_advised_fallback_permits(&h.remote, &clock, write_limit - remaining);
    let pool = Arc::clone(&h.remote.connections);
    {
        let mut after_busy = h.remote.after_advised_busy.lock();
        let hold_permits = after_busy.take().unwrap();
        *after_busy = Some(Box::new(move || {
            let gate = &pool.outage;
            assert!(is_primary_outage(&gate.record_failure(
                generation,
                crate::db_compat::INTERACTIVE_READ_BUDGET,
                failure,
            )));
            gate.elapse_probe_cooldown();
            hold_permits();
        }));
    }

    {
        let claim = claim_advised_bot_action(&h.remote, 100);
        tokio::pin!(claim);
        let held = wait_busy_fallback_queued(claim.as_mut(), held).await;
        let gate = &h.remote.connections.outage;
        assert!(gate.admit().is_err_and(|e| e.is::<PrimaryBackoff>()));
        clock.advance(remaining);
        let error = tokio::time::timeout(Duration::from_secs(2), claim)
            .await
            .expect("the probe checkout outlived the write budget")
            .expect_err("the expired fallback claimed work");
        assert_op_timeout(&error, "waiting for connection");
        assert_eq!(gate.failure_count(), 1);
        assert_eq!(h.fixture.read_begins(), read_begins + 1);
        assert_eq!(h.fixture.immediate_begins(), 0);
        assert_advised_action_pending(&h.local, &action).await;
        drop(held);
    }

    h.fixture.state.lock().fail_next_status = Some(StatusCode::SERVICE_UNAVAILABLE);
    let error = read_primary_fixture(&h.remote).await.unwrap_err();
    assert_err_contains(&error, "status=503");
    assert!(is_primary_outage(&error), "{error:#}");
    assert_eq!(h.remote.connections.outage.failure_count(), 2);
    assert!(
        read_primary_fixture(&h.remote)
            .await
            .unwrap_err()
            .is::<PrimaryBackoff>()
    );
    h.remote.connections.outage.elapse_probe_cooldown();
    read_primary_fixture(&h.remote).await.unwrap();
    assert_eq!(h.remote.connections.outage.failure_count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn advised_claim_busy_fallback_times_out_at_original_deadline() {
    for spent in [
        Duration::from_millis(1),
        Duration::from_secs(3),
        Duration::from_secs(4),
    ] {
        let (h, action) =
            advised_claim_fallback_fixture("remote_action_claim_fallback_deadline").await;
        invalidate_advised_claim_snapshot(&h, &action.id);
        let clock = install_clock(&h.remote);
        let write_limit = h.remote.connections.runtime.operation_limit().unwrap();
        let due_clock = Arc::clone(&clock);
        *h.remote.after_advised_due_read.lock() = Some(Box::new(move || {
            due_clock.advance(spent);
        }));
        h.fixture.state.lock().hang_next_begin = true;

        let (result, releasing) = {
            let claim = claim_advised_bot_action(&h.remote, 100);
            tokio::pin!(claim);
            tokio::select! {
                result = &mut claim => panic!("claim returned before fallback BEGIN: {result:?}"),
                hung = tokio::time::timeout(Duration::from_secs(2), h.fixture.wait_until(|s| s.begin_hung)) => {
                    if hung.is_err() {
                        h.fixture.release_begin();
                    }
                    hung.expect("fallback BEGIN was not sent");
                }
            }
            clock.advance(write_limit - spent);
            let releasing = wait_open_release(&h.remote).await;
            h.fixture.release_begin();
            (claim.await, releasing)
        };
        releasing.expect("fallback BEGIN must give up at the original write deadline");
        let error = result.expect_err("the fallback cannot claim after the write deadline");
        assert_op_timeout(&error, "begin immediate transaction");
        assert_eq!(h.fixture.read_begins(), 2);
        assert_eq!(h.fixture.immediate_begins(), 1);
        h.fixture.assert_committed_within_lifetime(0);
        assert_advised_action_pending(&h.local, &action).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn advised_claim_pre_begin_expiry_leaves_primary_pool_available() {
    let fixture = HranaFixture::start().await;
    let write_limit = Duration::from_secs(5);
    let remote = fixture.db_with_operation_timeout(write_limit);
    let clock = install_clock(&remote);
    for _ in 0..2 {
        clock.advance_at_operation("begin capture transaction", write_limit);
        assert_op_timeout(
            &claim_advised_bot_action(&remote, 100).await.unwrap_err(),
            "begin capture transaction",
        );
    }
    assert!(fixture.begin_sql().is_empty(), "expired claims sent BEGIN");
    read_primary_fixture(&remote).await.unwrap();

    let (h, action) = advised_claim_fallback_fixture("remote_action_claim_expired_fallback").await;
    let clock = install_clock(&h.remote);
    let write_limit = h.remote.connections.runtime.operation_limit().unwrap();
    for _ in 0..2 {
        invalidate_advised_claim_snapshot(&h, &action.id);
        clock.advance_at_operation("begin primary snapshot", write_limit);
        let error = claim_advised_bot_action(&h.remote, 100).await.unwrap_err();
        assert_op_timeout(&error, "begin primary snapshot");
        assert_eq!(crate::db_compat::remote_unavailable_operation(&error), None);
        assert_advised_action_pending(&h.local, &action).await;
    }
    assert_eq!(h.fixture.read_begins(), 2);
    assert_eq!(h.fixture.immediate_begins(), 0);
    h.fixture.assert_committed_within_lifetime(0);
    read_primary_fixture(&h.remote).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dashboard_profile_reads_both_admin_grants_in_one_snapshot() {
    let h = TmpRemote::modeled(
        "remote_dashboard_profile",
        Duration::ZERO,
        Duration::from_secs(5),
    )
    .await;
    enroll_guild(&h.local, 10, 1).await.unwrap();
    grant_server_admin(&h.local, 42).await.unwrap();
    system_admins::grant_system_admin(&h.local, 42)
        .await
        .unwrap();
    let reads = h.fixture.read_begins();
    let access = dashboard_profile_access(&h.remote, 42, vec![10, 20])
        .await
        .unwrap();
    assert!(access.is_system_admin);
    assert!(access.can_enroll_server);
    assert_eq!(access.blocked_guilds, HashSet::from([10, 20]));
    assert_eq!(h.fixture.read_begins(), reads + 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn account_name_is_saved_only_while_a_grant_lists_the_person() {
    let h = TmpRemote::sqlite("remote_account_names").await;
    let db = &h.remote;
    let save = |username: &str| {
        let name = AccountName {
            username: username.into(),
            display_name: None,
        };
        account_names::save_account_name(db, 42, name)
    };
    assert!(!save("ada").await.unwrap(), "nobody lists this person");
    grant_server_admin(db, 42).await.unwrap();
    system_admins::grant_system_admin(db, 42).await.unwrap();
    assert!(save("ada").await.unwrap());
    assert!(!save("ada").await.unwrap(), "already saved");

    let system = list_system_admins(db).await.unwrap().remove(0).grant_id;
    system_admins::revoke_system_admin(db, 42, system)
        .await
        .unwrap();
    assert_eq!(saved_account_names(db).await.unwrap().len(), 1);
    let (server, _) = server_admin_enrollments(db, 42).await.unwrap();
    revoke_server_admin(db, 42, server.grant_id).await.unwrap();
    assert_eq!(saved_account_names(db).await.unwrap(), []);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slow_advised_due_check_leaves_time_to_prepare_the_claim() {
    let mut h = TmpRemote::modeled(
        "remote_slow_action_due",
        Duration::ZERO,
        Duration::from_secs(5),
    )
    .await;
    h.remote = h.fixture.db_with_operation_timeout(Duration::from_secs(10));
    enroll_guild(&h.local, 10, 1).await.unwrap();
    let action = enqueue_test_action(&h.local, 100, 20).await;
    h.fixture.delay_client_requests(
        &h.remote,
        vec![
            (
                "SELECT EXISTS(SELECT 1 FROM BOT_ACTIONS",
                Duration::from_millis(3700),
            ),
            (
                "SELECT * FROM PRAGMA_PAGE_COUNT()",
                Duration::from_millis(600),
            ),
        ],
    );
    let claim = claim_advised_bot_action(&h.remote, 100)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(claim.id, action.id);
    assert_eq!(h.fixture.read_begins(), 1);
    assert_eq!(h.fixture.immediate_begins(), 0);
    h.fixture.assert_committed_within_lifetime(1);
    h.fixture.assert_client_delays_used();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_capture_deadline_and_promotion_rules() {
    let h = TmpRemote::sqlite_timeout("remote_capture_rules", Duration::from_secs(5)).await;
    let other_remote = h.fixture.db_with_operation_timeout(Duration::from_secs(5));
    for foreign_deadline in [
        h.local.capture_write_deadline(),
        other_remote.capture_write_deadline(),
    ] {
        let error = h
            .remote
            .with_conn_before(foreign_deadline, |conn| {
                conn.transaction_capture(false)?.finish_read()
            })
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "capture write deadline belongs to a different database"
        );
        assert!(
            h.fixture.take_statements().is_empty(),
            "capture started SQL"
        );
    }

    let clock = install_clock(&h.remote);
    let deadline = h.remote.capture_write_deadline();
    let promo_clock = Arc::clone(&clock);
    h.remote
        .with_conn_before(deadline, move |conn| {
            let mut tx = conn.transaction_capture(false)?;
            let _: i64 = tx.query_row("SELECT 1", (), |row| Ok(row.get(0)?))?;
            promo_clock
                .advance(crate::db_compat::INTERACTIVE_READ_BUDGET + Duration::from_millis(500));
            tx.prepare_capture_write()?;
            tx.commit()
        })
        .await
        .expect("promotion must use the remaining write budget");
    assert_eq!(receipt_count(&h.local).await, 1);
    assert_eq!(h.fixture.read_begins(), 1);
    assert_eq!(h.fixture.immediate_begins(), 0);

    let fixture = HranaFixture::start().await;
    let remote = fixture.db_with_operation_timeout(Duration::from_secs(5));
    let clock = install_clock(&remote);
    for reclaim in [false, true] {
        let clock = Arc::clone(&clock);
        let deadline = remote.capture_write_deadline();
        let error = remote
            .with_conn_before(deadline, move |conn| {
                let mut tx = conn.transaction_capture(false)?;
                let _: i64 = tx.query_row("SELECT 1", (), |row| Ok(row.get(0)?))?;
                clock.advance(Duration::from_secs(5));
                if reclaim {
                    tx.prepare_capture_reclaim()
                } else {
                    tx.prepare_capture_write()
                }
            })
            .await
            .unwrap_err();
        assert_op_timeout(&error, "promote capture transaction");
    }
    assert_eq!(fixture.read_begins(), 2);
    assert_eq!(fixture.immediate_begins(), 0);
    assert_eq!(fixture.rollback_requests(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn advised_claim_promotion_changes_outcome_at_the_original_write_deadline() {
    for promotion_time in [
        crate::db_compat::INTERACTIVE_READ_BUDGET + Duration::from_millis(500),
        Duration::from_millis(4999),
        Duration::from_millis(5000),
        Duration::from_millis(5001),
        Duration::from_millis(5500),
    ] {
        let succeeds = promotion_time < Duration::from_secs(5);
        let (h, action) =
            advised_claim_fallback_fixture("remote_action_claim_promotion_deadline").await;
        let clock = install_clock(&h.remote);
        let attempts = if succeeds { 1 } else { 2 };
        for _ in 0..attempts {
            let clock = Arc::clone(&clock);
            *h.remote.after_advised_due_read.lock() = Some(Box::new(move || {
                clock.advance(promotion_time);
            }));
            let result = claim_advised_bot_action(&h.remote, 100).await;
            let stored = bot_action(&h.local, 10, &action.id).await.unwrap().unwrap();
            if succeeds {
                let claimed = result.unwrap().unwrap();
                assert_eq!(claimed.id, action.id);
                assert_eq!(stored.state, "claimed");
                assert!(stored.claim.is_some());
                assert_eq!(stored.claim, claimed.claim);
            } else {
                let error = result.expect_err("promotion must respect the original write deadline");
                assert_op_timeout(&error, "promote capture transaction");
                assert_eq!(stored.state, "pending");
                assert_eq!(stored.claim, None);
            }
        }
        assert_eq!(h.fixture.read_begins(), attempts);
        assert_eq!(h.fixture.immediate_begins(), 0);
        h.fixture
            .assert_committed_within_lifetime(usize::from(succeeds));
        assert_eq!(receipt_count(&h.local).await, i64::from(succeeds));
        if !succeeds {
            read_primary_fixture(&h.remote).await.unwrap();
        }
    }
}

fn read_one(conn: &mut Connection) -> Result<i64> {
    conn.query_row("SELECT 1", (), |row| Ok(row.get(0)?))
}

#[tokio::test(flavor = "multi_thread")]
async fn idle_remote_cursor_baton_is_reset_before_pool_reuse() {
    for sync_mode in [false, true] {
        let fixture = HranaFixture::start().await;
        let db = fixture.db();
        let run = |db: Db| async move {
            if sync_mode {
                tokio::task::spawn_blocking(move || db.with_conn_sync(read_one))
                    .await
                    .unwrap()
            } else {
                db.with_conn(read_one).await
            }
        };
        assert_eq!(run(db.clone()).await.unwrap(), 1);
        fixture.expire_latest();
        assert_eq!(run(db.clone()).await.unwrap(), 1);
        assert_eq!(run(db.clone()).await.unwrap(), 1);
        assert_eq!(fixture.state.lock().expired_requests, 0);
        assert_eq!(db.connections.idle.lock().len(), 2);
        assert_eq!(db.permits.available_permits(), 2);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn remote_stream_error_discards_lease_without_replaying_closure() {
    let fixture = HranaFixture::start().await;
    let db = fixture.db();
    let executions = Arc::new(AtomicUsize::new(0));
    fixture.state.lock().expire_next_cursor = true;
    let first = Arc::clone(&executions);
    let error = db
        .with_conn(move |conn| {
            first.fetch_add(1, Ordering::SeqCst);
            read_one(conn)
        })
        .await
        .expect_err("injected stream failure should reach caller");
    assert_eq!(error.to_string(), "remote database query failed");
    assert!(format!("{error:#}").contains("STREAM_EXPIRED"));
    assert_eq!(executions.load(Ordering::SeqCst), 1);
    assert_eq!(db.connections.idle.lock().len(), 1);
    assert_eq!(db.permits.available_permits(), 2);

    let second = Arc::clone(&executions);
    assert_eq!(
        db.with_conn(move |conn| {
            second.fetch_add(1, Ordering::SeqCst);
            read_one(conn)
        })
        .await
        .unwrap(),
        1
    );
    assert_eq!(executions.load(Ordering::SeqCst), 2);
    assert_eq!(db.connections.idle.lock().len(), 1);
    assert_eq!(db.permits.available_permits(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn remote_commit_timeout_does_not_roll_back_the_closed_stream() {
    let fixture = HranaFixture::start().await;
    let db = fixture.db();
    fixture.state.lock().fail_next_commit = true;
    let error = tokio::time::timeout(
        Duration::from_secs(2),
        db.with_conn(|conn| conn.transaction_primary_write()?.commit()),
    )
    .await
    .expect("rollback on the closed stream must not wait out the client deadline")
    .expect_err("a timed-out commit must not report success");
    assert!(is_database_commit_indeterminate(&error), "{error:#}");
    assert!(is_remote_interactive_timeout(&error), "{error:#}");
    assert_eq!(fixture.state.lock().commit_timeouts, 1);
    assert_eq!(fixture.rollback_requests(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn fresh_remote_schema_reconciles_a_lost_migration_commit_response() {
    let (fixture, db) = HranaFixture::sqlite_backed_database(Path::new(":memory:")).await;
    fixture.drop_next_commit_response();
    db.with_conn(migrate_conn)
        .await
        .expect("fresh schema bootstrap should reconcile the lost COMMIT response");
    assert!(!fixture.state.lock().drop_next_commit_response);
    let version = db
        .with_conn(|conn| Ok(super::migration_fixtures::user_version(conn)))
        .await
        .unwrap();
    assert_eq!(version, CORE_SCHEMA_VERSION);
}

#[tokio::test(flavor = "multi_thread")]
async fn remote_commit_error_is_reconciled_against_durable_rows() {
    let mut h = TmpRemote::sqlite("remote_commit_receipt").await;
    let request =
        ConfigurationScope::Guild(enroll_guild(&h.local, 10, 100).await.unwrap().unwrap());
    let scope = ConfigurationWriteScope::new(request.clone(), request).unwrap();

    h.fixture.state.lock().fail_next_commit = true;
    let error = add_enrolled_badwords(&h.remote, scope.clone(), "sample", None)
        .await
        .expect_err("a rejected commit with no receipt must fail");
    assert_eq!(h.fixture.state.lock().commit_timeouts, 1);
    assert!(is_remote_interactive_timeout(&error), "{error:#}");
    assert!(!is_database_commit_indeterminate(&error), "{error:#}");
    assert!(list_badwords(&h.local, 10).await.unwrap().is_empty());

    h.remote = h.fixture.db();
    {
        let mut s = h.fixture.state.lock();
        s.fail_next_commit = true;
        s.drop_next_commit_response = true;
    }
    let error = add_enrolled_badwords(&h.remote, scope.clone(), "sample", None)
        .await
        .expect_err("a lost response after a rolled-back COMMIT must fail");
    assert_eq!(h.fixture.state.lock().commit_timeouts, 2);
    assert!(!h.fixture.state.lock().drop_next_commit_response);
    assert!(matches!(
        error.downcast_ref::<libsql::Error>(),
        Some(libsql::Error::Hrana(_))
    ));
    assert!(!is_remote_interactive_timeout(&error), "{error:#}");
    assert!(!is_database_commit_indeterminate(&error), "{error:#}");
    assert!(list_badwords(&h.local, 10).await.unwrap().is_empty());

    h.fixture.drop_next_commit_response();
    let saved = add_enrolled_badwords(&h.remote, scope, "sample", None)
        .await
        .expect("a lost response after an applied COMMIT must reconcile as success");
    assert!(!h.fixture.state.lock().drop_next_commit_response);
    let stored = list_badwords(&h.local, 10).await.unwrap();
    assert_eq!((stored.len(), saved.len()), (1, 1));
    assert_eq!(
        stored[0].pattern,
        crate::normalize::badword_patterns("sample").unwrap()[0]
    );
    assert_eq!(stored[0].id, saved[0].id);
}

#[tokio::test(flavor = "multi_thread")]
async fn primary_snapshot_skips_rollback_when_cursor_stream_closes() {
    for prepared in [false, true] {
        let fixture = HranaFixture::start().await;
        let db = fixture.db();
        if prepared {
            fixture.timeout_next_matching_cursor("SELECT 1");
        } else {
            fixture.timeout_next_cursor();
        }
        let error = tokio::time::timeout(
            Duration::from_secs(2),
            db.with_conn(move |conn| {
                let tx = conn.transaction_primary_snapshot()?;
                let query = if prepared {
                    let mut stmt = tx.prepare("SELECT 1")?;
                    stmt.query_map((), |row| Ok(row.get::<i64>(0)?))?
                        .collect::<Result<Vec<_>>>()
                        .map(|_| 0i64)
                } else {
                    tx.query_row("SELECT 1", (), |row| Ok(row.get::<i64>(0)?))
                };
                let finished = tx.finish_read();
                query?;
                finished
            }),
        )
        .await
        .expect("finish_read must not roll back a closed stream")
        .expect_err("a closed cursor must surface to the caller");
        assert!(is_remote_interactive_timeout(&error), "{error:#}");
        assert_eq!(fixture.rollback_requests(), 0);
        assert!(
            fixture
                .begin_sql()
                .iter()
                .any(|sql| sql.contains("DEFERRED") && !sql.contains("IMMEDIATE"))
        );
        assert_eq!(db.connections.idle.lock().len(), 1);
        assert_eq!(db.permits.available_permits(), 2);
    }
}

#[tokio::test(start_paused = true)]
async fn primary_stall_defers_pooled_reads_and_recovers_while_lease_retries() {
    #[derive(Clone)]
    struct Log(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Log {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let h = TmpRemote::sqlite_timeout("primary_outage", Duration::from_secs(7)).await;
    let refuse = Arc::new(AtomicBool::new(false));
    assert!(
        claim_active_bot(
            &h.local,
            OWNER_A,
            crate::control::now_ms(),
            Arc::clone(&refuse)
        )
        .await
        .unwrap()
    );
    let other = h.remote.clone();
    let launcher = UpdateControl::from_application(&h.remote);
    launcher.arm_launcher_fence(OWNER_B);
    assert!(launcher.renew_launcher_fence().await.unwrap());
    let launcher_deadline = launcher.launcher_fence_deadline().unwrap();
    h.remote
        .arm_writer_term(OWNER_A, h.local.leased_generation().unwrap());
    let bytes = Arc::new(Mutex::new(Vec::new()));
    let writer = Log(Arc::clone(&bytes));
    let capture = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish(),
    );

    let clock = install_clock(&h.remote);
    {
        let mut s = h.fixture.state.lock();
        s.stall_reads = &[ReadRoute::Primary];
        s.stall_clock = Some((clock, h.remote.runtime.clone(), 2, 2));
    }
    let started = tokio::time::Instant::now().into_std();
    let (snapshot, versions) = tokio::join!(
        get_primary_versions(&h.remote),
        get_primary_versions(&other)
    );
    for error in [snapshot.unwrap_err(), versions.unwrap_err()] {
        assert!(is_database_operation_timeout(&error), "{error:#}");
        assert!(
            error.to_string().ends_with("timed out after 4s"),
            "{error:#}"
        );
    }
    assert!(
        !h.fixture.state.lock().stall_handshake_failed,
        "stalled read never entered short release"
    );
    assert_eq!(h.fixture.read_begins(), 2);

    for _ in 0..3 {
        let (a, b) = tokio::join!(
            get_primary_versions(&h.remote),
            get_primary_versions(&other)
        );
        for error in [a.unwrap_err(), b.unwrap_err()] {
            assert!(
                error.to_string().contains("primary is backing off"),
                "{error:#}"
            );
        }
    }
    assert_eq!(h.fixture.read_begins(), 2);

    let deadline = started + Duration::from_secs(12);
    h.fixture.state.lock().fail_next_cas = true;
    assert!(
        renew_active_bot(
            &h.remote,
            OWNER_A,
            crate::control::now_ms(),
            deadline,
            Arc::clone(&refuse)
        )
        .await
        .is_err()
    );
    assert!(
        renew_active_bot(
            &h.remote,
            OWNER_A,
            crate::control::now_ms(),
            deadline,
            refuse
        )
        .await
        .unwrap()
    );
    h.local
        .with_conn(|conn| {
            conn.execute_rows("DELETE FROM meta WHERE key='launcher_lease'", (), 1)?;
            Ok(())
        })
        .await
        .unwrap();
    assert!(launcher.renew_launcher_fence_cas().await.unwrap());
    assert!(launcher.launcher_fence_deadline().unwrap() > launcher_deadline);
    assert_eq!(h.fixture.read_begins(), 2);

    h.fixture.state.lock().stall_reads = &[];
    tokio::time::advance(Duration::from_secs(5)).await;
    let (probe_owner, contender) =
        tokio::join!(h.remote.with_conn(|_| Ok(())), other.with_conn(|_| Ok(())));
    assert_ne!(probe_owner.is_ok(), contender.is_ok());
    assert_eq!(h.fixture.read_begins(), 3);
    assert_eq!(
        get_primary_versions(&h.remote).await.unwrap(),
        get_primary_versions(&h.local).await.unwrap()
    );

    drop(capture);
    let log = String::from_utf8(bytes.lock().clone()).unwrap();
    assert_eq!(log.matches("WARN ").count(), 1, "{log}");
    assert_eq!(log.matches("primary recovered").count(), 1, "{log}");
    for field in [
        "count=2",
        "first_failure=",
        "last_failure=",
        "operations=",
        "begin primary snapshot",
    ] {
        assert!(log.contains(field), "{log}");
    }
}

#[tokio::test(start_paused = true)]
async fn version_poll_confirms_primary_health_after_ambiguous_read_failure() {
    let h = TmpRemote::sqlite_timeout("remote_version_routes", Duration::from_secs(7)).await;
    let expected = get_primary_versions(&h.local).await.unwrap();
    let clock = install_clock(&h.remote);
    h.fixture.state.lock().stall_clock = Some((clock, h.remote.runtime.clone(), 1, 7));

    h.fixture.state.lock().stall_reads = &[ReadRoute::ReplicaRoutable, ReadRoute::Primary];
    let error = get_version_state(&h.remote).await.unwrap_err();
    assert!(
        error.to_string().contains("begin consistent read"),
        "{error:#}"
    );
    assert!(!is_primary_outage(&error), "{error:#}");
    assert_eq!(h.fixture.read_begins(), 1);

    h.fixture.state.lock().stall_reads = &[ReadRoute::ReplicaRoutable];
    assert_eq!(poll_version_state(&h.remote).await.unwrap(), expected);
    assert_eq!(h.fixture.read_begins(), 3);
    assert_eq!(get_primary_versions(&h.remote).await.unwrap(), expected);
    assert_eq!(h.fixture.read_begins(), 4);

    h.fixture.state.lock().stall_reads = &[];
    h.fixture.timeout_next_cursor();
    assert_eq!(poll_version_state(&h.remote).await.unwrap(), expected);
    assert_eq!(h.fixture.read_begins(), 6);

    h.fixture.state.lock().stall_reads = &[ReadRoute::ReplicaRoutable, ReadRoute::Primary];
    let error = poll_version_state(&h.remote).await.unwrap_err();
    assert!(is_primary_outage(&error), "{error:#}");
    assert!(
        error.to_string().contains("begin primary snapshot"),
        "{error:#}"
    );
    assert_eq!(h.fixture.read_begins(), 8);
    let error = poll_version_state(&h.remote).await.unwrap_err();
    assert!(
        error.to_string().contains("primary is backing off"),
        "{error:#}"
    );
    assert_eq!(h.fixture.read_begins(), 8);

    h.fixture.state.lock().stall_reads = &[];
    tokio::time::advance(Duration::from_secs(5)).await;
    assert_eq!(poll_version_state(&h.remote).await.unwrap(), expected);
    assert!(
        !h.fixture.state.lock().stall_handshake_failed,
        "stalled read never entered short release"
    );
    assert_eq!(h.fixture.read_begins(), 10);
}

#[tokio::test(flavor = "multi_thread")]
async fn version_observation_reads_counters_and_revisions_in_one_statement() {
    let h = TmpRemote::sqlite("remote_version_statement").await;
    let ver = |config, slash, cr: &str, sr: &str| VersionState {
        config,
        slash,
        config_revision: cr.into(),
        slash_revision: sr.into(),
    };
    let keys = [
        "config_version",
        "slash_registry_version",
        "config_revision",
        "slash_registry_revision",
    ];
    let cases = [
        (
            "modern",
            [Some("7"), Some("3"), Some("c-rev"), Some("s-rev")],
            ver(7, 3, "c-rev", "s-rev"),
        ),
        (
            "missing revisions",
            [Some("7"), Some("3"), None, None],
            ver(7, 3, "legacy:7", "legacy:3"),
        ),
        (
            "missing everything",
            [None, None, None, None],
            ver(0, 0, "legacy:0", "legacy:0"),
        ),
        (
            "mixed slash revision",
            [Some("12"), Some("junk"), None, Some("s-only")],
            ver(12, 0, "legacy:12", "s-only"),
        ),
        (
            "mixed config revision",
            [Some("12"), Some("5"), Some("c-only"), None],
            ver(12, 5, "c-only", "legacy:5"),
        ),
        (
            "new config revision",
            [Some("12"), Some("5"), Some("c-next"), None],
            ver(12, 5, "c-next", "legacy:5"),
        ),
        (
            "new slash revision",
            [Some("12"), Some("5"), Some("c-next"), Some("s-next")],
            ver(12, 5, "c-next", "s-next"),
        ),
    ];
    let mut previous: Option<VersionState> = None;
    for (label, values, expected) in cases {
        h.local
            .with_conn(move |conn| {
                for (key, value) in keys.into_iter().zip(values) {
                    conn.execute_rows("DELETE FROM meta WHERE key=?1", params![key], 1)?;
                    if let Some(value) = value {
                        conn.execute_rows(
                            "INSERT INTO meta(key,value) VALUES(?1,?2)",
                            params![key, value],
                            1,
                        )?;
                    }
                }
                Ok(())
            })
            .await
            .unwrap();
        for route in 0..3 {
            h.fixture.take_statements();
            let state = match route {
                0 => get_version_state(&h.remote).await,
                1 => poll_version_state(&h.remote).await,
                _ => get_primary_versions(&h.remote).await,
            }
            .unwrap();
            let data = h.fixture.take_data_statements();
            assert_eq!(state, expected, "{label} route {route}");
            assert_eq!(data.len(), 1, "{label} route {route}: {data:?}");
        }
        if let Some(prev) = previous.replace(expected.clone()) {
            assert_ne!(prev, expected, "{label} must be observed as a change");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn guild_stats_read_all_counts_in_one_statement() {
    let h = TmpRemote::sqlite("remote_guild_stats").await;
    let mut scopes = Vec::new();
    for guild in [10, 20, 30] {
        scopes.push(enroll_guild(&h.local, guild, 100).await.unwrap().unwrap());
    }
    let check_all = |label: &'static str, expected: [(i64, i64, i64); 3]| {
        let (fixture, remote, scopes) = (&h.fixture, &h.remote, &scopes);
        async move {
            for (guild, scope) in scopes.iter().enumerate() {
                for enrolled in [false, true] {
                    fixture.take_statements();
                    let stats = if enrolled {
                        enrolled_guild_stats(remote, scope.clone()).await
                    } else {
                        guild_stats(remote, scope.guild_id).await
                    }
                    .unwrap();
                    let statements = fixture.take_statements();
                    let route = if enrolled { "dashboard" } else { "bot" };
                    assert_eq!(
                        (stats.events, stats.warns, stats.bans),
                        expected[guild],
                        "{label} guild {guild} {route}"
                    );
                    let stats_sql = match statements.as_slice() {
                        [stats] if !enrolled => stats,
                        [begin, enrollment, stats, rollback] if enrolled => {
                            assert_eq!(begin.trim().trim_end_matches(';'), "BEGIN DEFERRED");
                            assert!(enrollment.contains("guild_enrollments"), "{enrollment}");
                            assert_eq!(rollback.trim().trim_end_matches(';'), "ROLLBACK");
                            stats
                        }
                        other => panic!("{label} guild {guild} {route}: {other:?}"),
                    };
                    let upper = stats_sql.to_ascii_uppercase();
                    for table in ["EVENTS", "WARNS", "BANS"] {
                        assert!(upper.contains(&format!("FROM {table}")), "{upper}");
                    }
                }
            }
        }
    };

    check_all("empty", [(0, 0, 0); 3]).await;
    for (event, data) in [
        ("mod_action", json!({"action": "warn"})),
        ("member_ban", json!({})),
        ("automod", json!({"action": "ban"})),
        ("plan_executed", json!({"moderation": true})),
        ("automod", json!({"action": "ban", "dry_run": true})),
        ("automod", json!({"action": "log"})),
        ("message_edit", json!({})),
        ("plan_executed", json!({"moderation": false})),
    ] {
        insert_event(&h.local, 10, event, Some(5), None, &data)
            .await
            .unwrap();
    }
    for event in ["timeout_add", "member_kick", "system"] {
        insert_event(&h.local, 20, event, None, None, &json!({}))
            .await
            .unwrap();
    }
    h.local
        .with_conn(|conn| {
            conn.execute_batch_bounded(
                "INSERT INTO events (guild_id,event_type,data,created_at)
                 VALUES (10,'automod','invalid',''), (20,'plan_executed',NULL,'');",
                64 * 1024 * 1024,
            )
        })
        .await
        .unwrap();
    add_warn(&h.local, 10, 5, 9, "first").await.unwrap();
    add_warn(&h.local, 10, 6, 9, "second").await.unwrap();
    add_warn(&h.local, 20, 5, 9, "other guild").await.unwrap();
    record_ban(&h.local, 10, 5, Some(9), "active")
        .await
        .unwrap();
    record_ban(&h.local, 10, 6, None, "lifted").await.unwrap();
    mark_unbanned(&h.local, 10, 6).await.unwrap();

    let expected = [(4, 2, 2), (2, 1, 0), (0, 0, 0)];
    check_all("mixed", expected).await;
    for (scope, exp) in scopes.iter().zip(expected) {
        let stats = guild_stats(&h.local, scope.guild_id).await.unwrap();
        assert_eq!((stats.events, stats.warns, stats.bans), exp);
    }
}

async fn read_primary_fixture(db: &Db) -> Result<()> {
    db.with_conn(|conn| {
        let tx = conn.transaction_primary_snapshot()?;
        tx.query_row("SELECT 1", (), |_| Ok(()))?;
        tx.finish_read()
    })
    .await
}

#[tokio::test(start_paused = true)]
async fn primary_gate_classifies_outage_and_isolated_errors() {
    for (status, expected) in [
        (Some(StatusCode::BAD_GATEWAY), "status=502"),
        (Some(StatusCode::SERVICE_UNAVAILABLE), "status=503"),
        (None, "connection closed before message completed"),
    ] {
        let fixture = HranaFixture::start().await;
        let db = fixture.db();
        for reported in [false, true] {
            {
                let mut state = fixture.state.lock();
                state.fail_next_status = status;
                state.reset_next_request = status.is_none();
            }
            let error = get_primary_versions(&db).await.unwrap_err();
            assert!(format!("{error:#}").contains(expected), "{error:#}");
            assert_eq!(is_primary_outage(&error), reported, "{error:#}");
        }
        assert!(
            get_primary_versions(&db)
                .await
                .unwrap_err()
                .to_string()
                .contains("primary is backing off")
        );
    }

    let fixture = HranaFixture::start().await;
    let db = fixture.db();
    for _ in 0..3 {
        fixture.timeout_next_cursor();
        let error = get_primary_versions(&db).await.unwrap_err();
        assert!(is_remote_interactive_timeout(&error), "{error:#}");
        assert!(!is_primary_outage(&error), "{error:#}");
        tokio::time::advance(Duration::from_secs(15)).await;
    }
    for _ in 0..2 {
        fixture.state.lock().fail_next_status = Some(StatusCode::FORBIDDEN);
        let error = get_primary_versions(&db).await.unwrap_err();
        assert!(format!("{error:#}").contains("status=403"), "{error:#}");
        assert!(!is_primary_outage(&error), "{error:#}");
    }
    for _ in 0..2 {
        fixture.state.lock().next_cursor_error = Some(("SQLITE_ERROR", "no such table: example"));
        let error = read_primary_fixture(&db).await.unwrap_err();
        assert!(format!("{error:#}").contains("no such table"), "{error:#}");
        assert!(!is_primary_outage(&error), "{error:#}");
    }
    read_primary_fixture(&db).await.unwrap();
}

fn install_clock(db: &Db) -> Arc<ManualClock> {
    let clock = ManualClock::new();
    db.runtime.install_manual_clock(Some(Arc::clone(&clock)));
    clock
}

fn install_lease_clock(db: &Db) -> Arc<ManualClock> {
    let clock = ManualClock::new();
    db.lease_runtime
        .as_ref()
        .unwrap()
        .install_manual_clock(Some(clock.clone()));
    clock
}

fn spawn_write(
    db: Db,
    body: impl FnOnce(&mut Connection) -> Result<()> + Send + 'static,
) -> std::sync::mpsc::Receiver<Result<()>> {
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = sender.send(db.with_conn_sync(body));
    });
    receiver
}

#[tokio::test(flavor = "multi_thread")]
async fn api_deadline_mid_write_releases_the_lock_for_the_next_writer() {
    let fixture = HranaFixture::start().await;
    let db = fixture.db();
    let clock = install_clock(&db);
    fixture.state.lock().hang_next_commit = true;
    let first = spawn_write(db.clone(), |conn| {
        conn.transaction_primary_write()?.commit()
    });
    fixture.wait_until(|s| s.commit_hung).await;
    clock.advance(Duration::from_secs(3) + Duration::from_millis(1));
    let error = first
        .recv_timeout(Duration::from_secs(2))
        .expect("timed-out commit did not return")
        .expect_err("a timed-out commit must not report success");
    assert!(is_database_operation_timeout(&error), "{error:#}");
    assert!(is_database_commit_indeterminate(&error), "{error:#}");
    assert!(!is_remote_interactive_timeout(&error), "{error:#}");
    assert_eq!(fixture.rollback_requests(), 1);
    assert!(!fixture.state.lock().write_locked);
    assert_next_writer_commits(db, &fixture);
}

#[tokio::test(flavor = "multi_thread")]
async fn hung_rollback_cannot_outlive_the_short_release_deadline() {
    let fixture = HranaFixture::start().await;
    let db = fixture.db();
    let clock = install_clock(&db);
    {
        let mut s = fixture.state.lock();
        s.hang_next_statement = true;
        s.hang_rollback = true;
    }
    let call = spawn_write(db, |conn| {
        let tx = conn.transaction_primary_write()?;
        tx.execute("SELECT 1", ())?;
        tx.commit()
    });
    fixture.wait_until(|s| s.statement_hung).await;
    clock.advance(Duration::from_secs(3) + Duration::from_millis(1));
    fixture.wait_until(|s| s.rollback_started).await;
    assert!(call.try_recv().is_err());
    clock.advance(Duration::from_millis(250));
    assert!(call.try_recv().is_err());
    clock.advance(Duration::from_millis(100));
    let error = call
        .recv_timeout(Duration::from_secs(2))
        .expect("hung ROLLBACK held the API call open")
        .expect_err("the statement deadline must still fail the call");
    assert!(is_database_operation_timeout(&error), "{error:#}");
    assert!(fixture.rollback_requests() >= 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn abandoned_write_releases_the_connection_for_the_next_writer() {
    let fixture = HranaFixture::start().await;
    let db = fixture.db();
    let held = Arc::clone(&db.permits).acquire_owned().await.unwrap();
    fixture.state.lock().hang_next_commit = true;
    let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel::<()>();
    let writer = db.clone();
    let first = tokio::spawn(async move {
        let call = writer.with_conn(|conn| conn.transaction_primary_write()?.commit());
        tokio::pin!(call);
        tokio::select! {
            biased;
            _ = cancel_rx => {}
            _ = &mut call => panic!("hung commit returned before cancel"),
        }
    });
    fixture.wait_until(|s| s.commit_hung).await;
    cancel_tx.send(()).unwrap();
    first.await.unwrap();
    tokio::time::timeout(
        Duration::from_secs(2),
        fixture.wait_until(|s| s.rollback_requests >= 1 && !s.write_locked),
    )
    .await
    .expect("abandoned write kept the writer lock");

    let next = db.clone();
    tokio::time::timeout(
        Duration::from_secs(2),
        tokio::spawn(async move {
            next.with_conn(|conn| conn.transaction_primary_write()?.commit())
                .await
        }),
    )
    .await
    .expect("next writer did not get a connection")
    .unwrap()
    .expect("next writer must commit");
    drop(held);
}

#[tokio::test(flavor = "multi_thread")]
async fn timed_out_begin_releases_the_lock_for_the_next_writer() {
    let fixture = HranaFixture::start().await;
    let db = fixture.db();
    let clock = install_clock(&db);
    let held = Arc::clone(&db.permits).acquire_owned().await.unwrap();
    fixture.state.lock().hang_next_begin = true;
    let first = spawn_write(db.clone(), |conn| {
        let _tx = conn.transaction_immediate()?;
        Ok(())
    });
    fixture.wait_until(|s| s.begin_hung).await;
    clock.advance(Duration::from_secs(3) + Duration::from_millis(1));
    wait_open_release(&db)
        .await
        .expect("begin deadline never entered the short release");
    fixture.release_begin();
    let error = first
        .recv_timeout(Duration::from_secs(2))
        .expect("timed-out begin did not return")
        .expect_err("a timed-out begin must not report success");
    assert_op_timeout(&error, "begin immediate transaction");
    assert!(!is_remote_interactive_timeout(&error), "{error:#}");
    assert!(fixture.rollback_requests() >= 1);
    assert!(!fixture.state.lock().write_locked);
    assert_next_writer_commits(db, &fixture);
    drop(held);
}

#[tokio::test(flavor = "multi_thread")]
async fn startup_connection_close_lets_the_next_writer_take_the_lock() {
    let fixture = HranaFixture::start().await;
    let runtime = DbRuntime::with_operation_timeout(Some(Duration::from_secs(3))).unwrap();
    let database = Arc::new(
        runtime
            .block_on_database(
                "connect",
                libsql::Builder::new_remote(fixture.url(), "test".into())
                    .connector(crate::remote_https::https_connector())
                    .build(),
            )
            .unwrap(),
    );
    let connection = Connection::from_database(Arc::clone(&database), runtime.clone()).unwrap();
    connection
        .transaction_primary_write()
        .unwrap()
        .commit()
        .unwrap();
    runtime.close_connection(connection);
    assert!(fixture.state.lock().closes >= 1);
    Connection::from_database(database, runtime)
        .unwrap()
        .transaction_primary_write()
        .unwrap()
        .commit()
        .unwrap();
    assert!(!fixture.state.lock().write_locked);
}

#[tokio::test(flavor = "multi_thread")]
async fn lease_renewal_survives_provider_bulk_writer() {
    let (h, clock, model) = TmpRemote::manual_provider(
        "lease_provider_contention",
        Duration::from_millis(60),
        Duration::from_millis(550),
        Duration::from_secs(3),
        false,
    )
    .await;
    let refuse = Arc::new(AtomicBool::new(false));
    let initial = 1_000_000;
    assert!(
        claim_active_bot(&h.local, OWNER_A, initial, Arc::clone(&refuse))
            .await
            .unwrap()
    );
    h.remote
        .arm_writer_term(OWNER_A, h.local.leased_generation().unwrap());

    let bulk = h.remote.clone();
    let (signal, mut began) = tokio::sync::mpsc::unbounded_channel();
    let (release, held) = std::sync::mpsc::channel();
    let writer_clock = Arc::clone(&clock);
    let writer = tokio::task::spawn_blocking(move || {
        bulk.with_conn_sync(move |conn| {
            for index in 0..6 {
                let tx = conn.transaction_primary_write()?;
                if index < 4 {
                    signal.send(())?;
                    held.recv()?;
                }
                writer_clock.advance(Duration::from_millis(380));
                tx.finish_read()?;
            }
            Ok(())
        })
    });
    for attempt in 1..=4 {
        began
            .recv()
            .await
            .expect("bulk writer must hold a transaction");
        let release_when_blocked = async {
            h.fixture
                .wait_until(|s| s.blocked_lease_requests == attempt)
                .await;
            release.send(()).unwrap();
        };
        let ts = initial + i64::try_from(clock.elapsed().as_millis()).unwrap();
        let (result, ()) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(
                renew_with_clock(&h.remote, &clock, OWNER_A, ts, &refuse),
                release_when_blocked
            )
        })
        .await
        .expect("CAS must contend and finish inside its authority window");
        assert!(
            result.unwrap(),
            "lease renewal lost under provider contention"
        );
    }
    writer
        .await
        .unwrap()
        .expect("bulk writer must finish six transactions");
    assert_eq!(model.timeouts.load(Ordering::SeqCst), 0);
    {
        let state = h.fixture.state.lock();
        let renewals = state
            .statements
            .iter()
            .filter(|sql| sql.contains("'active_bot_lease'") && sql.starts_with("UPDATE"))
            .count();
        assert_eq!(renewals, 4, "one statement per renewal attempt");
        assert_eq!(state.begin_sql.len(), 6);
    }
    let renewed = meta_val(&h.local, "active_bot_lease").unwrap();
    let expiry = renewed.rsplit_once(' ').unwrap().1.parse::<i64>().unwrap();
    assert!(expiry > initial + ACTIVE_BOT_LEASE_TTL_MS);
}

#[tokio::test(flavor = "multi_thread")]
async fn lease_renewal_bypasses_exhausted_core_pool() {
    let (path, db) = super::open_tmp_db("lease_pool_exhaustion");
    let _cleanup = CleanupPath(path);
    let clock = install_lease_clock(&db);
    let refuse = Arc::new(AtomicBool::new(false));
    assert!(
        claim_active_bot(&db, OWNER_A, 1_000_000, Arc::clone(&refuse))
            .await
            .unwrap()
    );
    let blocked = Arc::new((Mutex::new(false), parking_lot::Condvar::new()));
    let entered = Arc::new(tokio::sync::Semaphore::new(0));
    let mut holders = Vec::new();
    for _ in 0..2 {
        let (db, blocked, entered) = (db.clone(), Arc::clone(&blocked), Arc::clone(&entered));
        holders.push(tokio::spawn(async move {
            db.with_conn(move |_| {
                entered.add_permits(1);
                let (lock, ready) = &*blocked;
                let mut released = lock.lock();
                while !*released {
                    ready.wait(&mut released);
                }
                Ok(())
            })
            .await
            .unwrap();
        }));
    }
    entered.acquire_many(2).await.unwrap().forget();
    assert_eq!(db.permits.available_permits(), 0);
    let renewed = tokio::time::timeout(
        Duration::from_millis(500),
        renew_with_clock(&db, &clock, OWNER_A, 1_000_000, &refuse),
    )
    .await;
    *blocked.0.lock() = true;
    blocked.1.notify_all();
    for holder in holders {
        holder.await.unwrap();
    }
    assert!(matches!(renewed, Ok(Ok(true))), "{renewed:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn lease_claims_obey_growth_pause_and_capacity_admission() {
    for pause_growth in [true, false] {
        for use_remote in [false, true] {
            for takeover in [false, true] {
                let (_path, _cleanup, local, fixture, db) =
                    open_local_or_remote("lease_claim_admission", use_remote).await;
                let clock = install_lease_clock(&db);
                let refuse = Arc::new(AtomicBool::new(false));
                let now = crate::control::now_ms();
                if takeover {
                    assert!(
                        claim_active_bot(&db, OWNER_A, now, Arc::clone(&refuse))
                            .await
                            .unwrap()
                    );
                }
                let stored = || {
                    local
                        .with_conn_sync(|conn| {
                            Ok((
                                meta_string_conn(conn, "active_bot_lease")?,
                                meta_string_conn(conn, "active_bot_generation")?,
                                conn.query_row(
                                    "SELECT COUNT(*) FROM mutation_receipts",
                                    (),
                                    |row| Ok(row.get::<i64>(0)?),
                                )?,
                            ))
                        })
                        .unwrap()
                };
                let before = stored();
                let generation = db.leased_generation();
                let expected = if pause_growth {
                    let error = db
                        .with_conn(|conn| {
                            let mut tx = conn.transaction_primary_write()?;
                            tx.ensure_mutation_receipt()?;
                            tx.execute_bounded(
                                "INSERT INTO meta(key,value) VALUES('underestimated',zeroblob(12582912))",
                                (),
                                0,
                            )?;
                            tx.commit()
                        })
                        .await
                        .unwrap_err();
                    assert_err_contains(&error, "growth exceeded the reserved bound");
                    assert!(db.capacity_runtime_status().growth_paused);
                    "database growth paused"
                } else {
                    "capacity budget exhausted"
                };
                let constrain = || {
                    if !pause_growth {
                        db.with_conn_sync(|_| Ok(())).unwrap();
                        let alloc = local
                            .with_conn_sync(|conn| crate::capacity::allocated_bytes(conn))
                            .unwrap();
                        for conn in db.connections.idle.lock().iter_mut() {
                            conn.set_test_capacity_limits(alloc + 1, alloc + 16 * 1024 * 1024);
                        }
                        db.lease_connection
                            .lock()
                            .as_mut()
                            .expect("lease connection initialized")
                            .set_test_capacity_limits(alloc + 1, alloc + 16 * 1024 * 1024);
                    }
                };
                assert_eq!(stored(), before);
                constrain();
                assert!(
                    !claim_active_bot(&db, OWNER_B, now, Arc::new(AtomicBool::new(true)))
                        .await
                        .unwrap()
                );
                if takeover {
                    assert!(
                        !claim_active_bot(&db, OWNER_B, now, Arc::clone(&refuse))
                            .await
                            .unwrap()
                    );
                }
                let claim_time = if takeover {
                    now + ACTIVE_BOT_LEASE_TTL_MS
                } else {
                    now
                };
                assert_err_contains(
                    &claim_active_bot(&db, OWNER_B, claim_time, Arc::clone(&refuse))
                        .await
                        .unwrap_err(),
                    expected,
                );
                assert_eq!(
                    (stored(), db.leased_generation()),
                    (before.clone(), generation)
                );

                constrain();
                assert_err_contains(
                    &renew_with_clock(&db, &clock, OWNER_B, claim_time, &refuse)
                        .await
                        .unwrap_err(),
                    expected,
                );
                assert_eq!(
                    (stored(), db.leased_generation()),
                    (before.clone(), generation)
                );

                constrain();
                assert_err_contains(
                    &db.with_conn(|conn| {
                        conn.execute_rows(
                            "INSERT INTO meta(key,value) VALUES('ordinary','denied')",
                            (),
                            1,
                        )?;
                        Ok(())
                    })
                    .await
                    .unwrap_err(),
                    expected,
                );
                assert_eq!(stored(), before);
                if takeover {
                    assert!(
                        renew_with_clock(&db, &clock, OWNER_A, now + 1, &refuse)
                            .await
                            .unwrap()
                    );
                    assert_eq!(
                        stored(),
                        (
                            Some(format!("{OWNER_A} {}", now + 1 + ACTIVE_BOT_LEASE_TTL_MS)),
                            before.1.clone(),
                            before.2
                        )
                    );
                    assert_eq!(db.leased_generation(), generation);
                    assert!(
                        !renew_with_clock(
                            &db,
                            &clock,
                            OWNER_A,
                            now + 1 + ACTIVE_BOT_LEASE_TTL_MS,
                            &refuse
                        )
                        .await
                        .unwrap()
                    );
                }
                drop(db);
                drop(fixture);
                drop(local);
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn lease_extend_only_and_cas_fences_local_and_remote() {
    for use_remote in [false, true] {
        let (path, _cleanup, local, fixture, db) =
            open_local_or_remote("lease_extend_only", use_remote).await;
        let clock = install_lease_clock(&db);
        let refuse = Arc::new(AtomicBool::new(false));
        let now = crate::control::now_ms();
        assert!(
            claim_active_bot(&db, OWNER_A, now, Arc::clone(&refuse))
                .await
                .unwrap()
        );
        let generation = db.leased_generation().unwrap();
        let stored = || {
            (
                meta_val(&local, "active_bot_lease").unwrap(),
                meta_val(&local, "active_bot_generation").unwrap(),
            )
        };
        for (label, offset, expected_offset, matches) in [
            ("equal", 0, 0, true),
            ("earlier", -1, 0, true),
            ("backward clock", -30_000, 0, true),
            ("forward clock within lease", 1_000, 1_000, true),
            (
                "expired at exact boundary",
                ACTIVE_BOT_LEASE_TTL_MS + 1_000,
                1_000,
                false,
            ),
            (
                "forward clock beyond lease",
                ACTIVE_BOT_LEASE_TTL_MS + 10_000,
                1_000,
                false,
            ),
        ] {
            assert_eq!(
                renew_with_clock(&db, &clock, OWNER_A, now + offset, &refuse)
                    .await
                    .unwrap(),
                matches,
                "{label}"
            );
            assert_eq!(
                stored(),
                (
                    format!(
                        "{OWNER_A} {}",
                        now + ACTIVE_BOT_LEASE_TTL_MS + expected_offset
                    ),
                    generation.to_string()
                ),
                "{label}"
            );
        }

        // Shutdown refuse flag rejects armed CAS renewal without changing durable row.
        refuse.store(true, Ordering::Release);
        assert!(
            !renew_with_clock(&db, &clock, OWNER_A, now + 2_000, &refuse)
                .await
                .unwrap()
        );
        refuse.store(false, Ordering::Release);

        db.arm_writer_term(OWNER_A, 0);
        assert_eq!(db.leased_generation(), Some(0));
        assert!(
            renew_with_clock(&db, &clock, OWNER_A, now, &refuse)
                .await
                .unwrap()
        );
        assert_eq!(
            stored(),
            (
                format!("{OWNER_A} {}", now + ACTIVE_BOT_LEASE_TTL_MS + 1_000),
                generation.to_string()
            )
        );

        for (label, holder, term) in [
            ("stale holder", OWNER_B, generation),
            ("stale generation", OWNER_A, generation + 1),
        ] {
            db.arm_writer_term(holder, term);
            let before = stored();
            assert!(
                !renew_with_clock(&db, &clock, holder, now + 4_000, &refuse)
                    .await
                    .unwrap(),
                "{label}"
            );
            assert_eq!(stored(), before, "{label}");
        }
        db.arm_writer_term(OWNER_A, generation);
        let later = fixture
            .as_ref()
            .map_or_else(|| Db::open(&path, 2).unwrap(), HranaFixture::db);
        let later_clock = install_lease_clock(&later);
        later.arm_writer_term(OWNER_A, generation);

        for (label, pending_offset, later_offset, holder, matches, expected_offset) in [
            (
                "overlapping renewals",
                2_000,
                3_000,
                OWNER_A,
                true,
                ACTIVE_BOT_LEASE_TTL_MS + 3_000,
            ),
            (
                "late write after takeover",
                ACTIVE_BOT_LEASE_TTL_MS + 5_000,
                ACTIVE_BOT_LEASE_TTL_MS + 4_000,
                OWNER_B,
                false,
                2 * ACTIVE_BOT_LEASE_TTL_MS + 4_000,
            ),
            (
                "late write after same-holder takeover",
                2 * ACTIVE_BOT_LEASE_TTL_MS + 6_000,
                2 * ACTIVE_BOT_LEASE_TTL_MS + 5_000,
                OWNER_A,
                false,
                3 * ACTIVE_BOT_LEASE_TTL_MS + 5_000,
            ),
        ] {
            let blocked = db.clone();
            let (held_tx, held_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let blocker = tokio::task::spawn_blocking(move || {
                let _slot = blocked.lease_connection.lock();
                held_tx.send(()).unwrap();
                release_rx.recv().unwrap();
            });
            held_rx.await.unwrap();
            let mut pending = Box::pin(renew_with_clock(
                &db,
                &clock,
                OWNER_A,
                now + pending_offset,
                &refuse,
            ));
            std::future::poll_fn(|cx| {
                assert!(std::future::Future::poll(pending.as_mut(), cx).is_pending());
                std::task::Poll::Ready(())
            })
            .await;
            let later_result = if matches {
                renew_with_clock(&later, &later_clock, holder, now + later_offset, &refuse).await
            } else {
                claim_active_bot(&later, holder, now + later_offset, Arc::clone(&refuse)).await
            };
            if !matches && holder == OWNER_A {
                db.arm_writer_term(OWNER_A, later.leased_generation().unwrap());
            }
            release_tx.send(()).unwrap();
            blocker.await.unwrap();
            assert!(later_result.unwrap(), "{label}");
            assert_eq!(pending.await.unwrap(), matches, "{label}");
            assert_eq!(
                stored(),
                (
                    format!("{holder} {}", now + expected_offset),
                    later.leased_generation().unwrap().to_string()
                ),
                "{label}"
            );
        }

        // Active restore_fence rejects CAS renewal by the armed owner.
        write_meta(&local, "restore_fence", "1").await;
        assert!(
            !renew_with_clock(
                &db,
                &clock,
                OWNER_A,
                now + 2 * ACTIVE_BOT_LEASE_TTL_MS + 5_001,
                &refuse
            )
            .await
            .unwrap()
        );
        drop(later);
        drop(db);
        drop(fixture);
        drop(local);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn launcher_cas_semantics_and_missing_row_recovery() {
    let h = TmpRemote::sqlite("launcher_cas_missing").await;
    let control = UpdateControl::from_application(&h.remote);
    control.arm_launcher_fence(OWNER_A);
    assert!(!control.renew_launcher_fence_cas().await.unwrap());
    assert!(control.renew_launcher_fence().await.unwrap());
    assert!(control.renew_launcher_fence_cas().await.unwrap());
    control.arm_launcher_fence(OWNER_B);
    assert!(!control.renew_launcher_fence_cas().await.unwrap());
    control.arm_launcher_fence(OWNER_A);
    assert!(control.renew_launcher_fence().await.unwrap());

    // Missing row recovery over remote, then single-statement CAS on next tick.
    let before = control.launcher_fence_deadline().unwrap();
    h.local
        .with_conn(|conn| {
            conn.execute_rows("DELETE FROM meta WHERE key='launcher_lease'", (), 1)?;
            Ok(())
        })
        .await
        .unwrap();
    assert!(control.renew_launcher_fence_cas().await.unwrap());
    let recovered = control.launcher_fence_deadline().unwrap();
    assert!(recovered > before);
    let value = meta_val(&h.local, "launcher_lease").unwrap();
    let (stored_owner, expiry) = value.split_once(' ').unwrap();
    assert_eq!(stored_owner, OWNER_A);
    assert!(expiry.parse::<i64>().unwrap() > crate::control::now_ms());

    h.fixture.take_statements();
    assert!(control.renew_launcher_fence_cas().await.unwrap());
    assert!(control.launcher_fence_deadline().unwrap() > recovered);
    let statements = h.fixture.take_statements();
    assert_eq!(statements.len(), 1, "the next tick must use only CAS");
    assert!(statements[0].starts_with("UPDATE meta SET value"));
    assert!(statements[0].contains("'launcher_lease'"));

    // Live foreign fence blocks; expired foreign fence may be taken.
    let foreign_value = format!("{OWNER_B} {}", crate::control::now_ms() + 60_000);
    write_meta(&h.local, "launcher_lease", &foreign_value).await;
    let before = control.launcher_fence_deadline();
    assert!(!control.renew_launcher_fence_cas().await.unwrap());
    assert_eq!(control.launcher_fence_deadline(), before);
    assert_eq!(meta_val(&h.local, "launcher_lease"), Some(foreign_value));

    write_meta(&h.local, "launcher_lease", &format!("{OWNER_B} 0")).await;
    assert!(control.renew_launcher_fence_cas().await.unwrap());

    // restore_fence blocks both renewal and missing-row recreation.
    write_meta(&h.local, "restore_fence", "1").await;
    assert!(!control.renew_launcher_fence_cas().await.unwrap());
    libsql::Builder::new_local(h.path())
        .build()
        .await
        .unwrap()
        .connect()
        .unwrap()
        .execute("DELETE FROM meta WHERE key='launcher_lease'", ())
        .await
        .unwrap();
    let before = control.launcher_fence_deadline();
    assert!(!control.renew_launcher_fence_cas().await.unwrap());
    assert_eq!(control.launcher_fence_deadline(), before);
    assert!(meta_val(&h.local, "launcher_lease").is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_lease_cas_discards_and_recreates_the_dedicated_stream() {
    let h = TmpRemote::sqlite("lease_cas_stream").await;
    let refuse = Arc::new(AtomicBool::new(false));
    assert!(
        claim_active_bot(&h.local, OWNER_A, 1_000_000, Arc::clone(&refuse))
            .await
            .unwrap()
    );
    let clock = install_lease_clock(&h.remote);
    h.remote
        .arm_writer_term(OWNER_A, h.local.leased_generation().unwrap());
    h.fixture.state.lock().fail_next_cas = true;
    assert_err_contains(
        &renew_with_clock(&h.remote, &clock, OWNER_A, 1_000_000, &refuse)
            .await
            .unwrap_err(),
        "TRANSACTION_TIMEOUT",
    );
    assert!(h.remote.lease_connection.lock().is_none());
    assert!(
        renew_with_clock(&h.remote, &clock, OWNER_A, 1_000_000, &refuse)
            .await
            .unwrap()
    );
    assert!(h.remote.lease_connection.lock().is_some());
    h.fixture.expire_latest();
    assert!(
        renew_with_clock(&h.remote, &clock, OWNER_A, 1_000_000, &refuse)
            .await
            .unwrap()
    );
    assert_eq!(h.fixture.state.lock().expired_requests, 0);
    assert_eq!(h.fixture.requests(), 3);
    assert!(h.fixture.begin_sql().is_empty());
}

// Scale 1:1: TTL 20s, margin 5s, first renewal at 5s leaves 10s.
// Keeping actual 3s/4.8s delays ensures the old *real* 2s cap is what fails.
async fn lease_window_provider_case(writer_wait: bool) {
    let (path, local) = super::open_tmp_db("lease_window_provider");
    let instance = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let refuse = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let initial = crate::control::now_ms() - 5_000;
    assert!(
        claim_active_bot(&local, instance, initial, Arc::clone(&refuse))
            .await
            .unwrap()
    );
    let fixture = HranaFixture::start().await;
    let runtime = DbRuntime::new().unwrap();
    let backing = runtime
        .block_on(libsql::Builder::new_local(&path).build())
        .unwrap()
        .connect()
        .unwrap();
    let model = ProviderModel::new(
        if writer_wait {
            Duration::from_millis(300)
        } else {
            Duration::from_secs(3)
        },
        Duration::from_secs(5),
    );
    {
        let mut state = fixture.state.lock();
        state.backing = Some((runtime, backing));
        state.provider = Some(Arc::clone(&model));
    }
    let remote = fixture.db();
    remote.arm_writer_term(instance, local.leased_generation().unwrap());
    let began = Arc::new(tokio::sync::Semaphore::new(0));
    let writer = if writer_wait {
        let bulk = remote.clone();
        let began = Arc::clone(&began);
        Some(tokio::task::spawn_blocking(move || {
            bulk.with_conn_sync(move |conn| {
                let tx = conn.transaction_primary_write()?;
                began.add_permits(1);
                // 4.5s hold + 0.3s COMMIT request = about 4.8s owning the writer.
                std::thread::sleep(Duration::from_millis(4_500));
                tx.finish_read()
            })
        }))
    } else {
        None
    };
    if writer_wait {
        began.acquire().await.unwrap().forget();
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let started = std::time::Instant::now();
    let result = renew_active_bot(
        &remote,
        instance,
        crate::control::now_ms(),
        deadline,
        refuse,
    )
    .await;
    let renewal_elapsed = started.elapsed();
    if let Some(writer) = writer {
        writer.await.unwrap().unwrap();
    }
    assert!(
        matches!(result, Ok(true)),
        "healthy CAS must fit the 10s authority window: {result:?}"
    );
    if writer_wait {
        assert!(
            renewal_elapsed > Duration::from_secs(2),
            "writer test must exceed the old two-second cap"
        );
    }
    assert!(std::time::Instant::now() < deadline);
    let renewed = local
        .with_conn_sync(|conn| meta_string_conn(conn, "active_bot_lease"))
        .unwrap()
        .unwrap();
    let expiry = renewed.rsplit_once(' ').unwrap().1.parse::<i64>().unwrap();
    assert!(
        expiry > initial + ACTIVE_BOT_LEASE_TTL_MS,
        "confirmed authority extended durably"
    );
    if !writer_wait {
        assert_eq!(model.timeouts.load(Ordering::SeqCst), 0);
    }
    // Loaded hosts may push the holder over the 5s provider lifetime; a killed
    // holder also releases the writer and must allow the autocommit CAS through.
    eprintln!(
        "healthy CAS confirmed; authority extended; 10s window; writer_wait={writer_wait}; provider timeouts={}",
        model.timeouts.load(Ordering::SeqCst)
    );
    drop(remote);
    drop(fixture);
    drop(local);
    super::cleanup_db(&path);
}

#[tokio::test(flavor = "multi_thread")]
async fn lease_window_three_second_response_extends_authority() {
    lease_window_provider_case(false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn lease_window_four_point_eight_second_writer_extends_authority() {
    lease_window_provider_case(true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn stalled_snapshot_releases_lease_inside_ttl() {
    for prepared in [false, true] {
        let (h, clock, model) = TmpRemote::manual_provider(
            "lease_stalled_snapshot",
            Duration::ZERO,
            Duration::from_secs(5),
            Duration::from_secs(30),
            true,
        )
        .await;
        let refuse = Arc::new(AtomicBool::new(false));
        let initial = 1_000_000;
        assert!(
            claim_active_bot(&h.local, OWNER_A, initial, Arc::clone(&refuse))
                .await
                .unwrap()
        );
        let before = meta_val(&h.local, "active_bot_lease").unwrap();
        h.remote
            .arm_writer_term(OWNER_A, h.local.leased_generation().unwrap());

        let reader_model = Arc::clone(&model);
        let drive_deadlines = async {
            tokio::time::timeout(
                Duration::from_secs(2),
                h.fixture.wait_until(|s| s.statement_hung),
            )
            .await
            .expect("the snapshot cursor must reach the provider");
            let lease_wait = Duration::from_secs(1);
            let renewal = renew_active_bot(
                &h.remote,
                OWNER_A,
                initial + 1,
                clock.now().into_std() + lease_wait,
                Arc::clone(&refuse),
            );
            let expire_cas = async {
                h.fixture
                    .wait_until(|s| s.blocked_lease_requests == 1)
                    .await;
                clock.advance(lease_wait);
            };
            let (blocked, ()) = tokio::join!(renewal, expire_cas);
            let blocked = blocked.expect_err("a CAS blocked by the snapshot must fail");
            assert!(
                blocked
                    .to_string()
                    .contains("active-bot lease renewal timed out"),
                "{blocked:#}"
            );
            assert!(!is_database_operation_timeout(&blocked), "{blocked:#}");
            assert!(h.remote.lease_connection.lock().is_none());
            assert_eq!(meta_val(&h.local, "active_bot_lease").unwrap(), before);
            clock.advance(crate::db_compat::INTERACTIVE_READ_BUDGET - lease_wait);
        };
        let release = async {
            let mut snapshot = std::pin::pin!(h.remote.with_conn(move |conn| {
                let tx = conn.transaction_primary_snapshot()?;
                if prepared {
                    let mut stmt = tx.prepare("SELECT 1")?;
                    reader_model
                        .stall_select_cursor
                        .store(true, Ordering::SeqCst);
                    stmt.query_map((), |row| Ok(row.get::<i64>(0)?))?
                        .collect::<Result<Vec<_>>>()?;
                    tx.finish_read()
                } else {
                    reader_model
                        .stall_select_cursor
                        .store(true, Ordering::SeqCst);
                    tx.query_row("SELECT 1", (), |_| Ok(()))?;
                    Ok(())
                }
            }));
            tokio::select! {
                () = drive_deadlines => (),
                result = &mut snapshot => panic!("snapshot returned early: {result:?}"),
            }
            let error = tokio::time::timeout(Duration::from_secs(2), snapshot)
                .await
                .expect("stalled cursor must return when its read budget expires")
                .expect_err("the stalled query must fail on the read budget");
            assert!(is_database_operation_timeout(&error), "{error:#}");
            assert!(!error.to_string().contains("30s"), "{error:#}");
            assert!(model.transactions.lock().is_empty());
            assert!(
                h.fixture
                    .state
                    .lock()
                    .statements
                    .iter()
                    .any(|sql| sql.trim_end_matches(';').eq_ignore_ascii_case("ROLLBACK"))
            );
            assert_eq!(model.timeouts.load(Ordering::SeqCst), 0);
        };
        let ttl = Duration::from_millis(u64::try_from(ACTIVE_BOT_LEASE_TTL_MS).unwrap());
        tokio::time::timeout(ttl, async {
            tokio::time::timeout(Duration::from_secs(2), release)
                .await
                .expect("snapshot held the writer beyond its provider lifetime");
            let now = initial + i64::try_from(clock.elapsed().as_millis()).unwrap();
            assert!(
                renew_with_clock(&h.remote, &clock, OWNER_A, now, &refuse)
                    .await
                    .unwrap()
            );
            assert_eq!(
                meta_val(&h.local, "active_bot_lease").unwrap(),
                format!("{OWNER_A} {}", now + ACTIVE_BOT_LEASE_TTL_MS)
            );
            assert!(now > initial && now < initial + ACTIVE_BOT_LEASE_TTL_MS);
            assert!(h.remote.lease_connection.lock().is_some());
        })
        .await
        .expect("renewal must finish inside the original TTL");
        run_snapshot_id(&h.remote).expect("pool must accept a new snapshot");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn snapshot_rollback_budget_and_connection_reuse() {
    // 1. Fast rollback reuses the same pooled connection.
    {
        let fixture = HranaFixture::start().await;
        let db = fixture.db();
        let first = run_snapshot_id(&db).unwrap();
        let second = run_snapshot_id(&db).unwrap();
        assert_eq!(second, first);
        assert_eq!(db.connections.idle.lock().len(), 2);
    }

    // 2. Stalled rollback inside budget stops at INTERACTIVE_READ_BUDGET and discards connection.
    // 3. Stalled rollback after expired budget uses the 300ms short release and discards connection.
    for expired_before_finish in [false, true] {
        let fixture = HranaFixture::start().await;
        let db = fixture.db_with_operation_timeout(Duration::from_secs(30));
        let clock = install_clock(&db);
        let first_conn = Arc::new(Mutex::new(0usize));
        let record = Arc::clone(&first_conn);
        let (selected_tx, selected_rx) = std::sync::mpsc::channel();
        let (go_tx, go_rx) = std::sync::mpsc::channel();
        if expired_before_finish {
            fixture.state.lock().hang_rollback = true;
        }
        let snap_clock = Arc::clone(&clock);
        let call = spawn_write(db.clone(), move |conn| {
            *record.lock() = conn.pool_identity();
            let tx = conn.transaction_primary_snapshot()?;
            tx.query_row("SELECT 1", (), |_| Ok(()))?;
            if expired_before_finish {
                snap_clock.advance(crate::db_compat::INTERACTIVE_READ_BUDGET);
            } else {
                selected_tx.send(()).unwrap();
                go_rx.recv().unwrap();
            }
            tx.finish_read()
        });
        if !expired_before_finish {
            selected_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            fixture.state.lock().hang_rollback = true;
            go_tx.send(()).unwrap();
        }
        tokio::time::timeout(
            Duration::from_secs(2),
            fixture.wait_until(|s| s.rollback_started),
        )
        .await
        .expect("snapshot never sent ROLLBACK");
        if expired_before_finish {
            let last_tick = Duration::from_millis(1);
            clock.advance(Duration::from_millis(300) - last_tick);
            assert!(matches!(
                call.recv_timeout(Duration::from_millis(150)),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            ));
            clock.advance(last_tick);
        } else {
            assert!(call.try_recv().is_err());
            clock.advance(crate::db_compat::INTERACTIVE_READ_BUDGET + Duration::from_millis(50));
        }
        call.recv_timeout(Duration::from_secs(2))
            .expect("stalled ROLLBACK held finish_read open")
            .expect("a stalled ROLLBACK must not fail the collected snapshot");
        assert!(fixture.rollback_requests() >= 1);
        assert_eq!(db.connections.idle.lock().len(), 1);
        fixture.state.lock().hang_rollback = false;
        let stale = *first_conn.lock();
        let fresh = run_snapshot_id(&db).unwrap();
        assert_ne!(fresh, 0);
        assert_ne!(fresh, stale);
    }
}

fn open_remote_counted(fixture: &HranaFixture, read_only: bool) -> (Db, u64, u64) {
    let probe = Arc::new(StartupProbe::default());
    let _probe = enter_startup_probe(Some(Arc::clone(&probe)));
    let opts = DbOpenOptions {
        path: PathBuf::from("lease-resources"),
        url: fixture.url(),
        token: "test".into(),
        pool_size: 2,
        migrate: !read_only,
        read_only,
        default_prefix: String::new(),
        retention_days: 0,
    };
    let db = Db::open_with_bootstrap(&opts, |_| Ok(()), |_| Ok(())).unwrap();
    (db, probe.runtime_starts(), probe.connection_opens())
}

#[tokio::test(flavor = "multi_thread")]
async fn remote_constructor_lease_runtime_isolation_and_read_only() {
    let fixture = HranaFixture::start().await;
    let (read_only, ro_runtimes, ro_opens) = open_remote_counted(&fixture, true);
    assert_eq!((ro_runtimes, ro_opens), (1, 3));
    assert!(read_only.lease_runtime.is_none());
    assert!(read_only.lease_connection.lock().is_none());

    let (remote, rw_runtimes, rw_opens) = open_remote_counted(&fixture, false);
    assert_eq!((rw_runtimes, rw_opens), (2, 4));
    {
        let lease_rt = remote.lease_runtime.as_ref().expect("lease runtime");
        let lease = remote.lease_connection.lock();
        let lease_conn = lease.as_ref().expect("lease connection");
        assert!(lease_conn.runtime_same_owner(lease_rt));
        assert!(!lease_conn.runtime_same_owner(&remote.runtime));
        assert_eq!(
            lease_rt.operation_limit(),
            Some(crate::db_compat::INTERACTIVE_READ_BUDGET)
        );
        let idle = remote.connections.idle.lock();
        assert!(idle.iter().all(|c| c.runtime_same_owner(&remote.runtime)));
        assert!(idle.iter().all(|c| !c.runtime_same_owner(lease_rt)));
    }

    let requests = fixture.requests();
    let error = read_only.with_lease_conn(|_| Ok(())).await.unwrap_err();
    assert_eq!(error.to_string(), "read-only database cannot renew a lease");
    assert_eq!(fixture.requests(), requests);
    assert!(read_only.lease_connection.lock().is_none());

    let (path, local) = super::open_tmp_db("lease_runtime_local");
    let _cleanup = CleanupPath(path);
    {
        let lease_rt = local.lease_runtime.as_ref().expect("local lease runtime");
        let lease = local.lease_connection.lock();
        let lease_conn = lease.as_ref().expect("local lease connection");
        assert!(lease_conn.runtime_same_owner(&local.runtime));
        assert!(lease_conn.runtime_same_owner(lease_rt));
        assert_eq!(lease_rt.operation_limit(), None);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn launcher_window_three_second_response_renews() {
    let h = TmpRemote::sqlite("launcher_window_provider").await;
    let control = UpdateControl::from_application(&h.remote);
    control.arm_launcher_fence(OWNER_A);
    assert!(control.renew_launcher_fence().await.unwrap());
    let before = control.launcher_fence_deadline().unwrap();
    h.fixture.state.lock().provider = Some(ProviderModel::new(
        Duration::from_secs(3),
        Duration::from_secs(5),
    ));
    assert!(control.renew_launcher_fence_cas().await.unwrap());
    assert!(control.launcher_fence_deadline().unwrap() > before);
}

#[tokio::test(flavor = "multi_thread")]
async fn lease_window_expiry_and_late_completion() {
    let fixture = HranaFixture::start().await;
    let remote = fixture.db();
    let clock = install_lease_clock(&remote);
    remote.arm_writer_term(OWNER_A, 1);
    let refuse = Arc::new(AtomicBool::new(false));
    let window = Duration::from_secs(10);
    let deadline = clock.now().into_std() + window;
    clock.advance(window);
    assert_eq!(
        renew_active_bot(&remote, OWNER_A, 1_000_000, deadline, Arc::clone(&refuse))
            .await
            .unwrap_err()
            .to_string(),
        "active-bot lease authority window expired"
    );
    assert_eq!(fixture.requests(), 0);

    let queued = renew_active_bot(
        &remote,
        OWNER_A,
        1_000_001,
        clock.now().into_std() + window,
        Arc::clone(&refuse),
    );
    tokio::pin!(queued);
    {
        let _held = remote.lease_connection.lock();
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(queued.as_mut().poll(&mut cx).is_pending());
        clock.advance(window);
    }
    assert_eq!(
        queued.await.unwrap_err().to_string(),
        "lease CAS authority window expired"
    );
    assert_eq!(fixture.requests(), 0);

    let h = TmpRemote::sqlite("lease_applied_at_deadline").await;
    let initial = 1_000_000;
    assert!(
        claim_active_bot(&h.local, OWNER_A, initial, Arc::clone(&refuse))
            .await
            .unwrap()
    );
    h.remote
        .arm_writer_term(OWNER_A, h.local.leased_generation().unwrap());
    let clock = install_lease_clock(&h.remote);
    let window = Duration::from_secs(1);
    let deadline = clock.now().into_std() + window;
    clock.advance_at_operation("lease CAS", window);

    let error = renew_active_bot(&h.remote, OWNER_A, initial + 1, deadline, refuse)
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "active-bot lease renewal completed too late"
    );
    assert_eq!(clock.now().into_std(), deadline);
    assert_eq!(h.fixture.requests(), 1);
    assert_eq!(
        meta_val(&h.local, "active_bot_lease").unwrap(),
        format!("{OWNER_A} {}", initial + 1 + ACTIVE_BOT_LEASE_TTL_MS)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn lease_window_fast_connection_reset_recovers_before_deadline() {
    let (h, clock, _) = TmpRemote::manual_provider(
        "lease_reset_provider",
        Duration::from_millis(60),
        Duration::from_secs(5),
        Duration::from_secs(3),
        false,
    )
    .await;
    let refuse = Arc::new(AtomicBool::new(false));
    assert!(
        claim_active_bot(&h.local, OWNER_A, 1_000_000, Arc::clone(&refuse))
            .await
            .unwrap()
    );
    h.fixture.state.lock().reset_next_request = true;
    h.remote
        .arm_writer_term(OWNER_A, h.local.leased_generation().unwrap());
    let started = clock.now().into_std();
    let window = Duration::from_secs(10);
    let deadline = started + window;
    tokio::time::timeout(window / 2, async {
        let error = renew_active_bot(&h.remote, OWNER_A, 1_000_000, deadline, Arc::clone(&refuse))
            .await
            .unwrap_err();
        assert!(!is_database_operation_timeout(&error), "{error:#}");
        assert!(h.remote.lease_connection.lock().is_none());
        clock.advance(Duration::from_millis(100));
        assert!(
            renew_active_bot(&h.remote, OWNER_A, 1_000_100, deadline, refuse)
                .await
                .unwrap()
        );
        assert!(clock.now().into_std() - started < window / 2);
    })
    .await
    .expect("reset and reconnect must finish within half the authority window");
}

#[tokio::test(flavor = "multi_thread")]
async fn remote_runtime_outlives_temporary_callers_and_closes_idle_streams() {
    let fixture = HranaFixture::start().await;
    let db = fixture.db();
    let owner = db.runtime.clone();
    let expected_owner = owner.block_on(async { tokio::runtime::Handle::current().id() });
    let db = std::thread::spawn(move || {
        let caller = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        caller.block_on(async {
            db.with_conn_sync(|conn| {
                conn.query_row("SELECT 1", (), |row| {
                    assert_eq!(tokio::runtime::Handle::current().id(), expected_owner);
                    Ok(row.get::<i64>(0)?)
                })
            })
            .unwrap();
        });
        drop(caller);
        db
    })
    .join()
    .unwrap();
    assert_eq!(db.with_conn_sync(read_one).unwrap(), 1);
    std::thread::spawn(move || drop(db)).join().unwrap();
    wait_for_closes(&fixture).await;
    drop(owner);
}

#[tokio::test(flavor = "multi_thread")]
async fn remote_runtime_stream_errors_discard_connections_and_allow_reconnect() {
    for message in [
        "Received an invalid baton",
        "tried to send request while no runtime was available",
    ] {
        for prepared in [false, true] {
            let fixture = HranaFixture::start().await;
            let db = fixture.db();
            db.connections.idle.lock().truncate(1);
            let state = Arc::clone(&fixture.state);
            let error = db
                .with_conn(move |conn| {
                    let tx = conn.transaction_primary_snapshot()?;
                    let query = if prepared {
                        let mut stmt = tx.prepare("SELECT 1")?;
                        state.lock().fail_next_request = Some(message);
                        stmt.query_map((), |row| Ok(row.get::<i64>(0)?)).map(|_| ())
                    } else {
                        state.lock().fail_next_request = Some(message);
                        tx.query_row("SELECT 1", (), |_| Ok(()))
                    };
                    let finished = tx.finish_read();
                    query?;
                    finished
                })
                .await
                .expect_err("stream failure must reach the caller without replay");
            assert!(format!("{error:#}").contains(message));
            assert_eq!(fixture.rollback_requests(), 0);
            assert_eq!(db.connections.idle.lock().len(), 0);
            wait_for_closes(&fixture).await;
            assert_eq!(db.with_conn(read_one).await.unwrap(), 1);
        }

        let fixture = HranaFixture::start().await;
        let db = fixture.db();
        db.connections.idle.lock().truncate(1);
        let state = Arc::clone(&fixture.state);
        let value = db
            .with_conn(move |conn| {
                let tx = conn.transaction_primary_snapshot()?;
                let value = tx.query_row("SELECT 1", (), |row| Ok(row.get::<i64>(0)?))?;
                state.lock().fail_next_request = Some(message);
                tx.finish_read()?;
                Ok(value)
            })
            .await
            .expect("cleanup failure must not invalidate collected rows");
        assert_eq!(value, 1);
        assert_eq!(db.connections.idle.lock().len(), 0);
        assert_eq!(db.with_conn(read_one).await.unwrap(), 1);
    }
}

const PIPELINE_OWNER: &str = "pipelined-owner";

fn pipelined_commit_with(
    remote: &Db,
    state: &Arc<Mutex<HranaState>>,
    generation: i64,
    before_commit: impl FnOnce(&mut crate::db_compat::Transaction, &Arc<Mutex<HranaState>>)
    + Send
    + 'static,
) -> (Result<()>, usize) {
    let state = Arc::clone(state);
    remote
        .with_conn_sync(move |conn| {
            conn.set_expected_lease_owner(Some(PIPELINE_OWNER.to_owned()));
            conn.set_expected_writer_generation(Some(generation));
            let mut tx = conn.transaction_primary_write()?;
            tx.ensure_mutation_receipt()?;
            tx.execute_bounded(
                "INSERT INTO meta(key,value) VALUES('pipelined','written')",
                (),
                4096,
            )?;
            before_commit(&mut tx, &state);
            let before = state.lock().requests;
            let outcome = tx.commit();
            Ok((outcome, state.lock().requests - before))
        })
        .unwrap()
}

async fn pipelined_commit_fixture(label: &str, lease: &str, stored_generation: i64) -> TmpRemote {
    let h = TmpRemote::sqlite(label).await;
    h.local
        .with_conn(move |conn| {
            conn.set_expected_lease_owner(None);
            conn.execute_batch_bounded(
                &format!(
                    "CREATE TABLE guild_writer_epoch(singleton INTEGER PRIMARY KEY CHECK(singleton = 1), generation INTEGER NOT NULL CHECK(generation > 0)); INSERT INTO guild_writer_epoch VALUES(1, {stored_generation});"
                ),
                1 << 20,
            )
        })
        .await
        .unwrap();
    write_meta(&h.local, "active_bot_lease", lease).await;
    h
}

#[tokio::test(flavor = "multi_thread")]
async fn pipelined_commit_checks_keep_the_unbatched_outcome() {
    let now = crate::control::now_ms();
    for (name, lease, stored_generation, commits, batched, in_flight_advance) in [
        (
            "held lease",
            format!("{PIPELINE_OWNER} {}", now + 60_000),
            7,
            true,
            true,
            None,
        ),
        (
            "expired lease",
            format!("{PIPELINE_OWNER} {}", now - 1),
            7,
            false,
            false,
            None,
        ),
        (
            "foreign lease",
            format!("other-owner {}", now + 60_000),
            7,
            false,
            false,
            None,
        ),
        (
            "lease inside slack",
            format!("{PIPELINE_OWNER} {}", now + 1_000),
            7,
            true,
            false,
            None,
        ),
        (
            "rust-only spelling",
            format!("{PIPELINE_OWNER}  {} trailing", now + 60_000),
            7,
            true,
            false,
            None,
        ),
        (
            "raised writer epoch",
            format!("{PIPELINE_OWNER} {}", now + 60_000),
            8,
            false,
            false,
            None,
        ),
        (
            "slow check expires lease",
            format!("{PIPELINE_OWNER} {}", now + 2_500),
            7,
            false,
            false,
            Some(Duration::from_secs(3)),
        ),
    ] {
        let mut h =
            pipelined_commit_fixture("pipelined_commit_checks", &lease, stored_generation).await;
        if in_flight_advance.is_some() {
            h.remote = h.fixture.db_with_operation_timeout(Duration::from_secs(30));
        }
        let clock = ManualClock::with_epoch(Some(now));
        if let Some(delay) = in_flight_advance {
            clock.advance_at_operation("transaction commit checks", delay);
        }
        h.remote.runtime.install_manual_clock(Some(clock));
        let (outcome, requests) = pipelined_commit_with(&h.remote, &h.fixture.state, 7, |_, _| {});
        if commits {
            outcome.unwrap_or_else(|e| panic!("{name}: {e:#}"));
        } else {
            let error = outcome.expect_err(name);
            assert!(
                error
                    .downcast_ref::<crate::db_compat::ActiveBotLeaseRejected>()
                    .is_some(),
                "{name}: {error:#}"
            );
        }
        assert_eq!(meta_val(&h.local, "pipelined").is_some(), commits, "{name}");
        let statements = h.fixture.take_data_statements();
        let lease_reads = statements.iter().filter(|sql| is_lease_read(sql)).count();
        if batched {
            assert_eq!(requests, 2, "{name}: {statements:#?}");
            assert_eq!(lease_reads, 0, "{name}");
            assert!(
                statements
                    .iter()
                    .any(|sql| sql.starts_with("UPDATE mutation_receipts SET created_at"))
            );
        } else if in_flight_advance.is_none() {
            assert_eq!(lease_reads, 1, "{name}: the checks rerun one by one");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn non_guard_commit_check_errors_do_not_rerun() {
    let now = crate::control::now_ms();
    let lease = format!("{PIPELINE_OWNER} {}", now + 60_000);
    for (label, step_error, expected) in [
        ("rejected request", None, "fixture rejected the batch"),
        (
            "TRANSACTION_TIMEOUT",
            Some(("TRANSACTION_TIMEOUT", "Transaction timed out", false)),
            "Transaction timed out",
        ),
        (
            "SQLITE_FULL",
            Some(("SQLITE_FULL", "database or disk is full", true)),
            "database or disk is full",
        ),
        (
            "quoted path syntax error",
            Some((
                "SQLITE_ERROR",
                "near \"'jmodguard_commit_check'\": syntax error",
                true,
            )),
            "near \"'jmodguard_commit_check'\": syntax error",
        ),
    ] {
        let h = pipelined_commit_fixture("pipelined_commit_non_guard", &lease, 7).await;
        let (outcome, _) =
            pipelined_commit_with(&h.remote, &h.fixture.state, 7, move |_, state| {
                let mut s = state.lock();
                if let Some(err) = step_error {
                    s.fail_next_batch_step = Some(err);
                } else {
                    s.reject_next_multi_step_batch = Some("fixture rejected the batch");
                }
            });
        let error = outcome.expect_err(label);
        assert!(
            format!("{error:#}").contains(expected),
            "{label}: {error:#}"
        );
        assert!(meta_val(&h.local, "pipelined").is_none(), "{label}");
        assert!(
            h.fixture
                .state
                .lock()
                .reject_next_multi_step_batch
                .is_none()
        );
        let statements = h.fixture.take_statements();
        assert!(!has_lease_read(&statements), "{label}: {statements:#?}");
        if step_error.is_none() {
            assert!(
                !statements
                    .iter()
                    .any(|sql| sql.trim().to_ascii_uppercase().starts_with("COMMIT")),
                "COMMIT is never sent: {statements:#?}"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn commit_lease_probe_keeps_the_refresh_and_lease_check_before_it() {
    let now = crate::control::now_ms();
    let lease = format!("{PIPELINE_OWNER} {}", now + 60_000);
    for (stored_generation, commits) in [(7, true), (8, false)] {
        let h = pipelined_commit_fixture("pipelined_commit_probe", &lease, stored_generation).await;
        let seen_before_probe = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&seen_before_probe);
        let (outcome, requests) =
            pipelined_commit_with(&h.remote, &h.fixture.state, 7, move |tx, state| {
                let probe_state = Arc::clone(state);
                tx.set_commit_lease_probe(Some(Arc::new(move |commit| {
                    *seen.lock() = probe_state.lock().statements.clone();
                    commit()
                })));
            });
        assert_eq!(outcome.is_ok(), commits, "{outcome:?}");
        assert_eq!(meta_val(&h.local, "pipelined").is_some(), commits);
        let before_probe = seen_before_probe.lock().clone();
        assert!(
            before_probe
                .iter()
                .any(|sql| sql.starts_with("UPDATE mutation_receipts SET created_at"))
        );
        assert!(has_lease_read(&before_probe));
        assert!(
            !before_probe
                .iter()
                .any(|sql| sql.contains("guild_writer_epoch"))
        );
        if commits {
            assert_eq!(requests, 5);
        }
    }
}
