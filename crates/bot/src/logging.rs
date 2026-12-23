//! Event routing: renders a template for an event type and posts it to the
//! configured guild-scoped log channel. Routine delivery never archives an event.

use serenity::builder::{CreateAllowedMentions, CreateAttachment, CreateEmbed, CreateMessage};
use serenity::client::Context;
use serenity::model::event::MessageUpdateEvent;
use serenity::model::guild::audit_log::{Action, AuditLogs, MemberAction};
use serenity::model::id::{ChannelId, GuildId, MessageId};
use std::sync::Arc;

use crate::db::guild_data::MessageSnapshot;
use crate::state::BotState;
use crate::{db, templates};
use parking_lot::Mutex;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::time::{Duration, Instant};
use tokio::{sync::watch, time::Instant as TokioInstant};

mod cleanup_incident;
#[cfg(test)]
pub(crate) use cleanup_incident::flush as flush_cleanup_reports;
pub(crate) use cleanup_incident::{
    Cleanup, CleanupIncidents, CleanupRule, begin_cleanup, claim_cleanup_gateway,
    cleanup_delete_failure, persist_cleanup_observations,
};
pub use cleanup_incident::{flush_cleanup_on_shutdown, run_cleanup_reports};

const SNIPPET_KEEP: Duration = Duration::from_secs(600);
const SNIPPETS_PER_GUILD: usize = 64;
pub(crate) const EDIT_REPORT_KEEP: Duration = Duration::from_secs(10);
const EDIT_REPORT_LIMIT: usize = 4096;
const MEMBER_JOINS_LIMIT: usize = 4096;
pub(crate) const MEMBER_JOINS_KEEP: Duration = Duration::from_secs(3600);
pub(crate) const REJOIN_NOTE_DELIVERY_LIMIT: usize = 4096;
const REJOIN_NOTE_PRUNE_BATCH: usize = 64;
const MEMBER_AUDIT_KEEP: Duration = Duration::from_secs(30);
const MEMBER_AUDIT_LIMIT: usize = 4096;
const MEMBER_AUDIT_LATEST_DELTA_MS: i64 = 3_000;
const MEMBER_AUDIT_RETRY_DELAY: Duration = Duration::from_millis(500);
const SHUTDOWN_NOTICE_PHASE: Duration = Duration::from_secs(3);

#[cfg(test)]
type AutomodVarsCaptureSlot = Arc<parking_lot::Mutex<Vec<BTreeMap<String, String>>>>;

#[cfg(test)]
tokio::task_local! {
    static AUTOMOD_VARS_CAPTURE: AutomodVarsCaptureSlot;
    static BEFORE_EDIT_DESTINATION_RECHECK: Box<dyn Fn() + Send + Sync>;
}

#[cfg(test)]
pub(crate) async fn with_automod_vars_capture<F, T>(capture: AutomodVarsCaptureSlot, f: F) -> T
where
    F: std::future::Future<Output = T>,
{
    AUTOMOD_VARS_CAPTURE.scope(capture, f).await
}

#[cfg(test)]
pub(crate) struct AutomodEmitPause {
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

#[cfg(test)]
impl AutomodEmitPause {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            entered: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        })
    }

    pub(crate) async fn wait_entered(&self) {
        self.entered.notified().await;
    }

    pub(crate) fn release(&self) {
        self.release.notify_one();
    }
}

#[cfg(test)]
type AutomodEmitPauseSlot = Arc<AutomodEmitPause>;

#[cfg(test)]
tokio::task_local! {
    static AUTOMOD_EMIT_PAUSE: AutomodEmitPauseSlot;
}

#[cfg(test)]
pub(crate) async fn with_automod_emit_pause<F, T>(pause: AutomodEmitPauseSlot, f: F) -> T
where
    F: std::future::Future<Output = T>,
{
    AUTOMOD_EMIT_PAUSE.scope(pause, f).await
}

/// Display-only correlation state. No entry may explain two reports, and an
/// unresolved observation must not donate a delayed entry to a later action.
#[derive(Default)]
pub struct MemberAuditClaims {
    inner: Mutex<MemberAuditState>,
    fetches: MemberAuditFetches,
}

type MemberAuditKey = (u64, u64, u8);
type MemberAuditFetchKey = (GuildId, u8);
type MemberAuditPage = Result<Arc<AuditLogs>, ()>;
type MemberAuditPageSender = watch::Sender<Option<MemberAuditPage>>;
type MemberAuditFetches = Mutex<HashMap<MemberAuditFetchKey, MemberAuditFetch>>;

struct MemberAuditFetch {
    started: TokioInstant,
    sender: MemberAuditPageSender,
}

enum MemberAuditPageRequest<'a> {
    Fetch(MemberAuditFetchGuard<'a>),
    Wait(watch::Receiver<Option<MemberAuditPage>>),
}

/// Keeps only the current in-progress request discoverable. An older request
/// may finish for its original waiters after a fresher request starts.
struct MemberAuditFetchGuard<'a> {
    fetches: &'a MemberAuditFetches,
    key: MemberAuditFetchKey,
    sender: Option<MemberAuditPageSender>,
}

impl MemberAuditFetchGuard<'_> {
    fn unregister(&mut self) -> Option<MemberAuditPageSender> {
        let sender = self.sender.take()?;
        let mut fetches = self.fetches.lock();
        if fetches
            .get(&self.key)
            .is_some_and(|fetch| fetch.sender.same_channel(&sender))
        {
            fetches.remove(&self.key);
        }
        Some(sender)
    }

    fn publish(mut self, page: MemberAuditPage) {
        // New readers must fetch a new page as soon as this one finishes.
        if let Some(sender) = self.unregister() {
            sender.send_replace(Some(page));
        }
    }
}

impl Drop for MemberAuditFetchGuard<'_> {
    fn drop(&mut self) {
        // Cancellation closes the channel, so a waiter can fetch for itself.
        drop(self.unregister());
    }
}

// Inserts and replacements occur under the claims lock, in timestamp order.
type AuditRecords<K, V> = hashlink::LinkedHashMap<K, V, std::collections::hash_map::RandomState>;

#[derive(Default)]
struct MemberAuditState {
    claimed: AuditRecords<(u64, u64), Instant>,
    subjects: AuditRecords<MemberAuditKey, MemberAuditSubject>,
    next_generation: u64,
    saturated_until: Option<Instant>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AuditAttribution {
    Unresolved,
    Claimed,
}

struct MemberAuditSubject {
    generation: u64,
    observed_ms: i64,
    uncertain_through: Option<i64>,
    attribution: AuditAttribution,
    at: Instant,
}

pub(crate) struct MemberAuditObservation {
    guild: u64,
    target: u64,
    action: Action,
    observed_ms: i64,
    observed_at: TokioInstant,
    generation: Option<u64>,
}

impl MemberAuditState {
    fn unclaimed_subject(
        &self,
        observation: &MemberAuditObservation,
    ) -> Option<(MemberAuditKey, &MemberAuditSubject)> {
        let generation = observation.generation?;
        let key = (
            observation.guild,
            observation.target,
            observation.action.num(),
        );
        let subject = self.subjects.get(&key)?;
        (subject.generation == generation
            && subject.attribution == AuditAttribution::Unresolved
            && subject.at.elapsed() < MEMBER_AUDIT_KEEP)
            .then_some((key, subject))
    }

    fn claimable_subject(
        &self,
        observation: &MemberAuditObservation,
    ) -> Option<(MemberAuditKey, &MemberAuditSubject)> {
        let subject = self.unclaimed_subject(observation)?;
        if self
            .saturated_until
            .is_some_and(|until| Instant::now() < until)
        {
            return None;
        }
        // A full table has room for a claim if its oldest receipt has expired.
        (self.claimed.len() < MEMBER_AUDIT_LIMIT
            || self
                .claimed
                .front()
                .is_some_and(|(_, at)| at.elapsed() >= MEMBER_AUDIT_KEEP))
        .then_some(subject)
    }

    fn prune(&mut self) {
        let now = Instant::now();
        while self
            .claimed
            .front()
            .is_some_and(|(_, at)| now.duration_since(*at) >= MEMBER_AUDIT_KEEP)
        {
            self.claimed.pop_front();
        }
        while self
            .subjects
            .front()
            .is_some_and(|(_, subject)| now.duration_since(subject.at) >= MEMBER_AUDIT_KEEP)
        {
            self.subjects.pop_front();
        }
    }
}

impl MemberAuditClaims {
    pub(crate) fn prune(&self) {
        let mut state = self.inner.lock();
        state.prune();
        if state.claimed.capacity() > state.claimed.len().saturating_mul(4).max(64) {
            state.claimed.shrink_to_fit();
        }
        if state.subjects.capacity() > state.subjects.len().saturating_mul(4).max(64) {
            state.subjects.shrink_to_fit();
        }
    }

    pub(crate) fn observe_event(
        &self,
        guild: u64,
        target: u64,
        event: &str,
        observed_ms: i64,
    ) -> Option<MemberAuditObservation> {
        member_audit_action(event).map(|action| self.observe(guild, action, target, observed_ms))
    }

    fn observe(
        &self,
        guild: u64,
        action: Action,
        target: u64,
        observed_ms: i64,
    ) -> MemberAuditObservation {
        let observed_at = TokioInstant::now();
        let mut state = self.inner.lock();
        state.prune();
        let key = (guild, target, action.num());
        let mut observation = MemberAuditObservation {
            guild,
            target,
            action,
            observed_ms,
            observed_at,
            generation: None,
        };
        if state.subjects.len() >= MEMBER_AUDIT_LIMIT && !state.subjects.contains_key(&key) {
            // An untracked event must not later donate an apparently unique entry.
            state.saturated_until = Some(Instant::now() + MEMBER_AUDIT_KEEP);
            return observation;
        }
        let uncertain_through = state.subjects.get(&key).and_then(|previous| {
            let unresolved = (previous.attribution == AuditAttribution::Unresolved)
                .then_some(previous.observed_ms + MEMBER_AUDIT_LATEST_DELTA_MS);
            previous.uncertain_through.max(unresolved)
        });
        state.next_generation = state.next_generation.wrapping_add(1);
        let generation = state.next_generation;
        state.subjects.insert(
            key,
            MemberAuditSubject {
                generation,
                observed_ms,
                uncertain_through,
                attribution: AuditAttribution::Unresolved,
                at: Instant::now(),
            },
        );
        observation.generation = Some(generation);
        observation
    }

    fn can_claim(&self, observation: &MemberAuditObservation) -> bool {
        self.inner.lock().claimable_subject(observation).is_some()
    }

    pub(crate) fn can_claim_eagerly(&self, observation: &MemberAuditObservation) -> bool {
        self.inner
            .lock()
            .claimable_subject(observation)
            .is_some_and(|(_, subject)| {
                subject.uncertain_through.is_none_or(|through| {
                    through < observation.observed_ms + MEMBER_AUDIT_LATEST_DELTA_MS
                })
            })
    }

    fn join_page_request(
        &self,
        key: MemberAuditFetchKey,
        earliest_start: TokioInstant,
    ) -> MemberAuditPageRequest<'_> {
        let mut fetches = self.fetches.lock();
        let now = TokioInstant::now();
        if let Some(fetch) = fetches.get(&key)
            && now.saturating_duration_since(fetch.started) < MEMBER_AUDIT_RETRY_DELAY
            && fetch.started >= earliest_start
        {
            return MemberAuditPageRequest::Wait(fetch.sender.subscribe());
        }
        // Gateway bans and report enrichment both hold a log delivery slot
        // for the lookup. Those slots bound concurrent registrations.
        let (sender, _) = watch::channel(None);
        fetches.insert(
            key,
            MemberAuditFetch {
                started: now,
                sender: sender.clone(),
            },
        );
        MemberAuditPageRequest::Fetch(MemberAuditFetchGuard {
            fetches: &self.fetches,
            key,
            sender: Some(sender),
        })
    }

    async fn fetch_page(
        &self,
        sink: &impl LogDelivery,
        guild: GuildId,
        observation: &MemberAuditObservation,
        earliest_start: TokioInstant,
        deadline: TokioInstant,
    ) -> Option<Arc<AuditLogs>> {
        let key = (guild, observation.action.num());
        let now = TokioInstant::now();
        let remaining = deadline.saturating_duration_since(now);
        let share_until = now + (remaining / 2).min(MEMBER_AUDIT_RETRY_DELAY);
        while self.can_claim(observation) {
            let now = TokioInstant::now();
            if now >= deadline {
                return None;
            }
            if now >= share_until {
                // Leave the original request running and use the rest of
                // this round's budget for an independent GET.
                return sink
                    .member_audit(guild, observation.action)
                    .await
                    .ok()
                    .map(Arc::new);
            }
            match self.join_page_request(key, earliest_start) {
                MemberAuditPageRequest::Fetch(request) => {
                    let page = sink
                        .member_audit(guild, observation.action)
                        .await
                        .map(Arc::new)
                        .map_err(|_| ());
                    request.publish(page.clone());
                    return page.ok();
                }
                MemberAuditPageRequest::Wait(mut waiter) => {
                    if let Ok(Ok(page)) =
                        tokio::time::timeout_at(share_until, waiter.wait_for(Option::is_some)).await
                    {
                        return page.clone().and_then(Result::ok);
                    }
                    // Recheck eligibility before sharing again or fetching
                    // independently once the shared wait expires.
                }
            }
        }
        None
    }

    fn claim(
        &self,
        observation: &MemberAuditObservation,
        logs: &AuditLogs,
    ) -> Option<BTreeMap<String, String>> {
        let mut state = self.inner.lock();
        state.prune();
        let (key, subject) = state.claimable_subject(observation)?;
        let uncertain_through = subject.uncertain_through;
        let (entry, vars) = member_audit_vars(
            logs,
            observation.action,
            observation.target,
            observation.observed_ms,
            |id| {
                state.claimed.contains_key(&(observation.guild, id))
                    || uncertain_through.is_some_and(|through| {
                        serenity::model::id::AuditLogEntryId::new(id)
                            .created_at()
                            .timestamp_millis()
                            <= through
                    })
            },
        )?;
        // Do not evict a live receipt and make an old entry reusable.
        if state.claimed.len() >= MEMBER_AUDIT_LIMIT {
            return None;
        }
        state
            .claimed
            .insert((observation.guild, entry), Instant::now());
        state.subjects.get_mut(&key)?.attribution = AuditAttribution::Claimed;
        Some(vars)
    }
}

/// Only join timestamps already supplied with recent messages, never a roster
/// or message archive. Serenity does not retain Message.member in its cache.
#[derive(Default)]
pub struct MemberJoinContext {
    inner: Mutex<MemberJoinEntries>,
}

type MemberJoinKey = (u64, u64);

#[derive(Default)]
struct MemberJoinEntries {
    by_member: HashMap<MemberJoinKey, (serenity::model::Timestamp, Instant)>,
    // One age key per member under the same lock, including after refreshes.
    by_age: BTreeSet<(Instant, MemberJoinKey)>,
}

type RejoinStayKey = (u64, u64, String);

#[derive(Clone, Copy)]
struct RejoinCacheEntry {
    updated_at: Instant,
    seq: u64,
}

/// Suppresses duplicate member-rejoin notes for the current stay while still
/// allowing redelivery after a failed first attempt within a bounded window.
#[derive(Default)]
struct RejoinNoteDeliveryState {
    delivered: HashMap<RejoinStayKey, RejoinCacheEntry>,
    undelivered: HashMap<RejoinStayKey, RejoinCacheEntry>,
    in_flight: HashSet<RejoinStayKey>,
    delivered_order: BTreeMap<u64, RejoinStayKey>,
    undelivered_order: BTreeMap<u64, RejoinStayKey>,
    stays_by_member: HashMap<(u64, u64), HashSet<String>>,
    next_seq: u64,
}

fn rejoin_stay_key(guild: u64, user: u64, stay_id: &str) -> RejoinStayKey {
    (guild, user, stay_id.to_owned())
}

#[derive(Default)]
pub struct RejoinNoteDeliveries {
    inner: Mutex<RejoinNoteDeliveryState>,
}

enum RejoinAdmission {
    Ready,
    InFlight,
    Delivered,
}

#[derive(Clone, Copy)]
enum RejoinOutcome {
    Delivered,
    Undelivered,
}

impl From<bool> for RejoinOutcome {
    fn from(sent: bool) -> Self {
        if sent {
            Self::Delivered
        } else {
            Self::Undelivered
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RejoinAttempt {
    Active,
    Finished,
}

/// Clears an in-flight rejoin attempt when the handler future is canceled.
pub struct RejoinNoteInFlight<'a> {
    deliveries: &'a RejoinNoteDeliveries,
    guild: u64,
    user: u64,
    stay_id: String,
    attempt: RejoinAttempt,
}

impl<'a> RejoinNoteInFlight<'a> {
    fn new(deliveries: &'a RejoinNoteDeliveries, guild: u64, user: u64, stay_id: String) -> Self {
        Self {
            deliveries,
            guild,
            user,
            stay_id,
            attempt: RejoinAttempt::Active,
        }
    }

    pub fn complete(mut self, sent: bool) {
        self.attempt = RejoinAttempt::Finished;
        self.deliveries.finish_with_outcome(
            self.guild,
            self.user,
            &self.stay_id,
            RejoinOutcome::from(sent),
        );
    }
}

impl Drop for RejoinNoteInFlight<'_> {
    fn drop(&mut self) {
        if self.attempt == RejoinAttempt::Active {
            self.deliveries.finish_with_outcome(
                self.guild,
                self.user,
                &self.stay_id,
                RejoinOutcome::Undelivered,
            );
        }
    }
}

impl RejoinNoteDeliveryState {
    fn admission(&self, key: &RejoinStayKey) -> RejoinAdmission {
        if self.in_flight.contains(key) {
            RejoinAdmission::InFlight
        } else if self
            .delivered
            .get(key)
            .is_some_and(|entry| entry.updated_at.elapsed() < MEMBER_JOINS_KEEP)
        {
            RejoinAdmission::Delivered
        } else {
            RejoinAdmission::Ready
        }
    }

    fn alloc_seq(&mut self) -> u64 {
        self.next_seq = self.next_seq.wrapping_add(1);
        if self.next_seq == 0 {
            self.next_seq = 1;
        }
        self.next_seq
    }

    fn track_stay(&mut self, guild: u64, user: u64, stay_id: &str) {
        self.stays_by_member
            .entry((guild, user))
            .or_default()
            .insert(stay_id.to_owned());
    }

    fn untrack_stay(&mut self, guild: u64, user: u64, stay_id: &str) {
        let member = (guild, user);
        if let Some(stays) = self.stays_by_member.get_mut(&member) {
            stays.remove(stay_id);
            if stays.is_empty() {
                self.stays_by_member.remove(&member);
            }
        }
    }

    fn forget_delivered(&mut self, key: &RejoinStayKey) -> bool {
        let Some(entry) = self.delivered.remove(key) else {
            return false;
        };
        self.delivered_order.remove(&entry.seq);
        true
    }

    fn forget_undelivered(&mut self, key: &RejoinStayKey) -> bool {
        let Some(entry) = self.undelivered.remove(key) else {
            return false;
        };
        self.undelivered_order.remove(&entry.seq);
        true
    }

    fn detach_settled(&mut self, key: &RejoinStayKey) {
        let removed_delivered = self.forget_delivered(key);
        let removed_undelivered = self.forget_undelivered(key);
        if removed_delivered || removed_undelivered {
            self.untrack_stay(key.0, key.1, &key.2);
        }
    }

    fn remove_key(&mut self, key: &RejoinStayKey) {
        if self.in_flight.contains(key) {
            return;
        }
        self.detach_settled(key);
    }

    fn rotate_in_flight(
        order: &mut BTreeMap<u64, RejoinStayKey>,
        seq: u64,
        key: RejoinStayKey,
        next: u64,
    ) {
        order.remove(&seq);
        order.insert(next, key);
    }

    fn prune_delivered_front(&mut self) -> bool {
        let Some((&seq, key)) = self
            .delivered_order
            .iter()
            .next()
            .map(|(seq, key)| (seq, key.clone()))
        else {
            return false;
        };
        if self.in_flight.contains(&key) {
            let next = self.alloc_seq();
            if let Some(entry) = self.delivered.get_mut(&key) {
                entry.seq = next;
            }
            Self::rotate_in_flight(&mut self.delivered_order, seq, key, next);
            return true;
        }
        let Some(entry) = self.delivered.get(&key).copied() else {
            self.delivered_order.remove(&seq);
            return true;
        };
        if entry.updated_at.elapsed() < MEMBER_JOINS_KEEP {
            return false;
        }
        self.delivered_order.remove(&seq);
        self.delivered.remove(&key);
        self.untrack_stay(key.0, key.1, &key.2);
        true
    }

    fn prune_undelivered_front(&mut self) -> bool {
        let Some((&seq, key)) = self
            .undelivered_order
            .iter()
            .next()
            .map(|(seq, key)| (seq, key.clone()))
        else {
            return false;
        };
        if self.in_flight.contains(&key) {
            let next = self.alloc_seq();
            if let Some(entry) = self.undelivered.get_mut(&key) {
                entry.seq = next;
            }
            Self::rotate_in_flight(&mut self.undelivered_order, seq, key, next);
            return true;
        }
        let Some(entry) = self.undelivered.get(&key).copied() else {
            self.undelivered_order.remove(&seq);
            return true;
        };
        if entry.updated_at.elapsed() < MEMBER_JOINS_KEEP {
            return false;
        }
        self.undelivered_order.remove(&seq);
        self.undelivered.remove(&key);
        self.untrack_stay(key.0, key.1, &key.2);
        true
    }

    fn evict_oldest(
        order: &mut BTreeMap<u64, RejoinStayKey>,
        live: &mut HashMap<RejoinStayKey, RejoinCacheEntry>,
        in_flight: &HashSet<RejoinStayKey>,
        stays_by_member: &mut HashMap<(u64, u64), HashSet<String>>,
        next_seq: &mut u64,
    ) -> bool {
        let len = order.len();
        for _ in 0..len {
            let Some((&seq, key)) = order.iter().next().map(|(seq, key)| (seq, key.clone())) else {
                return false;
            };
            if in_flight.contains(&key) {
                *next_seq = next_seq.wrapping_add(1).max(1);
                let next = *next_seq;
                order.remove(&seq);
                if let Some(entry) = live.get_mut(&key) {
                    entry.seq = next;
                }
                order.insert(next, key);
                continue;
            }
            order.remove(&seq);
            live.remove(&key);
            let member = (key.0, key.1);
            if let Some(stays) = stays_by_member.get_mut(&member) {
                stays.remove(&key.2);
                if stays.is_empty() {
                    stays_by_member.remove(&member);
                }
            }
            return true;
        }
        false
    }

    fn prune_incremental(&mut self) {
        for _ in 0..REJOIN_NOTE_PRUNE_BATCH {
            if !self.prune_delivered_front() && !self.prune_undelivered_front() {
                break;
            }
        }
        self.enforce_limit();
    }

    fn enforce_limit(&mut self) {
        while self.delivered.len() + self.undelivered.len() > REJOIN_NOTE_DELIVERY_LIMIT {
            if Self::evict_oldest(
                &mut self.delivered_order,
                &mut self.delivered,
                &self.in_flight,
                &mut self.stays_by_member,
                &mut self.next_seq,
            ) {
                continue;
            }
            if Self::evict_oldest(
                &mut self.undelivered_order,
                &mut self.undelivered,
                &self.in_flight,
                &mut self.stays_by_member,
                &mut self.next_seq,
            ) {
                continue;
            }
            break;
        }
    }

    fn record_delivered(&mut self, key: RejoinStayKey) {
        self.detach_settled(&key);
        let seq = self.alloc_seq();
        self.delivered.insert(
            key.clone(),
            RejoinCacheEntry {
                updated_at: Instant::now(),
                seq,
            },
        );
        self.delivered_order.insert(seq, key.clone());
        self.track_stay(key.0, key.1, &key.2);
    }

    fn record_undelivered(&mut self, key: RejoinStayKey) {
        self.detach_settled(&key);
        let seq = self.alloc_seq();
        self.undelivered.insert(
            key.clone(),
            RejoinCacheEntry {
                updated_at: Instant::now(),
                seq,
            },
        );
        self.undelivered_order.insert(seq, key.clone());
        self.track_stay(key.0, key.1, &key.2);
    }
}

impl RejoinNoteDeliveries {
    pub fn clear_member(&self, guild: u64, user: u64) {
        let mut state = self.inner.lock();
        let stays = state
            .stays_by_member
            .remove(&(guild, user))
            .unwrap_or_default();
        for stay_id in stays {
            let key = rejoin_stay_key(guild, user, &stay_id);
            state.in_flight.remove(&key);
            state.detach_settled(&key);
        }
    }

    pub fn retain_current_stay(&self, guild: u64, user: u64, stay_id: &str) {
        let mut state = self.inner.lock();
        let stays = state
            .stays_by_member
            .get(&(guild, user))
            .cloned()
            .unwrap_or_default();
        for other in stays {
            if other == stay_id {
                continue;
            }
            let key = rejoin_stay_key(guild, user, &other);
            if state.in_flight.contains(&key) {
                continue;
            }
            state.remove_key(&key);
        }
    }

    pub fn begin_in_flight(
        &self,
        guild: u64,
        user: u64,
        stay_id: &str,
    ) -> Option<RejoinNoteInFlight<'_>> {
        if stay_id.is_empty() || !self.begin_attempt(guild, user, stay_id) {
            return None;
        }
        Some(RejoinNoteInFlight::new(
            self,
            guild,
            user,
            stay_id.to_owned(),
        ))
    }

    pub fn pending_redelivery(&self, guild: u64, user: u64, stay_id: &str) -> bool {
        if stay_id.is_empty() {
            return false;
        }
        let key = rejoin_stay_key(guild, user, stay_id);
        let mut state = self.inner.lock();
        state.prune_incremental();
        state.undelivered.contains_key(&key)
    }

    pub fn begin_attempt(&self, guild: u64, user: u64, stay_id: &str) -> bool {
        if stay_id.is_empty() {
            return false;
        }
        let key = rejoin_stay_key(guild, user, stay_id);
        let mut state = self.inner.lock();
        state.prune_incremental();
        match state.admission(&key) {
            RejoinAdmission::InFlight | RejoinAdmission::Delivered => return false,
            RejoinAdmission::Ready => {}
        }
        state.in_flight.insert(key.clone());
        state.track_stay(guild, user, stay_id);
        true
    }

    pub fn finish_attempt(&self, guild: u64, user: u64, stay_id: &str, sent: bool) {
        self.finish_with_outcome(guild, user, stay_id, RejoinOutcome::from(sent));
    }

    fn finish_with_outcome(&self, guild: u64, user: u64, stay_id: &str, outcome: RejoinOutcome) {
        if stay_id.is_empty() {
            return;
        }
        let key = rejoin_stay_key(guild, user, stay_id);
        let mut state = self.inner.lock();
        state.in_flight.remove(&key);
        match outcome {
            RejoinOutcome::Delivered => state.record_delivered(key),
            RejoinOutcome::Undelivered => state.record_undelivered(key),
        }
        state.enforce_limit();
    }

    #[cfg(test)]
    pub(crate) fn test_settled_entry_count(&self) -> usize {
        let state = self.inner.lock();
        state.delivered.len() + state.undelivered.len()
    }

    #[cfg(test)]
    pub(crate) fn test_undelivered_queue_len(&self) -> usize {
        self.inner.lock().undelivered_order.len()
    }

    #[cfg(test)]
    pub(crate) fn test_delivered_queue_len(&self) -> usize {
        self.inner.lock().delivered_order.len()
    }

    #[cfg(test)]
    pub fn test_age_undelivered(&self, guild: u64, user: u64, stay_id: &str, ago: Duration) {
        let key = rejoin_stay_key(guild, user, stay_id);
        if let Some(entry) = self.inner.lock().undelivered.get_mut(&key) {
            entry.updated_at = Instant::now() - ago;
        }
    }
}

impl MemberJoinEntries {
    fn remember(&mut self, key: MemberJoinKey, joined: serenity::model::Timestamp, now: Instant) {
        while let Some(&(seen, expired)) = self.by_age.first()
            && now.duration_since(seen) >= MEMBER_JOINS_KEEP
        {
            self.by_age.pop_first();
            self.by_member.remove(&expired);
        }

        if let Some(entry) = self.by_member.get_mut(&key) {
            self.by_age.remove(&(entry.1, key));
            *entry = (joined, now);
        } else {
            if self.by_member.len() >= MEMBER_JOINS_LIMIT
                && let Some((_, oldest)) = self.by_age.pop_first()
            {
                self.by_member.remove(&oldest);
            }
            self.by_member.insert(key, (joined, now));
        }
        self.by_age.insert((now, key));
    }
}

impl MemberJoinContext {
    pub fn remember(&self, guild: u64, user: u64, joined: Option<serenity::model::Timestamp>) {
        let Some(joined) = joined else { return };
        self.inner
            .lock()
            .remember((guild, user), joined, Instant::now());
    }

    pub fn take(&self, guild: u64, user: u64) -> Option<serenity::model::Timestamp> {
        let key = (guild, user);
        let mut entries = self.inner.lock();
        let (joined, seen) = entries.by_member.remove(&key)?;
        entries.by_age.remove(&(seen, key));
        (seen.elapsed() < MEMBER_JOINS_KEEP).then_some(joined)
    }

    pub fn clear_guild(&self, guild: u64) {
        let MemberJoinEntries { by_member, by_age } = &mut *self.inner.lock();
        by_member.retain(|&key, &mut (_, seen)| {
            if key.0 != guild {
                return true;
            }
            by_age.remove(&(seen, key));
            false
        });
    }

    pub(crate) fn prune(&self) {
        let now = Instant::now();
        let mut entries = self.inner.lock();
        while let Some(&(seen, expired)) = entries.by_age.first()
            && now.duration_since(seen) >= MEMBER_JOINS_KEEP
        {
            entries.by_age.pop_first();
            entries.by_member.remove(&expired);
        }
        if entries.by_member.capacity() > entries.by_member.len().saturating_mul(4).max(64) {
            entries.by_member.shrink_to_fit();
        }
    }
}

pub(crate) fn member_join_vars(
    joined: Option<serenity::model::Timestamp>,
    observed: chrono::DateTime<chrono::Utc>,
) -> BTreeMap<String, String> {
    let (joined, duration) =
        match joined.filter(|time| time.unix_timestamp() <= observed.timestamp()) {
            Some(time) => {
                let seconds = observed.timestamp() - time.unix_timestamp();
                (time.to_string(), templates::format_duration(seconds as u64))
            }
            None => ("Unavailable".into(), "Unavailable".into()),
        };
    BTreeMap::from([
        ("joined".into(), joined),
        ("duration".into(), duration),
        ("time".into(), observed.to_rfc3339()),
    ])
}

/// A committed stay is preferred to the short-lived member cache for a leave
/// report. Unknown imported join dates remain visibly unavailable.
pub(crate) fn member_join_vars_ms(
    joined_at_ms: Option<i64>,
    observed: chrono::DateTime<chrono::Utc>,
) -> BTreeMap<String, String> {
    let valid = joined_at_ms
        .filter(|joined| *joined > 0 && *joined <= observed.timestamp_millis())
        .and_then(chrono::DateTime::<chrono::Utc>::from_timestamp_millis);
    let (joined, duration) = match valid {
        Some(joined) => (
            joined.to_rfc3339(),
            templates::format_duration((observed - joined).num_seconds().max(0) as u64),
        ),
        None => ("Unavailable".into(), "Unavailable".into()),
    };
    BTreeMap::from([
        ("joined".into(), joined),
        ("duration".into(), duration),
        ("time".into(), observed.to_rfc3339()),
    ])
}
type EditKey = (GuildId, ChannelId, MessageId);
#[derive(Default)]
pub(crate) struct EditReportWindow {
    reported_timestamps: Mutex<Vec<i64>>,
}

impl EditReportWindow {
    pub(crate) fn claim(&self, edited_at_ms: i64) -> bool {
        let mut reported = self.reported_timestamps.lock();
        if reported.contains(&edited_at_ms) {
            return false;
        }
        if reported.len() >= 64 {
            reported.remove(0);
        }
        reported.push(edited_at_ms);
        true
    }
}

// Front to back is the order of window admissions under the cache lock.
type EditWindows = hashlink::LinkedHashMap<
    EditKey,
    (TokioInstant, Arc<EditReportWindow>),
    std::collections::hash_map::RandomState,
>;

#[derive(Default)]
pub struct EditReportDedup {
    inner: Mutex<EditWindows>,
}

impl EditReportDedup {
    pub(crate) fn prune(&self) {
        let now = tokio::time::Instant::now();
        let mut entries = self.inner.lock();
        entries.retain(|_, (at, window)| {
            now.duration_since(*at) < EDIT_REPORT_KEEP || Arc::strong_count(window) > 1
        });
        if entries.capacity() > entries.len().saturating_mul(4).max(64) {
            entries.shrink_to_fit();
        }
    }

    /// Partials received together share a window even if a queued store read
    /// delays admission. Only a report with a qualifying change claims its timestamp.
    pub(crate) fn window(&self, key: EditKey) -> Option<Arc<EditReportWindow>> {
        let mut entries = self.inner.lock();
        let now = tokio::time::Instant::now();
        if let Some((at, window)) = entries.to_back(&key) {
            // Queued partials must finish against the same window even after
            // expiry. An idle expired window starts a fresh timestamp history.
            if now.duration_since(*at) >= EDIT_REPORT_KEEP && Arc::strong_count(window) == 1 {
                *window = Arc::default();
            }
            *at = now;
            return Some(Arc::clone(window));
        }
        if entries.len() >= EDIT_REPORT_LIMIT {
            let oldest_idle = entries
                .iter()
                .find(|(_, (_, window))| Arc::strong_count(window) == 1)
                .map(|(key, _)| *key)?;
            entries.remove(&oldest_idle);
        }
        let window = Arc::new(EditReportWindow::default());
        entries.insert(key, (now, Arc::clone(&window)));
        Some(window)
    }
}

#[derive(Default)]
pub struct SnippetCache {
    inner: Mutex<SnippetEntries>,
}

impl SnippetCache {
    pub(crate) fn prune(&self) {
        let mut cache = self.inner.lock();
        cache.expire(Instant::now());
        if cache.by_guild.capacity() > cache.by_guild.len().saturating_mul(4).max(64) {
            cache.by_guild.shrink_to_fit();
        }
    }
}

type SnippetKey = (u64, u64, u64);

#[derive(Default)]
struct SnippetEntries {
    by_guild: HashMap<u64, HashMap<(u64, u64), Snippet>>,
    oldest: Option<SnippetKey>,
    newest: Option<SnippetKey>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MessageOrigin {
    Unmarked,
    Webhook,
}

impl MessageOrigin {
    fn observe(self, webhook: bool) -> Self {
        if webhook { Self::Webhook } else { self }
    }
}

#[derive(Clone)]
struct Snippet {
    at: Instant,
    author: u64,
    origin: MessageOrigin,
    older: Option<SnippetKey>,
    newer: Option<SnippetKey>,
}

impl SnippetEntries {
    fn get(&self, (guild, channel, message): SnippetKey) -> Option<&Snippet> {
        self.by_guild.get(&guild)?.get(&(channel, message))
    }

    fn get_mut(&mut self, (guild, channel, message): SnippetKey) -> Option<&mut Snippet> {
        self.by_guild.get_mut(&guild)?.get_mut(&(channel, message))
    }

    fn unlink(&mut self, older: Option<SnippetKey>, newer: Option<SnippetKey>) {
        if let Some(older) = older {
            if let Some(entry) = self.get_mut(older) {
                entry.newer = newer;
            }
        } else {
            self.oldest = newer;
        }
        if let Some(newer) = newer {
            if let Some(entry) = self.get_mut(newer) {
                entry.older = older;
            }
        } else {
            self.newest = older;
        }
    }

    fn remove(&mut self, (guild, channel, message): SnippetKey) -> Option<Snippet> {
        let entries = self.by_guild.get_mut(&guild)?;
        let removed = entries.remove(&(channel, message))?;
        if entries.is_empty() {
            self.by_guild.remove(&guild);
        }
        self.unlink(removed.older, removed.newer);
        Some(removed)
    }

    fn expire(&mut self, now: Instant) {
        // The links follow the observation order under the cache lock. Every
        // live identity owns one place in this list, even across refreshes.
        while let Some(key) = self.oldest
            && self
                .get(key)
                .is_some_and(|entry| now.duration_since(entry.at) >= SNIPPET_KEEP)
        {
            self.remove(key);
        }
    }

    fn remember(&mut self, key: SnippetKey, author: Option<u64>, webhook: bool, now: Instant) {
        self.expire(now);
        let previous = self.get(key);
        let Some(author) = author
            .filter(|id| *id != 0)
            .or_else(|| previous.map(|entry| entry.author))
        else {
            return;
        };
        let origin = previous
            .map_or(MessageOrigin::Unmarked, |entry| entry.origin)
            .observe(webhook);
        let (guild, channel, message) = key;
        if let Some(previous) = previous {
            self.unlink(previous.older, previous.newer);
        } else if let Some(entries) = self.by_guild.get(&guild)
            && entries.len() >= SNIPPETS_PER_GUILD
            && let Some((&(old_channel, old_message), _)) =
                entries.iter().min_by_key(|(_, entry)| entry.at)
        {
            self.remove((guild, old_channel, old_message));
        }

        let older = self.newest;
        if let Some(older) = older {
            if let Some(entry) = self.get_mut(older) {
                entry.newer = Some(key);
            }
        } else {
            self.oldest = Some(key);
        }
        self.newest = Some(key);
        self.by_guild.entry(guild).or_default().insert(
            (channel, message),
            Snippet {
                at: now,
                author,
                origin,
                older,
                newer: None,
            },
        );
    }
}

/// Remember an author without adding a webhook marker. Payload capture is separate.
pub fn remember_message(
    app: &BotState,
    guild: u64,
    channel: u64,
    message: u64,
    author: Option<u64>,
    _text: Option<&str>,
    _attachments: Option<&[String]>,
) {
    remember_message_create(app, guild, channel, message, author, false);
}

pub(crate) fn remember_message_create(
    app: &BotState,
    guild: u64,
    channel: u64,
    message: u64,
    author: Option<u64>,
    webhook: bool,
) {
    app.log_snippets.inner.lock().remember(
        (guild, channel, message),
        author,
        webhook,
        Instant::now(),
    );
}

/// Keep only identity for filtering; snapshot storage owns report content.
pub(crate) fn remember_message_update(
    app: &BotState,
    event: &MessageUpdateEvent,
    author: Option<u64>,
) {
    let Some(guild) = event.guild_id else {
        return;
    };
    if event.content.is_none() && event.attachments.is_none() {
        return;
    }
    remember_message_create(
        app,
        guild.get(),
        event.channel_id.get(),
        event.id.get(),
        author,
        matches!(event.webhook_id, Some(Some(_))),
    );
}

pub(crate) fn known_message_identity(
    app: &BotState,
    guild: u64,
    channel: u64,
    message: u64,
) -> Option<(u64, bool)> {
    known_message_identity_at(app, guild, channel, message, Instant::now)
}

pub(crate) fn known_message_author(
    app: &BotState,
    guild: u64,
    channel: u64,
    message: u64,
) -> Option<u64> {
    known_message_identity(app, guild, channel, message).map(|(author, _)| author)
}

fn known_message_identity_at(
    app: &BotState,
    guild: u64,
    channel: u64,
    message: u64,
    now: impl FnOnce() -> Instant,
) -> Option<(u64, bool)> {
    app.log_snippets
        .inner
        .lock()
        .get((guild, channel, message))
        .filter(|snippet| now().duration_since(snippet.at) < SNIPPET_KEEP)
        .map(|snippet| (snippet.author, snippet.origin == MessageOrigin::Webhook))
}

fn take_snippet(app: &BotState, guild: u64, channel: u64, message: u64) -> Option<Snippet> {
    let mut cache = app.log_snippets.inner.lock();
    cache.expire(Instant::now());
    cache.remove((guild, channel, message))
}

fn peek_snippet(app: &BotState, guild: u64, channel: u64, message: u64) -> Option<Snippet> {
    let cache = app.log_snippets.inner.lock();
    cache
        .get((guild, channel, message))
        .filter(|snippet| snippet.at.elapsed() < SNIPPET_KEEP)
        .cloned()
}

/// Resolves the log channel for an event type from the cached config.
pub(crate) fn channel_for(
    cfg: &crate::state::CachedGuildConfig,
    event: &str,
) -> Option<serenity::model::id::ChannelId> {
    if let Some(channel) = cfg.log_channels.get(event).copied() {
        return Some(channel);
    }
    if event == "automod_delete" {
        return cfg.log_channels.get("message_delete").copied();
    }
    if event == "member_rejoin" {
        return cfg.log_channels.get("member_join").copied();
    }
    None
}

fn log_filter_for<'a>(
    cfg: &'a crate::state::CachedGuildConfig,
    event: &str,
) -> Option<&'a db::LogFilter> {
    if event == "automod_delete" {
        return cfg
            .log_filters
            .get("automod_delete")
            .or(cfg.log_filters.get("message_delete"));
    }
    cfg.log_filters.get(event)
}

/// Resolve one observed ban/unban against Discord's bounded recent audit window.
/// The claim is shared by persisted gateway-ban details and the Discord report.
pub(crate) async fn lookup_member_audit(
    app: &BotState,
    sink: &impl LogDelivery,
    guild_id: GuildId,
    observation: &MemberAuditObservation,
) -> Option<BTreeMap<String, String>> {
    let budget = Duration::from_secs(app.cfg.log.discord_timeout_secs)
        .div_f64(2.0)
        .min(Duration::from_secs(3));
    let deadline = TokioInstant::now() + budget;
    tokio::time::timeout_at(deadline, async {
        let mut retry_at = None;
        for _ in 0..3 {
            if let Some(retry_at) = retry_at {
                tokio::time::sleep_until(retry_at).await;
            }
            let logs = app
                .member_audits
                .fetch_page(
                    sink,
                    guild_id,
                    observation,
                    retry_at.unwrap_or(observation.observed_at),
                    deadline,
                )
                .await?;
            if let Some(context) = app.member_audits.claim(observation, &logs) {
                return Some(context);
            }
            retry_at = Some(TokioInstant::now() + MEMBER_AUDIT_RETRY_DELAY);
        }
        None
    })
    .await
    .ok()
    .flatten()
}

/// Sends one best-effort Discord log report with bounded slot-admission retries.
pub async fn emit(
    app: &Arc<BotState>,
    ctx: &Context,
    guild_id: GuildId,
    event: &str,
    vars: BTreeMap<String, String>,
) {
    emit_to(app, ctx.http.as_ref(), guild_id, event, vars).await;
}

/// Sends a lifecycle notice through the configured system log channel.
pub async fn emit_system_notice(
    app: &Arc<BotState>,
    http: &serenity::http::Http,
    guild_id: GuildId,
    content: String,
) {
    emit_system_notice_to(app, http, guild_id, content, Admission::Immediate).await;
}

/// Attempts one notice per cached guild within the process shutdown budget.
pub async fn emit_shutdown_notices(
    app: &Arc<BotState>,
    http: Arc<serenity::http::Http>,
    guild_ids: Vec<GuildId>,
    content: String,
) -> usize {
    emit_shutdown_notices_to(app, http, guild_ids, content, SHUTDOWN_NOTICE_PHASE).await
}

async fn emit_shutdown_notices_to<S: LogDelivery + Send + Sync + 'static>(
    app: &Arc<BotState>,
    sink: Arc<S>,
    guild_ids: Vec<GuildId>,
    content: String,
    budget: Duration,
) -> usize {
    let deadline = tokio::time::Instant::now() + budget;
    let mut notices = tokio::task::JoinSet::new();
    for guild_id in guild_ids {
        let app = Arc::clone(app);
        let sink = Arc::clone(&sink);
        let content = content.clone();
        notices.spawn(async move {
            emit_system_notice_to(
                &app,
                sink.as_ref(),
                guild_id,
                content,
                Admission::WaitForShutdown,
            )
            .await
        });
    }
    let mut sent = 0;
    if tokio::time::timeout_at(deadline, async {
        while let Some(result) = notices.join_next().await {
            match result {
                Ok(Delivery::Sent) => sent += 1,
                Err(error) => tracing::warn!("shutdown notice task failed: {error}"),
                _ => {}
            }
        }
    })
    .await
    .is_err()
    {
        tracing::warn!(pending = notices.len(), "shutdown notice phase timed out");
        notices.abort_all();
    }
    sent
}

async fn emit_system_notice_to(
    app: &Arc<BotState>,
    sink: &impl LogDelivery,
    guild_id: GuildId,
    content: String,
    admission: Admission,
) -> Delivery {
    emit_to_observed(
        app,
        sink,
        guild_id,
        "system",
        BTreeMap::from([("content".into(), content)]),
        None,
        admission,
    )
    .await
}

pub fn shutdown_notice_content(uptime_seconds: u64) -> String {
    format!(
        "Bot shutting down (v{}). Uptime: {}",
        env!("CARGO_PKG_VERSION"),
        templates::format_duration(uptime_seconds)
    )
}

#[serenity::async_trait]
pub(crate) trait LogDelivery: Sync {
    async fn send(&self, channel: ChannelId, message: CreateMessage) -> anyhow::Result<()>;
    /// `Ok(false)` drops the notice before the HTTP request is written.
    async fn send_after_rate_limit(
        &self,
        channel: ChannelId,
        message: CreateMessage,
        attachment: Option<CreateAttachment>,
        still_current: &(dyn Fn() -> bool + Sync),
        _on_global_rate_limit: &crate::discord::OnGlobalRateLimitCallback,
        attempt: Option<&mut crate::discord::LogAttempt<'_>>,
    ) -> anyhow::Result<bool> {
        if !still_current() {
            return Ok(false);
        }
        let message = match attachment {
            Some(file) => message.add_file(file),
            None => message,
        };
        if let Some(attempt) = attempt {
            if !attempt.before_send().await? {
                return Ok(false);
            }
            let result = self.send(channel, message).await;
            if let Err(error) = &result
                && let Some((status, _)) = error
                    .downcast_ref::<serenity::Error>()
                    .and_then(crate::discord::http_error_response)
            {
                attempt.status.observe_status(status);
                attempt.reset_journal_if_unsent().await?;
            }
            result?;
        } else {
            self.send(channel, message).await?;
        }
        Ok(true)
    }
    async fn member_audit(&self, _guild: GuildId, _action: Action) -> anyhow::Result<AuditLogs> {
        anyhow::bail!("audit context unavailable")
    }
    async fn edit_channel_name(&self, _guild: GuildId, _channel: ChannelId) -> Option<String> {
        None
    }
}
#[serenity::async_trait]
impl LogDelivery for serenity::http::Http {
    async fn member_audit(&self, guild: GuildId, action: Action) -> anyhow::Result<AuditLogs> {
        Ok(self
            .get_audit_logs(guild, Some(action), None, None, Some(100))
            .await?)
    }
    async fn edit_channel_name(&self, guild: GuildId, id: ChannelId) -> Option<String> {
        match self.get_channel(id).await.ok()? {
            serenity::model::channel::Channel::Guild(channel)
                if channel.guild_id == guild && channel.id == id =>
            {
                Some(channel.name)
            }
            _ => None,
        }
    }
    async fn send(&self, channel: ChannelId, message: CreateMessage) -> anyhow::Result<()> {
        channel.send_message(self, message).await?;
        Ok(())
    }
    async fn send_after_rate_limit(
        &self,
        channel: ChannelId,
        message: CreateMessage,
        attachment: Option<CreateAttachment>,
        still_current: &(dyn Fn() -> bool + Sync),
        on_global_rate_limit: &crate::discord::OnGlobalRateLimitCallback,
        attempt: Option<&mut crate::discord::LogAttempt<'_>>,
    ) -> anyhow::Result<bool> {
        crate::discord::send_discord_log_after_rate_limit(
            self,
            channel,
            message,
            attachment,
            still_current,
            on_global_rate_limit,
            attempt,
        )
        .await
    }
}
#[serenity::async_trait]
impl LogDelivery for std::sync::Arc<serenity::http::Http> {
    async fn member_audit(&self, guild: GuildId, action: Action) -> anyhow::Result<AuditLogs> {
        self.as_ref().member_audit(guild, action).await
    }
    async fn edit_channel_name(&self, guild: GuildId, channel: ChannelId) -> Option<String> {
        self.as_ref().edit_channel_name(guild, channel).await
    }
    async fn send(&self, channel: ChannelId, message: CreateMessage) -> anyhow::Result<()> {
        self.as_ref().send(channel, message).await
    }
    async fn send_after_rate_limit(
        &self,
        channel: ChannelId,
        message: CreateMessage,
        attachment: Option<CreateAttachment>,
        still_current: &(dyn Fn() -> bool + Sync),
        on_global_rate_limit: &crate::discord::OnGlobalRateLimitCallback,
        attempt: Option<&mut crate::discord::LogAttempt<'_>>,
    ) -> anyhow::Result<bool> {
        self.as_ref()
            .send_after_rate_limit(
                channel,
                message,
                attachment,
                still_current,
                on_global_rate_limit,
                attempt,
            )
            .await
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Delivery {
    Sent,
    Unconfigured,
    Dropped,
    Failed,
    /// Skipped because this guild/channel was recently rejected with a permanent error.
    Blocked,
    /// This delivery path found no report to send.
    NothingToSend,
}

/// Bounded process-wide retry of slot admission, never of a Discord request.
/// Reserve before spawning so queued payloads cannot create unbounded tasks.
pub(crate) enum LogDeliveryReservation {
    Ready(tokio::sync::OwnedSemaphorePermit),
    Waiting {
        _queue_permit: tokio::sync::OwnedSemaphorePermit,
        deadline: tokio::time::Instant,
    },
}

pub(crate) fn reserve_log_delivery(app: &BotState) -> Option<LogDeliveryReservation> {
    if let Ok(permit) = Arc::clone(&app.log_delivery_slots).try_acquire_owned() {
        return Some(LogDeliveryReservation::Ready(permit));
    }
    let Ok(permit) = Arc::clone(&app.log_delivery_waiters).try_acquire_owned() else {
        record_delivery_failure(app);
        return None;
    };
    Some(LogDeliveryReservation::Waiting {
        _queue_permit: permit,
        deadline: tokio::time::Instant::now()
            + Duration::from_secs(app.cfg.log.discord_timeout_secs),
    })
}

impl LogDeliveryReservation {
    pub(crate) async fn acquire(self, app: &BotState) -> Option<tokio::sync::OwnedSemaphorePermit> {
        match self {
            Self::Ready(permit) => Some(permit),
            Self::Waiting {
                _queue_permit,
                deadline,
            } => {
                match tokio::time::timeout_at(
                    deadline,
                    Arc::clone(&app.log_delivery_slots).acquire_owned(),
                )
                .await
                {
                    Ok(Ok(permit)) => Some(permit),
                    _ => {
                        record_delivery_failure(app);
                        None
                    }
                }
            }
        }
    }
}

async fn acquire_log_delivery(app: &BotState) -> Option<tokio::sync::OwnedSemaphorePermit> {
    reserve_log_delivery(app)?.acquire(app).await
}

#[derive(Clone, Copy)]
enum Admission {
    Immediate,
    WaitForShutdown,
    /// Caller holds `log_delivery_slots`. Preserve its delivery-budget start.
    Held(Instant),
}

pub(crate) async fn emit_to(
    app: &Arc<BotState>,
    sink: &impl LogDelivery,
    guild_id: GuildId,
    event: &str,
    vars: BTreeMap<String, String>,
) -> Delivery {
    emit_to_if(app, sink, guild_id, event, vars, || true).await
}

struct AuditEmitOptions<'a> {
    observation: Option<MemberAuditObservation>,
    admission: Admission,
    after_rate_limit: bool,
    rejoin_enrich_user: Option<&'a serenity::model::user::User>,
    log_attempt: Option<crate::discord::LogAttempt<'a>>,
}

impl Default for AuditEmitOptions<'_> {
    fn default() -> Self {
        Self {
            observation: None,
            admission: Admission::Immediate,
            after_rate_limit: false,
            rejoin_enrich_user: None,
            log_attempt: None,
        }
    }
}

pub(crate) async fn emit_to_if(
    app: &Arc<BotState>,
    sink: &impl LogDelivery,
    guild_id: GuildId,
    event: &str,
    vars: BTreeMap<String, String>,
    commit: impl Fn() -> bool + Sync,
) -> Delivery {
    emit_to_observed_with_audit(
        app,
        sink,
        guild_id,
        event,
        vars,
        commit,
        AuditEmitOptions::default(),
    )
    .await
    .0
}

#[derive(PartialEq, Eq)]
enum SummaryDelivery {
    Sent,
    Retry,
    Fallback,
    Ambiguous,
}

async fn emit_cleanup_summary(
    app: &Arc<BotState>,
    sink: &impl LogDelivery,
    guild: GuildId,
    vars: BTreeMap<String, String>,
    dispatch: &mut crate::discord::LogDispatch,
    journal: db::CleanupJournalKey<'_>,
) -> SummaryDelivery {
    let (delivery, _) = emit_to_observed_with_audit(
        app,
        sink,
        guild,
        "automod_delete",
        vars,
        || true,
        AuditEmitOptions {
            log_attempt: Some(crate::discord::LogAttempt::new(
                dispatch,
                Some((&app.db, journal)),
            )),
            ..Default::default()
        },
    )
    .await;
    match (delivery, *dispatch) {
        (Delivery::Sent, _) => SummaryDelivery::Sent,
        (_, crate::discord::LogDispatch::MayHaveSent) => SummaryDelivery::Ambiguous,
        (_, crate::discord::LogDispatch::Rejected) => SummaryDelivery::Fallback,
        (Delivery::Failed | Delivery::Dropped, _) => SummaryDelivery::Retry,
        _ => SummaryDelivery::Fallback,
    }
}

/// Incomplete-notice delivery. The predicate is checked again after a rate-limit wait.
pub(crate) async fn emit_to_if_after_rate_limit(
    app: &Arc<BotState>,
    sink: &impl LogDelivery,
    guild_id: GuildId,
    event: &str,
    vars: BTreeMap<String, String>,
    commit: impl Fn() -> bool + Sync,
) -> Delivery {
    emit_to_observed_with_audit(
        app,
        sink,
        guild_id,
        event,
        vars,
        commit,
        AuditEmitOptions {
            after_rate_limit: true,
            ..Default::default()
        },
    )
    .await
    .0
}

async fn emit_to_observed(
    app: &Arc<BotState>,
    sink: &impl LogDelivery,
    guild_id: GuildId,
    event: &str,
    vars: BTreeMap<String, String>,
    observation: Option<MemberAuditObservation>,
    admission: Admission,
) -> Delivery {
    emit_to_observed_with_audit(
        app,
        sink,
        guild_id,
        event,
        vars,
        || true,
        AuditEmitOptions {
            observation,
            admission,
            ..Default::default()
        },
    )
    .await
    .0
}

async fn emit_to_observed_with_audit(
    app: &Arc<BotState>,
    sink: &impl LogDelivery,
    guild_id: GuildId,
    event: &str,
    mut vars: BTreeMap<String, String>,
    commit: impl Fn() -> bool + Sync,
    options: AuditEmitOptions<'_>,
) -> (Delivery, Option<BTreeMap<String, String>>) {
    let AuditEmitOptions {
        observation,
        admission,
        after_rate_limit,
        rejoin_enrich_user,
        mut log_attempt,
    } = options;
    // Gateway callers register before their DB awaits. Direct callers register
    // here, before admission/config/filter exits can discard the observation.
    let observation = observation.or_else(|| {
        let target = vars.get("user_id")?.parse::<u64>().ok()?;
        let observed = vars
            .get("time")
            .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
            .map(|time| time.timestamp_millis())
            .unwrap_or_else(|| chrono::Utc::now().timestamp_millis());
        app.member_audits
            .observe_event(guild_id.get(), target, event, observed)
    });
    let deadline = Duration::from_secs(app.cfg.log.discord_timeout_secs);
    let started = match admission {
        Admission::Held(started) => started,
        _ => Instant::now(),
    };
    let _permit = match admission {
        Admission::Immediate => {
            let Some(permit) = acquire_log_delivery(app).await else {
                return (Delivery::Dropped, None);
            };
            Some(permit)
        }
        Admission::WaitForShutdown => {
            // A stop notice gets the same total deadline for admission and
            // delivery. It does not retry a failed Discord request.
            let Ok(Ok(permit)) = tokio::time::timeout(
                deadline,
                Arc::clone(&app.log_delivery_slots).acquire_owned(),
            )
            .await
            else {
                record_delivery_failure(app);
                return (Delivery::Failed, None);
            };
            Some(permit)
        }
        Admission::Held(_) => None,
    };
    let mut matched_audit = None;
    let result = tokio::time::timeout(deadline.saturating_sub(started.elapsed()), async {
        if let Some(attempt) = &log_attempt {
            attempt.ensure_current_enrollment().await?;
        }
        let system_destination = if event == crate::types::SYSTEM_LOG_EVENT {
            let Some(destination) =
                db::approved_system_log_destination(&app.db, guild_id.get() as i64).await?
            else {
                return Ok(Delivery::Unconfigured);
            };
            Some(destination)
        } else {
            None
        };
        let cfg = app.configs.get(&app.db, guild_id.get()).await?;
        let grouped_cleanup = event == "automod_delete" && vars.contains_key("cleanup_total");
        let route = if let Some(destination) = system_destination.as_ref() {
            Some((ChannelId::new(destination.channel_id as u64), None))
        } else if grouped_cleanup {
            cleanup_incident::summary_route(&cfg)
        } else {
            channel_for(&cfg, event).map(|channel| (channel, None))
        };
        let Some((channel_id, bulk_filter)) = route else {
            return Ok(Delivery::Unconfigured);
        };
        if system_destination.is_none()
            && [log_filter_for(&cfg, event), bulk_filter]
                .into_iter()
                .flatten()
                .any(|filter| excluded(filter, &vars))
        {
            return Ok(Delivery::Unconfigured);
        }
        if member_audit_action(event).is_some() {
            // Lookup is part of the admitted report, never an unbounded
            // Gateway task or a history-recovery queue. Reserve delivery time.
            let already_attributed = vars.contains_key("actor_id");
            vars.entry("actor".into())
                .or_insert_with(|| "unavailable".into());
            vars.entry("actor_id".into())
                .or_insert_with(|| "unavailable".into());
            vars.entry("reason".into())
                .or_insert_with(|| "unavailable".into());
            if !already_attributed
                && let Some(observation) = observation.as_ref()
                && let Some(context) = lookup_member_audit(app, sink, guild_id, observation).await
            {
                matched_audit = Some(context.clone());
                vars.extend(context);
            }
            // Moderator-ID exclusions can only be evaluated after attribution.
            if log_filter_for(&cfg, event).is_some_and(|filter| excluded(filter, &vars)) {
                return Ok(Delivery::Unconfigured);
            }
        }
        if event == "member_rejoin" {
            let needs_enrich = !vars.contains_key("cases") && !vars.contains_key("notice");
            if needs_enrich {
                if let Some(user) = rejoin_enrich_user {
                    match crate::member_rejoin::enrich_member_rejoin_vars(
                        app, guild_id, user, &mut vars,
                    )
                    .await
                    {
                        crate::member_rejoin::MemberRejoinEnrich::Ready => {}
                        crate::member_rejoin::MemberRejoinEnrich::NoNote => {
                            return Ok(Delivery::NothingToSend);
                        }
                        crate::member_rejoin::MemberRejoinEnrich::Retry => {
                            return Ok(Delivery::Failed);
                        }
                    }
                } else {
                    return Ok(Delivery::Unconfigured);
                }
            }
            if cfg
                .log_filters
                .get(event)
                .is_some_and(|filter| excluded(filter, &vars))
            {
                return Ok(Delivery::Unconfigured);
            }
        }
        #[cfg(test)]
        if event == "automod"
            && let Ok(pause) = AUTOMOD_EMIT_PAUSE.try_with(Arc::clone)
        {
            pause.entered.notify_one();
            pause.release.notified().await;
        }
        vars.insert("event".into(), event.to_owned());
        vars.entry("time".into())
            .or_insert_with(|| chrono::Utc::now().to_rfc3339());
        vars.insert("guild".into(), guild_id.get().to_string());
        if event == "automod" && !vars.contains_key("channel") {
            // Honeypot role rules act on a role change, so they have no source channel.
            let channel = vars
                .get("source_channel_id")
                .map_or_else(|| "none".into(), |id| format!("<#{id}>"));
            vars.insert("channel".into(), channel);
        }
        // Last step before the test capture records a send. Production checks again
        // immediately before the Discord call.
        if !commit() {
            return Ok(Delivery::Dropped);
        }
        #[cfg(test)]
        if event == "automod"
            && AUTOMOD_VARS_CAPTURE
                .try_with(|cap| cap.lock().push(vars.clone()))
                .is_ok()
        {
            return Ok(Delivery::Sent);
        }
        let nonce = vars.remove("cleanup_nonce");
        let template = if grouped_cleanup {
            if vars.contains_key("cleanup_failure_notice") {
                cleanup_incident::FAILURE_TEMPLATE
            } else {
                let Some(template) = cleanup_incident::summary_template(&cfg) else {
                    return Ok(Delivery::Unconfigured);
                };
                template
            }
        } else {
            let saved = cfg.templates.get(event).map(String::as_str);
            match saved {
                Some(saved)
                    if event == "automod_delete" && templates::uses_automod_cleanup(saved) =>
                {
                    cleanup_incident::SINGLE_DELETE_TEMPLATE
                }
                Some(saved) => saved,
                None => default_template(event),
            }
        };
        let rest_target = crate::discord::DiscordRestTarget::GuildChannel {
            guild: guild_id.get(),
            channel: channel_id.get(),
        };
        // Optional enrichment: only a deliverable report that shows the source
        // channel spends a Discord request on its name.
        if event == "message_edit"
            && substituted_key_count(template, "channel") > 0
            && vars
                .get("channel")
                .is_some_and(|value| value.starts_with("<#"))
            && let Some(id) = vars
                .get("channel_id")
                .and_then(|id| id.parse::<u64>().ok())
                .filter(|id| *id != 0)
        {
            let name = if app.activation.may_record()
                && !app
                    .remembered_discord_targets
                    .blocked(rest_target, Instant::now())
            {
                let budget = deadline
                    .saturating_sub(started.elapsed())
                    .div_f64(2.0)
                    .min(Duration::from_secs(3));
                tokio::time::timeout(budget, sink.edit_channel_name(guild_id, ChannelId::new(id)))
                    .await
                    .ok()
                    .flatten()
            } else {
                // A destination can recover before the final send checks.
                None
            };
            vars.insert(
                "channel".into(),
                format!("#{}", name.unwrap_or_else(|| id.to_string())),
            );
        }
        templates::format_log_timestamps(&mut vars);
        if grouped_cleanup {
            // A mixed custom template may request values tied to one message.
            // The summary has no single message or unbounded retained content.
            for key in templates::template_keys(template) {
                vars.entry(key.to_owned())
                    .or_insert_with(|| "unavailable for grouped cleanup".into());
            }
        }
        if grouped_cleanup
            && templates::render_bounded(template, &vars, 4097)
                .encode_utf16()
                .count()
                > 4096
        {
            return Ok(Delivery::NothingToSend);
        }
        bound_log_template_vars(event, template, &mut vars);
        #[cfg(test)]
        if event == "message_edit" {
            let _ = BEFORE_EDIT_DESTINATION_RECHECK.try_with(|recover| recover());
        }
        if !app.activation.may_record() {
            return Ok(Delivery::Dropped);
        }
        if app
            .remembered_discord_targets
            .blocked(rest_target, Instant::now())
        {
            return Ok(Delivery::Blocked);
        }
        let recovery = app
            .remembered_discord_targets
            .capture_recovery_epoch(rest_target);
        if !commit() {
            return Ok(Delivery::Dropped);
        }
        let on_global_rate_limit = {
            let app = Arc::clone(app);
            move |wait: crate::handlers::RateLimitWait| {
                crate::handlers::observe_member_sync_rate_limit_wait(&app, wait);
            }
        };
        let mut message = log_message(event, template, &vars);
        if let Some(nonce) = nonce {
            let nonce = serenity::model::channel::Nonce::String(nonce);
            message = message.nonce(nonce).enforce_nonce(true);
        }
        let mut system_status = crate::discord::LogDispatch::default();
        let call = crate::discord::race_discord_call(&app.activation, async {
            if let Some(destination) = system_destination.as_ref() {
                let mut attempt =
                    crate::discord::LogAttempt::system(&mut system_status, &app.db, destination);
                sink.send_after_rate_limit(
                    channel_id,
                    message,
                    None,
                    &commit,
                    &on_global_rate_limit,
                    Some(&mut attempt),
                )
                .await
            } else if after_rate_limit || log_attempt.is_some() {
                sink.send_after_rate_limit(
                    channel_id,
                    message,
                    None,
                    &commit,
                    &on_global_rate_limit,
                    log_attempt.as_mut(),
                )
                .await
            } else {
                sink.send(channel_id, message).await?;
                Ok(true)
            }
        });
        match call.await {
            crate::discord::DiscordCall::Cancelled => return Ok(Delivery::Dropped),
            crate::discord::DiscordCall::Finished(Ok(false)) => return Ok(Delivery::Dropped),
            crate::discord::DiscordCall::Finished(Ok(true)) => {
                app.remembered_discord_targets.forget(rest_target);
            }
            crate::discord::DiscordCall::Finished(Err(error)) => {
                app.remembered_discord_targets.observe_anyhow_error(
                    recovery,
                    &error,
                    rest_target,
                    Instant::now(),
                );
                return Err(error);
            }
        }
        Ok::<_, anyhow::Error>(Delivery::Sent)
    })
    .await;
    let delivery = match result {
        Ok(Ok(delivery)) => delivery,
        Ok(Err(_)) | Err(_) => {
            // The incident accounts for an uncertain send when it settles.
            if log_attempt
                .is_none_or(|attempt| *attempt.status != crate::discord::LogDispatch::MayHaveSent)
            {
                record_delivery_failure(app);
            }
            Delivery::Failed
        }
    };
    (delivery, matched_audit)
}

fn member_audit_action(event: &str) -> Option<Action> {
    match event {
        "member_ban" => Some(Action::Member(MemberAction::BanAdd)),
        "member_unban" => Some(Action::Member(MemberAction::BanRemove)),
        _ => None,
    }
}

/// Correlate only this target/action near the observed Gateway event. An
/// ambiguous response is unavailable; this is display context, not case identity.
fn member_audit_vars(
    logs: &AuditLogs,
    action: Action,
    target: u64,
    observed_ms: i64,
    already_claimed: impl Fn(u64) -> bool,
) -> Option<(u64, BTreeMap<String, String>)> {
    let mut matches = logs.entries.iter().filter(|entry| {
        let delta = entry.id.created_at().timestamp_millis() - observed_ms;
        entry.action.num() == action.num()
            && entry.target_id.is_some_and(|id| id.get() == target)
            && (-10_000..=MEMBER_AUDIT_LATEST_DELTA_MS).contains(&delta)
            && !already_claimed(entry.id.get())
    });
    let entry = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    let actor_name = logs.users.get(&entry.user_id).map(|user| user.name.clone());
    let actor = actor_name
        .as_ref()
        .map(|name| format!("{} (<@{}>)", name, entry.user_id))
        .unwrap_or_else(|| format!("<@{}>", entry.user_id));
    let mut vars = BTreeMap::from([
        ("actor".into(), actor),
        ("actor_id".into(), entry.user_id.to_string()),
        (
            "reason".into(),
            entry
                .reason
                .as_deref()
                .map(jmodguard::ban_reason::without_tag)
                .map(str::to_owned)
                .filter(|reason| !reason.trim().is_empty())
                .unwrap_or_else(|| "No reason provided".into()),
        ),
    ]);
    if let Some(name) = actor_name {
        vars.insert("actor_name".into(), name);
    }
    Some((entry.id.get(), vars))
}

fn excluded(filter: &db::LogFilter, vars: &BTreeMap<String, String>) -> bool {
    let user_match = ["user_id", "actor_id", "target_id"]
        .iter()
        .filter_map(|key| vars.get(*key))
        .filter_map(|value| value.parse::<u64>().ok())
        .filter(|id| *id != 0)
        .any(|id| {
            filter
                .users
                .iter()
                .any(|ignored| ignored == &id.to_string())
        });
    let source = vars
        .get("source_channel_id")
        .or_else(|| vars.get("channel_id"))
        .map(String::as_str)
        .or_else(|| {
            vars.get("channel")
                .and_then(|value| value.strip_prefix("<#")?.strip_suffix('>'))
        });
    user_match
        || channel_id_excluded(filter, source)
        || channel_id_excluded(filter, vars.get("before_channel_id").map(String::as_str))
        || vars.get("cleanup_source_channels").is_some_and(|channels| {
            channels
                .split(',')
                .any(|channel| channel_id_excluded(filter, Some(channel)))
        })
}

fn channel_id_excluded(filter: &db::LogFilter, raw: Option<&str>) -> bool {
    raw.and_then(|source| source.parse::<u64>().ok())
        .filter(|id| *id != 0)
        .is_some_and(|source| filter.channels.iter().any(|id| id == &source.to_string()))
}

pub(crate) fn record_delivery_failure(app: &BotState) {
    let count = app
        .log_delivery_failures
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        .wrapping_add(1);
    // Sparse diagnostics, without message bodies or one log entry per raid event.
    if count.is_power_of_two() {
        tracing::warn!(
            count,
            "Discord log reports dropped or failed; inspect log channel configuration and delivery capacity"
        );
    }
}

pub(crate) fn discord_embed(embed: jmodguard::log_embeds::LogEmbed) -> CreateEmbed {
    let embed = embed.bounded();
    let mut builder = CreateEmbed::new().title(embed.title).color(embed.color);
    if !embed.description.is_empty() {
        builder = builder.description(embed.description);
    }
    if let Some(url) = embed.url {
        builder = builder.url(url);
    }
    for field in embed.fields {
        builder = builder.field(field.name, field.value, field.inline);
    }
    builder
}

fn log_message(event: &str, template: &str, vars: &BTreeMap<String, String>) -> CreateMessage {
    CreateMessage::new()
        .embed(discord_embed(jmodguard::log_embeds::render(
            event, template, vars,
        )))
        .allowed_mentions(
            CreateAllowedMentions::new()
                .all_users(false)
                .all_roles(false)
                .everyone(false)
                .replied_user(false),
        )
}

/// Bound UTF-16 units too, so astral characters cannot exceed Discord's limit.
fn clip(text: &str, limit: usize) -> String {
    let mut out = String::new();
    let mut units = 0;
    for ch in text.chars() {
        if units + ch.len_utf16() > limit.saturating_sub(1) {
            out.push('…');
            break;
        }
        out.push(ch);
        units += ch.len_utf16();
    }
    out
}

#[derive(Clone)]
pub(crate) struct MessageReport {
    pub guild_id: GuildId,
    pub event: &'static str,
    pub vars: BTreeMap<String, String>,
    pub retained_expiries: BTreeMap<&'static str, i64>,
}

/// Keep snapshot expiry attached to pre-built fields through delivery admission.
pub(crate) async fn emit_message_report(
    app: &Arc<BotState>,
    sink: &impl LogDelivery,
    report: MessageReport,
    reservation: Option<LogDeliveryReservation>,
) -> Delivery {
    emit_message_report_with_clock(app, sink, report, reservation, chrono::Utc::now).await
}

async fn emit_message_report_with_clock(
    app: &Arc<BotState>,
    sink: &impl LogDelivery,
    mut report: MessageReport,
    reservation: Option<LogDeliveryReservation>,
    expiry_clock: impl FnOnce() -> chrono::DateTime<chrono::Utc>,
) -> Delivery {
    let started = Instant::now();
    let Some(reservation) = reservation.or_else(|| reserve_log_delivery(app)) else {
        return Delivery::Dropped;
    };
    let Some(_permit) = reservation.acquire(app).await else {
        return Delivery::Dropped;
    };
    let now = expiry_clock().timestamp_millis();
    for (field, expires_at_ms) in report.retained_expiries {
        if expires_at_ms <= now {
            report
                .vars
                .insert(field.into(), "unavailable (snapshot expired)".into());
            report
                .vars
                .insert("coverage".into(), "retained snapshot unavailable".into());
        }
    }
    emit_to_observed(
        app,
        sink,
        report.guild_id,
        report.event,
        report.vars,
        None,
        Admission::Held(started),
    )
    .await
}

fn message_vars(guild: GuildId, channel: ChannelId, id: MessageId) -> BTreeMap<String, String> {
    BTreeMap::from([
        ("channel".into(), format!("<#{channel}>")),
        ("channel_id".into(), channel.to_string()),
        ("message_id".into(), id.to_string()),
        (
            "message_url".into(),
            format!("https://discord.com/channels/{guild}/{channel}/{id}"),
        ),
        ("mention".into(), "unavailable".into()),
        ("user".into(), "unavailable".into()),
        ("user_id".into(), "unavailable".into()),
        ("before".into(), "unavailable (not captured)".into()),
        ("after".into(), "not supplied in this update".into()),
        ("content".into(), "unavailable (not captured)".into()),
        ("attachments".into(), "unavailable (not captured)".into()),
        ("coverage".into(), "retained observation unavailable".into()),
    ])
}

fn retained_content(row: &MessageSnapshot) -> String {
    retained_content_with_limit(row, 1000)
}

fn retained_content_with_limit(row: &MessageSnapshot, limit: usize) -> String {
    match row.fields.content.as_deref() {
        Some("") => "empty".into(),
        Some(text) => {
            let mut shown = clip(text, limit);
            if shown != text {
                shown.push_str(" [display clipped]");
            }
            if row.fields.content_truncated {
                shown.push_str(" [retained text truncated]");
            }
            shown
        }
        None => "not supplied to capture".into(),
    }
}

fn retained_attachments(row: &MessageSnapshot) -> String {
    retained_attachments_with_limit(row, 1200)
}

fn retained_attachments_with_limit(row: &MessageSnapshot, limit: usize) -> String {
    match row.fields.attachments.as_ref() {
        None => "not supplied to capture".into(),
        Some(items) if items.is_empty() && !row.fields.attachments_truncated => "none".into(),
        Some(items) => {
            let mut shown = String::new();
            if row.fields.attachments_truncated {
                let omitted = row.fields.attachments_omitted.unwrap_or(0);
                if omitted > 0 {
                    shown.push_str(&format!(
                        "[attachment capture truncated; {omitted} attachment(s) omitted]\n"
                    ));
                } else {
                    shown.push_str("[attachment metadata truncated during capture]\n");
                }
            }
            for item in items {
                let next = format!("{} ({})\n", item.filename, item.url);
                if shown.len() + next.len() > limit {
                    shown.push_str("[display clipped]");
                    break;
                }
                shown.push_str(&next);
            }
            shown
        }
    }
}

fn bound_default_value(vars: &mut BTreeMap<String, String>, name: &str, units: usize) {
    let Some(value) = vars.get_mut(name) else {
        return;
    };
    if value.encode_utf16().count() <= units {
        return;
    }
    let capture_truncated = value.contains("[retained text truncated]");
    let marker = if capture_truncated {
        " [display clipped; retained text truncated]"
    } else {
        " [display clipped]"
    };
    *value = format!(
        "{}{}",
        clip(value, units.saturating_sub(marker.len())),
        marker
    );
}

fn bound_default_message_vars(event: &str, vars: &mut BTreeMap<String, String>) {
    match event {
        "message_edit" => {
            bound_default_value(vars, "before", 600);
            bound_default_value(vars, "after", 600);
            bound_default_value(vars, "attachments", 240);
        }
        "message_delete" | "automod_delete" => {
            bound_default_value(vars, "content", 900);
            bound_default_value(vars, "attachments", 400);
        }
        _ => {}
    }
}

const AUTOMOD_SHA256_PREFIX: &str = "sha256 ";

fn split_automod_proving_content(content: &str) -> (Option<String>, String) {
    if let Some(rest) = content.strip_prefix(AUTOMOD_SHA256_PREFIX) {
        let hash_value: String = rest
            .chars()
            .take_while(|ch| ch.is_ascii_hexdigit() || *ch == ',')
            .collect();
        let mut tail = rest[hash_value.len()..].trim_start();
        if let Some(stripped) = tail.strip_prefix(';') {
            tail = stripped.trim_start();
        }
        return (
            Some(format!("{AUTOMOD_SHA256_PREFIX}{hash_value}")),
            tail.to_string(),
        );
    }
    if let Some(idx) = content.rfind("; sha256 ") {
        let hashes = content[idx + 2..].trim().to_string();
        let head = content[..idx].trim().to_string();
        return (Some(hashes), head);
    }
    (None, content.to_string())
}

#[cfg(test)]
thread_local! {
    static FLAT_LOG_RENDERS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn flat_log_renders() -> usize {
    FLAT_LOG_RENDERS.with(std::cell::Cell::get)
}

/// Flat review body for evidence-bound tests.
#[cfg(test)]
pub(crate) fn render_log_template(
    event: &str,
    template: &str,
    vars: &mut BTreeMap<String, String>,
) -> String {
    FLAT_LOG_RENDERS.with(|renders| renders.set(renders.get() + 1));
    bound_log_template_vars(event, template, vars);
    templates::render_bounded(template, vars, 2000)
}

/// Evidence bounds applied before rendering fields or a custom description.
/// Automod `{content}` is bounded for every template, including a guild override.
fn bound_log_template_vars(event: &str, template: &str, vars: &mut BTreeMap<String, String>) {
    if template == default_template(event) {
        bound_default_message_vars(event, vars);
    }
    if event == "automod" {
        if template == default_template(event) {
            // The shipped evidence is one field: keep proving digests whole
            // within that field before the generic embed limiter sees it.
            bound_automod_content_var("{content}", vars, 1024);
        } else {
            bound_automod_content_var(template, vars, 2000);
        }
    }
}

fn substituted_key_count(template: &str, key: &str) -> usize {
    templates::template_keys(template)
        .filter(|candidate| *candidate == key)
        .count()
}

fn is_sha256_digest(digest: &str) -> bool {
    digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Keep a prefix of complete digests. When some are omitted, say how many.
/// A budget that cannot hold one digest still reports the full omitted count
/// when that phrase fits, and never returns a cut digest.
fn bound_proving_hash_list(hashes: &str, budget: usize) -> String {
    if hashes.encode_utf16().count() <= budget {
        return hashes.to_string();
    }
    let Some(body) = hashes.strip_prefix(AUTOMOD_SHA256_PREFIX) else {
        return String::new();
    };
    if body.is_empty() {
        return String::new();
    }
    let digests: Vec<&str> = body.split(',').collect();
    if !digests.iter().copied().all(is_sha256_digest) {
        return String::new();
    }
    let total = digests.len();
    for shown in (0..total).rev() {
        let omitted = total - shown;
        let text = if shown == 0 {
            format!("and {omitted} more")
        } else {
            format!(
                "{AUTOMOD_SHA256_PREFIX}{} and {omitted} more",
                digests[..shown].join(",")
            )
        };
        if text.encode_utf16().count() <= budget {
            return text;
        }
    }
    String::new()
}

/// Clip a non-hash tail. Keep the display marker only when the marker and
/// `clip`'s ellipsis both fit; otherwise return a clip that fits, or nothing
/// when even the ellipsis would exceed the budget (a zero limit).
fn bound_plain_automod_tail(tail: &str, budget: usize) -> String {
    if tail.encode_utf16().count() <= budget {
        return tail.to_string();
    }
    let marker = " [display clipped]";
    let with_marker = format!(
        "{}{marker}",
        clip(tail, budget.saturating_sub(marker.encode_utf16().count()))
    );
    if with_marker.encode_utf16().count() <= budget {
        return with_marker;
    }
    let clipped = clip(tail, budget);
    if clipped.encode_utf16().count() <= budget {
        clipped
    } else {
        String::new()
    }
}

pub(crate) fn bound_automod_content_var(
    template: &str,
    vars: &mut BTreeMap<String, String>,
    max_units: usize,
) {
    let Some(content) = vars.remove("content") else {
        return;
    };
    if content.is_empty() {
        vars.insert("content".into(), content);
        return;
    }
    let copies = substituted_key_count(template, "content");
    if copies == 0 {
        vars.insert("content".into(), content);
        return;
    }
    let budget = templates::substitution_budget(template, vars, "content", max_units) / copies;
    let bounded = match split_automod_proving_content(&content) {
        (Some(hashes), tail) if tail.is_empty() => bound_proving_hash_list(&hashes, budget),
        (Some(hashes), tail) => {
            let hash_units = hashes.encode_utf16().count();
            let marker = " [display clipped]";
            let marker_units = marker.encode_utf16().count();
            let sep = "; ";
            let sep_units = sep.encode_utf16().count();
            if hash_units.saturating_add(sep_units) >= budget {
                bound_proving_hash_list(&hashes, budget)
            } else if tail.encode_utf16().count() <= budget.saturating_sub(hash_units + sep_units) {
                format!("{hashes}{sep}{tail}")
            } else {
                // `clip` still emits an ellipsis when the tail budget is zero, and the
                // marker is longer than that remainder. Drop the tail instead of
                // returning a string `render_bounded` would have to cut through a digest.
                let tail_budget = budget.saturating_sub(hash_units + sep_units + marker_units);
                let clipped = format!("{hashes}{sep}{}{marker}", clip(&tail, tail_budget));
                if clipped.encode_utf16().count() <= budget {
                    clipped
                } else {
                    bound_proving_hash_list(&hashes, budget)
                }
            }
        }
        (None, tail) => bound_plain_automod_tail(&tail, budget),
    };
    vars.insert("content".into(), bounded);
}

/// Stored snapshot generations start at 1. A row with this generation was built
/// from the bot's in-process recent-message cache, not read from the guild store.
pub(crate) const MEMORY_CACHE_GENERATION: i64 = 0;

fn from_memory_cache(row: &MessageSnapshot) -> bool {
    row.generation == MEMORY_CACHE_GENERATION
}

pub(crate) fn apply_retained_edit(
    report: &mut MessageReport,
    before: Option<&MessageSnapshot>,
    after: Option<&MessageSnapshot>,
) {
    if let Some(row) = before {
        report.retained_expiries.insert("before", row.expires_at_ms);
        report.vars.insert("before".into(), retained_content(row));
        report.vars.insert(
            "coverage".into(),
            if from_memory_cache(row) {
                "from memory cache".into()
            } else if row.continuous {
                "last observed; Gateway order may be incomplete".into()
            } else {
                "last observed; observation gap or restart".into()
            },
        );
    } else {
        report
            .vars
            .insert("before".into(), "unavailable (not captured)".into());
    }
    if let Some(row) = after {
        report.retained_expiries.insert("after", row.expires_at_ms);
        report
            .retained_expiries
            .insert("attachments", row.expires_at_ms);
        report.vars.insert("after".into(), retained_content(row));
        report
            .vars
            .insert("attachments".into(), retained_attachments(row));
    }
    if let Some(id) = after
        .and_then(|row| row.fields.author_id)
        .or_else(|| before.and_then(|row| row.fields.author_id))
    {
        report.vars.insert("user_id".into(), id.to_string());
        report.vars.insert("mention".into(), format!("<@{id}>"));
    }
}

pub(crate) fn apply_retained_delete(report: &mut MessageReport, row: Option<&MessageSnapshot>) {
    if let Some(row) = row {
        report
            .retained_expiries
            .insert("content", row.expires_at_ms);
        report
            .retained_expiries
            .insert("attachments", row.expires_at_ms);
        report.vars.insert("content".into(), retained_content(row));
        report
            .vars
            .insert("attachments".into(), retained_attachments(row));
        report.vars.insert(
            "coverage".into(),
            if from_memory_cache(row) {
                "from memory cache".into()
            } else if row.continuous {
                "last observed; later edits may be missing".into()
            } else {
                "last observed; observation gap or restart".into()
            },
        );
        if let Some(id) = row.fields.author_id {
            report.vars.insert("user_id".into(), id.to_string());
            report.vars.insert("mention".into(), format!("<@{id}>"));
        }
    } else {
        report
            .vars
            .insert("content".into(), "unavailable (not captured)".into());
        report
            .vars
            .insert("attachments".into(), "unavailable (not captured)".into());
        report
            .vars
            .insert("coverage".into(), "retained snapshot unavailable".into());
    }
}

pub(crate) struct BulkTranscript {
    pub total: usize,
    pub retained: usize,
    pub unavailable: usize,
    pub unknown: usize,
    pub omitted: usize,
    pub filtered: usize,
    /// Pending automod ids kept in this transcript. Covered only after delivery.
    pub pending_automod: Vec<MessageId>,
    included_authors: HashSet<i64>,
    bytes: usize,
    entries: Vec<BulkTranscriptEntry>,
}

struct BulkTranscriptEntry {
    id: MessageId,
    text: String,
    expires_at_ms: Option<i64>,
}

impl BulkTranscript {
    pub fn new(total: usize) -> Self {
        Self {
            total,
            retained: 0,
            unavailable: 0,
            unknown: 0,
            omitted: 0,
            filtered: 0,
            pending_automod: Vec::new(),
            included_authors: HashSet::new(),
            bytes: "jModGuard last-observed deleted messages\n\n".len(),
            entries: Vec::new(),
        }
    }

    pub fn push(&mut self, id: MessageId, row: Option<&MessageSnapshot>) {
        let line = if let Some(row) = row {
            self.retained += 1;
            if let Some(author) = row.fields.author_id {
                self.included_authors.insert(author);
            }
            format!(
                "Message {} | author {} | {}\nText: {}\nAttachments: {}\n\n",
                id,
                row.fields
                    .author_id
                    .map_or_else(|| "unavailable".into(), |id| id.to_string()),
                if from_memory_cache(row) {
                    "from memory cache"
                } else if row.continuous {
                    "last observed; later edits may be missing"
                } else {
                    "observation gap"
                },
                retained_content_with_limit(row, 16_000),
                retained_attachments_with_limit(row, 4000)
            )
        } else {
            self.unavailable += 1;
            format!("Message {} | retained content unavailable\n\n", id)
        };
        self.push_line(id, line, row.map(|row| row.expires_at_ms));
    }

    pub fn push_unknown(&mut self, id: MessageId) {
        self.unknown += 1;
        self.push_line(
            id,
            format!("Message {} | snapshot storage unavailable\n\n", id),
            None,
        );
    }

    fn push_line(&mut self, id: MessageId, line: String, expires_at_ms: Option<i64>) {
        if self.bytes.saturating_add(line.len()).saturating_add(200) <= 256 * 1024 {
            self.bytes += line.len();
            self.entries.push(BulkTranscriptEntry {
                id,
                text: line,
                expires_at_ms,
            });
        } else {
            self.omitted += 1;
        }
    }

    fn expire_retained(&mut self, now: i64) {
        for entry in &mut self.entries {
            if entry.expires_at_ms.is_some_and(|expiry| expiry <= now) {
                self.bytes -= entry.text.len();
                entry.text = format!(
                    "Message {} | retained content unavailable (snapshot expired)\n\n",
                    entry.id
                );
                self.bytes += entry.text.len();
                entry.expires_at_ms = None;
                self.retained -= 1;
                self.unavailable += 1;
            }
        }
    }

    pub fn push_filtered(&mut self) {
        self.filtered += 1;
    }

    pub fn peel_automod_delete(&mut self) {
        self.total = self.total.saturating_sub(1);
    }

    pub fn keep_pending_automod(&mut self, id: MessageId) {
        self.pending_automod.push(id);
    }

    /// The id could not be reserved, so it must not remain in this transcript.
    pub fn drop_unreserved(&mut self) {
        self.total = self.total.saturating_sub(1);
    }

    pub fn worth_sending(&self) -> bool {
        self.total > 0
            && (self.retained > 0 || self.unavailable > 0 || self.unknown > 0 || self.filtered > 0)
    }

    fn finish(&self) -> Vec<u8> {
        let mut text = String::with_capacity(self.bytes.saturating_add(200));
        text.push_str("jModGuard last-observed deleted messages\n\n");
        for entry in &self.entries {
            text.push_str(&entry.text);
        }
        if self.omitted > 0 {
            text.push_str(&format!(
                "\n{} entries omitted because transcript reached 256 KiB.\n",
                self.omitted
            ));
        }
        text.into_bytes()
    }
}

fn fallback_bulk_parts(
    template: &str,
    display: &BTreeMap<String, String>,
    transcript: &BulkTranscript,
) -> Vec<String> {
    let mut parts = vec![String::new()];
    let mut used = 0usize;
    let mut shown = 0usize;
    let mut clipped = 0usize;
    for entry in &transcript.entries {
        let entry = &entry.text;
        let slot = parts.len() - 1;
        let limit = if slot == 0 { 1100 } else { 1700 };
        let entry_units = entry.encode_utf16().count();
        if used > 0 && used + entry_units > limit {
            if parts.len() == 3 {
                break;
            }
            parts.push(String::new());
            used = 0;
        }
        let slot = parts.len() - 1;
        let available = (if slot == 0 { 1100usize } else { 1700usize }).saturating_sub(used);
        if entry_units <= available {
            parts[slot].push_str(entry);
            used += entry_units;
        } else {
            let (prefix, _) = take_utf16_prefix(entry, available.saturating_sub(24));
            const MARKER: &str = " [entry clipped]\n";
            parts[slot].push_str(prefix);
            parts[slot].push_str(MARKER);
            used += prefix.encode_utf16().count() + MARKER.len();
            clipped += 1;
        }
        shown += 1;
    }
    let omitted = transcript.omitted + transcript.entries.len().saturating_sub(shown);
    let mut fallback_display = display.clone();
    fallback_display.insert("omitted".into(), omitted.to_string());
    fallback_display.insert(
        "details".into(),
        format!(
            "Discord rejected the transcript attachment (HTTP 403); using bounded text fallback; {} entries omitted",
            omitted
        ),
    );
    let rendered = templates::render_bounded(template, &fallback_display, 2000);
    let summary = format!(
        "Discord rejected the transcript attachment (HTTP 403); using bounded text fallback. Unique deleted: {}; retained: {}; known missing: {}; storage unknown: {}; filtered: {}; entries omitted: {}; entries clipped: {}.\n",
        transcript.total,
        transcript.retained,
        transcript.unavailable,
        transcript.unknown,
        transcript.filtered,
        omitted,
        clipped
    );
    parts[0] = format!("{}\n{}\n{}", clip(&rendered, 450), summary, parts[0]);
    let part_count = parts.len();
    for (index, part) in parts.iter_mut().enumerate().skip(1) {
        *part = format!(
            "Deleted messages continued ({}/{}):\n{}",
            index + 1,
            part_count,
            part
        );
    }
    parts
}

fn attachment_permission_denied(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<serenity::Error>()
        .is_some_and(|discord_err| {
            matches!(
                discord_err,
                serenity::Error::Http(http_error)
                    if http_error
                        .status_code()
                        .is_some_and(|status| status.as_u16() == 403)
            )
        })
}

/// Discord answered with a non-success status, so the transcript was rejected.
/// A transport error, a truncated body, or a decode failure does not: Serenity
/// reports those after `request` has already accepted HTTP 200.
fn bulk_send_definitely_rejected(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<serenity::Error>()
        .is_some_and(|discord_err| {
            matches!(
                discord_err,
                serenity::Error::Http(http_error) if http_error.status_code().is_some()
            )
        })
}

struct BulkSendFailure {
    error: Option<anyhow::Error>,
    ambiguous: bool,
}

async fn send_bulk_message(
    app: &Arc<BotState>,
    sink: &impl LogDelivery,
    destination: ChannelId,
    message: CreateMessage,
    attachment: Option<CreateAttachment>,
    left: Duration,
    mut attempt: Option<&mut crate::discord::LogAttempt<'_>>,
) -> Result<(), BulkSendFailure> {
    let call = crate::discord::race_discord_call(&app.activation, async {
        if let Some(attempt) = attempt.as_deref_mut() {
            let app = Arc::clone(app);
            let on_global_rate_limit = move |wait| {
                crate::handlers::observe_member_sync_rate_limit_wait(&app, wait);
            };
            sink.send_after_rate_limit(
                destination,
                message,
                attachment,
                &|| true,
                &on_global_rate_limit,
                Some(attempt),
            )
            .await
        } else {
            let message = match attachment {
                Some(file) => message.add_file(file),
                None => message,
            };
            sink.send(destination, message).await.map(|()| true)
        }
    });
    let result = tokio::time::timeout(left, call).await;
    use crate::discord::DiscordCall;
    let error = match result {
        Ok(DiscordCall::Finished(Ok(true))) => return Ok(()),
        Ok(DiscordCall::Finished(Err(error))) => Some(error),
        _ => None,
    };
    let ambiguous = match attempt {
        Some(attempt) => {
            attempt.previous_part_sent
                || *attempt.status == crate::discord::LogDispatch::MayHaveSent
        }
        None => error
            .as_ref()
            .is_none_or(|error| !bulk_send_definitely_rejected(error)),
    };
    Err(BulkSendFailure { error, ambiguous })
}

struct TextFallbackDelivery {
    outcome: crate::automod_delete_marks::BulkDeliveryOutcome,
    terminal_error: Option<serenity::Error>,
    recovery: crate::discord::RecoveryEpoch,
}

struct BulkDeliveryRequest<'a> {
    destination: ChannelId,
    rest_target: crate::discord::DiscordRestTarget,
    template: &'a str,
    display: &'a BTreeMap<String, String>,
    transcript: &'a BulkTranscript,
    deadline: Duration,
    started: Instant,
}

async fn deliver_bulk_text_fallback_parts(
    app: &Arc<BotState>,
    sink: &impl LogDelivery,
    request: &BulkDeliveryRequest<'_>,
    mut failure_recovery: crate::discord::RecoveryEpoch,
    mut attempt: Option<&mut crate::discord::LogAttempt<'_>>,
) -> TextFallbackDelivery {
    use crate::automod_delete_marks::BulkDeliveryOutcome;
    let parts = fallback_bulk_parts(request.template, request.display, request.transcript);
    let part_count = parts.len();
    let mut parts_sent = 0usize;
    let mut terminal_error = None;
    let mut ambiguous = false;
    for details in parts {
        let left = request.deadline.saturating_sub(request.started.elapsed());
        if left.is_zero() {
            // Nothing is in flight. Parts already accepted are still a partial delivery.
            ambiguous = parts_sent > 0;
            break;
        }
        failure_recovery = app
            .remembered_discord_targets
            .capture_recovery_epoch(request.rest_target);
        match send_bulk_message(
            app,
            sink,
            request.destination,
            log_message(
                "message_bulk_delete",
                "{details}",
                &BTreeMap::from([("details".into(), details)]),
            ),
            None,
            left,
            attempt.as_deref_mut(),
        )
        .await
        {
            Ok(()) => {
                parts_sent += 1;
                if let Some(attempt) = attempt.as_deref_mut() {
                    attempt.previous_part_sent = true;
                }
            }
            Err(failure) => {
                terminal_error = failure.error.and_then(|error| error.downcast().ok());
                // A later part's rejection still follows bytes Discord already accepted.
                ambiguous = parts_sent > 0 || failure.ambiguous;
                break;
            }
        }
    }
    let outcome = if parts_sent == part_count && part_count > 0 {
        BulkDeliveryOutcome::Delivered
    } else if ambiguous {
        BulkDeliveryOutcome::Ambiguous
    } else {
        BulkDeliveryOutcome::Failed
    };
    TextFallbackDelivery {
        outcome,
        terminal_error,
        recovery: failure_recovery,
    }
}

/// Send one bulk transcript. A definite attachment 403 uses the bounded
/// plain-text chunks. A timeout, cancellation, or partial fallback is ambiguous
/// and must not be retried or followed by a deferred replay.
async fn deliver_attached_bulk(
    app: &Arc<BotState>,
    sink: &impl LogDelivery,
    request: &BulkDeliveryRequest<'_>,
    mut attempt: Option<&mut crate::discord::LogAttempt<'_>>,
) -> crate::automod_delete_marks::BulkDeliveryOutcome {
    use crate::automod_delete_marks::BulkDeliveryOutcome;
    let message = log_message("message_bulk_delete", request.template, request.display);
    let attachment = CreateAttachment::bytes(request.transcript.finish(), "deleted-messages.txt");
    let mut terminal_error: Option<serenity::Error> = None;
    let mut failure_recovery = app
        .remembered_discord_targets
        .capture_recovery_epoch(request.rest_target);
    let outcome = match send_bulk_message(
        app,
        sink,
        request.destination,
        message,
        Some(attachment),
        request.deadline.saturating_sub(request.started.elapsed()),
        attempt.as_deref_mut(),
    )
    .await
    {
        Ok(()) => BulkDeliveryOutcome::Delivered,
        Err(failure) => {
            if !failure.ambiguous
                && failure
                    .error
                    .as_ref()
                    .is_some_and(attachment_permission_denied)
            {
                // Attach Files may be absent while Send Messages still works.
                let fallback =
                    deliver_bulk_text_fallback_parts(app, sink, request, failure_recovery, attempt)
                        .await;
                failure_recovery = fallback.recovery;
                terminal_error = fallback.terminal_error;
                fallback.outcome
            } else {
                terminal_error = failure.error.and_then(|error| error.downcast().ok());
                if failure.ambiguous {
                    BulkDeliveryOutcome::Ambiguous
                } else {
                    BulkDeliveryOutcome::Failed
                }
            }
        }
    };
    finish_bulk_channel_delivery(
        app,
        failure_recovery,
        request.rest_target,
        matches!(outcome, BulkDeliveryOutcome::Delivered),
        terminal_error.as_ref(),
    );
    outcome
}

pub(crate) use crate::automod_delete_marks::BulkDeliveryOutcome;

pub(crate) fn bulk_log_suppressed(
    app: &BotState,
    cfg: &crate::state::CachedGuildConfig,
    guild_id: u64,
    source: ChannelId,
) -> bool {
    let Some(destination) = channel_for(cfg, "message_bulk_delete") else {
        return true;
    };
    let rest_target = crate::discord::DiscordRestTarget::GuildChannel {
        guild: guild_id,
        channel: destination.get(),
    };
    if app
        .remembered_discord_targets
        .blocked(rest_target, Instant::now())
    {
        return true;
    }
    let vars = BTreeMap::from([
        ("channel".into(), format!("<#{source}>")),
        ("channel_id".into(), source.to_string()),
    ]);
    cfg.log_filters
        .get("message_bulk_delete")
        .is_some_and(|filter| excluded(filter, &vars))
}

pub(crate) fn begin_bulk_delivery(
    app: &BotState,
    guild: GuildId,
    channel: ChannelId,
    ids: &[MessageId],
) {
    let raw: Vec<u64> = ids.iter().map(|id| id.get()).collect();
    app.automod_delete_marks
        .begin_bulk_delivery(guild.get(), channel.get(), &raw);
}

pub(crate) async fn settle_bulk_delivery(
    app: &Arc<BotState>,
    sink: &impl LogDelivery,
    guild: GuildId,
    channel: ChannelId,
    ids: &[MessageId],
    outcome: BulkDeliveryOutcome,
) {
    let raw: Vec<u64> = ids.iter().map(|id| id.get()).collect();
    let deferred =
        app.automod_delete_marks
            .finish_bulk_delivery(guild.get(), channel.get(), &raw, outcome);
    for item in deferred {
        if let Some(settlement) = item.automod {
            emit_reconciled_automod_delete(
                app,
                sink,
                AutomodDeleteContext {
                    guild_id: guild.get(),
                    channel: channel.get(),
                    message: item.message,
                    rule_id: &settlement.rule_id,
                    rule_name: &settlement.rule_name,
                    reason: &settlement.reason,
                },
                settlement.retained.as_ref(),
                settlement.fallback_to_bulk,
            )
            .await;
        } else {
            emit_replayed_plain_delete(
                app,
                sink,
                guild,
                channel,
                MessageId::new(item.message),
                item.retained.as_ref(),
                false,
            )
            .await;
        }
    }
}

pub(crate) async fn replay_unconfirmed_plain_delete(
    app: &Arc<BotState>,
    sink: &impl LogDelivery,
    guild_id: GuildId,
    channel: ChannelId,
    id: MessageId,
    removal: &crate::automod_delete_marks::UnconfirmedRemoval,
) {
    if removal.action != crate::automod_delete_marks::UnconfirmedMarkRemoval::ReplayPlainDelete {
        return;
    }
    if matches!(
        app.automod_delete_marks.claim_or_defer_plain_replay(
            guild_id.get(),
            channel.get(),
            id.get(),
            removal.retained.clone(),
        ),
        crate::automod_delete_marks::BulkPlainReplay::Covered
            | crate::automod_delete_marks::BulkPlainReplay::Deferred
    ) {
        return;
    }
    emit_replayed_plain_delete(
        app,
        sink,
        guild_id,
        channel,
        id,
        removal.retained.as_ref(),
        false,
    )
    .await;
}

pub(crate) async fn emit_retained_bulk(
    app: &Arc<BotState>,
    ctx: &Context,
    guild: GuildId,
    channel: ChannelId,
    transcript: BulkTranscript,
) -> BulkDeliveryOutcome {
    emit_retained_bulk_to(app, ctx.http.as_ref(), guild, channel, transcript).await
}

pub(crate) async fn emit_retained_bulk_to(
    app: &Arc<BotState>,
    sink: &impl LogDelivery,
    guild: GuildId,
    channel: ChannelId,
    transcript: BulkTranscript,
) -> BulkDeliveryOutcome {
    emit_retained_bulk_with_journal(
        app,
        sink,
        guild,
        channel,
        transcript,
        None,
        chrono::Utc::now,
    )
    .await
}

async fn emit_retained_bulk_with_journal(
    app: &Arc<BotState>,
    sink: &impl LogDelivery,
    guild: GuildId,
    channel: ChannelId,
    mut transcript: BulkTranscript,
    journal: Option<db::CleanupJournalKey<'_>>,
    expiry_clock: impl FnOnce() -> chrono::DateTime<chrono::Utc>,
) -> BulkDeliveryOutcome {
    let time = chrono::Utc::now().to_rfc3339();
    let Some(_permit) = acquire_log_delivery(app).await else {
        return BulkDeliveryOutcome::Failed;
    };
    transcript.expire_retained(expiry_clock().timestamp_millis());
    let vars = BTreeMap::from([
        ("channel".into(), format!("<#{channel}>")),
        ("channel_id".into(), channel.to_string()),
        ("count".into(), transcript.total.to_string()),
        ("retained".into(), transcript.retained.to_string()),
        ("unavailable".into(), transcript.unavailable.to_string()),
        ("unknown".into(), transcript.unknown.to_string()),
        ("filtered".into(), transcript.filtered.to_string()),
        ("omitted".into(), transcript.omitted.to_string()),
        (
            "details".into(),
            format!(
                "transcript attached; {} omitted by 256 KiB limit; {} excluded by user filter",
                transcript.omitted, transcript.filtered
            ),
        ),
        ("time".into(), time),
    ]);
    let deadline = Duration::from_secs(app.cfg.log.discord_timeout_secs);
    let started = Instant::now();
    let mut status = crate::discord::LogDispatch::Pending;
    let mut attempt =
        journal.map(|key| crate::discord::LogAttempt::new(&mut status, Some((&app.db, key))));
    let routing = tokio::time::timeout(deadline.saturating_sub(started.elapsed()), async {
        if let Some(attempt) = &attempt {
            attempt.ensure_current_enrollment().await?;
        }
        app.configs.get(&app.db, guild.get()).await
    });
    let cfg = match routing.await {
        Ok(Ok(cfg)) => cfg,
        _ => {
            record_delivery_failure(app);
            return BulkDeliveryOutcome::Failed;
        }
    };
    let Some(destination) = channel_for(&cfg, "message_bulk_delete") else {
        return BulkDeliveryOutcome::Failed;
    };
    let rest_target = crate::discord::DiscordRestTarget::GuildChannel {
        guild: guild.get(),
        channel: destination.get(),
    };
    if bulk_log_suppressed(app, &cfg, guild.get(), channel) {
        return BulkDeliveryOutcome::Failed;
    }
    if cfg
        .log_filters
        .get("message_bulk_delete")
        .is_some_and(|filter| {
            transcript.included_authors.iter().any(|author| {
                filter
                    .users
                    .iter()
                    .any(|ignored| ignored == &author.to_string())
            })
        })
    {
        // The filter changed after transcript construction. Suppress all
        // retained payload rather than expose a newly ignored author's text.
        let mut display = vars;
        display.insert(
            "details".into(),
            "transcript unavailable after filter change".into(),
        );
        templates::format_log_timestamps(&mut display);
        let template = cfg
            .templates
            .get("message_bulk_delete")
            .map(String::as_str)
            .unwrap_or_else(|| default_template("message_bulk_delete"));
        let left = deadline.saturating_sub(started.elapsed());
        if left.is_zero() {
            record_delivery_failure(app);
            return BulkDeliveryOutcome::Failed;
        }
        return match send_bulk_message(
            app,
            sink,
            destination,
            log_message("message_bulk_delete", template, &display),
            None,
            left,
            attempt.as_mut(),
        )
        .await
        {
            Ok(()) => BulkDeliveryOutcome::Delivered,
            Err(failure) => {
                record_delivery_failure(app);
                if failure.ambiguous {
                    BulkDeliveryOutcome::Ambiguous
                } else {
                    BulkDeliveryOutcome::Failed
                }
            }
        };
    }
    let template = cfg
        .templates
        .get("message_bulk_delete")
        .map(String::as_str)
        .unwrap_or_else(|| default_template("message_bulk_delete"));
    let mut display = vars;
    templates::format_log_timestamps(&mut display);
    deliver_attached_bulk(
        app,
        sink,
        &BulkDeliveryRequest {
            destination,
            rest_target,
            template,
            display: &display,
            transcript: &transcript,
            deadline,
            started,
        },
        attempt.as_mut(),
    )
    .await
}

fn finish_bulk_channel_delivery(
    app: &BotState,
    recovery: crate::discord::RecoveryEpoch,
    rest_target: crate::discord::DiscordRestTarget,
    delivered: bool,
    terminal_error: Option<&serenity::Error>,
) {
    if delivered {
        app.remembered_discord_targets.forget(rest_target);
        return;
    }
    if let Some(error) = terminal_error {
        app.remembered_discord_targets.remember_rest_rejection(
            recovery,
            error,
            rest_target,
            Instant::now(),
        );
    }
    record_delivery_failure(app);
}

#[cfg(test)]
pub(crate) fn settle_bulk_channel_delivery(
    app: &BotState,
    recovery: crate::discord::RecoveryEpoch,
    rest_target: crate::discord::DiscordRestTarget,
    delivered: bool,
    terminal_error: Option<&serenity::Error>,
) {
    finish_bulk_channel_delivery(app, recovery, rest_target, delivered, terminal_error);
}

fn take_utf16_prefix(text: &str, max_units: usize) -> (&str, &str) {
    let mut units = 0;
    let mut boundary = 0;
    for (index, ch) in text.char_indices() {
        if units + ch.len_utf16() > max_units {
            break;
        }
        units += ch.len_utf16();
        boundary = index + ch.len_utf8();
    }
    text.split_at(boundary)
}

/// Use only fields in the delivered update; cache-filled values are not edit history.
/// A timestamp and supplied content or attachments make an update an edit
/// candidate. Capture compares it with the prior observation before delivery.
/// The bot's own updates never become candidates.
pub(crate) fn message_update_report(
    event: &MessageUpdateEvent,
    known_author_id: Option<u64>,
    bot_user_id: Option<u64>,
    cache: Option<&serenity::cache::Cache>,
) -> Option<MessageReport> {
    let guild_id = event.guild_id?;
    let edited_at = event.edited_timestamp?;
    if event.content.is_none() && event.attachments.is_none() {
        return None;
    }
    let author_id = event
        .author
        .as_ref()
        .map(|author| author.id.get())
        .or(known_author_id)
        .filter(|id| *id != 0);
    if let (Some(author_id), Some(bot_user_id)) = (author_id, bot_user_id.filter(|id| *id != 0))
        && author_id == bot_user_id
    {
        return None;
    }
    let mut vars = message_vars(guild_id, event.channel_id, event.id);
    if let Some(guild) = cache.and_then(|cache| cache.guild(guild_id))
        && let Some(channel) = guild.channels.get(&event.channel_id).or_else(|| {
            guild
                .threads
                .iter()
                .find(|thread| thread.id == event.channel_id)
        })
    {
        vars.insert("channel".into(), format!("#{}", channel.name));
    }
    vars.insert("time".into(), edited_at.to_string());
    vars.insert(
        "after".into(),
        event
            .content
            .as_deref()
            .map(|s| clip(s, 1000))
            .unwrap_or_else(|| "not supplied in this update".into()),
    );
    vars.insert(
        "attachments".into(),
        event
            .attachments
            .as_ref()
            .map(|a| a.len().to_string())
            .unwrap_or_else(|| "not supplied in this update".into()),
    );
    if let Some(author) = &event.author {
        vars.extend(templates::user_vars(
            author.id.get(),
            &author.name,
            author.global_name.as_deref().unwrap_or(&author.name),
        ));
    } else if let Some(author_id) = known_author_id.filter(|id| *id != 0) {
        // A message-create observation can identify an author without
        // supplying an author name or any earlier message content.
        vars.insert("user_id".into(), author_id.to_string());
    }
    Some(MessageReport {
        guild_id,
        event: "message_edit",
        vars,
        retained_expiries: BTreeMap::new(),
    })
}

fn apply_delete_snippet(
    app: &BotState,
    guild_id: GuildId,
    channel: ChannelId,
    id: MessageId,
    vars: &mut BTreeMap<String, String>,
    consume_snippet: bool,
) {
    let snippet = if consume_snippet {
        take_snippet(app, guild_id.get(), channel.get(), id.get())
    } else {
        peek_snippet(app, guild_id.get(), channel.get(), id.get())
    };
    if let Some(snippet) = snippet {
        vars.extend(templates::user_vars(
            snippet.author,
            &snippet.author.to_string(),
            &snippet.author.to_string(),
        ));
    }
}

pub(crate) fn message_delete_report(
    app: &BotState,
    guild_id: GuildId,
    channel: ChannelId,
    id: MessageId,
) -> MessageReport {
    let mut vars = message_vars(guild_id, channel, id);
    apply_delete_snippet(app, guild_id, channel, id, &mut vars, true);
    MessageReport {
        guild_id,
        event: "message_delete",
        vars,
        retained_expiries: BTreeMap::new(),
    }
}

/// Builds a plain-delete report without consuming the cached snippet (tests and
/// gateway-first reconciliation that still need author context later).
#[cfg(test)]
pub(crate) fn message_delete_report_peek(
    app: &BotState,
    guild_id: GuildId,
    channel: ChannelId,
    id: MessageId,
) -> MessageReport {
    let mut vars = message_vars(guild_id, channel, id);
    apply_delete_snippet(app, guild_id, channel, id, &mut vars, false);
    MessageReport {
        guild_id,
        event: "message_delete",
        vars,
        retained_expiries: BTreeMap::new(),
    }
}

#[derive(Clone, Copy)]
struct MessageLocation {
    guild_id: GuildId,
    channel: ChannelId,
    id: MessageId,
}

#[derive(Clone, Copy)]
pub(crate) struct AutomodDeleteContext<'a> {
    pub(crate) guild_id: u64,
    pub(crate) channel: u64,
    pub(crate) message: u64,
    pub(crate) rule_id: &'a str,
    pub(crate) rule_name: &'a str,
    pub(crate) reason: &'a str,
}

pub(crate) struct OwnedAutomodDeleteContext {
    pub(crate) guild_id: u64,
    pub(crate) channel: u64,
    pub(crate) message: u64,
    pub(crate) rule_id: String,
    pub(crate) rule_name: String,
    pub(crate) reason: String,
}

impl OwnedAutomodDeleteContext {
    fn as_ref(&self) -> AutomodDeleteContext<'_> {
        AutomodDeleteContext {
            guild_id: self.guild_id,
            channel: self.channel,
            message: self.message,
            rule_id: &self.rule_id,
            rule_name: &self.rule_name,
            reason: &self.reason,
        }
    }
}

pub(crate) fn automod_delete_report(
    app: &BotState,
    ctx: AutomodDeleteContext<'_>,
    retained: Option<&MessageSnapshot>,
) -> MessageReport {
    let guild_id = GuildId::new(ctx.guild_id);
    let channel = ChannelId::new(ctx.channel);
    let id = MessageId::new(ctx.message);
    let mut vars = message_vars(guild_id, channel, id);
    apply_delete_snippet(app, guild_id, channel, id, &mut vars, false);
    vars.insert("rule_id".into(), ctx.rule_id.to_owned());
    vars.insert("rule".into(), ctx.rule_name.to_owned());
    vars.insert("reason".into(), ctx.reason.to_owned());
    let mut report = MessageReport {
        guild_id,
        event: "automod_delete",
        vars,
        retained_expiries: BTreeMap::new(),
    };
    if let Some(row) = retained {
        apply_retained_delete(&mut report, Some(row));
    }
    report
}

pub(crate) fn peel_automod_from_bulk(
    report: &Option<MessageReport>,
    automod_individual: bool,
) -> bool {
    automod_individual
        && matches!(
            report,
            None | Some(MessageReport {
                event: "automod_delete",
                ..
            })
        )
}

fn settle_automod_retained(
    app: &BotState,
    guild: u64,
    channel: u64,
    message: u64,
    retained: Option<&MessageSnapshot>,
) -> Option<MessageSnapshot> {
    use crate::automod_delete_marks::settlement_retained;
    settlement_retained(retained.cloned()).or_else(|| {
        app.automod_delete_marks
            .take_stored_retained(guild, channel, message)
    })
}

pub(crate) async fn emit_plain_message_delete(
    app: &std::sync::Arc<BotState>,
    sink: &impl LogDelivery,
    guild_id: GuildId,
    channel: ChannelId,
    id: MessageId,
    retained: Option<&MessageSnapshot>,
) {
    emit_plain_message_delete_with_clock(
        app,
        sink,
        guild_id,
        channel,
        id,
        retained,
        chrono::Utc::now,
    )
    .await;
}

async fn emit_plain_message_delete_with_clock(
    app: &std::sync::Arc<BotState>,
    sink: &impl LogDelivery,
    guild_id: GuildId,
    channel: ChannelId,
    id: MessageId,
    retained: Option<&MessageSnapshot>,
    expiry_clock: impl FnOnce() -> chrono::DateTime<chrono::Utc>,
) {
    let retained = settle_automod_retained(app, guild_id.get(), channel.get(), id.get(), retained);
    let started = Instant::now();
    let Some(_permit) = acquire_log_delivery(app).await else {
        return;
    };
    let retained = crate::automod_delete_marks::settlement_retained_at(
        retained,
        expiry_clock().timestamp_millis(),
    );
    let mut report = message_delete_report(app, guild_id, channel, id);
    if let Some(row) = retained.as_ref() {
        apply_retained_delete(&mut report, Some(row));
    }
    emit_to_observed(
        app,
        sink,
        report.guild_id,
        report.event,
        report.vars,
        None,
        Admission::Held(started),
    )
    .await;
}

/// REST failed or was cancelled after a gateway delete was held back.
/// A pending id already written into a delivered bulk transcript is not logged again.
/// Otherwise the delete goes to `message_delete` when that channel exists, and to
/// `message_bulk_delete` when that is the only configured fallback.
pub(crate) async fn emit_replayed_plain_delete(
    app: &std::sync::Arc<BotState>,
    sink: &impl LogDelivery,
    guild_id: GuildId,
    channel: ChannelId,
    id: MessageId,
    retained: Option<&MessageSnapshot>,
    covered_by_bulk: bool,
) {
    if covered_by_bulk {
        return;
    }
    let Ok(cfg) = app.configs.get(&app.db, guild_id.get()).await else {
        return;
    };
    if channel_for(&cfg, "message_delete").is_some() {
        drop(cfg);
        emit_plain_message_delete(app, sink, guild_id, channel, id, retained).await;
        return;
    }
    if channel_for(&cfg, "message_bulk_delete").is_none() {
        return;
    }
    emit_failure_bulk(
        app,
        sink,
        &cfg,
        MessageLocation {
            guild_id,
            channel,
            id,
        },
        retained,
        Admission::Immediate,
    )
    .await;
}

async fn emit_failure_bulk(
    app: &std::sync::Arc<BotState>,
    sink: &impl LogDelivery,
    cfg: &crate::state::CachedGuildConfig,
    location: MessageLocation,
    retained: Option<&MessageSnapshot>,
    admission: Admission,
) {
    let MessageLocation {
        guild_id,
        channel,
        id,
    } = location;
    // Channel exclusion and a remembered-unavailable destination suppress the
    // report. A user filter still sends a count without that author's text.
    if bulk_log_suppressed(app, cfg, guild_id.get(), channel) {
        return;
    }
    let _permit = match admission {
        Admission::Held(_) => None,
        Admission::Immediate | Admission::WaitForShutdown => {
            let Some(permit) = acquire_log_delivery(app).await else {
                return;
            };
            Some(permit)
        }
    };
    let Ok(cfg) = app.configs.get(&app.db, guild_id.get()).await else {
        return;
    };
    if bulk_log_suppressed(app, &cfg, guild_id.get(), channel) {
        return;
    }
    let Some(destination) = channel_for(&cfg, "message_bulk_delete") else {
        return;
    };
    let rest_target = crate::discord::DiscordRestTarget::GuildChannel {
        guild: guild_id.get(),
        channel: destination.get(),
    };
    let retained = settle_automod_retained(app, guild_id.get(), channel.get(), id.get(), retained);
    let filter = cfg.log_filters.get("message_bulk_delete");
    let author_ignored = retained
        .as_ref()
        .and_then(|row| row.fields.author_id)
        .is_some_and(|author| {
            filter.is_some_and(|filter| {
                filter
                    .users
                    .iter()
                    .any(|ignored| ignored == &author.to_string())
            })
        });
    let mut transcript = BulkTranscript::new(1);
    let details = if author_ignored {
        transcript.push_filtered();
        "excluded by user filter".to_string()
    } else if let Some(row) = retained.as_ref() {
        transcript.push(id, Some(row));
        let text = retained_content_with_limit(row, 500);
        format!("last observed: {text}")
    } else {
        transcript.push_unknown(id);
        "retained snapshot unavailable".to_string()
    };
    if !transcript.worth_sending() {
        return;
    }
    let mut vars = BTreeMap::from([
        ("channel".into(), format!("<#{channel}>")),
        ("channel_id".into(), channel.to_string()),
        ("count".into(), transcript.total.to_string()),
        ("retained".into(), transcript.retained.to_string()),
        ("unavailable".into(), transcript.unavailable.to_string()),
        ("unknown".into(), transcript.unknown.to_string()),
        ("filtered".into(), transcript.filtered.to_string()),
        ("omitted".into(), transcript.omitted.to_string()),
        ("details".into(), details),
        ("time".into(), chrono::Utc::now().to_rfc3339()),
    ]);
    let template = cfg
        .templates
        .get("message_bulk_delete")
        .map(String::as_str)
        .unwrap_or_else(|| default_template("message_bulk_delete"));
    templates::format_log_timestamps(&mut vars);
    if !app.activation.may_record() {
        return;
    }
    let deadline = Duration::from_secs(app.cfg.log.discord_timeout_secs);
    let started = Instant::now();
    deliver_attached_bulk(
        app,
        sink,
        &BulkDeliveryRequest {
            destination,
            rest_target,
            template,
            display: &vars,
            transcript: &transcript,
            deadline,
            started,
        },
        None,
    )
    .await;
}

/// Gateway delete logging. Returns `None` when an automod delete is pending REST
/// confirmation so callers do not emit a premature plain `message_delete`.
pub(crate) fn observed_delete_report(
    app: &BotState,
    guild_id: GuildId,
    channel: ChannelId,
    id: MessageId,
    retained: Option<&MessageSnapshot>,
) -> Option<MessageReport> {
    classify_observed_delete(app, guild_id, channel, id, retained)
}

/// Bulk-delete observation. A pending id is not covered here. Coverage is set
/// only after the transcript that kept the id is actually delivered.
#[cfg(test)]
pub(crate) fn observed_bulk_delete_report(
    app: &BotState,
    guild_id: GuildId,
    channel: ChannelId,
    id: MessageId,
    retained: Option<&MessageSnapshot>,
) -> Option<MessageReport> {
    observed_delete_report(app, guild_id, channel, id, retained)
}

pub(crate) struct BulkDeletePlacement {
    pub report: Option<MessageReport>,
    /// Pending automod id is in-flight in the bulk log and may stay in the transcript.
    pub reserved_pending: bool,
}

/// Classify one bulk member. When `reserve_pending` is set, a pending automod id
/// is reserved under the same lock as the observation. Reservation failure means
/// the id must not be appended: a concurrent REST failure may already have logged it.
pub(crate) fn place_bulk_delete(
    app: &BotState,
    guild_id: GuildId,
    channel: ChannelId,
    id: MessageId,
    retained: Option<&MessageSnapshot>,
    reserve_pending: bool,
) -> BulkDeletePlacement {
    use crate::automod_delete_marks::GatewayDeleteObservation;
    let _ = claim_cleanup_gateway(
        app,
        guild_id,
        channel,
        id,
        retained,
        crate::automod_delete_marks::GatewayDeleteOrigin::Bulk,
    );
    let (observation, reserved_pending) = app.automod_delete_marks.observe_and_reserve_bulk_delete(
        guild_id.get(),
        channel.get(),
        id.get(),
        retained.cloned(),
        reserve_pending,
    );
    let mut report = match observation {
        GatewayDeleteObservation::Automod {
            rule_id,
            rule_name,
            reason,
        } => automod_delete_report(
            app,
            AutomodDeleteContext {
                guild_id: guild_id.get(),
                channel: channel.get(),
                message: id.get(),
                rule_id: &rule_id,
                rule_name: &rule_name,
                reason: &reason,
            },
            retained,
        ),
        GatewayDeleteObservation::PendingAutomod => {
            return BulkDeletePlacement {
                report: None,
                reserved_pending,
            };
        }
        GatewayDeleteObservation::Suppressed => {
            return BulkDeletePlacement {
                report: None,
                reserved_pending: false,
            };
        }
        GatewayDeleteObservation::Plain => message_delete_report(app, guild_id, channel, id),
    };
    if let Some(row) = retained {
        apply_retained_delete(&mut report, Some(row));
    }
    BulkDeletePlacement {
        report: Some(report),
        reserved_pending: false,
    }
}

fn classify_observed_delete(
    app: &BotState,
    guild_id: GuildId,
    channel: ChannelId,
    id: MessageId,
    retained: Option<&MessageSnapshot>,
) -> Option<MessageReport> {
    use crate::automod_delete_marks::GatewayDeleteObservation;
    let _ = claim_cleanup_gateway(
        app,
        guild_id,
        channel,
        id,
        retained,
        crate::automod_delete_marks::GatewayDeleteOrigin::Single,
    );
    let retained_for_mark = retained.cloned();
    let observation = app.automod_delete_marks.observe_gateway_delete(
        guild_id.get(),
        channel.get(),
        id.get(),
        retained_for_mark,
    );
    let mut report = match observation {
        GatewayDeleteObservation::Automod {
            rule_id,
            rule_name,
            reason,
        } => automod_delete_report(
            app,
            AutomodDeleteContext {
                guild_id: guild_id.get(),
                channel: channel.get(),
                message: id.get(),
                rule_id: &rule_id,
                rule_name: &rule_name,
                reason: &reason,
            },
            retained,
        ),
        GatewayDeleteObservation::PendingAutomod | GatewayDeleteObservation::Suppressed => {
            return None;
        }
        GatewayDeleteObservation::Plain => message_delete_report(app, guild_id, channel, id),
    };
    if let Some(row) = retained {
        apply_retained_delete(&mut report, Some(row));
    }
    Some(report)
}

/// After REST confirms an automod delete that already produced a plain gateway
/// `message_delete`, emit the dedicated `automod_delete` report.
pub(crate) async fn emit_reconciled_automod_delete(
    app: &std::sync::Arc<BotState>,
    sink: &impl LogDelivery,
    ctx: AutomodDeleteContext<'_>,
    retained: Option<&MessageSnapshot>,
    fallback_to_bulk: bool,
) {
    emit_reconciled_automod_delete_with(
        app,
        sink,
        ctx,
        retained,
        fallback_to_bulk,
        Admission::Immediate,
        chrono::Utc::now,
    )
    .await;
}

async fn emit_reconciled_automod_delete_with(
    app: &std::sync::Arc<BotState>,
    sink: &impl LogDelivery,
    ctx: AutomodDeleteContext<'_>,
    retained: Option<&MessageSnapshot>,
    fallback_to_bulk: bool,
    admission: Admission,
    expiry_clock: impl FnOnce() -> chrono::DateTime<chrono::Utc>,
) {
    let retained = settle_automod_retained(app, ctx.guild_id, ctx.channel, ctx.message, retained);
    if fallback_to_bulk
        && let Ok(cfg) = app.configs.get(&app.db, ctx.guild_id).await
        && channel_for(&cfg, "automod_delete").is_none()
    {
        if channel_for(&cfg, "message_bulk_delete").is_some() {
            emit_failure_bulk(
                app,
                sink,
                &cfg,
                MessageLocation {
                    guild_id: GuildId::new(ctx.guild_id),
                    channel: ChannelId::new(ctx.channel),
                    id: MessageId::new(ctx.message),
                },
                retained.as_ref(),
                admission,
            )
            .await;
        }
        return;
    }
    let started = match admission {
        Admission::Held(started) => started,
        _ => Instant::now(),
    };
    let _permit = match admission {
        Admission::Held(_) => None,
        Admission::Immediate | Admission::WaitForShutdown => {
            let Some(permit) = acquire_log_delivery(app).await else {
                return;
            };
            Some(permit)
        }
    };
    let retained = crate::automod_delete_marks::settlement_retained_at(
        retained,
        expiry_clock().timestamp_millis(),
    );
    let report = automod_delete_report(app, ctx, retained.as_ref());
    emit_to_observed(
        app,
        sink,
        report.guild_id,
        report.event,
        report.vars,
        None,
        Admission::Held(started),
    )
    .await;
}

/// Reconciled automod delete logging without blocking the enforcement caller.
/// Delivery or bounded waiting capacity is reserved before the spawn.
/// Report-slot pressure does not apply; a queued report expires if no delivery
/// slot becomes available within the configured timeout.
pub(crate) fn spawn_reconciled_automod_delete(
    app: std::sync::Arc<BotState>,
    sink: std::sync::Arc<impl LogDelivery + Send + 'static>,
    ctx: OwnedAutomodDeleteContext,
    retained: Option<db::guild_data::MessageSnapshot>,
    fallback_to_bulk: bool,
) {
    let Some(reservation) = reserve_log_delivery(&app) else {
        return;
    };
    tokio::spawn(async move {
        let Some(_permit) = reservation.acquire(&app).await else {
            return;
        };
        emit_reconciled_automod_delete_with(
            &app,
            sink.as_ref(),
            ctx.as_ref(),
            retained.as_ref(),
            fallback_to_bulk,
            Admission::Held(Instant::now()),
            chrono::Utc::now,
        )
        .await;
    });
}

/// REST succeeded. Stored marks reconcile through the placement owner. A delete
/// with an overflow row emits `automod_delete` itself when an individual
/// route exists. A delete with no correlation row leaves reporting to the gateway.
pub(crate) async fn complete_prepared_automod_delete(
    app: &Arc<BotState>,
    sink: &impl LogDelivery,
    prepared: &crate::automod_delete_marks::PreparedAutomodDelete,
    ctx: AutomodDeleteContext<'_>,
) {
    let needs_route = matches!(
        prepared.disposition,
        crate::automod_delete_marks::DeleteDisposition::Unmarked
            | crate::automod_delete_marks::DeleteDisposition::Untracked
    );
    let (individual_route, bulk_route) = if needs_route {
        let cfg = app.configs.get(&app.db, ctx.guild_id).await.ok();
        (
            cfg.as_ref()
                .is_some_and(|cfg| channel_for(cfg, "automod_delete").is_some()),
            cfg.as_ref()
                .is_some_and(|cfg| channel_for(cfg, "message_bulk_delete").is_some()),
        )
    } else {
        (false, false)
    };
    let Some(settlement) = app.automod_delete_marks.confirm_prepared(
        prepared,
        crate::automod_delete_marks::AutomodDeleteRoutes {
            individual: individual_route,
            bulk: bulk_route,
        },
        ctx,
    ) else {
        return;
    };
    emit_reconciled_automod_delete(
        app,
        sink,
        AutomodDeleteContext {
            guild_id: ctx.guild_id,
            channel: ctx.channel,
            message: ctx.message,
            rule_id: &settlement.rule_id,
            rule_name: &settlement.rule_name,
            reason: &settlement.reason,
        },
        settlement.retained.as_ref(),
        settlement.fallback_to_bulk,
    )
    .await;
}

/// Same settlement as [`complete_prepared_automod_delete`], but the Discord send
/// is spawned so enforcement does not wait on it.
pub(crate) async fn spawn_prepared_automod_delete(
    app: Arc<BotState>,
    sink: Arc<impl LogDelivery + Send + 'static>,
    prepared: crate::automod_delete_marks::PreparedAutomodDelete,
    ctx: OwnedAutomodDeleteContext,
) {
    let needs_route = matches!(
        prepared.disposition,
        crate::automod_delete_marks::DeleteDisposition::Unmarked
            | crate::automod_delete_marks::DeleteDisposition::Untracked
    );
    let (individual_route, bulk_route) = if needs_route {
        let cfg = app.configs.get(&app.db, ctx.guild_id).await.ok();
        (
            cfg.as_ref()
                .is_some_and(|cfg| channel_for(cfg, "automod_delete").is_some()),
            cfg.as_ref()
                .is_some_and(|cfg| channel_for(cfg, "message_bulk_delete").is_some()),
        )
    } else {
        (false, false)
    };
    let Some(settlement) = app.automod_delete_marks.confirm_prepared(
        &prepared,
        crate::automod_delete_marks::AutomodDeleteRoutes {
            individual: individual_route,
            bulk: bulk_route,
        },
        ctx.as_ref(),
    ) else {
        return;
    };
    spawn_reconciled_automod_delete(
        app,
        sink,
        OwnedAutomodDeleteContext {
            guild_id: ctx.guild_id,
            channel: ctx.channel,
            message: ctx.message,
            rule_id: settlement.rule_id,
            rule_name: settlement.rule_name,
            reason: settlement.reason,
        },
        settlement.retained,
        settlement.fallback_to_bulk,
    );
}

/// Parameters for [`emit_mod_action`].
pub struct ModActionLog<'a> {
    pub action: &'a str,
    pub target_id: u64,
    pub target_name: &'a str,
    pub target_display: &'a str,
    pub actor_id: u64,
    pub actor_name: &'a str,
    pub source_channel_id: u64,
    pub reason: &'a str,
}

/// Emits a mod-action event with actor context (used by command behaviors).
pub async fn emit_mod_action(
    app: &Arc<BotState>,
    enrollment: Option<db::GuildEnrollment>,
    ctx: &Context,
    guild_id: GuildId,
    mut vars: BTreeMap<String, String>,
    details: ModActionLog<'_>,
) {
    let ModActionLog {
        action,
        target_id,
        target_name,
        target_display,
        actor_id,
        actor_name,
        source_channel_id,
        reason,
    } = details;
    if !app.activation.may_record() {
        return;
    }
    // Keep command/response context; confirmed behavior facts override defaults.
    vars.extend(templates::user_vars(target_id, target_name, target_display));
    vars.insert("actor".into(), format!("{} (<@{}>)", actor_name, actor_id));
    vars.insert("actor_id".into(), actor_id.to_string());
    vars.insert("source_channel_id".into(), source_channel_id.to_string());
    vars.insert("action".into(), action.to_string());
    vars.insert("reason".into(), reason.to_string());
    emit(app, ctx, guild_id, "mod_action", vars).await;

    crate::logging::log_persistence_result(
        "mod_action event",
        db::insert_enrolled_event(
            &app.db,
            enrollment.clone(),
            "mod_action",
            Some(target_id as i64),
            Some(actor_id as i64),
            &serde_json::json!({"action": action, "reason": reason}),
        )
        .await,
    );
}

/// Emits a member event (join/leave/ban/unban/kick) with full member context.
pub(crate) async fn emit_member_event(
    app: &Arc<BotState>,
    ctx: &Context,
    guild_id: GuildId,
    event: &str,
    user: &serenity::model::user::User,
    extra: BTreeMap<String, String>,
    observation: Option<MemberAuditObservation>,
) -> (Delivery, Option<BTreeMap<String, String>>) {
    emit_member_event_to(
        app,
        ctx.http.as_ref(),
        guild_id,
        event,
        user,
        extra,
        observation,
    )
    .await
}

pub(crate) async fn emit_member_event_to(
    app: &Arc<BotState>,
    sink: &impl LogDelivery,
    guild_id: GuildId,
    event: &str,
    user: &serenity::model::user::User,
    extra: BTreeMap<String, String>,
    observation: Option<MemberAuditObservation>,
) -> (Delivery, Option<BTreeMap<String, String>>) {
    let account_created = user.created_at();
    let account_age_seconds =
        (chrono::Utc::now().timestamp() - account_created.unix_timestamp()).max(0) as u64;

    let mut vars = templates::user_vars(
        user.id.get(),
        &user.name,
        user.global_name.as_deref().unwrap_or(&user.name),
    );
    vars.insert("account_created".into(), account_created.to_string());
    vars.insert(
        "account_age".into(),
        templates::format_duration(account_age_seconds),
    );
    vars.extend(extra);
    emit_to_observed_with_audit(
        app,
        sink,
        guild_id,
        event,
        vars,
        || true,
        AuditEmitOptions {
            observation,
            rejoin_enrich_user: if event == "member_rejoin" {
                Some(user)
            } else {
                None
            },
            ..Default::default()
        },
    )
    .await
}

/// Emits a departure after the paced member check proved the captured stay is
/// absent. The Gateway handler has already returned, so use the saved profile
/// and the original event time instead of requiring another Discord lookup.
pub(crate) async fn emit_verified_member_departure(
    app: &Arc<BotState>,
    http: &impl LogDelivery,
    guild_id: GuildId,
    departure: &db::guild_data::MemberDeparture,
    profile: Option<&db::guild_data::MemberProfile>,
) {
    let Some(vars) = verified_member_departure_vars(departure, profile) else {
        return;
    };
    let _ = emit_to_observed_with_audit(
        app,
        http,
        guild_id,
        "member_leave",
        vars,
        || true,
        AuditEmitOptions::default(),
    )
    .await;
}

fn verified_member_departure_vars(
    departure: &db::guild_data::MemberDeparture,
    profile: Option<&db::guild_data::MemberProfile>,
) -> Option<BTreeMap<String, String>> {
    let departed_at =
        chrono::DateTime::<chrono::Utc>::from_timestamp_millis(departure.departed_at_ms)?;
    let user_id = departure.user_id as u64;
    let id_text = user_id.to_string();
    let username = profile
        .and_then(|p| p.username.as_deref())
        .unwrap_or(&id_text);
    let display_name = profile.map(|p| p.display_name.as_str()).unwrap_or(username);
    let mut vars = templates::user_vars(user_id, username, display_name);
    let account_created = serenity::model::id::UserId::new(user_id).created_at();
    let account_age_seconds =
        (chrono::Utc::now().timestamp() - account_created.unix_timestamp()).max(0) as u64;
    vars.insert("account_created".into(), account_created.to_string());
    vars.insert(
        "account_age".into(),
        templates::format_duration(account_age_seconds),
    );
    vars.extend(member_join_vars_ms(departure.joined_at_ms, departed_at));
    Some(vars)
}

fn default_template(event: &str) -> &'static str {
    crate::defaults::rendered_log_template(event).unwrap_or("**{event}**\n{content}")
}

#[cfg(test)]
mod automod_delete_log;
#[cfg(test)]
pub(crate) use automod_delete_log::CoreTemplate;

#[cfg(test)]
pub(crate) mod tests;

/// Preserve the optional persistence result while making failed writes visible.
pub(crate) fn log_persistence_result<T>(
    kind: &'static str,
    result: anyhow::Result<T>,
) -> Option<T> {
    match result {
        Ok(value) => Some(value),
        Err(error) => {
            tracing::warn!("{kind} write failed: {error:#}");
            None
        }
    }
}

#[cfg(test)]
pub(crate) mod persistence_log_tests {
    use super::log_persistence_result;
    use parking_lot::Mutex;
    use std::io::Write;
    use std::sync::Arc;

    #[derive(Clone, Default)]
    pub(crate) struct CapturedLog(pub(crate) Arc<Mutex<Vec<u8>>>);

    impl Write for CapturedLog {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().write(bytes)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl CapturedLog {
        pub(crate) fn dispatch(&self) -> tracing::Dispatch {
            // While only one dispatcher is registered, tracing-core caches a
            // call site's first interest from the registering thread's default.
            // A parallel test without a capture would then cache `never` for a
            // call site this capture records. A second live dispatcher makes
            // registration consult every live dispatcher instead.
            static SECOND_DISPATCHER: std::sync::OnceLock<tracing::Dispatch> =
                std::sync::OnceLock::new();
            SECOND_DISPATCHER.get_or_init(|| {
                tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default())
            });
            let writer = self.clone();
            tracing::Dispatch::new(
                tracing_subscriber::fmt()
                    .without_time()
                    .with_ansi(false)
                    .with_writer(move || writer.clone())
                    .finish(),
            )
        }
        pub(crate) fn text(&self) -> String {
            String::from_utf8(self.0.lock().clone()).unwrap()
        }
    }

    #[test]
    fn failed_moderation_writes_log_each_operation_without_identifiers() {
        let log = CapturedLog::default();
        tracing::dispatcher::with_default(&log.dispatch(), || {
            for kind in [
                "automod event",
                "timeout_add event",
                "timeout_remove event",
                "mod_action event",
                "gateway ban row",
            ] {
                let result =
                    Err::<(), _>(anyhow::anyhow!("provider failure").context("write rejected"));
                assert!(log_persistence_result(kind, result).is_none());
            }
            assert_eq!(log_persistence_result("gateway ban row", Ok(7)), Some(7));
        });
        let text = log.text();
        assert_eq!(text.lines().count(), 5);
        for (line, kind) in text.lines().zip([
            "automod event",
            "timeout_add event",
            "timeout_remove event",
            "mod_action event",
            "gateway ban row",
        ]) {
            assert!(line.contains("WARN"));
            assert!(
                line.ends_with(&format!(
                    "{kind} write failed: write rejected: provider failure"
                )),
                "{line}"
            );
        }
    }
}
