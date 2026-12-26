//! Loopback Hrana checks for the pooled remote connection lifecycle.
//! Requests traverse libSQL's actual HTTP client and cursor implementation.

use super::super::*;
use crate::db_compat::ManualClock;
use hyper::service::{make_service_fn, service_fn};
use hyper::{Body, Request, Response, Server, StatusCode};
use serde_json::{Value as Json, json};
use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::sync::atomic::AtomicBool;
use tokio::sync::{Notify, OwnedMutexGuard};

/// What happens to the next request that has a matching statement.
enum Fault {
    /// Set `hung` and hold the request until the test sets `released`.
    Hang,
    Status(StatusCode, &'static str),
    /// The provider ends the transaction and rejects the stream from then on.
    Timeout,
}

/// A provider with one core writer, a delay per request and a transaction
/// lifetime. The actual statements execute on real SQLite.
#[derive(Default)]
struct HranaState {
    drop_next_commit_response: bool,
    fail_next_cas: bool,
    reset_next_request: bool,
    /// Used by the next request with a statement that starts with the prefix.
    fault: Option<(&'static str, Fault)>,
    stall_primary_reads: bool,
    hung: bool,
    released: bool,
    next_baton: usize,
    /// Streams up to this one have expired.
    expired_through: usize,
    expired_requests: usize,
    requests: usize,
    read_begins: usize,
    blocked_lease_requests: usize,
    closes: usize,
    timeouts: usize,
    begin_sql: Vec<String>,
    statements: Vec<String>,
    progress: Arc<Notify>,
    backing: Option<(DbRuntime, libsql::Connection)>,
    writer: Arc<tokio::sync::Mutex<()>>,
    transactions: HashMap<usize, (OwnedMutexGuard<()>, Duration)>,
    timed_out: HashSet<usize>,
    delay: Duration,
    limit: Duration,
    clock: ProviderClock,
    committed_durations: Vec<Duration>,
    before_next_receipt: Option<Box<dyn FnOnce() + Send>>,
    client_delays: Option<ClientDelays>,
}

struct ClientDelays {
    clock: Arc<ManualClock>,
    requests: Vec<(&'static str, Duration)>,
}

#[derive(Clone)]
enum ProviderClock {
    Wall(std::time::Instant),
    Modeled(Arc<Mutex<Duration>>),
    Manual(Arc<ManualClock>),
}

impl Default for ProviderClock {
    fn default() -> Self {
        Self::Wall(std::time::Instant::now())
    }
}

impl ProviderClock {
    fn now(&self) -> Duration {
        match self {
            Self::Wall(started) => started.elapsed(),
            Self::Manual(clock) => clock.elapsed(),
            Self::Modeled(elapsed) => *elapsed.lock(),
        }
    }

    async fn charge(&self, delay: Duration) {
        match self {
            Self::Wall(_) if delay.is_zero() => {}
            Self::Wall(_) => tokio::time::sleep(delay).await,
            Self::Manual(clock) => clock.advance(delay),
            Self::Modeled(elapsed) => *elapsed.lock() += delay,
        }
    }
}

impl HranaState {
    fn roll_back(&mut self, baton: usize) {
        if let Some(_writer) = self.transactions.remove(&baton) {
            let (runtime, conn) = self.backing.as_ref().unwrap();
            runtime.block_on(conn.execute("ROLLBACK", ())).unwrap();
        }
    }

    fn execute_steps(&mut self, steps: &[Json]) -> (Vec<Json>, Vec<Json>) {
        let (mut results, mut errors) = (Vec::<Json>::new(), Vec::new());
        for step in steps {
            let runs = match step["condition"]["type"].as_str() {
                None => true,
                Some("ok") => {
                    let prev = step["condition"]["step"].as_u64().unwrap();
                    !results[usize::try_from(prev).unwrap()].is_null()
                }
                Some(other) => panic!("unsupported batch condition: {other}"),
            };
            let (result, error) = if !runs {
                (Json::Null, Json::Null)
            } else {
                match self.execute(&step["stmt"]) {
                    Ok(result) => (result, Json::Null),
                    Err(error) => {
                        let busy =
                            matches!(&error, libsql::Error::SqliteFailure(c, _) if c & 0xff == 5);
                        let code = if busy { "SQLITE_BUSY" } else { "SQLITE_ERROR" };
                        (Json::Null, step_error(code, &error.to_string()))
                    }
                }
            };
            results.push(result);
            errors.push(error);
        }
        (results, errors)
    }

    fn execute(&mut self, stmt: &Json) -> libsql::Result<Json> {
        let sql = stmt["sql"].as_str().unwrap();
        self.statements.push(sql.to_owned());
        let args: Vec<_> = stmt["args"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|arg| match arg["type"].as_str().unwrap() {
                "integer" => {
                    libsql::Value::Integer(arg["value"].as_str().unwrap().parse().unwrap())
                }
                "text" => libsql::Value::Text(arg["value"].as_str().unwrap().to_owned()),
                "null" => libsql::Value::Null,
                other => panic!("unsupported fixture parameter: {other}"),
            })
            .collect();
        let (runtime, conn) = self.backing.as_ref().unwrap();
        runtime.block_on(async {
            let prepared = conn.prepare(sql).await?;
            let cols: Vec<_> = prepared
                .columns()
                .into_iter()
                .map(|col| json!({"name": col.name(), "decltype": col.decl_type()}))
                .collect();
            let mut values = Vec::new();
            let mut affected = 0;
            if cols.is_empty() {
                affected = prepared.execute(args).await?;
            } else {
                let mut rows = prepared.query(args).await?;
                while let Some(row) = rows.next().await? {
                    let value = |i| match row.get_value(i).unwrap() {
                        libsql::Value::Integer(n) => {
                            json!({"type": "integer", "value": n.to_string()})
                        }
                        libsql::Value::Text(v) => json!({"type": "text", "value": v}),
                        libsql::Value::Null => json!({"type": "null"}),
                        other => panic!("unsupported fixture value: {other:?}"),
                    };
                    values.push((0..row.column_count()).map(value).collect::<Vec<_>>());
                }
            }
            Ok(json!({"cols": cols, "rows": values, "affected_row_count": affected, "last_insert_rowid": null}))
        })
    }
}

fn step_error(code: &str, message: &str) -> Json {
    json!({"message": message, "code": code})
}

fn cursor_resp(baton: usize, results: &[Json], errors: &[Json]) -> Response<Body> {
    let mut lines = vec![json!({"baton": baton.to_string()}).to_string()];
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
        Self::start_with(
            Path::new(":memory:"),
            Duration::ZERO,
            Duration::MAX,
            ProviderClock::default(),
        )
        .await
    }

    async fn start_with(
        path: &Path,
        delay: Duration,
        limit: Duration,
        clock: ProviderClock,
    ) -> Self {
        let runtime = DbRuntime::new().unwrap();
        let backing = runtime
            .block_on(libsql::Builder::new_local(path).build())
            .unwrap()
            .connect()
            .unwrap();
        let state = Arc::new(Mutex::new(HranaState {
            backing: Some((runtime, backing)),
            delay,
            limit,
            clock,
            ..Default::default()
        }));
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let service_state = Arc::clone(&state);
        let make_service = make_service_fn(move |_| {
            let state = Arc::clone(&service_state);
            async move {
                Ok::<_, Infallible>(service_fn(move |request| {
                    let state = Arc::clone(&state);
                    async move {
                        if std::mem::take(&mut state.lock().reset_next_request) {
                            Err(std::io::Error::from(std::io::ErrorKind::ConnectionReset))
                        } else {
                            Ok(respond(request, state).await)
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
        path: &Path,
        delay: Duration,
        limit: Duration,
    ) -> (Self, Db) {
        let fixture = Self::start_with(path, delay, limit, ProviderClock::default()).await;
        let db = fixture.db();
        (fixture, db)
    }

    /// Account for each Hrana round trip without charging host scheduling to
    /// the provider lifetime. Paired databases can share one elapsed clock.
    pub(in crate::db) async fn modeled_latency_database(
        path: &Path,
        delay: Duration,
        limit: Duration,
        elapsed: Arc<Mutex<Duration>>,
    ) -> (Self, Db) {
        let clock = ProviderClock::Modeled(elapsed);
        let fixture = Self::start_with(path, delay, limit, clock).await;
        let db = fixture.db();
        (fixture, db)
    }

    pub(in crate::db) fn assert_committed_within_lifetime(&self, expected: usize) {
        let state = self.state.lock();
        assert_eq!(state.timeouts, 0);
        assert!(state.transactions.is_empty());
        assert_eq!(state.committed_durations.len(), expected);
        for duration in &state.committed_durations {
            assert!(
                *duration >= state.delay,
                "latency must actually be injected"
            );
            assert!(*duration < state.limit, "transaction took {duration:?}");
        }
    }

    fn db(&self) -> Db {
        self.db_with_operation_timeout(Duration::from_secs(3))
    }

    pub(in crate::db) fn delay_client_requests(
        &self,
        db: &Db,
        requests: Vec<(&'static str, Duration)>,
    ) -> Arc<ManualClock> {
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

    /// Take an unmigrated local handle and point its pool and lease connection
    /// at this server.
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
        let connect = |runtime: &DbRuntime| {
            Connection::from_database(Arc::clone(&database), runtime.clone()).unwrap()
        };
        let options = super::db_options(Path::new(":memory:"), true);
        let mut db = Db::open_with_bootstrap(&options, |_| Ok(()), |_| Ok(())).unwrap();
        let pool = Arc::get_mut(&mut db.connections).unwrap();
        pool.idle = Mutex::new(vec![connect(&runtime), connect(&runtime)]);
        pool.database = Arc::clone(&database);
        pool.runtime = runtime.clone();
        pool.remote = true;
        db.remote = true;
        db.runtime = runtime;
        db.lease_connection = Arc::new(Mutex::new(Some(connect(&lease_runtime))));
        db.lease_runtime = Some(lease_runtime);
        db._database = database;
        db.permit_timeout = Some(Duration::from_secs(3));
        db
    }

    fn fault(&self, statement: &'static str, fault: Fault) {
        self.state.lock().fault = Some((statement, fault));
    }

    fn release(&self) {
        let mut state = self.state.lock();
        state.released = true;
        state.progress.notify_waiters();
    }

    fn rollback_requests(&self) -> usize {
        let state = self.state.lock();
        let rollbacks = state
            .statements
            .iter()
            .filter(|s| s.starts_with("ROLLBACK"));
        rollbacks.count()
    }

    pub(in crate::db) fn immediate_begins(&self) -> usize {
        self.state
            .lock()
            .begin_sql
            .iter()
            .filter(|sql| sql.contains("IMMEDIATE"))
            .count()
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

    pub(in crate::db) fn take_statements(&self) -> Vec<String> {
        std::mem::take(&mut self.state.lock().statements)
    }

    pub(in crate::db) fn read_begins(&self) -> usize {
        self.state.lock().read_begins
    }

    async fn wait_until(&self, flag: impl Fn(&HranaState) -> bool) {
        wait_until(&self.state, flag).await;
    }
}

async fn wait_until(state: &Mutex<HranaState>, flag: impl Fn(&HranaState) -> bool) {
    let progress = Arc::clone(&state.lock().progress);
    loop {
        let notified = progress.notified();
        if flag(&state.lock()) {
            return;
        }
        notified.await;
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

/// The steps of a batch, or the request itself when it holds one statement.
fn steps(request: &Json) -> &[Json] {
    let steps = request["batch"]["steps"].as_array();
    steps.map_or(std::slice::from_ref(request), Vec::as_slice)
}

/// A pipeline holds a list of requests. A cursor request is one batch.
fn requests(input: &Json) -> &[Json] {
    let requests = input["requests"].as_array();
    requests.map_or(std::slice::from_ref(input), Vec::as_slice)
}

fn statements(input: &Json) -> Vec<String> {
    let steps = requests(input).iter().flat_map(steps);
    steps.map(statement_sql).collect()
}

fn statement_sql(step: &Json) -> String {
    let sql = step["stmt"]["sql"].as_str().unwrap_or("");
    sql.trim().to_ascii_uppercase()
}

async fn respond(request: Request<Body>, state: Arc<Mutex<HranaState>>) -> Response<Body> {
    let path = request.uri().path().to_owned();
    let bytes = hyper::body::to_bytes(request.into_body()).await.unwrap();
    let input: Json = serde_json::from_slice(&bytes).unwrap();
    if path == "/v3/pipeline"
        && let Some(begin) = statements(&input).iter().find(|sql| {
            sql.starts_with("BEGIN") && (sql.contains("DEFERRED") || sql.contains("READONLY"))
        })
    {
        let stalled = {
            let mut state = state.lock();
            state.read_begins += 1;
            state.progress.notify_waiters();
            // The provider may send READONLY to a replica, which still answers.
            state.stall_primary_reads && begin.contains("DEFERRED")
        };
        if stalled {
            std::future::pending::<()>().await;
        }
    }
    let sqls = statements(&input);
    let has = |prefix: &str| sqls.iter().any(|sql| sql.starts_with(prefix));

    let fault = state.lock().fault.take_if(|(prefix, _)| has(prefix));
    let mut fault = fault.map(|(_, fault)| fault);
    if let Some(Fault::Status(status, message)) = fault {
        return body(status, message);
    }
    if let Some(Fault::Hang) = fault {
        {
            let mut state = state.lock();
            state.hung = true;
            state.progress.notify_waiters();
        }
        wait_until(&state, |s| s.released).await;
    }

    let (baton, clock, delay, drop_response, before_receipt) = {
        let mut state = state.lock();
        state.requests += 1;
        let baton = match input["baton"].as_str() {
            Some(baton) => baton.parse().unwrap(),
            None => {
                state.next_baton += 1;
                state.next_baton
            }
        };
        if baton <= state.expired_through {
            state.expired_requests += 1;
            let error = step_error("STREAM_EXPIRED", "The stream has expired due to inactivity");
            return body(StatusCode::BAD_REQUEST, error.to_string());
        }
        let clock = state.clock.clone();
        if let Some(delays) = &mut state.client_delays {
            // A describe request has its SQL outside a statement.
            let described = requests(&input)[0]["sql"]
                .as_str()
                .map(str::to_ascii_uppercase);
            let sql = described.as_ref().unwrap_or(&sqls[0]);
            if let Some(index) = delays.requests.iter().position(|(p, _)| sql.starts_with(p)) {
                let (_, delay) = delays.requests.remove(index);
                delays.clock.advance(delay);
                if let ProviderClock::Modeled(elapsed) = &clock {
                    *elapsed.lock() += delay;
                }
            }
        }
        let drop = has("COMMIT") && std::mem::take(&mut state.drop_next_commit_response);
        let receipt = sqls[0].starts_with("INSERT INTO MUTATION_RECEIPTS");
        let write = receipt.then(|| state.before_next_receipt.take()).flatten();
        (baton, clock, state.delay, drop, write)
    };
    if let Some(write) = before_receipt {
        tokio::task::spawn_blocking(write).await.unwrap();
    }
    clock.charge(delay).await;

    let mut responses = Vec::new();
    let mut open_baton = Some(baton.to_string());
    for request in requests(&input) {
        let steps = steps(request);
        let sql = statement_sql(&steps[0]);
        if request["type"] == "close" {
            let mut state = state.lock();
            state.roll_back(baton);
            state.closes += 1;
            state.progress.notify_waiters();
            open_baton = None;
            responses.push(json!({"type": "close"}));
            continue;
        }
        if request["type"] == "describe" {
            responses.push(json!({"type": "describe", "result": {
                "params": [],
                "cols": [{"name": "value", "decltype": "INTEGER"}],
                "is_explain": false,
                "is_readonly": true
            }}));
            continue;
        }
        if sql.is_empty() {
            let owns = state.lock().transactions.contains_key(&baton);
            responses.push(json!({"type": "get_autocommit", "is_autocommit": !owns}));
            continue;
        }
        let error = {
            let mut state = state.lock();
            let started = state.transactions.get(&baton).map(|(_, start)| *start);
            let expired = started.is_some_and(|start| clock.now() - start > state.limit);
            let failed_cas =
                sql.starts_with("UPDATE META") && std::mem::take(&mut state.fail_next_cas);
            let timeout = fault.take_if(|fault| matches!(fault, Fault::Timeout));
            if expired || failed_cas || timeout.is_some() {
                state.roll_back(baton);
                state.timed_out.insert(baton);
                state.timeouts += 1;
            }
            if state.timed_out.contains(&baton) {
                Some(step_error("TRANSACTION_TIMEOUT", "Transaction timed out"))
            } else {
                None
            }
        };
        let (results, errors) = match error {
            Some(error) => (vec![Json::Null], vec![error]),
            None => execute(&state, baton, &sql, steps, &clock).await,
        };
        if path == "/v3/cursor" {
            return cursor_resp(baton, &results, &errors);
        }
        responses.push(
            json!({"type": "batch", "result": {"step_results": results, "step_errors": errors}}),
        );
    }
    if drop_response {
        let (sender, response) = Body::channel();
        sender.abort();
        return body(StatusCode::OK, response);
    }
    let results: Vec<_> = responses
        .iter()
        .map(|response| json!({"type": "ok", "response": response}))
        .collect();
    body(
        StatusCode::OK,
        json!({"baton": open_baton, "results": results}).to_string(),
    )
}

/// Autocommit statements hold the writer for just their execution. BEGIN
/// retains it on that stream, and a competing stream waits for it.
async fn execute(
    state: &Mutex<HranaState>,
    baton: usize,
    sql: &str,
    steps: &[Json],
    clock: &ProviderClock,
) -> (Vec<Json>, Vec<Json>) {
    let (owned, writer) = {
        let state = state.lock();
        let owned = state.transactions.contains_key(&baton);
        (owned, Arc::clone(&state.writer))
    };
    let mut permit = None;
    if !owned {
        if sql.starts_with("UPDATE META")
            && sql.contains("'ACTIVE_BOT_LEASE'")
            && writer.try_lock().is_err()
        {
            let mut state = state.lock();
            state.blocked_lease_requests += 1;
            state.progress.notify_waiters();
        }
        permit = Some(writer.lock_owned().await);
    }
    let mut state = state.lock();
    let results = state.execute_steps(steps);
    let open = !state.backing.as_ref().unwrap().1.is_autocommit();
    if open && let Some(permit) = permit {
        state.begin_sql.push(sql.to_owned());
        state.transactions.insert(baton, (permit, clock.now()));
    } else if !open
        && let Some((_, start)) = state.transactions.remove(&baton)
        && !sql.starts_with("ROLLBACK")
    {
        state.committed_durations.push(clock.now() - start);
    }
    results
}

const OWNER_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const OWNER_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

struct TmpRemote {
    remote: Db,
    fixture: HranaFixture,
    local: Db,
    path: PathBuf,
}

impl Drop for TmpRemote {
    fn drop(&mut self) {
        super::cleanup_db(&self.path);
    }
}

impl TmpRemote {
    async fn sqlite(label: &str) -> Self {
        Self::delayed(label, Duration::ZERO, Duration::MAX).await
    }

    async fn delayed(label: &str, delay: Duration, limit: Duration) -> Self {
        let (path, local) = super::open_tmp_db(label);
        let (fixture, remote) = HranaFixture::delayed_database(&path, delay, limit).await;
        Self {
            remote,
            fixture,
            local,
            path,
        }
    }

    async fn modeled(label: &str, delay: Duration, limit: Duration) -> Self {
        let h = Self::delayed(label, delay, limit).await;
        h.fixture.state.lock().clock = ProviderClock::Modeled(Arc::default());
        h
    }

    /// The provider and the lease connection share the returned clock.
    async fn manual(
        label: &str,
        delay: Duration,
        limit: Duration,
        timeout: Duration,
    ) -> (Self, Arc<ManualClock>) {
        let mut h = Self::delayed(label, delay, limit).await;
        h.remote = h.fixture.db_with_operation_timeout(timeout);
        let clock = install_lease_clock(&h.remote);
        h.fixture.state.lock().clock = ProviderClock::Manual(Arc::clone(&clock));
        (h, clock)
    }

    /// Give OWNER_A the lease and arm the remote handle with it.
    async fn claim(&self, now_ms: i64) -> Arc<AtomicBool> {
        let refuse = Arc::new(AtomicBool::new(false));
        assert!(
            claim_active_bot(&self.local, OWNER_A, now_ms, Arc::clone(&refuse))
                .await
                .unwrap()
        );
        self.remote
            .arm_writer_term(OWNER_A, self.local.leased_generation().unwrap());
        refuse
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
    tokio::time::timeout(Duration::from_secs(2), fixture.wait_until(|s| s.closes > 0))
        .await
        .expect("discarded stream must close on its owner");
}

/// False when the timed-out opens do not enter their short release.
async fn wait_open_releases(db: &Db, count: u64) -> bool {
    let limit = std::time::Instant::now() + Duration::from_secs(2);
    while db.runtime.open_release_count() < count {
        if std::time::Instant::now() >= limit {
            return false;
        }
        tokio::task::yield_now().await;
    }
    true
}

fn assert_op_timeout(error: &anyhow::Error, needle: &str) {
    assert!(is_database_operation_timeout(error), "{error:#}");
    assert!(error.to_string().contains(needle), "{error:#}");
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

async fn advised_claim_fallback_fixture(label: &str) -> (TmpRemote, BotAction) {
    let mut h = TmpRemote::modeled(label, Duration::ZERO, Duration::from_secs(10)).await;
    h.remote = h.fixture.db_with_operation_timeout(Duration::from_secs(5));
    enroll_guild(&h.local, 10, 1).await.unwrap();
    let action = enqueue_test_action(&h.local, 100, 20).await;
    (h, action)
}

fn invalidate_advised_claim_snapshot(h: &TmpRemote, id: &str) {
    let path = h.path.clone();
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
        h.fixture.fault("BEGIN IMMEDIATE", Fault::Hang);

        let (result, releasing) = {
            let claim = claim_advised_bot_action(&h.remote, 100);
            tokio::pin!(claim);
            tokio::select! {
                result = &mut claim => panic!("claim returned before fallback BEGIN: {result:?}"),
                hung = tokio::time::timeout(Duration::from_secs(2), h.fixture.wait_until(|s| s.hung)) => {
                    if hung.is_err() {
                        h.fixture.release();
                    }
                    hung.expect("fallback BEGIN was not sent");
                }
            }
            clock.advance(write_limit - spent);
            let releasing = wait_open_releases(&h.remote, 1).await;
            h.fixture.release();
            (claim.await, releasing)
        };
        assert!(
            releasing,
            "fallback BEGIN must give up at the original write deadline"
        );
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
async fn fresh_remote_schema_reconciles_a_lost_migration_commit_response() {
    let fixture = HranaFixture::start().await;
    let db = fixture.db();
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

    h.fixture.fault("COMMIT", Fault::Timeout);
    let error = add_enrolled_badwords(&h.remote, scope.clone(), "sample", None)
        .await
        .expect_err("a rejected commit with no receipt must fail");
    assert_eq!(h.fixture.state.lock().timeouts, 1);
    assert!(is_remote_interactive_timeout(&error), "{error:#}");
    assert!(!is_database_commit_indeterminate(&error), "{error:#}");
    assert!(list_badwords(&h.local, 10).await.unwrap().is_empty());

    h.remote = h.fixture.db();
    h.fixture.fault("COMMIT", Fault::Timeout);
    h.fixture.drop_next_commit_response();
    let error = add_enrolled_badwords(&h.remote, scope.clone(), "sample", None)
        .await
        .expect_err("a lost response after a rolled-back COMMIT must fail");
    assert_eq!(h.fixture.state.lock().timeouts, 2);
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

#[tokio::test(start_paused = true)]
async fn primary_stall_defers_pooled_reads_and_recovers_while_lease_retries() {
    let mut h = TmpRemote::sqlite("primary_outage").await;
    h.remote = h.fixture.db_with_operation_timeout(Duration::from_secs(7));
    let refuse = h.claim(crate::control::now_ms()).await;
    let other = h.remote.clone();
    let launcher = UpdateControl::from_application(&h.remote);
    launcher.arm_launcher_fence(OWNER_B);
    assert!(launcher.renew_launcher_fence().await.unwrap());
    let launcher_deadline = launcher.launcher_fence_deadline().unwrap();
    let clock = install_clock(&h.remote);
    h.fixture.state.lock().stall_primary_reads = true;
    let expire_reads = async {
        h.fixture.wait_until(|s| s.read_begins == 2).await;
        clock.advance(crate::db_compat::INTERACTIVE_READ_BUDGET);
        assert!(
            wait_open_releases(&h.remote, 2).await,
            "stalled read never entered short release"
        );
        clock.advance(Duration::from_secs(1));
        h.remote.runtime.install_manual_clock(None);
    };
    let started = tokio::time::Instant::now().into_std();
    let (snapshot, versions, ()) = tokio::join!(
        get_primary_versions(&h.remote),
        get_primary_versions(&other),
        expire_reads
    );
    for error in [snapshot.unwrap_err(), versions.unwrap_err()] {
        assert!(is_database_operation_timeout(&error), "{error:#}");
        assert!(
            error.to_string().ends_with("timed out after 4s"),
            "{error:#}"
        );
    }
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

    h.fixture.state.lock().stall_primary_reads = false;
    tokio::time::advance(Duration::from_secs(5)).await;
    let (probe_owner, contender) =
        tokio::join!(h.remote.with_conn(|_| Ok(())), other.with_conn(|_| Ok(())));
    assert_ne!(probe_owner.is_ok(), contender.is_ok());
    assert_eq!(h.fixture.read_begins(), 3);
    assert_eq!(
        get_primary_versions(&h.remote).await.unwrap(),
        get_primary_versions(&h.local).await.unwrap()
    );
}

async fn read_primary_fixture(db: &Db) -> Result<()> {
    db.with_conn(|conn| {
        let tx = conn.transaction_primary_snapshot()?;
        tx.query_row("SELECT 1", (), |_| Ok(()))?;
        tx.finish_read()
    })
    .await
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

#[tokio::test(flavor = "multi_thread")]
async fn abandoned_write_releases_the_connection_for_the_next_writer() {
    let fixture = HranaFixture::start().await;
    let db = fixture.db();
    let held = Arc::clone(&db.permits).acquire_owned().await.unwrap();
    fixture.fault("COMMIT", Fault::Hang);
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
    fixture.wait_until(|s| s.hung).await;
    cancel_tx.send(()).unwrap();
    first.await.unwrap();
    tokio::time::timeout(
        Duration::from_secs(2),
        fixture.wait_until(|s| {
            s.statements.iter().any(|sql| sql.starts_with("ROLLBACK")) && s.transactions.is_empty()
        }),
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
async fn lease_renewal_survives_provider_bulk_writer() {
    let (h, clock) = TmpRemote::manual(
        "lease_provider_contention",
        Duration::from_millis(60),
        Duration::from_millis(550),
        Duration::from_secs(3),
    )
    .await;
    let initial = 1_000_000;
    let refuse = h.claim(initial).await;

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
    {
        let state = h.fixture.state.lock();
        assert_eq!(state.timeouts, 0);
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
    super::cleanup_db(&path);
    assert!(matches!(renewed, Ok(Ok(true))), "{renewed:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn lease_extend_only_and_cas_fences_local_and_remote() {
    for use_remote in [false, true] {
        let h = TmpRemote::sqlite("lease_extend_only").await;
        let db = if use_remote { &h.remote } else { &h.local }.clone();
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
                meta_val(&h.local, "active_bot_lease").unwrap(),
                meta_val(&h.local, "active_bot_generation").unwrap(),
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
        let later = if use_remote {
            h.fixture.db()
        } else {
            Db::open(&h.path, 2).unwrap()
        };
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
        h.local
            .with_conn(|conn| {
                conn.execute_rows("INSERT INTO meta VALUES('restore_fence','1')", (), 1)?;
                Ok(())
            })
            .await
            .unwrap();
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
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_lease_cas_discards_and_recreates_the_dedicated_stream() {
    let h = TmpRemote::sqlite("lease_cas_stream").await;
    let refuse = h.claim(1_000_000).await;
    let clock = install_lease_clock(&h.remote);
    h.fixture.state.lock().fail_next_cas = true;
    let error = renew_with_clock(&h.remote, &clock, OWNER_A, 1_000_000, &refuse)
        .await
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("TRANSACTION_TIMEOUT"),
        "{error:#}"
    );
    assert!(h.remote.lease_connection.lock().is_none());
    assert!(
        renew_with_clock(&h.remote, &clock, OWNER_A, 1_000_000, &refuse)
            .await
            .unwrap()
    );
    assert!(h.remote.lease_connection.lock().is_some());
    {
        let mut state = h.fixture.state.lock();
        state.expired_through = state.next_baton;
    }
    assert!(
        renew_with_clock(&h.remote, &clock, OWNER_A, 1_000_000, &refuse)
            .await
            .unwrap()
    );
    let state = h.fixture.state.lock();
    assert_eq!(state.expired_requests, 0);
    assert_eq!(state.requests, 3);
    assert!(state.begin_sql.is_empty());
}

// Scale 1:1: TTL 20s, margin 5s, first renewal at 5s leaves 10s.
// Keeping actual 3s/4.8s delays ensures the old *real* 2s cap is what fails.
async fn lease_window_provider_case(writer_wait: bool) {
    let delay = Duration::from_millis(if writer_wait { 300 } else { 3_000 });
    let h = TmpRemote::delayed("lease_window_provider", delay, Duration::from_secs(5)).await;
    let initial = crate::control::now_ms() - 5_000;
    let refuse = h.claim(initial).await;
    let mut writer = None;
    if writer_wait {
        let bulk = h.remote.clone();
        let (began, wait) = tokio::sync::oneshot::channel();
        writer = Some(tokio::task::spawn_blocking(move || {
            bulk.with_conn_sync(move |conn| {
                let tx = conn.transaction_primary_write()?;
                began.send(()).unwrap();
                // 4.5s hold + 0.3s COMMIT request = about 4.8s owning the writer.
                std::thread::sleep(Duration::from_millis(4_500));
                tx.finish_read()
            })
        }));
        wait.await.unwrap();
    }
    let started = std::time::Instant::now();
    let deadline = started + Duration::from_secs(10);
    let now = crate::control::now_ms();
    let result = renew_active_bot(&h.remote, OWNER_A, now, deadline, refuse).await;
    let renewal_elapsed = started.elapsed();
    if let Some(writer) = writer {
        writer.await.unwrap().unwrap();
    }
    assert!(
        matches!(result, Ok(true)),
        "healthy CAS must fit the 10s authority window: {result:?}"
    );
    if writer_wait {
        // Loaded hosts may push the holder over the 5s provider lifetime; a killed
        // holder also releases the writer and must allow the autocommit CAS through.
        assert!(
            renewal_elapsed > Duration::from_secs(2),
            "writer test must exceed the old two-second cap"
        );
    } else {
        assert_eq!(h.fixture.state.lock().timeouts, 0);
    }
    assert!(std::time::Instant::now() < deadline);
    let renewed = meta_val(&h.local, "active_bot_lease").unwrap();
    let expiry = renewed.rsplit_once(' ').unwrap().1.parse::<i64>().unwrap();
    assert!(
        expiry > initial + ACTIVE_BOT_LEASE_TTL_MS,
        "confirmed authority extended durably"
    );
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
        let (h, clock) = TmpRemote::manual(
            "lease_stalled_snapshot",
            Duration::ZERO,
            Duration::from_secs(5),
            Duration::from_secs(30),
        )
        .await;
        h.remote
            .runtime
            .install_manual_clock(Some(Arc::clone(&clock)));
        let initial = 1_000_000;
        let refuse = h.claim(initial).await;
        let before = meta_val(&h.local, "active_bot_lease").unwrap();
        let state = Arc::clone(&h.fixture.state);
        let stall_select = move || state.lock().fault = Some(("SELECT 1", Fault::Hang));
        let drive_deadlines = async {
            tokio::time::timeout(Duration::from_secs(2), h.fixture.wait_until(|s| s.hung))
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
                    stall_select();
                    stmt.query_map((), |row| Ok(row.get::<i64>(0)?))?
                        .collect::<Result<Vec<_>>>()?;
                    tx.finish_read()
                } else {
                    stall_select();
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
            assert!(h.fixture.rollback_requests() > 0);
            let state = h.fixture.state.lock();
            assert!(state.transactions.is_empty());
            assert_eq!(state.timeouts, 0);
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
        h.remote
            .with_conn_sync(|conn| {
                let tx = conn.transaction_primary_snapshot()?;
                tx.query_row("SELECT 1", (), |_| Ok(()))?;
                tx.finish_read()
            })
            .expect("pool must accept a new snapshot");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn launcher_window_three_second_response_renews() {
    let h = TmpRemote::sqlite("launcher_window_provider").await;
    let control = UpdateControl::from_application(&h.remote);
    control.arm_launcher_fence(OWNER_A);
    assert!(control.renew_launcher_fence().await.unwrap());
    let before = control.launcher_fence_deadline().unwrap();
    {
        let mut state = h.fixture.state.lock();
        state.delay = Duration::from_secs(3);
        state.limit = Duration::from_secs(5);
    }
    assert!(control.renew_launcher_fence_cas().await.unwrap());
    assert!(control.launcher_fence_deadline().unwrap() > before);
}

#[tokio::test(flavor = "multi_thread")]
async fn lease_window_fast_connection_reset_recovers_before_deadline() {
    let (h, clock) = TmpRemote::manual(
        "lease_reset_provider",
        Duration::from_millis(60),
        Duration::from_secs(5),
        Duration::from_secs(3),
    )
    .await;
    let refuse = h.claim(1_000_000).await;
    h.fixture.state.lock().reset_next_request = true;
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
                        state.lock().fault =
                            Some(("", Fault::Status(StatusCode::BAD_REQUEST, message)));
                        stmt.query_map((), |row| Ok(row.get::<i64>(0)?)).map(|_| ())
                    } else {
                        state.lock().fault =
                            Some(("", Fault::Status(StatusCode::BAD_REQUEST, message)));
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
                state.lock().fault = Some(("", Fault::Status(StatusCode::BAD_REQUEST, message)));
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
