//! Bounded process-local display data for Discord profiles, guild lists and
//! unfinished server access checks.

use parking_lot::Mutex;
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Instant;

use super::GuildList;
use super::discovery::LoggedFailure;
use super::oauth::{DiscordUser, PermissionsField};

// A typical profile uses hundreds of bytes and guild lists vary by orders of
// magnitude. Cap the entry metadata separately from the estimated payload.
const MAX_USERS: usize = 1024;
const PROFILE_PAYLOAD_BUDGET: usize = 512 * 1024;
const GUILD_PAYLOAD_BUDGET: usize = 8 * 1024 * 1024;

struct Entry<T> {
    data: Arc<(Instant, T)>,
    last_used: Instant,
    payload_bytes: usize,
}

struct Entries<T> {
    users: HashMap<u64, Entry<T>>,
    recency: BTreeSet<(Instant, u64)>,
    payload_bytes: usize,
    // A vacant key may have lost a newer entry. Keep a conservative cutoff
    // for new admissions without retaining one timestamp per evicted user.
    evicted_through: Option<Instant>,
}

impl<T> Entries<T> {
    fn remove(&mut self, user: &u64) -> Option<Instant> {
        let entry = self.users.remove(user)?;
        self.recency.remove(&(entry.last_used, *user));
        self.payload_bytes -= entry.payload_bytes;
        Some(entry.data.0)
    }

    fn evict(&mut self, user: &u64) {
        if let Some(observed_at) = self.remove(user) {
            self.evicted_through = self.evicted_through.max(Some(observed_at));
        }
    }
}

/// Freshness stays with the observation. Hits update only the eviction order.
/// A cache miss takes no recency work, and removal walks only the evicted keys.
pub(super) struct DisplayCache<T> {
    entries: Mutex<Entries<T>>,
    max_users: usize,
    max_payload_bytes: usize,
    heap_bytes: fn(&T) -> usize,
}

impl<T> DisplayCache<T> {
    fn new(max_users: usize, max_payload_bytes: usize, heap_bytes: fn(&T) -> usize) -> Self {
        Self {
            entries: Mutex::new(Entries {
                users: HashMap::new(),
                recency: BTreeSet::new(),
                payload_bytes: 0,
                evicted_through: None,
            }),
            max_users,
            max_payload_bytes,
            heap_bytes,
        }
    }

    // Release the lock before a caller clones a list or uses it for display.
    pub(super) fn get(&self, user: &u64) -> Option<Arc<(Instant, T)>> {
        let mut entries = self.entries.lock();
        let entry = entries.users.get_mut(user)?;
        let data = Arc::clone(&entry.data);
        let now = Instant::now();
        let last_used = std::mem::replace(&mut entry.last_used, now);
        entries.recency.remove(&(last_used, *user));
        entries.recency.insert((now, *user));
        Some(data)
    }

    /// Observations from concurrent logins can finish in any order. Keep the
    /// newer retained value, and skip weighing older and reused snapshots.
    pub(super) fn insert(&self, user: u64, data: (Instant, T)) {
        let mut entries = self.entries.lock();
        let last_observed_at = entries
            .users
            .get(&user)
            .map(|entry| entry.data.0)
            .or(entries.evicted_through);
        if last_observed_at.is_some_and(|observed_at| observed_at >= data.0) {
            return;
        }
        let payload_bytes = size_of::<(Instant, T)>().saturating_add((self.heap_bytes)(&data.1));
        let _ = entries.remove(&user);
        let Some(available_bytes) = self.max_payload_bytes.checked_sub(payload_bytes) else {
            // Still serve the live response. It cannot fit in the display cache.
            entries.evicted_through = entries.evicted_through.max(Some(data.0));
            return;
        };
        while entries.users.len() >= self.max_users || entries.payload_bytes > available_bytes {
            let Some(&(_, oldest)) = entries.recency.first() else {
                return;
            };
            entries.evict(&oldest);
        }
        let last_used = Instant::now();
        entries.users.insert(
            user,
            Entry {
                data: Arc::new(data),
                last_used,
                payload_bytes,
            },
        );
        entries.recency.insert((last_used, user));
        entries.payload_bytes += payload_bytes;
    }

    #[cfg(test)]
    pub(super) fn clear(&self) {
        let mut entries = self.entries.lock();
        entries.users.clear();
        entries.recency.clear();
        entries.payload_bytes = 0;
        entries.evicted_through = None;
    }

    #[cfg(test)]
    pub(super) fn usage(&self) -> (usize, usize) {
        let entries = self.entries.lock();
        assert!(entries.users.len() <= self.max_users);
        assert!(entries.payload_bytes <= self.max_payload_bytes);
        (entries.users.len(), entries.payload_bytes)
    }
}

impl DisplayCache<DiscordUser> {
    pub(super) fn profiles() -> Self {
        Self::new(MAX_USERS, PROFILE_PAYLOAD_BUDGET, |user| {
            user.id.capacity()
                + user.username.capacity()
                + user.global_name.as_ref().map_or(0, String::capacity)
                + user.avatar.as_ref().map_or(0, String::capacity)
        })
    }
}

impl DisplayCache<Vec<LoggedFailure>> {
    pub(super) fn logged_failures() -> Self {
        Self::new(MAX_USERS, PROFILE_PAYLOAD_BUDGET, |failures| {
            failures.capacity() * size_of::<LoggedFailure>()
                + failures
                    .iter()
                    .map(|(_, guild_id, _)| guild_id.as_ref().map_or(0, String::capacity))
                    .sum::<usize>()
        })
    }
}

impl DisplayCache<GuildList> {
    pub(super) fn guild_lists() -> Self {
        Self::new(MAX_USERS, GUILD_PAYLOAD_BUDGET, |guilds| {
            std::mem::size_of_val(guilds.as_ref())
                + guilds
                    .iter()
                    .map(|guild| {
                        guild.id.capacity()
                            + guild.name.capacity()
                            + guild.icon.as_ref().map_or(0, String::capacity)
                            + match &guild.permissions {
                                Some(PermissionsField::String(value)) => value.capacity(),
                                _ => 0,
                            }
                    })
                    .sum::<usize>()
        })
    }
}
