//! Children of unsupported launchers idle with health up and never
//! take the writer lease. Revision 7 and a standalone start are not gated.
//! A guild store whose schema this build refuses is held the same way, not exited.
#![cfg(test)]
use jmodguard::db::SqlExecutor;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

struct Running {
    child: Child,
    output: Receiver<String>,
    log: String,
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn temp_root(label: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("bot-launcher-{label}-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn spawn(envs: &[(&str, &str)]) -> Running {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_jmodguard-bot"));
    cmd.env_clear()
        .env("JMODGUARD_CONFIG", "/no/such/jmodguard-config.toml")
        .env("JMODGUARD_LOG_LEVEL", "info")
        .env("JMODGUARD_LOG_DIRECTORY", "")
        .envs(envs.iter().copied())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    let (send, output) = mpsc::channel();
    pump(child.stdout.take().unwrap(), send.clone());
    pump(child.stderr.take().unwrap(), send);
    Running {
        child,
        output,
        log: String::new(),
    }
}

fn pump(pipe: impl Read + Send + 'static, send: Sender<String>) {
    std::thread::spawn(move || {
        for line in BufReader::new(pipe).lines().map_while(Result::ok) {
            if send.send(line).is_err() {
                break;
            }
        }
    });
}

impl Running {
    fn read_until(
        &mut self,
        limit: Duration,
        found: impl Fn(&str) -> bool,
    ) -> Result<(), RecvTimeoutError> {
        let start = Instant::now();
        while !found(&self.log) {
            let remaining = limit
                .checked_sub(start.elapsed())
                .ok_or(RecvTimeoutError::Timeout)?;
            let line = self.output.recv_timeout(remaining)?;
            self.log.push_str(&line);
            self.log.push('\n');
        }
        Ok(())
    }

    fn wait_log(&mut self, needle: &str, limit: Duration) -> &str {
        self.read_until(limit, |log| log.contains(needle))
            .unwrap_or_else(|error| panic!("waiting for {needle}: {error}\n{}", self.log));
        &self.log
    }
}

fn health_addr(log: &str) -> String {
    let start = log.find("health listener").expect(log);
    let http = log[start..].find("http://").unwrap() + start + "http://".len();
    let end = log[http..].find("/health").unwrap() + http;
    log[http..end].to_string()
}

fn get(addr: &str, path: &str) -> String {
    use std::io::Write;
    let result = (|| -> std::io::Result<String> {
        let mut stream = std::net::TcpStream::connect(addr)?;
        stream.set_read_timeout(Some(Duration::from_secs(2)))?;
        let request =
            format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n");
        stream.write_all(request.as_bytes())?;
        let mut body = String::new();
        stream.read_to_string(&mut body)?;
        Ok(body)
    })();
    result.unwrap_or_else(|error| panic!("health request to {addr}{path} failed: {error}"))
}

/// Wait for the child to exit after SIGTERM. A child still running after
/// `limit` is killed so the waiting thread ends, and the test fails.
fn wait_exit(running: &mut Running, limit: Duration, failure: &str) -> std::process::ExitStatus {
    let pid = running.child.id().to_string();
    let child = &mut running.child;
    let status = std::thread::scope(|scope| {
        let (exited, exit) = std::sync::mpsc::channel();
        scope.spawn(move || {
            let _ = exited.send(child.wait());
        });
        let status = exit.recv_timeout(limit);
        if status.is_err() {
            let _ = Command::new("kill").arg("-KILL").arg(&pid).status();
        }
        status
    });
    status.expect(failure).unwrap()
}

/// `Err` when the lease row cannot be read; a readable database with no lease is `Ok(false)`.
fn read_lease(path: &Path) -> Result<bool, String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let opts = jmodguard::db::DbOpenOptions {
            read_only: true,
            path: path.to_owned(),
            url: String::new(),
            token: String::new(),
            pool_size: 1,
            migrate: false,
            default_prefix: "!".into(),
            retention_days: 1,
        };
        let db = jmodguard::db::Db::open_with(opts).map_err(|error| format!("{error:#}"))?;
        db.with_conn(|conn| {
            let leases: i64 = conn.query_row(
                "SELECT COUNT(*) FROM meta WHERE key='active_bot_lease'",
                (),
                |row| Ok(row.get(0)?),
            )?;
            Ok(leases > 0)
        })
        .await
        .map_err(|error| format!("{error:#}"))
    })
}

#[test]
fn bot_startup_warns_once_when_legacy_retention_is_configured() {
    let root = temp_root("retention-warning");
    let config = root.join("config.toml");
    let warning = "bot.retention_days and JMODGUARD_RETENTION_DAYS are deprecated";
    for (toml, env, expected) in [
        ("", None, 0),
        ("", Some("  "), 0),
        ("retention_days = 7", None, 1),
        ("", Some("0"), 1),
        ("retention_days = 0", Some("100000"), 1),
    ] {
        std::fs::write(&config, format!("[bot]\n{toml}\n")).unwrap();
        let mut envs = vec![
            ("JMODGUARD_CONFIG", config.to_str().unwrap()),
            ("JMODGUARD_DISCORD_TOKEN", "dummy-token"),
            ("JMODGUARD_HEALTH_BIND", ""),
            ("JMODGUARD_LAUNCHER_REVISION", "0"),
        ];
        if let Some(value) = env {
            envs.push(("JMODGUARD_RETENTION_DAYS", value));
        }
        let mut running = spawn(&envs);
        // Stop at the launcher refusal so startup runs without a database or Discord.
        let log = running.wait_log(
            "this release requires launcher revision",
            Duration::from_secs(20),
        );
        assert_eq!(log.matches(warning).count(), expected, "{toml} {env:?}");
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn old_or_unknown_launcher_child_is_refused_without_readiness_and_exits_cleanly() {
    for revision in [
        None,
        Some("nope"),
        Some("0"),
        Some("3"),
        Some("4"),
        Some("5"),
        Some("6"),
    ] {
        let root = temp_root("rev2");
        let db_path = root.join("core.db");
        let ready_file = root.join("ready");
        let bind = std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, 0)).to_string();
        let mut envs = vec![
            ("JMODGUARD_DISCORD_TOKEN", "dummy-token"),
            ("JMODGUARD_DB_PATH", db_path.to_str().unwrap()),
            ("JMODGUARD_HEALTH_BIND", bind.as_str()),
            ("JMODGUARD_READY_FILE", ready_file.to_str().unwrap()),
            ("JMODGUARD_UPDATE_MAINTENANCE", "0"),
        ];
        if let Some(revision) = revision {
            envs.push(("JMODGUARD_LAUNCHER_REVISION", revision));
        }
        let mut running = spawn(&envs);
        running.wait_log(
            "this release requires launcher revision 7",
            Duration::from_secs(20),
        );
        let log = running.wait_log("health listener", Duration::from_secs(20));
        let addr = health_addr(log);
        let health = get(&addr, "/health");
        assert!(health.starts_with("HTTP/1.1 200"), "{health}");
        let ready = get(&addr, "/ready");
        assert!(ready.starts_with("HTTP/1.1 503"), "{ready}");
        assert!(running.child.try_wait().unwrap().is_none());
        assert!(
            !db_path.exists(),
            "a refused bot must not open the database"
        );
        assert!(
            !ready_file.exists(),
            "refusal must not claim Discord readiness"
        );
        assert!(
            Command::new("kill")
                .arg("-TERM")
                .arg(running.child.id().to_string())
                .status()
                .unwrap()
                .success()
        );
        let status = wait_exit(
            &mut running,
            Duration::from_secs(5),
            "refused child did not stop",
        );
        assert_eq!(
            status.code(),
            Some(0),
            "SIGTERM is an intentional clean exit"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}

fn assert_child_claims_lease(root: &Path, launcher_env: &[(&str, &str)]) {
    let db_path = root.join("core.db");
    // Hold the child's Discord HTTPS tunnel open without replying. A dummy-token
    // rejection must not release a valid lease before the parent can read it.
    let proxy = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
    let proxy_url = format!("http://{}", proxy.local_addr().unwrap());
    let mut envs = vec![
        ("JMODGUARD_DISCORD_TOKEN", "dummy-token"),
        ("JMODGUARD_DB_PATH", db_path.to_str().unwrap()),
        ("JMODGUARD_HEALTH_BIND", "127.0.0.1:0"),
        ("HTTPS_PROXY", proxy_url.as_str()),
    ];
    envs.extend_from_slice(launcher_env);
    let mut running = spawn(&envs);
    let log = running.wait_log("database ready", Duration::from_secs(20));
    assert!(!log.contains("requires launcher revision"));
    let log = running.wait_log("active-bot lease held", Duration::from_secs(10));
    assert!(
        read_lease(&db_path).expect("the claimed lease row must be readable"),
        "child did not claim the writer lease\n{log}"
    );
    drop(running);
}

#[test]
fn revision_seven_launcher_child_starts_and_claims_the_lease() {
    let root = temp_root("rev7");
    assert_child_claims_lease(
        &root,
        &[
            ("JMODGUARD_READY_FILE", root.join("ready").to_str().unwrap()),
            ("JMODGUARD_UPDATE_MAINTENANCE", "0"),
            ("JMODGUARD_LAUNCHER_REVISION", "7"),
        ],
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn standalone_bot_without_launcher_markers_is_not_gated() {
    let root = temp_root("standalone");
    assert_child_claims_lease(&root, &[]);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn guild_store_ahead_of_the_build_is_held_once_not_exited_for_a_launcher_restart() {
    use jmodguard::db::guild_data::{GuildDataStore, GuildStoreOptions, SCHEMA_VERSION};
    use jmodguard::db::guild_stores::{StoreId, StorePolicy, StoreRegistration};

    let root = temp_root("store-ahead");
    let db_path = root.join("core.db");
    let store_id = StoreId::new();
    let store_path = root.join("core.db.guild.db");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        // The core database is created by the bot; only the store is pre-built, then
        // stamped with a version newer than this build, as a newer release would leave it.
        let options = GuildStoreOptions {
            read_only: false,
            path: store_path.clone(),
            url: String::new(),
            token: String::new(),
            pool_size: 2,
        };
        drop(
            GuildDataStore::initialize(
                options,
                StoreRegistration::for_test(store_id.clone(), StorePolicy::Shared),
            )
            .unwrap(),
        );
        let conn = libsql::Builder::new_local(&store_path)
            .build()
            .await
            .unwrap()
            .connect()
            .unwrap();
        conn.execute_batch("PRAGMA user_version = 99")
            .await
            .unwrap();
    });
    let ready_file = root.join("ready");
    let bind = std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, 0)).to_string();
    let mut running = spawn(&[
        ("JMODGUARD_DISCORD_TOKEN", "dummy-token"),
        ("JMODGUARD_DB_PATH", db_path.to_str().unwrap()),
        ("JMODGUARD_HEALTH_BIND", bind.as_str()),
        ("JMODGUARD_READY_FILE", ready_file.to_str().unwrap()),
        ("JMODGUARD_UPDATE_MAINTENANCE", "0"),
        ("JMODGUARD_LAUNCHER_REVISION", "7"),
    ]);
    let log = running.wait_log("bot held without the writer lease", Duration::from_secs(20));
    assert!(
        log.contains("unsupported guild-store schema")
            && log.contains(store_id.as_str())
            && log.contains("schema version 99")
            && log.contains(&format!("expects {SCHEMA_VERSION};")),
        "{log}"
    );
    let addr = health_addr(running.wait_log("health listener", Duration::from_secs(20)));
    assert!(get(&addr, "/health").starts_with("HTTP/1.1 200"));
    assert!(get(&addr, "/ready").starts_with("HTTP/1.1 503"));
    // A held child keeps its output open and never announces shutdown. Observe
    // the entire original hold interval before checking its PID and durable state.
    assert_eq!(
        running.read_until(Duration::from_millis(500), |log| log
            .contains("bot process stopped")),
        Err(RecvTimeoutError::Timeout),
        "held child stopped early\n{}",
        running.log
    );
    assert!(
        running.child.try_wait().unwrap().is_none(),
        "a refused store must hold the child, not exit for a launcher restart"
    );
    assert!(
        !ready_file.exists(),
        "the launcher reads this file as readiness; a held child must not write it"
    );
    assert!(
        !read_lease(&db_path).expect("the lease row must be readable to prove it is absent"),
        "the held bot must not claim the lease"
    );
    assert!(
        Command::new("kill")
            .arg("-TERM")
            .arg(running.child.id().to_string())
            .status()
            .unwrap()
            .success()
    );
    let status = wait_exit(
        &mut running,
        Duration::from_secs(5),
        "held child did not stop",
    );
    assert_eq!(status.code(), Some(0));
    let _ = std::fs::remove_dir_all(&root);
}
