//! Stagger ordinary pollers at startup while preserving their configured periods.

use std::time::Duration;
use tokio::time::{Instant, Interval, MissedTickBehavior};

/// Each poller has its own phase so random jitter cannot put two simultaneous
/// starts in the same 100 ms window. Lease renewals schedule their own retries.
#[derive(Clone, Copy)]
pub enum IdlePoll {
    Enrollment,
    Actions,
    Erasure,
    BanRecovery,
    Nicknames,
    BotVersions,
    ApiVersions,
    Updater,
    BotResources,
    ApiResources,
    UserErasure,
}

impl IdlePoll {
    pub fn first_tick(self, start: Instant) -> Instant {
        let phase_ms = (self as u64 + 1) * 120;
        let jitter_ms = rand::random_range(0..20);
        start + Duration::from_millis(phase_ms + jitter_ms)
    }

    pub fn interval(self, start: Instant, period: Duration) -> Interval {
        let mut interval = tokio::time::interval_at(self.first_tick(start), period);
        interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
        interval
    }
}
