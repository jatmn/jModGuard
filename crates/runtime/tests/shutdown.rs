#![cfg(unix)]

use std::process::Command;
use std::time::Duration;

#[tokio::test(flavor = "current_thread")]
async fn sigterm_is_captured_before_the_listener_task_runs() {
    jmodguard_runtime::arm_shutdown_listener();
    // No await on this thread until after the signal. The listener task can
    // only start receiving once SIGTERM has already been sent.
    let status = Command::new("kill")
        .arg("-TERM")
        .arg(std::process::id().to_string())
        .status()
        .unwrap();
    assert!(status.success());
    tokio::time::timeout(Duration::from_secs(5), jmodguard_runtime::shutdown_signal())
        .await
        .expect("the first waiter must observe the signal sent after arming");
}
