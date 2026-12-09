//! A child started by a revision-2 launcher answers health and stays up.
//! Revision 7 and a standalone start pass the gate.
#![cfg(test)]
use std::io::Read;
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

struct Running {
    child: Child,
    log: Arc<Mutex<String>>,
    /// Disconnects once both output pipes reach end of file.
    pipes_closed: mpsc::Receiver<()>,
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn spawn(envs: &[(&str, &str)]) -> Running {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_jmodguard-api"));
    cmd.env_clear()
        .env("JMODGUARD_CONFIG", "/no/such/jmodguard-config.toml")
        .env("JMODGUARD_LOG_LEVEL", "info")
        .env("JMODGUARD_LOG_DIRECTORY", "")
        .envs(envs.iter().copied())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    let log = Arc::new(Mutex::new(String::new()));
    let (open, pipes_closed) = mpsc::channel();
    if let Some(pipe) = child.stdout.take() {
        pump(pipe, Arc::clone(&log), open.clone());
    }
    if let Some(pipe) = child.stderr.take() {
        pump(pipe, Arc::clone(&log), open);
    }
    Running {
        child,
        log,
        pipes_closed,
    }
}

fn pump<R: Read + Send + 'static>(mut pipe: R, log: Arc<Mutex<String>>, open: mpsc::Sender<()>) {
    std::thread::spawn(move || {
        let mut buf = [0u8; 1024];
        loop {
            match pipe.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => log
                    .lock()
                    .unwrap()
                    .push_str(&String::from_utf8_lossy(&buf[..n])),
            }
        }
        drop(open);
    });
}

fn wait_log(running: &Running, needle: &str) -> String {
    let started = Instant::now();
    loop {
        let text = running.log.lock().unwrap().clone();
        if text.contains(needle) {
            return text;
        }
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "timed out waiting for {needle}\n{text}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Waits until the child has installed its SIGTERM handler, so the signal
/// reaches the shutdown path rather than the default disposition.
fn wait_sigterm_handler(running: &Running) {
    let status = format!("/proc/{}/status", running.child.id());
    let started = Instant::now();
    loop {
        let caught = std::fs::read_to_string(&status)
            .unwrap()
            .lines()
            .find_map(|line| line.strip_prefix("SigCgt:"))
            .and_then(|mask| u64::from_str_radix(mask.trim(), 16).ok())
            .unwrap();
        // SigCgt bit n - 1 is signal n; SIGTERM is 15.
        if caught & (1 << 14) != 0 {
            return;
        }
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "the child did not install a SIGTERM handler"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Waits for the child to close its output, then reaps it within the same budget.
fn wait_exit(running: &mut Running, failure: &str, log: &str) -> ExitStatus {
    let budget = Duration::from_secs(10);
    let deadline = Instant::now() + budget;
    let closed = running.pipes_closed.recv_timeout(budget);
    assert_eq!(
        closed,
        Err(mpsc::RecvTimeoutError::Disconnected),
        "{failure}\n{log}"
    );
    loop {
        match running.child.try_wait() {
            Ok(Some(status)) => return status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = running.child.kill();
                    let _ = running.child.wait();
                    panic!("{failure}: child stayed alive after output closed\n{log}");
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(error) => panic!("{failure}: try_wait failed: {error}\n{log}"),
        }
    }
}

fn health_addr(log: &str) -> String {
    let start = log.find("health listener").expect(log);
    let http = log[start..].find("http://").unwrap() + start + "http://".len();
    let end = log[http..].find("/health").unwrap() + http;
    log[http..end].to_string()
}

fn get(addr: &str, path: &str) -> String {
    let mut stream = std::net::TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    use std::io::Write;
    // The startup listener can answer after its first read. Do not let
    // formatting split the request into separately scheduled socket writes.
    let request = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).unwrap();
    let mut body = String::new();
    let _ = stream.read_to_string(&mut body);
    body
}

fn root(label: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("api-launcher-{label}-{}", std::process::id()));
    std::fs::create_dir_all(&path).unwrap();
    path
}

#[test]
fn revision_two_api_child_answers_health_and_does_not_exit() {
    let dir = root("rev2");
    let mut running = spawn(&[
        ("JMODGUARD_WEB_BIND", "127.0.0.1:0"),
        ("JMODGUARD_READY_FILE", dir.join("ready").to_str().unwrap()),
        ("JMODGUARD_UPDATE_MAINTENANCE", "0"),
    ]);
    wait_log(
        &running,
        "this release requires launcher revision 7; the running launcher is revision 2",
    );
    let log = wait_log(&running, "health listener");
    let addr = health_addr(&log);
    let health = get(&addr, "/health");
    assert!(health.starts_with("HTTP/1.1 200"), "{health}");
    let ready = get(&addr, "/ready");
    assert!(ready.starts_with("HTTP/1.1 503"), "{ready}");
    assert!(running.child.try_wait().unwrap().is_none());
    // The refused child idles until it is told to stop: its exit follows the
    // stop signal rather than the launcher gate.
    wait_sigterm_handler(&running);
    assert!(
        Command::new("kill")
            .arg("-TERM")
            .arg(running.child.id().to_string())
            .status()
            .unwrap()
            .success()
    );
    let status = wait_exit(&mut running, "refused API did not stop on SIGTERM", &log);
    let log = running.log.lock().unwrap().clone();
    let signal = log.find("stop signal arrived (api)").expect(&log);
    let stopped = log.find("API process stopped").expect(&log);
    assert!(
        signal < stopped,
        "the API stopped before the stop signal\n{log}"
    );
    assert_eq!(
        status.code(),
        Some(0),
        "SIGTERM is an intentional clean exit\n{log}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn revision_seven_api_child_passes_the_launcher_gate() {
    let dir = root("rev7");
    let mut running = spawn(&[
        ("JMODGUARD_WEB_BIND", "127.0.0.1:0"),
        ("JMODGUARD_READY_FILE", dir.join("ready").to_str().unwrap()),
        ("JMODGUARD_UPDATE_MAINTENANCE", "0"),
        ("JMODGUARD_LAUNCHER_REVISION", "7"),
    ]);
    let log = wait_log(&running, "Discord OAuth credentials required");
    assert!(!log.contains("requires launcher revision"));
    wait_exit(
        &mut running,
        "revision 7 API did not continue past the launcher gate",
        &log,
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn standalone_api_without_launcher_markers_is_not_gated() {
    let mut running = spawn(&[("JMODGUARD_WEB_BIND", "127.0.0.1:0")]);
    let log = wait_log(&running, "Discord OAuth credentials required");
    assert!(!log.contains("requires launcher revision"));
    wait_exit(
        &mut running,
        "standalone API did not continue past startup",
        &log,
    );
}
