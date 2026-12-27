use std::time::{Duration, Instant};

#[test]
fn std_unpaused() {
    let _ = Instant::now();
    std::thread::sleep(Duration::ZERO);
}

#[tokio::test]
async fn tokio_before_later_pause() {
    let _ = tokio::time::Instant::now();
    tokio::time::sleep(Duration::ZERO).await;
    tokio::time::pause();
}

#[tokio::test(start_paused = true)]
async fn tokio_starts_paused() {
    let _ = tokio::time::Instant::now();
    tokio::time::sleep(Duration::ZERO).await;
}
