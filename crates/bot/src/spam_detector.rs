//! Bookkeeping shared by exact-image and exact-text observations.
use std::collections::HashMap;
use std::time::{Duration, Instant};

pub(crate) const KEEP: Duration = Duration::from_secs(660);
pub(crate) type Key = (u64, u64, u64); // guild/channel/message

#[derive(Clone, Copy)]
pub(crate) struct AdmitSubject {
    pub(crate) guild: u64,
    pub(crate) author: u64,
}

#[cfg(test)]
pub(crate) const TEST_SUBJECT: AdmitSubject = AdmitSubject {
    guild: 1,
    author: 2,
};

#[derive(Clone, Copy, Debug)]
pub(crate) struct ReportWindow {
    pub(crate) token: (u64, u64),
    pub(crate) until: Instant,
}

impl ReportWindow {
    // A late completion must not release a replacement reservation.
    pub(crate) fn matches(self, token: (u64, u64), until: Instant) -> bool {
        self.token == token && self.until == until
    }
}

/// Return both byte charges when a post leaves the message index.
pub(crate) fn remove_indexed_post(
    index: &mut HashMap<Key, u64>,
    key: Key,
    cost: usize,
    bytes: &mut usize,
    guild_bytes: &mut usize,
) {
    index.remove(&key);
    *bytes -= cost;
    *guild_bytes -= cost;
}
