//! Real supervisor, OCI extraction, SQLite operation state and reaped OS children.
//! Tiny ELF fixtures stand in for Discord/application work; their readiness and
//! exit behavior are real, while the test explicitly simulates a future migration.
use super::*;
use crate::signature::signature_rejection_phrase;
use crate::signature::signature_tag_for_digest;
use crate::signing_fixture::{BadSignature, SigningKeyChoice, signing as test_signing};
use axum::{Router, body::Body, extract::State, http::Uri, response::Response, routing::get};
use db::{Db, DbOpenOptions, SqlExecutor, params};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

async fn object(State(objects): State<Arc<HashMap<String, Vec<u8>>>>, uri: Uri) -> Response {
    match objects.get(uri.path().rsplit('/').next().unwrap_or("")) {
        Some(bytes) => Response::new(Body::from(bytes.clone())),
        None => Response::builder().status(404).body(Body::empty()).unwrap(),
    }
}

fn image(objects: &mut HashMap<String, Vec<u8>>, role: &str, binary: &[u8]) -> ComponentRelease {
    image_with_inventory_hash(objects, role, binary, None)
}

fn image_with_inventory_hash(
    objects: &mut HashMap<String, Vec<u8>>,
    role: &str,
    binary: &[u8],
    component_hash: Option<&str>,
) -> ComponentRelease {
    let config = serde_json::to_vec(&json!({"architecture":"amd64","os":"linux","config":{"Labels":{
        "org.opencontainers.image.revision":"c".repeat(40), "io.jmodguard.release-id":"paired-fixture"
    }}})).unwrap();
    let mut layer = Vec::new();
    {
        let mut tar = tar::Builder::new(&mut layer);
        let name = format!("usr/local/bin/jmodguard-{role}");
        let hash = sha256_hex(binary);
        let component_hash = component_hash.unwrap_or(&hash);
        let inventory =
            format!("{component_hash}  bin/jmodguard-{role}\n{hash}  bin/jmodguard-launcher\n");
        for (path, bytes) in [
            (name.as_str(), binary),
            ("usr/local/bin/jmodguard-launcher", binary),
            (
                "usr/local/share/jmodguard/files.sha256",
                inventory.as_bytes(),
            ),
        ] {
            let mut header = tar::Header::new_gnu();
            header.set_size(bytes.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            tar.append_data(&mut header, path, bytes).unwrap();
        }
        tar.finish().unwrap();
    }
    let digest = |bytes: &[u8]| format!("sha256:{}", sha256_hex(bytes));
    let config_hash = digest(&config);
    let layer_hash = digest(&layer);
    let manifest = serde_json::to_vec(&json!({"schemaVersion":2,
        "config":{"mediaType":"application/vnd.oci.image.config.v1+json","digest":config_hash,"size":config.len()},
        "layers":[{"mediaType":"application/vnd.oci.image.layer.v1.tar","digest":layer_hash,"size":layer.len()}]
    })).unwrap();
    let manifest_hash = digest(&manifest);
    objects.insert(config_hash, config);
    objects.insert(layer_hash, layer);
    objects.insert(manifest_hash.clone(), manifest);
    test_signing().sign(
        objects,
        role,
        &manifest_hash,
        &crate::signing_fixture::signature_not_after_far_future(),
        SigningKeyChoice::Current,
    );
    ComponentRelease {
        component: role.into(),
        channel: "latest".into(),
        release_id: "paired-fixture".into(),
        source_sha: "c".repeat(40),
        published_at: "2026-10-01T00:00:00Z".into(),
        image: format!("ghcr.io/jatmn/jmodguard-{role}"),
        digest: manifest_hash,
        min_schema: db::CORE_SCHEMA_VERSION + 1,
        max_schema: db::CORE_SCHEMA_VERSION + 1,
        result_schema: db::CORE_SCHEMA_VERSION + 1,
        min_api: 1,
        max_api: 1,
        launcher_protocol: 1,
        launcher: Some(db::LauncherCompatibility {
            revision: db::LAUNCHER_REVISION,
            min_revision: db::REQUIRED_LAUNCHER_REVISION,
        }),
        base_abi: "debian-bookworm-amd64".into(),
        upgrade: Some(db::UpgradeCompatibility {
            control_protocol: db::UPDATE_CONTROL_PROTOCOL,
            min_core: 15,
            min_guild: 1,
            guild_schema: db::guild_data::SCHEMA_VERSION + 1,
        }),
    }
}

fn complete_exit_code(raw: &str) -> Option<i32> {
    if !raw.ends_with('\n') {
        return None;
    }
    let text = raw.trim();
    if text.is_empty() {
        return None;
    }
    Some(text.parse().expect("exit-code record is not an integer"))
}

fn exit_code_bytes(code: impl std::fmt::Display) -> String {
    format!("{code}\n")
}

fn publish_exit_code_sync(path: &std::path::Path, code: impl std::fmt::Display) {
    let pending = path.with_extension("tmp");
    std::fs::write(&pending, exit_code_bytes(&code)).unwrap();
    std::fs::rename(&pending, path).unwrap();
}

/// The child fixture reads its root and role name from a trailer appended to
/// its own executable, so one compiled program serves every case while each
/// (root, name) copy keeps a distinct artifact digest.
const CHILD: &str = r#"
use std::io::{Read, Seek, Write};
use std::sync::atomic::{AtomicBool, Ordering};
static STOP: AtomicBool = AtomicBool::new(false);
extern "C" fn stop(_: i32) { STOP.store(true, Ordering::SeqCst); }
unsafe extern "C" { fn signal(sig: i32, handler: extern "C" fn(i32)) -> usize; }
fn complete_exit_code(raw: &str) -> Option<i32> {
    if !raw.ends_with('\n') {
        return None;
    }
    let text = raw.trim();
    if text.is_empty() {
        return None;
    }
    Some(text.parse().expect("exit-code record is not an integer"))
}
fn identity() -> (std::path::PathBuf, String) {
    let mut image = std::fs::File::open("/proc/self/exe").unwrap();
    let mut length = [0; 4];
    image.seek(std::io::SeekFrom::End(-4)).unwrap();
    image.read_exact(&mut length).unwrap();
    let length = u32::from_le_bytes(length);
    let mut trailer = vec![0; length as usize];
    image.seek(std::io::SeekFrom::End(-4 - i64::from(length))).unwrap();
    image.read_exact(&mut trailer).unwrap();
    let trailer = String::from_utf8(trailer).unwrap();
    let (root, name) = trailer.rsplit_once('\n').unwrap();
    (root.into(), name.to_owned())
}
fn main() {
    unsafe { signal(15, stop); }
    let (root, name) = identity();
    let (root, name) = (root.as_path(), name.as_str());
    let maintenance = std::env::var("JMODGUARD_UPDATE_MAINTENANCE").as_deref() == Ok("1");
    let event = |suffix: &str| {
        let mut log = std::fs::OpenOptions::new().create(true).append(true).open(root.join("events")).unwrap();
        log.write_all(format!("{name}.{suffix}\n").as_bytes()).unwrap();
    };
    // Optional real maintenance socket for outage liveness regressions.
    let maintenance_listener = if maintenance && root.join(format!("bind-maintenance-{name}")).exists() {
        let bind = std::fs::read_to_string(root.join(format!("bind-maintenance-{name}"))).unwrap();
        let listener = std::net::TcpListener::bind(bind.trim()).unwrap();
        listener.set_nonblocking(true).unwrap();
        let ready = std::path::PathBuf::from(std::env::var("JMODGUARD_READY_FILE").unwrap());
        let pending = ready.with_extension("tmp");
        std::fs::write(&pending, listener.local_addr().unwrap().to_string()).unwrap();
        std::fs::rename(pending, ready).unwrap();
        Some(listener)
    } else { None };
    if !maintenance {
        event("start");
        let _health = if root.join(format!("bind-health-{name}")).exists() {
            let bind = std::fs::read_to_string(root.join(format!("bind-health-{name}"))).unwrap();
            let listener = std::net::TcpListener::bind(&bind).unwrap();
            let bound = root.join(format!("health-bound-{name}"));
            let pending = bound.with_extension("tmp");
            std::fs::write(&pending, listener.local_addr().unwrap().to_string()).unwrap();
            std::fs::rename(pending, bound).unwrap();
            while !root.join(format!("exit-code-{name}")).exists() && !STOP.load(Ordering::SeqCst) {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            Some(listener)
        } else { None };
        if let Ok(mut raw) = std::fs::read_to_string(root.join(format!("exit-code-{name}"))) {
            if let Some(code) = complete_exit_code(&raw) {
                std::process::exit(code);
            } else {
                event("exit-partial");
                let incomplete_start = std::time::Instant::now();
                let wait_for_complete = std::env::var_os("JMODGUARD_TEST_WAIT_FOR_EXIT_CODE").is_some();
                while !STOP.load(Ordering::SeqCst)
                    && (wait_for_complete || incomplete_start.elapsed() < std::time::Duration::from_millis(200))
                {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                    match std::fs::read_to_string(root.join(format!("exit-code-{name}"))) {
                        Ok(updated) => {
                            raw = updated;
                            if let Some(code) = complete_exit_code(&raw) {
                                std::process::exit(code);
                            }
                            event("exit-partial");
                        }
                        Err(_) => break,
                    }
                }
            }
        }
        if root.join(format!("fail-{name}")).exists() {
            std::fs::write(std::env::var("JMODGUARD_READY_FILE").unwrap(), "stale marker").unwrap();
            std::process::exit(7);
        }
        while root.join(format!("hold-{name}-ready")).exists() && !STOP.load(Ordering::SeqCst) { std::thread::sleep(std::time::Duration::from_millis(5)); }
        if STOP.load(Ordering::SeqCst) { event("stop"); return; }
        // The supervisor may start the dependent child as soon as the marker exists.
        event("ready");
        std::fs::write(std::env::var("JMODGUARD_READY_FILE").unwrap(), "ready").unwrap();
    }
    while !STOP.load(Ordering::SeqCst) {
        if let Some(listener) = &maintenance_listener
            && let Ok((mut stream, _)) = listener.accept()
        {
            stream.set_read_timeout(Some(std::time::Duration::from_secs(1))).unwrap();
            let mut request = [0; 1024];
            let _ = stream.read(&mut request);
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
        }
        if !maintenance && let Ok(raw) = std::fs::read_to_string(root.join(format!("exit-code-{name}"))) {
            if let Some(code) = complete_exit_code(&raw) {
                std::process::exit(code);
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    if !maintenance {
        event("stopping");
        while root.join(format!("hold-{name}-stop")).exists() { std::thread::sleep(std::time::Duration::from_millis(5)); }
        event("stop");
    }
}
"#;

/// Compiles a fixture program once per source text and returns the binary.
/// Separate test processes started from this test executable share the cache
/// beside it; a file lock lets one process compile while the others wait.
fn compiled_fixture(source: &str) -> PathBuf {
    let cache = std::env::current_exe()
        .unwrap()
        .parent()
        .unwrap()
        .join("controller-test-fixtures");
    std::fs::create_dir_all(&cache).unwrap();
    let key = sha256_hex(source.as_bytes());
    let binary = cache.join(&key);
    if binary.exists() {
        return binary;
    }
    let lock = std::fs::File::create(cache.join(format!("{key}.lock"))).unwrap();
    lock.lock().unwrap();
    if !binary.exists() {
        let code = cache.join(format!("fixture_{key}.rs"));
        let pending = cache.join(format!("{key}.tmp"));
        std::fs::write(&code, source).unwrap();
        let output = std::process::Command::new("rustc")
            .args(["--edition=2024", "-C", "debuginfo=0", "-o"])
            .arg(&pending)
            .arg(&code)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        std::fs::rename(&pending, &binary).unwrap();
    }
    binary
}

/// Publishes an executable copy of fixture bytes at `path`.
async fn install_fixture(path: &Path, image: &[u8]) {
    use std::os::unix::fs::PermissionsExt;
    let pending = path.with_extension("fixture-tmp");
    tokio::fs::write(&pending, image).await.unwrap();
    tokio::fs::set_permissions(&pending, std::fs::Permissions::from_mode(0o755))
        .await
        .unwrap();
    tokio::fs::rename(&pending, path).await.unwrap();
}

async fn executable(root: &Path, name: &str) -> PathBuf {
    let path = root.join(name);
    let compiled = tokio::task::spawn_blocking(|| compiled_fixture(CHILD))
        .await
        .unwrap();
    let mut image = tokio::fs::read(compiled).await.unwrap();
    let identity = format!("{}\n{name}", root.to_str().unwrap());
    image.extend_from_slice(identity.as_bytes());
    image.extend_from_slice(&u32::try_from(identity.len()).unwrap().to_le_bytes());
    install_fixture(&path, &image).await;
    path
}

/// Publish an exit code by renaming a complete `{code}\n` record onto the path
/// the fixture child polls.
async fn publish_exit_code(path: impl AsRef<std::path::Path>, code: impl std::fmt::Display) {
    let path = path.as_ref();
    let pending = path.with_extension("tmp");
    tokio::fs::write(&pending, exit_code_bytes(&code))
        .await
        .unwrap();
    tokio::fs::rename(&pending, path).await.unwrap();
}

fn controller(
    role: &str,
    baked: PathBuf,
    registry: Registry,
    control: UpdateControl,
    root: &Path,
) -> Supervisor {
    Supervisor {
        role: role.into(),
        base_sha: "b".repeat(40),
        base_abi: "debian-bookworm-amd64".into(),
        enabled: true,
        launcher_revision: db::LAUNCHER_REVISION,
        baked,
        baked_compatibility: db::BakedCompatibility::compiled(&"b".repeat(40)),
        registry,
        control,
        instance: format!("{:032x}", rand::random::<u128>()),
        child_watch: None,
        running: None,
        restart: RestartPolicy::default(),
        restart_target: None,
        restart_intent: RestartIntent::Stopped,
        exit_accounting: ExitAccounting::Unaccounted,
        maintenance: None,
        health: None,
        health_bind: None,
        exit_control_gate: None,
        readiness_error_gate: None,
        before_idle_gate: None,
        before_spawn_gate: None,
        after_idle_gate: None,
        staging: root.join(format!("staged-{role}")),
        prepared: None,
        standby: None,
        rejected_candidate: None,
        persisted_candidate_digest: None,
        rejection_lookup: RejectionLookup::Unread,
        fail_rejected_lookups: 0,
        fail_rejected_candidate_write: false,
        rollback: None,
        pending_failure: None,
        pending_boot_mismatch: std::collections::VecDeque::new(),
        boot_receipts: ReceiptBackoff::default(),
        baked_fallback_installed: None,
        pending_startup: Vec::new(),
        activation_receipts: ReceiptBackoff::default(),
        startup_link_down_since: None,
        readiness_receipt: ReadinessReceipt::Pending,
        last_observed: None,
        core_migration_wait: None,
    }
}

async fn restart(service: &mut Supervisor) {
    service.stop_application().await.unwrap();
    service.end_idle().await.unwrap();
    let _ = tokio::fs::remove_dir_all(&service.staging).await;
    service.prepared = None;
    service.instance = format!("{:032x}", rand::random::<u128>());
    service.standby = None;
    service.rejected_candidate = None;
    service.persisted_candidate_digest = None;
    service.rollback = None;
    service.pending_failure = None;
    service.clear_pending_boot_mismatch();
    service.baked_fallback_installed = None;
    service.pending_startup.clear();
    service.activation_receipts.attempt = 0;
    service.activation_receipts.schedule = ReceiptSchedule::Ready;
    service.restart_intent = RestartIntent::Stopped;
    service.restart_target = None;
}

async fn tick_after_ready(service: &mut Supervisor) {
    wait_for_ready_file(service).await;
    assert!(!service.tick().await.unwrap());
}

async fn advanced_upgrade(
    control: &UpdateControl,
    previous: &db::ServiceUpgrade,
) -> db::ServiceUpgrade {
    let next = control.upgrade().await.unwrap().unwrap();
    assert_ne!(
        serde_json::to_value(previous).unwrap(),
        serde_json::to_value(&next).unwrap(),
        "paired ticks made no progress"
    );
    next
}

async fn tick_pair_member(service: &mut Supervisor) {
    if service.running.is_some() && service.readiness_receipt == ReadinessReceipt::Pending {
        wait_for_ready_file(service).await;
    }
    assert!(!service.tick().await.unwrap());
}

#[tokio::test]
async fn paired_processes_restore_across_every_phase_and_recover_forward_after_failure() {
    let root =
        std::env::temp_dir().join(format!("paired-processes-{:032x}", rand::random::<u128>()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let old_bot = executable(&root, "old-bot").await;
    let old_api = executable(&root, "old-api").await;
    let new_bot = executable(&root, "new-bot").await;
    let new_api = executable(&root, "new-api").await;
    let mut objects = HashMap::new();
    let mut bot_release = image(
        &mut objects,
        "bot",
        &tokio::fs::read(new_bot).await.unwrap(),
    );
    let mut api_release = image(
        &mut objects,
        "api",
        &tokio::fs::read(new_api).await.unwrap(),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let registry = Registry::new(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new()
                .fallback(get(object))
                .with_state(Arc::new(objects)),
        )
        .await
        .unwrap();
    });
    let path = root.join("core.db");
    let db = Db::open(&path, 2).unwrap();
    let opts = DbOpenOptions {
        read_only: false,
        path,
        url: String::new(),
        token: String::new(),
        pool_size: 2,
        migrate: false,
        default_prefix: "!".into(),
        retention_days: 1,
    };
    let control = UpdateControl::open(&opts).unwrap().unwrap();
    // Reproduce the reported pre-baseline lockout: persisted managed image
    // labels say schema15, although the bot already migrated the real DB to16.
    // Reloading the fixed base images must adopt their baked baseline once.
    for target in [&bot_release, &api_release] {
        let mut legacy = target.clone();
        legacy.upgrade = None;
        legacy.min_schema = 15;
        legacy.max_schema = 15;
        legacy.result_schema = 15;
        control
            .checked(
                &legacy.component,
                "latest",
                Some(legacy.clone()),
                None,
                now(),
            )
            .await
            .unwrap();
        db::request_component_install(&db, &legacy.component, &legacy.digest, now())
            .await
            .unwrap();
        let seen = ComponentObservation {
            source_sha: "a".repeat(40),
            executable_sha256: "b".repeat(64),
            admin_sha256: None,
            base_image_sha: "a".repeat(40),
            started_at: now(),
            min_schema: 15,
            max_schema: 15,
            api_capability: 1,
            self_update_enabled: true,
            base_abi: "debian-bookworm-amd64".into(),
            guild_schema: None,
            update_protocol: 0,
            launcher_revision: 0,
            baked_launcher_revision: 0,
        };
        control
            .running(&legacy.component.clone(), Some(legacy), seen, now())
            .await
            .unwrap();
    }
    let mut bot = controller("bot", old_bot, registry.clone(), control.clone(), &root);
    let mut api = controller("api", old_api, registry, control.clone(), &root);
    let delayed_baked = root.join("hold-old-bot-ready");
    tokio::fs::write(&delayed_baked, "wait").await.unwrap();
    bot.tick().await.unwrap();
    api.tick().await.unwrap();
    bot.running.as_mut().unwrap().started_at = now() - READY_TIMEOUT.as_secs() as i64 - 1;
    assert!(
        !bot.report_ready().await.unwrap(),
        "baked startup has no replacement deadline"
    );
    assert!(
        bot.running
            .as_mut()
            .unwrap()
            .child
            .try_wait()
            .unwrap()
            .is_none()
    );
    tokio::fs::remove_file(delayed_baked).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        tick_after_ready(&mut bot).await;
        tick_after_ready(&mut api).await;
        assert_eq!(bot.readiness_receipt, ReadinessReceipt::Recorded);
        assert_eq!(api.readiness_receipt, ReadinessReceipt::Recorded);
    })
    .await
    .expect("baked startup receipts");

    for role in ["bot", "api"] {
        let restored = control.component(role).await.unwrap();
        assert!(restored.installed.is_none());
        assert_eq!(
            restored.observed.unwrap().max_schema,
            db::CORE_SCHEMA_VERSION
        );
    }
    let schema = control.schema_version().await.unwrap();
    let guild = db::guild_data::SCHEMA_VERSION;
    for release in [&mut bot_release, &mut api_release] {
        release.min_schema = schema;
        release.max_schema = schema;
        release.result_schema = schema;
        release.upgrade.as_mut().unwrap().guild_schema = guild;
    }
    for release in [&bot_release, &api_release] {
        control
            .checked(
                &release.component,
                "latest",
                Some(release.clone()),
                None,
                now(),
            )
            .await
            .unwrap();
    }
    compatible_control(&control, &bot_release, now())
        .await
        .expect("same-schema pair should be admitted");
    let operation = control
        .request_upgrade(&bot_release.digest, &api_release.digest, false, now())
        .await
        .unwrap();
    // Simulate an older capable controller executing the real prerequisite path.
    // OCI extraction, stop/reap and PID1 handoff file are real; re-execution at
    // the newer capability is represented by rebuilding the local supervisor.
    bot.launcher_revision = 0;
    assert!(
        bot.tick().await.unwrap(),
        "required launcher must hand off before application preparation"
    );
    assert!(bot.running.is_none());
    let waiting = control.upgrade().await.unwrap().unwrap();
    assert_eq!(waiting.phase, Phase::Preparing);
    assert!(waiting.bot.prepared == db::UpgradeProof::Missing && !waiting.irreversible);
    let handoff = tokio::fs::read_to_string(root.join("jmodguard-launcher-next"))
        .await
        .unwrap();
    assert!(handoff.ends_with(&format!("{}\n", bot_release.digest)));
    assert_eq!(
        control
            .component("bot")
            .await
            .unwrap()
            .desired_launcher
            .unwrap(),
        bot_release
    );
    assert!(
        !tokio::fs::read_to_string(root.join("events"))
            .await
            .unwrap()
            .contains("new-bot.start")
    );
    bot.launcher_revision = db::LAUNCHER_REVISION;
    activate_launcher(
        &control,
        "bot",
        &bot_release,
        handoff.lines().nth(1).unwrap(),
    )
    .await
    .unwrap();
    restart(&mut bot).await;
    // Restart the bot while the API is inside a real graceful stop. Its
    // subsequent stop acknowledgement is stale progress, not an upgrade error.
    while control.upgrade().await.unwrap().unwrap().phase != Phase::StoppingApi {
        bot.tick().await.unwrap();
        api.tick().await.unwrap();
    }
    let hold = root.join("hold-old-api-stop");
    tokio::fs::write(&hold, "hold").await.unwrap();
    let stopping = tokio::spawn(async move {
        let result = api.tick().await;
        (api, result)
    });
    tokio::time::timeout(
        Duration::from_secs(5),
        wait_for_publication(&root, || {
            std::fs::read_to_string(root.join("events"))
                .unwrap()
                .lines()
                .any(|line| line == "old-api.stopping")
        }),
    )
    .await
    .expect("API entered its graceful stop");
    restart(&mut bot).await;
    control
        .join_upgrade(&operation.id, "bot", &bot.instance)
        .await
        .unwrap();
    tokio::fs::remove_file(hold).await.unwrap();
    let (mut api, stopped) = stopping.await.unwrap();
    stopped.unwrap();
    assert!(control.upgrade().await.unwrap().unwrap().error.is_none());
    let mut restarted = HashSet::new();
    tokio::time::timeout(Duration::from_secs(30), async {
        let mut op = control.upgrade().await.unwrap().unwrap();
        while op.phase != Phase::Complete {
            let phase = format!("{:?}", op.phase);
            if restarted.insert(phase) {
                restart(&mut bot).await;
                restart(&mut api).await;
                bot.control = UpdateControl::open(&opts).unwrap().unwrap();
                api.control = UpdateControl::open(&opts).unwrap().unwrap();
            }
            tick_pair_member(&mut bot).await;
            if control.schema_version().await.unwrap() == db::CORE_SCHEMA_VERSION
                && bot
                    .running
                    .as_ref()
                    .is_some_and(|child| child.release.is_some())
            {
                // Future application migration is deliberately simulated, using a
                // real primary SQLite write after actual API stop/reap and bot spawn.
                assert!(api.running.is_none());
                db.with_conn(|conn| {
                    conn.pragma_update(None, "user_version", db::CORE_SCHEMA_VERSION + 1)?;
                    Ok(())
                })
                .await
                .unwrap();
            }
            tick_pair_member(&mut api).await;
            op = advanced_upgrade(&control, &op).await;
        }
    })
    .await
    .expect("stalled paired upgrade after launcher restart");
    assert_eq!(restarted.len(), 5);
    assert!(Db::open_with(opts.clone()).is_err());
    assert_eq!(
        control.upgrade().await.unwrap().unwrap().phase,
        Phase::Complete
    );
    let events = tokio::fs::read_to_string(root.join("events"))
        .await
        .unwrap();
    assert!(events.find("old-api.stop").unwrap() < events.find("new-bot.start").unwrap());
    assert!(events.find("new-bot.ready").unwrap() < events.find("new-api.start").unwrap());
    let old_starts =
        events.matches("old-api.start").count() + events.matches("old-bot.start").count();
    // A failed replacement / old baked fallback cannot use installed_launcher
    // as proof of its own capability and must never start the dependent app.
    restart(&mut bot).await;
    bot.launcher_revision = 0;
    assert!(
        bot.tick().await.unwrap(),
        "cold restore must restore its prerequisite first"
    );
    assert!(bot.running.is_none());
    bot.launcher_revision = db::LAUNCHER_REVISION;
    // Cold starts have no local artifacts and an old baked executable. They
    // must fetch the installed selection without launching either old app.
    restart(&mut bot).await;
    restart(&mut api).await;
    let error = bot.tick().await.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("installed application cannot open database; use owner recovery"),
        "{error:#}"
    );
    // Simulated migration advanced the store; owner publication must refresh
    // installed metadata before cold supervisors reuse the managed selection.
    let migrated = db::CORE_SCHEMA_VERSION + 1;
    let guild = db::guild_data::SCHEMA_VERSION;
    for release in [&mut bot_release, &mut api_release] {
        release.min_schema = migrated;
        release.max_schema = migrated;
        release.result_schema = migrated;
        release.upgrade.as_mut().unwrap().guild_schema = guild;
    }
    for release in [&bot_release, &api_release] {
        let installed = serde_json::to_string(release).unwrap();
        let candidate = installed.clone();
        let component = release.component.clone();
        let changed = db
            .with_conn(move |conn| {
                conn.execute_bounded(
                    "UPDATE component_updates SET installed=?1, candidate=?2 WHERE component=?3",
                    params![installed, candidate, component],
                    128 * 1024,
                )
            })
            .await
            .unwrap();
        assert_eq!(changed, 1);
    }
    restart(&mut bot).await;
    restart(&mut api).await;
    bot.tick().await.unwrap();
    api.tick().await.unwrap();
    bot.tick().await.unwrap();
    api.tick().await.unwrap();
    let refused = control.upgrade().await.unwrap().unwrap();
    assert!(
        refused
            .error
            .as_deref()
            .unwrap()
            .contains("installed application cannot open database")
    );
    assert_eq!(refused.bot.stopped, db::UpgradeProof::Confirmed);
    assert_eq!(refused.api.stopped, db::UpgradeProof::Confirmed);
    assert!(bot.running.is_none() && api.running.is_none());
    let events = tokio::fs::read_to_string(root.join("events"))
        .await
        .unwrap();
    assert_eq!(
        events.matches("old-api.start").count() + events.matches("old-bot.start").count(),
        old_starts
    );
    // The refused cold restore already failed this operation. Recover that
    // error before injecting either API failure into a running selection.
    let recover = async |bot: &mut Supervisor, api: &mut Supervisor| {
        let stamp = now();
        for release in [&bot_release, &api_release] {
            control
                .checked(
                    &release.component,
                    "latest",
                    Some(release.clone()),
                    None,
                    stamp,
                )
                .await
                .unwrap();
        }
        let mut op = control
            .request_upgrade(&bot_release.digest, &api_release.digest, true, now())
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while op.phase != Phase::Complete {
                tick_pair_member(bot).await;
                tick_pair_member(api).await;
                op = advanced_upgrade(&control, &op).await;
            }
        })
        .await
        .expect("forward recovery did not complete");
    };
    recover(&mut bot, &mut api).await;
    // A permanent new API startup failure after migration must leave recovery
    // alive and require both real children stopped before owner retry.
    for failure in ["fail-new-api", "hold-new-api-ready"] {
        tokio::fs::write(root.join(failure), "fail").await.unwrap();
        restart(&mut api).await;
        let starts = child_start_count(&root, "new-api");
        api.tick().await.unwrap();
        let failed = tokio::time::timeout(Duration::from_secs(10), async {
            if failure == "hold-new-api-ready" {
                wait_for_publication(&root, || child_start_count(&root, "new-api") > starts).await;
                api.running.as_mut().unwrap().started_at =
                    now() - READY_TIMEOUT.as_secs() as i64 - 1;
            } else if let Some(child) = &mut api.running {
                assert_eq!(child.child.wait().await.unwrap().code(), Some(7));
            }
            api.tick().await.unwrap();
            if failure == "fail-new-api" {
                *api.restart
                    .not_before
                    .as_mut()
                    .expect("child crash backoff") -= POLL;
            }
            // Both cold launchers rejoin. The second join invalidates the
            // first launcher's stop proof, which its next tick must restore.
            bot.tick().await.unwrap();
            api.tick().await.unwrap();
            bot.tick().await.unwrap();
            control.upgrade().await.unwrap().unwrap()
        })
        .await
        .expect("failed operation did not quiesce");
        let cause = if failure == "fail-new-api" {
            "application exited: exit status: 7"
        } else {
            "replacement child readiness timed out"
        };
        assert!(
            failed.error.as_deref().unwrap().contains(cause),
            "{failed:?}"
        );
        assert!(failed.irreversible);
        assert_eq!(failed.bot.stopped, db::UpgradeProof::Confirmed);
        assert_eq!(failed.api.stopped, db::UpgradeProof::Confirmed);
        assert!(api.maintenance.is_some());
        assert!(control.abort_upgrade(&failed.id).await.is_err());
        tokio::fs::remove_file(root.join(failure)).await.unwrap();
        recover(&mut bot, &mut api).await;
    }
    assert_ne!(control.upgrade().await.unwrap().unwrap().id, operation.id);
    restart(&mut bot).await;
    restart(&mut api).await;
    server.abort();
    let _ = server.await;
    drop((bot, api, control, db));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

#[tokio::test]
async fn independent_update_requires_launcher_before_spawn_and_retains_app_on_download_failure() {
    let root = std::env::temp_dir().join(format!(
        "launcher-prerequisite-{:032x}",
        rand::random::<u128>()
    ));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let baked = executable(&root, "old-bot").await;
    let next = executable(&root, "new-bot").await;
    let mut objects = HashMap::new();
    let mut release = image(&mut objects, "bot", &tokio::fs::read(next).await.unwrap());
    release.min_schema = db::CORE_SCHEMA_VERSION;
    release.max_schema = db::CORE_SCHEMA_VERSION;
    release.result_schema = db::CORE_SCHEMA_VERSION;
    release.upgrade.as_mut().unwrap().guild_schema = db::guild_data::SCHEMA_VERSION;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let registry = Registry::new(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new()
                .fallback(get(object))
                .with_state(Arc::new(objects)),
        )
        .await
        .unwrap();
    });
    let db = Db::open(&root.join("core.db"), 2).unwrap();
    let control = UpdateControl::from_application(&db);
    let mut bot = controller("bot", baked, registry.clone(), control.clone(), &root);
    tokio::time::timeout(Duration::from_secs(5), async {
        assert!(!bot.tick().await.unwrap());
        tick_after_ready(&mut bot).await;
        assert_eq!(bot.readiness_receipt, ReadinessReceipt::Recorded);
    })
    .await
    .expect("baked bot startup");
    let seen = control.component("bot").await.unwrap().observed.unwrap();
    control.running("api", None, seen, now()).await.unwrap();
    control
        .checked("bot", "latest", Some(release.clone()), None, now())
        .await
        .unwrap();
    let mut row = control.component("bot").await.unwrap();
    row.observed.as_mut().unwrap().self_update_enabled = true;
    let mut optional = release.clone();
    optional.launcher.as_mut().unwrap().revision += 1;
    row.candidate = Some(optional.clone());
    let optional_advice = jmodguard_updater::launcher_status(&row, now());
    assert_eq!(optional_advice["state"], "optional");
    assert_eq!(optional_advice["installable"], true);
    optional.launcher.as_mut().unwrap().min_revision = db::LAUNCHER_REVISION + 1;
    row.candidate = Some(optional.clone());
    row.installed_launcher = Some(optional); // historical metadata is not active capability
    let required_advice = jmodguard_updater::launcher_status(&row, now());
    assert_eq!(required_advice["state"], "required_first");
    assert_eq!(
        required_advice["installable"], false,
        "a required launcher is installed by normal Update, not the optional control"
    );
    row.observed_at = Some(now() - 7201);
    assert_eq!(
        jmodguard_updater::launcher_status(&row, now())["state"],
        "unknown"
    );
    control
        .observe_launcher("bot", db::LAUNCHER_REVISION + 1, None)
        .await
        .unwrap();
    let active = control.component("bot").await.unwrap();
    assert_eq!(
        active.observed.unwrap().launcher_revision,
        db::LAUNCHER_REVISION + 1
    );
    control
        .observe_launcher("bot", db::LAUNCHER_REVISION, None)
        .await
        .unwrap();
    db::request_component_install(&db, "bot", &release.digest, now())
        .await
        .unwrap();
    let old_pid = bot.running.as_ref().unwrap().child.id();
    bot.launcher_revision = 0; // simulated older compiled controller, same production paths
    bot.registry = Registry::new("http://127.0.0.1:1").unwrap();
    assert!(!bot.tick().await.unwrap());
    assert_eq!(bot.running.as_ref().unwrap().child.id(), old_pid);
    let failed = control.component("bot").await.unwrap();
    assert!(failed.desired.is_none());
    assert!(
        failed
            .last_error
            .unwrap()
            .contains("required launcher failed")
    );
    bot.registry = registry;
    db::request_component_install(&db, "bot", &release.digest, now())
        .await
        .unwrap();
    assert!(bot.tick().await.unwrap());
    assert!(bot.running.is_none());
    let handoff = tokio::fs::read_to_string(root.join("jmodguard-launcher-next"))
        .await
        .unwrap();
    assert!(handoff.ends_with(&format!("{}\n", release.digest)));
    let mut mislabeled = release.clone();
    mislabeled.launcher.as_mut().unwrap().revision += 1;
    let published = control
        .component("bot")
        .await
        .unwrap()
        .observed
        .unwrap()
        .launcher_revision;
    assert!(
        establish_launcher(
            &control,
            "bot",
            handoff.lines().nth(1).unwrap(),
            Some("sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"),
        )
        .await
        .is_err()
    );
    assert_eq!(
        control
            .component("bot")
            .await
            .unwrap()
            .observed
            .unwrap()
            .launcher_revision,
        published,
        "rejected handoff must not publish launcher capability"
    );
    assert!(
        activate_launcher(
            &control,
            "bot",
            &mislabeled,
            handoff.lines().nth(1).unwrap()
        )
        .await
        .is_err()
    );
    assert!(
        control
            .component("bot")
            .await
            .unwrap()
            .installed_launcher
            .is_none()
    );
    activate_launcher(&control, "bot", &release, handoff.lines().nth(1).unwrap())
        .await
        .unwrap();
    bot.launcher_revision = db::LAUNCHER_REVISION; // re-exec simulated; ELF children are real
    restart(&mut bot).await;
    tokio::time::timeout(Duration::from_secs(5), async {
        assert!(!bot.tick().await.unwrap());
        // If the baked child was already ready on the restore tick, that tick
        // also staged the candidate. Otherwise publish its receipt first.
        if bot.running.as_ref().unwrap().release.is_none() {
            tick_after_ready(&mut bot).await;
        }
        tick_after_ready(&mut bot).await;
        assert_eq!(
            control
                .component("bot")
                .await
                .unwrap()
                .installed
                .unwrap()
                .digest,
            release.digest
        );
    })
    .await
    .expect("managed application did not activate");
    // A newer baked controller can already satisfy an earlier queued launcher
    // request. Settle that request without claiming the requested bytes ran.
    let state = control.component("bot").await.unwrap();
    assert!(matches!(
        bot.launcher(&state).await.unwrap(),
        ControlStep::Proceed
    ));
    assert!(
        control
            .component("bot")
            .await
            .unwrap()
            .desired_launcher
            .is_none()
    );
    // A different build with a newer optional launcher must not cause a handoff.
    let mut optional = release.clone();
    optional.launcher.as_mut().unwrap().revision += 1;
    assert!(matches!(
        bot.required_launcher(&optional, None).await.unwrap(),
        ControlStep::Proceed
    ));
    let advice =
        jmodguard_updater::launcher_status(&control.component("bot").await.unwrap(), now());
    assert_eq!(advice["state"], "satisfied");
    // Direct start/rollback cannot bypass a dependency even with valid app bytes.
    bot.launcher_revision = 0;
    let path = bot.running.as_ref().unwrap().path.clone();
    assert!(
        bot.start(&path, &release.source_sha, Some(release.clone()))
            .await
            .is_err()
    );
    restart(&mut bot).await;
    bot.enabled = false;
    assert!(bot.tick().await.is_err());
    assert!(bot.running.is_none());
    bot.enabled = true;
    assert!(bot.tick().await.unwrap());
    assert!(bot.running.is_none());
    restart(&mut bot).await;
    server.abort();
    let _ = server.await;
    drop((bot, control, db));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

#[tokio::test]
async fn independent_spawn_failure_settles_once() {
    let root =
        std::env::temp_dir().join(format!("independent-spawn-{:032x}", rand::random::<u128>()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let old_bot = executable(&root, "old-bot").await;
    let old_api = executable(&root, "old-api").await;
    let mut objects = HashMap::new();
    let mut candidate = image(&mut objects, "api", b"\x7fELFnot-an-executable");
    candidate.min_schema = db::CORE_SCHEMA_VERSION;
    candidate.max_schema = db::CORE_SCHEMA_VERSION;
    candidate.result_schema = db::CORE_SCHEMA_VERSION;
    candidate.upgrade.as_mut().unwrap().guild_schema = db::guild_data::SCHEMA_VERSION;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let registry = Registry::new(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new()
                .fallback(get(object))
                .with_state(Arc::new(objects)),
        )
        .await
        .unwrap();
    });
    let db = Db::open(&root.join("core.db"), 2).unwrap();
    let control = UpdateControl::from_application(&db);
    let mut bot = controller("bot", old_bot, registry.clone(), control.clone(), &root);
    let mut api = controller("api", old_api, registry, control.clone(), &root);
    tokio::time::timeout(Duration::from_secs(10), async {
        assert!(!bot.tick().await.unwrap());
        assert!(!api.tick().await.unwrap());
        tick_after_ready(&mut bot).await;
        tick_after_ready(&mut api).await;
        assert_eq!(bot.readiness_receipt, ReadinessReceipt::Recorded);
        assert_eq!(api.readiness_receipt, ReadinessReceipt::Recorded);
        api.running.as_mut().unwrap().started_at = now() - 100;
        control
            .running(
                "api",
                None,
                deployment_observation(
                    api.running.as_ref().unwrap(),
                    &api.base_sha,
                    &api.base_abi,
                    api.enabled,
                    &api.baked_compatibility,
                ),
                now(),
            )
            .await
            .unwrap();
        control
            .checked("api", "latest", Some(candidate.clone()), None, now())
            .await
            .unwrap();
        db::request_component_install(&db, "api", &candidate.digest, now())
            .await
            .unwrap();
        assert!(!api.tick().await.unwrap());
        tick_after_ready(&mut api).await;
        assert_eq!(api.readiness_receipt, ReadinessReceipt::Recorded);
        assert!(control.component("api").await.unwrap().desired.is_none());
    })
    .await
    .expect("startup and failed install must settle");
    let installed = control.component("api").await.unwrap();
    assert_eq!(installed.state, "failed");
    assert!(installed.installed.is_none());
    assert!(
        installed
            .last_error
            .as_deref()
            .unwrap_or("")
            .contains("spawn:")
    );
    let starts = tokio::fs::read_to_string(root.join("events"))
        .await
        .unwrap()
        .matches("old-api.start")
        .count();
    for _ in 0..3 {
        api.tick().await.unwrap();
    }
    assert_eq!(
        tokio::fs::read_to_string(root.join("events"))
            .await
            .unwrap()
            .matches("old-api.start")
            .count(),
        starts
    );
    api.stop_application().await.unwrap();
    api.end_idle().await.unwrap();
    bot.stop_application().await.unwrap();
    bot.end_idle().await.unwrap();
    server.abort();
    let _ = server.await;
    drop((api, bot, control, db));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

#[tokio::test]
async fn newer_launcher_cancellation_restores_baked_schema_and_observation() {
    let root = std::env::temp_dir().join(format!("baked-contract-{:032x}", rand::random::<u128>()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let baked = executable(&root, "old-bot").await;
    let db = Db::open(&root.join("core.db"), 2).unwrap();
    let control = UpdateControl::from_application(&db);
    let base_sha = "b".repeat(40);
    assert!(
        control
            .baked_compatibility("bot", &base_sha, false)
            .await
            .is_err()
    );
    control
        .baked_compatibility("bot", &base_sha, true)
        .await
        .unwrap();
    // Represent a baked controller from before the persisted migration floor.
    let raw = json!({
        "source_sha": base_sha,
        "core": 15,
        "guild": db::guild_data::SCHEMA_VERSION,
    })
    .to_string();
    db.with_conn(move |conn| {
        conn.pragma_update(None, "user_version", 15)?;
        let tx = conn.transaction_immediate()?;
        tx.execute_bounded(
            "UPDATE meta SET value=?1 WHERE key='component_baked_compatibility_bot_v1'",
            crate::db::params![raw],
            64 * 1024,
        )?;
        tx.commit()
    })
    .await
    .unwrap();
    let contract = control
        .baked_compatibility("bot", &base_sha, false)
        .await
        .unwrap();
    assert_eq!(contract.core, 15);
    assert_eq!(contract.migration_min_core, 15);
    assert!(
        control
            .baked_compatibility("bot", &"d".repeat(40), false)
            .await
            .is_err()
    );
    let mut bot = controller(
        "bot",
        baked,
        Registry::ghcr().unwrap(),
        control.clone(),
        &root,
    );
    bot.baked_compatibility = contract;
    tokio::time::timeout(Duration::from_secs(5), async {
        assert!(!bot.tick().await.unwrap());
        tick_after_ready(&mut bot).await;
        assert_eq!(bot.readiness_receipt, ReadinessReceipt::Recorded);
    })
    .await
    .expect("baked bot startup");
    let seen = control.component("bot").await.unwrap().observed.unwrap();
    assert_eq!(seen.max_schema, 15);
    // A launcher newer than its image publishes the baked image's own build.
    assert_eq!(seen.launcher_revision, db::LAUNCHER_REVISION);
    assert_eq!(seen.baked_launcher_revision, 0);
    control
        .running("api", None, seen.clone(), now())
        .await
        .unwrap();
    let mut objects = HashMap::new();
    let mut target = image(&mut objects, "bot", b"\x7fELFfixture");
    target.min_schema = 15;
    target.max_schema = 15;
    target.result_schema = 15;
    target.upgrade.as_mut().unwrap().guild_schema = db::guild_data::SCHEMA_VERSION;
    let mut api = target.clone();
    api.component = "api".into();
    api.image = "ghcr.io/jatmn/jmodguard-api".into();
    for release in [&target, &api] {
        control
            .checked(
                &release.component,
                "latest",
                Some(release.clone()),
                None,
                now(),
            )
            .await
            .unwrap();
    }
    // On the API that older image's baked API would serve maintenance after a
    // failed pair and cannot reach the bot launcher, so the pair is refused.
    let refused = control
        .request_upgrade(&target.digest, &api.digest, false, now())
        .await
        .unwrap_err();
    assert_eq!(refused.to_string(), db::PAIRED_RECOVERY_REQUIRED);
    assert!(control.upgrade().await.unwrap().is_none());
    let mut api_seen = seen;
    api_seen.baked_launcher_revision = db::LAUNCHER_REVISION;
    control.running("api", None, api_seen, now()).await.unwrap();
    let op = control
        .request_upgrade(&target.digest, &api.digest, false, now())
        .await
        .unwrap();
    restart(&mut bot).await; // application stopped for the launcher handoff
    control.abort_upgrade(&op.id).await.unwrap();
    assert!(!bot.tick().await.unwrap());
    assert!(
        bot.running.is_some(),
        "cancel must resume baked15, not apply launcher's compiled16 gate"
    );
    assert_eq!(control.schema_version().await.unwrap(), 15);
    restart(&mut bot).await;
    let refreshed = control
        .baked_compatibility("bot", &"d".repeat(40), true)
        .await
        .unwrap();
    assert_eq!(refreshed.core, db::CORE_SCHEMA_VERSION);
    // Protocol2 installed JSON has no launcher field. Preserve canonical bytes
    // so the existing desired/installed CAS can restore and report it again.
    let mut legacy = target.clone();
    legacy.launcher = None;
    legacy.upgrade.as_mut().unwrap().control_protocol = 2;
    let legacy_json = serde_json::to_string(&legacy).unwrap();
    assert!(!legacy_json.contains("\"launcher\":"));
    let parsed: ComponentRelease = serde_json::from_str(&legacy_json).unwrap();
    assert_eq!(serde_json::to_string(&parsed).unwrap(), legacy_json);
    parsed.supports_launcher(db::LAUNCHER_REVISION).unwrap();
    control
        .checked("bot", "latest", Some(legacy.clone()), None, now())
        .await
        .unwrap();
    db::request_component_install(&db, "bot", &legacy.digest, now())
        .await
        .unwrap();
    let seen = control.component("bot").await.unwrap().observed.unwrap();
    control
        .running("bot", Some(parsed), seen, now())
        .await
        .unwrap();
    drop((bot, control, db));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

fn release_at(role: &str, digest_byte: char, schema: i64) -> ComponentRelease {
    ComponentRelease {
        component: role.into(),
        channel: "latest".into(),
        release_id: "paired-fixture".into(),
        source_sha: "c".repeat(40),
        published_at: "2026-10-01T00:00:00Z".into(),
        image: format!("ghcr.io/jatmn/jmodguard-{role}"),
        digest: format!("sha256:{}", digest_byte.to_string().repeat(64)),
        min_schema: schema,
        max_schema: schema,
        result_schema: schema,
        min_api: 1,
        max_api: 1,
        launcher_protocol: 1,
        launcher: Some(db::LauncherCompatibility {
            revision: db::LAUNCHER_REVISION,
            min_revision: db::REQUIRED_LAUNCHER_REVISION,
        }),
        base_abi: "debian-bookworm-amd64".into(),
        upgrade: Some(db::UpgradeCompatibility {
            control_protocol: db::UPDATE_CONTROL_PROTOCOL,
            min_core: 15,
            min_guild: 1,
            guild_schema: db::guild_data::SCHEMA_VERSION,
        }),
    }
}

fn fresh_observation(stamp: i64) -> ComponentObservation {
    ComponentObservation {
        source_sha: "d".repeat(40),
        executable_sha256: "e".repeat(64),
        admin_sha256: None,
        base_image_sha: "d".repeat(40),
        started_at: stamp,
        min_schema: db::CORE_SCHEMA_VERSION,
        max_schema: db::CORE_SCHEMA_VERSION,
        api_capability: 1,
        self_update_enabled: true,
        base_abi: "debian-bookworm-amd64".into(),
        guild_schema: Some(db::guild_data::SCHEMA_VERSION),
        update_protocol: db::UPDATE_CONTROL_PROTOCOL,
        launcher_revision: db::LAUNCHER_REVISION,
        baked_launcher_revision: db::LAUNCHER_REVISION,
    }
}

fn assert_complete_unchanged(before: &db::ServiceUpgrade, after: &db::ServiceUpgrade) {
    assert_eq!(after.id, before.id);
    assert_eq!(after.phase, Phase::Complete);
    assert!(
        after.error.is_none(),
        "completed upgrade was rewritten: {after:?}"
    );
}

/// A finished coordinated upgrade stays in meta. Later independent installs are
/// allowed because `Complete` is not an active phase.
async fn completed_coordinated_upgrade(root: &Path) -> (Db, UpdateControl, ComponentRelease) {
    let stamp = now();
    let db = Db::open(&root.join("core.db"), 2).unwrap();
    let control = UpdateControl::from_application(&db);
    let bot = release_at("bot", 'a', db::CORE_SCHEMA_VERSION);
    let api = release_at("api", 'b', db::CORE_SCHEMA_VERSION);
    for item in [&bot, &api] {
        control
            .checked(&item.component, "latest", Some(item.clone()), None, stamp)
            .await
            .unwrap();
        control
            .running(&item.component, None, fresh_observation(stamp), stamp)
            .await
            .unwrap();
    }
    let op = control
        .request_upgrade(&bot.digest, &api.digest, false, stamp)
        .await
        .unwrap();
    let seen = control.component("bot").await.unwrap().observed.unwrap();
    control
        .running("bot", Some(op.bot.release.clone()), seen, stamp)
        .await
        .unwrap();
    for role in ["bot", "api"] {
        control.join_upgrade(&op.id, role, role).await.unwrap();
        control
            .acknowledge(&op.id, role, role, Ack::Prepared)
            .await
            .unwrap();
    }
    control
        .acknowledge(&op.id, "api", "api", Ack::Stopped)
        .await
        .unwrap();
    control
        .acknowledge(&op.id, "bot", "bot", Ack::Stopped)
        .await
        .unwrap();
    control
        .acknowledge(&op.id, "bot", "bot", Ack::Starting)
        .await
        .unwrap();
    control
        .acknowledge(&op.id, "bot", "bot", Ack::Ready)
        .await
        .unwrap();
    control
        .acknowledge(&op.id, "api", "api", Ack::Starting)
        .await
        .unwrap();
    let done = control
        .acknowledge(&op.id, "api", "api", Ack::Ready)
        .await
        .unwrap();
    assert_eq!(done.phase, Phase::Complete);
    assert!(done.error.is_none());
    assert_eq!(
        control
            .component("bot")
            .await
            .unwrap()
            .installed
            .unwrap()
            .digest,
        op.bot.release.digest
    );
    (db, control, op.bot.release)
}

// The durable pair admission sees the recorded deployment. A redeployed
// controller can differ from that observation before it publishes a new one.
#[tokio::test]
async fn preparing_pair_rechecks_local_self_update_and_base_abi() {
    let root = std::env::temp_dir().join(format!("pair-admission-{:032x}", rand::random::<u128>()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let (db, control) = open_launcher_db(&root).await;
    let mut objects = HashMap::new();
    let image = image(&mut objects, "bot", b"\x7fELFpaired");
    let mut bot = release_at("bot", 'a', db::CORE_SCHEMA_VERSION);
    bot.digest = image.digest;
    let api = release_at("api", 'b', db::CORE_SCHEMA_VERSION);
    let stamp = now();
    for target in [&bot, &api] {
        control
            .running(&target.component, None, fresh_observation(stamp), stamp)
            .await
            .unwrap();
        control
            .checked(
                &target.component,
                "latest",
                Some(target.clone()),
                None,
                stamp,
            )
            .await
            .unwrap();
    }
    let op = control
        .request_upgrade(&bot.digest, &api.digest, false, stamp)
        .await
        .unwrap();
    let (registry, server) = serve_objects(objects).await;
    let mut service = controller(
        "bot",
        root.join("baked-bot"),
        registry,
        control.clone(),
        &root,
    );

    for (enabled, abi, expected) in [
        (
            false,
            bot.base_abi.as_str(),
            "self-update was disabled during the paired upgrade",
        ),
        (true, TRIXIE, "paired release requires a different base ABI"),
    ] {
        service.enabled = enabled;
        service.base_abi = abi.into();
        let error = service.pair(&op.id).await.unwrap_err();
        assert_eq!(error.to_string(), expected);
        assert_nothing_staged(&root, &service.staging);
        let pending = control.upgrade().await.unwrap().unwrap();
        assert_eq!(pending.id, op.id);
        assert_eq!(pending.phase, Phase::Preparing);
        assert_eq!(pending.bot.prepared, db::UpgradeProof::Missing);
    }

    service.enabled = true;
    service.base_abi = bot.base_abi;
    assert!(!service.pair(&op.id).await.unwrap());
    let prepared = control.upgrade().await.unwrap().unwrap();
    assert_eq!(prepared.id, op.id);
    assert_eq!(prepared.bot.prepared, db::UpgradeProof::Confirmed);
    let artifact = service.prepared.as_ref().unwrap();
    assert_eq!(
        tokio::fs::read(&artifact.path).await.unwrap(),
        b"\x7fELFpaired"
    );
    server.abort();
    drop((service, control, db));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

#[tokio::test]
async fn pair_admitted_during_independent_download_keeps_the_running_child() {
    use tokio::sync::Notify;

    let root = std::env::temp_dir().join(format!(
        "pair-during-download-{:032x}",
        rand::random::<u128>()
    ));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let (db, control) = open_launcher_db(&root).await;
    let baked = executable(&root, "old-bot").await;
    let replacement = executable(&root, "new-bot").await;
    let bytes = tokio::fs::read(replacement).await.unwrap();
    let mut objects = HashMap::new();
    let image = image(&mut objects, "bot", &bytes);
    let manifest: serde_json::Value = serde_json::from_slice(&objects[&image.digest]).unwrap();
    let layer = manifest["layers"][0]["digest"].as_str().unwrap().to_owned();
    let mut candidate = release_at("bot", 'c', db::CORE_SCHEMA_VERSION);
    candidate.digest = image.digest;
    let requested = Arc::new(Notify::new());
    let resume = Arc::new(Notify::new());
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let registry = Registry::new(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
    let server = tokio::spawn({
        let requested = Arc::clone(&requested);
        let resume = Arc::clone(&resume);
        async move {
            let serve = move |state, uri: Uri| {
                let requested = Arc::clone(&requested);
                let resume = Arc::clone(&resume);
                let is_layer = uri.path().rsplit('/').next() == Some(layer.as_str());
                async move {
                    if is_layer {
                        requested.notify_one();
                        resume.notified().await;
                    }
                    object(state, uri).await
                }
            };
            axum::serve(
                listener,
                Router::new()
                    .fallback(get(serve))
                    .with_state(Arc::new(objects)),
            )
            .await
            .unwrap();
        }
    });

    let mut service = controller("bot", baked, registry, control.clone(), &root);
    wait_for_bot_ready(&mut service).await;
    let pid = service.running.as_ref().unwrap().child.id().unwrap();
    let stamp = now();
    control
        .running("api", None, fresh_observation(stamp), stamp)
        .await
        .unwrap();
    control
        .checked("bot", "latest", Some(candidate.clone()), None, stamp)
        .await
        .unwrap();
    db::request_component_install(&db, "bot", &candidate.digest, stamp)
        .await
        .unwrap();
    let admit_pair = async {
        tokio::time::timeout(Duration::from_secs(10), requested.notified())
            .await
            .expect("the independent download must reach the image layer");
        assert!(control.upgrade().await.unwrap().is_none());
        // Release the durable independent selection while the existing
        // download still holds its snapshot. Pair admission requires this.
        control
            .failed("bot", &candidate, "independent selection cleared")
            .await
            .unwrap();
        let bot = release_at("bot", 'a', db::CORE_SCHEMA_VERSION);
        let api = release_at("api", 'b', db::CORE_SCHEMA_VERSION);
        for target in [&bot, &api] {
            control
                .checked(
                    &target.component,
                    "latest",
                    Some(target.clone()),
                    None,
                    stamp,
                )
                .await
                .unwrap();
        }
        let op = control
            .request_upgrade(&bot.digest, &api.digest, false, stamp)
            .await
            .unwrap();
        resume.notify_one();
        op
    };
    let (result, op) = tokio::join!(service.tick(), admit_pair);
    assert_eq!(
        result.unwrap_err().to_string(),
        "coordinated upgrade started"
    );
    let child = &mut service.running.as_mut().unwrap().child;
    assert_eq!(child.id(), Some(pid));
    assert!(child.try_wait().unwrap().is_none());
    assert_eq!(
        tokio::fs::read(service.staging.join(format!("bot-{}", sha256_hex(&bytes))))
            .await
            .unwrap(),
        bytes,
        "the independent download finished before the refusal"
    );
    assert_eq!(
        control.component("bot").await.unwrap().desired,
        Some(op.bot.release)
    );
    assert_eq!(
        control.upgrade().await.unwrap().unwrap().phase,
        Phase::Preparing
    );
    service.stop_application().await.unwrap();
    server.abort();
    drop((service, control, db));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

fn offline_controller(role: &str, control: UpdateControl, root: &Path) -> Supervisor {
    controller(
        role,
        root.join(format!("baked-{role}")),
        Registry::new("http://127.0.0.1:9").unwrap(),
        control,
        root,
    )
}

#[tokio::test]
async fn stale_complete_upgrade_ignores_unrelated_restore_failure() {
    let root = std::env::temp_dir().join(format!(
        "stale-complete-restore-{:032x}",
        rand::random::<u128>()
    ));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let (db, control, coordinated) = completed_coordinated_upgrade(&root).await;
    let stamp = now();
    let mut independent = release_at("bot", 'c', db::CORE_SCHEMA_VERSION);
    independent.source_sha = "d".repeat(40);
    control
        .checked("bot", "latest", Some(independent.clone()), None, stamp)
        .await
        .unwrap();
    db::request_component_install(&db, "bot", &independent.digest, stamp)
        .await
        .unwrap();
    let seen = control.component("bot").await.unwrap().observed.unwrap();
    control
        .running("bot", Some(independent.clone()), seen, stamp)
        .await
        .unwrap();
    let installed = control.component("bot").await.unwrap().installed.unwrap();
    assert_ne!(installed.digest, coordinated.digest);
    let before = control.upgrade().await.unwrap().unwrap();
    assert_eq!(before.phase, Phase::Complete);
    // An outage can now start the built-in binary; use a permanent restore failure.
    let (base, server) = status_registry(403).await;
    let mut bot = offline_controller("bot", control.clone(), &root);
    bot.registry = Registry::new(&base).unwrap();
    let error = bot.tick().await.unwrap_err();
    assert!(
        error.to_string().contains("registry returned HTTP 403"),
        "{error:#}"
    );
    assert_complete_unchanged(&before, &control.upgrade().await.unwrap().unwrap());
    server.abort();
    drop((bot, control, db));
    tokio::fs::remove_dir_all(&root).await.unwrap();
}

#[tokio::test]
async fn complete_upgrade_restore_during_rollback_is_not_rewritten() {
    let root = std::env::temp_dir().join(format!(
        "complete-rollback-restore-{:032x}",
        rand::random::<u128>()
    ));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let (db, control, coordinated) = completed_coordinated_upgrade(&root).await;
    let before = control.upgrade().await.unwrap().unwrap();
    let mut bot = offline_controller("bot", control.clone(), &root);
    bot.rollback = Some(PendingRollback {
        failed: coordinated,
        error: "previous start failed".into(),
    });
    let error = bot.tick().await.unwrap_err();
    assert!(
        error.to_string().contains("rollback artifact missing"),
        "{error:#}"
    );
    assert_complete_unchanged(&before, &control.upgrade().await.unwrap().unwrap());
    drop((bot, control, db));
    tokio::fs::remove_dir_all(&root).await.unwrap();
}

#[tokio::test]
async fn ready_failure_of_another_release_leaves_complete_upgrade() {
    let root = std::env::temp_dir().join(format!(
        "complete-ready-mismatch-{:032x}",
        rand::random::<u128>()
    ));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let (db, control, coordinated) = completed_coordinated_upgrade(&root).await;
    let before = control.upgrade().await.unwrap().unwrap();
    assert_eq!(
        control
            .component("bot")
            .await
            .unwrap()
            .installed
            .unwrap()
            .digest,
        coordinated.digest
    );
    let mut other = release_at("bot", 'c', db::CORE_SCHEMA_VERSION);
    other.source_sha = "d".repeat(40);
    let mut child = launch(
        Path::new("/bin/true"),
        &other.source_sha,
        Some(other.clone()),
    )
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(2), child.child.wait())
        .await
        .expect("fixture child did not exit")
        .unwrap();
    let mut bot = offline_controller("bot", control.clone(), &root);
    bot.running = Some(child);
    let error = bot.tick().await.unwrap_err();
    assert!(
        error.to_string().contains("application exited"),
        "{error:#}"
    );
    assert_complete_unchanged(&before, &control.upgrade().await.unwrap().unwrap());
    drop((bot, control, db));
    tokio::fs::remove_dir_all(&root).await.unwrap();
}

/// Records the contract log lines below. With `every_warning`, it also records
/// every WARN or ERROR, and prefixes each line with its level.
struct ContractWarnings {
    logs: Arc<std::sync::Mutex<Vec<String>>>,
    every_warning: bool,
}

impl tracing::Subscriber for ContractWarnings {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        let mut message = String::new();
        event.record(&mut MessageVisit(&mut message));
        let level = *event.metadata().level();
        if message.contains("no capability contract")
            || message.contains("registry unreachable at boot; starting the built-in application")
            || (level == tracing::Level::INFO
                && message.starts_with("waiting for the bot to migrate core schema"))
            || (level == tracing::Level::ERROR
                && message == "discord token rejected; bot held, fix token and restart container")
            || (level == tracing::Level::WARN
                && message == "retrying bot after discord token rejection hold")
            || (self.every_warning && level <= tracing::Level::WARN)
        {
            if self.every_warning {
                message = format!("{level} {message}");
            }
            self.logs.lock().expect("warning log").push(message);
        }
    }

    fn enter(&self, _: &tracing::span::Id) {}

    fn exit(&self, _: &tracing::span::Id) {}
}

struct MessageVisit<'a>(&'a mut String);

impl tracing::field::Visit for MessageVisit<'_> {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            use std::fmt::Write;
            let _ = write!(self.0, "{value:?}");
        }
    }

    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "message" {
            self.0.push_str(value);
        }
    }
}

async fn with_contract_warnings<T>(
    future: impl std::future::Future<Output = T>,
) -> (T, Vec<String>) {
    capture_logs(false, future).await
}

/// Like `with_contract_warnings`, but every WARN or ERROR is recorded too.
async fn with_every_warning<T>(future: impl std::future::Future<Output = T>) -> (T, Vec<String>) {
    capture_logs(true, future).await
}

async fn capture_logs<T>(
    every_warning: bool,
    future: impl std::future::Future<Output = T>,
) -> (T, Vec<String>) {
    let logs = Arc::new(std::sync::Mutex::new(Vec::new()));
    let guard = tracing::subscriber::set_default(ContractWarnings {
        logs: Arc::clone(&logs),
        every_warning,
    });
    let value = future.await;
    drop(guard);
    (value, logs.lock().expect("warning log").clone())
}

async fn open_launcher_db(root: &Path) -> (Db, UpdateControl) {
    let path = root.join("core.db");
    let db = Db::open(&path, 2).unwrap();
    let opts = DbOpenOptions {
        read_only: false,
        path,
        url: String::new(),
        token: String::new(),
        pool_size: 2,
        migrate: false,
        default_prefix: "!".into(),
        retention_days: 1,
    };
    let control = UpdateControl::open(&opts).unwrap().unwrap();
    (db, control)
}

fn uncontracted_selection(role: &str, digest_byte: char, omit_null_upgrade: bool) -> String {
    let mut release = release_at(role, digest_byte, db::CORE_SCHEMA_VERSION);
    release.launcher = None;
    if omit_null_upgrade {
        release.upgrade = None;
    }
    let mut value = serde_json::to_value(&release).unwrap();
    let object = value.as_object_mut().unwrap();
    object.remove("launcher");
    if omit_null_upgrade {
        object.remove("upgrade");
    }
    serde_json::to_string(&value).unwrap()
}

async fn store_desired_launcher(db: &Db, role: &str, raw: &str) {
    let (role, raw) = (role.to_owned(), raw.to_owned());
    let changed = db
        .with_conn(move |conn| {
            conn.execute_bounded(
                "UPDATE component_updates SET desired_launcher=?1,installed_launcher=NULL,state='idle',last_error=NULL WHERE component=?2",
                params![raw, role],
                64 * 1024,
            )
        })
        .await
        .unwrap();
    assert_eq!(changed, 1);
}

async fn assert_idle_without_desired(control: &UpdateControl, role: &str) {
    let row = control.component(role).await.unwrap();
    assert!(row.desired_launcher.is_none(), "{role}");
    assert!(row.installed_launcher.is_none(), "{role}");
    assert_eq!(row.state, "idle", "{role}");
    assert!(row.last_error.is_none(), "{role}");
}

#[tokio::test]
async fn stored_launcher_without_contract_is_cleared_once() {
    let root = std::env::temp_dir().join(format!(
        "launcher-no-contract-{:032x}",
        rand::random::<u128>()
    ));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let (db, control) = open_launcher_db(&root).await;
    // An earlier image has no launcher-revision labels. Stored JSON from before
    // that field also omits a null upgrade, which the current serializer emits.
    let historical = uncontracted_selection("bot", 'a', true);
    let parsed: ComponentRelease = serde_json::from_str(&historical).unwrap();
    assert_ne!(serde_json::to_string(&parsed).unwrap(), historical);
    assert!(parsed.launcher.is_none());
    store_desired_launcher(&db, "bot", &historical).await;
    let current = uncontracted_selection("api", 'b', false);
    assert!(
        serde_json::from_str::<ComponentRelease>(&current)
            .unwrap()
            .launcher
            .is_none()
    );
    store_desired_launcher(&db, "api", &current).await;

    let mut bot = offline_controller("bot", control.clone(), &root);
    let mut api = offline_controller("api", control.clone(), &root);
    let (_, warnings) = with_contract_warnings(async {
        assert!(matches!(
            bot.launcher(&control.component("bot").await.unwrap())
                .await
                .unwrap(),
            ControlStep::Proceed
        ));
        assert!(matches!(
            api.launcher(&control.component("api").await.unwrap())
                .await
                .unwrap(),
            ControlStep::Proceed
        ));
    })
    .await;
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    assert_idle_without_desired(&control, "bot").await;
    assert_idle_without_desired(&control, "api").await;
    let (_, again) = with_contract_warnings(async {
        assert!(matches!(
            bot.launcher(&control.component("bot").await.unwrap())
                .await
                .unwrap(),
            ControlStep::Proceed
        ));
        assert!(matches!(
            api.launcher(&control.component("api").await.unwrap())
                .await
                .unwrap(),
            ControlStep::Proceed
        ));
    })
    .await;
    assert!(again.is_empty(), "{again:?}");
    assert!(!root.join("jmodguard-launcher-next").exists());
    drop((bot, api, control, db));
    tokio::fs::remove_dir_all(&root).await.unwrap();
}

#[tokio::test]
async fn stored_launcher_that_is_not_newer_is_still_cleared() {
    let root = std::env::temp_dir().join(format!(
        "launcher-not-newer-{:032x}",
        rand::random::<u128>()
    ));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let (db, control) = open_launcher_db(&root).await;
    let release = release_at("bot", 'c', db::CORE_SCHEMA_VERSION);
    assert_eq!(
        release.launcher.as_ref().unwrap().revision,
        db::LAUNCHER_REVISION
    );
    store_desired_launcher(&db, "bot", &serde_json::to_string(&release).unwrap()).await;
    let mut bot = offline_controller("bot", control.clone(), &root);
    let (kept, warnings) = with_contract_warnings(async {
        bot.launcher(&control.component("bot").await.unwrap()).await
    })
    .await;
    assert!(matches!(kept.unwrap(), ControlStep::Proceed));
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_idle_without_desired(&control, "bot").await;
    assert!(!root.join("jmodguard-launcher-next").exists());
    drop((bot, control, db));
    tokio::fs::remove_dir_all(&root).await.unwrap();
}

#[tokio::test]
async fn stored_launcher_with_newer_contract_is_still_selected() {
    let root = std::env::temp_dir().join(format!("launcher-newer-{:032x}", rand::random::<u128>()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let (db, control) = open_launcher_db(&root).await;
    let mut objects = HashMap::new();
    let mut release = image(&mut objects, "bot", b"\x7fELFfixture");
    release.launcher.as_mut().unwrap().revision = db::LAUNCHER_REVISION;
    store_desired_launcher(&db, "bot", &serde_json::to_string(&release).unwrap()).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let registry = Registry::new(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new()
                .fallback(get(object))
                .with_state(Arc::new(objects)),
        )
        .await
        .unwrap();
    });
    let mut bot = controller(
        "bot",
        root.join("baked-bot"),
        registry,
        control.clone(),
        &root,
    );
    bot.launcher_revision = db::LAUNCHER_REVISION - 1;
    let (selected, warnings) = with_contract_warnings(async {
        bot.launcher(&control.component("bot").await.unwrap()).await
    })
    .await;
    assert!(matches!(selected.unwrap(), ControlStep::Reexec));
    assert!(warnings.is_empty(), "{warnings:?}");
    let desired = control
        .component("bot")
        .await
        .unwrap()
        .desired_launcher
        .unwrap();
    assert_eq!(desired, release);
    assert_eq!(
        desired.launcher.as_ref().unwrap().revision,
        db::LAUNCHER_REVISION
    );
    let handoff = tokio::fs::read_to_string(root.join("jmodguard-launcher-next"))
        .await
        .unwrap();
    assert!(handoff.ends_with(&format!("{}\n", release.digest)));
    server.abort();
    drop((bot, control, db));
    tokio::fs::remove_dir_all(&root).await.unwrap();
}

#[tokio::test]
async fn read_only_failure_receipt_defers_retry_and_required_reexec() {
    use std::os::unix::fs::PermissionsExt;
    let root =
        std::env::temp_dir().join(format!("readonly-receipt-{:032x}", rand::random::<u128>()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let path = root.join("core.db");
    let db = Db::open(&path, 2).unwrap();
    let candidate = release_at("api", 'a', db::CORE_SCHEMA_VERSION + 5);
    let stamp = now();
    db::record_update_check(&db, "api", "latest", Some(candidate.clone()), None, stamp)
        .await
        .unwrap();
    db::request_component_install(&db, "api", &candidate.digest, stamp)
        .await
        .unwrap();
    drop(db);
    let opts = DbOpenOptions {
        read_only: true,
        path: path.clone(),
        url: String::new(),
        token: String::new(),
        pool_size: 2,
        migrate: false,
        default_prefix: "!".into(),
        retention_days: 1,
    };
    let control = UpdateControl::open(&opts).unwrap().unwrap();
    assert!(!control.writes_locally());
    let script = root.join("sleep-child");
    // `exec` keeps the launched child a single process: killing and reaping it
    // below leaves no grandchild holding the test's inherited output pipes.
    tokio::fs::write(&script, "#!/bin/sh\nexec sleep 60\n")
        .await
        .unwrap();
    tokio::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700))
        .await
        .unwrap();
    let mut service = controller(
        "api",
        root.join("baked-api"),
        Registry::new("http://127.0.0.1:9").unwrap(),
        control,
        &root,
    );
    let child = launch(&script, &"b".repeat(40), None).await.unwrap();
    tokio::fs::write(&child.ready_file, "ready").await.unwrap();
    service.running = Some(child);
    service.readiness_receipt = ReadinessReceipt::Recorded;
    assert!(!service.tick().await.unwrap());
    let pending = service.pending_failure.as_ref().unwrap();
    assert_eq!(
        pending.component.as_ref().unwrap().0.digest,
        candidate.digest
    );
    assert!(
        !service.staging.exists()
            || std::fs::read_dir(&service.staging)
                .unwrap()
                .next()
                .is_none()
    );
    assert!(!service.tick().await.unwrap());
    assert!(service.pending_failure.is_some());
    // Kill and reap the running child before dropping the supervisor: the
    // tokio child's kill_on_drop would stop the shell, but nextest flags the
    // test LEAK if any descendant still holds its stdout/stderr pipes.
    if let Some(mut running) = service.running.take() {
        stop(&mut running).await.unwrap();
    }
    drop(service);

    let mut objects = HashMap::new();
    let mut required = image(&mut objects, "api", b"\x7fELF\x02\x01\x01\x00required");
    required.launcher = Some(db::LauncherCompatibility {
        revision: db::LAUNCHER_REVISION + 1,
        min_revision: db::LAUNCHER_REVISION + 1,
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let registry = Registry::new(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new()
                .fallback(get(object))
                .with_state(Arc::new(objects)),
        )
        .await
        .unwrap();
    });
    let control = UpdateControl::open(&opts).unwrap().unwrap();
    let mut service = controller("api", root.join("baked-api"), registry, control, &root);
    let step = service.required_launcher(&required, None).await.unwrap();
    assert!(matches!(step, ControlStep::Defer));
    assert!(!root.join("jmodguard-launcher-next").exists());
    server.abort();
    drop(service);
    tokio::fs::remove_dir_all(&root).await.unwrap();
}

#[tokio::test]
async fn revision_two_controller_keeps_a_revision_three_launcher_selection() {
    let root = std::env::temp_dir().join(format!(
        "launcher-rev2-keeps-rev3-{:032x}",
        rand::random::<u128>()
    ));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let (db, control) = open_launcher_db(&root).await;
    let mut objects = HashMap::new();
    let mut release = image(&mut objects, "bot", b"\x7fELFfixture");
    release.launcher = Some(db::LauncherCompatibility {
        revision: 3,
        min_revision: 3,
    });
    store_desired_launcher(&db, "bot", &serde_json::to_string(&release).unwrap()).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let registry = Registry::new(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new()
                .fallback(get(object))
                .with_state(Arc::new(objects)),
        )
        .await
        .unwrap();
    });
    let mut bot = controller(
        "bot",
        root.join("baked-bot"),
        registry,
        control.clone(),
        &root,
    );
    bot.launcher_revision = 2;
    let selected = bot
        .launcher(&control.component("bot").await.unwrap())
        .await
        .unwrap();
    assert!(matches!(selected, ControlStep::Reexec));
    let desired = control
        .component("bot")
        .await
        .unwrap()
        .desired_launcher
        .unwrap();
    assert_eq!(desired.digest, release.digest);
    assert_eq!(desired.launcher.unwrap().revision, 3);
    let handoff = tokio::fs::read_to_string(root.join("jmodguard-launcher-next"))
        .await
        .unwrap();
    assert!(handoff.ends_with(&format!("{}\n", release.digest)));
    server.abort();
    drop((bot, control, db));
    tokio::fs::remove_dir_all(&root).await.unwrap();
}

async fn http_application(root: &Path) -> PathBuf {
    let path = root.join("http-api");
    let code = r#"
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
static STOP: AtomicBool = AtomicBool::new(false);
extern "C" fn stop(_: i32) { STOP.store(true, Ordering::SeqCst); }
unsafe extern "C" { fn signal(sig: i32, handler: extern "C" fn(i32)) -> usize; }
fn main() {
    unsafe { signal(15, stop); }
    let maintenance = std::env::var("JMODGUARD_UPDATE_MAINTENANCE").as_deref() == Ok("1");
    let ready = std::path::PathBuf::from(std::env::var("JMODGUARD_READY_FILE").unwrap());
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    std::fs::write(ready.with_extension("port"), port.to_string()).unwrap();
    std::fs::write(ready.with_extension("mode"), if maintenance { "1" } else { "0" }).unwrap();
    std::fs::write(&ready, "ready").unwrap();
    while !STOP.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((mut stream, _)) => {
                let _ = stream.set_read_timeout(Some(std::time::Duration::from_millis(200)));
                let mut buf = [0u8; 1024];
                // TCP may deliver the request head over more than one read.
                let mut n = 0;
                while n < buf.len() && !buf[..n].ends_with(b"\r\n\r\n") {
                    let Ok(read @ 1..) = stream.read(&mut buf[n..]) else { break; };
                    n += read;
                }
                if !buf[..n].ends_with(b"\r\n\r\n") {
                    continue;
                }
                let line = String::from_utf8_lossy(&buf[..n]);
                let (status, body) = if line.starts_with("GET /health") {
                    ("200 OK", "ok")
                } else if line.starts_with("GET /api/me") && !maintenance {
                    ("200 OK", "{\"ok\":true}")
                } else {
                    ("404 Not Found", "missing")
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            Err(_) => break,
        }
    }
}
"#;
    let compiled = tokio::task::spawn_blocking(move || compiled_fixture(code))
        .await
        .unwrap();
    install_fixture(&path, &tokio::fs::read(compiled).await.unwrap()).await;
    path
}

fn read_only_options(path: &Path) -> DbOpenOptions {
    DbOpenOptions {
        read_only: true,
        path: path.to_owned(),
        url: String::new(),
        token: String::new(),
        pool_size: 2,
        migrate: false,
        default_prefix: "!".into(),
        retention_days: 1,
    }
}

async fn application_exchange(ready: &Path, request_target: &str) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    tokio::time::timeout(Duration::from_secs(10), async {
        // The child binds the listener and publishes port and mode before its ready file.
        wait_for_marker(ready).await;
        let port: u16 = tokio::fs::read_to_string(ready.with_extension("port"))
            .await
            .unwrap()
            .parse()
            .unwrap();
        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        let request =
            format!("{request_target} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n");
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).await.unwrap();
        response
    })
    .await
    .expect("application route was not served")
}

async fn application_route(ready: &Path) -> String {
    let response = application_exchange(ready, "GET /api/me").await;
    assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
    response
}

fn elapse_startup_retry(service: &mut Supervisor) {
    let ReceiptSchedule::After(at) = &mut service.activation_receipts.schedule else {
        panic!("unsaved startup receipt should have scheduled a retry");
    };
    *at -= Duration::from_secs(1);
}

async fn api_without_a_writer(binary: &Path, root: &Path, db_path: &Path) {
    let control = UpdateControl::open(&read_only_options(db_path))
        .unwrap()
        .unwrap();
    assert!(!control.writes_locally());
    let hash = "ab".repeat(32);
    let planned = plan_api_startup(&control, "api", &hash, None, None)
        .await
        .unwrap();
    assert!(matches!(
        planned.first(),
        Some(StartupReceipt::BakedLauncher { .. })
    ));
    assert!(matches!(
        planned.get(1),
        Some(StartupReceipt::ObserveLauncher)
    ));
    let mut service = controller(
        "api",
        binary.to_owned(),
        Registry::new("http://127.0.0.1:9").unwrap(),
        control,
        root,
    );
    service.enabled = false;
    service.pending_startup = planned;
    let started = service.tick().await;
    assert!(started.is_ok(), "{started:?}");
    let ready = service
        .running
        .as_ref()
        .expect("normal application was not started")
        .ready_file
        .clone();
    let body = application_route(&ready).await;
    assert!(body.contains("{\"ok\":true}"), "{body}");
    let mode = tokio::fs::read_to_string(ready.with_extension("mode"))
        .await
        .unwrap();
    assert_eq!(mode.trim(), "0");
    assert_eq!(service.pending_startup.len(), 2);
    assert!(
        service
            .control
            .component("api")
            .await
            .unwrap()
            .launcher_sha256
            .is_none()
    );
    service.stop_application().await.unwrap();
}

#[tokio::test]
async fn api_role_serves_the_application_when_startup_receipts_cannot_be_saved() {
    let root = std::env::temp_dir().join(format!(
        "api-startup-nowriter-{:032x}",
        rand::random::<u128>()
    ));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let binary = http_application(&root).await;
    let db_path = root.join("core.db");
    let _db = Db::open(&db_path, 2).unwrap();
    assert!(api_writer_link("", &"x".repeat(32)).is_none());
    assert!(api_writer_link("", "").is_none());
    assert!(api_writer_link("127.0.0.1:9", "short").is_none());
    for name in ["unset", "empty", "secret"] {
        api_without_a_writer(&binary, &root.join(name), &db_path).await;
    }
    drop(_db);
    tokio::fs::remove_dir_all(&root).await.unwrap();
}

#[tokio::test]
async fn api_role_serves_immediately_and_stores_startup_receipts_once_the_bot_is_writer() {
    let root = std::env::temp_dir().join(format!(
        "api-startup-writer-{:032x}",
        rand::random::<u128>()
    ));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let binary = http_application(&root).await;
    let db_path = root.join("core.db");
    let bot_db = Db::open(&db_path, 2).unwrap();
    let secret = "x".repeat(32);
    let mut bot_cfg = jmodguard::config::BotProcessConfig::default();
    bot_cfg.db.path = db_path.clone();
    bot_cfg.bot.control_bind = "127.0.0.1:0".into();
    bot_cfg.bot.control_secret = jmodguard::config::ControlSecret::new(secret.clone());
    let bot = jmodguard_bot::state::BotState::new(bot_cfg, bot_db).unwrap();
    let bound = jmodguard_bot::control_server::spawn(Arc::clone(&bot))
        .unwrap()
        .expect("control listener");
    let link = jmodguard::control::try_writer_link(&bound.to_string(), &secret)
        .unwrap()
        .expect("writer link");
    let control = UpdateControl::open(&read_only_options(&db_path))
        .unwrap()
        .unwrap()
        .with_writer_link(link);
    let hash = "ab".repeat(32);
    let planned = plan_api_startup(&control, "api", &hash, None, None)
        .await
        .unwrap();
    let mut service = controller(
        "api",
        binary,
        Registry::new("http://127.0.0.1:9").unwrap(),
        control,
        &root,
    );
    service.enabled = false;
    service.pending_startup = planned;
    assert!(!service.tick().await.unwrap());
    let ready = service.running.as_ref().unwrap().ready_file.clone();
    let body = application_route(&ready).await;
    assert!(body.contains("{\"ok\":true}"), "{body}");
    assert_eq!(service.pending_startup.len(), 2);
    assert!(
        service
            .control
            .component("api")
            .await
            .unwrap()
            .launcher_sha256
            .is_none()
    );
    bot.activation.mark_lock_held(true);
    assert!(
        db::claim_active_bot(
            &bot.db,
            bot.activation.instance(),
            jmodguard::control::now_ms(),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
        .await
        .unwrap()
    );
    elapse_startup_retry(&mut service);
    assert!(!service.tick().await.unwrap());
    assert!(service.pending_startup.is_empty());
    assert_eq!(
        service
            .control
            .component("api")
            .await
            .unwrap()
            .launcher_sha256
            .as_deref(),
        Some(hash.as_str())
    );
    service.stop_application().await.unwrap();
    drop(bot);
    tokio::fs::remove_dir_all(&root).await.unwrap();
}

#[derive(Clone)]
struct LogCapture(tokio::sync::watch::Sender<Vec<u8>>);

impl std::io::Write for LogCapture {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.send_modify(|log| log.extend_from_slice(bytes));
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Every event on this thread at any level, formatted as the launcher logs
/// it, until the guard is dropped.
pub(super) fn capture_all_logs() -> (
    tokio::sync::watch::Receiver<Vec<u8>>,
    tracing::subscriber::DefaultGuard,
) {
    let (sender, bytes) = tokio::sync::watch::channel(Vec::new());
    let writer = LogCapture(sender);
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing_subscriber::filter::LevelFilter::TRACE)
        .without_time()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    (bytes, tracing::subscriber::set_default(subscriber))
}

fn captured(bytes: &tokio::sync::watch::Receiver<Vec<u8>>) -> String {
    String::from_utf8(bytes.borrow().clone()).unwrap()
}

/// Issue #552: a rolling swap leaves the local bot control link unreachable
/// while the new bot launcher waits for the old pod's fence. Each flush
/// attempt in that window must log one INFO line, and no WARN before the
/// fence-TTL bound. The receipts stay queued and the application still runs.
#[tokio::test]
async fn api_role_startup_receipts_log_one_info_line_per_unreachable_link_attempt() {
    let root = std::env::temp_dir().join(format!(
        "api-startup-unreachable-{:032x}",
        rand::random::<u128>()
    ));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let binary = http_application(&root).await;
    let db_path = root.join("core.db");
    let _db = Db::open(&db_path, 2).unwrap();
    // A configured link with no listener is the swap state from the issue.
    let (addr, _reservation) = jmodguard::control::test_support::reserve_refused_endpoint().await;
    let secret = "x".repeat(32);
    let link = jmodguard::control::try_writer_link(&addr.to_string(), &secret)
        .unwrap()
        .expect("writer link");
    let control = UpdateControl::open(&read_only_options(&db_path))
        .unwrap()
        .unwrap()
        .with_writer_link(link);
    let hash = "ab".repeat(32);
    let planned = plan_api_startup(&control, "api", &hash, None, None)
        .await
        .unwrap();
    let mut service = controller(
        "api",
        binary,
        Registry::new("http://127.0.0.1:9").unwrap(),
        control,
        &root,
    );
    service.enabled = false;
    service.pending_startup = planned;
    let (bytes, capture) = capture_all_logs();
    // Two attempts on consecutive polls, as every deploy produces.
    assert!(!service.tick().await.unwrap());
    elapse_startup_retry(&mut service);
    // #609: the healthy production swap was still waiting at 32s and 49s.
    *service
        .startup_link_down_since
        .as_mut()
        .expect("ongoing outage") -= Duration::from_secs(49);
    assert!(!service.tick().await.unwrap());
    drop(capture);
    assert_eq!(
        service.pending_startup.len(),
        2,
        "unsaved receipts must stay queued for the retry"
    );
    let ready = service
        .running
        .as_ref()
        .expect("normal application was not started")
        .ready_file
        .clone();
    let body = application_route(&ready).await;
    assert!(body.contains("{\"ok\":true}"), "{body}");
    let logs = captured(&bytes);
    let lines = logs
        .matches("launcher startup receipt was not saved")
        .count();
    assert_eq!(lines, 2, "exactly one line per attempt: {logs}");
    assert!(
        !logs.contains("WARN"),
        "no warning before the bound: {logs}"
    );
    service.stop_application().await.unwrap();
    drop(_db);
    tokio::fs::remove_dir_all(&root).await.unwrap();
}

/// A paired-upgrade step from the API launcher that the bot launcher link
/// does not answer is retried on the next poll, not failed. That retry must
/// still log one WARN per attempt with the cause, so a stalled pair is
/// visible at the default level; `forward` itself no longer logs it.
#[tokio::test]
async fn api_role_paired_step_over_an_unreachable_launcher_link_warns_once_per_attempt() {
    let root = std::env::temp_dir().join(format!(
        "api-pair-unreachable-{:032x}",
        rand::random::<u128>()
    ));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let stamp = now();
    let db = Db::open(&root.join("core.db"), 2).unwrap();
    let writer = UpdateControl::from_application(&db);
    let bot = release_at("bot", 'a', db::CORE_SCHEMA_VERSION);
    let api = release_at("api", 'b', db::CORE_SCHEMA_VERSION);
    for item in [&bot, &api] {
        writer
            .checked(&item.component, "latest", Some(item.clone()), None, stamp)
            .await
            .unwrap();
        writer
            .running(&item.component, None, fresh_observation(stamp), stamp)
            .await
            .unwrap();
    }
    let op = writer
        .request_upgrade(&bot.digest, &api.digest, false, stamp)
        .await
        .unwrap();
    // A configured bot launcher link with no listener: the bot launcher is
    // re-executing or still waiting for the fence.
    let (addr, _reservation) = jmodguard::control::test_support::reserve_refused_endpoint().await;
    let link = jmodguard::control::try_writer_link(&addr.to_string(), &"x".repeat(32))
        .unwrap()
        .expect("launcher link");
    let control = UpdateControl::open(&read_only_options(&root.join("core.db")))
        .unwrap()
        .unwrap()
        .with_launcher_link(link);
    let mut service = controller(
        "api",
        root.join("unused-api"),
        Registry::new("http://127.0.0.1:9").unwrap(),
        control,
        &root,
    );
    let (bytes, capture) = capture_all_logs();
    for _ in 0..2 {
        assert!(
            !service.tick_control().await.unwrap(),
            "an unsaved paired step is retried, not failed"
        );
    }
    drop(capture);
    let logs = captured(&bytes);
    let warnings: Vec<&str> = logs
        .lines()
        .filter(|line| line.contains("paired upgrade step was not saved"))
        .collect();
    assert_eq!(warnings.len(), 2, "one line per attempt: {logs}");
    for line in warnings {
        assert!(line.contains("WARN"), "a stalled pair must warn: {logs}");
        assert!(
            line.contains("control link unavailable"),
            "the line must say why: {logs}"
        );
    }
    assert!(
        !logs.contains("receipt was not recorded"),
        "the forwarding layer must not add a second line: {logs}"
    );
    // With no launcher link configured, startup already warned once that
    // paired upgrades cannot advance; each poll must not repeat it.
    let unlinked = UpdateControl::open(&read_only_options(&root.join("core.db")))
        .unwrap()
        .unwrap();
    assert!(!unlinked.has_launcher_link());
    let mut unlinked = controller(
        "api",
        root.join("unused-api"),
        Registry::new("http://127.0.0.1:9").unwrap(),
        unlinked,
        &root,
    );
    let (bytes, capture) = capture_all_logs();
    for _ in 0..2 {
        assert!(!unlinked.tick_control().await.unwrap());
    }
    drop(capture);
    let logs = captured(&bytes);
    assert!(
        !logs.contains("paired upgrade step was not saved"),
        "a missing link is reported once at startup, not every poll: {logs}"
    );
    let stored = writer.upgrade().await.unwrap().unwrap();
    assert_eq!(stored.id, op.id);
    assert_eq!(stored.phase, op.phase, "the pair did not advance");
    assert!(
        stored.error.is_none(),
        "a missing link is not a failed pair"
    );
    drop((service, unlinked, writer, db));
    tokio::fs::remove_dir_all(&root).await.unwrap();
}

#[tokio::test]
async fn api_role_serves_reads_while_a_superseded_launcher_clear_waits_for_the_writer() {
    let root = std::env::temp_dir().join(format!(
        "api-superseded-clear-{:032x}",
        rand::random::<u128>()
    ));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let binary = http_application(&root).await;
    let db_path = root.join("core.db");
    let bot_db = Db::open(&db_path, 2).unwrap();
    let release = release_at("api", 'c', db::CORE_SCHEMA_VERSION);
    assert_eq!(
        release.launcher.as_ref().unwrap().revision,
        db::LAUNCHER_REVISION
    );
    store_desired_launcher(&bot_db, "api", &serde_json::to_string(&release).unwrap()).await;
    let secret = "x".repeat(32);
    let mut bot_cfg = jmodguard::config::BotProcessConfig::default();
    bot_cfg.db.path = db_path.clone();
    bot_cfg.bot.control_bind = "127.0.0.1:0".into();
    bot_cfg.bot.control_secret = jmodguard::config::ControlSecret::new(secret.clone());
    let bot = jmodguard_bot::state::BotState::new(bot_cfg, bot_db).unwrap();
    let bound = jmodguard_bot::control_server::spawn(Arc::clone(&bot))
        .unwrap()
        .expect("control listener");
    let link = jmodguard::control::try_writer_link(&bound.to_string(), &secret)
        .unwrap()
        .expect("writer link");
    let control = UpdateControl::open(&read_only_options(&db_path))
        .unwrap()
        .unwrap()
        .with_writer_link(link);
    assert!(!control.writes_locally());
    let hash = "ab".repeat(32);
    let planned = plan_api_startup(&control, "api", &hash, None, None)
        .await
        .unwrap();
    let mut service = controller(
        "api",
        binary,
        Registry::new("http://127.0.0.1:9").unwrap(),
        control,
        &root,
    );
    assert!(service.enabled);
    service.pending_startup = planned;
    assert!(!service.tick().await.unwrap());
    assert_eq!(
        service
            .pending_startup
            .iter()
            .filter(|receipt| {
                matches!(
                    receipt,
                    StartupReceipt::ClearSuperseded { release: selected }
                        if selected.digest == release.digest
                )
            })
            .count(),
        1
    );
    let ready = service
        .running
        .as_ref()
        .expect("normal application was not started")
        .ready_file
        .clone();
    let health = application_exchange(&ready, "GET /health").await;
    assert!(health.contains("200"), "{health}");
    let body = application_route(&ready).await;
    assert!(body.contains("{\"ok\":true}"), "{body}");
    let mode = tokio::fs::read_to_string(ready.with_extension("mode"))
        .await
        .unwrap();
    assert_eq!(mode.trim(), "0");
    assert_eq!(
        service
            .control
            .component("api")
            .await
            .unwrap()
            .desired_launcher
            .as_ref()
            .map(|selected| selected.digest.as_str()),
        Some(release.digest.as_str())
    );
    assert!(!root.join("jmodguard-launcher-next").exists());
    bot.activation.mark_lock_held(true);
    assert!(
        db::claim_active_bot(
            &bot.db,
            bot.activation.instance(),
            jmodguard::control::now_ms(),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
        .await
        .unwrap()
    );
    elapse_startup_retry(&mut service);
    assert!(!service.tick().await.unwrap());
    let saved = service.control.component("api").await.unwrap();
    assert!(service.pending_startup.is_empty());
    assert_eq!(saved.launcher_sha256.as_deref(), Some(hash.as_str()));
    assert!(saved.desired_launcher.is_none());
    assert!(!service.tick().await.unwrap());
    assert!(
        service
            .control
            .component("api")
            .await
            .unwrap()
            .desired_launcher
            .is_none()
    );
    service.stop_application().await.unwrap();
    drop(bot);
    tokio::fs::remove_dir_all(&root).await.unwrap();
}

#[tokio::test]
async fn api_role_serves_reads_while_an_uncontracted_launcher_clear_waits_for_the_writer() {
    let root = std::env::temp_dir().join(format!(
        "api-uncontracted-clear-{:032x}",
        rand::random::<u128>()
    ));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let binary = http_application(&root).await;
    let db_path = root.join("core.db");
    let bot_db = Db::open(&db_path, 2).unwrap();
    let raw = uncontracted_selection("api", 'd', false);
    let release: ComponentRelease = serde_json::from_str(&raw).unwrap();
    assert!(release.launcher.is_none());
    store_desired_launcher(&bot_db, "api", &raw).await;
    let secret = "x".repeat(32);
    let mut bot_cfg = jmodguard::config::BotProcessConfig::default();
    bot_cfg.db.path = db_path.clone();
    bot_cfg.bot.control_bind = "127.0.0.1:0".into();
    bot_cfg.bot.control_secret = jmodguard::config::ControlSecret::new(secret.clone());
    let bot = jmodguard_bot::state::BotState::new(bot_cfg, bot_db).unwrap();
    let bound = jmodguard_bot::control_server::spawn(Arc::clone(&bot))
        .unwrap()
        .expect("control listener");
    let link = jmodguard::control::try_writer_link(&bound.to_string(), &secret)
        .unwrap()
        .expect("writer link");
    let control = UpdateControl::open(&read_only_options(&db_path))
        .unwrap()
        .unwrap()
        .with_writer_link(link);
    assert!(!control.writes_locally());
    let hash = "ab".repeat(32);
    let planned = plan_api_startup(&control, "api", &hash, None, None)
        .await
        .unwrap();
    let mut service = controller(
        "api",
        binary,
        Registry::new("http://127.0.0.1:9").unwrap(),
        control,
        &root,
    );
    assert!(service.enabled);
    service.pending_startup = planned;
    assert!(!service.tick().await.unwrap());
    assert_eq!(
        service
            .pending_startup
            .iter()
            .filter(|receipt| {
                matches!(
                    receipt,
                    StartupReceipt::ClearUncontracted { release: selected }
                        if selected.digest == release.digest
                )
            })
            .count(),
        1
    );
    let ready = service
        .running
        .as_ref()
        .expect("normal application was not started")
        .ready_file
        .clone();
    let health = application_exchange(&ready, "GET /health").await;
    assert!(health.contains("200"), "{health}");
    let body = application_route(&ready).await;
    assert!(body.contains("{\"ok\":true}"), "{body}");
    let mode = tokio::fs::read_to_string(ready.with_extension("mode"))
        .await
        .unwrap();
    assert_eq!(mode.trim(), "0");
    assert_eq!(
        service
            .control
            .component("api")
            .await
            .unwrap()
            .desired_launcher
            .as_ref()
            .map(|selected| selected.digest.as_str()),
        Some(release.digest.as_str())
    );
    assert!(!root.join("jmodguard-launcher-next").exists());
    bot.activation.mark_lock_held(true);
    assert!(
        db::claim_active_bot(
            &bot.db,
            bot.activation.instance(),
            jmodguard::control::now_ms(),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
        .await
        .unwrap()
    );
    elapse_startup_retry(&mut service);
    assert!(!service.tick().await.unwrap());
    let saved = service.control.component("api").await.unwrap();
    assert!(service.pending_startup.is_empty());
    assert_eq!(saved.launcher_sha256.as_deref(), Some(hash.as_str()));
    assert!(saved.desired_launcher.is_none());
    assert!(!service.tick().await.unwrap());
    assert!(
        service
            .control
            .component("api")
            .await
            .unwrap()
            .desired_launcher
            .is_none()
    );
    service.stop_application().await.unwrap();
    drop(bot);
    tokio::fs::remove_dir_all(&root).await.unwrap();
}

async fn api_waiting_on_uncontracted_clear(
    label: &str,
) -> (
    PathBuf,
    Arc<jmodguard_bot::state::BotState>,
    Supervisor,
    ComponentRelease,
) {
    let root = std::env::temp_dir().join(format!("{label}-{:032x}", rand::random::<u128>()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let binary = http_application(&root).await;
    let db_path = root.join("core.db");
    let bot_db = Db::open(&db_path, 2).unwrap();
    let raw = uncontracted_selection("api", 'd', false);
    let release: ComponentRelease = serde_json::from_str(&raw).unwrap();
    assert!(release.launcher.is_none());
    store_desired_launcher(&bot_db, "api", &raw).await;
    let secret = "x".repeat(32);
    let mut bot_cfg = jmodguard::config::BotProcessConfig::default();
    bot_cfg.db.path = db_path.clone();
    bot_cfg.bot.control_bind = "127.0.0.1:0".into();
    bot_cfg.bot.control_secret = jmodguard::config::ControlSecret::new(secret.clone());
    let bot = jmodguard_bot::state::BotState::new(bot_cfg, bot_db).unwrap();
    let bound = jmodguard_bot::control_server::spawn(Arc::clone(&bot))
        .unwrap()
        .expect("control listener");
    let link = jmodguard::control::try_writer_link(&bound.to_string(), &secret)
        .unwrap()
        .expect("writer link");
    let control = UpdateControl::open(&read_only_options(&db_path))
        .unwrap()
        .unwrap()
        .with_writer_link(link);
    assert!(!control.writes_locally());
    let planned = plan_api_startup(&control, "api", &"ab".repeat(32), None, None)
        .await
        .unwrap();
    let mut service = controller(
        "api",
        binary,
        Registry::new("http://127.0.0.1:9").unwrap(),
        control,
        &root,
    );
    assert!(service.enabled);
    service.pending_startup = planned;
    assert!(!service.tick().await.unwrap());
    assert!(
        service.pending_startup.iter().any(|receipt| {
            matches!(
                receipt,
                StartupReceipt::ClearUncontracted { release: selected }
                    if selected.digest == release.digest
            )
        }),
        "uncontracted clear was not queued"
    );
    assert!(
        service.running.is_some(),
        "normal application was not started"
    );
    (root, bot, service, release)
}

async fn claim_writer(bot: &jmodguard_bot::state::BotState) {
    bot.activation.mark_lock_held(true);
    assert!(
        db::claim_active_bot(
            &bot.db,
            bot.activation.instance(),
            jmodguard::control::now_ms(),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
        .await
        .unwrap()
    );
}

async fn crash_running_child(service: &mut Supervisor) -> u32 {
    let child = service
        .running
        .as_mut()
        .expect("normal application was not started");
    let pid = child.child.id().expect("child pid");
    child.child.start_kill().expect("crash child");
    tokio::time::timeout(Duration::from_secs(2), child.child.wait())
        .await
        .expect("fixture child did not exit")
        .unwrap();
    pid
}

#[tokio::test]
async fn replaced_uncontracted_clear_drains_and_restarts_a_crashed_child() {
    let (root, bot, mut service, queued) =
        api_waiting_on_uncontracted_clear("api-uncontracted-replaced").await;
    let mut replacement = release_at("api", 'e', db::CORE_SCHEMA_VERSION);
    replacement.launcher.as_mut().unwrap().revision = db::LAUNCHER_REVISION + 1;
    assert_ne!(replacement.digest, queued.digest);
    store_desired_launcher(
        &bot.db,
        "api",
        &serde_json::to_string(&replacement).unwrap(),
    )
    .await;
    let crashed = crash_running_child(&mut service).await;
    // The replacement stays selected. Self-update stays off so this tick does
    // not hand the launcher off; restarting the crashed child is the
    // supervision a stuck clear used to skip.
    service.enabled = false;
    claim_writer(&bot).await;
    elapse_startup_retry(&mut service);
    let error = service.tick().await.unwrap_err();
    assert!(
        error.to_string().contains("application exited"),
        "{error:#}"
    );
    assert!(service.pending_startup.is_empty());
    assert!(service.running.is_none());
    let desired = service
        .control
        .component("api")
        .await
        .unwrap()
        .desired_launcher
        .unwrap();
    assert_eq!(desired.digest, replacement.digest);
    assert_eq!(
        desired.launcher.unwrap().revision,
        db::LAUNCHER_REVISION + 1
    );
    *service
        .restart
        .not_before
        .as_mut()
        .expect("child crash backoff") -= POLL;
    assert!(!service.tick().await.unwrap());
    let restarted = service
        .running
        .as_ref()
        .expect("crashed child was not restarted");
    assert_ne!(restarted.child.id(), Some(crashed));
    let ready = restarted.ready_file.clone();
    let body = application_route(&ready).await;
    assert!(body.contains("{\"ok\":true}"), "{body}");
    assert_eq!(
        service
            .control
            .component("api")
            .await
            .unwrap()
            .desired_launcher
            .unwrap()
            .digest,
        replacement.digest
    );
    assert!(service.pending_startup.is_empty());
    service.stop_application().await.unwrap();
    drop(bot);
    tokio::fs::remove_dir_all(&root).await.unwrap();
}

#[tokio::test]
async fn lost_uncontracted_clear_reply_drains_and_restarts_a_crashed_child() {
    let (root, bot, mut service, queued) =
        api_waiting_on_uncontracted_clear("api-uncontracted-lost-reply").await;
    let cleared = bot
        .db
        .with_conn(|conn| {
            conn.execute_bounded(
                "UPDATE component_updates SET desired_launcher=NULL WHERE component=?1 AND desired_launcher IS NOT NULL",
                params!["api"],
                64 * 1024,
            )
        })
        .await
        .unwrap();
    assert_eq!(cleared, 1);
    assert_ne!(queued.digest, "");
    let crashed = crash_running_child(&mut service).await;
    claim_writer(&bot).await;
    elapse_startup_retry(&mut service);
    let error = service.tick().await.unwrap_err();
    assert!(
        error.to_string().contains("application exited"),
        "{error:#}"
    );
    assert!(service.pending_startup.is_empty());
    assert!(service.running.is_none());
    assert!(
        service
            .control
            .component("api")
            .await
            .unwrap()
            .desired_launcher
            .is_none()
    );
    *service
        .restart
        .not_before
        .as_mut()
        .expect("child crash backoff") -= POLL;
    assert!(!service.tick().await.unwrap());
    let restarted = service
        .running
        .as_ref()
        .expect("crashed child was not restarted");
    assert_ne!(restarted.child.id(), Some(crashed));
    let ready = restarted.ready_file.clone();
    let body = application_route(&ready).await;
    assert!(body.contains("{\"ok\":true}"), "{body}");
    assert!(service.pending_startup.is_empty());
    assert!(
        service
            .control
            .component("api")
            .await
            .unwrap()
            .desired_launcher
            .is_none()
    );
    service.stop_application().await.unwrap();
    drop(bot);
    tokio::fs::remove_dir_all(&root).await.unwrap();
}

async fn api_waiting_on_superseded_clear(
    label: &str,
) -> (
    PathBuf,
    Arc<jmodguard_bot::state::BotState>,
    Supervisor,
    ComponentRelease,
) {
    let root = std::env::temp_dir().join(format!("{label}-{:032x}", rand::random::<u128>()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let binary = http_application(&root).await;
    let db_path = root.join("core.db");
    let bot_db = Db::open(&db_path, 2).unwrap();
    let release = release_at("api", 'c', db::CORE_SCHEMA_VERSION);
    assert_eq!(
        release.launcher.as_ref().unwrap().revision,
        db::LAUNCHER_REVISION
    );
    store_desired_launcher(&bot_db, "api", &serde_json::to_string(&release).unwrap()).await;
    let secret = "x".repeat(32);
    let mut bot_cfg = jmodguard::config::BotProcessConfig::default();
    bot_cfg.db.path = db_path.clone();
    bot_cfg.bot.control_bind = "127.0.0.1:0".into();
    bot_cfg.bot.control_secret = jmodguard::config::ControlSecret::new(secret.clone());
    let bot = jmodguard_bot::state::BotState::new(bot_cfg, bot_db).unwrap();
    let bound = jmodguard_bot::control_server::spawn(Arc::clone(&bot))
        .unwrap()
        .expect("control listener");
    let link = jmodguard::control::try_writer_link(&bound.to_string(), &secret)
        .unwrap()
        .expect("writer link");
    let control = UpdateControl::open(&read_only_options(&db_path))
        .unwrap()
        .unwrap()
        .with_writer_link(link);
    assert!(!control.writes_locally());
    let planned = plan_api_startup(&control, "api", &"ab".repeat(32), None, None)
        .await
        .unwrap();
    let mut service = controller(
        "api",
        binary,
        Registry::new("http://127.0.0.1:9").unwrap(),
        control,
        &root,
    );
    assert!(service.enabled);
    service.pending_startup = planned;
    assert!(!service.tick().await.unwrap());
    assert!(
        service.pending_startup.iter().any(|receipt| {
            matches!(
                receipt,
                StartupReceipt::ClearSuperseded { release: selected }
                    if selected.digest == release.digest
            )
        }),
        "superseded clear was not queued"
    );
    assert!(
        service.running.is_some(),
        "normal application was not started"
    );
    (root, bot, service, release)
}

#[tokio::test]
async fn superseded_clear_receipt_retires_when_no_row_matches() {
    let (root, bot, mut service, queued) =
        api_waiting_on_superseded_clear("api-superseded-zero-rows").await;
    let replacement = release_at("api", 'f', db::CORE_SCHEMA_VERSION);
    assert_ne!(
        serde_json::to_string(&replacement).unwrap(),
        serde_json::to_string(&queued).unwrap()
    );
    store_desired_launcher(
        &bot.db,
        "api",
        &serde_json::to_string(&replacement).unwrap(),
    )
    .await;
    let crashed = crash_running_child(&mut service).await;
    // A different stored selection makes the conditional update match zero
    // rows. Leave self-update off so this tick does not clear or hand off
    // that replacement while the crashed child is restarted.
    service.enabled = false;
    claim_writer(&bot).await;
    elapse_startup_retry(&mut service);
    let error = service.tick().await.unwrap_err();
    assert!(
        error.to_string().contains("application exited"),
        "{error:#}"
    );
    assert!(
        service
            .pending_startup
            .iter()
            .all(|receipt| { !matches!(receipt, StartupReceipt::ClearSuperseded { .. }) }),
        "superseded clear stayed queued after zero rows matched"
    );
    assert!(service.pending_startup.is_empty());
    assert!(service.running.is_none());
    assert_eq!(
        service
            .control
            .component("api")
            .await
            .unwrap()
            .desired_launcher
            .unwrap()
            .digest,
        replacement.digest
    );
    *service
        .restart
        .not_before
        .as_mut()
        .expect("child crash backoff") -= POLL;
    assert!(!service.tick().await.unwrap());
    let restarted = service
        .running
        .as_ref()
        .expect("crashed child was not restarted");
    assert_ne!(restarted.child.id(), Some(crashed));
    let ready = restarted.ready_file.clone();
    let body = application_route(&ready).await;
    assert!(body.contains("{\"ok\":true}"), "{body}");
    assert_eq!(
        service
            .control
            .component("api")
            .await
            .unwrap()
            .desired_launcher
            .unwrap()
            .digest,
        replacement.digest
    );
    assert!(service.pending_startup.is_empty());
    service.stop_application().await.unwrap();
    drop(bot);
    tokio::fs::remove_dir_all(&root).await.unwrap();
}

const QUEUED_RELEASED_CORE: i64 = 23;

/// The child is the existing ELF fixture. The app opens a real released
/// baseline after launcher admission and applies the bot-owned migrations.
#[tokio::test]
async fn baked_bot_migrates_queued_protocol3_core_baseline_without_starting_api_early() {
    for stale_meta in [false, true] {
        let root = std::env::temp_dir().join(format!(
            "queued-core-baseline-{:032x}",
            rand::random::<u128>()
        ));
        tokio::fs::create_dir_all(&root).await.unwrap();
        let baked = executable(&root, "baked-bot").await;
        let path = root.join("core.db");
        let db = Db::open_core_baseline_fixture(&path).unwrap();
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("fixtures/queued-core16.json")).unwrap();
        db.with_conn(move |conn| {
            let tx = conn.transaction_immediate()?;
            let journal_exists = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='cleanup_delete_journal')",
                (),
                |row| Ok(row.get::<i64>(0)?),
            )?;
            assert_eq!(journal_exists, 0);
            for row in fixture["component_updates"].as_array().unwrap() {
                // Column names are from this committed synthetic fixture only.
                for (column, value) in row.as_object().unwrap() {
                    if column == "component" {
                        continue;
                    }
                    let sql =
                        format!("UPDATE component_updates SET {column}=?1 WHERE component=?2");
                    let value = match value {
                        serde_json::Value::Null => None,
                        serde_json::Value::String(value) => Some(value.clone()),
                        value => Some(value.to_string()),
                    };
                    tx.execute_bounded(
                        &sql,
                        params![value, row["component"].as_str().unwrap()],
                        64 * 1024,
                    )?;
                }
            }
            for (key, value) in fixture["meta"].as_object().unwrap() {
                let value = value
                    .as_str()
                    .map_or_else(|| value.to_string(), str::to_owned);
                db::write_meta_string_conn(&tx, key, &value)?;
            }
            db::write_meta_string_conn(
                &tx,
                "bootstrap_complete",
                &QUEUED_RELEASED_CORE.to_string(),
            )?;
            if stale_meta {
                for role in ["bot", "api"] {
                    // Failed newer baked boot, followed by rollback to the old app.
                    let value = json!({"source_sha": "f".repeat(40), "core": 18, "guild": 15});
                    db::write_meta_string_conn(
                        &tx,
                        &format!("component_baked_compatibility_{role}_v1"),
                        &value.to_string(),
                    )?;
                }
            }
            tx.commit()
        })
        .await
        .unwrap();
        drop(db);
        let opts = DbOpenOptions {
            path: path.clone(),
            url: String::new(),
            token: String::new(),
            pool_size: 2,
            migrate: false,
            read_only: false,
            default_prefix: "!".into(),
            retention_days: 1,
        };
        let control = UpdateControl::open(&opts).unwrap().unwrap();
        assert_eq!(
            control.schema_version().await.unwrap(),
            QUEUED_RELEASED_CORE
        );
        assert!(control.upgrade().await.unwrap().is_none());
        let before = control.component("bot").await.unwrap();
        assert_eq!(before.observed.as_ref().unwrap().update_protocol, 3);
        assert!(before.installed.is_none() && before.previous.is_none());
        let mut bot = controller(
            "bot",
            baked.clone(),
            Registry::ghcr().unwrap(),
            control.clone(),
            &root,
        );
        // Match real baked startup: bot writes both records; read-only baked API
        // uses its compiled contract, independent of old or stale meta.
        for role in ["bot", "api"] {
            let contract = control
                .baked_compatibility(role, &bot.base_sha, true)
                .await
                .unwrap();
            assert_eq!(contract.core, db::CORE_SCHEMA_VERSION);
            assert_eq!(contract.migration_min_core, QUEUED_RELEASED_CORE);
            assert_eq!(contract.source_sha, bot.base_sha);
            if role == "bot" {
                bot.baked_compatibility = contract;
            }
        }
        let mut api = controller(
            "api",
            baked,
            Registry::ghcr().unwrap(),
            control.clone(),
            &root,
        );
        // The fixture stands in for the maintenance API (whose /health route is
        // application code) and answers on a real socket while it is alive.
        tokio::fs::write(root.join("bind-maintenance-baked-bot"), "127.0.0.1:0")
            .await
            .unwrap();
        // Until the bot migrates, the API waits without a tick error: the main
        // loop would log one at WARN every poll. It logs the wait once at INFO,
        // and nothing at WARN or above.
        let (ticks, logs) =
            with_every_warning(async { (api.tick().await, api.tick().await) }).await;
        assert!(!ticks.0.unwrap() && !ticks.1.unwrap());
        assert!(api.running.is_none());
        tokio::time::timeout(POLL, async {
            let ready = &api
                .maintenance
                .as_ref()
                .expect("live maintenance child")
                .ready_file;
            wait_for_marker(ready).await;
            let addr = tokio::fs::read_to_string(ready)
                .await
                .unwrap()
                .parse()
                .unwrap();
            assert!(read_launcher_health(addr).await);
        })
        .await
        .expect("the launcher keeps a live maintenance child while waiting");
        let waiting = format!(
            "INFO waiting for the bot to migrate core schema {QUEUED_RELEASED_CORE} -> {}",
            db::CORE_SCHEMA_VERSION
        );
        assert_eq!(logs, [waiting], "stale_meta={stale_meta}");
        // Past the bound the wait becomes a tick error again, without the
        // owner recovery advice. The wait keeps its original start.
        let overdue = api
            .core_migration_wait
            .expect("migration wait already started")
            - CORE_MIGRATION_WAIT
            - Duration::from_secs(1);
        api.core_migration_wait = Some(overdue);
        let error = format!("{:#}", api.tick().await.unwrap_err());
        assert!(
            error.contains("is still older than the built-in API schema")
                && !error.contains("owner recovery"),
            "{error}"
        );
        assert_eq!(api.core_migration_wait, Some(overdue));
        assert!(api.running.is_none());
        tokio::fs::write(root.join("hold-baked-bot-ready"), "")
            .await
            .unwrap();
        bot.tick().await.unwrap();
        assert!(
            bot.running.is_some(),
            "baked migrator must start from the v0.2.0 baseline"
        );
        assert!(bot.running.as_ref().unwrap().release.is_none());
        // A crash before bootstrap completes must retain baked migration eligibility.
        bot.stop_child(true).await.unwrap();
        bot.restart_exited_child().await.unwrap();
        assert!(
            bot.running.is_some(),
            "baked migrator must restart from the v0.2.0 baseline"
        );
        // Real application bootstrap applies the remaining migrations and the readiness
        // marker. The ELF child itself deliberately does no DB/application work.
        let migrated = Db::open(&path, 2).unwrap();
        assert_eq!(
            control.schema_version().await.unwrap(),
            db::CORE_SCHEMA_VERSION
        );
        let pending = db::recovered_cleanup_deletes(&migrated, "fixture".into(), 0)
            .await
            .unwrap();
        assert!(pending.is_empty());
        tokio::fs::remove_file(root.join("hold-baked-bot-ready"))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            wait_for_ready_file(&bot).await;
            assert!(bot.report_ready().await.unwrap());
            assert_eq!(bot.readiness_receipt, ReadinessReceipt::Recorded);
        })
        .await
        .expect("migrated bot readiness receipt");
        let after = control.component("bot").await.unwrap();
        assert_eq!(after.desired, before.desired);
        assert_eq!(after.candidate, before.candidate);
        assert!(after.installed.is_none() && after.previous.is_none());
        assert_eq!(after.state, "queued");
        assert_eq!(after.observed.unwrap().min_schema, db::CORE_SCHEMA_VERSION);
        api.restore(&control.component("api").await.unwrap())
            .await
            .unwrap();
        assert!(api.running.is_some());
        api.stop_application().await.unwrap();
        bot.stop_application().await.unwrap();
        drop((api, bot, control, migrated));
        tokio::fs::remove_dir_all(root).await.unwrap();
    }
}

/// A failed control read during the API migration wait keeps the wait's
/// start: the next poll neither logs the wait again nor restarts its bound.
#[tokio::test]
async fn api_migration_wait_keeps_its_start_across_a_failed_control_read() {
    let root = std::env::temp_dir().join(format!("api-wait-read-{:032x}", rand::random::<u128>()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let baked = executable(&root, "baked-bot").await;
    let (db, control) = open_launcher_db(&root).await;
    let set_schema = |version: i64| {
        db.with_conn(move |conn| {
            conn.pragma_update(None, "user_version", version)?;
            Ok(())
        })
    };
    let set_upgrade = |sql: &'static str| {
        db.with_conn_sync(move |conn| {
            let tx = conn.transaction_immediate()?;
            tx.execute_bounded(sql, (), 64 * 1024)?;
            tx.commit()
        })
    };
    set_schema(db::CORE_SCHEMA_VERSION - 1).await.unwrap();
    let state = control.component("api").await.unwrap();
    assert!(state.installed.is_none() && state.observed.is_none());
    let mut api = controller(
        "api",
        baked,
        Registry::ghcr().unwrap(),
        control.clone(),
        &root,
    );
    let ((), logs) = with_every_warning(async {
        api.restore(&state).await.unwrap();
        let since = api.core_migration_wait.expect("API waits for the bot");
        // The API restore reads the upgrade record; an unreadable one fails
        // this poll without ending the wait.
        set_upgrade(
            "INSERT OR REPLACE INTO meta(key,value) VALUES('component_upgrade_v1','invalid')",
        )
        .unwrap();
        let error = api.restore(&state).await.unwrap_err();
        assert!(error.to_string().contains("expected value"), "{error:#}");
        assert_eq!(api.core_migration_wait, Some(since));
        set_upgrade("DELETE FROM meta WHERE key='component_upgrade_v1'").unwrap();
        api.restore(&state).await.unwrap();
        assert_eq!(api.core_migration_wait, Some(since));
    })
    .await;
    let waiting = format!(
        "INFO waiting for the bot to migrate core schema {} -> {}",
        db::CORE_SCHEMA_VERSION - 1,
        db::CORE_SCHEMA_VERSION
    );
    assert_eq!(logs, [waiting]);
    assert!(api.running.is_none());
    // Once the bot has migrated, the built-in API starts and the wait ends.
    set_schema(db::CORE_SCHEMA_VERSION).await.unwrap();
    api.restore(&state).await.unwrap();
    assert!(api.running.is_some() && api.core_migration_wait.is_none());
    api.stop_application().await.unwrap();
    drop((api, control, db));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

/// The API waits only for a migration the bot launcher's built-in restore
/// would run. A database the bot will not migrate keeps the immediate owner
/// recovery refusal, without a wait line or a wait start.
#[tokio::test]
async fn api_waits_only_for_a_migration_the_bot_would_run() {
    let root = std::env::temp_dir().join(format!("api-wait-bot-{:032x}", rand::random::<u128>()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let baked = executable(&root, "baked-bot").await;
    let (db, control) = open_launcher_db(&root).await;
    let stamp = 1_700_000_000;
    // Recorded update control: the bot is not a legacy baseline.
    control
        .running("bot", None, fresh_observation(stamp), stamp)
        .await
        .unwrap();
    let mut api = controller(
        "api",
        baked,
        Registry::ghcr().unwrap(),
        control.clone(),
        &root,
    );
    let waiting = format!(
        "INFO waiting for the bot to migrate core schema {} -> {}",
        db::CORE_SCHEMA_VERSION - 1,
        db::CORE_SCHEMA_VERSION
    );
    for (case, schema, install_bot) in [
        (
            "below the bot's migration range",
            QUEUED_RELEASED_CORE - 1,
            false,
        ),
        ("bot would migrate", db::CORE_SCHEMA_VERSION - 1, false),
        ("installed bot release", db::CORE_SCHEMA_VERSION - 1, true),
    ] {
        if install_bot {
            set_core_schema(&db, db::CORE_SCHEMA_VERSION).await;
            let release = release_at("bot", 'c', db::CORE_SCHEMA_VERSION);
            install_for_outage(&db, &control, &release, stamp).await;
        }
        set_core_schema(&db, schema).await;
        let state = control.component("api").await.unwrap();
        assert!(state.installed.is_none(), "{case}");
        let (result, logs) = with_every_warning(api.restore(&state)).await;
        if case == "bot would migrate" {
            result.unwrap();
            assert!(api.core_migration_wait.is_some(), "{case}");
            assert_eq!(logs, std::slice::from_ref(&waiting), "{case}");
        } else {
            let error = format!("{:#}", result.unwrap_err());
            let expected = if install_bot {
                "baked application cannot open database; use owner recovery"
            } else {
                "upgrade to v0.2.0 first"
            };
            assert!(error.contains(expected), "{case}: {error}");
            assert!(api.core_migration_wait.is_none(), "{case}");
            assert!(logs.is_empty(), "{case}: {logs:?}");
        }
        assert!(api.running.is_none(), "{case}");
    }
    api.stop_application().await.unwrap();
    drop((api, control, db));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

#[tokio::test]
async fn uninstalled_baked_bot_refuses_migration_when_another_release_owns_it() {
    #[derive(Debug)]
    enum Blocker {
        ManagedPrevious,
        NonQueuedDesired,
        NewerObservation,
        PendingUpgrade,
    }

    let root =
        std::env::temp_dir().join(format!("baked-migration-{:032x}", rand::random::<u128>()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let baked = executable(&root, "baked-bot").await;
    let (db, control) = open_launcher_db(&root).await;
    let (registry, _reserved) = refused_registry().await;
    let mut bot = controller(
        "bot",
        baked,
        Registry::new(&registry).unwrap(),
        control.clone(),
        &root,
    );
    let schema = bot.baked_compatibility.core - 1;
    assert!(schema >= bot.baked_compatibility.migration_min_core);
    set_core_schema(&db, schema).await;

    let stamp = 1_700_000_000;
    let target = release_at("bot", 'a', schema);
    let release = serde_json::to_string(&target).unwrap();
    for case in [
        Blocker::ManagedPrevious,
        Blocker::NonQueuedDesired,
        Blocker::NewerObservation,
        Blocker::PendingUpgrade,
    ] {
        let pending_upgrade = matches!(case, Blocker::PendingUpgrade);
        let mut observed = fresh_observation(stamp);
        let (previous, desired, update_state) = match case {
            Blocker::ManagedPrevious => (Some(release.clone()), None, "idle"),
            Blocker::NonQueuedDesired => (None, Some(release.clone()), "failed"),
            Blocker::NewerObservation => {
                observed.max_schema = bot.baked_compatibility.core + 1;
                (None, None, "idle")
            }
            Blocker::PendingUpgrade => (None, None, "idle"),
        };
        let observed = serde_json::to_string(&observed).unwrap();
        db.with_conn(move |conn| {
            conn.execute_bounded(
                "UPDATE component_updates SET previous=?1,desired=?2,state=?3,observed=?4,observed_at=?5 WHERE component='bot'",
                params![previous, desired, update_state, observed, stamp],
                64 * 1024,
            )?;
            Ok(())
        })
        .await
        .unwrap();
        if pending_upgrade {
            let api = release_at("api", 'b', schema);
            control
                .running("api", None, fresh_observation(stamp), stamp)
                .await
                .unwrap();
            for candidate in [&target, &api] {
                control
                    .checked(
                        &candidate.component,
                        "latest",
                        Some(candidate.clone()),
                        None,
                        stamp,
                    )
                    .await
                    .unwrap();
            }
            let upgrade = control
                .request_upgrade(&target.digest, &api.digest, false, stamp)
                .await
                .unwrap();
            assert_eq!(upgrade.phase, Phase::Preparing);
        }
        let state = control.component("bot").await.unwrap();
        assert!(state.installed.is_none(), "{case:?}");
        if pending_upgrade {
            assert_eq!(state.state, "queued");
        }
        let result = bot.restore(&state).await;
        let started = bot.running.is_some();
        if started {
            bot.stop_application().await.unwrap();
        }
        assert!(
            !started,
            "{case:?} must prevent the built-in bot from starting"
        );
        assert_eq!(
            result.unwrap_err().to_string(),
            "baked application cannot open database; use owner recovery",
            "{case:?}"
        );
        assert_eq!(control.schema_version().await.unwrap(), schema, "{case:?}");
    }

    drop((bot, control, db));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

/// Historical desired rows omit `upgrade`. Migration keeps them queued; the
/// next updater pass must refuse each one and later passes must leave it.
#[tokio::test]
async fn stale_schema_selections_without_upgrade_are_refused_once_after_migration() {
    let root = std::env::temp_dir().join(format!(
        "stale-schema-selection-{:032x}",
        rand::random::<u128>()
    ));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let baked = executable(&root, "baked-bot").await;
    let next_bot = executable(&root, "next-bot").await;
    let path = root.join("core.db");
    let db = Db::open_core_baseline_fixture(&path).unwrap();
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/queued-core16.json")).unwrap();
    db.with_conn({
        let fixture = fixture.clone();
        move |conn| {
            let tx = conn.transaction_immediate()?;
            for row in fixture["component_updates"].as_array().unwrap() {
                for (column, value) in row.as_object().unwrap() {
                    if column == "component" {
                        continue;
                    }
                    let sql =
                        format!("UPDATE component_updates SET {column}=?1 WHERE component=?2");
                    let value = match value {
                        serde_json::Value::Null => None,
                        serde_json::Value::String(value) => Some(value.clone()),
                        value => Some(value.to_string()),
                    };
                    tx.execute_bounded(
                        &sql,
                        params![value, row["component"].as_str().unwrap()],
                        64 * 1024,
                    )?;
                }
            }
            for (key, value) in fixture["meta"].as_object().unwrap() {
                let value = value
                    .as_str()
                    .map_or_else(|| value.to_string(), str::to_owned);
                db::write_meta_string_conn(&tx, key, &value)?;
            }
            db::write_meta_string_conn(
                &tx,
                "bootstrap_complete",
                &QUEUED_RELEASED_CORE.to_string(),
            )?;
            tx.commit()
        }
    })
    .await
    .unwrap();
    let raw_desired = db
        .with_conn(|conn| {
            let tx = conn.transaction_primary_snapshot()?;
            let mut rows = Vec::new();
            for role in ["bot", "api"] {
                let raw: String = tx.query_row(
                    "SELECT desired FROM component_updates WHERE component=?1",
                    params![role],
                    |row| Ok(row.get(0)?),
                )?;
                rows.push(raw);
            }
            tx.finish_read()?;
            Ok(rows)
        })
        .await
        .unwrap();
    for raw in &raw_desired {
        let parsed: ComponentRelease = serde_json::from_str(raw).unwrap();
        assert_ne!(serde_json::to_string(&parsed).unwrap(), *raw);
        assert!(parsed.upgrade.is_none(), "{raw}");
        assert_eq!(parsed.max_schema, 15, "{raw}");
    }
    drop(db);
    let opts = DbOpenOptions {
        path: path.clone(),
        url: String::new(),
        token: String::new(),
        pool_size: 2,
        migrate: false,
        read_only: false,
        default_prefix: "!".into(),
        retention_days: 1,
    };
    let control = UpdateControl::open(&opts).unwrap().unwrap();
    assert_eq!(
        control.schema_version().await.unwrap(),
        QUEUED_RELEASED_CORE
    );
    let mut bot = controller(
        "bot",
        baked.clone(),
        Registry::ghcr().unwrap(),
        control.clone(),
        &root,
    );
    for role in ["bot", "api"] {
        let contract = control
            .baked_compatibility(role, &bot.base_sha, true)
            .await
            .unwrap();
        assert_eq!(contract.core, db::CORE_SCHEMA_VERSION);
        if role == "bot" {
            bot.baked_compatibility = contract;
        }
    }
    let mut api = controller(
        "api",
        baked,
        Registry::ghcr().unwrap(),
        control.clone(),
        &root,
    );
    tokio::fs::write(root.join("hold-baked-bot-ready"), "")
        .await
        .unwrap();
    bot.tick().await.unwrap();
    assert!(bot.running.is_some());
    let migrated = Db::open(&path, 2).unwrap();
    assert_eq!(
        control.schema_version().await.unwrap(),
        db::CORE_SCHEMA_VERSION
    );
    api.tick().await.unwrap();
    assert!(api.running.is_some());
    tokio::fs::remove_file(root.join("hold-baked-bot-ready"))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        for service in [&mut bot, &mut api] {
            wait_for_ready_file(service).await;
            assert!(service.report_ready().await.unwrap());
            assert_eq!(service.readiness_receipt, ReadinessReceipt::Recorded);
        }
    })
    .await
    .expect("migrated child readiness receipts");
    for role in ["bot", "api"] {
        let queued = control.component(role).await.unwrap();
        assert!(
            queued.desired.is_some(),
            "{role} queue cleared during migration"
        );
        assert_eq!(queued.state, "queued", "{role}");
        assert!(queued.installed.is_none(), "{role}");
    }
    assert!(!bot.tick().await.unwrap());
    assert!(!api.tick().await.unwrap());
    let mut refused_at = Vec::new();
    for role in ["bot", "api"] {
        let row = control.component(role).await.unwrap();
        assert!(
            row.desired.is_none(),
            "{role} selection was rechecked without settling"
        );
        assert_eq!(row.state, "failed", "{role}");
        let error = row.last_error.unwrap();
        assert!(
            error.contains("candidate cannot open current database schema"),
            "{role}: {error}"
        );
        refused_at.push(error);
        assert!(row.installed.is_none(), "{role}");
    }
    let bot_pid = bot.running.as_ref().unwrap().child.id();
    let api_pid = api.running.as_ref().unwrap().child.id();
    assert!(bot.running.as_ref().unwrap().release.is_none());
    assert!(api.running.as_ref().unwrap().release.is_none());
    for _ in 0..3 {
        assert!(!bot.tick().await.unwrap());
        assert!(!api.tick().await.unwrap());
    }
    assert_eq!(bot.running.as_ref().unwrap().child.id(), bot_pid);
    assert_eq!(api.running.as_ref().unwrap().child.id(), api_pid);
    for (role, error) in ["bot", "api"].into_iter().zip(refused_at) {
        let row = control.component(role).await.unwrap();
        assert!(row.desired.is_none(), "{role}");
        assert_eq!(row.state, "failed", "{role}");
        assert_eq!(row.last_error.as_deref(), Some(error.as_str()), "{role}");
    }

    let mut objects = HashMap::new();
    let bytes = tokio::fs::read(&next_bot).await.unwrap();
    let mut release = image(&mut objects, "bot", &bytes);
    release.min_schema = db::CORE_SCHEMA_VERSION;
    release.max_schema = db::CORE_SCHEMA_VERSION;
    release.result_schema = db::CORE_SCHEMA_VERSION;
    release.upgrade.as_mut().unwrap().guild_schema = db::guild_data::SCHEMA_VERSION;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let registry = Registry::new(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new()
                .fallback(get(object))
                .with_state(Arc::new(objects)),
        )
        .await
        .unwrap();
    });
    bot.registry = registry;
    control
        .checked("bot", "latest", Some(release.clone()), None, now())
        .await
        .unwrap();
    let install_db = Db::open(&path, 2).unwrap();
    db::request_component_install(&install_db, "bot", &release.digest, now())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        assert!(!bot.tick().await.unwrap());
        tick_after_ready(&mut bot).await;
    })
    .await
    .expect("compatible selection did not apply");
    let applied = control.component("bot").await.unwrap();
    assert_eq!(applied.state, "running");
    assert_eq!(applied.installed.unwrap().digest, release.digest);
    assert_eq!(applied.desired.unwrap().digest, release.digest);
    assert!(applied.last_error.is_none());
    assert_ne!(bot.running.as_ref().unwrap().child.id(), bot_pid);
    assert_eq!(
        bot.running
            .as_ref()
            .unwrap()
            .release
            .as_ref()
            .unwrap()
            .digest,
        release.digest
    );
    assert_eq!(api.running.as_ref().unwrap().child.id(), api_pid);
    assert!(control.component("api").await.unwrap().desired.is_none());
    bot.stop_application().await.unwrap();
    api.stop_application().await.unwrap();
    server.abort();
    drop((api, bot, control, migrated, install_db));
    tokio::fs::remove_dir_all(&root).await.unwrap();
}

async fn launcher_health_responds(addr: std::net::SocketAddr) -> bool {
    tokio::time::timeout(Duration::from_millis(200), read_launcher_health(addr))
        .await
        .unwrap_or(false)
}

async fn read_launcher_health(addr: std::net::SocketAddr) -> bool {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let Ok(mut stream) = tokio::net::TcpStream::connect(addr).await else {
        return false;
    };
    if stream
        .write_all(b"GET /health HTTP/1.0\r\n\r\n")
        .await
        .is_err()
    {
        return false;
    }
    const OK: &[u8] = b"HTTP/1.1 200";
    let mut prefix = [0; OK.len()];
    stream.read_exact(&mut prefix).await.is_ok() && prefix == OK
}

async fn assert_launcher_health(addr: std::net::SocketAddr, reason: &str) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    for (path, status, body) in [
        ("/health", "HTTP/1.1 200 OK", "ok"),
        ("/ready", "HTTP/1.1 503 Service Unavailable", reason),
    ] {
        let response = tokio::time::timeout(Duration::from_secs(2), async {
            let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
            stream
                .write_all(format!("GET {path} HTTP/1.0\r\n\r\n").as_bytes())
                .await
                .unwrap();
            let mut response = String::new();
            stream.read_to_string(&mut response).await.unwrap();
            response
        })
        .await
        .unwrap();
        assert!(response.starts_with(status), "{response}");
        assert_eq!(response.split_once("\r\n\r\n").unwrap().1, body);
    }
}

#[tokio::test]
async fn exited_bot_serves_health_while_tick_database_is_stalled() {
    let root = std::env::temp_dir().join(format!("health-stall-{:032x}", rand::random::<u128>()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let db = Db::open(&root.join("core.db"), 2).unwrap();
    let mut bot = offline_controller("bot", UpdateControl::from_application(&db), &root);
    let child = executable(&root, "health-child").await;
    let bind_request = root.join("bind-health-health-child");
    tokio::fs::write(
        &bind_request,
        std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, 0)).to_string(),
    )
    .await
    .unwrap();
    bot.start(&child, &"b".repeat(40), None).await.unwrap();
    let bound = root.join("health-bound-health-child");
    tokio::time::timeout(POLL, async {
        while !bound.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("child never bound health");
    let addr: std::net::SocketAddr = tokio::fs::read_to_string(&bound)
        .await
        .unwrap()
        .parse()
        .unwrap();
    bot.health_bind = Some(addr.to_string());
    tokio::fs::write(&bind_request, addr.to_string())
        .await
        .unwrap();
    bot.idle().await.unwrap();
    assert!(bot.health.is_none(), "live child owns health");
    let exit = root.join("exit-code-health-child");
    publish_exit_code(&exit, 1).await;
    tokio::time::timeout(POLL, bot.running.as_mut().unwrap().child.wait())
        .await
        .unwrap()
        .unwrap();

    // Occupy both real database connections. The production tick cannot finish
    // its first control read until these channels are released, even on panic.
    let mut releases = Vec::new();
    let mut blockers = Vec::new();
    for _ in 0..2 {
        let db = db.clone();
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let (entered, ready) = tokio::sync::oneshot::channel();
        releases.push(release);
        blockers.push(tokio::spawn(async move {
            db.with_conn(move |_| {
                let _ = entered.send(());
                let _ = wait.recv();
                Ok(())
            })
            .await
            .unwrap();
        }));
        ready.await.unwrap();
    }
    let tick = tokio::spawn(async move {
        let result = bot.tick().await;
        (bot, result)
    });
    tokio::time::timeout(POLL, async {
        loop {
            if tokio::net::TcpStream::connect(addr).await.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_launcher_health(addr, "not ready").await;
    })
    .await
    .expect("health remained unbound behind the stalled database step");
    tokio::time::sleep(POLL).await;
    assert!(!tick.is_finished(), "database step must still be stalled");
    assert_launcher_health(addr, "not ready").await;
    drop(releases);
    for blocker in blockers {
        blocker.await.unwrap();
    }
    let (mut bot, result) = tokio::time::timeout(POLL, tick).await.unwrap().unwrap();
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("application exited")
    );
    assert_launcher_health(addr, "not ready").await;

    // Failed binds return to the poll loop without losing the next retry.
    bot.end_idle().await.unwrap();
    let occupied = tokio::net::TcpListener::bind(addr).await.unwrap();
    for _ in 0..2 {
        let error = tokio::time::timeout(POLL, bot.tick())
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::AddrInUse
        );
        assert!(bot.health.is_none());
    }
    drop(occupied);
    // Backoff has elapsed. A bad control row must not skip the restart, and the
    // live child keeps the health socket while that read fails.
    bot.restart.not_before = None;
    tokio::fs::remove_file(&exit).await.unwrap();
    tokio::fs::remove_file(&bound).await.unwrap();
    db.with_conn_sync(|conn| {
        let tx = conn.transaction_immediate()?;
        tx.execute_bounded(
            "INSERT OR REPLACE INTO meta(key,value) VALUES('component_upgrade_v1','invalid')",
            (),
            64 * 1024,
        )?;
        tx.commit()
    })
    .unwrap();
    let error = bot.tick().await.unwrap_err();
    assert!(error.to_string().contains("expected value"), "{error:#}");
    assert!(
        bot.running.is_some(),
        "control error must not skip the local restart"
    );
    assert!(bot.health.is_none(), "live child owns health");
    tokio::time::timeout(POLL, async {
        while !bound.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("restarted child never bound health");
    assert_eq!(
        tokio::net::TcpListener::bind(addr)
            .await
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::AddrInUse
    );

    // A replacement must acquire the same socket after the launcher releases it.
    bot.stop_application().await.unwrap();
    assert_launcher_health(addr, "not ready").await;
    tokio::fs::remove_file(&bound).await.unwrap();
    bot.start(&child, &"b".repeat(40), None).await.unwrap();
    assert!(bot.health.is_none());
    tokio::time::timeout(POLL, async {
        while !bound.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("replacement never acquired health");
    assert_eq!(
        tokio::net::TcpListener::bind(addr)
            .await
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::AddrInUse
    );
    bot.stop_application().await.unwrap();
    assert_launcher_health(addr, "not ready").await;
    bot.end_idle().await.unwrap();
    let released = tokio::net::TcpListener::bind(addr).await.unwrap();
    drop((released, bot, db));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn running_bot_exit_during_stalled_tick_restores_health() {
    let root =
        std::env::temp_dir().join(format!("health-stall-live-{:032x}", rand::random::<u128>()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let db = Db::open(&root.join("core.db"), 2).unwrap();
    let mut bot = offline_controller("bot", UpdateControl::from_application(&db), &root);
    let child = executable(&root, "health-live").await;
    let bind_request = root.join("bind-health-health-live");
    tokio::fs::write(
        &bind_request,
        std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, 0)).to_string(),
    )
    .await
    .unwrap();
    bot.start(&child, &"b".repeat(40), None).await.unwrap();
    let bound = root.join("health-bound-health-live");
    tokio::time::timeout(POLL, async {
        while !bound.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("child never bound health");
    let addr: std::net::SocketAddr = tokio::fs::read_to_string(&bound)
        .await
        .unwrap()
        .parse()
        .unwrap();
    bot.health_bind = Some(addr.to_string());
    tokio::fs::write(&bind_request, addr.to_string())
        .await
        .unwrap();
    bot.idle().await.unwrap();
    assert!(bot.health.is_none(), "live child owns health");

    // Hold every pool permit before the tick. One current-thread yield then
    // polls tick() through its live-child check and parks it on the database
    // acquire, before this test is allowed to exit the child.
    let mut releases = Vec::new();
    let mut blockers = Vec::new();
    for _ in 0..2 {
        let db = db.clone();
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let (entered, ready) = tokio::sync::oneshot::channel();
        releases.push(release);
        blockers.push(tokio::spawn(async move {
            db.with_conn(move |_| {
                let _ = entered.send(());
                let _ = wait.recv();
                Ok(())
            })
            .await
            .unwrap();
        }));
        ready.await.unwrap();
    }
    let tick = tokio::spawn(async move {
        let result = bot.tick().await;
        (bot, result)
    });
    tokio::task::yield_now().await;
    assert!(
        !tick.is_finished(),
        "database step must stall while the child is still running"
    );
    assert!(
        !launcher_health_responds(addr).await,
        "launcher must not own health before the live child exits"
    );
    publish_exit_code(root.join("exit-code-health-live"), 1).await;
    let recovered = tokio::time::timeout(POLL, async {
        loop {
            if launcher_health_responds(addr).await {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(
        recovered.is_ok(),
        "health remained unbound after the child exited during the stalled database step"
    );
    assert_launcher_health(addr, "not ready").await;
    assert!(
        !tick.is_finished(),
        "database step must still be stalled after health returns"
    );
    drop(releases);
    for blocker in blockers {
        blocker.await.unwrap();
    }
    let (mut bot, result) = tokio::time::timeout(POLL, tick).await.unwrap().unwrap();
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("application exited")
    );
    assert_launcher_health(addr, "not ready").await;
    bot.end_idle().await.unwrap();
    drop((bot, db));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

fn child_start_count(root: &std::path::Path, name: &str) -> usize {
    let Ok(text) = std::fs::read_to_string(root.join("events")) else {
        return 0;
    };
    text.lines()
        .filter(|line| *line == format!("{name}.start"))
        .count()
}

fn watch_fixture_changes(
    root: &Path,
    mask: u32,
) -> std::io::Result<tokio::io::unix::AsyncFd<std::fs::File>> {
    use std::os::unix::ffi::OsStrExt;

    let path = std::ffi::CString::new(root.as_os_str().as_bytes())?;
    // SAFETY: inotify_init1 accepts these flags and returns a new fd on success.
    let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: the successful call returned a unique fd owned by this file.
    let file = unsafe { std::fs::File::from_raw_fd(fd) };
    // SAFETY: the fd remains open and path is a valid NUL-terminated string.
    if unsafe { libc::inotify_add_watch(file.as_raw_fd(), path.as_ptr(), mask) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: AsyncFd takes ownership of the File and its stable descriptor.
    unsafe { tokio::io::unix::AsyncFd::register_with_interest(file, tokio::io::Interest::READABLE) }
        .map_err(Into::into)
}

#[tokio::test(flavor = "current_thread")]
async fn rejected_token_exit_during_stalled_tick_keeps_hold_reason() {
    let root = std::env::temp_dir().join(format!(
        "health-stall-token-{:032x}",
        rand::random::<u128>()
    ));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let db = Db::open(&root.join("core.db"), 2).unwrap();
    let mut bot = offline_controller("bot", UpdateControl::from_application(&db), &root);
    let child = executable(&root, "health-token").await;
    let bind_request = root.join("bind-health-health-token");
    tokio::fs::write(&bind_request, "127.0.0.1:0")
        .await
        .unwrap();
    bot.start(&child, &"b".repeat(40), None).await.unwrap();
    let bound = root.join("health-bound-health-token");
    tokio::time::timeout(POLL, async {
        while !bound.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("child never bound health");
    let addr: std::net::SocketAddr = tokio::fs::read_to_string(&bound)
        .await
        .unwrap()
        .parse()
        .unwrap();
    bot.health_bind = Some(addr.to_string());
    tokio::fs::write(&bind_request, addr.to_string())
        .await
        .unwrap();
    bot.idle().await.unwrap();
    assert!(bot.health.is_none());
    let mut releases = Vec::new();
    let mut blockers = Vec::new();
    for _ in 0..2 {
        let db = db.clone();
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let (entered, ready) = tokio::sync::oneshot::channel();
        releases.push(release);
        blockers.push(tokio::spawn(async move {
            db.with_conn(move |_| {
                let _ = entered.send(());
                let _ = wait.recv();
                Ok(())
            })
            .await
            .unwrap();
        }));
        ready.await.unwrap();
    }
    let tick = tokio::spawn(async move {
        let result = bot.tick().await;
        (bot, result)
    });
    tokio::task::yield_now().await;
    assert!(
        !tick.is_finished(),
        "database step must stall while the child is running"
    );
    publish_exit_code(
        root.join("exit-code-health-token"),
        jmodguard::launcher_child::DISCORD_TOKEN_REJECTED_EXIT_CODE,
    )
    .await;
    tokio::time::timeout(POLL, async {
        loop {
            if launcher_health_responds(addr).await {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("health remained unbound after token rejection during the stalled step");
    assert_launcher_health(addr, "discord token rejected").await;
    assert!(!tick.is_finished());
    drop(releases);
    for blocker in blockers {
        blocker.await.unwrap();
    }
    let (mut bot, result) = tokio::time::timeout(POLL, tick).await.unwrap().unwrap();
    assert!(!result.unwrap());
    assert!(bot.restart.auth_admission == AuthAdmission::Held);
    assert!(bot.running.is_none());
    assert_eq!(child_start_count(&root, "health-token"), 1);
    assert!(!bot.tick().await.unwrap());
    assert!(
        bot.running.is_none(),
        "token hold must not restart the child"
    );
    assert_eq!(child_start_count(&root, "health-token"), 1);
    assert_launcher_health(addr, "discord token rejected").await;
    bot.end_idle().await.unwrap();
    drop((bot, db));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

/// Exit 78 lands after the opening hold check and before `idle`. The token
/// listener has to be up while a control read is still stalled, and the child
/// must not be restarted.
#[tokio::test(flavor = "current_thread")]
async fn token_exit_before_idle_keeps_health_during_stalled_control() {
    let name = "health-token-idle";
    let root =
        std::env::temp_dir().join(format!("health-token-idle-{:032x}", rand::random::<u128>()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let db = Db::open(&root.join("core.db"), 2).unwrap();
    let mut bot = offline_controller("bot", UpdateControl::from_application(&db), &root);
    let child = executable(&root, name).await;
    let bind_request = root.join(format!("bind-health-{name}"));
    tokio::fs::write(&bind_request, "127.0.0.1:0")
        .await
        .unwrap();
    bot.start(&child, &"b".repeat(40), None).await.unwrap();
    let bound = root.join(format!("health-bound-{name}"));
    tokio::time::timeout(POLL, async {
        while !bound.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("child never bound health");
    let addr: std::net::SocketAddr = tokio::fs::read_to_string(&bound)
        .await
        .unwrap()
        .parse()
        .unwrap();
    bot.health_bind = Some(addr.to_string());
    tokio::fs::write(&bind_request, addr.to_string())
        .await
        .unwrap();
    bot.idle().await.unwrap();
    assert!(bot.health.is_none(), "live child owns health");
    let pid = bot
        .running
        .as_ref()
        .unwrap()
        .child
        .id()
        .expect("live child pid");
    let (release_gate, gate) = tokio::sync::oneshot::channel();
    bot.before_idle_gate = Some(gate);
    let control = bot.control.clone();

    let mut releases = Vec::new();
    let mut blockers = Vec::new();
    for _ in 0..2 {
        let db = db.clone();
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let (entered, ready) = tokio::sync::oneshot::channel();
        releases.push(release);
        blockers.push(tokio::spawn(async move {
            db.with_conn(move |_| {
                let _ = entered.send(());
                let _ = wait.recv();
                Ok(())
            })
            .await
            .unwrap();
        }));
        ready.await.unwrap();
    }
    let tick = tokio::spawn(async move {
        let result = bot.tick().await;
        (bot, result)
    });
    tokio::task::yield_now().await;
    assert!(
        !tick.is_finished(),
        "tick must wait after the hold check while the child is still alive"
    );
    assert!(
        !launcher_health_responds(addr).await,
        "launcher must not own health before the token exit"
    );
    publish_exit_code(
        root.join(format!("exit-code-{name}")),
        jmodguard::launcher_child::DISCORD_TOKEN_REJECTED_EXIT_CODE,
    )
    .await;
    tokio::time::timeout(POLL, async {
        loop {
            if child_is_zombie(pid) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("child did not exit 78 before idle");
    let stalled = tokio::spawn(async move { control.component("bot").await });
    tokio::task::yield_now().await;
    assert!(
        !stalled.is_finished(),
        "control read must be stalled before idle runs"
    );
    release_gate.send(()).unwrap();
    tokio::time::timeout(POLL, async {
        loop {
            if launcher_health_responds(addr).await {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("health stayed down after exit 78 while the control read was stalled");
    assert!(
        !stalled.is_finished(),
        "control read must still be stalled after health returns"
    );
    assert_launcher_health(addr, "discord token rejected").await;
    let (mut bot, result) = tokio::time::timeout(POLL, tick).await.unwrap().unwrap();
    assert!(!result.unwrap());
    assert!(
        !stalled.is_finished(),
        "binding health must not wait for the stalled control read"
    );
    assert!(bot.restart.auth_admission == AuthAdmission::Held);
    assert!(bot.running.is_none());
    assert!(bot.restart_intent == RestartIntent::Stopped);
    assert_eq!(child_start_count(&root, name), 1);
    assert!(!bot.tick().await.unwrap());
    assert!(
        bot.running.is_none(),
        "token hold must not restart the child"
    );
    assert_eq!(child_start_count(&root, name), 1);
    assert_launcher_health(addr, "discord token rejected").await;
    drop(releases);
    for blocker in blockers {
        blocker.await.unwrap();
    }
    stalled.await.unwrap().unwrap();
    bot.end_idle().await.unwrap();
    drop((bot, db));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

/// Hold both pooled connections. The next supervisor read parks until `releases` is dropped.
async fn block_sqlite_pool(
    db: &Db,
) -> (
    Vec<std::sync::mpsc::Sender<()>>,
    Vec<tokio::task::JoinHandle<()>>,
) {
    let mut releases = Vec::new();
    let mut blockers = Vec::new();
    for _ in 0..2 {
        let db = db.clone();
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let (entered, ready) = tokio::sync::oneshot::channel();
        releases.push(release);
        blockers.push(tokio::spawn(async move {
            db.with_conn(move |_| {
                let _ = entered.send(());
                let _ = wait.recv();
                Ok(())
            })
            .await
            .unwrap();
        }));
        ready.await.unwrap();
    }
    (releases, blockers)
}

/// Exit 1 lands after `idle` saw the child alive and before the pre-control hold
/// check. That check reaps it. `/health` has to answer within one poll while the
/// SQLite pool is still blocked, and the exit is counted once for restart.
#[tokio::test(flavor = "current_thread")]
async fn ordinary_exit_after_idle_keeps_health_during_stalled_control() {
    let name = "health-ordinary-idle";
    let root = std::env::temp_dir().join(format!(
        "health-ordinary-idle-{:032x}",
        rand::random::<u128>()
    ));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let db = Db::open(&root.join("core.db"), 2).unwrap();
    let mut bot = offline_controller("bot", UpdateControl::from_application(&db), &root);
    let child = executable(&root, name).await;
    let bind_request = root.join(format!("bind-health-{name}"));
    tokio::fs::write(&bind_request, "127.0.0.1:0")
        .await
        .unwrap();
    bot.start(&child, &"b".repeat(40), None).await.unwrap();
    let bound = root.join(format!("health-bound-{name}"));
    tokio::time::timeout(POLL, async {
        while !bound.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("child never bound health");
    let addr: std::net::SocketAddr = tokio::fs::read_to_string(&bound)
        .await
        .unwrap()
        .parse()
        .unwrap();
    bot.health_bind = Some(addr.to_string());
    tokio::fs::write(&bind_request, addr.to_string())
        .await
        .unwrap();
    bot.idle().await.unwrap();
    assert!(bot.health.is_none(), "live child owns health");
    let pid = bot
        .running
        .as_ref()
        .unwrap()
        .child
        .id()
        .expect("live child pid");
    let (release_gate, gate) = tokio::sync::oneshot::channel();
    bot.after_idle_gate = Some(gate);
    let (releases, blockers) = block_sqlite_pool(&db).await;
    let tick = tokio::spawn(async move {
        let result = bot.tick().await;
        (bot, result)
    });
    tokio::task::yield_now().await;
    assert!(
        !tick.is_finished(),
        "tick must wait after idle while the child is still alive"
    );
    assert!(
        !launcher_health_responds(addr).await,
        "launcher must not own health before the ordinary exit"
    );
    let exit = root.join(format!("exit-code-{name}"));
    publish_exit_code(&exit, 1).await;
    tokio::time::timeout(POLL, async {
        loop {
            if child_is_zombie(pid) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("child did not exit 1 before the pre-control hold check");
    release_gate.send(()).unwrap();
    tokio::time::timeout(POLL, async {
        loop {
            if launcher_health_responds(addr).await {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("health stayed down after exit 1 while the database was blocked");
    assert!(
        !tick.is_finished(),
        "database must still be blocked after health returns"
    );
    assert_launcher_health(addr, "not ready").await;
    drop(releases);
    for blocker in blockers {
        blocker.await.unwrap();
    }
    let (mut bot, result) = tokio::time::timeout(POLL, tick).await.unwrap().unwrap();
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("application exited")
    );
    assert_launcher_health(addr, "not ready").await;
    assert!(bot.restart_intent == RestartIntent::Retry);
    assert!(bot.restart.waiting(Instant::now()));
    assert_eq!(bot.restart.failures, 1);
    assert!(bot.running.is_none());
    assert_eq!(child_start_count(&root, name), 1);
    assert!(!bot.tick().await.unwrap());
    assert_eq!(
        child_start_count(&root, name),
        1,
        "backoff must hold the restart"
    );
    bot.restart.not_before = None;
    tokio::fs::remove_file(&exit).await.unwrap();
    tokio::fs::remove_file(&bound).await.unwrap();
    let marker_changes = watch_fixture_changes(&root, libc::IN_MOVED_TO).unwrap();
    bot.tick().await.unwrap();
    // The child records its start before publishing the health-bound marker.
    tokio::time::timeout(POLL, async {
        use std::io::Read;
        let mut events = [0; 4096];
        while !bound.exists() {
            marker_changes
                .async_io(tokio::io::Interest::READABLE, |mut file| {
                    file.read(&mut events)
                })
                .await
                .unwrap();
        }
    })
    .await
    .expect("restarted child never published its health-bound marker");
    assert_eq!(child_start_count(&root, name), 2);
    bot.stop_application().await.unwrap();
    bot.end_idle().await.unwrap();
    drop((bot, db));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

/// The child is still alive when the tick parks on a blocked SQLite pool, then
/// exits 1. `/health` has to answer within one poll before that read finishes.
#[tokio::test(flavor = "current_thread")]
async fn ordinary_exit_during_blocked_pool_restores_health() {
    let name = "health-ordinary-pool";
    let root = std::env::temp_dir().join(format!(
        "health-ordinary-pool-{:032x}",
        rand::random::<u128>()
    ));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let db = Db::open(&root.join("core.db"), 2).unwrap();
    let mut bot = offline_controller("bot", UpdateControl::from_application(&db), &root);
    let child = executable(&root, name).await;
    let bind_request = root.join(format!("bind-health-{name}"));
    tokio::fs::write(&bind_request, "127.0.0.1:0")
        .await
        .unwrap();
    bot.start(&child, &"b".repeat(40), None).await.unwrap();
    let bound = root.join(format!("health-bound-{name}"));
    tokio::time::timeout(POLL, async {
        while !bound.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("child never bound health");
    let addr: std::net::SocketAddr = tokio::fs::read_to_string(&bound)
        .await
        .unwrap()
        .parse()
        .unwrap();
    bot.health_bind = Some(addr.to_string());
    tokio::fs::write(&bind_request, addr.to_string())
        .await
        .unwrap();
    bot.idle().await.unwrap();
    assert!(bot.health.is_none(), "live child owns health");
    let pid = bot
        .running
        .as_ref()
        .unwrap()
        .child
        .id()
        .expect("live child pid");
    let (releases, blockers) = block_sqlite_pool(&db).await;
    let tick = tokio::spawn(async move {
        let result = bot.tick().await;
        (bot, result)
    });
    tokio::task::yield_now().await;
    assert!(
        !tick.is_finished(),
        "database step must stall while the child is still running"
    );
    assert!(
        !child_is_zombie(pid),
        "child must still be alive when the database stalls"
    );
    assert!(
        !launcher_health_responds(addr).await,
        "launcher must not own health before the live child exits"
    );
    publish_exit_code(root.join(format!("exit-code-{name}")), 1).await;
    tokio::time::timeout(POLL, async {
        loop {
            if launcher_health_responds(addr).await {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("health stayed down after exit 1 while the database was blocked");
    assert!(
        !tick.is_finished(),
        "database must still be blocked after health returns"
    );
    assert_launcher_health(addr, "not ready").await;
    drop(releases);
    for blocker in blockers {
        blocker.await.unwrap();
    }
    let (mut bot, result) = tokio::time::timeout(POLL, tick).await.unwrap().unwrap();
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("application exited")
    );
    assert_launcher_health(addr, "not ready").await;
    assert!(bot.restart_intent == RestartIntent::Retry);
    assert!(bot.restart.waiting(Instant::now()));
    assert_eq!(bot.restart.failures, 1);
    assert!(bot.running.is_none());
    assert_eq!(child_start_count(&root, name), 1);
    bot.end_idle().await.unwrap();
    drop((bot, db));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

fn child_is_zombie(pid: u32) -> bool {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    stat.rsplit_once(')')
        .and_then(|(_, rest)| rest.split_whitespace().next())
        == Some("Z")
}

#[tokio::test(flavor = "current_thread")]
async fn unsaved_failure_receipt_restarts_child_while_database_is_stalled() {
    let root =
        std::env::temp_dir().join(format!("receipt-restart-{:032x}", rand::random::<u128>()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let db = Db::open(&root.join("core.db"), 2).unwrap();
    let mut bot = offline_controller("bot", UpdateControl::from_application(&db), &root);
    let child = executable(&root, "health-receipt").await;
    let bind_request = root.join("bind-health-health-receipt");
    tokio::fs::write(&bind_request, "127.0.0.1:0")
        .await
        .unwrap();
    bot.start(&child, &"b".repeat(40), None).await.unwrap();
    let bound = root.join("health-bound-health-receipt");
    tokio::time::timeout(POLL, async {
        while !bound.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("child never bound health");
    let addr: std::net::SocketAddr = tokio::fs::read_to_string(&bound)
        .await
        .unwrap()
        .parse()
        .unwrap();
    bot.health_bind = Some(addr.to_string());
    tokio::fs::write(&bind_request, addr.to_string())
        .await
        .unwrap();
    let exit = root.join("exit-code-health-receipt");
    publish_exit_code(&exit, 1).await;
    tokio::time::timeout(POLL, bot.running.as_mut().unwrap().child.wait())
        .await
        .unwrap()
        .unwrap();
    let error = bot.tick().await.unwrap_err();
    assert!(
        error.to_string().contains("application exited"),
        "{error:#}"
    );
    assert!(bot.restart_intent == RestartIntent::Retry);
    assert!(bot.running.is_none());
    assert_launcher_health(addr, "not ready").await;
    bot.pending_failure = Some(PendingFailure {
        component: Some((
            release_at("bot", 'd', db::CORE_SCHEMA_VERSION),
            "component failed".into(),
        )),
        launcher: None,
    });
    bot.activation_receipts.schedule =
        ReceiptSchedule::After(Instant::now() + Duration::from_secs(60));
    assert!(
        !bot.tick().await.unwrap(),
        "crash backoff still holds the restart"
    );
    assert!(bot.running.is_none());
    assert_eq!(child_start_count(&root, "health-receipt"), 1);
    assert_launcher_health(addr, "not ready").await;

    bot.restart.not_before = None;
    tokio::fs::remove_file(&exit).await.unwrap();
    tokio::fs::remove_file(&bound).await.unwrap();
    let mut releases = Vec::new();
    let mut blockers = Vec::new();
    for _ in 0..2 {
        let db = db.clone();
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let (entered, ready) = tokio::sync::oneshot::channel();
        releases.push(release);
        blockers.push(tokio::spawn(async move {
            db.with_conn(move |_| {
                let _ = entered.send(());
                let _ = wait.recv();
                Ok(())
            })
            .await
            .unwrap();
        }));
        ready.await.unwrap();
    }
    let started = Instant::now();
    let tick = tokio::spawn(async move {
        let result = bot.tick().await;
        (bot, result)
    });
    tokio::time::timeout(POLL, async {
        while !bound.exists() {
            assert!(
                !tick.is_finished(),
                "database step finished before the child restarted"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("child was not restarted while the receipt database call was stalled");
    assert!(started.elapsed() < POLL);
    assert!(!tick.is_finished());
    assert_eq!(
        tokio::net::TcpListener::bind(addr)
            .await
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::AddrInUse
    );
    drop(releases);
    for blocker in blockers {
        blocker.await.unwrap();
    }
    let (mut bot, result) = tokio::time::timeout(POLL, tick).await.unwrap().unwrap();
    assert!(!result.unwrap());
    assert!(bot.running.as_ref().unwrap().child.id().is_some());
    assert!(bot.health.is_none(), "restarted child owns health");
    assert!(
        bot.pending_failure.is_some(),
        "the unsaved receipt stays pending for a later retry"
    );
    assert!(matches!(
        bot.activation_receipts.schedule,
        ReceiptSchedule::After(_)
    ));
    assert!(!bot.tick().await.unwrap());
    assert_eq!(child_start_count(&root, "health-receipt"), 2);
    bot.stop_application().await.unwrap();
    bot.end_idle().await.unwrap();
    drop((bot, db));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

#[tokio::test]
async fn control_link_unavailable_receipt_restarts_without_waiting() {
    let root = std::env::temp_dir().join(format!("receipt-link-{:032x}", rand::random::<u128>()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let path = root.join("core.db");
    let db = Db::open(&path, 2).unwrap();
    drop(db);
    let opts = DbOpenOptions {
        read_only: true,
        path,
        url: String::new(),
        token: String::new(),
        pool_size: 2,
        migrate: false,
        default_prefix: "!".into(),
        retention_days: 1,
    };
    let control = UpdateControl::open(&opts).unwrap().unwrap();
    assert!(!control.writes_locally());
    let mut bot = offline_controller("bot", control, &root);
    let child = executable(&root, "health-link").await;
    let listener = bind_outside_ephemeral_range().await;
    let addr = listener.local_addr().unwrap();
    drop(listener);
    bot.health_bind = Some(addr.to_string());
    tokio::fs::write(root.join("bind-health-health-link"), addr.to_string())
        .await
        .unwrap();
    bot.restart_target = Some(RestartTarget {
        path: child,
        source_sha: "b".repeat(40),
        release: None,
    });
    bot.restart_intent = RestartIntent::Retry;
    bot.pending_failure = Some(PendingFailure {
        component: Some((
            release_at("bot", 'e', db::CORE_SCHEMA_VERSION),
            "component failed".into(),
        )),
        launcher: None,
    });
    bot.idle().await.unwrap();
    assert_launcher_health(addr, "not ready").await;
    let started = Instant::now();
    assert!(!bot.tick().await.unwrap());
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "receipt failure delayed restart by {:?}",
        started.elapsed()
    );
    assert!(bot.running.as_ref().unwrap().child.id().is_some());
    assert!(bot.health.is_none());
    assert!(bot.pending_failure.is_some());
    let bound = root.join("health-bound-health-link");
    tokio::time::timeout(POLL, async {
        while !bound.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("restarted child never bound health");
    assert_eq!(
        tokio::net::TcpListener::bind(addr)
            .await
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::AddrInUse
    );
    assert!(!bot.tick().await.unwrap());
    assert_eq!(child_start_count(&root, "health-link"), 1);
    assert!(
        bot.pending_failure.is_some(),
        "control link failure stays pending"
    );
    bot.stop_application().await.unwrap();
    assert_launcher_health(addr, "not ready").await;
    bot.end_idle().await.unwrap();
    drop(bot);
    tokio::fs::remove_dir_all(root).await.unwrap();
}

fn poison_upgrade(db: &Db) {
    db.with_conn_sync(|conn| {
        let tx = conn.transaction_immediate()?;
        tx.execute_bounded(
            "INSERT OR REPLACE INTO meta(key,value) VALUES('component_upgrade_v1','invalid')",
            (),
            64 * 1024,
        )?;
        tx.commit()
    })
    .unwrap();
}

/// The child is still running when `tick` parks on the upgrade read, then exits
/// while that read is blocked. The row is already invalid, so the read fails
/// before `report_ready`.
async fn exit_during_invalid_upgrade(
    name: &str,
    code: &str,
) -> (Supervisor, Db, std::path::PathBuf, std::net::SocketAddr) {
    let root = std::env::temp_dir().join(format!(
        "health-ctrl-{name}-{:032x}",
        rand::random::<u128>()
    ));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let db = Db::open(&root.join("core.db"), 2).unwrap();
    poison_upgrade(&db);
    let mut bot = offline_controller("bot", UpdateControl::from_application(&db), &root);
    let child = executable(&root, name).await;
    let bind_request = root.join(format!("bind-health-{name}"));
    tokio::fs::write(
        &bind_request,
        std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, 0)).to_string(),
    )
    .await
    .unwrap();
    bot.start(&child, &"b".repeat(40), None).await.unwrap();
    let bound = root.join(format!("health-bound-{name}"));
    tokio::time::timeout(POLL, async {
        while !bound.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("child never bound health");
    let addr: std::net::SocketAddr = tokio::fs::read_to_string(&bound)
        .await
        .unwrap()
        .parse()
        .unwrap();
    bot.health_bind = Some(addr.to_string());
    tokio::fs::write(&bind_request, addr.to_string())
        .await
        .unwrap();
    bot.idle().await.unwrap();
    assert!(bot.health.is_none(), "live child owns health");
    let mut releases = Vec::new();
    let mut blockers = Vec::new();
    for _ in 0..2 {
        let db = db.clone();
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let (entered, ready) = tokio::sync::oneshot::channel();
        releases.push(release);
        blockers.push(tokio::spawn(async move {
            db.with_conn(move |_| {
                let _ = entered.send(());
                let _ = wait.recv();
                Ok(())
            })
            .await
            .unwrap();
        }));
        ready.await.unwrap();
    }
    let tick = tokio::spawn(async move {
        let result = bot.tick().await;
        (bot, result)
    });
    tokio::task::yield_now().await;
    assert!(
        !tick.is_finished(),
        "database step must stall while the child is still running"
    );
    assert!(
        !launcher_health_responds(addr).await,
        "launcher must not own health before the live child exits"
    );
    publish_exit_code(root.join(format!("exit-code-{name}")), code).await;
    tokio::time::timeout(POLL, async {
        loop {
            if launcher_health_responds(addr).await {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("health remained unbound after the child exited during the failed read");
    assert!(!tick.is_finished(), "database step must still be stalled");
    drop(releases);
    for blocker in blockers {
        blocker.await.unwrap();
    }
    let (bot, result) = tokio::time::timeout(POLL, tick).await.unwrap().unwrap();
    let error = result.unwrap_err();
    assert!(error.to_string().contains("expected value"), "{error:#}");
    assert_eq!(child_start_count(&root, name), 1);
    (bot, db, root, addr)
}

#[tokio::test(flavor = "current_thread")]
async fn control_error_after_exit_during_stall_still_restarts() {
    let name = "health-ctrl";
    let (mut bot, db, root, addr) = exit_during_invalid_upgrade(name, "1").await;
    assert!(bot.running.is_none());
    assert!(bot.restart_intent == RestartIntent::Retry);
    assert!(bot.restart.waiting(Instant::now()));
    assert_launcher_health(addr, "not ready").await;
    // Backoff has elapsed. The same control error must not block the restart.
    bot.restart.not_before = None;
    tokio::fs::remove_file(root.join(format!("exit-code-{name}")))
        .await
        .unwrap();
    tokio::fs::remove_file(root.join(format!("health-bound-{name}")))
        .await
        .unwrap();
    let error = bot.tick().await.unwrap_err();
    assert!(error.to_string().contains("expected value"), "{error:#}");
    assert!(bot.running.as_ref().unwrap().child.id().is_some());
    // Spawn returns before the child writes its start line. Wait for that
    // event instead of assuming the process has been scheduled.
    tokio::time::timeout(POLL, async {
        while child_start_count(&root, name) < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("restarted child never published its start");
    assert_eq!(child_start_count(&root, name), 2);
    let bound = root.join(format!("health-bound-{name}"));
    tokio::time::timeout(POLL, async {
        while !bound.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("restarted child never bound health");
    assert!(bot.health.is_none(), "restarted child owns health");
    // A later failed read must leave that child running.
    let error = bot.tick().await.unwrap_err();
    assert!(error.to_string().contains("expected value"), "{error:#}");
    assert_eq!(child_start_count(&root, name), 2);
    assert!(bot.running.as_ref().unwrap().child.id().is_some());
    bot.stop_application().await.unwrap();
    assert_launcher_health(addr, "not ready").await;
    bot.end_idle().await.unwrap();
    drop((bot, db));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn control_error_after_token_rejection_does_not_restart() {
    let name = "health-ctrl-token";
    let (mut bot, db, root, addr) = exit_during_invalid_upgrade(
        name,
        &jmodguard::launcher_child::DISCORD_TOKEN_REJECTED_EXIT_CODE.to_string(),
    )
    .await;
    assert!(bot.restart.auth_admission == AuthAdmission::Held);
    assert!(bot.restart_intent == RestartIntent::Stopped);
    assert!(bot.running.is_none());
    assert_launcher_health(addr, "discord token rejected").await;
    assert!(!bot.tick().await.unwrap());
    assert_eq!(child_start_count(&root, name), 1);
    assert!(bot.running.is_none());
    assert_launcher_health(addr, "discord token rejected").await;
    bot.end_idle().await.unwrap();
    drop((bot, db));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn standby_child_is_not_restarted_when_control_fails() {
    let name = "health-standby";
    let root = std::env::temp_dir().join(format!("health-standby-{:032x}", rand::random::<u128>()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let db = Db::open(&root.join("core.db"), 2).unwrap();
    poison_upgrade(&db);
    let mut bot = offline_controller("bot", UpdateControl::from_application(&db), &root);
    let child = executable(&root, name).await;
    let bind_request = root.join(format!("bind-health-{name}"));
    tokio::fs::write(&bind_request, "127.0.0.1:0")
        .await
        .unwrap();
    bot.start(&child, &"b".repeat(40), None).await.unwrap();
    let bound = root.join(format!("health-bound-{name}"));
    tokio::time::timeout(POLL, async {
        while !bound.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("child never bound health");
    let addr: std::net::SocketAddr = tokio::fs::read_to_string(&bound)
        .await
        .unwrap()
        .parse()
        .unwrap();
    bot.health_bind = Some(addr.to_string());
    tokio::fs::write(&bind_request, addr.to_string())
        .await
        .unwrap();
    bot.standby = Some(RestartTarget {
        path: child,
        source_sha: "b".repeat(40),
        release: None,
    });
    bot.disarm_child_health_watch().await;
    publish_exit_code(root.join(format!("exit-code-{name}")), 1).await;
    tokio::time::timeout(POLL, bot.running.as_mut().unwrap().child.wait())
        .await
        .unwrap()
        .unwrap();
    let error = bot.tick().await.unwrap_err();
    assert!(error.to_string().contains("expected value"), "{error:#}");
    assert!(
        bot.running.is_some(),
        "standby child stays recorded for rollback"
    );
    assert!(bot.restart_intent == RestartIntent::Stopped);
    assert_eq!(child_start_count(&root, name), 1);
    assert_launcher_health(addr, "not ready").await;
    assert!(bot.tick().await.is_err());
    assert_eq!(child_start_count(&root, name), 1);
    bot.standby = None;
    bot.stop_application().await.unwrap();
    bot.end_idle().await.unwrap();
    drop((bot, db));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

#[tokio::test]
async fn failed_restart_keeps_launcher_health() {
    let root = std::env::temp_dir().join(format!(
        "health-restart-fail-{:032x}",
        rand::random::<u128>()
    ));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let db = Db::open(&root.join("core.db"), 2).unwrap();
    let mut bot = offline_controller("bot", UpdateControl::from_application(&db), &root);
    let child = executable(&root, "health-re").await;
    let listener = bind_outside_ephemeral_range().await;
    let addr = listener.local_addr().unwrap();
    bot.health = Some(tokio::spawn(
        jmodguard::health::serve_listener_as_with_reason(listener, "launcher", "not ready"),
    ));
    bot.health_bind = Some(addr.to_string());
    tokio::fs::write(root.join("bind-health-health-re"), addr.to_string())
        .await
        .unwrap();
    assert_launcher_health(addr, "not ready").await;
    bot.restart_target = Some(RestartTarget {
        path: root.join("missing-child"),
        source_sha: "b".repeat(40),
        release: None,
    });
    bot.restart_intent = RestartIntent::Retry;
    let error = bot.tick().await.unwrap_err();
    assert!(error.to_string().contains("os error 2"), "{error:#}");
    assert!(bot.running.is_none());
    assert!(
        bot.restart_intent == RestartIntent::Retry,
        "a failed spawn can be retried"
    );
    assert_launcher_health(addr, "not ready").await;
    bot.restart_target.as_mut().unwrap().path = child;
    assert!(!bot.tick().await.unwrap());
    assert!(bot.running.as_ref().unwrap().child.id().is_some());
    assert_eq!(child_start_count(&root, "health-re"), 1);
    let bound = root.join("health-bound-health-re");
    tokio::time::timeout(POLL, async {
        while !bound.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("retried child never bound health");
    assert!(bot.health.is_none(), "retried child owns health");
    bot.stop_application().await.unwrap();
    assert_launcher_health(addr, "not ready").await;
    bot.end_idle().await.unwrap();
    drop((bot, db));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

#[tokio::test]
async fn child_exit_without_pidfd_still_binds_health() {
    let listener = bind_outside_ephemeral_range().await;
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let mut child = std::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .unwrap();
    let pid = child.id();
    let (cancel, cancel_rx) = tokio::sync::oneshot::channel();
    let bound = std::sync::Arc::new(std::sync::Mutex::new(None));
    let slot = std::sync::Arc::clone(&bound);
    let watch = tokio::spawn(async move {
        watch_child_health_from(pid, addr.to_string(), cancel_rx, slot, false).await;
    });
    assert_eq!(unsafe { libc::kill(pid as i32, libc::SIGKILL) }, 0);
    tokio::time::timeout(POLL, async {
        loop {
            if launcher_health_responds(addr).await {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("pid fallback did not bind health");
    assert_launcher_health(addr, "not ready").await;
    assert!(
        child.try_wait().unwrap().is_some(),
        "pid fallback must not reap"
    );
    assert!(matches!(
        child_liveness_pid(pid).unwrap(),
        ChildLiveness::Reaped
    ));
    let _ = cancel.send(());
    let _ = tokio::time::timeout(Duration::from_secs(2), watch).await;
    let serve = bound.lock().unwrap().take();
    if let Some(serve) = serve {
        serve.abort();
        let _ = serve.await;
    }
}

/// The supervisor can reap before the watcher's next poll. `Reaped` does not
/// bind, so the post-exit control read must restore /health before it stalls.
#[tokio::test(flavor = "current_thread")]
async fn supervisor_reap_binds_health_before_stalled_exit_control_read() {
    let name = "health-reap";
    let root = std::env::temp_dir().join(format!("health-reap-{:032x}", rand::random::<u128>()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let db = Db::open(&root.join("core.db"), 2).unwrap();
    let mut bot = offline_controller("bot", UpdateControl::from_application(&db), &root);
    let child = executable(&root, name).await;
    let reserved = bind_outside_ephemeral_range().await;
    let addr = reserved.local_addr().unwrap();
    drop(reserved);
    let bind_request = root.join(format!("bind-health-{name}"));
    tokio::fs::write(&bind_request, addr.to_string())
        .await
        .unwrap();
    bot.start(&child, &"b".repeat(40), None).await.unwrap();
    let bound = root.join(format!("health-bound-{name}"));
    tokio::time::timeout(POLL, async {
        while !bound.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("child never bound health");
    bot.health_bind = Some(addr.to_string());
    bot.arm_child_health_watch();
    assert!(
        bot.child_watch.is_some(),
        "watcher must be armed while the child still owns the socket"
    );
    assert!(
        !launcher_health_responds(addr).await,
        "the child socket is not the launcher health server"
    );

    let pid = bot
        .running
        .as_ref()
        .unwrap()
        .child
        .id()
        .expect("live child pid");
    // Block this thread so the watcher cannot observe the exit before the reap.
    assert_eq!(unsafe { libc::kill(pid as i32, libc::SIGKILL) }, 0);
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if bot
            .running
            .as_mut()
            .unwrap()
            .child
            .try_wait()
            .unwrap()
            .is_some()
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "supervisor did not reap the killed child"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    tokio::time::timeout(POLL, async {
        loop {
            if bot
                .child_watch
                .as_ref()
                .unwrap()
                .task
                .as_ref()
                .unwrap()
                .is_finished()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("watcher did not exit after the supervisor reaped first");
    assert!(
        !launcher_health_responds(addr).await,
        "a reaped observation must not bind health"
    );

    let (release, gate) = tokio::sync::oneshot::channel();
    bot.exit_control_gate = Some(gate);
    let normal = tokio::spawn(async move {
        let result = bot.normal().await;
        (bot, result)
    });
    tokio::time::timeout(POLL, async {
        loop {
            if launcher_health_responds(addr).await {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("health stays unbound after normal() reaps the child and stalls on the error-path upgrade lookup");
    assert!(
        !normal.is_finished(),
        "post-exit control read must still be stalled"
    );
    release.send(()).unwrap();
    let (mut bot, result) = tokio::time::timeout(POLL, normal).await.unwrap().unwrap();
    let error = result.unwrap_err();
    assert!(
        error.to_string().contains("application exited"),
        "{error:#}"
    );
    assert_launcher_health(addr, "not ready").await;
    assert!(bot.running.is_none());
    assert!(bot.restart_intent == RestartIntent::Retry);
    bot.end_idle().await.unwrap();
    drop((bot, db));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

#[test]
fn exit_code_publish_is_absent_or_complete() {
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier};
    use std::thread;

    assert_eq!(complete_exit_code(""), None);
    assert_eq!(complete_exit_code("7"), None);
    assert_eq!(complete_exit_code("78"), None);
    assert_eq!(complete_exit_code("\n"), None);
    assert_eq!(complete_exit_code(" \n"), None);
    assert_eq!(complete_exit_code("7\n"), Some(7));
    assert_eq!(complete_exit_code("78\n"), Some(78));
    assert_eq!(complete_exit_code(" 78\n"), Some(78));
    assert_eq!(complete_exit_code("78\r\n"), Some(78));
    assert!(catch_unwind(AssertUnwindSafe(|| complete_exit_code("nope\n"))).is_err());

    let root = std::env::temp_dir().join(format!("exit-publish-{:032x}", rand::random::<u128>()));
    std::fs::create_dir_all(&root).unwrap();
    let exit = root.join("exit-code-stress");
    let empty = Arc::new(AtomicUsize::new(0));
    let seven = Arc::new(AtomicUsize::new(0));
    let bare = Arc::new(AtomicUsize::new(0));
    for _ in 0..2000 {
        let _ = std::fs::remove_file(&exit);
        let published = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let readers_sampled = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(Barrier::new(5));
        let threads: Vec<_> = (0..4)
            .map(|_| {
                let exit = exit.clone();
                let barrier = Arc::clone(&barrier);
                let published = Arc::clone(&published);
                let readers_sampled = Arc::clone(&readers_sampled);
                let empty = Arc::clone(&empty);
                let seven = Arc::clone(&seven);
                let bare = Arc::clone(&bare);
                thread::spawn(move || {
                    barrier.wait();
                    let mut sampled = false;
                    while !published.load(Ordering::Acquire) {
                        if !sampled {
                            sampled = true;
                            readers_sampled.fetch_add(1, Ordering::Release);
                        }
                        if let Ok(bytes) = std::fs::read(&exit) {
                            if bytes.as_slice() == b"78\n" {
                                continue;
                            }
                            if bytes.is_empty() {
                                empty.fetch_add(1, Ordering::Relaxed);
                            } else if bytes.as_slice() == b"7" {
                                seven.fetch_add(1, Ordering::Relaxed);
                            } else if bytes.as_slice() == b"78" {
                                bare.fetch_add(1, Ordering::Relaxed);
                            } else {
                                panic!("unexpected read: {:?}", bytes);
                            }
                        }
                    }
                    let bytes = std::fs::read(&exit).unwrap();
                    assert_eq!(bytes, b"78\n");
                })
            })
            .collect();
        barrier.wait();
        while readers_sampled.load(Ordering::Acquire) < 4 {
            std::hint::spin_loop();
        }
        publish_exit_code_sync(&exit, 78);
        published.store(true, Ordering::Release);
        for handle in threads {
            handle.join().unwrap();
        }
    }
    assert_eq!(empty.load(Ordering::Relaxed), 0);
    assert_eq!(seven.load(Ordering::Relaxed), 0);
    assert_eq!(bare.load(Ordering::Relaxed), 0);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn exit_code_child_retries_empty_and_partial_records() {
    let root = std::env::temp_dir().join(format!("exit-record-{:032x}", rand::random::<u128>()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let name = "exit-record";
    let binary = executable(&root, name).await;
    let exit = root.join(format!("exit-code-{name}"));
    let ready = root.join("ready");
    let events = root.join("events");

    for incomplete in ["", "7"] {
        tokio::fs::write(&exit, incomplete).await.unwrap();
        let mut child = Command::new(&binary)
            .env("JMODGUARD_READY_FILE", &ready)
            .env("JMODGUARD_TEST_WAIT_FOR_EXIT_CODE", "1")
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            let mut poll = tokio::time::interval(Duration::from_millis(1));
            loop {
                assert!(child.try_wait().unwrap().is_none(), "{incomplete:?}");
                if let Ok(text) = tokio::fs::read_to_string(&events).await
                    && text.lines().any(|line| line == "exit-record.exit-partial")
                {
                    break;
                }
                poll.tick().await;
            }
        })
        .await
        .expect("fixture never observed the incomplete exit record");
        publish_exit_code_sync(&exit, 78);
        let result = tokio::time::timeout(Duration::from_secs(2), child.wait_with_output())
            .await
            .expect("fixture did not consume the complete exit record")
            .unwrap();
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert_eq!(result.status.code(), Some(78), "{incomplete:?}: {stderr}");
        assert!(!stderr.contains("ParseIntError"), "{stderr}");
        assert!(!ready.exists(), "fixture signaled readiness before exit");
        tokio::fs::remove_file(&events).await.unwrap();
    }

    tokio::fs::remove_dir_all(&root).await.unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn readiness_recovery_holds_token_exit_between_status_checks() {
    use std::future::Future as _;
    let root = std::env::temp_dir().join(format!("ready-race-{:032x}", rand::random::<u128>()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let db = Db::open(&root.join("core.db"), 2).unwrap();
    let mut bot = offline_controller("bot", UpdateControl::from_application(&db), &root);
    let name = "ready-race";
    let child = executable(&root, name).await;
    let hold = root.join(format!("hold-{name}-ready"));
    tokio::fs::write(&hold, "hold").await.unwrap();
    let candidate = image(&mut HashMap::new(), "bot", b"ready-race");
    bot.start(&child, &candidate.source_sha, Some(candidate.clone()))
        .await
        .unwrap();
    bot.running.as_mut().unwrap().started_at = now() - READY_TIMEOUT.as_secs() as i64 - 1;
    assert!(
        bot.report_ready()
            .await
            .unwrap_err()
            .to_string()
            .contains("readiness timed out")
    );
    let reserved = bind_outside_ephemeral_range().await;
    let addr = reserved.local_addr().unwrap();
    drop(reserved);
    bot.health_bind = Some(addr.to_string());
    bot.arm_child_health_watch();
    let pid = bot.running.as_ref().unwrap().child.id().unwrap();
    let (release, gate) = tokio::sync::oneshot::channel();
    bot.before_idle_gate = Some(gate);
    {
        let recovery = bot.bind_health_after_observed_exit();
        tokio::pin!(recovery);
        // Poll only recovery: the first status check sees a live child, then
        // the gate parks it without scheduling the watcher.
        assert!(
            std::future::poll_fn(|cx| { std::task::Poll::Ready(recovery.as_mut().poll(cx)) })
                .await
                .is_pending()
        );
        publish_exit_code_sync(&root.join(format!("exit-code-{name}")), 78);
        std::fs::remove_file(&hold).unwrap();
        let deadline = Instant::now() + POLL;
        while !child_is_zombie(pid) {
            assert!(Instant::now() < deadline, "fixture child did not exit");
            std::thread::sleep(Duration::from_millis(10));
        }
        release.send(()).unwrap();
        // The second check must reap/classify the exit before the watcher runs.
        tokio::time::timeout(POLL, recovery).await.unwrap().unwrap();
    }
    assert!(
        bot.restart.auth_admission == AuthAdmission::Held,
        "second status check must establish the token hold"
    );
    assert!(bot.running.is_none());
    assert_launcher_health(addr, "discord token rejected").await;
    bot.end_idle().await.unwrap();
    drop((bot, db));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

#[tokio::test]
async fn readiness_recovery_keeps_unsaved_candidate_through_auth_retry() {
    let (root, db, mut bot, candidate, server) =
        independent_exiting_bot_prepared(78, |bot| bot.fail_rejected_candidate_write = true).await;
    bot.tick().await.unwrap();
    // Retry into a live, unready replacement with its original standby.
    let exit = root.join("exit-code-desired-bot");
    tokio::fs::remove_file(&exit).await.unwrap();
    let hold = root.join("hold-desired-bot-ready");
    tokio::fs::write(&hold, "hold").await.unwrap();
    bot.restart.auth_retry_at = Some(Instant::now());
    bot.tick().await.unwrap();
    assert!(bot.standby.is_some());
    assert!(
        bot.running
            .as_mut()
            .unwrap()
            .child
            .try_wait()
            .unwrap()
            .is_none()
    );
    bot.running.as_mut().unwrap().started_at = now() - READY_TIMEOUT.as_secs() as i64 - 1;
    let reserved = bind_reclaimable_health_port().await;
    let addr = reserved.local_addr().unwrap();
    drop(reserved);
    bot.health_bind = Some(addr.to_string());
    let pid = bot.running.as_ref().unwrap().child.id().unwrap();
    let (entered, reached) = tokio::sync::oneshot::channel();
    let (release, gate) = tokio::sync::oneshot::channel();
    bot.readiness_error_gate = Some((entered, gate));
    let normal = tokio::spawn(async move {
        let result = bot.normal().await;
        (bot, result)
    });
    tokio::time::timeout(POLL, reached).await.unwrap().unwrap();
    publish_exit_code(&exit, 78).await;
    tokio::fs::remove_file(&hold).await.unwrap();
    tokio::time::timeout(POLL, async {
        while !child_is_zombie(pid) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    release.send(()).unwrap();
    let (mut bot, result) = tokio::time::timeout(POLL, normal).await.unwrap().unwrap();
    assert!(bot.restart.auth_admission == AuthAdmission::Held);
    assert!(
        bot.standby.is_some(),
        "token hold must not consume the standby"
    );
    assert!(!result.unwrap());
    assert!(bot.running.is_none());
    assert_eq!(bot.rejected_candidate.as_ref(), Some(&candidate));
    assert!(
        bot.control
            .rejected_candidate_digest("bot")
            .await
            .unwrap()
            .is_none()
    );
    assert_launcher_health(addr, "discord token rejected").await;

    // Marker writes still fail: retry must use retained candidate/standby,
    // not restore the installed or baked release.
    tokio::fs::remove_file(&exit).await.unwrap();
    bot.restart.auth_retry_at = Some(Instant::now());
    bot.tick().await.unwrap();
    assert_eq!(
        bot.running.as_ref().unwrap().release.as_ref(),
        Some(&candidate)
    );
    wait_for_bot_ready(&mut bot).await;
    assert_eq!(
        independent_exit_starts(&root).await,
        [
            "desired-bot.start",
            "desired-bot.start",
            "desired-bot.start",
        ]
    );
    bot.stop_application().await.unwrap();
    bot.end_idle().await.unwrap();
    server.abort();
    let _ = server.await;
    drop((bot, db));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

#[tokio::test]
async fn readiness_error_then_token_exit_binds_health_before_control_read() {
    readiness_error_then_token_exit(false, false).await;
}

#[tokio::test]
async fn readiness_error_then_token_exit_binds_health_before_candidate_write() {
    readiness_error_then_token_exit(true, false).await;
}

#[tokio::test]
async fn readiness_error_then_token_exit_retries_failed_health_bind_before_candidate_write() {
    readiness_error_then_token_exit(true, true).await;
}

async fn readiness_error_then_token_exit(block_candidate_write: bool, fail_first_bind: bool) {
    let root = std::env::temp_dir().join(format!("ready-token-{:032x}", rand::random::<u128>()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let db = Db::open(&root.join("core.db"), 2).unwrap();
    let mut bot = offline_controller("bot", UpdateControl::from_application(&db), &root);
    let name = "ready-token";
    let child = executable(&root, name).await;
    tokio::fs::write(root.join(format!("hold-{name}-ready")), "hold")
        .await
        .unwrap();
    let release = image(&mut HashMap::new(), "bot", b"readiness-timeout");
    bot.start(&child, &release.source_sha, Some(release.clone()))
        .await
        .unwrap();
    bot.running.as_mut().unwrap().started_at = now() - READY_TIMEOUT.as_secs() as i64 - 1;
    let error = bot.report_ready().await.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("replacement child readiness timed out"),
        "{error:#}"
    );
    assert!(
        bot.running
            .as_mut()
            .unwrap()
            .child
            .try_wait()
            .unwrap()
            .is_none()
    );
    assert!(bot.restart.auth_admission == AuthAdmission::Allowed);

    // Reproduce the handoff in normal(): readiness has failed, then exit 78
    // arrives before health recovery and the following control read.
    publish_exit_code(root.join(format!("exit-code-{name}")), 78).await;
    // The fixture waits for readiness before checking its requested exit.
    tokio::fs::remove_file(root.join(format!("hold-{name}-ready")))
        .await
        .unwrap();
    let status = tokio::time::timeout(POLL, bot.running.as_mut().unwrap().child.wait())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status.code(), Some(78));
    let reserved = bind_outside_ephemeral_range().await;
    let addr = reserved.local_addr().unwrap();
    bot.health_bind = Some(addr.to_string());
    let mut first_retry_at = None;
    if block_candidate_write {
        bot.standby = Some(RestartTarget {
            path: child,
            source_sha: bot.base_sha.clone(),
            release: None,
        });
        let (releases, blockers) = block_sqlite_pool(&db).await;
        if fail_first_bind {
            // Keep the port occupied and the database blocked. Failed health
            // recovery must return so another attempt can run once it is free.
            let recovery = tokio::time::timeout(POLL, bot.bind_health_after_observed_exit()).await;
            assert!(
                recovery.is_ok(),
                "failed health bind must return before rejected-candidate persistence"
            );
            let error = recovery.unwrap().unwrap_err();
            assert!(
                error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|error| error.kind() == std::io::ErrorKind::AddrInUse),
                "{error:#}"
            );
            assert!(bot.restart.auth_admission == AuthAdmission::Held);
            assert!(bot.health.is_none());
            assert_eq!(
                bot.running.as_ref().unwrap().release.as_ref(),
                Some(&release)
            );
            assert_eq!(bot.rejected_candidate.as_ref(), Some(&release));
            assert!(bot.persisted_candidate_digest.is_none());
            assert_eq!(bot.restart.auth_failures, 1);
            first_retry_at = bot.restart.auth_retry_at;
        }
        drop(reserved);
        let recovery = tokio::spawn(async move {
            bot.bind_health_after_observed_exit().await.unwrap();
            bot
        });
        let healthy = tokio::time::timeout(POLL, async {
            while !launcher_health_responds(addr).await {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        let still_blocked = !recovery.is_finished();
        if healthy.is_ok() {
            assert_launcher_health(addr, "discord token rejected").await;
        }
        drop(releases);
        for blocker in blockers {
            blocker.await.unwrap();
        }
        bot = tokio::time::timeout(POLL, recovery).await.unwrap().unwrap();
        assert!(
            healthy.is_ok(),
            "health must bind before rejected-candidate persistence"
        );
        assert!(still_blocked, "candidate persistence must still be stalled");
        assert_eq!(bot.rejected_candidate.as_ref(), Some(&release));
        assert_eq!(
            bot.control.rejected_candidate_digest("bot").await.unwrap(),
            Some(release.digest)
        );
    } else {
        drop(reserved);
        bot.bind_health_after_observed_exit().await.unwrap();
    }

    // Inspect the boundary before allowing any control read to run.
    assert!(
        bot.restart.auth_admission == AuthAdmission::Held,
        "token hold must precede the control read"
    );
    assert_eq!(
        bot.restart.auth_failures, 1,
        "count each rejected child once"
    );
    if let Some(first_retry_at) = first_retry_at {
        assert_eq!(bot.restart.auth_retry_at, Some(first_retry_at));
    }
    assert!(bot.running.is_none());
    assert_launcher_health(addr, "discord token rejected").await;
    bot.end_idle().await.unwrap();
    drop((bot, db));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

/// `report_ready` already counted this exit. A later control error must not
/// make `settle_exited_child` count it again and stretch the backoff.
#[tokio::test]
async fn settled_exit_keeps_the_backoff_report_ready_already_recorded() {
    let root = std::env::temp_dir().join(format!("health-once-{:032x}", rand::random::<u128>()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let db = Db::open(&root.join("core.db"), 2).unwrap();
    let mut bot = offline_controller("bot", UpdateControl::from_application(&db), &root);
    let child = root.join("exit-child");
    tokio::fs::write(&child, b"#!/bin/sh\nexit 1\n")
        .await
        .unwrap();
    std::fs::set_permissions(
        &child,
        <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o755),
    )
    .unwrap();
    bot.start(&child, &"b".repeat(40), None).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if bot
                .running
                .as_mut()
                .unwrap()
                .child
                .try_wait()
                .unwrap()
                .is_some()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("child did not exit");
    let error = bot.report_ready().await.unwrap_err();
    assert!(
        error.to_string().contains("application exited"),
        "{error:#}"
    );
    assert_eq!(bot.restart.failures, 1);
    assert!(bot.exit_accounting == ExitAccounting::Accounted);
    let not_before = bot.restart.not_before;
    bot.settle_exited_child().await.unwrap();
    assert_eq!(
        bot.restart.failures, 1,
        "settle must not count the exit again"
    );
    assert_eq!(bot.restart.not_before, not_before);
    assert!(bot.exit_accounting == ExitAccounting::Unaccounted);
    assert!(bot.running.is_none());
    assert!(bot.restart_intent == RestartIntent::Retry);
    bot.end_idle().await.unwrap();
    drop((bot, db));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

#[test]
fn child_liveness_observes_exit_without_reaping() {
    use std::os::fd::AsRawFd;
    let mut child = std::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .unwrap();
    let pid = child.id();
    let pidfd = open_pidfd(pid).unwrap();
    assert!(matches!(
        child_liveness(pidfd.as_raw_fd()).unwrap(),
        ChildLiveness::Running
    ));
    assert!(child.try_wait().unwrap().is_none());
    let rc = unsafe { libc::kill(pid as i32, libc::SIGKILL) };
    assert_eq!(rc, 0);
    let deadline = Instant::now() + Duration::from_secs(2);
    let code = loop {
        match child_liveness(pidfd.as_raw_fd()).unwrap() {
            ChildLiveness::Exited(code) => break code,
            ChildLiveness::Running if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            other => panic!("unexpected liveness after kill: {other:?}"),
        }
    };
    assert!(code.is_none(), "signal death is not an exit code");
    assert!(
        child.try_wait().unwrap().is_some(),
        "supervisor can still reap"
    );
    assert!(matches!(
        child_liveness(pidfd.as_raw_fd()).unwrap(),
        ChildLiveness::Reaped
    ));
}

struct PortScan {
    origin: std::sync::OnceLock<u32>,
    cursor: std::sync::atomic::AtomicU32,
}

static OUTSIDE_EPHEMERAL_SCAN: PortScan = PortScan {
    origin: std::sync::OnceLock::new(),
    cursor: std::sync::atomic::AtomicU32::new(0),
};
static RECLAIMABLE_SCAN: PortScan = PortScan {
    origin: std::sync::OnceLock::new(),
    cursor: std::sync::atomic::AtomicU32::new(0),
};

struct Reservation {
    port: u16,
    pid: u32,
    start: u64,
}

/// `bind(0)` draws from the ephemeral range. A fixture that closes a port and
/// binds that same address later races every other `bind(0)`. Candidates in
/// that range, or below the unprivileged bind floor, are skipped.
///
/// Each process starts at a random offset and walks every slot in the span
/// once. A port is claimed in this user's private reservation directory
/// before the bind. The claim outlives the socket, so another live process
/// of the same user skips a port this process already handed out and then
/// closed. A pid that is gone is dropped. A pid whose `/proc` entry cannot
/// be read is kept. A bind that loses to some other socket releases the
/// claim and tries the next port.
///
/// Registry updates are a synced snapshot renamed into place. The lock is a
/// different file, so a writer killed before the rename cannot erase another
/// live owner's claim or replace the lock inode. The directory is mode 0700,
/// owned by this user, and neither it nor the lock or claims entries may be
/// a symlink.
async fn bind_outside_ephemeral_range() -> tokio::net::TcpListener {
    bind_scanned(20_000, 10_000, &OUTSIDE_EPHEMERAL_SCAN).await
}

/// Same allocator as [`bind_outside_ephemeral_range`], in a disjoint range.
/// Rebinding a port just closed in the other range must not take this one
/// while a test is between close and the later bind.
async fn bind_reclaimable_health_port() -> tokio::net::TcpListener {
    bind_scanned(31_000, 1_000, &RECLAIMABLE_SCAN).await
}

fn scan_origin(scan: &'static PortScan) -> u32 {
    *scan
        .origin
        .get_or_init(|| rand::random::<u32>() ^ std::process::id())
}

/// `origin % span + step` stays inside `span` values. Adding before the modulo
/// repeats slots once `origin` wraps through `u32::MAX`.
fn scan_slot(origin: u32, step: u32, span: u32) -> u32 {
    (origin % span + step) % span
}

#[derive(Clone, Copy)]
struct PortPolicy {
    ephemeral_low: u16,
    ephemeral_high: u16,
    unprivileged_start: u16,
    root: bool,
}

fn port_policy() -> PortPolicy {
    static POLICY: std::sync::OnceLock<PortPolicy> = std::sync::OnceLock::new();
    *POLICY.get_or_init(|| {
        let text = std::fs::read_to_string("/proc/sys/net/ipv4/ip_local_port_range")
            .unwrap_or_else(|_| panic!("cannot read the ephemeral port range"));
        let mut parts = text.split_whitespace();
        let ephemeral_low = parts
            .next()
            .and_then(|part| part.parse().ok())
            .unwrap_or_else(|| panic!("cannot parse the ephemeral port range"));
        let ephemeral_high = parts
            .next()
            .and_then(|part| part.parse().ok())
            .unwrap_or_else(|| panic!("cannot parse the ephemeral port range"));
        let unprivileged_start =
            std::fs::read_to_string("/proc/sys/net/ipv4/ip_unprivileged_port_start")
                .ok()
                .and_then(|text| text.split_whitespace().next()?.parse().ok())
                .unwrap_or(1024);
        PortPolicy {
            ephemeral_low,
            ephemeral_high,
            unprivileged_start,
            root: unsafe { libc::geteuid() } == 0,
        }
    })
}

fn port_is_selectable(port: u16, policy: PortPolicy) -> bool {
    let outside_ephemeral = port < policy.ephemeral_low || port > policy.ephemeral_high;
    let bindable = policy.root || port >= policy.unprivileged_start;
    outside_ephemeral && bindable
}

async fn bind_scanned(first: u16, span: u16, scan: &'static PortScan) -> tokio::net::TcpListener {
    let policy = port_policy();
    let origin = scan_origin(scan);
    let span = u32::from(span);
    let mut selectable = 0u32;
    for _ in 0..span {
        let step = scan
            .cursor
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if step >= span {
            break;
        }
        let port = first + scan_slot(origin, step, span) as u16;
        if !port_is_selectable(port, policy) {
            continue;
        }
        selectable += 1;
        if !claim_port(port) {
            continue;
        }
        match tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port)).await {
            Ok(listener) => return listener,
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                release_port(port);
                panic!(
                    "loopback port {port} is not bindable by this user (ip_unprivileged_port_start={})",
                    policy.unprivileged_start
                );
            }
            Err(_) => release_port(port),
        }
    }
    if selectable == 0 {
        panic!(
            "no bindable port outside the ephemeral range in {first}..{}; ephemeral {}-{}, unprivileged start {}",
            u32::from(first) + span,
            policy.ephemeral_low,
            policy.ephemeral_high,
            policy.unprivileged_start
        );
    }
    panic!("no free loopback port outside the ephemeral range");
}

fn our_uid() -> u32 {
    unsafe { libc::geteuid() }
}

fn reservation_dir_for_bind() -> std::path::PathBuf {
    std::path::PathBuf::from(format!(
        "/tmp/jmodguard-updater-port-reservations-{}",
        our_uid()
    ))
}

fn reservation_dir() -> std::path::PathBuf {
    match std::env::var("JMODGUARD_PORT_RESERVATION_DIR") {
        Ok(value) if !value.is_empty() => std::path::PathBuf::from(value),
        _ => reservation_dir_for_bind(),
    }
}

fn reservation_metadata_trust(meta: &std::fs::Metadata, uid: u32) -> Result<(), &'static str> {
    use std::os::unix::fs::MetadataExt;
    if meta.file_type().is_symlink() {
        return Err("port reservation path must not be a symlink");
    }
    if !meta.is_dir() {
        return Err("port reservation path is not a directory");
    }
    if meta.uid() != uid {
        return Err("port reservation directory is owned by another user");
    }
    Ok(())
}

fn prepare_reservation_dir_for(dir: &std::path::Path, uid: u32) -> Result<(), String> {
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    match std::fs::symlink_metadata(dir) {
        Ok(meta) => reservation_metadata_trust(&meta, uid).map_err(str::to_string)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let mut bytes = dir.as_os_str().as_bytes().to_vec();
            if bytes.contains(&0) {
                return Err("port reservation path is not a usable directory name".into());
            }
            bytes.push(0);
            let rc = unsafe { libc::mkdir(bytes.as_ptr().cast(), 0o700) };
            if rc != 0 {
                let create_error = std::io::Error::last_os_error();
                if create_error.kind() != std::io::ErrorKind::AlreadyExists {
                    return Err(format!(
                        "cannot create the port reservation directory: {create_error}"
                    ));
                }
            }
            let meta = std::fs::symlink_metadata(dir).map_err(|error| {
                format!("cannot inspect the port reservation directory: {error}")
            })?;
            reservation_metadata_trust(&meta, uid).map_err(str::to_string)?;
        }
        Err(error) => {
            return Err(format!(
                "cannot inspect the port reservation directory: {error}"
            ));
        }
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(dir)
        .map_err(|error| {
            if error.raw_os_error() == Some(libc::ELOOP) {
                "port reservation path must not be a symlink".to_string()
            } else {
                format!("cannot open the port reservation directory: {error}")
            }
        })?;
    let meta = file
        .metadata()
        .map_err(|error| format!("cannot inspect the port reservation directory: {error}"))?;
    if meta.uid() != uid || !meta.is_dir() {
        return Err("port reservation directory is owned by another user".into());
    }
    if meta.permissions().mode() & 0o777 != 0o700 {
        let rc = unsafe { libc::fchmod(file.as_raw_fd(), 0o700) };
        if rc != 0 {
            return Err(format!(
                "cannot set the port reservation directory mode: {}",
                std::io::Error::last_os_error()
            ));
        }
    }
    Ok(())
}

fn prepare_reservation_dir(dir: &std::path::Path) {
    prepare_reservation_dir_for(dir, our_uid()).unwrap_or_else(|error| panic!("{error}"));
}

fn open_reservation_lock(path: &std::path::Path) -> Result<std::fs::File, String> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .map_err(|error| {
            if error.raw_os_error() == Some(libc::ELOOP) {
                "port reservation lock is a symlink".to_string()
            } else {
                format!("cannot open the port reservation lock: {error}")
            }
        })?;
    if file.metadata().map_err(|error| error.to_string())?.uid() != our_uid() {
        return Err("port reservation lock is owned by another user".into());
    }
    Ok(file)
}

fn lock_reservations(file: &std::fs::File) {
    lock_reservations_for(file, Duration::from_secs(30))
        .unwrap_or_else(|_| panic!("timed out waiting for the port reservation lock"));
}

fn lock_reservations_for(file: &std::fs::File, timeout: Duration) -> Result<(), ()> {
    use std::os::fd::AsRawFd;
    let deadline = Instant::now() + timeout;
    loop {
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        let blocked = error.raw_os_error() == Some(libc::EAGAIN)
            || error.raw_os_error() == Some(libc::EWOULDBLOCK);
        if !blocked {
            panic!("port reservation lock failed: {error}");
        }
        if Instant::now() >= deadline {
            return Err(());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn unlock_reservations(file: &std::fs::File) {
    use std::os::fd::AsRawFd;
    unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
}

#[derive(Clone, Copy, Debug)]
enum ProcLookup {
    Gone,
    Unreadable,
}

fn process_start(pid: u32) -> Result<u64, ProcLookup> {
    let stat = match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(ProcLookup::Gone);
        }
        Err(_) => return Err(ProcLookup::Unreadable),
    };
    let Some(rest) = stat.rsplit_once(')') else {
        return Err(ProcLookup::Unreadable);
    };
    rest.1
        .split_whitespace()
        .nth(19)
        .and_then(|field| field.parse().ok())
        .ok_or(ProcLookup::Unreadable)
}

fn owner_still_reserved(observed: Result<u64, ProcLookup>, recorded: u64) -> bool {
    match observed {
        Ok(start) => start == recorded,
        Err(ProcLookup::Gone) => false,
        Err(ProcLookup::Unreadable) => true,
    }
}

fn our_start() -> u64 {
    static START: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *START.get_or_init(|| process_start(std::process::id()).unwrap_or(0))
}

fn read_reservation_claims(dir: &std::path::Path) -> Result<String, String> {
    use std::io::Read;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let path = dir.join("claims");
    let mut file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(String::new()),
        Err(error) if error.raw_os_error() == Some(libc::ELOOP) => {
            return Err("port reservation claims entry is a symlink".into());
        }
        Err(error) => return Err(format!("cannot read the port reservation file: {error}")),
    };
    if file.metadata().map_err(|error| error.to_string())?.uid() != our_uid() {
        return Err("port reservation claims file is owned by another user".into());
    }
    let mut text = String::new();
    file.read_to_string(&mut text)
        .map_err(|error| format!("cannot read the port reservation file: {error}"))?;
    Ok(text)
}

fn parse_reservations(dir: &std::path::Path) -> Vec<Reservation> {
    let text = read_reservation_claims(dir).unwrap_or_else(|error| panic!("{error}"));
    text.lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let port = parts.next()?.parse().ok()?;
            let pid = parts.next()?.parse().ok()?;
            let start = parts.next()?.parse().ok()?;
            Some(Reservation { port, pid, start })
        })
        .collect()
}

fn retain_live_reservations(rows: &mut Vec<Reservation>) {
    let mut owners = HashMap::new();
    rows.retain(|row| {
        let observed = *owners
            .entry(row.pid)
            .or_insert_with(|| process_start(row.pid));
        owner_still_reserved(observed, row.start)
    });
}

fn load_reservations(dir: &std::path::Path) -> Vec<Reservation> {
    let mut rows = parse_reservations(dir);
    retain_live_reservations(&mut rows);
    rows
}

fn reservation_text(rows: &[Reservation]) -> String {
    let mut text = String::new();
    for row in rows {
        text.push_str(&format!("{} {} {}\n", row.port, row.pid, row.start));
    }
    text
}

fn store_reservations(dir: &std::path::Path, rows: &[Reservation]) {
    use std::io::Write;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let snapshot = dir.join(format!(
        ".claims.{}.{}.tmp",
        std::process::id(),
        rand::random::<u64>()
    ));
    {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&snapshot)
            .unwrap_or_else(|error| panic!("cannot create the port reservation snapshot: {error}"));
        if file.metadata().map(|meta| meta.uid()).ok() != Some(our_uid()) {
            panic!("port reservation snapshot is owned by another user");
        }
        file.write_all(reservation_text(rows).as_bytes()).unwrap();
        file.sync_all()
            .unwrap_or_else(|_| panic!("cannot sync the port reservation snapshot"));
    }
    // The interrupted-rewrite regression sets this after the snapshot is durable
    // and kills the writer before rename. The claims file and the lock stay put.
    if std::env::var_os("JMODGUARD_PORT_RESERVATION_CRASH_BEFORE_RENAME").is_some() {
        unsafe { libc::raise(libc::SIGKILL) };
    }
    std::fs::rename(&snapshot, dir.join("claims"))
        .unwrap_or_else(|_| panic!("cannot publish the port reservation snapshot"));
    let directory = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_CLOEXEC)
            .open(dir)
            .unwrap_or_else(|error| panic!("cannot open the port reservation directory: {error}"))
    };
    directory
        .sync_all()
        .unwrap_or_else(|_| panic!("cannot sync the port reservation directory"));
}

fn with_reservations_in<T>(dir: &std::path::Path, body: impl FnOnce(&std::path::Path) -> T) -> T {
    // flock is per process on Linux, so threads in this process also need a mutex.
    static GATE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _gate = GATE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    prepare_reservation_dir(dir);
    let lock = open_reservation_lock(&dir.join("lock")).unwrap_or_else(|error| panic!("{error}"));
    lock_reservations(&lock);
    let result = body(dir);
    unlock_reservations(&lock);
    result
}

fn with_reservations<T>(body: impl FnOnce(&std::path::Path) -> T) -> T {
    with_reservations_in(&reservation_dir_for_bind(), body)
}

fn claim_port(port: u16) -> bool {
    claim_port_in(&reservation_dir_for_bind(), port)
}

fn claim_port_in(dir: &std::path::Path, port: u16) -> bool {
    with_reservations_in(dir, |dir| {
        let mut rows = parse_reservations(dir);
        // An occupied slot needs only its owner's identity. Prune and publish
        // the shared snapshot only when adding a claim.
        if rows
            .iter()
            .any(|row| row.port == port && owner_still_reserved(process_start(row.pid), row.start))
        {
            return false;
        }
        rows.retain(|row| row.port != port);
        retain_live_reservations(&mut rows);
        rows.push(Reservation {
            port,
            pid: std::process::id(),
            start: our_start(),
        });
        store_reservations(dir, &rows);
        true
    })
}

fn release_port(port: u16) {
    with_reservations(|dir| {
        let pid = std::process::id();
        let start = our_start();
        let mut rows = load_reservations(dir);
        rows.retain(|row| !(row.port == port && row.pid == pid && row.start == start));
        store_reservations(dir, &rows);
    });
}

/// A second process is killed after its replacement snapshot is synced and
/// before that snapshot is renamed. The unrelated live owner's claim remains,
/// and the lock file keeps the inode the other process was waiting on.
#[test]
fn interrupted_reservation_rewrite_keeps_a_live_owners_claim() {
    if std::env::var_os("JMODGUARD_PORT_RESERVATION_CRASH_BEFORE_RENAME").is_some() {
        crash_before_reservation_rename();
        return;
    }

    let dir = std::env::temp_dir().join(format!(
        "port-reservation-crash-{:032x}",
        rand::random::<u128>()
    ));
    let _cleanup = RemoveDir(dir.clone());
    std::fs::create_dir_all(&dir).unwrap();
    let owner = KillChildren(vec![
        std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap(),
    ]);
    let pid = owner.0[0].id();
    let start = process_start(pid).expect("live reservation owner");
    let port = 25_001u16;
    with_reservations_in(&dir, |dir| {
        store_reservations(dir, &[Reservation { port, pid, start }]);
    });
    let claims = dir.join("claims");
    let before = std::fs::read(&claims).unwrap();
    use std::os::unix::fs::MetadataExt;
    let lock_inode = std::fs::metadata(dir.join("lock")).unwrap().ino();
    let claims_inode = std::fs::metadata(&claims).unwrap().ino();

    let mut writer = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "controller_tests::interrupted_reservation_rewrite_keeps_a_live_owners_claim",
            "--exact",
            "--test-threads=1",
            "--no-capture",
        ])
        .env("JMODGUARD_PORT_RESERVATION_CRASH_BEFORE_RENAME", "1")
        .env("JMODGUARD_PORT_RESERVATION_DIR", &dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::inherit())
        .spawn()
        .unwrap();
    let status = wait_for_exit(&mut writer);
    use std::os::unix::process::ExitStatusExt;
    assert_eq!(
        status.signal(),
        Some(libc::SIGKILL),
        "writer finished without being killed before rename"
    );

    assert_eq!(
        std::fs::read(&claims).unwrap(),
        before,
        "killing the writer replaced a live owner's claim"
    );
    assert_eq!(std::fs::metadata(&claims).unwrap().ino(), claims_inode);
    assert_eq!(
        std::fs::metadata(dir.join("lock")).unwrap().ino(),
        lock_inode
    );
    let snapshots = unpublished_snapshots(&dir);
    assert_eq!(snapshots.len(), 1, "crash left no unpublished snapshot");
    let snapshot = std::fs::read_to_string(&snapshots[0]).unwrap();
    assert!(
        snapshot.contains("25002 "),
        "unpublished snapshot did not contain the replacement"
    );
    assert!(
        !snapshot.contains(&format!("{port} {pid} {start}")),
        "unpublished snapshot still carried the live claim"
    );
    let loaded = with_reservations_in(&dir, load_reservations);
    assert!(
        loaded
            .iter()
            .any(|row| row.port == port && row.pid == pid && row.start == start),
        "live owner disappeared from the registry"
    );
    assert!(
        !claim_port_in(&dir, port),
        "live owner's reserved port was handed out after the crashed rewrite"
    );
    assert_eq!(
        std::fs::metadata(&claims).unwrap().ino(),
        claims_inode,
        "refusing a live owner's port rewrote the claims file"
    );
    assert_eq!(
        std::fs::metadata(dir.join("lock")).unwrap().ino(),
        lock_inode
    );
    drop(owner);
}

fn crash_before_reservation_rename() {
    let dir = reservation_dir();
    with_reservations_in(&dir, |dir| {
        store_reservations(
            dir,
            &[Reservation {
                port: 25_002,
                pid: std::process::id(),
                start: our_start(),
            }],
        );
    });
    panic!("reservation writer renamed the registry after the crash point");
}

fn unpublished_snapshots(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut paths = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("");
        if name.starts_with(".claims.") && name.ends_with(".tmp") {
            paths.push(path);
        }
    }
    paths.sort();
    paths
}

struct RemoveDir(std::path::PathBuf);

impl Drop for RemoveDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Many threads, and two processes, must not be handed the same port.
/// A second process also allocates after the first has closed its sockets:
/// the fixed 20000 counter used to bind those same ports again.
#[tokio::test(flavor = "multi_thread")]
async fn concurrent_port_allocations_never_return_the_same_port() {
    if let Ok(role) = std::env::var("JMODGUARD_PORT_ALLOC_CHILD") {
        let dir = std::path::PathBuf::from(
            std::env::var("JMODGUARD_PORT_ALLOC_DIR").expect("child directory"),
        );
        if matches!(role.as_str(), "gap-owner" | "gap-other") {
            let origin = std::env::var("JMODGUARD_PORT_GAP_ORIGIN")
                .expect("gap scan origin")
                .parse()
                .expect("invalid gap scan origin");
            OUTSIDE_EPHEMERAL_SCAN.origin.set(origin).unwrap();
        }
        match role.as_str() {
            "hold" => hold_allocated_ports(&dir).await,
            "gap-owner" => gap_owner(&dir).await,
            "gap-other" => gap_other(&dir).await,
            other => panic!("unknown port allocation child role: {other}"),
        }
        return;
    }

    let listeners = threaded_listeners(24);
    let mut outside = Vec::new();
    let mut reclaimable = Vec::new();
    for (index, listener) in listeners.iter().enumerate() {
        let port = listener.local_addr().unwrap().port();
        if index % 2 == 0 {
            outside.push(port);
        } else {
            reclaimable.push(port);
        }
    }
    assert_unique_ports(&outside);
    assert_unique_ports(&reclaimable);
    assert_outside_ephemeral(&outside);
    assert_outside_ephemeral(&reclaimable);
    assert!(
        outside.iter().all(|port| (20_000..30_000).contains(port)),
        "outside-ephemeral allocator left its range"
    );
    assert!(
        reclaimable
            .iter()
            .all(|port| (31_000..32_000).contains(port)),
        "reclaimable allocator left its range"
    );
    drop(listeners);

    let hold = std::env::temp_dir().join(format!("port-hold-{:032x}", rand::random::<u128>()));
    let hold_a = hold.join("a");
    let hold_b = hold.join("b");
    std::fs::create_dir_all(&hold_a).unwrap();
    std::fs::create_dir_all(&hold_b).unwrap();
    let mut held_children = KillChildren(vec![
        spawn_port_child("hold", &hold_a, None),
        spawn_port_child("hold", &hold_b, None),
    ]);
    wait_for_file(&hold_a.join("ready"));
    wait_for_file(&hold_b.join("ready"));
    let mut held = read_ports(&hold_a.join("ports"));
    held.extend(read_ports(&hold_b.join("ports")));
    assert_unique_ports(&held);
    assert_outside_ephemeral(&held);
    std::fs::write(hold_a.join("release"), "ok").unwrap();
    std::fs::write(hold_b.join("release"), "ok").unwrap();
    assert!(
        held_children.wait_all(),
        "hold children failed while keeping their listeners"
    );

    let gap = std::env::temp_dir().join(format!("port-gap-{:032x}", rand::random::<u128>()));
    std::fs::create_dir_all(&gap).unwrap();
    // Force overlap within this pair, while independent harnesses start at
    // different offsets in the shared, per-user reservation ledger.
    let gap_origin = Some(rand::random::<u32>());
    let mut gap_children = KillChildren(vec![
        spawn_port_child("gap-owner", &gap, gap_origin),
        spawn_port_child("gap-other", &gap, gap_origin),
    ]);
    wait_for_file(&gap.join("owner-ready"));
    wait_for_file(&gap.join("other-ready"));
    let owner_ports = read_ports(&gap.join("owner-ports"));
    let other_ports = read_ports(&gap.join("other-ports"));
    let mut combined = owner_ports.clone();
    combined.extend(&other_ports);
    assert_unique_ports(&combined);
    assert_outside_ephemeral(&combined);
    std::fs::write(gap.join("rebind"), "ok").unwrap();
    wait_for_file(&gap.join("rebound"));
    std::fs::write(gap.join("release"), "ok").unwrap();
    assert!(
        gap_children.wait_all(),
        "gap children failed while rebinding a closed port"
    );
    let _ = std::fs::remove_dir_all(&hold);
    let _ = std::fs::remove_dir_all(&gap);
}

fn threaded_listeners(count: usize) -> Vec<std::net::TcpListener> {
    // A runtime built on this async test's worker thread is rejected, and
    // blocking that worker while it waits for itself deadlocks. Allocate on
    // fresh threads and keep the sockets after those runtimes shut down.
    std::thread::scope(|scope| {
        let mut joins = Vec::with_capacity(count);
        for _ in 0..count {
            joins.push(scope.spawn(|| {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_io()
                    .build()
                    .unwrap();
                runtime.block_on(async {
                    let outside = bind_outside_ephemeral_range().await.into_std().unwrap();
                    let reclaimable = bind_reclaimable_health_port().await.into_std().unwrap();
                    (outside, reclaimable)
                })
            }));
        }
        let mut listeners = Vec::with_capacity(count * 2);
        for join in joins {
            let (outside, reclaimable) = join.join().unwrap();
            listeners.push(outside);
            listeners.push(reclaimable);
        }
        listeners
    })
}

async fn hold_allocated_ports(dir: &std::path::Path) {
    let listeners = threaded_listeners(16);
    let ports = listeners
        .iter()
        .map(|listener| listener.local_addr().unwrap().port())
        .collect::<Vec<_>>();
    write_port_list(&dir.join("ports"), &ports);
    std::fs::write(dir.join("ready"), "ok").unwrap();
    wait_for_file(&dir.join("release"));
}

async fn gap_owner(dir: &std::path::Path) {
    let mut listeners = Vec::new();
    for _ in 0..8 {
        listeners.push(bind_outside_ephemeral_range().await);
    }
    let ports: Vec<u16> = listeners
        .iter()
        .map(|listener| listener.local_addr().unwrap().port())
        .collect();
    drop(listeners);
    write_port_list(&dir.join("owner-ports"), &ports);
    std::fs::write(dir.join("owner-ready"), "ok").unwrap();
    wait_for_file(&dir.join("rebind"));
    let mut rebound = Vec::new();
    for port in &ports {
        rebound.push(
            tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, *port))
                .await
                .expect("closed port was handed to another live process"),
        );
    }
    std::fs::write(dir.join("rebound"), "ok").unwrap();
    wait_for_file(&dir.join("release"));
    drop(rebound);
}

async fn gap_other(dir: &std::path::Path) {
    wait_for_file(&dir.join("owner-ready"));
    let mut listeners = Vec::new();
    for _ in 0..8 {
        listeners.push(bind_outside_ephemeral_range().await);
    }
    write_ports(&dir.join("other-ports"), &listeners);
    std::fs::write(dir.join("other-ready"), "ok").unwrap();
    wait_for_file(&dir.join("release"));
}

fn spawn_port_child(
    role: &str,
    dir: &std::path::Path,
    gap_origin: Option<u32>,
) -> std::process::Child {
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "controller_tests::concurrent_port_allocations_never_return_the_same_port",
            "--exact",
            "--test-threads=1",
            "--no-capture",
        ])
        .env("JMODGUARD_PORT_ALLOC_CHILD", role)
        .env("JMODGUARD_PORT_ALLOC_DIR", dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::inherit());
    if let Some(origin) = gap_origin {
        command.env("JMODGUARD_PORT_GAP_ORIGIN", origin.to_string());
    }
    command.spawn().unwrap()
}

struct KillChildren(Vec<std::process::Child>);

impl KillChildren {
    fn wait_all(&mut self) -> bool {
        self.0.iter_mut().all(wait_child)
    }
}

impl Drop for KillChildren {
    fn drop(&mut self) {
        for child in &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn wait_child(child: &mut std::process::Child) -> bool {
    wait_for_exit(child).success()
}

fn wait_for_exit(child: &mut std::process::Child) -> std::process::ExitStatus {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        assert!(Instant::now() < deadline, "port allocation child timed out");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn wait_for_file(path: &std::path::Path) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !path.exists() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {}",
            path.file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("marker")
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn write_ports(path: &std::path::Path, listeners: &[tokio::net::TcpListener]) {
    let ports = listeners
        .iter()
        .map(|listener| listener.local_addr().unwrap().port())
        .collect::<Vec<_>>();
    write_port_list(path, &ports);
}

fn write_port_list(path: &std::path::Path, ports: &[u16]) {
    let mut text = String::new();
    for port in ports {
        text.push_str(&port.to_string());
        text.push('\n');
    }
    std::fs::write(path, text).unwrap();
}

fn read_ports(path: &std::path::Path) -> Vec<u16> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .filter(|line| !line.is_empty())
        .map(|line| line.parse().unwrap())
        .collect()
}

fn assert_unique_ports(ports: &[u16]) {
    let mut seen = HashSet::new();
    for port in ports {
        assert!(seen.insert(*port), "port {port} was allocated twice");
    }
    assert!(!ports.is_empty(), "allocation returned no ports");
}

fn assert_outside_ephemeral(ports: &[u16]) {
    let policy = port_policy();
    for port in ports {
        assert!(
            *port < policy.ephemeral_low || *port > policy.ephemeral_high,
            "port {port} is inside the ephemeral range"
        );
    }
}

#[test]
fn scan_near_u32_max_visits_every_slot() {
    let span = 10_000u32;
    let origin = u32::MAX - 17;
    let mut seen = vec![false; span as usize];
    for step in 0..span {
        seen[scan_slot(origin, step, span) as usize] = true;
    }
    assert!(seen.iter().all(|slot| *slot));
}

#[test]
fn selectable_ports_skip_the_ephemeral_range_and_privileged_ports() {
    let policy = PortPolicy {
        ephemeral_low: 32_768,
        ephemeral_high: 60_999,
        unprivileged_start: 1024,
        root: false,
    };
    assert!(port_is_selectable(20_000, policy));
    assert!(port_is_selectable(31_000, policy));
    assert!(!port_is_selectable(40_000, policy));
    assert!(!port_is_selectable(80, policy));
    let root = PortPolicy {
        root: true,
        ..policy
    };
    assert!(port_is_selectable(80, root));
    assert!(!port_is_selectable(40_000, root));
    let shifted = PortPolicy {
        ephemeral_low: 10_000,
        ephemeral_high: 25_000,
        ..policy
    };
    assert!(!port_is_selectable(20_000, shifted));
    assert!(port_is_selectable(31_000, shifted));
}

fn unix_mode(path: &std::path::Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::symlink_metadata(path)
        .unwrap()
        .permissions()
        .mode()
        & 0o777
}

#[test]
fn port_claims_use_a_private_per_user_directory() {
    assert_eq!(
        reservation_dir_for_bind(),
        std::path::PathBuf::from(format!(
            "/tmp/jmodguard-updater-port-reservations-{}",
            our_uid()
        ))
    );
}

#[test]
fn reservation_lock_symlink_does_not_change_the_target_mode() {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("port-lock-link-{:032x}", rand::random::<u128>()));
    let _cleanup = RemoveDir(dir.clone());
    prepare_reservation_dir(&dir);
    let sentinel = dir.join("sentinel");
    let claims_target = dir.join("claims-target");
    for path in [&sentinel, &claims_target] {
        std::fs::File::create(path).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    std::os::unix::fs::symlink(&sentinel, dir.join("lock")).unwrap();
    std::os::unix::fs::symlink(&claims_target, dir.join("claims")).unwrap();
    let lock_error = open_reservation_lock(&dir.join("lock")).unwrap_err();
    assert!(
        lock_error.contains("symlink"),
        "lock symlink was opened: {lock_error}"
    );
    let claims_error = read_reservation_claims(&dir).unwrap_err();
    assert!(
        claims_error.contains("symlink"),
        "claims symlink was followed: {claims_error}"
    );
    assert_eq!(unix_mode(&sentinel), 0o600);
    assert_eq!(unix_mode(&claims_target), 0o600);
}

#[test]
fn reservation_directory_owned_by_another_user_is_refused() {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("port-foreign-{:032x}", rand::random::<u128>()));
    let _cleanup = RemoveDir(dir.clone());
    std::fs::create_dir(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    let sentinel = dir.join("lock");
    std::fs::File::create(&sentinel).unwrap();
    std::fs::set_permissions(&sentinel, std::fs::Permissions::from_mode(0o600)).unwrap();
    let error = prepare_reservation_dir_for(&dir, our_uid().wrapping_add(1)).unwrap_err();
    assert!(
        error.contains("another user"),
        "foreign reservation directory was accepted: {error}"
    );
    assert_eq!(unix_mode(&dir), 0o755, "foreign directory mode changed");
    assert_eq!(unix_mode(&sentinel), 0o600, "foreign file mode changed");
}

#[test]
fn private_reservation_directory_tightens_only_its_own_mode() {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("port-mode-{:032x}", rand::random::<u128>()));
    let _cleanup = RemoveDir(dir.clone());
    std::fs::create_dir(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    let sibling = dir.join("sibling");
    std::fs::File::create(&sibling).unwrap();
    std::fs::set_permissions(&sibling, std::fs::Permissions::from_mode(0o640)).unwrap();
    prepare_reservation_dir(&dir);
    assert_eq!(unix_mode(&dir), 0o700);
    assert_eq!(unix_mode(&sibling), 0o640);
    let lock = dir.join("lock");
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&lock)
        .unwrap();
    std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o600)).unwrap();
    open_reservation_lock(&lock).unwrap();
    assert_eq!(unix_mode(&lock), 0o600);
}

#[test]
fn reservation_directory_rejects_a_symlink() {
    let root = std::env::temp_dir().join(format!("port-link-{:032x}", rand::random::<u128>()));
    let _cleanup = RemoveDir(root.clone());
    let target = root.join("target");
    let link = root.join("link");
    std::fs::create_dir_all(&target).unwrap();
    std::fs::write(target.join("claims"), "keep").unwrap();
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let error = prepare_reservation_dir_for(&link, our_uid()).unwrap_err();
    assert!(
        error.contains("symlink"),
        "symlink reservation directory was accepted: {error}"
    );
    assert_eq!(
        std::fs::read_to_string(target.join("claims")).unwrap(),
        "keep"
    );
}

#[tokio::test]
async fn reservation_lock_times_out_while_another_process_holds_it() {
    use std::process::Stdio;
    use tokio::io::AsyncReadExt;
    let dir = std::env::temp_dir().join(format!("port-lock-{:032x}", rand::random::<u128>()));
    let _cleanup = RemoveDir(dir.clone());
    std::fs::create_dir_all(&dir).unwrap();
    let lock_path = dir.join("lock");
    std::fs::File::create(&lock_path).unwrap();
    // fd 9 remains locked in the shell until our end of its stdin closes.
    let mut holder = tokio::process::Command::new("sh")
        .arg("-c")
        .arg(r#"exec 9>>"$1" && flock -x 9 && printf L && read -r release"#)
        .arg("sh")
        .arg(&lock_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let ready = tokio::time::timeout(
        Duration::from_secs(5),
        holder.stdout.as_mut().unwrap().read_u8(),
    )
    .await
    .expect("holder never took the lock")
    .unwrap();
    assert_eq!(ready, b'L');
    let file = open_reservation_lock(&lock_path).unwrap();
    assert!(lock_reservations_for(&file, Duration::from_millis(200)).is_err());
    assert!(holder.try_wait().unwrap().is_none());
    drop(holder.stdin.take());
    tokio::time::timeout(Duration::from_secs(5), holder.wait())
        .await
        .expect("holder never released the lock")
        .unwrap();
    lock_reservations_for(&file, Duration::ZERO).expect("released lock");
}

#[test]
fn a_dead_owner_is_dropped_and_an_unreadable_owner_is_kept() {
    assert!(owner_still_reserved(Ok(4), 4));
    assert!(!owner_still_reserved(Ok(5), 4));
    assert!(!owner_still_reserved(Err(ProcLookup::Gone), 1));
    assert!(owner_still_reserved(Err(ProcLookup::Unreadable), 1));

    let mut child = std::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .unwrap();
    let pid = child.id();
    let start = process_start(pid).expect("live owner");
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(matches!(process_start(pid), Err(ProcLookup::Gone)));

    let dir = std::env::temp_dir().join(format!("port-dead-{:032x}", rand::random::<u128>()));
    let _cleanup = RemoveDir(dir.clone());
    prepare_reservation_dir(&dir);
    std::fs::write(dir.join("claims"), format!("25010 {pid} {start}\n")).unwrap();
    assert!(load_reservations(&dir).is_empty());
}

#[tokio::test(start_paused = true)]
async fn health_bind_retries_only_while_the_port_is_busy() {
    use std::future::{Future, poll_fn};
    use std::task::Poll;
    use tokio::time::Instant;

    let listener = bind_outside_ephemeral_range().await;
    let addr = listener.local_addr().unwrap();
    let (_cancel, mut cancel_rx) = tokio::sync::oneshot::channel::<()>();
    let started = Instant::now();
    let missed = bind_health_retry(
        &addr.to_string(),
        "not ready",
        Instant::now() + Duration::from_millis(80),
        &mut cancel_rx,
    )
    .await;
    assert!(missed.is_none());
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(80),
        "retry returned too quickly: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_millis(500),
        "retry ran too long: {elapsed:?}"
    );

    let (cancel, mut cancel_rx) = tokio::sync::oneshot::channel::<()>();
    let address = addr.to_string();
    let mut retry = std::pin::pin!(bind_health_retry(
        &address,
        "not ready",
        Instant::now() + Duration::from_secs(5),
        &mut cancel_rx,
    ));
    assert!(
        poll_fn(|cx| Poll::Ready(retry.as_mut().poll(cx)))
            .await
            .is_pending()
    );
    cancel.send(()).unwrap();
    let cancelled = tokio::time::timeout(Duration::from_millis(500), retry)
        .await
        .unwrap();
    assert!(cancelled.is_none(), "cancel must not leave a listener");

    let (_cancel, mut cancel_rx) = tokio::sync::oneshot::channel::<()>();
    let mut retry = std::pin::pin!(bind_health_retry(
        &address,
        "discord token rejected",
        Instant::now() + POLL,
        &mut cancel_rx,
    ));
    assert!(
        poll_fn(|cx| Poll::Ready(retry.as_mut().poll(cx)))
            .await
            .is_pending()
    );
    drop(listener);
    let serve = retry.await.expect("bind after the port is released");
    assert_launcher_health(addr, "discord token rejected").await;
    serve.abort();
    let _ = serve.await;

    let (_cancel, mut cancel_rx) = tokio::sync::oneshot::channel::<()>();
    let started = Instant::now();
    let invalid = bind_health_retry(
        "invalid-address",
        "not ready",
        Instant::now() + Duration::from_secs(5),
        &mut cancel_rx,
    )
    .await;
    assert!(invalid.is_none());
    assert!(started.elapsed() < Duration::from_millis(500));
}

async fn held_launcher_health(
    restart: &mut RestartPolicy,
) -> (std::net::SocketAddr, tokio::task::JoinHandle<Result<()>>) {
    restart.exited(
        true,
        Some(jmodguard::launcher_child::DISCORD_TOKEN_REJECTED_EXIT_CODE),
        Duration::ZERO,
        Instant::now(),
    );
    // The server keeps this socket. An OS-assigned port stays ours while it does.
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(jmodguard::health::serve_listener_as_with_reason(
        listener,
        "launcher",
        restart.not_ready_reason(),
    ));
    assert_launcher_health(addr, "discord token rejected").await;
    // Move only the deadline: preserve the production hold/retry transition.
    restart.auth_retry_at = Some(Instant::now());
    (addr, task)
}

#[tokio::test]
async fn failed_auth_retry_tick_refreshes_ready_reason_before_control_error() {
    let root = std::env::temp_dir().join(format!("retry-tick-{:032x}", rand::random::<u128>()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let db = Db::open(&root.join("core.db"), 2).unwrap();
    let mut bot = offline_controller("bot", UpdateControl::from_application(&db), &root);
    // The tick aborts whatever `health` holds, then binds `health_bind`.
    // Those must be different sockets: rebinding the port just closed races
    // other listeners in this process.
    let bind_listener = bind_reclaimable_health_port().await;
    let addr = bind_listener.local_addr().unwrap();
    drop(bind_listener);
    let (held_addr, task) = held_launcher_health(&mut bot.restart).await;
    assert_ne!(held_addr, addr);
    bot.health = Some(task);
    bot.health_bind = Some(addr.to_string());
    db.with_conn_sync(|conn| {
        let tx = conn.transaction_immediate()?;
        tx.execute_bounded(
            "INSERT OR REPLACE INTO meta(key,value) VALUES('component_upgrade_v1','invalid')",
            (),
            64 * 1024,
        )?;
        tx.commit()
    })
    .unwrap();
    let error = bot.tick().await.unwrap_err();
    assert!(error.to_string().contains("expected value"), "{error:#}");
    assert!(bot.restart.auth_admission == AuthAdmission::Allowed);
    assert!(bot.running.is_none());
    assert_launcher_health(addr, "not ready").await;
    // Later failed polls must not restore the stale reason, either.
    assert!(bot.tick().await.is_err());
    assert_launcher_health(addr, "not ready").await;
    bot.end_idle().await.unwrap();
    drop((bot, db));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn failed_auth_retry_boot_open_keeps_current_ready_reason() {
    let rejected_at = tokio::time::Instant::now().into_std();
    tokio::time::resume();
    let root = std::env::temp_dir().join(format!("retry-boot-{:032x}", rand::random::<u128>()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let opts = DbOpenOptions {
        path: root.join("core.db"),
        url: String::new(),
        token: String::new(),
        pool_size: 2,
        migrate: true,
        read_only: false,
        default_prefix: "!".into(),
        retention_days: 1,
    };
    let db = Db::open_with(opts.clone()).unwrap();
    db.with_conn_sync(|conn| {
        let tx = conn.transaction_immediate()?;
        tx.execute_bounded(
            "UPDATE meta SET value=?1 WHERE key=?2",
            params!["foreign", "schema_family"],
            64 * 1024,
        )?;
        tx.commit()
    })
    .unwrap();
    let mut restart = RestartPolicy::default();
    restart.exited(
        true,
        Some(jmodguard::launcher_child::DISCORD_TOKEN_REJECTED_EXIT_CODE),
        Duration::ZERO,
        rejected_at,
    );
    // The retry drops this listener and binds the same address. A reserved
    // port stays outside the ephemeral range across that gap.
    let listener = bind_reclaimable_health_port().await;
    let addr = listener.local_addr().unwrap();
    assert_outside_ephemeral(&[addr.port()]);
    assert!(
        (31_000..32_000).contains(&addr.port()),
        "retry fixture left the reserved range"
    );
    let port = addr.port().to_string();
    let reserved = read_reservation_claims(&reservation_dir_for_bind()).unwrap();
    assert!(
        reserved
            .lines()
            .any(|line| line.split_whitespace().next() == Some(port.as_str())),
        "retry fixture did not reserve its port"
    );
    let task = tokio::spawn(jmodguard::health::serve_listener_as_with_reason(
        listener,
        "launcher",
        restart.not_ready_reason(),
    ));
    assert_launcher_health(addr, "discord token rejected").await;
    let retry_at = restart.auth_retry_at.unwrap();
    let mut health = Some(task);
    assert!(
        restart
            .retry_auth_with_health(retry_at, &mut health, Some(&addr.to_string()))
            .await
            .unwrap()
    );
    // Same retry/open ordering as the boot loop; the database failure is real.
    let error = UpdateControl::open(&opts)
        .err()
        .expect("foreign store must fail");
    assert!(
        error.to_string().contains("unsupported update-control"),
        "{error:#}"
    );
    assert!(restart.auth_admission == AuthAdmission::Allowed);
    assert_launcher_health(addr, "not ready").await;
    let task = health.take().unwrap();
    task.abort();
    let _ = task.await;
    drop(db);
    tokio::fs::remove_dir_all(root).await.unwrap();
}

fn expire_auth_hold(restart: &mut RestartPolicy) {
    assert!(restart.auth_admission == AuthAdmission::Held);
    // Make the scheduled retry due at its own observed rejection.
    *restart.auth_retry_at.as_mut().expect("scheduled retry") =
        restart.auth_rejected_at.expect("recorded rejection");
}

#[tokio::test]
async fn rejected_token_child_is_held_with_liveness_and_no_restart() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    // Exercise direct executable launch with characters that require shell quoting.
    let root = std::env::temp_dir().join(format!(
        "token-hold-quoted ' path-{:032x}",
        rand::random::<u128>()
    ));
    tokio::fs::create_dir_all(&root).await.unwrap();
    // Let the child allocate and retain its socket, avoiding a reserve/drop/bind
    // race before the handoff. Its published address configures both processes.
    let child = executable(&root, "health-bot").await;
    let bind_request = root.join("bind-health-health-bot");
    tokio::fs::write(&bind_request, "127.0.0.1:0")
        .await
        .unwrap();
    let opts = DbOpenOptions {
        path: root.join("core.db"),
        url: String::new(),
        token: String::new(),
        pool_size: 2,
        migrate: true,
        read_only: false,
        default_prefix: "!".into(),
        retention_days: 1,
    };
    let db = Db::open_with(opts.clone()).unwrap();
    let control = UpdateControl::open(&opts).unwrap().unwrap();
    let mut bot = offline_controller("bot", control, &root);
    bot.baked = child.clone();
    bot.enabled = false;
    bot.start(&child, &"b".repeat(40), None).await.unwrap();
    let bound = root.join("health-bound-health-bot");
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::select! {
            status = bot.running.as_mut().unwrap().child.wait() =>
                panic!("child exited before binding the configured health address: {status:?}"),
            () = wait_for_marker(&bound) => {}
        }
    })
    .await
    .expect("child never bound the configured health address");
    let addr: std::net::SocketAddr = tokio::fs::read_to_string(bound)
        .await
        .unwrap()
        .parse()
        .unwrap();
    bot.health_bind = Some(addr.to_string());
    // Retries must use the same concrete address, too.
    tokio::fs::write(&bind_request, addr.to_string())
        .await
        .unwrap();
    assert_eq!(
        tokio::net::TcpListener::bind(addr)
            .await
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::AddrInUse
    );
    bot.idle().await.unwrap();
    assert!(
        bot.health.is_none(),
        "launcher must not listen while the child runs"
    );
    // Publish the complete code before its path releases the waiting child.
    publish_exit_code(
        root.join("exit-code-health-bot"),
        jmodguard::launcher_child::DISCORD_TOKEN_REJECTED_EXIT_CODE,
    )
    .await;
    let status = tokio::time::timeout(
        Duration::from_secs(5),
        bot.running.as_mut().unwrap().child.wait(),
    )
    .await
    .expect("child did not exit after token rejection")
    .unwrap();
    assert_eq!(status.code(), Some(78));
    // If exit races the tick's initial check, generic idle must not capture
    // the ordinary readiness reason before the auth hold is established.
    bot.idle().await.unwrap();
    assert!(bot.health.is_none());
    let logs = Arc::new(std::sync::Mutex::new(Vec::new()));
    let guard = tracing::subscriber::set_default(ContractWarnings {
        logs: Arc::clone(&logs),
        every_warning: false,
    });
    // Exactly one production poll must reap the child and bind the same socket.
    assert!(!bot.tick().await.unwrap());
    assert!(bot.running.is_none());
    for (path, expected) in [("/health", "HTTP/1.1 200"), ("/ready", "HTTP/1.1 503")] {
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        stream
            .write_all(
                format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                    .as_bytes(),
            )
            .await
            .unwrap();
        let mut response = String::new();
        tokio::time::timeout(Duration::from_secs(2), stream.read_to_string(&mut response))
            .await
            .unwrap()
            .unwrap();
        assert!(response.starts_with(expected), "{response}");
        if path == "/ready" {
            assert!(response.contains("discord token rejected"), "{response}");
        }
    }
    for _ in 0..3 {
        assert!(!bot.tick().await.unwrap());
        assert!(bot.running.is_none(), "held bot must never be restored");
    }
    assert_eq!(
        *logs.lock().unwrap(),
        ["discord token rejected; bot held, fix token and restart container"]
    );
    // Advance the policy clock to its deadline instead of waiting 30 minutes.
    expire_auth_hold(&mut bot.restart);
    assert!(!bot.tick().await.unwrap());
    if let Some(child) = bot.running.as_mut() {
        child.child.wait().await.unwrap();
        assert!(!bot.report_ready().await.unwrap());
    }
    assert!(bot.restart.auth_admission == AuthAdmission::Held);
    assert_eq!(bot.restart.auth_failures, 2);
    assert_launcher_health(addr, "discord token rejected").await;
    assert_eq!(
        bot.restart.auth_retry_at.unwrap() - bot.restart.auth_rejected_at.unwrap(),
        Duration::from_secs(3600)
    );
    assert_eq!(
        *logs.lock().unwrap(),
        [
            "discord token rejected; bot held, fix token and restart container",
            "retrying bot after discord token rejection hold",
            "discord token rejected; bot held, fix token and restart container",
        ]
    );
    // A ready retry child resumes normal behavior and resets the auth interval.
    tokio::fs::remove_file(bind_request).await.unwrap();
    tokio::fs::remove_file(root.join("exit-code-health-bot"))
        .await
        .unwrap();
    expire_auth_hold(&mut bot.restart);
    assert!(!bot.tick().await.unwrap());
    tokio::time::timeout(Duration::from_secs(2), async {
        let ready = &bot.running.as_ref().unwrap().ready_file;
        wait_for_marker(ready).await;
        assert!(bot.report_ready().await.unwrap());
    })
    .await
    .expect("retry child never ready");
    assert!(bot.restart.auth_admission == AuthAdmission::Allowed);
    assert_eq!(bot.restart.auth_failures, 0);
    assert!(bot.health.is_none(), "start must release the idle listener");
    let released = tokio::net::TcpListener::bind(addr).await.unwrap();
    drop(released);
    assert!(bot.restart.auth_retry_at.is_none());
    assert_eq!(
        logs.lock()
            .unwrap()
            .iter()
            .filter(|line| line.as_str() == "retrying bot after discord token rejection hold")
            .count(),
        2
    );
    drop(guard);
    bot.stop_application().await.unwrap();
    assert_launcher_health(addr, "not ready").await;
    bot.end_idle().await.unwrap();
    drop((bot, db));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

async fn independent_exiting_bot(
    code: i32,
) -> (
    PathBuf,
    Db,
    Supervisor,
    ComponentRelease,
    tokio::task::JoinHandle<()>,
) {
    independent_exiting_bot_prepared(code, |_| {}).await
}

/// `prepare` runs after the exit file is in place and before the candidate
/// start tick, which is the first poll that can settle that exit.
async fn independent_exiting_bot_prepared(
    code: i32,
    prepare: impl FnOnce(&mut Supervisor),
) -> (
    PathBuf,
    Db,
    Supervisor,
    ComponentRelease,
    tokio::task::JoinHandle<()>,
) {
    selected_exiting_bot(code, false, false, prepare).await
}

async fn selected_exiting_bot(
    code: i32,
    restored: bool,
    after_ready: bool,
    prepare: impl FnOnce(&mut Supervisor),
) -> (
    PathBuf,
    Db,
    Supervisor,
    ComponentRelease,
    tokio::task::JoinHandle<()>,
) {
    let root =
        std::env::temp_dir().join(format!("independent-exit-{:032x}", rand::random::<u128>()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let baked = executable(&root, "baked-bot").await;
    let installed = executable(&root, "installed-bot").await;
    let desired = executable(&root, "desired-bot").await;
    let mut objects = HashMap::new();
    let mut releases = Vec::new();
    for path in [installed, desired] {
        let mut release = image(&mut objects, "bot", &tokio::fs::read(path).await.unwrap());
        release.min_schema = db::CORE_SCHEMA_VERSION;
        release.max_schema = db::CORE_SCHEMA_VERSION;
        release.result_schema = db::CORE_SCHEMA_VERSION;
        release.upgrade.as_mut().unwrap().guild_schema = db::guild_data::SCHEMA_VERSION;
        releases.push(release);
    }
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let registry = Registry::new(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new()
                .fallback(get(object))
                .with_state(Arc::new(objects)),
        )
        .await
        .unwrap();
    });
    let db = Db::open(&root.join("core.db"), 2).unwrap();
    let control = UpdateControl::from_application(&db);
    let mut bot = controller("bot", baked, registry, control.clone(), &root);
    wait_for_bot_ready(&mut bot).await;
    let seen = control.component("bot").await.unwrap().observed.unwrap();
    control.running("api", None, seen, now()).await.unwrap();
    let installed = &releases[0];
    control
        .checked("bot", "latest", Some(installed.clone()), None, now())
        .await
        .unwrap();
    db::request_component_install(&db, "bot", &installed.digest, now())
        .await
        .unwrap();
    bot.tick().await.unwrap();
    wait_for_bot_ready(&mut bot).await;
    assert_eq!(
        control
            .component("bot")
            .await
            .unwrap()
            .installed
            .unwrap()
            .digest,
        installed.digest
    );
    let (candidate, fixture) = if restored {
        restart(&mut bot).await;
        (installed.clone(), "installed-bot")
    } else {
        let candidate = releases.pop().unwrap();
        control
            .checked("bot", "latest", Some(candidate.clone()), None, now())
            .await
            .unwrap();
        db::request_component_install(&db, "bot", &candidate.digest, now())
            .await
            .unwrap();
        (candidate, "desired-bot")
    };
    let exit_file = root.join(format!("exit-code-{fixture}"));
    if !after_ready {
        publish_exit_code(&exit_file, code).await;
    }
    // Record only replacement/recovery starts, after both baselines ran.
    tokio::fs::write(root.join("events"), "").await.unwrap();
    prepare(&mut bot);
    bot.tick().await.unwrap();
    if after_ready {
        assert_eq!(
            bot.running
                .as_ref()
                .unwrap()
                .release
                .as_ref()
                .unwrap()
                .digest,
            candidate.digest
        );
        wait_for_bot_ready(&mut bot).await;
        // Publish the whole code before the child can read it.
        publish_exit_code(&exit_file, code).await;
        bot.running.as_mut().unwrap().child.wait().await.unwrap();
        assert!(bot.running.as_ref().unwrap().ready_file.exists());
    } else if let Some(child) = bot.running.as_mut() {
        assert_eq!(child.release.as_ref().unwrap().digest, candidate.digest);
        let ready_file = child.ready_file.clone();
        child.child.wait().await.unwrap();
        assert!(!ready_file.exists());
    } else {
        // settle_exited_child already reaped an immediate token rejection.
        // The hold, not a still-running child, is the record of that exit.
        assert_eq!(
            code,
            jmodguard::launcher_child::DISCORD_TOKEN_REJECTED_EXIT_CODE
        );
        assert!(bot.restart.auth_admission == AuthAdmission::Held);
        assert!(bot.restart_intent == RestartIntent::Stopped);
        let recorded = bot.rejected_candidate.clone().or_else(|| {
            bot.restart_target
                .as_ref()
                .and_then(|target| target.release.clone())
        });
        assert_eq!(
            recorded.expect("held exit recorded the candidate").digest,
            candidate.digest
        );
        let events = tokio::fs::read_to_string(root.join("events"))
            .await
            .unwrap();
        assert!(
            !events.lines().any(|line| line.ends_with(".ready")),
            "an immediate token rejection must not publish readiness"
        );
    }
    (root, db, bot, candidate, server)
}

async fn wait_for_bot_ready(bot: &mut Supervisor) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while bot.readiness_receipt == ReadinessReceipt::Pending {
        assert!(
            Instant::now() < deadline,
            "fixture bot did not become ready"
        );
        bot.tick().await.unwrap();
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn independent_exit_starts(root: &Path) -> Vec<String> {
    tokio::fs::read_to_string(root.join("events"))
        .await
        .unwrap()
        .lines()
        .filter(|line| line.ends_with(".start"))
        .map(str::to_owned)
        .collect()
}

#[tokio::test]
async fn independent_rejected_token_retries_desired_before_installed_and_doubles_hold() {
    let (root, db, mut bot, candidate, server) =
        independent_exiting_bot(jmodguard::launcher_child::DISCORD_TOKEN_REJECTED_EXIT_CODE).await;
    bot.tick().await.unwrap();
    assert!(bot.restart.auth_admission == AuthAdmission::Held);
    assert!(bot.running.is_none());
    assert_eq!(bot.restart.auth_failures, 1);
    assert_eq!(
        bot.restart.auth_retry_at.unwrap() - bot.restart.auth_rejected_at.unwrap(),
        Duration::from_secs(1800)
    );
    assert_ne!(
        bot.control
            .component("bot")
            .await
            .unwrap()
            .installed
            .unwrap()
            .digest,
        candidate.digest
    );
    expire_auth_hold(&mut bot.restart);
    bot.tick().await.unwrap();
    // The exit file is already present, so this child can exit before tick
    // returns. Settlement then holds the token and clears `running`. A quiet
    // run can still return while the child is recorded. Either result is valid.
    if let Some(running) = bot.running.as_mut() {
        assert_eq!(
            running.release.as_ref().unwrap().digest,
            candidate.digest,
            "timed retry must start the desired candidate before any installed/baked child"
        );
        tokio::time::timeout(POLL, running.child.wait())
            .await
            .unwrap()
            .unwrap();
    } else {
        // settle_exited_child already reaped this immediate token rejection.
        // The hold, not a still-running child, is the record of that exit.
        assert!(bot.restart.auth_admission == AuthAdmission::Held);
        assert!(bot.restart_intent == RestartIntent::Stopped);
        let recorded = bot.rejected_candidate.clone().or_else(|| {
            bot.restart_target
                .as_ref()
                .and_then(|target| target.release.clone())
        });
        assert_eq!(
            recorded.expect("held exit recorded the candidate").digest,
            candidate.digest,
            "timed retry must start the desired candidate before any installed/baked child"
        );
    }
    assert_eq!(
        independent_exit_starts(&root).await,
        ["desired-bot.start", "desired-bot.start"]
    );
    bot.tick().await.unwrap();
    assert!(bot.restart.auth_admission == AuthAdmission::Held);
    assert!(bot.running.is_none());
    assert_eq!(bot.restart.auth_failures, 2);
    assert_eq!(
        bot.restart.auth_retry_at.unwrap() - bot.restart.auth_rejected_at.unwrap(),
        Duration::from_secs(3600)
    );
    assert_eq!(
        bot.control
            .component("bot")
            .await
            .unwrap()
            .desired
            .unwrap()
            .digest,
        candidate.digest
    );
    bot.end_idle().await.unwrap();
    server.abort();
    drop((bot, db));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

#[tokio::test]
async fn independent_non_auth_exit_before_readiness_still_rolls_back() {
    let (root, db, mut bot, candidate, server) = independent_exiting_bot(7).await;
    let installed = bot
        .control
        .component("bot")
        .await
        .unwrap()
        .installed
        .unwrap();
    bot.tick().await.unwrap();
    assert!(bot.restart.auth_admission == AuthAdmission::Allowed);
    assert_eq!(
        bot.running
            .as_ref()
            .unwrap()
            .release
            .as_ref()
            .unwrap()
            .digest,
        installed.digest
    );
    assert!(
        bot.control
            .component("bot")
            .await
            .unwrap()
            .desired
            .is_none()
    );
    wait_for_bot_ready(&mut bot).await;
    for _ in 0..3 {
        bot.tick().await.unwrap();
    }
    assert_ne!(
        bot.running
            .as_ref()
            .unwrap()
            .release
            .as_ref()
            .unwrap()
            .digest,
        candidate.digest
    );
    assert_eq!(
        independent_exit_starts(&root).await,
        ["desired-bot.start", "installed-bot.start"]
    );
    bot.stop_application().await.unwrap();
    bot.end_idle().await.unwrap();
    server.abort();
    drop((bot, db));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

#[tokio::test]
async fn independent_ready_update_clears_standby_before_later_exit() {
    let root =
        std::env::temp_dir().join(format!("independent-ready-{:032x}", rand::random::<u128>()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let baked = executable(&root, "baked-bot").await;
    let installed = executable(&root, "installed-bot").await;
    let desired = executable(&root, "desired-bot").await;
    let mut objects = HashMap::new();
    let mut releases = Vec::new();
    for path in [installed, desired] {
        let mut release = image(&mut objects, "bot", &tokio::fs::read(path).await.unwrap());
        release.min_schema = db::CORE_SCHEMA_VERSION;
        release.max_schema = db::CORE_SCHEMA_VERSION;
        release.result_schema = db::CORE_SCHEMA_VERSION;
        release.upgrade.as_mut().unwrap().guild_schema = db::guild_data::SCHEMA_VERSION;
        releases.push(release);
    }
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let registry = Registry::new(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new()
                .fallback(get(object))
                .with_state(Arc::new(objects)),
        )
        .await
        .unwrap();
    });
    let db = Db::open(&root.join("core.db"), 2).unwrap();
    let control = UpdateControl::from_application(&db);
    let mut bot = controller("bot", baked, registry, control.clone(), &root);
    wait_for_bot_ready(&mut bot).await;
    let seen = control.component("bot").await.unwrap().observed.unwrap();
    control.running("api", None, seen, now()).await.unwrap();
    let installed_release = releases[0].clone();
    control
        .checked(
            "bot",
            "latest",
            Some(installed_release.clone()),
            None,
            now(),
        )
        .await
        .unwrap();
    db::request_component_install(&db, "bot", &installed_release.digest, now())
        .await
        .unwrap();
    bot.tick().await.unwrap();
    wait_for_bot_ready(&mut bot).await;
    let candidate = releases[1].clone();
    control
        .checked("bot", "latest", Some(candidate.clone()), None, now())
        .await
        .unwrap();
    db::request_component_install(&db, "bot", &candidate.digest, now())
        .await
        .unwrap();
    tokio::fs::write(root.join("events"), "").await.unwrap();
    bot.tick().await.unwrap();
    wait_for_bot_ready(&mut bot).await;
    assert!(
        bot.standby.is_none(),
        "a ready independent update must retire the prior standby build"
    );
    assert_eq!(
        bot.running
            .as_ref()
            .unwrap()
            .release
            .as_ref()
            .unwrap()
            .digest,
        candidate.digest
    );
    bot.running.as_mut().unwrap().child.start_kill().unwrap();
    let _ = bot.running.as_mut().unwrap().child.wait().await;
    assert!(
        bot.tick().await.is_err(),
        "an unexpected child exit should surface as a tick error, not a standby rollback"
    );
    assert!(
        bot.running.is_none(),
        "a later exit must not restart the retired standby"
    );
    assert_eq!(
        independent_exit_starts(&root).await,
        ["desired-bot.start"],
        "must not roll back to the prior build after activation"
    );
    bot.end_idle().await.unwrap();
    server.abort();
    drop((bot, db));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

#[tokio::test]
async fn independent_rejected_token_cleared_selection_restores_installed() {
    let (root, db, mut bot, candidate, server) =
        independent_exiting_bot(jmodguard::launcher_child::DISCORD_TOKEN_REJECTED_EXIT_CODE).await;
    bot.tick().await.unwrap();
    bot.control
        .failed("bot", &candidate, "selection cleared")
        .await
        .unwrap();
    let installed = bot
        .control
        .component("bot")
        .await
        .unwrap()
        .installed
        .unwrap();
    expire_auth_hold(&mut bot.restart);
    bot.tick().await.unwrap();
    assert_eq!(
        bot.running
            .as_ref()
            .unwrap()
            .release
            .as_ref()
            .unwrap()
            .digest,
        installed.digest
    );
    wait_for_bot_ready(&mut bot).await;
    assert_eq!(
        independent_exit_starts(&root).await,
        ["desired-bot.start", "installed-bot.start"]
    );
    bot.stop_application().await.unwrap();
    bot.end_idle().await.unwrap();
    server.abort();
    drop((bot, db));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

/// Container restart: drop the supervisor and open another on the same database.
async fn reopen_supervisor(mut bot: Supervisor) -> Supervisor {
    let role = bot.role.clone();
    let baked = bot.baked.clone();
    let registry = bot.registry.clone();
    let control = bot.control.clone();
    let root = bot
        .staging
        .parent()
        .expect("fixture staging directory")
        .to_path_buf();
    bot.end_idle().await.expect("idle listener released");
    drop(bot);
    controller(&role, baked, registry, control, &root)
}

const TRIXIE: &str = "debian-trixie-amd64";

#[tokio::test]
async fn bookworm_controller_refuses_a_desired_trixie_release() {
    let root = std::env::temp_dir().join(format!("desired-abi-{:032x}", rand::random::<u128>()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let baked = executable(&root, "old-bot").await;
    let next = executable(&root, "new-bot").await;
    let mut objects = HashMap::new();
    let image = image(&mut objects, "bot", &tokio::fs::read(next).await.unwrap());
    let mut candidate = release_at("bot", 'c', db::CORE_SCHEMA_VERSION);
    candidate.digest = image.digest;
    candidate.base_abi = TRIXIE.into();
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let registry = Registry::new(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new()
                .fallback(get(object))
                .with_state(Arc::new(objects)),
        )
        .await
        .unwrap();
    });

    let (db, control) = open_launcher_db(&root).await;
    let mut bot = controller("bot", baked, registry, control.clone(), &root);
    wait_for_bot_ready(&mut bot).await;
    let old_pid = bot.running.as_ref().unwrap().child.id().unwrap();
    let stamp = now();
    let mut recorded = fresh_observation(stamp);
    control
        .running("api", None, recorded.clone(), stamp)
        .await
        .unwrap();
    // The stored observation can come from a previous container. Make the
    // shared admission check pass so only the live controller ABI can refuse.
    recorded.base_abi = TRIXIE.into();
    control.running("bot", None, recorded, stamp).await.unwrap();
    compatible_control(&control, &candidate, stamp)
        .await
        .unwrap();
    control
        .checked("bot", "latest", Some(candidate.clone()), None, stamp)
        .await
        .unwrap();
    db::request_component_install(&db, "bot", &candidate.digest, stamp)
        .await
        .unwrap();

    let reexec = bot.tick().await.unwrap();
    let state = control.component("bot").await.unwrap();
    let staged = tokio::fs::try_exists(&bot.staging).await.unwrap();
    let running_pid = bot.running.as_mut().and_then(|running| {
        if running.child.try_wait().unwrap().is_some() {
            return None;
        }
        running.child.id()
    });
    bot.stop_application().await.unwrap();
    bot.end_idle().await.unwrap();
    server.abort();
    drop((bot, control, db));
    tokio::fs::remove_dir_all(root).await.unwrap();

    assert_eq!(
        state.last_error.as_deref(),
        Some("compatibility: candidate needs a different base runtime ABI")
    );
    assert_eq!(state.state, "failed");
    assert!(state.desired.is_none());
    assert!(!staged);
    assert!(!reexec);
    assert_eq!(running_pid, Some(old_pid));
}

/// Rewrite one recorded observation field, as a launcher of another image
/// would have recorded it.
async fn set_observed(db: &Db, role: &'static str, field: &'static str, value: serde_json::Value) {
    let value = value.to_string();
    db.with_conn(move |conn| {
        conn.execute_bounded(
            &format!(
                "UPDATE component_updates SET observed=json_set(observed,'$.{field}',json(?1)) WHERE component=?2"
            ),
            params![value, role],
            64 * 1024,
        )?;
        Ok(())
    })
    .await
    .unwrap();
}

/// A Trixie API redeployed before the bot must not wait for a migration that
/// the Bookworm bot, which restores its installed release, will never run. A
/// bot runtime that was never recorded keeps that installed release too.
#[tokio::test]
async fn api_judges_bot_built_in_restore_by_the_bot_container_abi() {
    let root = std::env::temp_dir().join(format!("bot-abi-{:032x}", rand::random::<u128>()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let baked = executable(&root, "baked-api").await;
    let (db, control) = open_launcher_db(&root).await;
    let stamp = 1_700_000_000;
    control
        .running("bot", None, fresh_observation(stamp), stamp)
        .await
        .unwrap();
    let older = db::CORE_SCHEMA_VERSION - 1;
    installed_state(&db, release_at("bot", 'c', older)).await;
    set_core_schema(&db, older).await;
    for (bot_abi, bot_migrates) in [
        ("debian-bookworm-amd64", false),
        ("", false),
        ("unknown", false),
        (TRIXIE, true),
    ] {
        set_observed(&db, "bot", "base_abi", json!(bot_abi)).await;
        let registry = Registry::new("http://127.0.0.1:9").unwrap();
        let mut api = controller("api", baked.clone(), registry, control.clone(), &root);
        api.base_abi = TRIXIE.into();
        let state = control.component("api").await.unwrap();
        assert!(state.installed.is_none());
        let result = api.restore(&state).await;
        if bot_migrates {
            result.unwrap();
            assert!(api.core_migration_wait.is_some(), "{bot_abi:?}");
        } else {
            let error = format!("{:#}", result.unwrap_err());
            assert!(
                error.contains("baked application cannot open database; use owner recovery"),
                "{bot_abi:?}: {error}"
            );
            assert!(api.core_migration_wait.is_none(), "{bot_abi:?}");
        }
        assert!(api.running.is_none(), "{bot_abi:?}");
        api.end_idle().await.unwrap();
    }
    drop((control, db));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

/// Only a Trixie container supersedes an installed Bookworm release. A
/// Bookworm container refuses an installed Trixie release even when its
/// built-in application fits, so moving back leaves the service stopped.
#[tokio::test]
async fn bookworm_container_refuses_an_installed_trixie_release() {
    let root = std::env::temp_dir().join(format!("bookworm-back-{:032x}", rand::random::<u128>()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let baked = executable(&root, "baked-bot").await;
    let (db, control) = open_launcher_db(&root).await;
    let schema = control.schema_version().await.unwrap();
    assert_eq!(schema, db::CORE_SCHEMA_VERSION);
    control
        .running("bot", None, fresh_observation(1), 1)
        .await
        .unwrap();
    let mut release = release_at("bot", 'c', schema);
    release.base_abi = TRIXIE.into();
    let state = installed_state(&db, release.clone()).await;
    let registry = Registry::new("http://127.0.0.1:9").unwrap();
    let mut bot = controller("bot", baked, registry, control.clone(), &root);
    assert_eq!(bot.base_abi, "debian-bookworm-amd64");
    let error = format!("{:#}", bot.restore(&state).await.unwrap_err());
    assert!(
        error.contains("installed application requires a different base ABI"),
        "{error}"
    );
    assert!(bot.running.is_none());
    let state = control.component("bot").await.unwrap();
    assert_eq!(state.installed, Some(release));
    bot.end_idle().await.unwrap();
    drop((bot, control, db));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

/// The built-in Trixie API replaces an installed Bookworm API only when the
/// guild stores, which the bot migrates, are at its guild schema. Redeployed
/// before the bot, it keeps serving from the installed API instead.
#[tokio::test]
async fn trixie_api_keeps_installed_bookworm_api_until_the_bot_records_its_guild_schema() {
    let root =
        std::env::temp_dir().join(format!("trixie-api-guild-{:032x}", rand::random::<u128>()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let baked = executable(&root, "baked-api").await;
    let installed = executable(&root, "installed-api").await;
    let mut objects = HashMap::new();
    let mut release = image(
        &mut objects,
        "api",
        &tokio::fs::read(installed).await.unwrap(),
    );
    release.min_schema = db::CORE_SCHEMA_VERSION;
    release.max_schema = db::CORE_SCHEMA_VERSION;
    release.result_schema = db::CORE_SCHEMA_VERSION;
    release.upgrade.as_mut().unwrap().guild_schema = db::guild_data::SCHEMA_VERSION;
    assert_eq!(release.base_abi, "debian-bookworm-amd64");
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new()
                .fallback(get(object))
                .with_state(Arc::new(objects)),
        )
        .await
        .unwrap();
    });
    let (db, control) = open_launcher_db(&root).await;
    let stamp = now();
    for role in ["bot", "api"] {
        control
            .running(role, None, fresh_observation(stamp), stamp)
            .await
            .unwrap();
    }
    let state = installed_state(&db, release.clone()).await;
    // The core schemas match; the Trixie image's guild schema is newer.
    let newer_guild = db::guild_data::SCHEMA_VERSION + 1;
    let trixie_api = || {
        let mut api = controller(
            "api",
            baked.clone(),
            Registry::new(&base).unwrap(),
            control.clone(),
            &root,
        );
        api.base_abi = TRIXIE.into();
        api.baked_compatibility.guild = newer_guild;
        api
    };
    let mut api = trixie_api();
    api.restore(&state).await.unwrap();
    let running = api.running.as_ref().expect("installed API restarted");
    assert_eq!(
        running.release.as_ref().map(|release| &release.digest),
        Some(&release.digest)
    );
    api.stop_application().await.unwrap();
    api.end_idle().await.unwrap();

    // Once the bot records the newer guild schema, the built-in API fits.
    set_observed(&db, "bot", "guild_schema", json!(newer_guild)).await;
    let mut api = trixie_api();
    api.restore(&state).await.unwrap();
    let running = api.running.as_ref().expect("built-in API started");
    assert_eq!(running.path, baked);
    assert!(running.release.is_none());
    api.stop_application().await.unwrap();
    api.end_idle().await.unwrap();
    server.abort();
    drop((api, control, db));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

#[tokio::test]
async fn trixie_container_replaces_installed_bookworm_release_with_built_in() {
    let root = std::env::temp_dir().join(format!("trixie-restore-{:032x}", rand::random::<u128>()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let baked = executable(&root, "baked-bot").await;
    let installed = executable(&root, "installed-bot").await;
    let mut objects = HashMap::new();
    let mut release = image(
        &mut objects,
        "bot",
        &tokio::fs::read(installed).await.unwrap(),
    );
    release.min_schema = db::CORE_SCHEMA_VERSION;
    release.max_schema = db::CORE_SCHEMA_VERSION;
    release.result_schema = db::CORE_SCHEMA_VERSION;
    release.upgrade.as_mut().unwrap().guild_schema = db::guild_data::SCHEMA_VERSION;
    assert_eq!(release.base_abi, "debian-bookworm-amd64");
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let registry = Registry::new(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new()
                .fallback(get(object))
                .with_state(Arc::new(objects)),
        )
        .await
        .unwrap();
    });
    let db = Db::open(&root.join("core.db"), 2).unwrap();
    let control = UpdateControl::from_application(&db);
    let mut bot = controller("bot", baked.clone(), registry, control.clone(), &root);
    wait_for_bot_ready(&mut bot).await;
    let seen = control.component("bot").await.unwrap().observed.unwrap();
    control.running("api", None, seen, now()).await.unwrap();
    control
        .checked("bot", "latest", Some(release.clone()), None, now())
        .await
        .unwrap();
    db::request_component_install(&db, "bot", &release.digest, now())
        .await
        .unwrap();
    bot.tick().await.unwrap();
    wait_for_bot_ready(&mut bot).await;
    let state = control.component("bot").await.unwrap();
    assert_eq!(state.installed.unwrap().digest, release.digest);

    // A Trixie image whose built-in application cannot open this database
    // keeps the installed Bookworm application, which still runs there.
    let mut bot = reopen_supervisor(bot).await;
    bot.base_abi = "debian-trixie-amd64".into();
    bot.baked_compatibility.core = db::CORE_SCHEMA_VERSION - 1;
    bot.tick().await.unwrap();
    let running = bot.running.as_ref().expect("installed release restarted");
    assert_eq!(
        running.release.as_ref().map(|release| &release.digest),
        Some(&release.digest)
    );
    wait_for_bot_ready(&mut bot).await;

    // With a fitting built-in application, the Trixie image replaces the
    // Bookworm one, which cannot check for Trixie releases.
    let mut bot = reopen_supervisor(bot).await;
    bot.base_abi = "debian-trixie-amd64".into();
    bot.tick().await.unwrap();
    let running = bot.running.as_ref().expect("built-in application started");
    assert_eq!(running.path, baked);
    assert!(running.release.is_none());
    wait_for_bot_ready(&mut bot).await;
    let state = control.component("bot").await.unwrap();
    assert!(state.installed.is_none(), "{:?}", state.installed);
    assert_eq!(state.observed.unwrap().base_abi, "debian-trixie-amd64");
    bot.stop_application().await.unwrap();
    bot.end_idle().await.unwrap();
    server.abort();
    drop((bot, db));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

#[tokio::test]
async fn rejected_token_marker_survives_launcher_restart_during_hold() {
    let (root, db, mut bot, candidate, server) =
        independent_exiting_bot(jmodguard::launcher_child::DISCORD_TOKEN_REJECTED_EXIT_CODE).await;
    bot.tick().await.unwrap();
    assert!(
        bot.restart.auth_admission == AuthAdmission::Held,
        "desired candidate must be inside the hold"
    );
    assert!(bot.running.is_none());
    assert_eq!(
        bot.control
            .rejected_candidate_digest("bot")
            .await
            .unwrap()
            .as_deref(),
        Some(candidate.digest.as_str())
    );
    // The hold clock is process-local. Reopening during the hold is the restart.
    let mut bot = reopen_supervisor(bot).await;
    assert!(bot.restart.auth_admission == AuthAdmission::Allowed);
    assert!(bot.restart.auth_retry_at.is_none());
    tokio::fs::remove_file(root.join("exit-code-desired-bot"))
        .await
        .unwrap();
    bot.tick().await.unwrap();
    assert_eq!(
        bot.running
            .as_ref()
            .unwrap()
            .release
            .as_ref()
            .unwrap()
            .digest,
        candidate.digest,
        "restart during the hold must start the desired candidate"
    );
    wait_for_bot_ready(&mut bot).await;
    assert_eq!(
        independent_exit_starts(&root).await,
        ["desired-bot.start", "desired-bot.start"],
        "restart must not start the installed or baked bot"
    );
    assert!(
        bot.control
            .rejected_candidate_digest("bot")
            .await
            .unwrap()
            .is_none(),
        "readiness clears the rejected-candidate marker"
    );
    bot.stop_application().await.unwrap();
    bot.end_idle().await.unwrap();
    server.abort();
    drop((bot, db));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

#[tokio::test]
async fn cleared_rejected_token_selection_is_not_revived_after_restart() {
    let (root, db, mut bot, candidate, server) =
        independent_exiting_bot(jmodguard::launcher_child::DISCORD_TOKEN_REJECTED_EXIT_CODE).await;
    bot.tick().await.unwrap();
    assert!(bot.restart.auth_admission == AuthAdmission::Held);
    bot.control
        .failed("bot", &candidate, "selection cleared")
        .await
        .unwrap();
    assert!(
        bot.control
            .rejected_candidate_digest("bot")
            .await
            .unwrap()
            .is_none(),
        "clearing the selection removes the rejected-candidate marker"
    );
    let installed = bot
        .control
        .component("bot")
        .await
        .unwrap()
        .installed
        .unwrap();
    let mut bot = reopen_supervisor(bot).await;
    assert!(bot.restart.auth_admission == AuthAdmission::Allowed);
    assert!(bot.restart.auth_retry_at.is_none());
    bot.tick().await.unwrap();
    assert_eq!(
        bot.running
            .as_ref()
            .unwrap()
            .release
            .as_ref()
            .unwrap()
            .digest,
        installed.digest,
        "a cleared selection must not revive the rejected candidate"
    );
    assert_ne!(installed.digest, candidate.digest);
    wait_for_bot_ready(&mut bot).await;
    assert_eq!(
        independent_exit_starts(&root).await,
        ["desired-bot.start", "installed-bot.start"]
    );
    bot.stop_application().await.unwrap();
    bot.end_idle().await.unwrap();
    server.abort();
    drop((bot, db));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

#[tokio::test]
async fn coordinated_upgrade_clears_rejected_token_marker() {
    let (root, db, mut bot, candidate, server) =
        independent_exiting_bot(jmodguard::launcher_child::DISCORD_TOKEN_REJECTED_EXIT_CODE).await;
    bot.tick().await.unwrap();
    assert_eq!(
        bot.control
            .rejected_candidate_digest("bot")
            .await
            .unwrap()
            .as_deref(),
        Some(candidate.digest.as_str())
    );
    let error = bot.pair("absent-upgrade").await.unwrap_err();
    assert!(
        error.to_string().contains("no coordinated upgrade"),
        "{error:#}"
    );
    assert!(
        bot.control
            .rejected_candidate_digest("bot")
            .await
            .unwrap()
            .is_none(),
        "a coordinated upgrade drops the rejected-candidate marker"
    );
    bot.end_idle().await.unwrap();
    server.abort();
    drop((bot, db));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

#[tokio::test]
async fn transient_rejected_candidate_lookup_is_retried() {
    let (root, db, mut bot, candidate, server) =
        independent_exiting_bot(jmodguard::launcher_child::DISCORD_TOKEN_REJECTED_EXIT_CODE).await;
    bot.tick().await.unwrap();
    assert_eq!(
        bot.control
            .rejected_candidate_digest("bot")
            .await
            .unwrap()
            .as_deref(),
        Some(candidate.digest.as_str())
    );
    let mut bot = reopen_supervisor(bot).await;
    bot.fail_rejected_lookups = 1;
    let error = bot.tick().await.unwrap_err();
    assert!(
        format!("{error:#}").contains("rejected-candidate lookup failed"),
        "{error:#}"
    );
    assert!(
        bot.rejection_lookup == RejectionLookup::Unread,
        "a failed lookup must be retried on the next tick"
    );
    assert_eq!(
        bot.control
            .rejected_candidate_digest("bot")
            .await
            .unwrap()
            .as_deref(),
        Some(candidate.digest.as_str())
    );
    tokio::fs::remove_file(root.join("exit-code-desired-bot"))
        .await
        .unwrap();
    bot.tick().await.unwrap();
    assert_eq!(
        bot.running
            .as_ref()
            .unwrap()
            .release
            .as_ref()
            .unwrap()
            .digest,
        candidate.digest,
        "the saved candidate must start after the lookup recovers"
    );
    wait_for_bot_ready(&mut bot).await;
    assert_eq!(
        independent_exit_starts(&root).await,
        ["desired-bot.start", "desired-bot.start"]
    );
    bot.stop_application().await.unwrap();
    bot.end_idle().await.unwrap();
    server.abort();
    drop((bot, db));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

#[tokio::test]
async fn second_token_rejection_after_restart_keeps_candidate() {
    let (root, db, mut bot, candidate, server) =
        independent_exiting_bot(jmodguard::launcher_child::DISCORD_TOKEN_REJECTED_EXIT_CODE).await;
    bot.tick().await.unwrap();
    let mut bot = reopen_supervisor(bot).await;
    bot.tick().await.unwrap();
    if bot.running.is_some() {
        bot.running.as_mut().unwrap().child.wait().await.unwrap();
        bot.tick().await.unwrap();
    }
    assert!(bot.restart.auth_admission == AuthAdmission::Held);
    assert!(bot.running.is_none());
    assert_eq!(
        bot.control
            .rejected_candidate_digest("bot")
            .await
            .unwrap()
            .as_deref(),
        Some(candidate.digest.as_str()),
        "a second token rejection must keep the saved candidate"
    );
    assert_eq!(
        bot.control
            .component("bot")
            .await
            .unwrap()
            .desired
            .unwrap()
            .digest,
        candidate.digest
    );
    tokio::fs::remove_file(root.join("exit-code-desired-bot"))
        .await
        .unwrap();
    expire_auth_hold(&mut bot.restart);
    bot.tick().await.unwrap();
    assert_eq!(
        bot.running
            .as_ref()
            .unwrap()
            .release
            .as_ref()
            .unwrap()
            .digest,
        candidate.digest,
        "the timed retry must start the candidate, not the installed or baked bot"
    );
    wait_for_bot_ready(&mut bot).await;
    assert_eq!(
        independent_exit_starts(&root).await,
        [
            "desired-bot.start",
            "desired-bot.start",
            "desired-bot.start"
        ]
    );
    bot.stop_application().await.unwrap();
    bot.end_idle().await.unwrap();
    server.abort();
    drop((bot, db));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

#[tokio::test]
async fn recovered_candidate_non_auth_exit_rolls_back() {
    let (root, db, mut bot, candidate, server) =
        independent_exiting_bot(jmodguard::launcher_child::DISCORD_TOKEN_REJECTED_EXIT_CODE).await;
    bot.tick().await.unwrap();
    let installed = bot
        .control
        .component("bot")
        .await
        .unwrap()
        .installed
        .unwrap();
    let mut bot = reopen_supervisor(bot).await;
    publish_exit_code(root.join("exit-code-desired-bot"), 7).await;
    bot.tick().await.unwrap();
    if bot.running.as_ref().is_some_and(|child| {
        child
            .release
            .as_ref()
            .is_some_and(|release| release.digest == candidate.digest)
    }) {
        bot.running.as_mut().unwrap().child.wait().await.unwrap();
        bot.tick().await.unwrap();
    }
    assert_eq!(
        bot.running
            .as_ref()
            .unwrap()
            .release
            .as_ref()
            .unwrap()
            .digest,
        installed.digest,
        "a non-auth exit after a recovered spawn must roll back"
    );
    assert!(
        bot.control
            .component("bot")
            .await
            .unwrap()
            .desired
            .is_none()
    );
    assert!(
        bot.control
            .rejected_candidate_digest("bot")
            .await
            .unwrap()
            .is_none()
    );
    wait_for_bot_ready(&mut bot).await;
    assert_eq!(
        independent_exit_starts(&root).await,
        [
            "desired-bot.start",
            "desired-bot.start",
            "installed-bot.start"
        ]
    );
    bot.stop_application().await.unwrap();
    bot.end_idle().await.unwrap();
    server.abort();
    drop((bot, db));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

#[tokio::test]
async fn recovered_candidate_readiness_timeout_rolls_back() {
    let (root, db, mut bot, candidate, server) =
        independent_exiting_bot(jmodguard::launcher_child::DISCORD_TOKEN_REJECTED_EXIT_CODE).await;
    bot.tick().await.unwrap();
    let installed = bot
        .control
        .component("bot")
        .await
        .unwrap()
        .installed
        .unwrap();
    let mut bot = reopen_supervisor(bot).await;
    tokio::fs::remove_file(root.join("exit-code-desired-bot"))
        .await
        .unwrap();
    tokio::fs::write(root.join("hold-desired-bot-ready"), "")
        .await
        .unwrap();
    bot.tick().await.unwrap();
    assert_eq!(
        bot.running
            .as_ref()
            .unwrap()
            .release
            .as_ref()
            .unwrap()
            .digest,
        candidate.digest
    );
    let elapsed = READY_TIMEOUT + Duration::from_secs(1);
    let child = bot.running.as_mut().unwrap();
    child.started_at -= elapsed.as_secs() as i64;
    child.started -= elapsed;
    bot.tick().await.unwrap();
    assert_eq!(
        bot.running
            .as_ref()
            .unwrap()
            .release
            .as_ref()
            .unwrap()
            .digest,
        installed.digest,
        "a readiness timeout after a recovered spawn must roll back"
    );
    assert!(
        bot.control
            .component("bot")
            .await
            .unwrap()
            .desired
            .is_none()
    );
    assert!(
        bot.control
            .rejected_candidate_digest("bot")
            .await
            .unwrap()
            .is_none()
    );
    wait_for_bot_ready(&mut bot).await;
    assert_eq!(
        independent_exit_starts(&root).await,
        [
            "desired-bot.start",
            "desired-bot.start",
            "installed-bot.start"
        ]
    );
    bot.stop_application().await.unwrap();
    bot.end_idle().await.unwrap();
    server.abort();
    drop((bot, db));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

#[tokio::test]
async fn failed_rejected_marker_write_is_retried_before_restart() {
    let (root, db, mut bot, candidate, server) = independent_exiting_bot_prepared(
        jmodguard::launcher_child::DISCORD_TOKEN_REJECTED_EXIT_CODE,
        |bot| bot.fail_rejected_candidate_write = true,
    )
    .await;
    bot.tick().await.unwrap();
    assert!(bot.restart.auth_admission == AuthAdmission::Held);
    assert!(bot.running.is_none());
    assert!(
        bot.control
            .rejected_candidate_digest("bot")
            .await
            .unwrap()
            .is_none(),
        "a failed marker write leaves the candidate unsaved"
    );
    bot.fail_rejected_candidate_write = false;
    bot.tick().await.unwrap();
    assert!(bot.restart.auth_admission == AuthAdmission::Held);
    assert!(bot.running.is_none());
    assert_eq!(
        bot.control
            .rejected_candidate_digest("bot")
            .await
            .unwrap()
            .as_deref(),
        Some(candidate.digest.as_str()),
        "the next poll must save the marker while the hold is still active"
    );
    let mut bot = reopen_supervisor(bot).await;
    tokio::fs::remove_file(root.join("exit-code-desired-bot"))
        .await
        .unwrap();
    bot.tick().await.unwrap();
    assert_eq!(
        bot.running
            .as_ref()
            .unwrap()
            .release
            .as_ref()
            .unwrap()
            .digest,
        candidate.digest
    );
    bot.stop_application().await.unwrap();
    bot.end_idle().await.unwrap();
    server.abort();
    drop((bot, db));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

#[tokio::test]
async fn installed_running_receipt_keeps_rejected_candidate() {
    let (root, db, mut bot, candidate, server) =
        independent_exiting_bot(jmodguard::launcher_child::DISCORD_TOKEN_REJECTED_EXIT_CODE).await;
    bot.tick().await.unwrap();
    let state = bot.control.component("bot").await.unwrap();
    let installed = state.installed.clone().unwrap();
    let seen = state.observed.clone().unwrap();
    bot.control
        .running("bot", Some(installed.clone()), seen, now())
        .await
        .unwrap();
    assert_eq!(
        bot.control
            .rejected_candidate_digest("bot")
            .await
            .unwrap()
            .as_deref(),
        Some(candidate.digest.as_str()),
        "a running receipt for the installed release must keep the saved candidate"
    );
    assert_eq!(
        bot.control
            .component("bot")
            .await
            .unwrap()
            .desired
            .unwrap()
            .digest,
        candidate.digest
    );
    let mut bot = reopen_supervisor(bot).await;
    tokio::fs::remove_file(root.join("exit-code-desired-bot"))
        .await
        .unwrap();
    bot.tick().await.unwrap();
    assert_eq!(
        bot.running
            .as_ref()
            .unwrap()
            .release
            .as_ref()
            .unwrap()
            .digest,
        candidate.digest
    );
    bot.stop_application().await.unwrap();
    bot.end_idle().await.unwrap();
    server.abort();
    drop((bot, db));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

#[tokio::test]
async fn selection_change_away_and_back_does_not_revive_rejected_candidate() {
    let (root, db, mut bot, candidate, server) =
        independent_exiting_bot(jmodguard::launcher_child::DISCORD_TOKEN_REJECTED_EXIT_CODE).await;
    bot.tick().await.unwrap();
    let installed = bot
        .control
        .component("bot")
        .await
        .unwrap()
        .installed
        .unwrap();
    let mut bytes = tokio::fs::read(root.join("desired-bot")).await.unwrap();
    bytes.push(0);
    let mut objects = HashMap::new();
    let mut other = image(&mut objects, "bot", &bytes);
    other.min_schema = db::CORE_SCHEMA_VERSION;
    other.max_schema = db::CORE_SCHEMA_VERSION;
    other.result_schema = db::CORE_SCHEMA_VERSION;
    other.upgrade.as_mut().unwrap().guild_schema = db::guild_data::SCHEMA_VERSION;
    bot.control
        .checked("bot", "latest", Some(other.clone()), None, now())
        .await
        .unwrap();
    db::request_component_install(&db, "bot", &other.digest, now())
        .await
        .unwrap();
    assert!(
        bot.control
            .rejected_candidate_digest("bot")
            .await
            .unwrap()
            .is_none(),
        "selecting a different release clears the saved candidate"
    );
    bot.control
        .checked("bot", "latest", Some(candidate.clone()), None, now())
        .await
        .unwrap();
    db::request_component_install(&db, "bot", &candidate.digest, now())
        .await
        .unwrap();
    assert!(
        bot.control
            .rejected_candidate_digest("bot")
            .await
            .unwrap()
            .is_none(),
        "selecting the rejected release again must not restore its marker"
    );
    tokio::fs::write(root.join("hold-installed-bot-ready"), "")
        .await
        .unwrap();
    tokio::fs::remove_file(root.join("exit-code-desired-bot"))
        .await
        .unwrap();
    let mut bot = reopen_supervisor(bot).await;
    bot.tick().await.unwrap();
    assert_eq!(
        bot.running
            .as_ref()
            .unwrap()
            .release
            .as_ref()
            .unwrap()
            .digest,
        installed.digest,
        "without the marker, restart restores the installed release first"
    );
    assert!(
        bot.control
            .rejected_candidate_digest("bot")
            .await
            .unwrap()
            .is_none()
    );
    tokio::time::timeout(
        Duration::from_secs(5),
        wait_for_publication(&root, || child_start_count(&root, "installed-bot") > 0),
    )
    .await
    .expect("installed child did not record its start");
    assert_eq!(
        independent_exit_starts(&root).await,
        ["desired-bot.start", "installed-bot.start"]
    );
    bot.stop_application().await.unwrap();
    bot.end_idle().await.unwrap();
    server.abort();
    drop((bot, db));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

async fn exiting_bot_with_alternate() -> (
    PathBuf,
    Db,
    Supervisor,
    ComponentRelease,
    ComponentRelease,
    tokio::task::JoinHandle<()>,
) {
    let root = std::env::temp_dir().join(format!(
        "rejected-alternate-{:032x}",
        rand::random::<u128>()
    ));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let baked = executable(&root, "baked-bot").await;
    let installed_path = executable(&root, "installed-bot").await;
    let desired_path = executable(&root, "desired-bot").await;
    let alternate_path = executable(&root, "other-bot").await;
    let mut objects = HashMap::new();
    let mut releases = Vec::new();
    for path in [installed_path, desired_path, alternate_path] {
        let mut release = image(&mut objects, "bot", &tokio::fs::read(path).await.unwrap());
        release.min_schema = db::CORE_SCHEMA_VERSION;
        release.max_schema = db::CORE_SCHEMA_VERSION;
        release.result_schema = db::CORE_SCHEMA_VERSION;
        release.upgrade.as_mut().unwrap().guild_schema = db::guild_data::SCHEMA_VERSION;
        releases.push(release);
    }
    let alternate = releases.pop().unwrap();
    let candidate = releases.pop().unwrap();
    let installed = releases.pop().unwrap();
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let registry = Registry::new(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new()
                .fallback(get(object))
                .with_state(Arc::new(objects)),
        )
        .await
        .unwrap();
    });
    let db = Db::open(&root.join("core.db"), 2).unwrap();
    let control = UpdateControl::from_application(&db);
    let mut bot = controller("bot", baked, registry, control.clone(), &root);
    wait_for_bot_ready(&mut bot).await;
    let seen = control.component("bot").await.unwrap().observed.unwrap();
    control.running("api", None, seen, now()).await.unwrap();
    control
        .checked("bot", "latest", Some(installed.clone()), None, now())
        .await
        .unwrap();
    db::request_component_install(&db, "bot", &installed.digest, now())
        .await
        .unwrap();
    bot.tick().await.unwrap();
    wait_for_bot_ready(&mut bot).await;
    control
        .checked("bot", "latest", Some(candidate.clone()), None, now())
        .await
        .unwrap();
    db::request_component_install(&db, "bot", &candidate.digest, now())
        .await
        .unwrap();
    publish_exit_code(
        root.join("exit-code-desired-bot"),
        jmodguard::launcher_child::DISCORD_TOKEN_REJECTED_EXIT_CODE,
    )
    .await;
    tokio::fs::write(root.join("events"), "").await.unwrap();
    bot.tick().await.unwrap();
    // The candidate exits 78 as soon as it starts. This tick can leave that
    // child running, or settle_exited_child can already have held it and
    // cleared `running`.
    if let Some(child) = bot.running.as_mut() {
        assert_eq!(
            child.release.as_ref().unwrap().digest,
            candidate.digest,
            "the immediate exit must belong to the desired candidate"
        );
        child.child.wait().await.unwrap();
    } else {
        assert!(
            bot.restart.auth_admission == AuthAdmission::Held,
            "a settled token exit must be inside the rejected-token hold"
        );
        assert!(bot.restart_intent == RestartIntent::Stopped);
        let recorded = bot.rejected_candidate.clone().or_else(|| {
            bot.restart_target
                .as_ref()
                .and_then(|target| target.release.clone())
        });
        assert_eq!(
            recorded.expect("held exit recorded the candidate").digest,
            candidate.digest
        );
        let events = tokio::fs::read_to_string(root.join("events"))
            .await
            .unwrap();
        assert!(
            !events.lines().any(|line| line.ends_with(".ready")),
            "an immediate token rejection must not publish readiness"
        );
    }
    (root, db, bot, candidate, alternate, server)
}

#[tokio::test]
async fn rejected_marker_tracks_the_candidate_digest() {
    let (root, db, mut bot, candidate, alternate, server) = exiting_bot_with_alternate().await;
    bot.tick().await.unwrap();
    assert_eq!(
        bot.persisted_candidate_digest.as_deref(),
        Some(candidate.digest.as_str())
    );
    tokio::fs::remove_file(root.join("exit-code-desired-bot"))
        .await
        .unwrap();
    tokio::fs::write(root.join("hold-desired-bot-ready"), "")
        .await
        .unwrap();
    expire_auth_hold(&mut bot.restart);
    bot.tick().await.unwrap();
    assert_eq!(
        bot.running
            .as_ref()
            .unwrap()
            .release
            .as_ref()
            .unwrap()
            .digest,
        candidate.digest
    );
    assert!(bot.rejected_candidate.is_none());
    assert_eq!(
        bot.persisted_candidate_digest.as_deref(),
        Some(candidate.digest.as_str()),
        "starting the saved candidate must not forget which digest was saved"
    );
    bot.stop_application().await.unwrap();
    bot.control
        .checked("bot", "latest", Some(alternate.clone()), None, now())
        .await
        .unwrap();
    db::request_component_install(&db, "bot", &alternate.digest, now())
        .await
        .unwrap();
    assert!(
        bot.control
            .rejected_candidate_digest("bot")
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        bot.persisted_candidate_digest.as_deref(),
        Some(candidate.digest.as_str())
    );
    publish_exit_code(
        root.join("exit-code-other-bot"),
        jmodguard::launcher_child::DISCORD_TOKEN_REJECTED_EXIT_CODE,
    )
    .await;
    let state = bot.control.component("bot").await.unwrap();
    bot.standby = Some(bot.installed_fallback(&state).await.unwrap());
    let registry = bot.registry.clone();
    let staging = bot.staging.clone();
    let path = stage(
        &registry,
        &alternate,
        "jmodguard-bot",
        &staging,
        StageTrust::NewInstall,
    )
    .await
    .unwrap();
    bot.start(&path, &alternate.source_sha, Some(alternate.clone()))
        .await
        .unwrap();
    bot.running.as_mut().unwrap().child.wait().await.unwrap();
    bot.tick().await.unwrap();
    assert!(bot.restart.auth_admission == AuthAdmission::Held);
    assert_eq!(
        bot.control
            .rejected_candidate_digest("bot")
            .await
            .unwrap()
            .as_deref(),
        Some(alternate.digest.as_str()),
        "a rejection of a different release must replace the saved digest"
    );
    assert_eq!(
        bot.persisted_candidate_digest.as_deref(),
        Some(alternate.digest.as_str())
    );
    let mut bot = reopen_supervisor(bot).await;
    tokio::fs::remove_file(root.join("exit-code-other-bot"))
        .await
        .unwrap();
    bot.tick().await.unwrap();
    assert_eq!(
        bot.running
            .as_ref()
            .unwrap()
            .release
            .as_ref()
            .unwrap()
            .digest,
        alternate.digest,
        "restart must start the replacement candidate, not the installed bot"
    );
    assert!(
        !independent_exit_starts(&root)
            .await
            .iter()
            .any(|line| line == "installed-bot.start" || line == "baked-bot.start")
    );
    bot.stop_application().await.unwrap();
    bot.end_idle().await.unwrap();
    server.abort();
    drop((bot, db));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

#[tokio::test]
async fn selected_auth_rejection_survives_legacy_readiness_deadline() {
    for restored in [false, true] {
        for after_ready in [false, true] {
            let (root, db, mut bot, _, server) = selected_exiting_bot(
                jmodguard::launcher_child::DISCORD_TOKEN_REJECTED_EXIT_CODE,
                restored,
                after_ready,
                |_| {},
            )
            .await;
            let before = bot.control.component("bot").await.unwrap();
            let starts = independent_exit_starts(&root).await;
            let ready_file = bot.running.as_ref().map(|child| child.ready_file.clone());
            let elapsed = READY_TIMEOUT + Duration::from_secs(1);
            if let Some(child) = bot.running.as_mut() {
                // Advance both child ages beyond the historical 120s deadline.
                child.started_at -= elapsed.as_secs() as i64;
                child.started -= elapsed;
            } else {
                assert!(
                    bot.restart.auth_admission == AuthAdmission::Held,
                    "an already settled token exit must be held"
                );
            }
            assert!(!bot.tick().await.unwrap());
            assert!(bot.restart.auth_admission == AuthAdmission::Held);
            // Advance the hold clock by the same interval, still before fallback retry.
            if ready_file.is_some() {
                bot.restart.auth_retry_at = bot.restart.auth_retry_at.map(|at| at - elapsed);
            }
            for _ in 0..3 {
                assert!(!bot.tick().await.unwrap());
                assert!(bot.running.is_none());
                assert!(bot.restart.auth_admission == AuthAdmission::Held);
            }
            let after = bot.control.component("bot").await.unwrap();
            assert_eq!(after.installed, before.installed);
            assert_eq!(after.desired, before.desired);
            assert_eq!(after.state, before.state);
            assert_eq!(after.last_error, before.last_error);
            assert_eq!(independent_exit_starts(&root).await, starts);
            if let Some(ready_file) = ready_file {
                assert!(!ready_file.exists(), "hold must not fabricate readiness");
            } else {
                let events = tokio::fs::read_to_string(root.join("events"))
                    .await
                    .unwrap();
                assert!(
                    !events.lines().any(|line| line.ends_with(".ready")),
                    "hold must not fabricate readiness"
                );
            }
            bot.end_idle().await.unwrap();
            server.abort();
            let _ = server.await;
            drop((bot, db));
            tokio::fs::remove_dir_all(root).await.unwrap();
        }
    }
}

#[tokio::test]
async fn selected_auth_hold_requires_capable_launcher_before_spawn() {
    let root = std::env::temp_dir().join(format!("auth-admission-{:032x}", rand::random::<u128>()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let (db, control) = open_launcher_db(&root).await;
    let mut bot = offline_controller("bot", control, &root);
    let release = release_at("bot", 'c', db::CORE_SCHEMA_VERSION);
    for revision in 0..7 {
        bot.launcher_revision = revision;
        // A nonexistent executable ensures rejection occurs at admission, before spawn.
        let error = bot
            .start(
                &root.join("must-not-start"),
                &release.source_sha,
                Some(release.clone()),
            )
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("launcher update required before application start"),
            "{error:#}"
        );
        assert!(bot.running.is_none());
    }
    drop((bot, db));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

#[tokio::test]
async fn baked_auth_rejection_after_ready_is_held() {
    let root = std::env::temp_dir().join(format!("baked-auth-{:032x}", rand::random::<u128>()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let child = executable(&root, "baked-bot").await;
    let (db, control) = open_launcher_db(&root).await;
    let mut bot = offline_controller("bot", control, &root);
    bot.start(&child, &"b".repeat(40), None).await.unwrap();
    wait_for_bot_ready(&mut bot).await;
    assert!(bot.running.as_ref().unwrap().release.is_none());
    let ready_file = bot.running.as_ref().unwrap().ready_file.clone();
    assert!(ready_file.exists());
    publish_exit_code(
        root.join("exit-code-baked-bot"),
        jmodguard::launcher_child::DISCORD_TOKEN_REJECTED_EXIT_CODE,
    )
    .await;
    bot.running.as_mut().unwrap().child.wait().await.unwrap();
    for _ in 0..3 {
        assert!(!bot.tick().await.unwrap());
        assert!(bot.restart.auth_admission == AuthAdmission::Held);
        assert!(bot.running.is_none());
    }
    assert!(!ready_file.exists());
    assert_eq!(independent_exit_starts(&root).await, ["baked-bot.start"]);
    bot.end_idle().await.unwrap();
    drop((bot, db));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

fn assert_nothing_staged(root: &std::path::Path, staging: &std::path::Path) {
    assert!(
        !root.join("jmodguard-launcher-next").exists(),
        "handoff must not publish a launcher"
    );
    if staging.exists() {
        assert!(
            std::fs::read_dir(staging).unwrap().next().is_none(),
            "unsigned or refused image must not be staged"
        );
    }
}

async fn serve_objects(
    objects: HashMap<String, Vec<u8>>,
) -> (Registry, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let registry = Registry::new(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new()
                .fallback(get(object))
                .with_state(Arc::new(objects)),
        )
        .await
        .unwrap();
    });
    (registry, server)
}

fn expire_signature(objects: &mut HashMap<String, Vec<u8>>, component: &str, digest: &str) {
    let tag = signature_tag_for_digest(digest).unwrap();
    objects.remove(&tag);
    test_signing().sign(
        objects,
        component,
        digest,
        "2020-01-01T00:00:00Z",
        SigningKeyChoice::Current,
    );
}

#[tokio::test]
async fn required_verifier_launcher_refuses_before_staging_or_selection() {
    for role in ["bot", "api"] {
        for minimum in [
            db::VERIFIER_LAUNCHER_REVISION,
            db::VERIFIER_LAUNCHER_REVISION + 1,
        ] {
            let root = std::env::temp_dir()
                .join(format!("required-verifier-{:032x}", rand::random::<u128>()));
            tokio::fs::create_dir_all(&root).await.unwrap();
            let (db, control) = open_launcher_db(&root).await;
            let mut service = offline_controller(role, control.clone(), &root);
            service.launcher_revision = db::VERIFIER_LAUNCHER_REVISION - 1;
            let mut release = release_at(role, 'c', db::CORE_SCHEMA_VERSION);
            release.launcher.as_mut().unwrap().min_revision = minimum;
            let Err(error) = service.required_launcher(&release, None).await else {
                panic!("required verifier hop must refuse before staging");
            };
            assert_eq!(error.to_string(), db::PRE_VERIFIER_LAUNCHER_HOP_REFUSED);
            assert_nothing_staged(&root, &service.staging);
            assert!(
                control
                    .component(role)
                    .await
                    .unwrap()
                    .desired_launcher
                    .is_none()
            );
            drop((service, control, db));
            tokio::fs::remove_dir_all(root).await.unwrap();
        }
    }
}

#[tokio::test]
async fn revision_eighteen_handoff_does_not_stage_an_unverified_image() {
    for bad in [BadSignature::Unsigned, BadSignature::Wrong] {
        let root = std::env::temp_dir().join(format!("rev18-hop-{:032x}", rand::random::<u128>()));
        tokio::fs::create_dir_all(&root).await.unwrap();
        let (db, control) = open_launcher_db(&root).await;
        let mut objects = HashMap::new();
        let mut release = image(&mut objects, "bot", b"\x7fELFuntrusted");
        release.launcher.as_mut().unwrap().revision = db::VERIFIER_LAUNCHER_REVISION;
        test_signing().damage(&mut objects, "bot", &release.digest, bad);
        store_desired_launcher(&db, "bot", &serde_json::to_string(&release).unwrap()).await;
        let (registry, server) = serve_objects(objects).await;
        let mut bot = controller(
            "bot",
            root.join("baked-bot"),
            registry,
            control.clone(),
            &root,
        );
        bot.launcher_revision = 18;
        let Err(error) = bot.launcher(&control.component("bot").await.unwrap()).await else {
            panic!("pre-verifier handoff must refuse before staging");
        };
        assert_eq!(error.to_string(), db::PRE_VERIFIER_LAUNCHER_HOP_REFUSED);
        assert!(signature_rejection_phrase(&error).is_none());
        assert_nothing_staged(&root, &bot.staging);
        server.abort();
        drop((bot, control, db));
        tokio::fs::remove_dir_all(&root).await.unwrap();
    }
}

#[tokio::test]
async fn revision_nineteen_handoff_refuses_unsigned_and_wrong_signatures() {
    for bad in [BadSignature::Unsigned, BadSignature::Wrong] {
        let root = std::env::temp_dir().join(format!("rev19-hop-{:032x}", rand::random::<u128>()));
        tokio::fs::create_dir_all(&root).await.unwrap();
        let (db, control) = open_launcher_db(&root).await;
        let mut objects = HashMap::new();
        let mut release = image(&mut objects, "bot", b"\x7fELFchecked");
        release.launcher.as_mut().unwrap().revision = db::LAUNCHER_REVISION;
        test_signing().damage(&mut objects, "bot", &release.digest, bad);
        store_desired_launcher(&db, "bot", &serde_json::to_string(&release).unwrap()).await;
        let (registry, server) = serve_objects(objects).await;
        let mut bot = controller(
            "bot",
            root.join("baked-bot"),
            registry,
            control.clone(),
            &root,
        );
        bot.launcher_revision = db::VERIFIER_LAUNCHER_REVISION;
        let Err(error) = bot.launcher(&control.component("bot").await.unwrap()).await else {
            panic!("verifier handoff must refuse an unsigned or wrong signature");
        };
        assert_eq!(error.to_string(), bad.phrase());
        assert_eq!(signature_rejection_phrase(&error), Some(bad.phrase()));
        assert_nothing_staged(&root, &bot.staging);
        server.abort();
        drop((bot, control, db));
        tokio::fs::remove_dir_all(&root).await.unwrap();
    }
}

async fn installed_state(db: &Db, release: ComponentRelease) -> db::ComponentUpdate {
    let role = release.component.clone();
    let stored = serde_json::to_string(&release).unwrap();
    db.with_conn(move |conn| {
        conn.execute_bounded(
            "UPDATE component_updates SET installed=?1,installed_at=1 WHERE component=?2",
            params![stored, release.component],
            128 * 1024,
        )?;
        Ok(())
    })
    .await
    .unwrap();
    db::component_update(db, &role).await.unwrap()
}

async fn boot_repair_refuses(
    db: &Db,
    control: &UpdateControl,
    root: &Path,
    mut release: ComponentRelease,
    objects: HashMap<String, Vec<u8>>,
    phrase: &'static str,
) {
    let schema = control.schema_version().await.unwrap();
    release.min_schema = schema;
    release.max_schema = schema;
    release.result_schema = schema;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let registry = Registry::new(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new()
                .fallback(get(object))
                .with_state(Arc::new(objects)),
        )
        .await
        .unwrap();
    });
    let mut service = controller("bot", root.join("baked"), registry, control.clone(), root);
    installed_state(db, release.clone()).await;
    let error = service.normal().await.unwrap_err();
    assert_eq!(error.to_string(), phrase, "{error:?}");
    assert_eq!(signature_rejection_phrase(&error), Some(phrase));
    assert!(service.running.is_none());
    let mismatch = db::read_boot_mismatch_map(db).await.unwrap();
    assert_eq!(mismatch["bot"].expected.release_id, release.release_id);
    assert_eq!(mismatch["bot"].reason, phrase);
    assert!(mismatch["bot"].running.is_empty());
    assert_eq!(
        control
            .component("bot")
            .await
            .unwrap()
            .installed
            .unwrap()
            .digest,
        release.digest
    );
    server.abort();
}

#[tokio::test]
async fn boot_repair_download_refuses_bad_signatures_before_the_layer() {
    let root = std::env::temp_dir().join(format!("sig-boot-{:032x}", rand::random::<u128>()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let (db, control) = open_launcher_db(&root).await;
    for bad in BadSignature::ALL {
        if matches!(bad, BadSignature::Expired) {
            continue;
        }
        let mut objects = HashMap::new();
        let release = image(&mut objects, "bot", b"\x7fELFboot");
        test_signing().damage(&mut objects, "bot", &release.digest, bad);
        boot_repair_refuses(&db, &control, &root, release, objects, bad.phrase()).await;
    }
    tokio::fs::remove_dir_all(root).await.unwrap();
}

#[tokio::test]
async fn failed_launcher_marker_prevents_repeating_handoffs_for_the_same_digest() {
    const CHILD: &str = "JMODGUARD_FAILED_LAUNCHER_TEST_CHILD";
    let mut objects = HashMap::new();
    let mut release = image(&mut objects, "bot", b"\x7fELFlauncher");
    release.launcher.as_mut().unwrap().min_revision = db::LAUNCHER_REVISION;
    if std::env::var_os(CHILD).is_none() {
        let output = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "controller_tests::failed_launcher_marker_prevents_repeating_handoffs_for_the_same_digest",
            ])
            .env(CHILD, "1")
            .env("JMODGUARD_LAUNCHER_FAILED", &release.digest)
            .env_remove("JMODGUARD_LAUNCHER_RELEASE")
            .output()
            .await
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    let root =
        std::env::temp_dir().join(format!("failed-launcher-{:032x}", rand::random::<u128>()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let (db, control) = open_launcher_db(&root).await;
    let (registry, server) = serve_objects(objects).await;
    let mut service = controller(
        "bot",
        root.join("baked-bot"),
        registry,
        control.clone(),
        &root,
    );
    service.launcher_revision = db::LAUNCHER_REVISION - 1;
    // Recreate the durable state a baked controller can encounter when
    // PID 1 reports a failed installed launcher and no request is pending.
    install_for_outage(&db, &control, &release, now()).await;
    let stored = serde_json::to_string(&release).unwrap();
    db.with_conn(move |conn| {
        conn.execute_bounded(
            "UPDATE component_updates SET installed_launcher=?1 WHERE component='bot'",
            params![stored],
            64 * 1024,
        )?;
        Ok(())
    })
    .await
    .unwrap();

    let state = control.component("bot").await.unwrap();
    assert_eq!(state.installed_launcher.as_ref(), Some(&release));
    assert!(state.desired_launcher.is_none());
    let error = service
        .required_launcher(&release, None)
        .await
        .err()
        .expect("required launcher must refuse");
    assert_eq!(
        error.to_string(),
        "required launcher failed; retry the selected pair from owner recovery"
    );
    assert!(matches!(
        service.launcher(&state).await.unwrap(),
        ControlStep::Proceed
    ));
    assert_nothing_staged(&root, &service.staging);
    assert!(
        control
            .component("bot")
            .await
            .unwrap()
            .desired_launcher
            .is_none()
    );

    // An explicit selection of the same digest permits a retry.
    control
        .select_required_launcher(&release, None)
        .await
        .unwrap();
    let selected = control.component("bot").await.unwrap();
    assert!(matches!(
        service.launcher(&selected).await.unwrap(),
        ControlStep::Reexec
    ));
    let handoff = tokio::fs::read_to_string(root.join("jmodguard-launcher-next"))
        .await
        .unwrap();
    assert_eq!(handoff.lines().nth(2), Some(release.digest.as_str()));
    server.abort();
    drop((service, control, db));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

#[tokio::test]
async fn expired_installed_launcher_handoff_restores_only_the_recorded_release() {
    let root =
        std::env::temp_dir().join(format!("launcher-expired-{:032x}", rand::random::<u128>()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let (db, control) = open_launcher_db(&root).await;
    let baked = executable(&root, "baked").await;
    for role in ["bot", "api"] {
        let mut objects = HashMap::new();
        let release = image(&mut objects, role, b"\x7fELFlauncher");
        expire_signature(&mut objects, role, &release.digest);
        let (registry, server) = serve_objects(objects).await;
        let mut service = controller(role, baked.clone(), registry, control.clone(), &root);
        service.launcher_revision = db::VERIFIER_LAUNCHER_REVISION;
        let mut state = control.component(role).await.unwrap();
        state.desired_launcher = Some(release.clone());
        let error = service
            .launcher(&state)
            .await
            .err()
            .expect("new launcher install must enforce expiry");
        assert_eq!(error.to_string(), crate::signature::EXPIRED_IMAGE_SIGNATURE);
        assert_nothing_staged(&root, &service.staging);
        let stored = serde_json::to_string(&release).unwrap();
        db.with_conn(move |conn| {
            conn.execute_bounded(
                "UPDATE component_updates SET installed_launcher=?1 WHERE component=?2",
                params![stored, role],
                128 * 1024,
            )?;
            Ok(())
        })
        .await
        .unwrap();
        let state = control.component(role).await.unwrap();
        assert!(matches!(
            service
                .launcher(&state)
                .await
                .expect("installed launcher must restore after expiry"),
            ControlStep::Reexec
        ));
        let handoff = tokio::fs::read_to_string(root.join("jmodguard-launcher-next"))
            .await
            .unwrap();
        assert_eq!(handoff.lines().nth(2), Some(release.digest.as_str()));
        assert_eq!(
            tokio::fs::read(handoff.lines().next().unwrap())
                .await
                .unwrap(),
            b"\x7fELFlauncher"
        );
        tokio::fs::remove_file(root.join("jmodguard-launcher-next"))
            .await
            .unwrap();
        tokio::fs::remove_dir_all(&service.staging).await.unwrap();
        server.abort();
    }
    drop((db, control));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

#[tokio::test]
async fn failed_stage_keeps_the_staged_executable_and_no_temporaries() {
    let root = std::env::temp_dir().join(format!("stage-failure-{:032x}", rand::random::<u128>()));
    let mut objects = HashMap::new();
    let installed = image(&mut objects, "bot", b"\x7fELFinstalled");
    let layer_of = |objects: &HashMap<String, Vec<u8>>, release: &ComponentRelease| {
        let manifest: serde_json::Value =
            serde_json::from_slice(&objects[&release.digest]).unwrap();
        manifest["layers"][0]["digest"].as_str().unwrap().to_owned()
    };
    let corrupt = image(&mut objects, "bot", b"\x7fELFcorrupt");
    let layer = objects.get_mut(&layer_of(&objects, &corrupt)).unwrap();
    *layer.last_mut().unwrap() ^= 1;
    let truncated = image(&mut objects, "bot", b"\x7fELFtruncated");
    objects
        .get_mut(&layer_of(&objects, &truncated))
        .unwrap()
        .truncate(512);
    let not_elf = image(&mut objects, "bot", b"#!/bin/sh\n");
    let wrong_inventory = image_with_inventory_hash(
        &mut objects,
        "bot",
        b"\x7fELFcandidate",
        Some(&sha256_hex(b"\x7fELFdifferent")),
    );
    let (registry, server) = serve_objects(objects).await;
    let staging = root.join("staged-bot");
    let target = stage(
        &registry,
        &installed,
        "jmodguard-bot",
        &staging,
        StageTrust::NewInstall,
    )
    .await
    .unwrap();
    let hash = sha256_hex(b"\x7fELFinstalled");
    assert_eq!(target, staging.join(format!("bot-{hash}")));
    let listing = || {
        std::fs::read_dir(&staging)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect::<Vec<_>>()
    };
    for (release, expected) in [
        (corrupt, "blob digest mismatch"),
        (truncated, "blob size mismatch"),
        (not_elf, "invalid linux/amd64 executable"),
        (
            wrong_inventory,
            "executable does not match image file inventory",
        ),
    ] {
        let error = stage(
            &registry,
            &release,
            "jmodguard-bot",
            &staging,
            StageTrust::NewInstall,
        )
        .await
        .unwrap_err();
        assert_eq!(error.to_string(), expected);
        assert_eq!(listing(), [format!("bot-{hash}")], "{expected}");
        assert_eq!(file_sha256(&target).await.unwrap(), hash, "{expected}");
        assert_eq!(
            std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }
    server.abort();
    tokio::fs::remove_dir_all(&root).await.unwrap();
}

#[tokio::test]
async fn expired_signature_blocks_a_fresh_stage_and_still_boot_repairs() {
    let root = std::env::temp_dir().join(format!("sig-expired-{:032x}", rand::random::<u128>()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let binary = executable(&root, "expired-bot").await;
    let bytes = tokio::fs::read(&binary).await.unwrap();
    let (db, control) = open_launcher_db(&root).await;
    let mut objects = HashMap::new();
    let mut release = image(&mut objects, "bot", &bytes);
    expire_signature(&mut objects, "bot", &release.digest);
    let schema = control.schema_version().await.unwrap();
    release.min_schema = schema;
    release.max_schema = schema;
    release.result_schema = schema;
    let (registry, server) = serve_objects(objects).await;
    let mut service = controller("bot", root.join("baked"), registry, control, &root);
    let fresh = stage(
        &service.registry,
        &release,
        "jmodguard-bot",
        &service.staging,
        StageTrust::NewInstall,
    )
    .await
    .unwrap_err();
    assert_eq!(fresh.to_string(), crate::signature::EXPIRED_IMAGE_SIGNATURE);
    assert_eq!(
        signature_rejection_phrase(&fresh),
        Some(crate::signature::EXPIRED_IMAGE_SIGNATURE)
    );
    assert_nothing_staged(&root, &service.staging);
    let uninstalled = service
        .registry
        .files_for_installed_restore(&service.control, &release, &["usr/local/bin/jmodguard-bot"])
        .await
        .unwrap_err();
    assert_eq!(uninstalled.to_string(), "release is not installed");
    service
        .restore(&installed_state(&db, release).await)
        .await
        .expect("installed release past not-after must boot-repair");
    assert!(service.running.is_some());
    service.stop_application().await.unwrap();
    server.abort();
    drop(service);
    tokio::fs::remove_dir_all(&root).await.unwrap();
}

const BUILT_IN_OUTAGE_LOG: &str = "registry unreachable at boot; starting the built-in application";

async fn status_registry(status: u16) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut incoming = [0u8; 1024];
                let _ = tokio::time::timeout(
                    Duration::from_secs(1),
                    tokio::io::AsyncReadExt::read(&mut socket, &mut incoming),
                )
                .await;
                let response = format!(
                    "HTTP/1.1 {status} status\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                );
                let _ = tokio::io::AsyncWriteExt::write_all(&mut socket, response.as_bytes()).await;
            });
        }
    });
    (format!("http://{address}"), server)
}

async fn refused_registry() -> (String, tokio::net::TcpSocket) {
    let (address, socket) = jmodguard::control::test_support::reserve_refused_endpoint().await;
    (format!("http://{address}"), socket)
}

async fn restore_installed(
    role: &str,
    db: &Db,
    root: &Path,
    baked: &Path,
    base: &str,
    schema: i64,
    baked_guild: Option<i64>,
) -> (Result<(), String>, Option<PathBuf>, Vec<String>) {
    let control = UpdateControl::from_application(db);
    let registry = Registry::new(base).unwrap();
    let mut service = controller(role, baked.to_path_buf(), registry, control.clone(), root);
    if let Some(guild) = baked_guild {
        service.baked_compatibility.guild = guild;
    }
    let mut release = release_at(role, 'c', schema);
    release.min_schema = schema;
    release.max_schema = schema;
    let mut state = installed_state(db, release).await;
    // Record the compiled guild schema. A case can point the baked image at a
    // different guild schema and must then be refused.
    state.observed = Some(fresh_observation(1));
    control
        .running(role, None, fresh_observation(1), 1)
        .await
        .unwrap();
    let (restored, logs) = with_contract_warnings(service.restore(&state)).await;
    let started = service.running.as_ref().map(|child| {
        assert!(
            child.release.is_none(),
            "built-in start must not claim the installed release"
        );
        child.path.clone()
    });
    service.stop_application().await.unwrap();
    service.end_idle().await.unwrap();
    (restored.map_err(|error| error.to_string()), started, logs)
}

#[tokio::test]
async fn cold_start_starts_built_in_binary_when_registry_is_unreachable() {
    let root = std::env::temp_dir().join(format!("boot-outage-{:032x}", rand::random::<u128>()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let baked = executable(&root, "baked-bot").await;
    let (db, control) = open_launcher_db(&root).await;
    let current = control.schema_version().await.unwrap();
    assert_eq!(current, db::CORE_SCHEMA_VERSION);

    let (refused, reserved) = refused_registry().await;
    let (error, started, logs) =
        restore_installed("bot", &db, &root, &baked, &refused, current, None).await;
    assert!(error.is_ok(), "{error:?}");
    assert_eq!(started.as_deref(), Some(baked.as_path()));
    assert!(
        logs.iter().any(|line| line.contains(BUILT_IN_OUTAGE_LOG)),
        "{logs:?}"
    );

    for status in [408u16, 429, 500, 502, 503, 504, 599] {
        let (base, server) = status_registry(status).await;
        let (error, started, logs) =
            restore_installed("bot", &db, &root, &baked, &base, current, None).await;
        server.abort();
        assert!(error.is_ok(), "HTTP {status}: {error:?}");
        assert_eq!(started.as_deref(), Some(baked.as_path()), "HTTP {status}");
        assert!(
            logs.iter().any(|line| line.contains(BUILT_IN_OUTAGE_LOG)),
            "HTTP {status}: {logs:?}"
        );
    }

    for status in [400u16, 401, 403, 404] {
        let (base, server) = status_registry(status).await;
        let (error, started, logs) =
            restore_installed("bot", &db, &root, &baked, &base, current, None).await;
        server.abort();
        let error = error.expect_err("a permanent response must refuse fallback");
        assert!(
            error.contains(&format!("registry returned HTTP {status}")),
            "{error}"
        );
        assert!(started.is_none(), "{started:?}");
        assert!(
            !logs.iter().any(|line| line.contains(BUILT_IN_OUTAGE_LOG)),
            "{logs:?}"
        );
    }

    let (error, started, logs) =
        restore_installed("api", &db, &root, &baked, &refused, current, None).await;
    assert!(error.is_ok(), "{error:?}");
    assert_eq!(started.as_deref(), Some(baked.as_path()));
    assert!(logs.iter().any(|line| line.contains(BUILT_IN_OUTAGE_LOG)));

    db.with_conn(|conn| {
        conn.pragma_update(None, "user_version", db::CORE_SCHEMA_VERSION - 1)?;
        Ok(())
    })
    .await
    .unwrap();
    let older = control.schema_version().await.unwrap();
    let (error, started, logs) =
        restore_installed("api", &db, &root, &baked, &refused, older, None).await;
    let error = error.expect_err("an older database is outside the API built-in schema");
    assert!(
        error.contains("baked application cannot open database; use owner recovery"),
        "{error}"
    );
    assert!(started.is_none(), "{started:?}");
    assert!(!logs.iter().any(|line| line.contains(BUILT_IN_OUTAGE_LOG)));

    db.with_conn(|conn| {
        conn.pragma_update(None, "user_version", db::CORE_SCHEMA_VERSION + 1)?;
        Ok(())
    })
    .await
    .unwrap();
    let newer = control.schema_version().await.unwrap();
    let (error, started, _) =
        restore_installed("bot", &db, &root, &baked, &refused, newer, None).await;
    let error = error.expect_err("a newer database is outside the built-in schema range");
    assert!(
        error.contains("baked application cannot open database; use owner recovery"),
        "{error}"
    );
    assert!(started.is_none(), "{started:?}");

    drop(reserved);
    drop((db, control));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

#[tokio::test]
async fn cold_start_refuses_truncated_registry_body() {
    let root = std::env::temp_dir().join(format!("boot-truncated-{:032x}", rand::random::<u128>()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let baked = executable(&root, "baked-bot").await;
    let (db, control) = open_launcher_db(&root).await;
    let current = control.schema_version().await.unwrap();

    for reset in [false, true] {
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 1024];
            tokio::io::AsyncReadExt::read(&mut stream, &mut request)
                .await
                .unwrap();
            // The request is established. On this current-thread runtime the
            // virtual timer advances when the partial response stops making progress.
            tokio::time::pause();
            tokio::io::AsyncWriteExt::write_all(
                &mut stream,
                b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n{",
            )
            .await
            .unwrap();
            // Let restore reach the response body before closing the connection.
            tokio::time::sleep(Duration::from_millis(100)).await;
            tokio::time::resume();
            if reset {
                stream.set_zero_linger().unwrap();
            }
        });
        let (result, started, logs) =
            restore_installed("bot", &db, &root, &baked, &base, current, None).await;
        server.await.unwrap();
        assert!(started.is_none(), "reset={reset}: {started:?}");
        let error = result.expect_err("a truncated manifest must refuse fallback");
        assert!(error.contains("error decoding response body"), "{error}");
        assert!(!logs.iter().any(|line| line.contains(BUILT_IN_OUTAGE_LOG)));
    }

    drop((db, control));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

#[tokio::test]
async fn cold_start_starts_built_in_binary_when_registry_request_times_out() {
    let root = std::env::temp_dir().join(format!("boot-timeout-{:032x}", rand::random::<u128>()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let baked = executable(&root, "baked-bot").await;
    let (db, control) = open_launcher_db(&root).await;
    let current = control.schema_version().await.unwrap();
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (_stream, _) = listener.accept().await.unwrap();
        std::future::pending::<()>().await;
    });
    let restored = tokio::time::timeout(
        Duration::from_secs(40),
        restore_installed("bot", &db, &root, &baked, &base, current, None),
    )
    .await;
    server.abort();
    let _ = server.await;
    let (error, started, logs) = restored.expect("registry request must respect its deadline");
    assert!(error.is_ok(), "{error:?}");
    assert_eq!(started.as_deref(), Some(baked.as_path()));
    assert!(logs.iter().any(|line| line.contains(BUILT_IN_OUTAGE_LOG)));
    drop((db, control));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

async fn set_core_schema(db: &Db, version: i64) {
    db.with_conn(move |conn| {
        conn.pragma_update(None, "user_version", version)?;
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn cold_start_outage_refuses_a_baked_bot_schema_change() {
    let root = std::env::temp_dir().join(format!("boot-core-{:032x}", rand::random::<u128>()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let baked = executable(&root, "baked-bot").await;
    let (db, control) = open_launcher_db(&root).await;
    let live = control.schema_version().await.unwrap();
    assert_eq!(live, db::CORE_SCHEMA_VERSION);
    let (refused, reserved) = refused_registry().await;

    let (error, started, logs) =
        restore_installed("bot", &db, &root, &baked, &refused, live, None).await;
    assert!(error.is_ok(), "{error:?}");
    assert_eq!(started.as_deref(), Some(baked.as_path()));
    assert!(
        logs.iter().any(|line| line.contains(BUILT_IN_OUTAGE_LOG)),
        "{logs:?}"
    );
    assert_eq!(control.schema_version().await.unwrap(), live);
    assert!(control.upgrade().await.unwrap().is_none());

    set_core_schema(&db, live - 1).await;
    let (error, started, logs) =
        restore_installed("bot", &db, &root, &baked, &refused, live - 1, None).await;
    let error = error.expect_err("a newer baked bot must not migrate during an outage");
    assert!(
        error.contains("baked application cannot open database; use owner recovery"),
        "{error}"
    );
    assert!(started.is_none(), "{started:?}");
    // The owner alert names the schema mismatch; nothing is running.
    let mismatch = db::read_boot_mismatch_map(&db).await.unwrap();
    assert_eq!(mismatch["bot"].reason, SCHEMA_MISMATCH_BOOT_MISMATCH);
    assert_eq!(mismatch["bot"].running, "");
    assert!(
        !logs.iter().any(|line| line.contains(BUILT_IN_OUTAGE_LOG)),
        "{logs:?}"
    );
    assert_eq!(control.schema_version().await.unwrap(), live - 1);
    assert!(control.upgrade().await.unwrap().is_none());

    set_core_schema(&db, live + 1).await;
    let (error, started, logs) =
        restore_installed("bot", &db, &root, &baked, &refused, live + 1, None).await;
    let error = error.expect_err("an older baked bot cannot open a newer database");
    assert!(
        error.contains("baked application cannot open database; use owner recovery"),
        "{error}"
    );
    assert!(started.is_none(), "{started:?}");
    assert!(
        !logs.iter().any(|line| line.contains(BUILT_IN_OUTAGE_LOG)),
        "{logs:?}"
    );
    assert_eq!(control.schema_version().await.unwrap(), live + 1);
    assert!(control.upgrade().await.unwrap().is_none());

    drop(reserved);
    drop((db, control));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

#[tokio::test]
async fn cold_start_outage_requires_matching_guild_schema() {
    let root = std::env::temp_dir().join(format!("boot-guild-{:032x}", rand::random::<u128>()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let baked = executable(&root, "baked-bot").await;
    let (db, control) = open_launcher_db(&root).await;
    let live = control.schema_version().await.unwrap();
    let (refused, reserved) = refused_registry().await;
    let recorded = db::guild_data::SCHEMA_VERSION;

    for baked_guild in [recorded + 1, recorded - 1] {
        let (error, started, logs) =
            restore_installed("bot", &db, &root, &baked, &refused, live, Some(baked_guild)).await;
        let error = error.expect_err("a guild schema mismatch must not start");
        assert!(
            error.contains(db::APP_ONLY_SCHEMA_CHANGE_REFUSED),
            "baked guild {baked_guild}: {error}"
        );
        assert!(started.is_none(), "{started:?}");
        // The owner alert names the guild schema, not the core schema.
        let mismatch = db::read_boot_mismatch_map(&db).await.unwrap();
        assert_eq!(mismatch["bot"].reason, GUILD_SCHEMA_MISMATCH_BOOT_MISMATCH);
        assert_eq!(mismatch["bot"].running, "");
        assert!(
            !logs.iter().any(|line| line.contains(BUILT_IN_OUTAGE_LOG)),
            "{logs:?}"
        );
        assert_eq!(control.schema_version().await.unwrap(), live);
        assert!(control.upgrade().await.unwrap().is_none());
    }

    // When both schemas differ, the core refusal and its reason win.
    set_core_schema(&db, live - 1).await;
    let (error, started, _) = restore_installed(
        "bot",
        &db,
        &root,
        &baked,
        &refused,
        live - 1,
        Some(recorded + 1),
    )
    .await;
    let error = error.expect_err("a core and guild schema mismatch must not start");
    assert!(
        error.contains("baked application cannot open database; use owner recovery"),
        "{error}"
    );
    assert!(started.is_none(), "{started:?}");
    let mismatch = db::read_boot_mismatch_map(&db).await.unwrap();
    assert_eq!(mismatch["bot"].reason, SCHEMA_MISMATCH_BOOT_MISMATCH);
    set_core_schema(&db, live).await;

    let (error, started, logs) =
        restore_installed("bot", &db, &root, &baked, &refused, live, Some(recorded)).await;
    assert!(error.is_ok(), "{error:?}");
    assert_eq!(started.as_deref(), Some(baked.as_path()));
    assert!(
        logs.iter().any(|line| line.contains(BUILT_IN_OUTAGE_LOG)),
        "{logs:?}"
    );

    drop(reserved);
    drop((db, control));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

/// Register before checking the predicate so a publication between the check
/// and the await leaves a close-write or rename queued on the directory.
async fn wait_for_publication(dir: &Path, published: impl Fn() -> bool) {
    use std::io::Read;
    let changes = watch_fixture_changes(dir, libc::IN_MOVED_TO | libc::IN_CLOSE_WRITE).unwrap();
    let mut events = [0; 4096];
    while !published() {
        changes
            .async_io(tokio::io::Interest::READABLE, |mut file| {
                file.read(&mut events)
            })
            .await
            .unwrap();
    }
}

async fn wait_for_marker(marker: &Path) {
    wait_for_publication(marker.parent().unwrap(), || marker.exists()).await;
}

async fn wait_for_ready_file(service: &Supervisor) {
    let ready = &service.running.as_ref().expect("child").ready_file;
    tokio::time::timeout(Duration::from_secs(10), wait_for_marker(ready))
        .await
        .expect("child ready file");
}

async fn install_for_outage(
    db: &Db,
    control: &UpdateControl,
    release: &ComponentRelease,
    stamp: i64,
) {
    control
        .checked(
            &release.component,
            "latest",
            Some(release.clone()),
            None,
            stamp,
        )
        .await
        .unwrap();
    db::request_component_install(db, &release.component, &release.digest, stamp)
        .await
        .unwrap();
    control
        .running(
            &release.component,
            Some(release.clone()),
            fresh_observation(stamp),
            stamp,
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn outage_fallback_keeps_the_installed_release_and_records_the_mismatch() {
    let root = std::env::temp_dir().join(format!("boot-keep-{:032x}", rand::random::<u128>()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let baked = executable(&root, "baked-bot").await;
    let (db, control) = open_launcher_db(&root).await;
    let schema = control.schema_version().await.unwrap();
    let release = release_at("bot", 'c', schema);
    let stamp = 1_700_000_000;
    install_for_outage(&db, &control, &release, stamp).await;
    let (refused, reserved) = refused_registry().await;
    let mut service = controller(
        "bot",
        baked.clone(),
        Registry::new(&refused).unwrap(),
        control.clone(),
        &root,
    );
    let state = control.component("bot").await.unwrap();
    service.restore(&state).await.unwrap();
    assert_eq!(
        service.running.as_ref().map(|child| child.path.as_path()),
        Some(baked.as_path())
    );
    assert!(service.running.as_ref().unwrap().release.is_none());
    let mismatch = db::read_boot_mismatch_map(&db).await.unwrap();
    assert_eq!(mismatch["bot"].reason, "registry unreachable");
    assert_eq!(mismatch["bot"].expected.release_id, release.release_id);
    assert_eq!(mismatch["bot"].running, "b".repeat(40));
    wait_for_ready_file(&service).await;
    assert!(service.report_ready().await.unwrap());
    let kept = control.component("bot").await.unwrap();
    assert_eq!(kept.installed.unwrap().digest, release.digest);
    assert_eq!(kept.installed_at, Some(stamp));
    assert!(kept.previous.is_none());
    assert!(
        db::read_boot_mismatch_map(&db)
            .await
            .unwrap()
            .contains_key("bot")
    );

    service.stop_application().await.unwrap();
    let installed_path = root.join("installed-bot");
    tokio::fs::copy(&baked, &installed_path).await.unwrap();
    service
        .start(&installed_path, &release.source_sha, Some(release.clone()))
        .await
        .unwrap();
    wait_for_ready_file(&service).await;
    assert!(service.report_ready().await.unwrap());
    let restored = control.component("bot").await.unwrap();
    assert_eq!(restored.installed.unwrap().digest, release.digest);
    assert_eq!(restored.installed_at, Some(stamp));
    assert!(db::read_boot_mismatch_map(&db).await.unwrap().is_empty());
    service.stop_application().await.unwrap();
    drop(reserved);
    drop((service, control, db));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

#[tokio::test]
async fn outage_diagnostic_recovers_after_post_spawn_write_failure() {
    outage_diagnostic_recovers_after_write_failure(0).await;
}

#[tokio::test]
async fn outage_diagnostic_recovers_after_repeated_retry_write_failures() {
    outage_diagnostic_recovers_after_write_failure(2).await;
}

async fn outage_diagnostic_recovers_after_write_failure(failed_retries: usize) {
    for role in ["bot", "api"] {
        let root =
            std::env::temp_dir().join(format!("outage-receipt-{:032x}", rand::random::<u128>()));
        tokio::fs::create_dir_all(&root).await.unwrap();
        let baked = executable(&root, "baked").await;
        let (db, control) = open_launcher_db(&root).await;
        let installed = release_at(role, 'c', control.schema_version().await.unwrap());
        let stamp = 1_700_000_000;
        install_for_outage(&db, &control, &installed, stamp).await;
        let (refused, reserved) = refused_registry().await;
        let mut service = controller(
            role,
            baked.clone(),
            Registry::new(&refused).unwrap(),
            control.clone(),
            &root,
        );
        db.with_conn(|conn| {
            conn.execute_batch_bounded(
                "CREATE TRIGGER fail_outage_receipt BEFORE INSERT ON meta
                 WHEN NEW.key = 'update_boot_mismatch_v1'
                 BEGIN SELECT RAISE(FAIL, 'injected outage receipt failure'); END;",
                64 * 1024,
            )?;
            Ok(())
        })
        .await
        .unwrap();
        let error = service.tick().await.unwrap_err();
        assert!(!Supervisor::receipt_not_saved(&error), "{error:#}");
        assert!(format!("{error:#}").contains("injected outage receipt failure"));
        let pid = service.running.as_ref().unwrap().child.id();
        assert_eq!(service.running.as_ref().unwrap().path, baked);
        assert!(db::read_boot_mismatch_map(&db).await.unwrap().is_empty());
        wait_for_ready_file(&service).await;
        let mut retry_errors = Vec::new();
        for _ in 0..failed_retries {
            // Advance the existing retry deadline without slowing the test.
            service.boot_receipts.schedule = ReceiptSchedule::Ready;
            retry_errors.push(service.tick().await.err());
        }
        db.with_conn(|conn| {
            conn.execute_batch_bounded("DROP TRIGGER fail_outage_receipt", 64 * 1024)?;
            Ok(())
        })
        .await
        .unwrap();
        service.boot_receipts.schedule = ReceiptSchedule::Ready;
        for _ in 0..3 {
            service.tick().await.unwrap();
        }
        let mismatch = db::read_boot_mismatch_map(&db).await.unwrap();
        let kept = control.component(role).await.unwrap();
        let same_child = service.running.as_ref().unwrap().child.id() == pid;
        let reported = service.readiness_receipt == ReadinessReceipt::Recorded;
        service.stop_application().await.unwrap();
        service.end_idle().await.unwrap();
        drop((service, control, db, reserved));
        tokio::fs::remove_dir_all(root).await.unwrap();

        assert!(
            mismatch.contains_key(role),
            "{role}: live outage fallback lost its boot mismatch after receipt storage recovered"
        );
        assert_eq!(mismatch[role].reason, REGISTRY_OUTAGE_BOOT_MISMATCH);
        assert_eq!(mismatch[role].running, "b".repeat(40));
        assert_eq!(mismatch[role].expected.release_id, installed.release_id);
        assert_eq!(mismatch[role].expected.source_sha, installed.source_sha);
        assert!(
            same_child,
            "receipt recovery must retain the running fallback"
        );
        assert!(reported);
        assert_eq!(kept.installed.unwrap(), installed);
        assert_eq!(kept.installed_at, Some(stamp));
        for error in retry_errors {
            let error = error.expect("the queued diagnostic must retry while storage is failing");
            assert!(!Supervisor::receipt_not_saved(&error), "{error:#}");
            assert!(format!("{error:#}").contains("injected outage receipt failure"));
        }
    }
}

#[tokio::test]
async fn outage_fallback_rollback_keeps_the_installed_release() {
    let root = std::env::temp_dir().join(format!("boot-rollback-{:032x}", rand::random::<u128>()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let baked = executable(&root, "baked-bot").await;
    let (db, control) = open_launcher_db(&root).await;
    let schema = control.schema_version().await.unwrap();
    let release = release_at("bot", 'c', schema);
    let stamp = 1_700_000_000;
    install_for_outage(&db, &control, &release, stamp).await;
    let (refused, reserved) = refused_registry().await;
    let mut service = controller(
        "bot",
        baked,
        Registry::new(&refused).unwrap(),
        control.clone(),
        &root,
    );
    let state = control.component("bot").await.unwrap();
    service.restore(&state).await.unwrap();
    wait_for_ready_file(&service).await;
    let failed = release_at("bot", 'd', schema);
    service.rollback = Some(PendingRollback {
        failed,
        error: "spawn: replacement failed".into(),
    });
    assert!(service.report_ready().await.unwrap());
    let kept = control.component("bot").await.unwrap();
    assert_eq!(kept.installed.unwrap().digest, release.digest);
    assert_eq!(kept.installed_at, Some(stamp));
    service.stop_application().await.unwrap();
    drop(reserved);
    drop((service, control, db));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

#[tokio::test]
async fn outage_fallback_immediate_rollback_keeps_the_installed_release() {
    immediate_rollback(None, false).await;
}

#[tokio::test]
async fn outage_fallback_immediate_rollback_recovers_boot_mismatch_write_failure() {
    immediate_rollback(Some("boot_mismatch"), false).await;
}

#[tokio::test]
async fn outage_fallback_immediate_rollback_recovers_rollback_receipt_failure() {
    immediate_rollback(Some("rollback_receipt"), false).await;
}

#[tokio::test]
async fn outage_fallback_immediate_rollback_recovers_spawn_failure() {
    immediate_rollback(Some("spawn"), false).await;
}

#[tokio::test]
async fn outage_fallback_immediate_rollback_recovers_schema_refusal() {
    immediate_rollback(Some("schema"), false).await;
}

#[tokio::test]
async fn failed_replacement_refuses_rollback_at_a_different_guild_schema() {
    immediate_rollback(Some("guild_schema"), true).await;
}

#[tokio::test]
async fn failed_spawn_refuses_rollback_at_a_different_guild_schema() {
    let root = std::env::temp_dir().join(format!("spawn-rollback-{:032x}", rand::random::<u128>()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let (db, control) = open_launcher_db(&root).await;
    let prior = release_at("bot", 'a', db::CORE_SCHEMA_VERSION);
    let failed = release_at("bot", 'b', db::CORE_SCHEMA_VERSION);
    let stamp = now();
    install_for_outage(&db, &control, &prior, stamp).await;
    control
        .checked("bot", "latest", Some(failed.clone()), None, stamp)
        .await
        .unwrap();
    db::request_component_install(&db, "bot", &failed.digest, stamp)
        .await
        .unwrap();

    let mut service = offline_controller("bot", control.clone(), &root);
    let path = executable(&root, "installed-bot").await;
    service.standby = Some(RestartTarget {
        path: path.clone(),
        source_sha: prior.source_sha.clone(),
        release: Some(prior.clone()),
    });
    let mut seen = fresh_observation(stamp);
    seen.guild_schema = Some(db::guild_data::SCHEMA_VERSION + 1);
    control.running("bot", None, seen, stamp).await.unwrap();

    let state = control.component("bot").await.unwrap();
    let error = service
        .rollback_independent(&state, failed.clone(), "spawn failed".into())
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "rollback guild schema is incompatible");
    assert!(service.running.is_none());
    assert!(!root.join("events").exists());
    let kept = control.component("bot").await.unwrap();
    assert_eq!(kept.installed, Some(prior.clone()));
    assert_eq!(kept.desired, Some(failed.clone()));

    control
        .running("bot", None, fresh_observation(stamp), stamp)
        .await
        .unwrap();
    let state = control.component("bot").await.unwrap();
    service
        .rollback_independent(&state, failed, "spawn failed".into())
        .await
        .unwrap();
    wait_for_ready_file(&service).await;
    assert_eq!(service.running.as_ref().unwrap().path, path);
    assert!(service.report_ready().await.unwrap());
    let settled = control.component("bot").await.unwrap();
    assert_eq!(settled.installed, Some(prior));
    assert!(settled.desired.is_none());
    service.stop_application().await.unwrap();
    drop((service, control, db));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

#[tokio::test]
async fn baked_immediate_rollback_restarts_exited_fallback_before_settlement() {
    immediate_rollback(Some("fallback_exit"), false).await;
}

#[tokio::test]
async fn managed_immediate_rollback_restarts_exited_fallback_before_settlement() {
    immediate_rollback(Some("fallback_exit"), true).await;
}

#[tokio::test]
async fn baked_immediate_rollback_retains_identity_across_receipt_failures() {
    immediate_rollback(Some("repeated_receipt"), false).await;
}

#[tokio::test]
async fn managed_immediate_rollback_retains_identity_across_receipt_failures() {
    immediate_rollback(Some("repeated_receipt"), true).await;
}

async fn immediate_rollback(fault: Option<&str>, managed: bool) {
    let root = std::env::temp_dir().join(format!(
        "boot-immediate-rollback-{:032x}",
        rand::random::<u128>()
    ));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let baked = executable(&root, "baked-bot").await;
    let desired = executable(&root, "desired-bot").await;
    let mut objects = HashMap::new();
    let mut candidate = image(
        &mut objects,
        "bot",
        &tokio::fs::read(&desired).await.unwrap(),
    );
    candidate.min_schema = db::CORE_SCHEMA_VERSION;
    candidate.max_schema = db::CORE_SCHEMA_VERSION;
    candidate.result_schema = db::CORE_SCHEMA_VERSION;
    candidate.upgrade.as_mut().unwrap().guild_schema = db::guild_data::SCHEMA_VERSION;
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let registry = Registry::new(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new()
                .fallback(get(object))
                .with_state(Arc::new(objects)),
        )
        .await
        .unwrap();
    });
    let (db, control) = open_launcher_db(&root).await;
    let schema = control.schema_version().await.unwrap();
    let release = release_at("bot", 'c', schema);
    let stamp = 1_700_000_000;
    install_for_outage(&db, &control, &release, stamp).await;
    let (refused, reserved) = refused_registry().await;
    let mut service = controller(
        "bot",
        baked,
        Registry::new(&refused).unwrap(),
        control.clone(),
        &root,
    );
    let state = control.component("bot").await.unwrap();
    if managed {
        let installed = executable(&root, "installed-bot").await;
        service
            .start(&installed, &release.source_sha, Some(release.clone()))
            .await
            .unwrap();
    } else {
        service.restore(&state).await.unwrap();
    }
    wait_for_ready_file(&service).await;
    assert!(service.report_ready().await.unwrap());
    let seen = control.component("bot").await.unwrap().observed.unwrap();
    control
        .running("api", None, seen.clone(), now())
        .await
        .unwrap();
    control
        .checked("bot", "latest", Some(candidate.clone()), None, now())
        .await
        .unwrap();
    db::request_component_install(&db, "bot", &candidate.digest, now())
        .await
        .unwrap();
    service.registry = registry;
    tokio::fs::write(root.join("hold-desired-bot-ready"), "hold")
        .await
        .unwrap();
    assert!(!service.normal().await.unwrap());
    assert_eq!(
        service
            .running
            .as_ref()
            .unwrap()
            .release
            .as_ref()
            .unwrap()
            .digest,
        candidate.digest
    );
    let elapsed = READY_TIMEOUT + Duration::from_secs(1);
    let child = service.running.as_mut().unwrap();
    let replacement_pid = child.child.id().unwrap();
    child.started_at = now() - elapsed.as_secs() as i64;
    child.started = Instant::now() - elapsed;
    match fault {
        Some("boot_mismatch") => {
            db.with_conn(|conn| {
                conn.execute_batch_bounded(
                    "CREATE TRIGGER fail_rollback BEFORE INSERT ON meta
                     WHEN NEW.key = 'update_boot_mismatch_v1'
                     BEGIN SELECT RAISE(FAIL, 'injected boot mismatch failure'); END;",
                    64 * 1024,
                )?;
                Ok(())
            })
            .await
            .unwrap();
        }
        Some("rollback_receipt" | "fallback_exit" | "repeated_receipt") => {
            db.with_conn(|conn| {
                conn.execute_batch_bounded(
                    "CREATE TRIGGER fail_rollback BEFORE UPDATE ON component_updates
                     WHEN NEW.component = 'bot' AND NEW.state = 'failed'
                     BEGIN SELECT RAISE(FAIL, 'injected rollback receipt failure'); END;",
                    64 * 1024,
                )?;
                Ok(())
            })
            .await
            .unwrap();
        }
        Some("spawn") => {
            tokio::fs::rename(&service.baked, root.join("saved-baked"))
                .await
                .unwrap();
        }
        Some("schema") => {
            db.with_conn(|conn| {
                conn.pragma_update(None, "user_version", db::CORE_SCHEMA_VERSION + 1)?;
                Ok(())
            })
            .await
            .unwrap();
        }
        Some("guild_schema") => {
            let mut changed = seen.clone();
            changed.guild_schema = Some(db::guild_data::SCHEMA_VERSION + 1);
            control.running("bot", None, changed, now()).await.unwrap();
        }
        None => {}
        Some(other) => panic!("unknown fault {other}"),
    }
    let result = service.normal().await;
    if let Some(fault) = fault {
        let error = result.unwrap_err();
        assert!(!Supervisor::receipt_not_saved(&error), "{error:#}");
        match fault {
            "boot_mismatch" | "rollback_receipt" | "fallback_exit" | "repeated_receipt" => {
                assert!(format!("{error:#}").contains("injected"), "{error:#}");
                let fallback_pid = service.running.as_ref().unwrap().child.id();
                if fault == "repeated_receipt" {
                    wait_for_ready_file(&service).await;
                    for _ in 0..3 {
                        let error = service.tick().await.unwrap_err();
                        assert!(format!("{error:#}").contains("injected rollback receipt failure"));
                        assert_eq!(service.rollback.as_ref().unwrap().failed, candidate);
                        assert_eq!(service.running.as_ref().unwrap().child.id(), fallback_pid);
                        assert_eq!(
                            control.component("bot").await.unwrap().desired,
                            Some(candidate.clone())
                        );
                    }
                }
                if fault == "fallback_exit" {
                    let hold = root.join(if managed {
                        "hold-installed-bot-ready"
                    } else {
                        "hold-baked-bot-ready"
                    });
                    tokio::fs::write(&hold, "hold").await.unwrap();
                    let child = &mut service.running.as_mut().unwrap().child;
                    child.kill().await.unwrap();
                    child.wait().await.unwrap();
                    let error = service.normal().await.unwrap_err();
                    assert!(
                        format!("{error:#}").contains("application exited"),
                        "{error:#}"
                    );
                    assert!(
                        service.running.is_none(),
                        "exited fallback must be released for restore"
                    );
                    assert_eq!(service.rollback.as_ref().unwrap().failed, candidate);
                    service.restart.not_before = None;
                    assert!(!service.tick().await.unwrap());
                    assert_ne!(service.running.as_ref().unwrap().child.id(), fallback_pid);
                    assert_eq!(service.rollback.as_ref().unwrap().failed, candidate);
                    tokio::fs::remove_file(hold).await.unwrap();
                }
                db.with_conn(|conn| {
                    conn.execute_batch_bounded("DROP TRIGGER fail_rollback", 64 * 1024)?;
                    Ok(())
                })
                .await
                .unwrap();
            }
            "spawn" => {
                assert!(service.running.is_none());
                tokio::fs::rename(root.join("saved-baked"), &service.baked)
                    .await
                    .unwrap();
                assert!(!service.normal().await.unwrap());
            }
            "schema" => {
                assert!(
                    error
                        .to_string()
                        .contains("rollback schema is incompatible")
                );
                db.with_conn(|conn| {
                    conn.pragma_update(None, "user_version", db::CORE_SCHEMA_VERSION)?;
                    Ok(())
                })
                .await
                .unwrap();
                assert!(!service.normal().await.unwrap());
            }
            "guild_schema" => {
                assert_eq!(error.to_string(), "rollback guild schema is incompatible");
                let child = &mut service.running.as_mut().unwrap().child;
                assert_eq!(child.id(), Some(replacement_pid));
                assert!(child.try_wait().unwrap().is_none());
                let blocked = control.component("bot").await.unwrap();
                assert_eq!(blocked.installed, Some(release.clone()));
                assert_eq!(blocked.desired, Some(candidate.clone()));
                control.running("bot", None, seen, now()).await.unwrap();
                assert!(!service.normal().await.unwrap());
            }
            _ => unreachable!(),
        }
    } else {
        assert!(!result.unwrap());
    }
    let kept = control.component("bot").await.unwrap();
    assert_eq!(kept.installed.as_ref().unwrap().digest, release.digest);
    assert_eq!(kept.installed_at, Some(stamp));
    let expected_release = managed.then_some(release.clone());
    assert_eq!(service.running.as_ref().unwrap().release, expected_release);
    assert_eq!(
        service.running.as_ref().unwrap().path,
        if managed {
            root.join("installed-bot")
        } else {
            service.baked.clone()
        }
    );
    wait_for_ready_file(&service).await;
    assert!(!service.normal().await.unwrap());
    assert!(!service.normal().await.unwrap());
    assert_eq!(
        service.running.as_ref().unwrap().release,
        expected_release,
        "failed candidate was dispatched again after rollback recovery"
    );
    assert!(service.rollback.is_none());
    assert!(service.standby.is_none());
    let kept = control.component("bot").await.unwrap();
    assert!(kept.desired.is_none());
    assert_eq!(kept.installed.unwrap().digest, release.digest);
    assert_eq!(kept.installed_at, Some(stamp));
    service.stop_application().await.unwrap();
    drop(reserved);
    server.abort();
    drop((service, control, db));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

struct OlderBootWriter {
    addr: std::net::SocketAddr,
    secret: String,
    fail_activation: std::sync::Arc<std::sync::atomic::AtomicBool>,
    diagnostic_requests: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for OlderBootWriter {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn older_boot_writer() -> OlderBootWriter {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let secret = "x".repeat(32);
    let key = jmodguard::control::load_writer_key(&secret).unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let fail_activation = std::sync::Arc::new(AtomicBool::new(false));
    let diagnostic_requests = std::sync::Arc::new(AtomicUsize::new(0));
    let requests = std::sync::Arc::clone(&diagnostic_requests);
    let stop = std::sync::Arc::new(AtomicBool::new(false));
    let fail_flag = std::sync::Arc::clone(&fail_activation);
    let stop_flag = std::sync::Arc::clone(&stop);
    listener.set_nonblocking(true).unwrap();
    let thread = std::thread::spawn(move || {
        let nonces = std::sync::Mutex::new(jmodguard::control::NonceWindow::new());
        while !stop_flag.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                    let Ok(body) = jmodguard::control::read_frame(&mut stream) else {
                        continue;
                    };
                    let reply = match jmodguard::control::open_frame(&key, &body, &nonces) {
                        Ok((op, ..)) => {
                            let unsupported = matches!(
                                op,
                                db::ControlOp::RecordBootMismatch { .. }
                                    | db::ControlOp::ClearBootMismatch { .. }
                            );
                            if unsupported {
                                requests.fetch_add(1, Ordering::Relaxed);
                            }
                            if unsupported
                                || (fail_flag.load(Ordering::Relaxed)
                                    && matches!(op, db::ControlOp::RecordComponentRunning { .. }))
                            {
                                db::ControlReply::Failed {
                                    message: "write failed".into(),
                                    code: None,
                                }
                            } else {
                                db::ControlReply::Saved {
                                    body: serde_json::Value::Null,
                                }
                            }
                        }
                        Err(error) => db::ControlReply::Failed {
                            message: jmodguard::control::public_error(&error),
                            code: None,
                        },
                    };
                    let _ = jmodguard::control::write_frame(&mut stream, &reply);
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });
    OlderBootWriter {
        addr,
        secret,
        fail_activation,
        diagnostic_requests,
        stop,
        thread: Some(thread),
    }
}

#[tokio::test]
async fn older_writer_boot_receipt_does_not_block_api_startup() {
    let root =
        std::env::temp_dir().join(format!("boot-older-writer-{:032x}", rand::random::<u128>()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let baked = executable(&root, "baked-api").await;
    let (db, writer) = open_launcher_db(&root).await;
    let schema = writer.schema_version().await.unwrap();
    let release = release_at("api", 'c', schema);
    let stamp = 1_700_000_000;
    install_for_outage(&db, &writer, &release, stamp).await;
    let peer = older_boot_writer();
    let link = jmodguard::control::try_writer_link(&peer.addr.to_string(), &peer.secret)
        .unwrap()
        .expect("writer link");
    let control = UpdateControl::open(&read_only_options(&root.join("core.db")))
        .unwrap()
        .unwrap()
        .with_writer_link(link);
    assert!(!control.writes_locally());
    let (refused, reserved) = refused_registry().await;
    let mut service = controller(
        "api",
        baked.clone(),
        Registry::new(&refused).unwrap(),
        control.clone(),
        &root,
    );
    let started = service.normal().await;
    assert!(
        started.is_ok(),
        "outage fallback must start when the bot writer does not know the mismatch op: {started:?}"
    );
    assert_eq!(
        service.running.as_ref().map(|child| child.path.as_path()),
        Some(baked.as_path())
    );
    assert!(service.running.as_ref().unwrap().release.is_none());
    assert!(db::read_boot_mismatch_map(&db).await.unwrap().is_empty());
    assert!(matches!(
        service.pending_boot_mismatch.front(),
        Some(PendingBootMismatch::Record { .. })
    ));

    wait_for_ready_file(&service).await;
    let receipt_time = service.running.as_ref().unwrap().started;
    service.boot_receipts.fixed_now = Some(receipt_time);
    // Exercise the production ordering: retry diagnostics before readiness.
    // Make each poll retry-eligible without waiting for the backoff in real time.
    for _ in 0..3 {
        service.activation_receipts.schedule = ReceiptSchedule::Ready;
        service.boot_receipts.schedule = ReceiptSchedule::Ready;
        let before = peer
            .diagnostic_requests
            .load(std::sync::atomic::Ordering::Relaxed);
        service.tick_control().await.unwrap();
        assert!(
            service.readiness_receipt == ReadinessReceipt::Recorded,
            "pending Record must not starve readiness"
        );
        assert!(matches!(
            service.pending_boot_mismatch.front(),
            Some(PendingBootMismatch::Record { .. })
        ));
        let after = peer
            .diagnostic_requests
            .load(std::sync::atomic::Ordering::Relaxed);
        assert_eq!(after, before + 1);
        service.tick_control().await.unwrap();
        assert_eq!(
            peer.diagnostic_requests
                .load(std::sync::atomic::Ordering::Relaxed),
            after,
            "unsupported Record must remain deferred even after readiness succeeds"
        );
    }
    service.stop_application().await.unwrap();
    let installed = root.join("installed-api");
    tokio::fs::copy(&baked, &installed).await.unwrap();
    service
        .start(&installed, &release.source_sha, Some(release.clone()))
        .await
        .unwrap();
    wait_for_ready_file(&service).await;
    // Recovery must not inherit the maximum delay of an unsaved Record.
    service.boot_receipts.attempt = 6;
    service.boot_receipts.defer();
    // Managed readiness must proceed while the outage record is still deferred.
    let ready = service.tick_control().await;
    assert!(
        ready.is_ok(),
        "clearing a mismatch the older writer cannot store must not fail readiness: {ready:?}"
    );
    assert_eq!(
        service
            .running
            .as_ref()
            .unwrap()
            .release
            .as_ref()
            .unwrap()
            .digest,
        release.digest
    );
    assert!(db::read_boot_mismatch_map(&db).await.unwrap().is_empty());
    assert!(matches!(
        service.pending_boot_mismatch.back(),
        Some(PendingBootMismatch::Clear)
    ));

    assert!(service.readiness_receipt == ReadinessReceipt::Recorded);
    let ReceiptSchedule::After(at) = service.boot_receipts.schedule else {
        panic!("the unsupported Clear must remain scheduled");
    };
    assert_eq!(service.boot_receipts.attempt, 1);
    assert_eq!(at, receipt_time + Duration::from_secs(1));
    let before = peer
        .diagnostic_requests
        .load(std::sync::atomic::Ordering::Relaxed);
    service.boot_receipts.fixed_now = Some(at - Duration::from_nanos(1));
    service.tick_control().await.unwrap();
    assert_eq!(
        peer.diagnostic_requests
            .load(std::sync::atomic::Ordering::Relaxed),
        before,
        "the scheduled Clear must stay deferred before its deadline"
    );
    service.boot_receipts.fixed_now = Some(at);
    service.tick_control().await.unwrap();
    assert_eq!(
        peer.diagnostic_requests
            .load(std::sync::atomic::Ordering::Relaxed),
        before + 1,
        "the ready child must retry exactly one scheduled Clear at its deadline"
    );
    // A later managed child must also report readiness when Clear is retried first.
    service.stop_application().await.unwrap();
    service
        .start(&installed, &release.source_sha, Some(release.clone()))
        .await
        .unwrap();
    wait_for_ready_file(&service).await;
    for _ in 0..3 {
        service.activation_receipts.schedule = ReceiptSchedule::Ready;
        service.boot_receipts.schedule = ReceiptSchedule::Ready;
        let before = peer
            .diagnostic_requests
            .load(std::sync::atomic::Ordering::Relaxed);
        service.tick_control().await.unwrap();
        assert!(
            service.readiness_receipt == ReadinessReceipt::Recorded,
            "pending Clear must not starve readiness"
        );
        assert!(matches!(
            service.pending_boot_mismatch.front(),
            Some(PendingBootMismatch::Clear)
        ));
        let after = peer
            .diagnostic_requests
            .load(std::sync::atomic::Ordering::Relaxed);
        assert!(after > before, "the pending Clear must have been retried");
        service.tick_control().await.unwrap();
        assert_eq!(
            peer.diagnostic_requests
                .load(std::sync::atomic::Ordering::Relaxed),
            after,
            "unsupported Clear must remain deferred even after readiness succeeds"
        );
    }

    peer.fail_activation
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let error = control
        .running(
            "api",
            Some(release.clone()),
            fresh_observation(now()),
            now(),
        )
        .await
        .expect_err("an activation write failure stays a hard error");
    assert!(!error.is::<db::ReceiptNotSaved>(), "{error:#}");
    assert_eq!(error.to_string(), "write failed");

    service.stop_application().await.unwrap();
    drop(reserved);
    drop(peer);
    drop((service, control, writer, db));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

async fn built_in_spawn_rereads_schemas(start_path: &str) {
    let root = std::env::temp_dir().join(format!("boot-reread-{:032x}", rand::random::<u128>()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let baked = executable(&root, "baked-bot").await;
    let db = Db::open(&root.join("core.db"), 2).unwrap();
    let control = UpdateControl::from_application(&db);
    let core = control.schema_version().await.unwrap();
    let (refused, reserved) = refused_registry().await;
    for role in ["bot", "api"] {
        let release = release_at(role, 'c', core);
        if start_path == "outage" {
            install_for_outage(&db, &control, &release, 1_700_000_000).await;
        }
        for changed in ["core", "guild", "read-error", "neither"] {
            // Baked restore and its restart keep their existing core-only policy.
            if changed == "guild" && matches!(start_path, "restore" | "legacy" | "restart") {
                continue;
            }
            set_core_schema(&db, core).await;
            let mut seen = fresh_observation(1_700_000_000);
            if start_path == "legacy" {
                seen.update_protocol = 0;
            }
            control
                .running(role, None, seen, 1_700_000_000)
                .await
                .unwrap();
            let state = control.component(role).await.unwrap();
            let mut service = controller(
                role,
                baked.clone(),
                Registry::new(&refused).unwrap(),
                control.clone(),
                &root,
            );
            let reserved_health = bind_reclaimable_health_port().await;
            let addr = reserved_health.local_addr().unwrap();
            drop(reserved_health);
            if role == "bot" {
                service.health_bind = Some(addr.to_string());
            } else {
                tokio::fs::write(root.join("bind-maintenance-baked-bot"), addr.to_string())
                    .await
                    .unwrap();
            }
            service.idle().await.unwrap();
            tokio::time::timeout(POLL, async {
                while !launcher_health_responds(addr).await {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("idle listener never became available");
            if start_path == "restart" {
                service.restore(&state).await.unwrap();
                service.stop_child(true).await.unwrap();
            } else if start_path == "rollback" {
                service.standby = Some(RestartTarget {
                    path: baked.clone(),
                    source_sha: service.base_sha.clone(),
                    release: None,
                });
            }
            let (reached, at_spawn) = tokio::sync::oneshot::channel();
            let (resume, resumed) = tokio::sync::oneshot::channel();
            service.before_spawn_gate = Some((reached, resumed));
            let start_path = start_path.to_owned();
            let mut restore = tokio::spawn(async move {
                let result = match start_path.as_str() {
                    "restart" => service.restart_exited_child().await,
                    "rollback" => {
                        service
                            .rollback_independent(
                                &state,
                                release_at(role, 'd', core),
                                "failed".into(),
                            )
                            .await
                    }
                    _ => service.restore(&state).await,
                };
                (service, result)
            });
            tokio::time::timeout(Duration::from_secs(10), at_spawn)
                .await
                .unwrap()
                .unwrap();
            match changed {
                "core" => set_core_schema(&db, core + 1).await,
                "guild" => {
                    let mut seen = fresh_observation(1_700_000_001);
                    seen.guild_schema = Some(db::guild_data::SCHEMA_VERSION + 1);
                    control
                        .running(role, None, seen, 1_700_000_001)
                        .await
                        .unwrap();
                }
                "read-error" => {
                    db.with_conn(|conn| {
                        conn.execute_batch_bounded(
                            "ALTER TABLE component_updates RENAME TO unavailable_updates",
                            4_000_000,
                        )?;
                        Ok(())
                    })
                    .await
                    .unwrap();
                }
                _ => {}
            }
            let (releases, blockers) = block_sqlite_pool(&db).await;
            resume.send(()).unwrap();
            let early = tokio::time::timeout(Duration::from_millis(100), &mut restore)
                .await
                .ok();
            let pending = early.is_none();
            let healthy_while_blocked = launcher_health_responds(addr).await;
            drop(releases);
            for blocker in blockers {
                blocker.await.unwrap();
            }
            let (mut service, result) = match early {
                Some(result) => result.unwrap(),
                None => restore.await.unwrap(),
            };
            let started = service.running.is_some();
            let healthy_after_refusal = started || launcher_health_responds(addr).await;
            service.stop_application().await.unwrap();
            service.end_idle().await.unwrap();
            assert!(
                pending,
                "{role}: final schema read must wait for the SQLite pool"
            );
            assert!(
                healthy_while_blocked,
                "{role}: idle listener disappeared during the final schema read ({changed})"
            );
            assert!(
                healthy_after_refusal,
                "{role}: failed final validation lost the idle listener"
            );
            match changed {
                "core" => {
                    assert!(!started, "{role}: changed core must prevent spawn");
                    assert!(
                        result
                            .unwrap_err()
                            .to_string()
                            .contains("baked application cannot open database")
                    );
                    assert_eq!(control.schema_version().await.unwrap(), core + 1);
                }
                "guild" => {
                    assert!(!started, "{role}: changed guild must prevent spawn");
                    assert!(
                        result
                            .unwrap_err()
                            .to_string()
                            .contains(db::APP_ONLY_SCHEMA_CHANGE_REFUSED)
                    );
                }
                "read-error" => {
                    assert!(!started, "{role}: failed final read must prevent spawn");
                    assert!(result.is_err());
                    db.with_conn(|conn| {
                        conn.execute_batch_bounded(
                            "ALTER TABLE unavailable_updates RENAME TO component_updates",
                            4_000_000,
                        )?;
                        Ok(())
                    })
                    .await
                    .unwrap();
                }
                _ => {
                    result.unwrap();
                    assert!(started, "{role}: unchanged schemas must permit spawn");
                }
            }
            if !started {
                assert!(db::read_boot_mismatch_map(&db).await.unwrap().is_empty());
                assert!(service.pending_boot_mismatch.is_empty());
            }
            control.clear_boot_mismatch(role).await.unwrap();
        }
    }
    drop(reserved);
    drop((db, control));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

#[tokio::test]
async fn outage_spawn_rereads_core_and_guild_schemas() {
    built_in_spawn_rereads_schemas("outage").await;
}

#[tokio::test]
async fn other_built_in_starts_reread_schemas() {
    for start_path in ["restore", "legacy", "restart", "rollback"] {
        built_in_spawn_rereads_schemas(start_path).await;
    }
}

#[tokio::test]
async fn outage_failed_spawn_does_not_record_running_receipt() {
    let root = std::env::temp_dir().join(format!("failed-spawn-{:032x}", rand::random::<u128>()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let baked = executable(&root, "baked").await;
    let (db, control) = open_launcher_db(&root).await;
    let core = control.schema_version().await.unwrap();
    let installed = release_at("bot", 'c', core);
    install_for_outage(&db, &control, &installed, 1_700_000_000).await;
    let (refused, reserved) = refused_registry().await;
    let mut service = controller(
        "bot",
        baked.clone(),
        Registry::new(&refused).unwrap(),
        control.clone(),
        &root,
    );
    let state = control.component("bot").await.unwrap();
    let (reached, at_spawn) = tokio::sync::oneshot::channel();
    let (resume, resumed) = tokio::sync::oneshot::channel();
    service.before_spawn_gate = Some((reached, resumed));
    let restore = tokio::spawn(async move {
        let result = service.restore(&state).await;
        (service, result)
    });
    tokio::time::timeout(Duration::from_secs(10), at_spawn)
        .await
        .unwrap()
        .unwrap();
    // Reading the real executable succeeded, but process creation will fail.
    tokio::fs::remove_file(&baked).await.unwrap();
    resume.send(()).unwrap();
    let (service, result) = restore.await.unwrap();
    assert!(result.is_err());
    assert!(service.running.is_none());
    assert!(service.pending_boot_mismatch.is_empty());
    assert!(db::read_boot_mismatch_map(&db).await.unwrap().is_empty());
    drop((service, control, db, reserved));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

#[tokio::test]
async fn runtime_outage_recovers_without_a_child_and_preserves_a_live_child() {
    for live_child in [false, true] {
        let root =
            std::env::temp_dir().join(format!("runtime-outage-{:032x}", rand::random::<u128>()));
        tokio::fs::create_dir_all(&root).await.unwrap();
        let baked = executable(&root, "baked-bot").await;
        let (db, control) = open_launcher_db(&root).await;
        let schema = control.schema_version().await.unwrap();
        let installed = release_at("bot", 'c', schema);
        let stamp = 1_700_000_000;
        install_for_outage(&db, &control, &installed, stamp).await;
        control
            .running("bot", None, fresh_observation(now()), now())
            .await
            .unwrap();
        control
            .running("api", None, fresh_observation(now()), now())
            .await
            .unwrap();
        let candidate = release_at("bot", 'd', schema);
        control
            .checked("bot", "latest", Some(candidate.clone()), None, now())
            .await
            .unwrap();
        db::request_component_install(&db, "bot", &candidate.digest, now())
            .await
            .unwrap();
        let (base, server) = status_registry(503).await;
        let mut service = controller(
            "bot",
            baked.clone(),
            Registry::new(&base).unwrap(),
            control.clone(),
            &root,
        );
        let original_pid = if live_child {
            let installed_path = root.join("installed-bot");
            tokio::fs::copy(&baked, &installed_path).await.unwrap();
            service
                .start(
                    &installed_path,
                    &installed.source_sha,
                    Some(installed.clone()),
                )
                .await
                .unwrap();
            wait_for_ready_file(&service).await;
            assert!(service.report_ready().await.unwrap());
            service.running.as_ref().unwrap().child.id()
        } else {
            // The persisted rejection is the real runtime path that retries a
            // candidate without first restoring an installed child.
            service.rejection_lookup = RejectionLookup::Loaded;
            service.rejected_candidate = Some(candidate.clone());
            service.persisted_candidate_digest = Some(candidate.digest.clone());
            None
        };
        let result = service.normal().await;
        assert!(result.is_ok(), "{result:?}");
        let child = service
            .running
            .as_ref()
            .expect("outage must leave an application running");
        if live_child {
            assert_eq!(child.child.id(), original_pid);
            assert_eq!(child.release.as_ref(), Some(&installed));
        } else {
            assert_eq!(child.path, baked);
            assert!(child.release.is_none());
        }
        wait_for_ready_file(&service).await;
        assert!(service.report_ready().await.unwrap());
        let kept = control.component("bot").await.unwrap();
        assert_eq!(kept.installed, Some(installed));
        assert_eq!(kept.installed_at, Some(stamp));
        assert!(kept.desired.is_none());
        assert_eq!(
            db::read_boot_mismatch_map(&db)
                .await
                .unwrap()
                .contains_key("bot"),
            !live_child
        );
        service.stop_application().await.unwrap();
        service.end_idle().await.unwrap();
        server.abort();
        drop((service, control, db));
        tokio::fs::remove_dir_all(root).await.unwrap();
    }
}

#[tokio::test]
async fn installed_outage_fallback_uses_the_existing_schema_and_registry_gates() {
    let root =
        std::env::temp_dir().join(format!("installed-outage-{:032x}", rand::random::<u128>()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let baked = executable(&root, "baked-bot").await;
    let (db, control) = open_launcher_db(&root).await;
    let schema = control.schema_version().await.unwrap();
    let installed = release_at("bot", 'c', schema);
    install_for_outage(&db, &control, &installed, 1_700_000_000).await;
    let state = control.component("bot").await.unwrap();
    for (status, core_offset, guild_offset, allowed) in [
        (503, 0, 0, true),
        (429, 0, 0, true),
        (503, 1, 0, false),
        (503, 0, 1, false),
        (403, 0, 0, false),
    ] {
        let (base, server) = status_registry(status).await;
        let mut service = controller(
            "bot",
            baked.clone(),
            Registry::new(&base).unwrap(),
            control.clone(),
            &root,
        );
        service.baked_compatibility.core += core_offset;
        service.baked_compatibility.guild += guild_offset;
        let fallback = service.installed_fallback(&state).await;
        assert_eq!(
            fallback.is_ok(),
            allowed,
            "status={status}, core={core_offset}, guild={guild_offset}: {fallback:?}"
        );
        if let Ok(RestartTarget {
            path,
            source_sha: sha,
            release,
        }) = fallback
        {
            assert_eq!(path, baked);
            assert_eq!(sha, service.base_sha);
            assert!(release.is_none());
            service.standby = Some(RestartTarget {
                path,
                source_sha: sha,
                release,
            });
            service
                .rollback_independent(
                    &state,
                    release_at("bot", 'd', schema),
                    "download unavailable".into(),
                )
                .await
                .unwrap();
            wait_for_ready_file(&service).await;
            assert!(service.report_ready().await.unwrap());
            assert_eq!(
                control.component("bot").await.unwrap().installed,
                Some(installed.clone())
            );
            service.stop_application().await.unwrap();
        } else {
            assert!(service.baked_fallback_installed.is_none());
            assert!(service.running.is_none());
        }
        server.abort();
    }
    drop((control, db));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

async fn cold_start_before_installed_stage(required_launcher: bool, self_update: bool) {
    for role in ["bot", "api"] {
        let root =
            std::env::temp_dir().join(format!("early-outage-{:032x}", rand::random::<u128>()));
        tokio::fs::create_dir_all(&root).await.unwrap();
        let baked = executable(&root, "baked").await;
        let (db, control) = open_launcher_db(&root).await;
        let schema = control.schema_version().await.unwrap();
        let mut installed = release_at(role, 'c', schema);
        if required_launcher {
            let launcher = installed.launcher.as_mut().unwrap();
            launcher.revision = db::LAUNCHER_REVISION + 1;
            launcher.min_revision = launcher.revision;
        } else {
            installed.min_schema = schema + 1;
            installed.max_schema = schema + 1;
            installed.result_schema = schema + 1;
        }
        install_for_outage(&db, &control, &installed, 1_700_000_000).await;
        for (status, core_offset, guild_offset, allowed) in [
            (0, 0, 0, true),
            (503, 0, 0, true),
            (429, 0, 0, true),
            (403, 0, 0, false),
            (503, 1, 0, false),
            (503, 0, 1, false),
        ] {
            let (base, server, reserved) = if status == 0 {
                let (base, socket) = refused_registry().await;
                (base, None, Some(socket))
            } else {
                let (base, server) = status_registry(status).await;
                (base, Some(server), None)
            };
            let mut service = controller(
                role,
                baked.clone(),
                Registry::new(&base).unwrap(),
                control.clone(),
                &root,
            );
            service.enabled = self_update;
            service.baked_compatibility.core += core_offset;
            service.baked_compatibility.guild += guild_offset;
            let (result, logs) = with_contract_warnings(service.normal()).await;
            if required_launcher && !self_update {
                assert!(
                    result
                        .unwrap_err()
                        .to_string()
                        .contains("self-update to be enabled")
                );
                assert!(service.running.is_none());
                assert!(service.pending_boot_mismatch.is_empty());
                assert!(db::read_boot_mismatch_map(&db).await.unwrap().is_empty());
                assert!(
                    !service.staging.exists(),
                    "disabled handoff must not stage a download"
                );
                assert!(!logs.iter().any(|line| line.contains(BUILT_IN_OUTAGE_LOG)));
            } else if allowed {
                assert!(!result.unwrap(), "outage must not request launcher reexec");
                let running = service.running.as_ref().expect("built-in child must start");
                assert_eq!(running.path, baked);
                assert!(running.release.is_none());
                wait_for_ready_file(&service).await;
                assert!(service.report_ready().await.unwrap());
                assert!(logs.iter().any(|line| line.contains(BUILT_IN_OUTAGE_LOG)));
                assert!(
                    db::read_boot_mismatch_map(&db)
                        .await
                        .unwrap()
                        .contains_key(role)
                );
            } else {
                assert!(
                    result.is_err(),
                    "{role}: status={status}, core={core_offset}, guild={guild_offset}"
                );
                assert!(service.running.is_none());
                assert!(!logs.iter().any(|line| line.contains(BUILT_IN_OUTAGE_LOG)));
            }
            assert_eq!(control.schema_version().await.unwrap(), schema);
            let state = control.component(role).await.unwrap();
            assert_eq!(state.installed, Some(installed.clone()));
            assert!(state.desired_launcher.is_none());
            assert!(!root.join("jmodguard-launcher-next").exists());
            service.stop_application().await.unwrap();
            service.end_idle().await.unwrap();
            if let Some(server) = server {
                server.abort();
            }
            drop(reserved);
        }
        drop((control, db));
        tokio::fs::remove_dir_all(root).await.unwrap();
    }
}

#[tokio::test]
async fn cold_start_schema_refusal_considers_built_in_on_outage() {
    cold_start_before_installed_stage(false, true).await;
}

#[tokio::test]
async fn cold_start_required_launcher_considers_built_in_on_outage() {
    cold_start_before_installed_stage(true, true).await;
}

#[tokio::test]
async fn cold_start_required_launcher_refuses_handoff_with_self_update_disabled() {
    cold_start_before_installed_stage(true, false).await;
}

#[tokio::test]
async fn cold_start_incompatible_installed_release_stays_refused_when_reachable() {
    let root =
        std::env::temp_dir().join(format!("early-reachable-{:032x}", rand::random::<u128>()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let baked = executable(&root, "baked").await;
    let binary = tokio::fs::read(&baked).await.unwrap();
    let (db, control) = open_launcher_db(&root).await;
    for role in ["bot", "api"] {
        let mut objects = HashMap::new();
        let installed = image(&mut objects, role, &binary);
        install_for_outage(&db, &control, &installed, 1_700_000_000).await;
        let (registry, server) = serve_objects(objects).await;
        let mut service = controller(role, baked.clone(), registry, control.clone(), &root);
        let error = service.normal().await.unwrap_err();
        assert!(
            error
                .to_string()
                .contains("installed application cannot open database")
        );
        assert!(service.running.is_none());
        assert!(
            !db::read_boot_mismatch_map(&db)
                .await
                .unwrap()
                .contains_key(role)
        );
        service.end_idle().await.unwrap();
        server.abort();
    }
    drop((control, db));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

#[tokio::test]
async fn boot_mismatch_receipts_replay_after_handoff_and_reach_the_bot_writer() {
    let root = std::env::temp_dir().join(format!("boot-replay-{:032x}", rand::random::<u128>()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let baked = executable(&root, "baked-api").await;
    let db_path = root.join("core.db");
    let db = Db::open(&db_path, 2).unwrap();
    let writer = UpdateControl::from_application(&db);
    let schema = writer.schema_version().await.unwrap();
    let installed = release_at("api", 'c', schema);
    let stamp = 1_700_000_000;
    install_for_outage(&db, &writer, &installed, stamp).await;
    let secret = "x".repeat(32);
    let mut cfg = jmodguard::config::BotProcessConfig::default();
    cfg.db.path = db_path.clone();
    cfg.bot.control_bind = format!("{}:0", std::net::Ipv4Addr::LOCALHOST);
    cfg.bot.control_secret = jmodguard::config::ControlSecret::new(secret.clone());
    let bot = jmodguard_bot::state::BotState::new(cfg, db.clone()).unwrap();
    let bound = jmodguard_bot::control_server::spawn(Arc::clone(&bot))
        .unwrap()
        .unwrap();
    let link = jmodguard::control::try_writer_link(&bound.to_string(), &secret)
        .unwrap()
        .unwrap();
    let control = UpdateControl::open(&read_only_options(&db_path))
        .unwrap()
        .unwrap()
        .with_writer_link(link);
    let (refused, reserved) = refused_registry().await;
    let mut service = controller(
        "api",
        baked.clone(),
        Registry::new(&refused).unwrap(),
        control.clone(),
        &root,
    );
    service.normal().await.unwrap();
    wait_for_ready_file(&service).await;
    assert!(
        !service.report_ready().await.unwrap(),
        "activation still waits for its own receipt"
    );
    assert!(
        service.running.is_some(),
        "unsaved receipts must not stop the ready process"
    );
    assert!(db::read_boot_mismatch_map(&db).await.unwrap().is_empty());
    assert!(matches!(
        service.pending_boot_mismatch.front(),
        Some(PendingBootMismatch::Record { .. })
    ));

    let mut objects = HashMap::new();
    let launcher = image(&mut objects, "api", &tokio::fs::read(&baked).await.unwrap());
    let (registry, server) = serve_objects(objects).await;
    service.registry = registry.clone();
    service.activation_receipts.schedule = ReceiptSchedule::Ready;
    assert!(matches!(
        service.handoff(&launcher, None, false).await.unwrap(),
        ControlStep::Reexec
    ));
    drop(service);
    let mut service = controller(
        "api",
        baked.clone(),
        Registry::new(&refused).unwrap(),
        control.clone(),
        &root,
    );
    service.load_boot_mismatch_handoff().await.unwrap();
    assert!(matches!(
        service.pending_boot_mismatch.front(),
        Some(PendingBootMismatch::Record { .. })
    ));
    service.normal().await.unwrap();
    wait_for_ready_file(&service).await;
    bot.activation.mark_lock_held(true);
    assert!(
        db::claim_active_bot(
            &db,
            bot.activation.instance(),
            jmodguard::control::now_ms(),
            Arc::new(std::sync::atomic::AtomicBool::new(false))
        )
        .await
        .unwrap()
    );
    service.boot_receipts.schedule = ReceiptSchedule::Ready;
    service.activation_receipts.schedule = ReceiptSchedule::Ready;
    service.tick_control().await.unwrap();
    assert!(service.readiness_receipt == ReadinessReceipt::Recorded);
    assert!(service.pending_boot_mismatch.is_empty());
    let mismatch = db::read_boot_mismatch_map(&db).await.unwrap();
    assert_eq!(mismatch["api"].expected.release_id, installed.release_id);
    assert_eq!(mismatch["api"].running, service.base_sha);

    // The same real control server refuses Clear while it is not the writer.
    bot.activation.mark_lock_held(false);
    let error = service.clear_boot_mismatch_when_saved().await.unwrap_err();
    assert!(error.is::<db::ReceiptNotSaved>());
    assert!(
        db::read_boot_mismatch_map(&db)
            .await
            .unwrap()
            .contains_key("api")
    );
    service.registry = registry;
    assert!(matches!(
        service.handoff(&launcher, None, false).await.unwrap(),
        ControlStep::Reexec
    ));
    drop(service);
    let mut service = controller(
        "api",
        baked,
        Registry::new(&refused).unwrap(),
        control.clone(),
        &root,
    );
    service.load_boot_mismatch_handoff().await.unwrap();
    assert!(matches!(
        service.pending_boot_mismatch.front(),
        Some(PendingBootMismatch::Clear)
    ));
    bot.activation.mark_lock_held(true);
    service.flush_pending_boot_mismatch().await.unwrap();
    assert!(db::read_boot_mismatch_map(&db).await.unwrap().is_empty());
    assert!(service.pending_boot_mismatch.is_empty());
    // A refused download also retries its stopped diagnostic without a child.
    bot.activation.mark_lock_held(false);
    let (base, refusal_server) = status_registry(403).await;
    service.registry = Registry::new(&base).unwrap();
    assert!(service.normal().await.is_err());
    assert!(service.running.is_none());
    assert!(
        matches!(service.pending_boot_mismatch.front(), Some(PendingBootMismatch::Record { running, .. }) if running.is_empty())
    );
    bot.activation.mark_lock_held(true);
    service.boot_receipts.schedule = ReceiptSchedule::Ready;
    service.flush_pending_boot_mismatch().await.unwrap();
    let stopped = db::read_boot_mismatch_map(&db).await.unwrap();
    assert!(stopped["api"].running.is_empty());
    assert_eq!(stopped["api"].reason, "registry download failed");
    refusal_server.abort();
    let kept = writer.component("api").await.unwrap();
    assert_eq!(kept.installed.unwrap().digest, installed.digest);
    assert_eq!(kept.installed_at, Some(stamp));
    server.abort();
    drop((service, control, writer, bot, db, reserved));
    tokio::fs::remove_dir_all(root).await.unwrap();
}

#[tokio::test]
async fn permanent_registry_boot_failure_records_a_stopped_application() {
    let root = std::env::temp_dir().join(format!("boot-refusal-{:032x}", rand::random::<u128>()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let (db, control) = open_launcher_db(&root).await;
    let installed = release_at("api", 'c', control.schema_version().await.unwrap());
    install_for_outage(&db, &control, &installed, 1_700_000_000).await;
    let (base, server) = status_registry(403).await;
    let mut service = controller(
        "api",
        root.join("baked"),
        Registry::new(&base).unwrap(),
        control.clone(),
        &root,
    );
    assert!(service.normal().await.is_err());
    assert!(service.running.is_none());
    let mismatch = db::read_boot_mismatch_map(&db).await.unwrap();
    assert!(mismatch["api"].running.is_empty());
    assert_eq!(mismatch["api"].expected.release_id, installed.release_id);
    assert_eq!(mismatch["api"].reason, "registry download failed");
    assert_eq!(
        control
            .component("api")
            .await
            .unwrap()
            .installed
            .unwrap()
            .digest,
        installed.digest
    );
    server.abort();
    drop((service, control, db));
    tokio::fs::remove_dir_all(root).await.unwrap();
}
