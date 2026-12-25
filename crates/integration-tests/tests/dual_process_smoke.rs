//! End-to-end smoke for the dual-process architecture (no Discord network).
//!
//! Runs the built bot and API executables against the same SQLite file.
#![cfg(test)]

fn tmp_db_path(label: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!(
        "jmodguard_smoke_{label}_{}_{}.db",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ))
}

fn service_bin(variable: &str) -> std::path::PathBuf {
    std::env::var_os(variable)
        .unwrap_or_else(|| panic!("set {variable} or run integration preflight"))
        .into()
}

async fn wait_status(
    path: &std::path::Path,
    expected: &str,
    child: &mut std::process::Child,
    log: &std::path::Path,
) {
    loop {
        let status = child.try_wait().unwrap();
        if std::fs::read_to_string(path).is_ok_and(|text| text == expected) {
            return;
        }
        if let Some(status) = status {
            let logged = std::fs::read_to_string(log).unwrap_or_default();
            panic!("probe exited {status} before {}:\n{logged}", path.display());
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
}

async fn wait_exit(child: &mut std::process::Child) -> std::process::ExitStatus {
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
}

/// Preflight builds each service independently, passes their executable paths
/// from Cargo's build messages, and runs this test with `--ignored`.
/// To run it directly, set `JMODGUARD_SMOKE_BOT_BIN` and
/// `JMODGUARD_SMOKE_API_BIN` to the two built executables.
#[tokio::test]
#[ignore = "needs the built jmodguard-bot and jmodguard-api binaries"]
async fn smoke_bot_and_api_executables_share_sqlite() {
    use std::process::{Command, Stdio};
    let root = tmp_db_path("os-process").with_extension("");
    std::fs::create_dir(&root).unwrap();
    let database = root.join("app.db");
    let config = root.join("config.toml");
    std::fs::write(
        &config,
        format!(
            "[db]\npath={:?}\npool_size=2\n[bot]\nowner_id=1\nconfig_poll_secs=1\ndefault_prefix='!'\ncontrol_bind='127.0.0.1:0'\n[web]\nbind='127.0.0.1:9'\nbase_url='http://127.0.0.1:9'\noauth_client_id='fixture'\noauth_client_secret='fixture'\n[log]\ndirectory=''\n",
            database.to_string_lossy()
        ),
    )
    .unwrap();
    let bot_bin = service_bin("JMODGUARD_SMOKE_BOT_BIN");
    let api_bin = service_bin("JMODGUARD_SMOKE_API_BIN");
    assert!(
        bot_bin.is_file(),
        "build jmodguard-bot before this test: {}",
        bot_bin.display()
    );
    assert!(
        api_bin.is_file(),
        "build jmodguard-api before this test: {}",
        api_bin.display()
    );
    struct Running {
        child: std::process::Child,
        root: std::path::PathBuf,
    }
    impl Drop for Running {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }
    let spawn =
        |bin: &std::path::Path, probe: &str, log: &std::path::Path, extra: &[(&str, &str)]| {
            let log_file = std::fs::File::create(log).unwrap();
            let mut cmd = Command::new(bin);
            cmd.env_clear()
                .env("JMODGUARD_CONFIG", &config)
                .env("JMODGUARD_CONTROL_SECRET", "x".repeat(32))
                .env("JMODGUARD_PROCESS_PROBE", probe)
                .env("JMODGUARD_PROBE_DIR", &root)
                .env("JMODGUARD_PROBE_GUILD", "55555")
                .stdout(Stdio::from(log_file.try_clone().unwrap()))
                .stderr(Stdio::from(log_file));
            for (key, value) in extra {
                cmd.env(key, value);
            }
            cmd.spawn().unwrap()
        };
    let bot_log = root.join("bot.log");
    let mut bot = Running {
        child: spawn(
            &bot_bin,
            "bot-cache",
            &bot_log,
            &[("JMODGUARD_PROBE_EXPECT", "!from-api")],
        ),
        root: root.clone(),
    };
    let api_log = root.join("api.log");
    let mut api = None;
    tokio::time::timeout(std::time::Duration::from_secs(60), async {
        wait_status(&root.join("bot-migrate"), "true", &mut bot.child, &bot_log).await;
        wait_status(&root.join("bot-ready"), "!", &mut bot.child, &bot_log).await;
        let child = spawn(
            &api_bin,
            "api-write",
            &api_log,
            &[("JMODGUARD_PROBE_PREFIX", "!from-api")],
        );
        let api = api.insert(Running {
            child,
            root: root.clone(),
        });
        wait_status(
            &api.root.join("api-migrate"),
            "false",
            &mut api.child,
            &api_log,
        )
        .await;
        wait_status(
            &api.root.join("api-wrote"),
            "!from-api",
            &mut api.child,
            &api_log,
        )
        .await;
        wait_status(
            &api.root.join("bot-refreshed"),
            "!from-api",
            &mut bot.child,
            &bot_log,
        )
        .await;
        let bot_status = wait_exit(&mut bot.child).await;
        let api_status = wait_exit(&mut api.child).await;
        assert!(bot_status.success(), "bot probe exited {bot_status}");
        assert!(api_status.success(), "api probe exited {api_status}");
    })
    .await
    .unwrap_or_else(|_| {
        let bot = std::fs::read_to_string(&bot_log).unwrap_or_default();
        let api = std::fs::read_to_string(&api_log).unwrap_or_default();
        panic!("timed out waiting for the bot and API probes\nbot: {bot}\napi: {api}");
    });
}
