//! Bot runtime state and compiled guild configuration cache.

use anyhow::{Context as _, Result};
use dashmap::DashMap;
use jmodguard::custom_rules::{WordDictionary, is_custom_id};
use parking_lot::Mutex;
use regex::Regex;
use serenity::gateway::{CollectorCallback, ShardManager, ShardRunnerMessage, VoiceGatewayManager};
use serenity::model::{
    Timestamp,
    event::Event,
    id::{ChannelId, GuildId, ShardId, UserId},
    voice::VoiceState,
};
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant};
use tokio::sync::watch;

use crate::automod::AutomodEngine;
use crate::config::BotProcessConfig;
use crate::db::{self, Db};
use crate::types::{CommandDef, GuildSettings, RuleDef};

/// In-flight Discord slash re-sync for one durable `slash_registry_version`.
///
/// Success is per-guild; remembering only the failures avoids re-POSTing
/// `set_commands` for every cached guild on every poll (rate-limit feedback)
/// while still refusing to commit the observed version until nothing remains.
struct SlashSyncProgress {
    target: u64,
    pass: SlashSyncPass,
    cache: SlashCacheState,
}

enum SlashSyncPass {
    FirstPass,
    RetryFailed(HashSet<u64>),
}

enum SlashCacheState {
    NeedsInvalidation,
    Invalidated,
}

struct SlashRetry {
    target: u64,
    revision: String,
    retry: crate::discord::RestRetry,
}

/// Last successful serialized Discord slash payload per guild. Guilds with
/// identical payloads share one allocation, which is freed when the last
/// guild referencing it is replaced or removed. Equality compares the full
/// serialized text.
#[derive(Default)]
pub(crate) struct SlashRegistrations {
    guilds: HashMap<u64, Arc<str>>,
    payloads: HashSet<Arc<str>>,
}

impl SlashRegistrations {
    pub(crate) fn matches(&self, guild: u64, payload: &str) -> bool {
        self.guilds
            .get(&guild)
            .is_some_and(|current| **current == *payload)
    }

    #[cfg(test)]
    pub(crate) fn contains(&self, guild: u64) -> bool {
        self.guilds.contains_key(&guild)
    }

    pub(crate) fn insert(&mut self, guild: u64, payload: String) {
        let shared = match self.payloads.get(payload.as_str()) {
            Some(existing) => Arc::clone(existing),
            None => {
                let shared = Arc::<str>::from(payload);
                self.payloads.insert(Arc::clone(&shared));
                shared
            }
        };
        if let Some(previous) = self.guilds.insert(guild, shared) {
            self.release(previous);
        }
    }

    pub(crate) fn remove(&mut self, guild: u64) {
        if let Some(previous) = self.guilds.remove(&guild) {
            self.release(previous);
        }
    }

    fn release(&mut self, payload: Arc<str>) {
        // References live only in this struct: the interned copy plus this one
        // means no guild still uses the payload.
        if Arc::strong_count(&payload) == 2 {
            self.payloads.remove(&*payload);
        }
    }

    #[cfg(test)]
    pub(crate) fn distinct_payloads(&self) -> usize {
        self.payloads.len()
    }

    #[cfg(test)]
    pub(crate) fn payload_bytes(&self) -> usize {
        self.payloads.iter().map(|payload| payload.len()).sum()
    }

    #[cfg(test)]
    pub(crate) fn shares_payload(&self, a: u64, b: u64) -> bool {
        match (self.guilds.get(&a), self.guilds.get(&b)) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }
}

#[derive(Default)]
struct StartupNoticeTask {
    stopping: bool,
    task: Option<tokio::task::JoinHandle<()>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum GatewayCaseAction {
    Ban,
    Unban,
}

const GATEWAY_CASE_SUPPRESSION_TTL: Duration = Duration::from_secs(30);
const GATEWAY_MANUAL_BAN_AUDIT_TTL: Duration = Duration::from_secs(120);
const MAX_GATEWAY_MANUAL_BAN_AUDIT_QUEUE: usize = 8;
const MAX_GATEWAY_CASE_SUPPRESSIONS: usize = 4096;
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SuppressionState {
    Active,
    Released,
}

/// Shared by a dispatch token and every echo captured from that exact dispatch.
#[derive(Debug, Default)]
struct SuppressionRelease(AtomicBool);

impl SuppressionRelease {
    fn state(&self) -> SuppressionState {
        if self.0.load(Ordering::Acquire) {
            SuppressionState::Released
        } else {
            SuppressionState::Active
        }
    }

    fn release(&self) {
        self.0.store(true, Ordering::Release);
    }
}

#[derive(Debug, Clone)]
pub(crate) struct GatewayCaseSuppression {
    id: u128,
    released: Arc<SuppressionRelease>,
}

/// One decision shared by the mirror, case routing and attribution.
pub(crate) struct GatewayBanEcho {
    pub(crate) suppress_case: bool,
    pub(crate) owned_by_bot: bool,
    pub(crate) operation_id: Option<String>,
}

enum BanEchoState {
    Unowned,
    First(Option<String>),
    Repeated(Option<String>),
}

impl BanEchoState {
    fn into_echo(self) -> GatewayBanEcho {
        match self {
            Self::Unowned => GatewayBanEcho {
                suppress_case: false,
                owned_by_bot: false,
                operation_id: None,
            },
            Self::First(operation_id) => GatewayBanEcho {
                suppress_case: true,
                owned_by_bot: true,
                operation_id,
            },
            Self::Repeated(operation_id) => GatewayBanEcho {
                suppress_case: false,
                owned_by_bot: true,
                operation_id,
            },
        }
    }
}

/// Identity captured before awaits, still revocable by its own failed dispatch.
pub(crate) struct GatewayBanEchoCapture {
    echo: BanEchoState,
    released: Option<Arc<SuppressionRelease>>,
}

impl GatewayBanEchoCapture {
    /// Resolve once before persistence so every consumer uses the same decision.
    pub(crate) fn resolve(self) -> GatewayBanEcho {
        if self
            .released
            .is_some_and(|released| released.state() == SuppressionState::Released)
        {
            BanEchoState::Unowned.into_echo()
        } else {
            self.echo.into_echo()
        }
    }
}

struct GatewayCaseEntry {
    action: GatewayCaseAction,
    guild: u64,
    user: u64,
    operation_id: Option<String>,
    expires: Instant,
    released: Arc<SuppressionRelease>,
}

struct GatewayBanEchoEntry {
    expires: Instant,
    operation_id: Option<String>,
    released: Arc<SuppressionRelease>,
}

/// Lock stripes stay fixed; registrations and durable peer identities are scoped
/// to each guild/user. Retained delivery owners keep registrations until storage
/// completes or the captured membership is invalidated.
struct GatewayBanFlight {
    started_at_ms: i64,
    subjects: HashMap<(u64, u64), GatewayBanSubject>,
}

struct GatewayBanSubject {
    active: usize,
    active_ids: Vec<db::GatewayBanPeer>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ObservationRegistration {
    Registered,
    Released,
}

pub(crate) struct GatewayBanObservation {
    pub(crate) delivery_id: db::guild_data::CaseId,
    flight: Arc<Mutex<GatewayBanFlight>>,
    guild: u64,
    user: u64,
    pub(crate) observed: chrono::DateTime<chrono::Utc>,
    registration: ObservationRegistration,
    app: std::sync::Weak<BotState>,
    runtime: tokio::runtime::Handle,
    pub(crate) enrollment: Option<db::GuildEnrollment>,
}

impl GatewayBanObservation {
    pub(crate) fn overlapping_deliveries(
        &self,
        enrollment: &db::GuildEnrollment,
    ) -> Vec<db::GatewayBanPeer> {
        self.flight
            .lock()
            .subjects
            .get(&(self.guild, self.user))
            .map(|subject| {
                subject
                    .active_ids
                    .iter()
                    .filter(|peer| {
                        peer.id != self.delivery_id.as_str()
                            && peer.observed_at_ms >= enrollment.joined_at_ns / 1_000_000
                    })
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    /// New deliveries cannot claim audits from before this process started.
    /// Live registrations and durable peer dependencies cover overlap; ordinary
    /// storage failures remain owned by the retained delivery task.
    pub(crate) fn audit_after_ms(&self) -> i64 {
        self.flight.lock().started_at_ms
    }

    pub(crate) async fn finish(mut self) {
        self.release();
        // Cancelling the caller must not discard a saved row's queued audit.
        if let Some(retry) = self.retry() {
            let _ = retry.await;
        }
    }

    fn release(&mut self) {
        if self.registration == ObservationRegistration::Released {
            return;
        }
        let mut flight = self.flight.lock();
        if let Some(subject) = flight.subjects.get_mut(&(self.guild, self.user)) {
            subject
                .active_ids
                .retain(|peer| peer.id != self.delivery_id.as_str());
            subject.active = subject.active.saturating_sub(1);
            if subject.active == 0 {
                flight.subjects.remove(&(self.guild, self.user));
            }
        }
        self.registration = ObservationRegistration::Released;
    }

    fn retry(&self) -> Option<tokio::task::JoinHandle<()>> {
        let app = self.app.upgrade()?;
        let enrollment = self.enrollment.clone()?;
        let (guild, user) = (self.guild, self.user);
        let entries = app.gateway_manual_ban_audit_entries.lock().pending(
            guild,
            user,
            Some(self.observed.timestamp_millis()),
        );
        if entries.is_empty() {
            return None;
        }
        Some(self.runtime.spawn(async move {
            crate::handlers::reconcile_gateway_ban_audits(
                &app,
                Some(enrollment),
                guild,
                user,
                entries,
            )
            .await;
        }))
    }
}

impl Drop for GatewayBanObservation {
    fn drop(&mut self) {
        if self.registration == ObservationRegistration::Registered {
            // The flight lock protects only in-memory bookkeeping. No SQL or
            // async wait can hold it, so release never needs a cleanup thread.
            self.release();
            self.retry();
        }
    }
}

fn gateway_ban_audit_blocked(flight: &GatewayBanFlight, guild: u64, user: u64) -> bool {
    flight
        .subjects
        .get(&(guild, user))
        .is_some_and(|subject| subject.active != 0)
}

fn gateway_ban_flight_index(guild: u64, user: u64, shards: usize) -> usize {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    (guild, user).hash(&mut hasher);
    hasher.finish() as usize % shards
}

#[derive(Default)]
struct GatewayManualBanAuditQueue {
    entries: HashMap<(u64, u64), VecDeque<PendingGatewayBanAudit>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AuditValidityState {
    Live,
    Invalidated,
}

struct AuditValidity(AtomicBool);

impl AuditValidity {
    fn new() -> Self {
        Self(AtomicBool::new(true))
    }

    fn state(&self) -> AuditValidityState {
        if self.0.load(Ordering::Acquire) {
            AuditValidityState::Live
        } else {
            AuditValidityState::Invalidated
        }
    }

    fn invalidate(&self) {
        self.0.store(false, Ordering::Release);
    }
}

#[derive(Default)]
struct AuditRetrySlot {
    active: AtomicBool,
    unmatched: AtomicBool,
    #[cfg(test)]
    claimed: tokio::sync::Notify,
}

impl AuditRetrySlot {
    fn try_claim(self: &Arc<Self>) -> Option<GatewayBanAuditRetry> {
        self.active
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()?;
        #[cfg(test)]
        self.claimed.notify_one();
        Some(GatewayBanAuditRetry {
            slot: Arc::clone(self),
        })
    }
}

enum AuditPass {
    Initial,
    Retrying { _owner: GatewayBanAuditRetry },
}

impl AuditPass {
    fn is_initial(&self) -> bool {
        matches!(self, Self::Initial)
    }
}

struct PendingGatewayBanAudit {
    entry_id: i64,
    expires: tokio::time::Instant,
    attribution: Option<db::GatewayBanAuditAttribution>,
    valid: Arc<AuditValidity>,
    retrying: Arc<AuditRetrySlot>,
}

struct GatewayBanAuditRetry {
    slot: Arc<AuditRetrySlot>,
}

impl Drop for GatewayBanAuditRetry {
    fn drop(&mut self) {
        self.slot.active.store(false, Ordering::Release);
    }
}

impl Drop for PendingGatewayBanAudit {
    fn drop(&mut self) {
        // Clear, expiry, eviction and acknowledgment also revoke sleeping passes.
        self.valid.invalidate();
    }
}

impl GatewayManualBanAuditQueue {
    fn prune(&mut self, now: tokio::time::Instant) {
        for deque in self.entries.values_mut() {
            deque.retain(|entry| entry.expires > now);
        }
        self.entries.retain(|_, deque| !deque.is_empty());
    }

    #[cfg(test)]
    fn queue(&mut self, guild: u64, user: u64, entry_id: i64) {
        self.queue_attributed(guild, user, entry_id, None);
    }

    fn queue_attributed(
        &mut self,
        guild: u64,
        user: u64,
        entry_id: i64,
        attribution: Option<db::GatewayBanAuditAttribution>,
    ) {
        if entry_id <= 0 {
            return;
        }
        let now = tokio::time::Instant::now();
        self.prune(now);
        let deque = self.entries.entry((guild, user)).or_default();
        if let Some(entry) = deque.iter_mut().find(|entry| entry.entry_id == entry_id) {
            if entry.attribution.is_none() {
                entry.attribution = attribution;
            }
            return;
        }
        while deque.len() >= MAX_GATEWAY_MANUAL_BAN_AUDIT_QUEUE {
            deque.pop_front();
        }
        deque.push_back(PendingGatewayBanAudit {
            entry_id,
            expires: now + GATEWAY_MANUAL_BAN_AUDIT_TTL,
            attribution,
            valid: Arc::new(AuditValidity::new()),
            retrying: Arc::new(AuditRetrySlot::default()),
        });
    }

    fn pending(&mut self, guild: u64, user: u64, observation: Option<i64>) -> Vec<i64> {
        self.prune(tokio::time::Instant::now());
        self.entries
            .get(&(guild, user))
            .into_iter()
            .flatten()
            .filter(|entry| {
                // Overlapping deliveries can block the first pass. Only a
                // completed miss can ignore unrelated observation releases.
                !entry.retrying.unmatched.load(Ordering::Acquire)
                    || observation.is_none_or(|observed| {
                        let audit_at = (entry.entry_id >> 22) + 1_420_070_400_000;
                        (0..=5_000).contains(&(observed - audit_at))
                    })
            })
            .map(|entry| entry.entry_id)
            .collect()
    }

    #[cfg(test)]
    fn clear(&mut self, guild: u64, user: u64) {
        self.entries.remove(&(guild, user));
    }

    fn drop_entry(&mut self, guild: u64, user: u64, entry_id: i64) {
        if entry_id <= 0 {
            return;
        }
        let now = tokio::time::Instant::now();
        self.prune(now);
        let key = (guild, user);
        let Some(deque) = self.entries.get_mut(&key) else {
            return;
        };
        deque.retain(|entry| entry.entry_id != entry_id);
        if deque.is_empty() {
            self.entries.remove(&key);
        }
    }
}

#[derive(Default)]
struct GatewayCaseSuppressions {
    next_token: u128,
    entries: HashMap<u128, GatewayCaseEntry>,
    /// Ban tokens already consumed. A second delivery of the same bot echo
    /// has no token left, but it is still the bot's ban until this expires
    /// or an unban clears it or its dispatch is released. The string is that
    /// attempt's operation id.
    recent_ban_echo: HashMap<(u64, u64), GatewayBanEchoEntry>,
}

/// A write failure cannot be recorded in the same unavailable guild store.
/// Keep its enrollment and affected users until the worker can persist the gap.
#[derive(Clone)]
pub(crate) struct PendingMemberGap {
    pub(crate) guild_id: u64,
    pub(crate) enrollment_id: Option<String>,
    pub(crate) users: Vec<(i64, db::guild_data::MemberVerifyKind)>,
    pub(crate) reason: String,
    generation: u64,
}

#[derive(Default)]
struct PendingMemberGaps {
    generation: u64,
    by_scope: HashMap<(u64, Option<String>), PendingMemberGap>,
}

impl PendingMemberGaps {
    fn remember(
        &mut self,
        guild_id: u64,
        enrollment_id: Option<String>,
        user_id: Option<i64>,
        reason: &str,
    ) {
        const MAX_AFFECTED_USERS: usize = 1024;
        self.generation = self.generation.wrapping_add(1);
        let key = (guild_id, enrollment_id.clone());
        let gap = self
            .by_scope
            .entry(key)
            .or_insert_with(|| PendingMemberGap {
                guild_id,
                enrollment_id,
                users: Vec::new(),
                reason: reason.to_owned(),
                generation: self.generation,
            });
        gap.generation = self.generation;
        gap.reason = reason.to_owned();
        let kind = if reason.contains("ban") {
            db::guild_data::MemberVerifyKind::Ban
        } else {
            db::guild_data::MemberVerifyKind::Member
        };
        if let Some(user_id) = user_id.filter(|id| *id > 0)
            && !gap.users.contains(&(user_id, kind))
            && gap.users.len() < MAX_AFFECTED_USERS
        {
            gap.users.push((user_id, kind));
        }
    }

    fn snapshot(&self, guild_id: u64) -> Vec<PendingMemberGap> {
        self.by_scope
            .values()
            .filter(|gap| gap.guild_id == guild_id)
            .cloned()
            .collect()
    }

    fn acknowledge(&mut self, gap: &PendingMemberGap) {
        let key = (gap.guild_id, gap.enrollment_id.clone());
        if self
            .by_scope
            .get(&key)
            .is_some_and(|stored| stored.generation == gap.generation)
        {
            self.by_scope.remove(&key);
        }
    }
}

impl GatewayCaseSuppressions {
    fn prune(&mut self, now: Instant) {
        self.entries.retain(|_, entry| entry.expires > now);
        self.recent_ban_echo.retain(|_, entry| {
            entry.expires > now && entry.released.state() == SuppressionState::Active
        });
    }

    fn insert(
        &mut self,
        action: GatewayCaseAction,
        guild: u64,
        user: u64,
        operation_id: Option<String>,
    ) -> GatewayCaseSuppression {
        let now = Instant::now();
        self.prune(now);
        if self.entries.len() >= MAX_GATEWAY_CASE_SUPPRESSIONS
            && let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.expires)
                .map(|(key, _)| *key)
        {
            self.entries.remove(&oldest);
        }
        self.next_token += 1;
        let token = GatewayCaseSuppression {
            id: self.next_token,
            released: Arc::new(SuppressionRelease::default()),
        };
        self.entries.insert(
            token.id,
            GatewayCaseEntry {
                action,
                guild,
                user,
                operation_id,
                expires: now + GATEWAY_CASE_SUPPRESSION_TTL,
                released: Arc::clone(&token.released),
            },
        );
        token
    }

    fn release(&mut self, token: GatewayCaseSuppression) {
        // Consumption must not detach the captured echo from a definitive
        // failure. This flag belongs only to this dispatch, even after unban.
        token.released.release();
        self.prune(Instant::now());
        self.entries.remove(&token.id);
    }

    fn remove(&mut self, action: GatewayCaseAction, guild: u64, user: u64) -> bool {
        self.prune(Instant::now());
        let token = self
            .entries
            .iter()
            .filter(|(_, entry)| {
                entry.action == action && entry.guild == guild && entry.user == user
            })
            .min_by_key(|(_, entry)| entry.expires)
            .map(|(token, _)| *token);
        let Some(entry) = token.and_then(|token| self.entries.remove(&token)) else {
            return false;
        };
        if entry.action == GatewayCaseAction::Ban {
            self.recent_ban_echo.insert(
                (entry.guild, entry.user),
                GatewayBanEchoEntry {
                    expires: Instant::now() + GATEWAY_CASE_SUPPRESSION_TTL,
                    operation_id: entry.operation_id,
                    released: entry.released,
                },
            );
        }
        true
    }

    /// `Some` when a consumed bot ban echo is still remembered.
    /// The string is that attempt's operation id, when the dispatch saved one.
    #[cfg(test)]
    fn ban_echo_operation(&mut self, guild: u64, user: u64) -> Option<Option<String>> {
        let now = Instant::now();
        self.prune(now);
        self.recent_ban_echo
            .get(&(guild, user))
            .map(|entry| entry.operation_id.clone())
    }

    fn clear_ban_echo(&mut self, guild: u64, user: u64) {
        self.recent_ban_echo.remove(&(guild, user));
        // Pending tokens may belong to a newer dispatch that started before
        // this unban callback. Only consumed echo ownership ends here.
    }
}

#[derive(Clone)]
pub(crate) struct PendingAuditLink {
    pub(crate) action: crate::db::guild_data::CaseAction,
    pub(crate) guild: u64,
    pub(crate) subject: u64,
    pub(crate) case_id: crate::db::guild_data::CaseId,
    pub(crate) operation_id: crate::db::guild_data::CaseId,
    pub(crate) enrollment: db::GuildEnrollment,
}

#[derive(Clone)]
struct PendingDiscordAudit {
    action: crate::db::guild_data::CaseAction,
    guild: u64,
    subject: u64,
    entry_id: i64,
}

#[derive(Clone, Copy)]
pub(crate) enum PendingAuditOrigin {
    Audit(u128),
    Application(u128),
}

/// Application and audit halves matched in-memory but not yet durably linked.
#[derive(Clone)]
pub(crate) struct PendingAuditReady {
    pub(crate) link: PendingAuditLink,
    pub(crate) entry_id: i64,
    pub(crate) origin: PendingAuditOrigin,
}

/// A matched pair quarantined from live matching until it links or expires.
struct DeferredAuditLink {
    ready: PendingAuditReady,
    expires: Instant,
}

#[derive(Default)]
struct PendingAuditLinks {
    next_token: u128,
    applications: HashMap<u128, (PendingAuditLink, Instant)>,
    audits: HashMap<u128, (PendingDiscordAudit, Instant)>,
    deferred_links: Vec<DeferredAuditLink>,
}

impl PendingAuditLinks {
    fn prune(&mut self, now: Instant) {
        self.applications.retain(|_, (_, expires)| *expires > now);
        self.audits.retain(|_, (_, expires)| *expires > now);
        self.deferred_links
            .retain(|deferred| deferred.expires > now);
    }

    fn defer_link(&mut self, ready: PendingAuditReady) {
        let now = Instant::now();
        self.prune(now);
        self.finalize_link(ready.origin);
        if self.deferred_links.iter().any(|deferred| {
            deferred.ready.entry_id == ready.entry_id
                && deferred.ready.link.case_id == ready.link.case_id
        }) {
            return;
        }
        if self.deferred_links.len() >= MAX_GATEWAY_CASE_SUPPRESSIONS
            && let Some(oldest) = self
                .deferred_links
                .iter()
                .enumerate()
                .min_by_key(|(_, deferred)| deferred.expires)
                .map(|(index, _)| index)
        {
            self.deferred_links.remove(oldest);
        }
        self.deferred_links.push(DeferredAuditLink {
            ready,
            expires: now + GATEWAY_CASE_SUPPRESSION_TTL,
        });
    }

    fn clear_deferred_link(&mut self, case_id: &crate::db::guild_data::CaseId, entry_id: i64) {
        self.deferred_links.retain(|deferred| {
            deferred.ready.entry_id != entry_id || deferred.ready.link.case_id != *case_id
        });
    }

    fn deferred_links_for_guild(&mut self, guild: Option<u64>) -> Vec<PendingAuditReady> {
        let now = Instant::now();
        self.prune(now);
        self.deferred_links
            .iter()
            .filter(|deferred| guild.is_none_or(|g| deferred.ready.link.guild == g))
            .map(|deferred| deferred.ready.clone())
            .collect()
    }

    fn cap<T>(entries: &mut HashMap<u128, (T, Instant)>) {
        if entries.len() >= MAX_GATEWAY_CASE_SUPPRESSIONS
            && let Some(oldest) = entries
                .iter()
                .min_by_key(|(_, (_, expires))| *expires)
                .map(|(key, _)| *key)
        {
            entries.remove(&oldest);
        }
    }

    fn find_matching<T: Clone>(
        entries: &HashMap<u128, (T, Instant)>,
        matches: impl Fn(&T) -> bool,
    ) -> Option<(u128, T)> {
        let token = entries
            .iter()
            .filter(|(_, (value, _))| matches(value))
            .min_by_key(|(_, (_, expires))| *expires)
            .map(|(token, _)| *token)?;
        entries.get(&token).map(|(value, _)| (token, value.clone()))
    }

    fn finalize_link(&mut self, origin: PendingAuditOrigin) {
        self.prune(Instant::now());
        match origin {
            PendingAuditOrigin::Audit(token) => {
                self.audits.remove(&token);
            }
            PendingAuditOrigin::Application(token) => {
                self.applications.remove(&token);
            }
        }
    }

    fn remember_application(&mut self, link: PendingAuditLink) -> Option<PendingAuditReady> {
        let now = Instant::now();
        self.prune(now);
        if let Some((audit_token, audit)) = Self::find_matching(&self.audits, |audit| {
            audit.action == link.action
                && audit.guild == link.guild
                && audit.subject == link.subject
        }) {
            self.audits.remove(&audit_token);
            return Some(PendingAuditReady {
                link,
                entry_id: audit.entry_id,
                origin: PendingAuditOrigin::Audit(audit_token),
            });
        }
        Self::cap(&mut self.applications);
        self.next_token += 1;
        self.applications
            .insert(self.next_token, (link, now + GATEWAY_CASE_SUPPRESSION_TTL));
        None
    }

    fn remember_audit(
        &mut self,
        action: crate::db::guild_data::CaseAction,
        guild: u64,
        subject: u64,
        entry_id: i64,
    ) -> Option<PendingAuditReady> {
        let now = Instant::now();
        self.prune(now);
        if let Some((application_token, link)) = Self::find_matching(&self.applications, |link| {
            link.action == action && link.guild == guild && link.subject == subject
        }) {
            self.applications.remove(&application_token);
            return Some(PendingAuditReady {
                link,
                entry_id,
                origin: PendingAuditOrigin::Application(application_token),
            });
        }
        Self::cap(&mut self.audits);
        self.next_token += 1;
        self.audits.insert(
            self.next_token,
            (
                PendingDiscordAudit {
                    action,
                    guild,
                    subject,
                    entry_id,
                },
                now + GATEWAY_CASE_SUPPRESSION_TTL,
            ),
        );
        None
    }
}

/// Plan for one poll tick of slash re-sync work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlashResyncPlan {
    /// Serenity guild cache is still empty (pre-READY); do not invalidate.
    Defer,
    /// Attempt `set_commands` for these guild ids. `invalidate` is true on the
    /// first non-empty attempt for this target (skip if `config_version` already
    /// cleared the cache this tick).
    Sync { guilds: Vec<u64>, invalidate: bool },
}

type ControlActorLookup = dyn Fn(i64, &db::ControlOp) -> Option<db::CachedGuildActor> + Send + Sync;

pub(crate) enum ControlMemberFetch {
    Found(Box<serenity::model::guild::Member>),
    Absent,
    Unavailable,
}

type MemberLookup =
    dyn Fn(u64, u64) -> Pin<Box<dyn Future<Output = ControlMemberFetch> + Send>> + Send + Sync;

/// Per-`(guild, user, command)` command cooldown admissions.
///
/// Each entry records the admission timestamp and the longest cooldown interval
/// enforced for that active admission. Periodic pruning removes entries once
/// their stored cooldown window has elapsed so expired admissions do not
/// accumulate in RAM: lowering a cooldown applies immediately on the next
/// admission check, while raising a cooldown applies to still-active (unpruned)
/// admissions — extending the stored prune window when a check returns
/// `CoolingDown` under the longer interval — and to all subsequent admissions
/// (already-expired pruned admissions are not retroactively re-blocked).
pub struct CommandCooldowns {
    admitted: DashMap<(u64, u64, String), (Instant, Duration)>,
}

impl Default for CommandCooldowns {
    fn default() -> Self {
        Self {
            admitted: DashMap::with_shard_amount(8),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CommandAdmission {
    Allowed,
    CoolingDown,
}

impl CommandCooldowns {
    pub(crate) fn admit(
        &self,
        key: (u64, u64, String),
        now: Instant,
        interval: Duration,
    ) -> CommandAdmission {
        match self.admitted.entry(key) {
            dashmap::mapref::entry::Entry::Occupied(mut entry) => {
                let (admitted_at, stored_interval) = entry.get_mut();
                if now.saturating_duration_since(*admitted_at) < interval {
                    if interval > *stored_interval {
                        *stored_interval = interval;
                    }
                    return CommandAdmission::CoolingDown;
                }
                // Admission precedes execution; command failure does not release it.
                *admitted_at = now;
                *stored_interval = interval;
                CommandAdmission::Allowed
            }
            dashmap::mapref::entry::Entry::Vacant(entry) => {
                // Admission precedes execution; command failure does not release it.
                entry.insert((now, interval));
                CommandAdmission::Allowed
            }
        }
    }

    pub fn prune(&self) {
        self.prune_at(Instant::now());
    }

    pub(crate) fn prune_at(&self, now: Instant) {
        self.admitted.retain(|_, (admitted_at, interval)| {
            now.saturating_duration_since(*admitted_at) < *interval
        });
        if self.admitted.capacity() > self.admitted.len().saturating_mul(4).max(64) {
            self.admitted.shrink_to_fit();
        }
    }
}

enum GuildActorCache {
    Known(db::CachedGuildActor),
    MemberMissing,
    GuildMissing,
}

#[derive(Default)]
pub(crate) struct RateLimitWaits {
    logged_at: hashlink::LinkedHashMap<String, Instant, std::collections::hash_map::RandomState>,
}

impl RateLimitWaits {
    fn prune(&mut self, now: Instant) {
        while self
            .logged_at
            .front()
            .is_some_and(|(_, at)| now.saturating_duration_since(*at) >= Duration::from_secs(60))
        {
            self.logged_at.pop_front();
        }
    }

    pub(crate) fn admit(&mut self, key: String, now: Instant) -> bool {
        self.prune(now);
        if self.logged_at.contains_key(&key) {
            return false;
        }
        // Normally append. A wait stamped before it acquired the lock belongs
        // before any later timestamps so the front always expires first.
        let mut cursor = self.logged_at.cursor_back_mut();
        while cursor.current().is_some_and(|(_, at)| *at > now) {
            cursor.move_prev();
        }
        cursor.insert_after(key, now);
        true
    }

    #[cfg(test)]
    pub(crate) fn keys(&self) -> impl Iterator<Item = &String> {
        self.logged_at.keys()
    }
}

/// Discord runtime state has no dashboard OAuth client.
/// ```compile_fail
/// fn dashboard(state: &jmodguard_bot::state::BotState) {
///     let _ = &state.oauth;
/// }
/// ```
pub struct BotState {
    pub db: Db,
    /// Pure reads. Rule writes stay on [`Self::db`].
    pub reads: Db,
    pub activation: Arc<crate::activation::Activation>,
    pub tenant: crate::tenant::TenantRuntime,
    pub cfg: Arc<BotProcessConfig>,
    pub configs: ConfigCache,
    pub automod: AutomodEngine,
    pub image_spam: crate::image_spam::Detector,
    pub(crate) recent_messages: crate::recent_messages::RecentMessages,
    pub text_spam: crate::text_spam::Detector,
    pub spam_gate: crate::spam_actions::Gate,
    pub log_snippets: crate::logging::SnippetCache,
    pub snapshots: crate::snapshot_capture::SnapshotIngress,
    pub edit_reports: crate::logging::EditReportDedup,
    pub member_joins: crate::logging::MemberJoinContext,
    pub rejoin_note_deliveries: crate::logging::RejoinNoteDeliveries,
    pub member_audits: crate::logging::MemberAuditClaims,
    pub cooldowns: CommandCooldowns,
    pub log_delivery_slots: std::sync::Arc<tokio::sync::Semaphore>,
    pub(crate) log_delivery_waiters: std::sync::Arc<tokio::sync::Semaphore>,
    pub log_delivery_failures: AtomicU64,
    pub start: Instant,
    pub slash_synced: AtomicBool,
    /// Owner-directory adder backfill: Ready and each startup enrollment request it.
    pub(crate) directory_backfill: crate::guild_directory::Backfill,
    startup_notice_task: tokio::sync::Mutex<StartupNoticeTask>,
    /// Last observed durable `config_version` from the DB.
    /// Primed at construction from the live DB so the first poll has no
    /// "unobserved" window where a warm cache can miss a cross-process bump.
    pub last_config_version: AtomicU64,
    last_config_revision: parking_lot::Mutex<String>,
    /// Last observed durable `slash_registry_version` (commands table changes).
    /// Bot re-syncs Discord slash commands only when this advances — not on
    /// every generic `config_version` bump (rules/templates/settings/…).
    pub last_slash_registry_version: AtomicU64,
    last_slash_registry_revision: parking_lot::Mutex<String>,
    force_slash_registry_retry: AtomicBool,
    /// Serializes replica observation plus any primary confirmation. Config
    /// and slash pollers run independently, but an older primary snapshot must
    /// never reconcile after and overwrite a newer one.
    version_reconcile_lock: tokio::sync::Mutex<()>,
    /// Per-target retry state for slash re-sync (see [`SlashSyncProgress`]).
    slash_sync_progress: Mutex<Option<SlashSyncProgress>>,
    slash_unauthorized: AtomicBool,
    slash_retries: Mutex<HashMap<u64, SlashRetry>>,
    /// Last successful Discord payload per guild. Hold this lock across the
    /// versioned read and PUT so startup, join and poll cannot register out of order.
    pub(crate) slash_registrations: tokio::sync::Mutex<SlashRegistrations>,
    gateway_case_suppressions: Mutex<GatewayCaseSuppressions>,
    pub(crate) cleanup_incidents: crate::logging::CleanupIncidents,
    pub(crate) automod_delete_marks: crate::automod_delete_marks::AutomodDeleteMarkAccess,
    gateway_manual_ban_audit_entries: Mutex<GatewayManualBanAuditQueue>,
    gateway_ban_flights: [Arc<Mutex<GatewayBanFlight>>; 256],
    pending_audit_links: Mutex<PendingAuditLinks>,
    pending_member_gaps: Mutex<PendingMemberGaps>,
    /// Increments on each Gateway READY. Resume does not change it.
    pub(crate) gateway_ready_generation: AtomicU64,
    /// Gateway membership/ready and config-version changes. The member-sync
    /// loop drops its enrollment, placement, and fence cache when this moves.
    pub(crate) member_scope_epoch: AtomicU64,
    /// Wakes the member-sync loop before its saved attempt, without dropping
    /// that cache. Dashboard sync controls use this.
    pub(crate) member_sync_wake: tokio::sync::Notify,
    pub(crate) member_sync_rate_limit_until_ms: AtomicI64,
    pub(crate) member_sync_rate_limit_epoch: AtomicU64,
    pub(crate) member_sync_rate_limit_persisted_epoch: AtomicU64,
    #[cfg(test)]
    pub(crate) member_sync_pacing_persisted: tokio::sync::Notify,
    member_sync_rate_limit_persist_notify: tokio::sync::Notify,
    pub(crate) member_sync_rate_limit_persist_running: AtomicBool,
    pub(crate) member_sync_bot_id: AtomicI64,
    pub(crate) rate_limit_waits: Mutex<RateLimitWaits>,
    ban_observations: Mutex<HashMap<(u64, u64), usize>>,
    /// Timed-ban expiry: per-guild retry time after a failed membership check.
    pub(crate) expiry_check_retries: crate::action_worker::ExpiryCheckRetries,
    /// Shards that have already delivered READY in this process.
    ready_shards: Mutex<ShardSessions>,
    /// Test seam. Production reads [`Self::discord_cache`] instead.
    control_actor_lookup: Mutex<Option<Arc<ControlActorLookup>>>,
    member_lookup: Mutex<Option<Arc<MemberLookup>>>,
    // The writer listener starts before the Discord client is initialized.
    control_discord_http: Mutex<Option<Arc<serenity::http::Http>>>,
    discord_cache: Mutex<Option<Arc<serenity::cache::Cache>>>,
    pub(crate) remembered_discord_targets: crate::discord::RememberedDiscordTargets,
    /// Gateway access changes queued for the WebUI (#653).
    pub access_marks: crate::access_marks::AccessMarks,
    #[cfg(test)]
    gateway_ban_path_phases: Mutex<Vec<&'static str>>,
    #[cfg(test)]
    gateway_ban_wall_clock: (i64, tokio::time::Instant),
    #[cfg(test)]
    member_sync_rate_limit_persist_exit_hook: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

impl BotState {
    pub fn prune_recent_messages(&self) {
        self.recent_messages.prune();
    }

    /// Reclaims expired entries and oversized allocations across process-local
    /// caches that otherwise prune only lazily on their next event.
    pub fn prune_ephemeral_caches(&self) {
        let now = Instant::now();
        {
            let mut suppressions = self.gateway_case_suppressions.lock();
            suppressions.prune(now);
            if suppressions.entries.capacity()
                > suppressions.entries.len().saturating_mul(4).max(64)
            {
                suppressions.entries.shrink_to_fit();
            }
            if suppressions.recent_ban_echo.capacity()
                > suppressions.recent_ban_echo.len().saturating_mul(4).max(64)
            {
                suppressions.recent_ban_echo.shrink_to_fit();
            }
        }
        {
            let mut queue = self.gateway_manual_ban_audit_entries.lock();
            queue.prune(tokio::time::Instant::now());
            if queue.entries.capacity() > queue.entries.len().saturating_mul(4).max(64) {
                queue.entries.shrink_to_fit();
            }
        }
        {
            let mut links = self.pending_audit_links.lock();
            links.prune(now);
            if links.applications.capacity() > links.applications.len().saturating_mul(4).max(64) {
                links.applications.shrink_to_fit();
            }
            if links.audits.capacity() > links.audits.len().saturating_mul(4).max(64) {
                links.audits.shrink_to_fit();
            }
            if links.deferred_links.capacity()
                > links.deferred_links.len().saturating_mul(4).max(64)
            {
                links.deferred_links.shrink_to_fit();
            }
        }
        {
            let mut waits = self.rate_limit_waits.lock();
            waits.prune(now);
            if waits.logged_at.capacity() > waits.logged_at.len().saturating_mul(4).max(64) {
                waits.logged_at.shrink_to_fit();
            }
        }
        self.spam_gate.prune_now();
        self.edit_reports.prune();
        self.member_audits.prune();
        self.log_snippets.prune();
        self.member_joins.prune();
        self.automod_delete_marks.prune_now();
        self.remembered_discord_targets.prune_now();
    }

    pub fn new(cfg: BotProcessConfig, db: Db) -> Result<Arc<Self>> {
        Self::new_with_start_clock(cfg, db, || chrono::Utc::now().timestamp_millis())
    }

    fn new_with_start_clock(
        cfg: BotProcessConfig,
        db: Db,
        now_ms: fn() -> i64,
    ) -> Result<Arc<Self>> {
        anyhow::ensure!(
            cfg.log.discord_concurrency > 0
                && cfg.log.discord_concurrency <= tokio::sync::Semaphore::MAX_PERMITS,
            "log.discord_concurrency must be positive and within the runtime semaphore limit"
        );
        anyhow::ensure!(
            cfg.log.discord_timeout_secs > 0
                && Instant::now()
                    .checked_add(Duration::from_secs(cfg.log.discord_timeout_secs))
                    .is_some(),
            "log.discord_timeout_secs must be positive"
        );
        let image_spam = crate::image_spam::Detector::new(cfg.image_spam.clone())?;
        let tenant =
            crate::tenant::TenantRuntime::open(&db, &cfg.db, &cfg.guild_stores, &cfg.evidence)?;
        let log_delivery_slots =
            std::sync::Arc::new(tokio::sync::Semaphore::new(cfg.log.discord_concurrency));
        // Prime from DB at construction — never leave an "unobserved" sentinel.
        // Cache population is independent of the poll task; skipping the first
        // poll invalidate (old u64::MAX heuristic) let a warm cache miss writes
        // that landed before the first successful poll.
        let primed = db::get_primary_versions_sync(&db)
            .context("failed to read primary version baselines while building BotState")?;
        db.require_config_version(primed.config);
        let mut read_opts = cfg.db_open_options();
        if !db.is_remote() {
            read_opts.path = db.path().to_path_buf();
            read_opts.url.clear();
            read_opts.token.clear();
        }
        read_opts.read_only = true;
        read_opts.migrate = false;
        // Pure bot reads serve only a few rare queries; keep the pool minimal.
        read_opts.pool_size = read_opts.pool_size.min(2);
        let reads = Db::open_with(read_opts).context("failed to open the bot read database")?;
        let started_at_ms = now_ms();
        Ok(Arc::new(Self {
            db,
            reads,
            activation: crate::activation::Activation::new(),
            tenant,
            cfg: Arc::new(cfg),
            configs: ConfigCache::new(primed.config, primed.config_revision.clone()),
            automod: AutomodEngine::new(),
            image_spam,
            recent_messages: Default::default(),
            text_spam: crate::text_spam::Detector::default(),
            spam_gate: crate::spam_actions::Gate::default(),
            log_snippets: crate::logging::SnippetCache::default(),
            snapshots: crate::snapshot_capture::SnapshotIngress::default(),
            edit_reports: crate::logging::EditReportDedup::default(),
            member_joins: crate::logging::MemberJoinContext::default(),
            rejoin_note_deliveries: crate::logging::RejoinNoteDeliveries::default(),
            member_audits: crate::logging::MemberAuditClaims::default(),
            cooldowns: CommandCooldowns::default(),
            log_delivery_slots,
            log_delivery_waiters: std::sync::Arc::new(tokio::sync::Semaphore::new(128)),
            log_delivery_failures: AtomicU64::new(0),
            start: Instant::now(),
            slash_synced: AtomicBool::new(false),
            directory_backfill: Default::default(),
            startup_notice_task: tokio::sync::Mutex::new(StartupNoticeTask::default()),
            last_config_version: AtomicU64::new(primed.config),
            last_config_revision: parking_lot::Mutex::new(primed.config_revision),
            last_slash_registry_version: AtomicU64::new(primed.slash),
            last_slash_registry_revision: parking_lot::Mutex::new(primed.slash_revision),
            force_slash_registry_retry: AtomicBool::new(false),
            version_reconcile_lock: tokio::sync::Mutex::new(()),
            slash_sync_progress: Mutex::new(None),
            slash_unauthorized: AtomicBool::new(false),
            slash_retries: Mutex::new(HashMap::new()),
            slash_registrations: tokio::sync::Mutex::new(SlashRegistrations::default()),
            gateway_case_suppressions: Mutex::new(GatewayCaseSuppressions::default()),
            cleanup_incidents: Default::default(),
            automod_delete_marks: crate::automod_delete_marks::AutomodDeleteMarkAccess {
                inner: Mutex::new(crate::automod_delete_marks::AutomodDeleteMarks::default()),
            },
            gateway_manual_ban_audit_entries: Mutex::new(GatewayManualBanAuditQueue::default()),
            gateway_ban_flights: {
                // A restart lost earlier in-flight observations. New rows must
                // not claim audit actions from before this process started.
                std::array::from_fn(|_| {
                    Arc::new(Mutex::new(GatewayBanFlight {
                        started_at_ms,
                        subjects: HashMap::new(),
                    }))
                })
            },
            pending_audit_links: Mutex::new(PendingAuditLinks::default()),
            pending_member_gaps: Mutex::new(PendingMemberGaps::default()),
            gateway_ready_generation: AtomicU64::new(0),
            member_scope_epoch: AtomicU64::new(0),
            member_sync_wake: tokio::sync::Notify::new(),
            member_sync_rate_limit_until_ms: AtomicI64::new(0),
            member_sync_rate_limit_epoch: AtomicU64::new(0),
            member_sync_rate_limit_persisted_epoch: AtomicU64::new(0),
            #[cfg(test)]
            member_sync_pacing_persisted: tokio::sync::Notify::new(),
            member_sync_rate_limit_persist_notify: tokio::sync::Notify::new(),
            member_sync_rate_limit_persist_running: AtomicBool::new(false),
            member_sync_bot_id: AtomicI64::new(0),
            rate_limit_waits: Default::default(),
            ban_observations: Mutex::new(HashMap::new()),
            expiry_check_retries: Default::default(),
            ready_shards: Mutex::new(ShardSessions::default()),
            control_actor_lookup: Mutex::new(None),
            member_lookup: Mutex::new(None),
            control_discord_http: Mutex::new(None),
            discord_cache: Mutex::new(None),
            remembered_discord_targets: crate::discord::RememberedDiscordTargets::default(),
            access_marks: Default::default(),
            #[cfg(test)]
            gateway_ban_path_phases: Mutex::new(Vec::new()),
            #[cfg(test)]
            gateway_ban_wall_clock: (started_at_ms, tokio::time::Instant::now()),
            #[cfg(test)]
            member_sync_rate_limit_persist_exit_hook: Mutex::new(None),
        }))
    }

    #[cfg(test)]
    pub(crate) fn set_member_sync_rate_limit_persist_exit_hook(
        &self,
        hook: Option<Arc<dyn Fn() + Send + Sync>>,
    ) {
        *self.member_sync_rate_limit_persist_exit_hook.lock() = hook;
    }

    pub(crate) fn arm_member_sync_rate_limit(&self, deadline: i64) {
        let previous = self
            .member_sync_rate_limit_until_ms
            .fetch_max(deadline, Ordering::Relaxed);
        if deadline > previous {
            self.member_sync_rate_limit_epoch
                .fetch_add(1, Ordering::Release);
        }
    }

    pub(crate) async fn persist_pending_member_sync_rate_limit(&self) {
        self.persist_pending_member_sync_rate_limit_inner(true)
            .await;
    }

    pub(crate) async fn persist_pending_member_sync_rate_limit_quiet(&self) {
        self.persist_pending_member_sync_rate_limit_inner(false)
            .await;
    }

    async fn persist_pending_member_sync_rate_limit_inner(&self, warn_on_failure: bool) {
        let bot_id = self.member_sync_bot_id.load(Ordering::Relaxed);
        if bot_id <= 0 {
            return;
        }
        let epoch = self.member_sync_rate_limit_epoch.load(Ordering::Acquire);
        if epoch
            == self
                .member_sync_rate_limit_persisted_epoch
                .load(Ordering::Acquire)
        {
            return;
        }
        let stored = self.member_sync_rate_limit_until_ms.load(Ordering::Relaxed);
        if stored <= 0 {
            return;
        }
        match crate::db::extend_member_sync_request_after(&self.db, bot_id, stored).await {
            Ok(()) => {
                self.member_sync_rate_limit_persisted_epoch
                    .fetch_max(epoch, Ordering::Release);
                #[cfg(test)]
                self.member_sync_pacing_persisted.notify_one();
            }
            Err(error) => {
                if warn_on_failure {
                    tracing::warn!("failed to persist Discord retry deadline: {error:#}");
                }
            }
        }
    }

    fn member_sync_rate_limit_should_keep_persisting(&self) -> bool {
        let epoch = self.member_sync_rate_limit_epoch.load(Ordering::Acquire);
        if epoch
            == self
                .member_sync_rate_limit_persisted_epoch
                .load(Ordering::Acquire)
        {
            return false;
        }
        if self.member_sync_bot_id.load(Ordering::Relaxed) <= 0 {
            return false;
        }
        let stored = self.member_sync_rate_limit_until_ms.load(Ordering::Relaxed);
        let now_ms = chrono::Utc::now().timestamp_millis();
        stored > now_ms
    }

    fn member_sync_rate_limit_persist_exit(&self) -> bool {
        if self.member_sync_rate_limit_should_keep_persisting() {
            return false;
        }
        #[cfg(test)]
        if let Some(hook) = self.member_sync_rate_limit_persist_exit_hook.lock().clone() {
            hook();
        }
        self.member_sync_rate_limit_persist_running
            .swap(false, Ordering::AcqRel);
        !self.member_sync_rate_limit_should_keep_persisting()
            || self
                .member_sync_rate_limit_persist_running
                .swap(true, Ordering::AcqRel)
    }

    async fn member_sync_rate_limit_persist_loop(self: Arc<Self>) {
        let mut backoff = Duration::from_millis(25);
        const MAX_BACKOFF: Duration = Duration::from_millis(300);
        let mut warned_epoch = 0_u64;
        loop {
            let epoch = self.member_sync_rate_limit_epoch.load(Ordering::Acquire);
            if epoch
                == self
                    .member_sync_rate_limit_persisted_epoch
                    .load(Ordering::Acquire)
            {
                if self.member_sync_rate_limit_persist_exit() {
                    return;
                }
                continue;
            }
            if self.member_sync_bot_id.load(Ordering::Relaxed) <= 0 {
                if self.member_sync_rate_limit_persist_exit() {
                    return;
                }
                continue;
            }
            let warn = epoch != warned_epoch;
            if warn {
                warned_epoch = epoch;
                self.persist_pending_member_sync_rate_limit().await;
            } else {
                self.persist_pending_member_sync_rate_limit_quiet().await;
            }
            if epoch
                == self
                    .member_sync_rate_limit_persisted_epoch
                    .load(Ordering::Acquire)
            {
                backoff = Duration::from_millis(25);
                if self.member_sync_rate_limit_persist_exit() {
                    return;
                }
                continue;
            }
            let stored = self.member_sync_rate_limit_until_ms.load(Ordering::Relaxed);
            let now_ms = chrono::Utc::now().timestamp_millis();
            if stored <= now_ms {
                // A failed write with deadline <= now leaves epoch > persisted_epoch
                // until the next observe or publish_member_sync_bot_id.
                if self.member_sync_rate_limit_persist_exit() {
                    return;
                }
                continue;
            }
            backoff = backoff.min(MAX_BACKOFF);
            tokio::select! {
                _ = tokio::time::sleep(backoff) => {}
                _ = self.member_sync_rate_limit_persist_notify.notified() => {}
            }
            backoff = (backoff * 2).min(MAX_BACKOFF);
        }
    }

    pub(crate) fn ensure_member_sync_rate_limit_persist_task(self: &Arc<Self>) {
        self.member_sync_rate_limit_persist_notify.notify_one();
        if !self
            .member_sync_rate_limit_persist_running
            .swap(true, Ordering::AcqRel)
        {
            let app = Arc::clone(self);
            tokio::spawn(async move {
                app.member_sync_rate_limit_persist_loop().await;
            });
        }
    }

    pub(crate) async fn publish_member_sync_bot_id(&self, bot_id: i64) {
        if bot_id <= 0 {
            return;
        }
        self.member_sync_bot_id.store(bot_id, Ordering::Relaxed);
        self.persist_pending_member_sync_rate_limit().await;
    }

    pub fn install_discord_cache(&self, cache: Arc<serenity::cache::Cache>) {
        *self.discord_cache.lock() = Some(cache);
    }

    /// Process probes and tests supply a cache view without a live Discord gateway.
    pub fn install_control_actor_lookup(
        &self,
        lookup: impl Fn(i64, &db::ControlOp) -> Option<db::CachedGuildActor> + Send + Sync + 'static,
    ) {
        *self.control_actor_lookup.lock() = Some(Arc::new(lookup));
    }

    pub(crate) fn install_member_lookup<F, Fut>(&self, lookup: F)
    where
        F: Fn(u64, u64) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ControlMemberFetch> + Send + 'static,
    {
        *self.member_lookup.lock() = Some(Arc::new(move |guild_id, user_id| {
            Box::pin(lookup(guild_id, user_id))
        }));
    }

    pub fn install_http_member_lookup(&self, http: Arc<serenity::http::Http>) {
        *self.control_discord_http.lock() = Some(Arc::clone(&http));
        self.install_member_lookup(move |guild_id, user_id| {
            let http = Arc::clone(&http);
            async move {
                match http
                    .get_member(
                        serenity::model::id::GuildId::new(guild_id),
                        serenity::model::id::UserId::new(user_id),
                    )
                    .await
                {
                    Ok(member) => ControlMemberFetch::Found(Box::new(member)),
                    Err(error) if member_lookup_absent(&error) => ControlMemberFetch::Absent,
                    Err(_) => ControlMemberFetch::Unavailable,
                }
            }
        });
    }

    pub(crate) fn control_discord_http(&self) -> Option<Arc<serenity::http::Http>> {
        self.control_discord_http.lock().clone()
    }

    pub async fn authorize_control_actor(
        &self,
        op: &db::ControlOp,
        actor_user_id: i64,
    ) -> Result<(), &'static str> {
        if u64::try_from(actor_user_id) != Ok(self.cfg.bot.owner_id) || actor_user_id <= 0 {
            let guilds = match op {
                db::ControlOp::FinishServerEnrollment { .. } => Vec::new(),
                db::ControlOp::EnqueueBotAction { enrollment, .. }
                | db::ControlOp::CancelBotAction { enrollment, .. } => vec![enrollment.guild_id],
                _ => db::control_actor_needs(op)
                    .into_iter()
                    .filter_map(|need| match need {
                        db::ControlActorNeed::ManageGuild(guild)
                        | db::ControlActorNeed::GuildAdmin(guild)
                        | db::ControlActorNeed::Moderator(guild)
                        | db::ControlActorNeed::BanMembers(guild) => Some(guild),
                        _ => None,
                    })
                    .collect(),
            };
            if !guilds.is_empty() {
                let (_, blocked) =
                    db::dashboard_server_admin_access(&self.db, actor_user_id, guilds)
                        .await
                        .map_err(|_| "server enrollment cannot be verified")?;
                if !blocked.is_empty() {
                    return Err("actor is not allowed to use this enrollment");
                }
            }
        }
        let decision = self.authorize_control_permissions(op, actor_user_id).await;
        if decision.is_err()
            && let Some(scope) = db::settings_role_scope(op)
            && self
                .holds_access_role(scope, actor_user_id, db::guild_data::AccessLevel::Settings)
                .await
        {
            return Ok(());
        }
        if decision.is_err()
            && let Some(scope) = db::moderator_role_scope(op)
            && self
                .holds_access_role(scope, actor_user_id, db::guild_data::AccessLevel::Moderator)
                .await
        {
            return Ok(());
        }
        decision
    }

    /// An edit from a Web UI access role mapped to `level` or higher. Uses this
    /// process's Discord member data, never the API's claim.
    async fn holds_access_role(
        &self,
        scope: &db::ScopeWire,
        actor_user_id: i64,
        level: db::guild_data::AccessLevel,
    ) -> bool {
        let (Ok(guild_id), Ok(actor)) =
            (u64::try_from(scope.guild_id), u64::try_from(actor_user_id))
        else {
            return false;
        };
        if guild_id == 0 || actor == 0 {
            return false;
        }
        let Some(roles) = self.control_member_roles(guild_id, actor).await else {
            return false;
        };
        if roles.is_empty() {
            return false;
        }
        match db::access_roles_at_least(&self.tenant, scope, level).await {
            Ok(mapped) => roles.iter().any(|role| mapped.contains(role)),
            Err(error) => {
                tracing::warn!(guild_id, "access roles unavailable: {error:#}");
                false
            }
        }
    }

    async fn control_member_roles(&self, guild_id: u64, actor: u64) -> Option<Vec<i64>> {
        let cached = self.discord_cache.lock().clone().and_then(|cache| {
            let guild = cache.guild(serenity::model::id::GuildId::new(guild_id))?;
            let member = guild
                .members
                .get(&serenity::model::id::UserId::new(actor))?;
            Some(member_role_ids(member))
        });
        if cached.is_some() {
            return cached;
        }
        let lookup = self.member_lookup.lock().clone()?;
        match tokio::time::timeout(Duration::from_secs(2), lookup(guild_id, actor)).await {
            Ok(ControlMemberFetch::Found(member)) => Some(member_role_ids(&member)),
            _ => None,
        }
    }

    async fn authorize_control_permissions(
        &self,
        op: &db::ControlOp,
        actor_user_id: i64,
    ) -> Result<(), &'static str> {
        let uses_cached_lookup = self.control_actor_lookup.lock().is_some();
        let cached = if uses_cached_lookup {
            self.cached_control_actor(actor_user_id, op)
        } else {
            None
        };
        for need in db::control_actor_needs(op) {
            if uses_cached_lookup && need != db::ControlActorNeed::EnrollmentApprover {
                db::decide_control_actor(need, actor_user_id, self.cfg.bot.owner_id, cached)?;
            } else {
                self.authorize_control_need(need, actor_user_id).await?;
            }
        }
        Ok(())
    }

    async fn authorize_control_need(
        &self,
        need: db::ControlActorNeed,
        actor_user_id: i64,
    ) -> Result<(), &'static str> {
        let guild_id = match need {
            db::ControlActorNeed::EnrollmentApprover => {
                let owner = db::decide_control_actor(
                    db::ControlActorNeed::Owner,
                    actor_user_id,
                    self.cfg.bot.owner_id,
                    None,
                );
                if owner.is_ok()
                    || db::has_system_admin_grant(&self.db, actor_user_id)
                        .await
                        .map_err(|_| "enrollment approval authority cannot be verified")?
                {
                    return Ok(());
                }
                return Err("enrollment approval authority is required");
            }
            db::ControlActorNeed::Process
            | db::ControlActorNeed::Owner
            | db::ControlActorNeed::Identity(_) => {
                return db::decide_control_actor(need, actor_user_id, self.cfg.bot.owner_id, None);
            }
            db::ControlActorNeed::ManageGuild(id)
            | db::ControlActorNeed::GuildAdmin(id)
            | db::ControlActorNeed::BanMembers(id)
            | db::ControlActorNeed::Moderator(id) => id,
        };
        match self.cached_guild_actor(guild_id, actor_user_id) {
            GuildActorCache::Known(cached) => {
                db::decide_control_actor(need, actor_user_id, self.cfg.bot.owner_id, Some(cached))
            }
            GuildActorCache::GuildMissing => Err("actor permission could not be confirmed"),
            GuildActorCache::MemberMissing => {
                self.lookup_guild_actor(need, guild_id, actor_user_id).await
            }
        }
    }

    fn cached_guild_actor(&self, guild_id: i64, actor_user_id: i64) -> GuildActorCache {
        if guild_id <= 0 || actor_user_id <= 0 {
            return GuildActorCache::MemberMissing;
        }
        let Some(cache) = self.discord_cache.lock().clone() else {
            return GuildActorCache::GuildMissing;
        };
        let Some(guild) = cache.guild(serenity::model::id::GuildId::new(guild_id as u64)) else {
            return GuildActorCache::GuildMissing;
        };
        let owner = i64::try_from(guild.owner_id.get()).unwrap_or(0);
        if owner == actor_user_id {
            return GuildActorCache::Known(db::CachedGuildActor {
                guild_owner_id: owner,
                permissions: 0,
            });
        }
        let Some(member) = guild
            .members
            .get(&serenity::model::id::UserId::new(actor_user_id as u64))
        else {
            return GuildActorCache::MemberMissing;
        };
        GuildActorCache::Known(db::CachedGuildActor {
            guild_owner_id: owner,
            permissions: permission_bits(guild.member_permissions(member)),
        })
    }

    async fn lookup_guild_actor(
        &self,
        need: db::ControlActorNeed,
        guild_id: i64,
        actor_user_id: i64,
    ) -> Result<(), &'static str> {
        let Some(lookup) = self.member_lookup.lock().clone() else {
            return Err("actor permission could not be confirmed");
        };
        if guild_id <= 0 || actor_user_id <= 0 {
            return Err("actor is not allowed");
        }
        let fetched = tokio::time::timeout(
            Duration::from_secs(2),
            lookup(guild_id as u64, actor_user_id as u64),
        )
        .await;
        match fetched {
            Ok(ControlMemberFetch::Absent) => Err("actor is not allowed"),
            Ok(ControlMemberFetch::Unavailable) | Err(_) => {
                Err("actor permission could not be confirmed")
            }
            Ok(ControlMemberFetch::Found(member)) => {
                let Some(cache) = self.discord_cache.lock().clone() else {
                    return Err("actor permission could not be confirmed");
                };
                let Some(guild) = cache.guild(serenity::model::id::GuildId::new(guild_id as u64))
                else {
                    return Err("actor permission could not be confirmed");
                };
                let owner = i64::try_from(guild.owner_id.get()).unwrap_or(0);
                db::decide_control_actor(
                    need,
                    actor_user_id,
                    self.cfg.bot.owner_id,
                    Some(db::CachedGuildActor {
                        guild_owner_id: owner,
                        permissions: permission_bits(guild.member_permissions(&member)),
                    }),
                )
            }
        }
    }

    fn cached_control_actor(
        &self,
        actor_user_id: i64,
        op: &db::ControlOp,
    ) -> Option<db::CachedGuildActor> {
        if let Some(lookup) = self.control_actor_lookup.lock().clone() {
            return lookup(actor_user_id, op);
        }
        let cache = self.discord_cache.lock().clone()?;
        cached_actor_from_discord(&cache, actor_user_id, op)
    }
}

fn cached_actor_from_discord(
    cache: &serenity::cache::Cache,
    actor_user_id: i64,
    op: &db::ControlOp,
) -> Option<db::CachedGuildActor> {
    let guild_id = match db::control_actor_need(op) {
        db::ControlActorNeed::ManageGuild(id)
        | db::ControlActorNeed::GuildAdmin(id)
        | db::ControlActorNeed::BanMembers(id)
        | db::ControlActorNeed::Moderator(id)
            if id > 0 =>
        {
            id as u64
        }
        _ => return None,
    };
    if actor_user_id <= 0 {
        return None;
    }
    let guild = cache.guild(serenity::model::id::GuildId::new(guild_id))?;
    let owner = i64::try_from(guild.owner_id.get()).unwrap_or(0);
    if owner == actor_user_id {
        return Some(db::CachedGuildActor {
            guild_owner_id: owner,
            permissions: 0,
        });
    }
    let member = guild
        .members
        .get(&serenity::model::id::UserId::new(actor_user_id as u64))?;
    Some(db::CachedGuildActor {
        guild_owner_id: owner,
        permissions: permission_bits(guild.member_permissions(member)),
    })
}

fn member_role_ids(member: &serenity::model::guild::Member) -> Vec<i64> {
    member
        .roles
        .iter()
        .filter_map(|role| i64::try_from(role.get()).ok())
        .collect()
}

fn permission_bits(permissions: serenity::model::permissions::Permissions) -> u64 {
    let mut bits = 0u64;
    if permissions.ban_members() {
        bits |= 1 << 2;
    }
    if permissions.administrator() {
        bits |= 1 << 3;
    }
    if permissions.manage_guild() {
        bits |= 1 << 5;
    }
    // Moderation permissions for deletion requests (`db::MODERATOR_BITS`).
    if permissions.kick_members() {
        bits |= 1 << 1;
    }
    if permissions.manage_messages() {
        bits |= 1 << 13;
    }
    if permissions.moderate_members() {
        bits |= 1 << 40;
    }
    bits
}

fn member_lookup_absent(error: &serenity::Error) -> bool {
    let serenity::Error::Http(http) = error else {
        return false;
    };
    if http.status_code().is_some_and(|code| code.as_u16() == 404) {
        return true;
    }
    match http {
        serenity::http::HttpError::UnsuccessfulRequest(response) => response.error.code == 10007,
        _ => false,
    }
}

impl BotState {
    /// Register Ready work only while this process can still send start notices.
    pub async fn spawn_startup_notice_task(&self, task: impl Future<Output = ()> + Send + 'static) {
        let mut startup = self.startup_notice_task.lock().await;
        if !startup.stopping {
            startup.task = Some(tokio::spawn(task));
        }
    }

    /// Stop any in-flight Ready work before the same process sends stop notices.
    pub async fn stop_startup_notice_task(&self) {
        let task = {
            let mut startup = self.startup_notice_task.lock().await;
            startup.stopping = true;
            startup.task.take()
        };
        if let Some(task) = task {
            task.abort();
            if let Err(error) = task.await
                && !error.is_cancelled()
            {
                tracing::warn!("startup notice task failed: {error}");
            }
        }
    }

    pub(crate) fn suppress_next_gateway_case(
        &self,
        action: GatewayCaseAction,
        guild: u64,
        user: u64,
        operation_id: Option<&str>,
    ) -> GatewayCaseSuppression {
        self.gateway_case_suppressions.lock().insert(
            action,
            guild,
            user,
            operation_id.filter(|id| !id.is_empty()).map(str::to_owned),
        )
    }

    pub(crate) fn release_gateway_case_suppression(&self, token: GatewayCaseSuppression) {
        self.gateway_case_suppressions.lock().release(token);
    }

    pub(crate) fn consume_gateway_case_suppression(
        &self,
        action: GatewayCaseAction,
        guild: u64,
        user: u64,
    ) -> bool {
        self.gateway_case_suppressions
            .lock()
            .remove(action, guild, user)
    }

    pub(crate) fn consume_gateway_ban_echo(&self, guild: u64, user: u64) -> GatewayBanEchoCapture {
        let mut suppressions = self.gateway_case_suppressions.lock();
        let suppress_case = suppressions.remove(GatewayCaseAction::Ban, guild, user);
        let remembered = suppressions.recent_ban_echo.get(&(guild, user));
        let operation_id = remembered.and_then(|entry| entry.operation_id.clone());
        let echo = if suppress_case {
            BanEchoState::First(operation_id)
        } else if remembered.is_some() {
            BanEchoState::Repeated(operation_id)
        } else {
            BanEchoState::Unowned
        };
        GatewayBanEchoCapture {
            echo,
            released: remembered.map(|entry| Arc::clone(&entry.released)),
        }
    }

    /// Operation id saved with a consumed bot ban echo, when one is still remembered.
    #[cfg(test)]
    pub(crate) fn gateway_ban_echo_operation(
        &self,
        guild: u64,
        user: u64,
    ) -> Option<Option<String>> {
        self.gateway_case_suppressions
            .lock()
            .ban_echo_operation(guild, user)
    }

    /// An unban ends the bot echo. A later ban is a new row.
    pub(crate) fn clear_gateway_ban_echo(&self, guild: u64, user: u64) {
        self.gateway_case_suppressions
            .lock()
            .clear_ban_echo(guild, user);
    }

    pub(crate) fn remember_member_gap(
        &self,
        guild_id: u64,
        enrollment_id: Option<String>,
        user_id: Option<i64>,
        reason: &str,
    ) {
        self.pending_member_gaps
            .lock()
            .remember(guild_id, enrollment_id, user_id, reason);
    }

    pub(crate) fn pending_member_gaps(&self, guild_id: u64) -> Vec<PendingMemberGap> {
        self.pending_member_gaps.lock().snapshot(guild_id)
    }

    pub(crate) fn acknowledge_member_gap(&self, gap: &PendingMemberGap) {
        self.pending_member_gaps.lock().acknowledge(gap);
    }

    fn gateway_ban_now_ms(&self) -> i64 {
        #[cfg(test)]
        {
            let elapsed = i64::try_from(self.gateway_ban_wall_clock.1.elapsed().as_millis())
                .unwrap_or(i64::MAX);
            self.gateway_ban_wall_clock.0.saturating_add(elapsed)
        }
        #[cfg(not(test))]
        {
            chrono::Utc::now().timestamp_millis()
        }
    }

    pub(crate) fn gateway_ban_now(&self) -> chrono::DateTime<chrono::Utc> {
        #[cfg(test)]
        {
            chrono::DateTime::from_timestamp_millis(self.gateway_ban_now_ms())
                .unwrap_or_else(chrono::Utc::now)
        }
        #[cfg(not(test))]
        {
            chrono::Utc::now()
        }
    }

    pub(crate) async fn begin_gateway_ban_observation(
        self: &Arc<Self>,
        guild: u64,
        user: u64,
    ) -> GatewayBanObservation {
        let flight = Arc::clone(self.gateway_ban_flight(guild, user));
        let delivery_id = db::guild_data::CaseId::new();
        let observed;
        {
            // Timestamp and registration are one short critical section. SQL
            // never holds this lock, and no eligible arrival can remain hidden
            // while reconciliation decides that its match window has closed.
            let mut state = flight.lock();
            observed = self.gateway_ban_now();
            let subject = state
                .subjects
                .entry((guild, user))
                .or_insert(GatewayBanSubject {
                    active: 0,
                    active_ids: Vec::new(),
                });
            subject.active += 1;
            subject.active_ids.push(db::GatewayBanPeer {
                id: delivery_id.as_str().to_owned(),
                observed_at_ms: observed.timestamp_millis(),
            });
        }
        GatewayBanObservation {
            delivery_id,
            flight,
            guild,
            user,
            observed,
            registration: ObservationRegistration::Registered,
            app: Arc::downgrade(self),
            runtime: tokio::runtime::Handle::current(),
            enrollment: None,
        }
    }

    fn gateway_ban_flight(&self, guild: u64, user: u64) -> &Arc<Mutex<GatewayBanFlight>> {
        &self.gateway_ban_flights
            [gateway_ban_flight_index(guild, user, self.gateway_ban_flights.len())]
    }

    pub(crate) async fn reconcile_gateway_manual_ban_audit_entry(
        &self,
        enrollment: Option<db::GuildEnrollment>,
        guild: u64,
        user: u64,
        entry_id: i64,
    ) -> Result<bool> {
        let flight = Arc::clone(self.gateway_ban_flight(guild, user));
        let enrollment = enrollment.ok_or(db::EnrollmentChanged)?;
        let Some((attribution, valid, expires, retrying)) = self
            .gateway_manual_ban_audit_entries
            .lock()
            .entries
            .get(&(guild, user))
            .and_then(|entries| entries.iter().find(|entry| entry.entry_id == entry_id))
            .map(|entry| {
                (
                    entry.attribution.clone(),
                    Arc::clone(&entry.valid),
                    entry.expires,
                    Arc::clone(&entry.retrying),
                )
            })
        else {
            return Ok(false);
        };
        let audit_at = (entry_id >> 22) + 1_420_070_400_000;
        let mut retry = AuditPass::Initial;
        let mut backoff = Duration::from_secs(1);
        loop {
            if valid.state() == AuditValidityState::Invalidated
                || expires <= tokio::time::Instant::now()
            {
                return Ok(false);
            }
            let blocked = gateway_ban_audit_blocked(&flight.lock(), guild, user);
            // The callback's pre-write pass cannot wait for its own observation.
            // An established error-retry owner stays alive through temporary
            // activity, so another completion cannot lose its only retry.
            if blocked && retry.is_initial() {
                return Ok(false);
            }
            let remaining_ms = audit_at + 5_001 - self.gateway_ban_now_ms();
            if remaining_ms > 0 {
                tokio::time::sleep(
                    Duration::from_millis(remaining_ms as u64)
                        .min(expires.saturating_duration_since(tokio::time::Instant::now())),
                )
                .await;
                continue;
            }
            if !blocked {
                let result = self
                    .db
                    .with_conn({
                        let flight = Arc::clone(&flight);
                        let valid = Arc::clone(&valid);
                        let enrollment = enrollment.clone();
                        let attribution = attribution.clone();
                        #[cfg(test)]
                        let wall_clock = self.gateway_ban_wall_clock;
                        #[cfg(test)]
                        let runtime = tokio::runtime::Handle::current();
                        move |conn| {
                            {
                                let state = flight.lock();
                                #[cfg(test)]
                                let (now, now_ms) = {
                                    let _enter = runtime.enter();
                                    let now = tokio::time::Instant::now();
                                    let elapsed = i64::try_from(
                                        now.saturating_duration_since(wall_clock.1).as_millis(),
                                    )
                                    .unwrap_or(i64::MAX);
                                    (now, wall_clock.0.saturating_add(elapsed))
                                };
                                #[cfg(not(test))]
                                let (now, now_ms) = (
                                    tokio::time::Instant::now(),
                                    chrono::Utc::now().timestamp_millis(),
                                );
                                if valid.state() == AuditValidityState::Invalidated
                                    || expires <= now
                                    || gateway_ban_audit_blocked(&state, guild, user)
                                    || now_ms <= audit_at + 5_000
                                {
                                    return Ok(None);
                                }
                            }
                            // The inclusive match window is closed. SQL serializes
                            // concurrent passes without holding the registration lock.
                            db::reconcile_gateway_manual_ban_audit_entry_conn(
                                conn,
                                &enrollment,
                                guild as i64,
                                user as i64,
                                entry_id,
                                attribution.as_ref(),
                            )
                            .map(Some)
                        }
                    })
                    .await;
                match result {
                    Ok(Some(matched)) => {
                        retrying.unmatched.store(!matched, Ordering::Release);
                        return Ok(matched);
                    }
                    Ok(None) if retry.is_initial() => return Ok(false),
                    Ok(None) => {}
                    Err(error) => {
                        let transient = matches!(
                            db::startup_retry_kind(&error, self.db.is_remote()),
                            Some(
                                db::StartupRetryKind::SqliteLock
                                    | db::StartupRetryKind::InteractiveTransaction
                                    | db::StartupRetryKind::Transport
                            )
                        ) || db::is_database_operation_timeout(&error)
                            || db::is_database_commit_indeterminate(&error);
                        if !transient {
                            return Err(error);
                        }
                        if retry.is_initial() {
                            let Some(owner) = retrying.try_claim() else {
                                return Err(error);
                            };
                            retry = AuditPass::Retrying { _owner: owner };
                        }
                        if !db::is_primary_outage(&error) {
                            tracing::warn!("gateway manual ban audit will retry: {error:#}");
                        }
                    }
                }
            }
            tokio::time::sleep(
                backoff.min(expires.saturating_duration_since(tokio::time::Instant::now())),
            )
            .await;
            backoff = (backoff * 2).min(Duration::from_secs(5));
        }
    }

    /// Retain audit identities until their own persisted ban can be reconciled.
    #[cfg(test)]
    pub(crate) fn queue_gateway_manual_ban_audit_entry(
        &self,
        guild_id: u64,
        user_id: u64,
        entry_id: i64,
    ) {
        self.gateway_manual_ban_audit_entries
            .lock()
            .queue(guild_id, user_id, entry_id);
    }

    pub(crate) fn queue_attributed_gateway_manual_ban_audit_entry(
        &self,
        guild: u64,
        user: u64,
        entry_id: i64,
        attribution: db::GatewayBanAuditAttribution,
    ) {
        self.gateway_manual_ban_audit_entries
            .lock()
            .queue_attributed(guild, user, entry_id, Some(attribution));
    }

    pub(crate) fn pending_gateway_manual_ban_audit_entries(
        &self,
        guild_id: u64,
        user_id: u64,
    ) -> Vec<i64> {
        self.gateway_manual_ban_audit_entries
            .lock()
            .pending(guild_id, user_id, None)
    }

    #[cfg(test)]
    pub(crate) fn clear_gateway_manual_ban_audit_entries(&self, guild_id: u64, user_id: u64) {
        self.gateway_manual_ban_audit_entries
            .lock()
            .clear(guild_id, user_id);
    }

    pub(crate) fn drop_gateway_manual_ban_audit_entry(
        &self,
        guild_id: u64,
        user_id: u64,
        entry_id: i64,
    ) {
        self.gateway_manual_ban_audit_entries
            .lock()
            .drop_entry(guild_id, user_id, entry_id);
    }

    #[cfg(test)]
    pub(crate) fn reset_gateway_ban_path_test_phases(&self) {
        self.gateway_ban_path_phases.lock().clear();
    }

    #[cfg(test)]
    pub(crate) fn record_gateway_ban_path_test_phase(&self, phase: &'static str) {
        self.gateway_ban_path_phases.lock().push(phase);
    }

    #[cfg(test)]
    pub(crate) fn gateway_ban_path_test_phases(&self) -> Vec<&'static str> {
        self.gateway_ban_path_phases.lock().clone()
    }

    pub(crate) fn begin_ban_observation(&self, guild_id: u64, user_id: u64) -> bool {
        let mut observations = self.ban_observations.lock();
        let owners = observations.entry((guild_id, user_id)).or_default();
        let contested = *owners > 0;
        *owners = owners
            .checked_add(1)
            .expect("ban observation owners overflow");
        contested
    }

    /// Reserves a command-ban serialization slot without incrementing when one
    /// is already held (rejected overlapping bans must not leak a marker).
    pub(crate) fn try_begin_command_ban_observation(&self, guild_id: u64, user_id: u64) -> bool {
        let mut observations = self.ban_observations.lock();
        let owners = observations.entry((guild_id, user_id)).or_default();
        if *owners > 0 {
            return false;
        }
        *owners = owners
            .checked_add(1)
            .expect("ban observation owners overflow");
        true
    }

    pub(crate) fn end_ban_observation(&self, guild_id: u64, user_id: u64) {
        let mut observations = self.ban_observations.lock();
        if let std::collections::hash_map::Entry::Occupied(mut entry) =
            observations.entry((guild_id, user_id))
        {
            if *entry.get() == 1 {
                entry.remove();
            } else {
                *entry.get_mut() -= 1;
            }
        }
    }

    /// Shards that reached Ready at least once in this process.
    pub fn ready_shard_ids(&self) -> Vec<u32> {
        self.ready_shards.lock().ready.iter().copied().collect()
    }

    /// A shard's first READY is startup. A later READY from that same shard is
    /// a replaced session and advances the coverage-gap generation.
    pub(crate) fn note_shard_ready(&self, shard_id: u32) {
        if self.ready_shards.lock().observe_ready(shard_id) == ShardReady::Replaced {
            self.gateway_ready_generation
                .fetch_add(1, Ordering::Relaxed);
            self.invalidate_member_sync_scope();
        }
    }

    /// Drop cached member-sync enrollment, placement, and fence state and wake
    /// the idle loop. Gateway membership and config-version changes call this.
    pub(crate) fn invalidate_member_sync_scope(&self) {
        self.member_scope_epoch.fetch_add(1, Ordering::SeqCst);
        self.member_sync_wake.notify_one();
    }

    /// Wake the idle loop so it can see a newly saved attempt. Cached scope stays.
    pub(crate) fn wake_member_sync(&self) {
        self.member_sync_wake.notify_one();
    }

    pub(crate) fn remember_application_audit(
        &self,
        link: PendingAuditLink,
    ) -> Option<PendingAuditReady> {
        self.pending_audit_links.lock().remember_application(link)
    }

    pub(crate) fn remember_discord_audit(
        &self,
        action: crate::db::guild_data::CaseAction,
        guild: u64,
        subject: u64,
        entry_id: i64,
    ) -> Option<PendingAuditReady> {
        self.pending_audit_links
            .lock()
            .remember_audit(action, guild, subject, entry_id)
    }

    pub(crate) fn finalize_pending_audit_link(&self, origin: PendingAuditOrigin) {
        self.pending_audit_links.lock().finalize_link(origin);
    }

    pub(crate) fn defer_pending_audit_link(&self, ready: PendingAuditReady) {
        self.pending_audit_links.lock().defer_link(ready);
    }

    pub(crate) fn clear_deferred_audit_link(
        &self,
        case_id: &crate::db::guild_data::CaseId,
        entry_id: i64,
    ) {
        self.pending_audit_links
            .lock()
            .clear_deferred_link(case_id, entry_id);
    }

    pub(crate) fn deferred_audit_links_for_guild(
        &self,
        guild: Option<u64>,
    ) -> Vec<PendingAuditReady> {
        self.pending_audit_links
            .lock()
            .deferred_links_for_guild(guild)
    }

    /// Invalidates the config cache (call after any config write).
    pub fn invalidate_configs(&self) {
        self.remembered_discord_targets.clear_all();
        self.configs.invalidate();
    }

    /// Loads durable `config_version` and invalidates the config cache on change.
    /// On-demand moderation checks defer immediately if the version peek fails.
    pub async fn poll_config_version(&self) -> Result<bool> {
        Ok(self.check_versions(false).await?.0)
    }

    /// Checks the primary immediately before dispatch, even when the replica
    /// could still report the last version this process observed.
    pub(crate) async fn poll_primary_config_version(&self) -> Result<bool> {
        let _version_reconcile = self.version_reconcile_lock.lock().await;
        let write_generation = self.db.config_write_generation();
        let previous_config = self.last_config_version.load(Ordering::SeqCst);
        let floor = self.db.required_config_version();
        let primary = db::get_primary_versions(&self.db).await?;
        if !self.config_version_changed(&primary, previous_config, floor) {
            return Ok(false);
        }
        Ok(self
            .reconcile_primary_versions(primary, previous_config.max(floor), write_generation)
            .0)
    }

    /// Loads the pending slash version without acknowledging Discord sync.
    pub async fn pending_slash_registry_version(&self) -> Result<Option<u64>> {
        if self.slash_unauthorized.load(Ordering::SeqCst) {
            return Ok(None);
        }
        Ok(self.check_versions(true).await?.1)
    }

    async fn check_versions(&self, check_slash: bool) -> Result<(bool, Option<u64>)> {
        let _version_reconcile = self.version_reconcile_lock.lock().await;
        let remote = db::get_version_state(&self.db).await?;
        self.reconcile_version_observation(check_slash, remote)
            .await
    }

    /// Scheduled observation for config and slash reconciliation.
    pub async fn poll_versions(&self, check_slash: bool) -> Result<(bool, Option<u64>)> {
        // The initial read can spend a second deadline on the primary. Keep
        // that outage check off the lock used by on-demand moderation.
        let remote = db::poll_version_state(&self.db).await?;
        let _version_reconcile = self.version_reconcile_lock.lock().await;
        self.reconcile_version_observation(check_slash, remote)
            .await
    }

    fn config_version_changed(
        &self,
        observed: &db::VersionState,
        previous_config: u64,
        floor: u64,
    ) -> bool {
        observed.config_revision != *self.last_config_revision.lock()
            || observed.config != previous_config
            || observed.config < floor
    }

    async fn reconcile_version_observation(
        &self,
        check_slash: bool,
        remote: db::VersionState,
    ) -> Result<(bool, Option<u64>)> {
        let previous_config = self.last_config_version.load(Ordering::SeqCst);
        let floor = self.db.required_config_version();
        let check_slash = check_slash && !self.slash_unauthorized.load(Ordering::SeqCst);
        let config_changed = self.config_version_changed(&remote, previous_config, floor);
        let slash_changed = check_slash
            && (remote.slash != self.last_slash_registry_version.load(Ordering::SeqCst)
                || remote.slash_revision != *self.last_slash_registry_revision.lock());
        let mut invalidated = false;
        if config_changed || slash_changed {
            let write_generation = self.db.config_write_generation();
            let primary = db::get_primary_versions(&self.db).await?;
            invalidated = self
                .reconcile_primary_versions(primary, previous_config.max(floor), write_generation)
                .0;
        }
        let slash = (check_slash && self.force_slash_registry_retry.load(Ordering::SeqCst))
            .then(|| self.last_slash_registry_version.load(Ordering::SeqCst));
        Ok((invalidated, slash))
    }

    fn reconcile_primary_versions(
        &self,
        primary: db::VersionState,
        suspected_floor: u64,
        write_generation: u64,
    ) -> (bool, bool) {
        if !self.db.rebaseline_required_config_version(
            suspected_floor,
            primary.config,
            write_generation,
        ) {
            tracing::debug!(
                "discarding primary version snapshot because a local config write committed concurrently"
            );
            return (false, false);
        }
        let previous_config = self.last_config_version.load(Ordering::SeqCst);
        if primary.config < suspected_floor {
            tracing::warn!(
                previous_config,
                required_config = suspected_floor,
                primary_config = primary.config,
                "primary database confirmed config version below the local floor; rebaselining"
            );
            self.configs
                .rebaseline_version(suspected_floor, primary.config);
        }
        let config_revision_changed = {
            let mut revision = self.last_config_revision.lock();
            if *revision != primary.config_revision {
                *revision = primary.config_revision.clone();
                true
            } else {
                false
            }
        };
        let config_changed = config_revision_changed || primary.config != previous_config;
        if config_changed {
            self.remembered_discord_targets.clear_all();
            self.slash_retries.lock().clear();
            self.last_config_version
                .store(primary.config, Ordering::SeqCst);
            self.invalidate_member_sync_scope();
            if config_revision_changed {
                // Snapshot acceptance carries the revision identity, so a
                // higher pre-failover replica counter cannot bypass rollback
                // recovery and later invalidations cannot forget lineage.
                self.configs
                    .require_primary_revision(primary.config, primary.config_revision.clone());
            } else if primary.config >= previous_config {
                self.configs.require_version(primary.config);
            } else {
                self.configs.invalidate();
            }
        }

        let previous_slash = self.last_slash_registry_version.load(Ordering::SeqCst);
        let slash_revision_changed = {
            let mut revision = self.last_slash_registry_revision.lock();
            if *revision != primary.slash_revision {
                *revision = primary.slash_revision;
                true
            } else {
                false
            }
        };
        let slash_changed = slash_revision_changed || primary.slash != previous_slash;
        if slash_changed {
            self.last_slash_registry_version
                .store(primary.slash, Ordering::SeqCst);
            if primary.slash < previous_slash {
                tracing::warn!(
                    previous_slash,
                    primary_slash = primary.slash,
                    "primary database confirmed slash-registry rollback; forcing Discord reconciliation"
                );
            }
            self.force_slash_registry_retry
                .store(true, Ordering::SeqCst);
            *self.slash_sync_progress.lock() = None;
        }
        (config_changed, slash_changed)
    }

    /// Marks `version` as observed after a successful slash re-sync pass.
    pub fn commit_slash_registry_version(&self, version: u64) {
        self.last_slash_registry_version
            .store(version, Ordering::SeqCst);
        self.force_slash_registry_retry
            .store(false, Ordering::SeqCst);
        // Drop any stale retry set for an older target.
        let mut progress = self.slash_sync_progress.lock();
        if progress.as_ref().is_some_and(|p| p.target == version) {
            *progress = None;
        }
    }

    /// Make the next poll re-sync the current durable command registry. Used
    /// after a transient startup/guild-join sync failure, when no write may
    /// otherwise advance the durable version to trigger another attempt.
    pub fn retry_slash_registry_version(&self) {
        let mut progress = self.slash_sync_progress.lock();
        self.force_slash_registry_retry
            .store(true, Ordering::SeqCst);
        *progress = None;
    }

    pub(crate) fn slash_sync_due(
        &self,
        guild: u64,
        target: u64,
        revision: &str,
        now: Instant,
    ) -> bool {
        if self.slash_unauthorized.load(Ordering::SeqCst) {
            return false;
        }
        let mut retries = self.slash_retries.lock();
        if retries
            .get(&guild)
            .is_some_and(|retry| retry.target != target || retry.revision != revision)
        {
            retries.remove(&guild);
        }
        retries.get(&guild).is_none_or(|retry| retry.retry.due(now))
    }

    pub(crate) fn slash_sync_failed(
        &self,
        guild: u64,
        target: u64,
        revision: &str,
        class: crate::discord::RetryClass,
        response: Option<(u16, isize)>,
    ) {
        use crate::discord::RetryClass;
        if class == RetryClass::Unauthorized {
            if !self.slash_unauthorized.swap(true, Ordering::SeqCst) {
                tracing::error!(
                    "slash sync stopped: Discord rejected the bot token; restart with a valid token"
                );
            }
            return;
        }
        let mut retries = self.slash_retries.lock();
        let retry = retries.entry(guild).or_insert_with(|| SlashRetry {
            target,
            revision: revision.to_owned(),
            retry: Default::default(),
        });
        if class == RetryClass::Permanent && !retry.retry.is_stopped() {
            tracing::warn!(
                guild_id = guild,
                status = response.map(|(status, _)| status),
                discord_code = response.map(|(_, code)| code),
                "slash sync parked until registry/config changes or the bot rejoins"
            );
        }
        retry.retry.fail(class, Instant::now(), 30);
    }

    #[cfg(test)]
    pub(crate) fn slash_retry_deadline_for_test(&self, guild: u64) -> Instant {
        self.slash_retries
            .lock()
            .get(&guild)
            .and_then(|retry| retry.retry.deadline())
            .expect("expected a pending slash retry deadline")
    }

    #[cfg(test)]
    pub(crate) fn elapse_slash_retry_backoff_for_test(&self, guild: u64, elapsed: Duration) {
        self.slash_retries
            .lock()
            .get_mut(&guild)
            .expect("expected a slash retry entry")
            .retry
            .elapse_backoff_for_test(elapsed);
    }

    pub(crate) fn reset_slash_guild_retry(&self, guild: u64) {
        self.slash_retries.lock().remove(&guild);
    }

    pub(crate) async fn forget_slash_guild(&self, guild: u64) {
        // Wait for any in-flight PUT before forgetting its result.
        self.slash_registrations.lock().await.remove(guild);
        self.reset_slash_guild_retry(guild);
        // Discard an in-flight pass's failure set too: a confirmed leave must
        // not leave reconciliation waiting for that guild to return to cache.
        self.retry_slash_registry_version();
    }

    pub fn acknowledged_slash_registry_version(&self) -> u64 {
        self.last_slash_registry_version.load(Ordering::SeqCst)
    }

    pub fn slash_registry_revision(&self) -> String {
        self.last_slash_registry_revision.lock().clone()
    }

    /// Decide which guilds to `set_commands` for pending registry `remote`.
    ///
    /// `cached` is the current serenity guild-id list (owned `u64`s — never hold
    /// a CacheRef across await). Empty cache → [`SlashResyncPlan::Defer`] without
    /// invalidating. A new `remote` resets progress so every guild is attempted
    /// once; later polls only retry the failure set.
    pub fn plan_slash_resync(&self, remote: u64, cached: &[u64]) -> SlashResyncPlan {
        let mut guard = self.slash_sync_progress.lock();
        if guard.as_ref().map(|p| p.target) != Some(remote) {
            *guard = Some(SlashSyncProgress {
                target: remote,
                pass: SlashSyncPass::FirstPass,
                cache: SlashCacheState::NeedsInvalidation,
            });
        }
        if cached.is_empty() {
            return SlashResyncPlan::Defer;
        }
        let progress = guard.as_mut().expect("progress set above");
        let guilds = match &progress.pass {
            SlashSyncPass::FirstPass => cached.to_vec(),
            SlashSyncPass::RetryFailed(rem) => {
                let pending: Vec<u64> =
                    cached.iter().copied().filter(|g| rem.contains(g)).collect();
                if pending.len() != rem.len() {
                    // Do not partially consume the failure set: otherwise a
                    // successful present guild could acknowledge the version
                    // while another failed guild remains absent from cache.
                    return SlashResyncPlan::Defer;
                }
                pending
            }
        };
        let invalidate = matches!(progress.cache, SlashCacheState::NeedsInvalidation);
        if invalidate {
            progress.cache = SlashCacheState::Invalidated;
        }
        SlashResyncPlan::Sync { guilds, invalidate }
    }

    /// Record guilds that failed `set_commands` for `remote`. A successful
    /// finish commits the version and clears the force flag while holding the
    /// progress lock, so a concurrent retry request cannot be erased.
    pub fn finish_slash_resync(&self, remote: u64, failed: HashSet<u64>) -> bool {
        let mut guard = self.slash_sync_progress.lock();
        let Some(progress) = guard.as_mut() else {
            // A concurrent guild-create/startup failure clears progress to
            // request a fresh attempt. Never let an older in-flight poll
            // acknowledge and erase that newer retry request.
            return false;
        };
        if progress.target != remote {
            return false;
        }
        if failed.is_empty() {
            *guard = None;
            self.last_slash_registry_version
                .store(remote, Ordering::SeqCst);
            self.force_slash_registry_retry
                .store(false, Ordering::SeqCst);
            true
        } else {
            progress.pass = SlashSyncPass::RetryFailed(failed);
            false
        }
    }
}

// ---------------------------------------------------------------------------
// per-guild config cache
// ---------------------------------------------------------------------------

/// Combined NFA/DFA size cap per `RegexSet` partition when compiling guild
/// badwords. Patterns are validated individually via `compile_user_regex` first;
/// if a guild's combined set exceeds this cap, patterns are partitioned across
/// multiple sets (with individual `Regex` fallback only if a single valid
/// pattern still exceeds the set budget).
const BADWORD_SET_SIZE_LIMIT: usize = 1_000_000;
const BADWORD_SET_NEST_LIMIT: u32 = 50;
const BADWORD_MATCHER_CACHE_MAX_ENTRIES: usize = 128;
/// Total worst-case compiled-memory budget for `BADWORD_MATCHER_CACHE`.
/// Each `RegexSet` partition is budgeted at `2 * BADWORD_SET_SIZE_LIMIT`
/// (NFA + lazy DFA caps) and each retained individual `Regex` from
/// `compile_user_regex` at `200_000` bytes (100 KiB NFA + 100 KiB DFA caps).
const BADWORD_MATCHER_CACHE_MAX_BYTES: usize = 64 * 1024 * 1024;
const BADWORD_INDIVIDUAL_MAX_BYTES: usize = 200_000;

struct BadwordMatcherInner {
    /// Compiled `RegexSet` partitions for single-pass ASCII matching.
    /// Empty when constructed from caller-supplied `Regex` values whose builder
    /// options cannot be inspected safely.
    sets: Vec<regex::RegexSet>,
    /// Patterns that exceeded `BADWORD_SET_SIZE_LIMIT` even as a singleton set.
    fallback: Vec<Regex>,
    /// Retained `Arc`-backed individual regexes: used for non-ASCII inputs
    /// (where `\b` Unicode word boundaries can cause a `RegexSet`'s lazy DFA to
    /// quit and fall back to PikeVM, whereas individual `Regex`es keep literal
    /// prefilters) and whenever `sets` is empty.
    individual: Vec<Regex>,
    estimated_bytes: usize,
}

impl BadwordMatcherInner {
    fn estimate_bytes(key: &[Box<str>], sets: &[regex::RegexSet], individual: &[Regex]) -> usize {
        let key_bytes: usize = key.iter().map(|s| s.len()).sum();
        let set_bytes = sets
            .len()
            .saturating_mul(BADWORD_SET_SIZE_LIMIT.saturating_mul(2));
        let individual_bytes = individual
            .len()
            .saturating_mul(BADWORD_INDIVIDUAL_MAX_BYTES);
        key_bytes
            .saturating_add(set_bytes)
            .saturating_add(individual_bytes)
    }
}

struct BadwordMatcherCache {
    entries: HashMap<Vec<Box<str>>, Arc<BadwordMatcherInner>>,
    order: std::collections::VecDeque<Vec<Box<str>>>,
    total_bytes: usize,
    max_entries: usize,
    max_bytes: usize,
}

impl BadwordMatcherCache {
    fn new() -> Self {
        Self::with_limits(
            BADWORD_MATCHER_CACHE_MAX_ENTRIES,
            BADWORD_MATCHER_CACHE_MAX_BYTES,
        )
    }

    fn with_limits(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            entries: HashMap::new(),
            order: std::collections::VecDeque::new(),
            total_bytes: 0,
            max_entries,
            max_bytes,
        }
    }

    fn get(&self, key: &[Box<str>]) -> Option<Arc<BadwordMatcherInner>> {
        self.entries.get(key).cloned()
    }

    fn insert(&mut self, key: Vec<Box<str>>, matcher: Arc<BadwordMatcherInner>) {
        if self.entries.contains_key(&key) {
            return;
        }
        let bytes = matcher.estimated_bytes;
        if self.max_entries == 0 || bytes > self.max_bytes {
            return;
        }
        while self.entries.len() >= self.max_entries
            || self.total_bytes.saturating_add(bytes) > self.max_bytes
        {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(removed) = self.entries.remove(&oldest) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.estimated_bytes);
            }
        }
        self.total_bytes = self.total_bytes.saturating_add(bytes);
        self.order.push_back(key.clone());
        self.entries.insert(key, matcher);
    }
}

static BADWORD_MATCHER_CACHE: std::sync::LazyLock<parking_lot::Mutex<BadwordMatcherCache>> =
    std::sync::LazyLock::new(|| parking_lot::Mutex::new(BadwordMatcherCache::new()));

/// Multi-pattern matcher for a guild's compiled badword rules.
///
/// ASCII inputs are matched in a single pass across compiled `RegexSet`
/// partitions when constructed from validated pattern strings via
/// [`Self::from_patterns`]. Non-ASCII inputs retain sequential matching over
/// `Arc`-backed individual `Regex`es so `\b` Unicode word boundaries keep their
/// literal prefilters instead of falling back to a `RegexSet` PikeVM scan.
#[derive(Default, Clone)]
pub struct BadwordMatcher {
    inner: Option<Arc<BadwordMatcherInner>>,
}

impl BadwordMatcher {
    /// Compiles and caches a matcher from raw badword pattern strings using
    /// `compile_user_regex`. Invalid or over-budget patterns are logged and
    /// skipped so legacy rows cannot DoS cache loading.
    pub fn from_patterns<S: AsRef<str>>(patterns: impl IntoIterator<Item = S>) -> Self {
        let mut key: Vec<Box<str>> = Vec::new();
        let mut regexes: Vec<Regex> = Vec::new();
        for pattern in patterns {
            let pattern = pattern.as_ref();
            // Same compile limits as WebUI / add_badword — legacy DB rows that
            // exceed the budget are skipped so cache load cannot DoS the bot.
            match crate::normalize::compile_user_regex(pattern) {
                Ok(re) => {
                    key.push(pattern.into());
                    regexes.push(re);
                }
                Err(e) => {
                    tracing::warn!("badword pattern `{pattern}` failed to compile: {e}");
                }
            }
        }
        if regexes.is_empty() {
            return Self::default();
        }
        if let Some(cached) = BADWORD_MATCHER_CACHE.lock().get(&key) {
            return Self {
                inner: Some(cached),
            };
        }
        let mut sets = Vec::new();
        let mut fallback = Vec::new();
        Self::compile_partition(&regexes, &mut sets, &mut fallback);
        let estimated_bytes = BadwordMatcherInner::estimate_bytes(&key, &sets, &regexes);
        let inner = Arc::new(BadwordMatcherInner {
            sets,
            fallback,
            individual: regexes,
            estimated_bytes,
        });
        BADWORD_MATCHER_CACHE.lock().insert(key, Arc::clone(&inner));
        Self { inner: Some(inner) }
    }

    /// Wraps pre-built `Regex` values without rebuilding them from `as_str()`,
    /// preserving any non-default `RegexBuilder` options on both ASCII and
    /// non-ASCII inputs.
    pub fn from_regexes(regexes: Vec<Regex>) -> Self {
        if regexes.is_empty() {
            return Self::default();
        }
        let estimated_bytes = BadwordMatcherInner::estimate_bytes(&[], &[], &regexes);
        let inner = Arc::new(BadwordMatcherInner {
            sets: Vec::new(),
            fallback: Vec::new(),
            individual: regexes,
            estimated_bytes,
        });
        Self { inner: Some(inner) }
    }

    fn compile_partition(
        slice: &[Regex],
        sets: &mut Vec<regex::RegexSet>,
        fallback: &mut Vec<Regex>,
    ) {
        if slice.is_empty() {
            return;
        }
        if let Ok(set) = regex::RegexSetBuilder::new(slice.iter().map(Regex::as_str))
            .size_limit(BADWORD_SET_SIZE_LIMIT)
            .dfa_size_limit(BADWORD_SET_SIZE_LIMIT)
            .nest_limit(BADWORD_SET_NEST_LIMIT)
            .build()
        {
            sets.push(set);
            return;
        }
        if slice.len() == 1 {
            fallback.push(slice[0].clone());
            return;
        }
        let mid = slice.len() / 2;
        Self::compile_partition(&slice[..mid], sets, fallback);
        Self::compile_partition(&slice[mid..], sets, fallback);
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.inner.is_none()
    }

    #[inline]
    pub fn is_match(&self, text: &str) -> bool {
        let Some(inner) = self.inner.as_deref() else {
            return false;
        };
        if text.is_ascii() && !inner.sets.is_empty() {
            inner.sets.iter().any(|set| set.is_match(text))
                || inner.fallback.iter().any(|re| re.is_match(text))
        } else {
            inner.individual.iter().any(|re| re.is_match(text))
        }
    }

    #[cfg(test)]
    pub(crate) fn shares_compiled_state(&self, other: &Self) -> bool {
        match (&self.inner, &other.inner) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        }
    }
}

impl From<Vec<Regex>> for BadwordMatcher {
    fn from(regexes: Vec<Regex>) -> Self {
        Self::from_regexes(regexes)
    }
}

impl FromIterator<Regex> for BadwordMatcher {
    fn from_iter<T: IntoIterator<Item = Regex>>(iter: T) -> Self {
        Self::from_regexes(iter.into_iter().collect())
    }
}

pub struct CachedGuildConfig {
    pub version: u64,
    pub durable_version: u64,
    pub loaded_at: Instant,
    pub settings: GuildSettings,
    pub rules: HashMap<String, RuleDef>,
    pub commands: HashMap<String, CommandDef>,
    pub templates: HashMap<String, String>,
    pub log_channels: HashMap<String, ChannelId>,
    pub log_filters: HashMap<String, db::LogFilter>,
    pub known_bad_hashes: Option<Arc<BTreeSet<jmodguard::image_spam::Hash>>>,
    pub regexes: BadwordMatcher,
    pub known_spam: jmodguard::known_spam::CompiledList,
    pub custom_patterns: HashMap<String, Regex>,
    pub(crate) custom_words: HashMap<String, WordDictionary>,
}

impl CachedGuildConfig {
    pub(crate) fn compile_custom_words(
        rules: &HashMap<String, RuleDef>,
    ) -> HashMap<String, WordDictionary> {
        rules
            .iter()
            .filter(|(id, rule)| {
                rule.enabled && is_custom_id(id) && rule.params["kind"].as_str() == Some("word")
            })
            .filter_map(|(id, rule)| {
                WordDictionary::from_rule(rule).map(|words| (id.clone(), words))
            })
            .collect()
    }

    fn from_parts(version: u64, durable_version: u64, parts: db::ConfigParts) -> Self {
        let regexes = BadwordMatcher::from_patterns(&parts.badwords);
        let known_bad_hashes = parts
            .known_bad_images
            .iter()
            .filter_map(|row| jmodguard::image_spam::parse_hash(&row.hash))
            .collect::<BTreeSet<_>>();
        Self {
            version,
            durable_version,
            loaded_at: Instant::now(),
            known_bad_hashes: (!known_bad_hashes.is_empty()).then(|| Arc::new(known_bad_hashes)),
            known_spam: jmodguard::known_spam::CompiledList::new(&parts.known_spam),
            custom_words: Self::compile_custom_words(&parts.rules),
            settings: parts.settings,
            rules: parts.rules,
            commands: parts.commands,
            templates: parts.templates,
            log_channels: parts
                .log_channels
                .into_iter()
                .filter_map(|(event, channel_id)| {
                    match u64::try_from(channel_id).ok().filter(|id| *id != 0) {
                        Some(channel_id) => Some((event, ChannelId::new(channel_id))),
                        None => {
                            tracing::warn!(
                                "ignoring invalid persisted log channel id {channel_id} for event {event}"
                            );
                            None
                        }
                    }
                })
                .collect(),
            log_filters: parts.log_filters,
            regexes,
            custom_patterns: parts.custom_patterns,
        }
    }

    /// Looks up a command by name or alias (case-insensitive).
    pub fn find_command(&self, name: &str) -> Option<&CommandDef> {
        let lower = name.to_lowercase();
        if let Some(primary) = jmodguard::defaults::builtin_command_for_label(&lower) {
            // A server override may drop a shipped alias; the label then runs nothing.
            return self.commands.get(primary).filter(|c| c.matches(&lower));
        }
        self.commands.values().find(|c| c.matches(&lower))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ShardReady {
    First,
    Replaced,
}

#[derive(Default)]
struct ShardSessions {
    ready: HashSet<u32>,
}

impl ShardSessions {
    fn observe_ready(&mut self, shard_id: u32) -> ShardReady {
        if self.ready.insert(shard_id) {
            ShardReady::First
        } else {
            ShardReady::Replaced
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ConfigReadRoute {
    Replica,
    Primary,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum ConfigMembership {
    Untracked,
    Absent,
    Active(u64),
}

struct GatewayConfigMember {
    epoch: u64,
    shard: ShardId,
    joined_at: Option<Timestamp>,
}

#[derive(Default)]
struct GatewayConfigMemberships {
    active: HashMap<i64, GatewayConfigMember>,
    next_epoch: u64,
}

impl GatewayConfigMemberships {
    fn join(&mut self, guild: i64, shard: ShardId, joined_at: Option<Timestamp>) {
        self.next_epoch += 1;
        self.active.insert(
            guild,
            GatewayConfigMember {
                epoch: self.next_epoch,
                shard,
                joined_at,
            },
        );
    }
}

/// Installs the configuration collector before the shard dispatches READY.
/// Serenity's ordinary event callbacks can run out of order.
pub struct ConfigCacheGateway {
    app: Weak<BotState>,
    manager: OnceLock<Weak<ShardManager>>,
}

impl ConfigCacheGateway {
    pub fn new(app: &Arc<BotState>) -> Self {
        app.configs.track_gateway_membership();
        Self {
            app: Arc::downgrade(app),
            manager: OnceLock::new(),
        }
    }

    pub fn attach(&self, manager: &Arc<ShardManager>) {
        let _ = self.manager.set(Arc::downgrade(manager));
    }

    pub(crate) fn collector(app: Weak<BotState>, shard: ShardId) -> CollectorCallback {
        let saw_ready = AtomicBool::new(false);
        CollectorCallback(Box::new(move |event| {
            match event {
                Event::Ready(_) => {
                    // The runner installs a fresh collector for each READY.
                    if saw_ready.swap(true, Ordering::Relaxed) {
                        return false;
                    }
                }
                Event::GuildCreate(event) if !event.guild.unavailable => {}
                Event::GuildDelete(event) if !event.guild.unavailable => {}
                _ => return true,
            }
            let Some(app) = app.upgrade() else {
                return false;
            };
            app.configs.observe_gateway_event(shard, event);
            true
        }))
    }
}

#[serenity::async_trait]
impl VoiceGatewayManager for ConfigCacheGateway {
    async fn initialise(&self, _: u32, _: UserId) {}

    async fn register_shard(
        &self,
        shard: u32,
        _: serenity::futures::channel::mpsc::UnboundedSender<ShardRunnerMessage>,
    ) {
        let Some(manager) = self.manager.get().and_then(Weak::upgrade) else {
            return;
        };
        let shard = ShardId(shard);
        // Serenity starts the runner just before publishing its messenger. The
        // registration hook holds READY until this collector is in place.
        while self
            .app
            .upgrade()
            .is_some_and(|app| !app.activation.is_shutting_down())
        {
            if let Some(runner) = manager.runners.lock().await.get(&shard) {
                runner
                    .runner_tx
                    .add_collector(Self::collector(self.app.clone(), shard));
                return;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    async fn deregister_shard(&self, _: u32) {}

    async fn server_update(&self, _: GuildId, _: &Option<String>, _: &str) {}

    async fn state_update(&self, _: GuildId, _: &VoiceState) {}
}

type ConfigLoadKey = (i64, u64, ConfigMembership);
type ConfigLoadSender = watch::Sender<Option<ConfigLoadFailure>>;

#[derive(Debug)]
struct SharedConfigReadError(Arc<anyhow::Error>);

impl std::fmt::Display for SharedConfigReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("guild configuration snapshot failed")
    }
}

impl std::error::Error for SharedConfigReadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.0.as_ref().as_ref())
    }
}

struct ConfigLoadFailure {
    route: ConfigReadRoute,
    rejected_replica: Option<(u64, String)>,
    error: Arc<anyhow::Error>,
}

#[derive(Default)]
struct ConfigLoads {
    active: Mutex<HashMap<ConfigLoadKey, ConfigLoadSender>>,
}

struct ConfigLoad<'a> {
    loads: Option<&'a ConfigLoads>,
    key: ConfigLoadKey,
    rejected_replica: Option<(u64, String)>,
}

impl ConfigLoad<'_> {
    fn release(&mut self) -> Option<ConfigLoadSender> {
        self.loads.take()?.active.lock().remove(&self.key)
    }

    fn finish_with_error(&mut self, route: ConfigReadRoute, error: anyhow::Error) -> anyhow::Error {
        if let Some(sender) = self.release()
            && sender.receiver_count() > 0
        {
            // Only callers already subscribed to the removed flight can see this error.
            let error = Arc::new(error);
            sender.send_replace(Some(ConfigLoadFailure {
                route,
                rejected_replica: self.rejected_replica.take(),
                error: Arc::clone(&error),
            }));
            return SharedConfigReadError(error).into();
        }
        error
    }

    fn retry_primary(&mut self, route: &mut ConfigReadRoute, version: u64, revision: String) {
        if *route == ConfigReadRoute::Replica {
            self.rejected_replica = Some((version, revision));
            *route = ConfigReadRoute::Primary;
        }
    }
}

impl Drop for ConfigLoad<'_> {
    fn drop(&mut self) {
        // Channel closure wakes waiters on publication and cancellation.
        self.release();
    }
}

#[derive(Clone)]
struct ConfigCacheEntry {
    config: Arc<CachedGuildConfig>,
    validated_at: tokio::time::Instant,
    proof: Option<db::BotConfigProof>,
}

pub struct ConfigCache {
    map: Arc<DashMap<i64, ConfigCacheEntry>>,
    loads: ConfigLoads,
    gateway: Arc<Mutex<Option<GatewayConfigMemberships>>>,
    version: Arc<AtomicU64>,
    invalidated: watch::Sender<()>,
    ttl: Duration,
    durable_floor: Arc<AtomicU64>,
    publication_lock: Arc<parking_lot::Mutex<()>>,
    accepted_revision: Arc<parking_lot::Mutex<String>>,
}

impl Clone for ConfigCache {
    fn clone(&self) -> Self {
        // Standalone caches copy published entries and keep their own flights.
        // Gateway-backed handles share the map so departure releases all cache ownership.
        let (map, gateway) = if self.gateway.lock().is_some() {
            (Arc::clone(&self.map), Arc::clone(&self.gateway))
        } else {
            (Arc::new(self.map.as_ref().clone()), Arc::default())
        };
        Self {
            map,
            loads: ConfigLoads::default(),
            gateway,
            version: Arc::clone(&self.version),
            invalidated: self.invalidated.clone(),
            ttl: self.ttl,
            durable_floor: Arc::clone(&self.durable_floor),
            publication_lock: Arc::clone(&self.publication_lock),
            accepted_revision: Arc::clone(&self.accepted_revision),
        }
    }
}

impl Default for ConfigCache {
    fn default() -> Self {
        Self::new(0, "legacy:0".into())
    }
}

impl ConfigCache {
    pub fn new(durable_floor: u64, revision: String) -> Self {
        Self {
            map: Arc::new(DashMap::with_shard_amount(8)),
            loads: ConfigLoads::default(),
            gateway: Arc::default(),
            version: Arc::new(AtomicU64::new(0)),
            invalidated: watch::channel(()).0,
            ttl: Duration::from_secs(15),
            durable_floor: Arc::new(AtomicU64::new(durable_floor)),
            publication_lock: Arc::new(parking_lot::Mutex::new(())),
            accepted_revision: Arc::new(parking_lot::Mutex::new(revision)),
        }
    }

    pub fn invalidate(&self) {
        let _publication = self.publication_lock.lock();
        self.clear_publication();
    }

    pub fn require_version(&self, version: u64) {
        self.durable_floor.fetch_max(version, Ordering::SeqCst);
        self.invalidate();
    }

    fn track_gateway_membership(&self) {
        let _publication = self.publication_lock.lock();
        let mut gateway = self.gateway.lock();
        if gateway.is_none() {
            *gateway = Some(GatewayConfigMemberships::default());
            self.map.clear();
        }
    }

    fn membership(&self, guild: i64) -> ConfigMembership {
        match self.gateway.lock().as_ref() {
            None => ConfigMembership::Untracked,
            Some(gateway) => gateway
                .active
                .get(&guild)
                .map_or(ConfigMembership::Absent, |member| {
                    ConfigMembership::Active(member.epoch)
                }),
        }
    }

    fn observe_gateway_event(&self, shard: ShardId, event: &Event) {
        let _publication = self.publication_lock.lock();
        let mut gateway = self.gateway.lock();
        let Some(gateway) = gateway.as_mut() else {
            return;
        };
        match event {
            Event::Ready(event) => {
                let guilds: HashSet<_> = event
                    .ready
                    .guilds
                    .iter()
                    .map(|guild| guild.id.get() as i64)
                    .collect();
                gateway.active.retain(|guild, member| {
                    let retain = member.shard != shard || guilds.contains(guild);
                    if !retain {
                        self.map.remove(guild);
                    }
                    retain
                });
                // A new session may have missed events. Preserve the fallback
                // for listed guilds while fencing reads from the old session.
                for guild in guilds {
                    let joined_at = gateway
                        .active
                        .get(&guild)
                        .and_then(|member| member.joined_at);
                    gateway.join(guild, shard, joined_at);
                }
            }
            Event::GuildCreate(event) => {
                let guild = event.guild.id.get() as i64;
                let joined_at = event.guild.joined_at;
                if let Some(member) = gateway.active.get_mut(&guild)
                    && member
                        .joined_at
                        .is_none_or(|previous| previous == joined_at)
                {
                    // The first create after READY or an outage recovery.
                    member.joined_at = Some(joined_at);
                } else {
                    self.map.remove(&guild);
                    gateway.join(guild, shard, Some(joined_at));
                }
            }
            Event::GuildDelete(event) => {
                let guild = event.guild.id.get() as i64;
                gateway.active.remove(&guild);
                self.map.remove(&guild);
            }
            _ => {}
        }
    }

    fn can_publish_for(&self, guild: i64, membership: ConfigMembership) -> bool {
        membership != ConfigMembership::Absent && membership == self.membership(guild)
    }

    fn require_primary_revision(&self, version: u64, revision: String) {
        let _publication = self.publication_lock.lock();
        self.adopt_primary_revision(version, revision);
    }

    // Called under the publication lock.
    fn adopt_primary_revision(&self, version: u64, revision: String) {
        self.durable_floor.store(version, Ordering::SeqCst);
        *self.accepted_revision.lock() = revision;
        self.clear_publication();
    }

    // Called under the publication lock. Advancing the generation and closing
    // its old flights are atomic with respect to new flight registrations.
    fn clear_publication(&self) {
        {
            let mut active = self.loads.active.lock();
            self.version.fetch_add(1, Ordering::Relaxed);
            active.clear();
        }
        // Copies share generation changes and keep their own flights.
        self.invalidated.send_replace(());
        self.map.clear();
        if self.map.capacity() > 64 {
            self.map.shrink_to_fit();
        }
    }

    fn rebaseline_version(&self, expected: u64, version: u64) {
        let mut current = self.durable_floor.load(Ordering::SeqCst);
        while current > version && current <= expected {
            match self.durable_floor.compare_exchange(
                current,
                version,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => break,
                Err(actual) => current = actual,
            }
        }
        self.invalidate();
    }

    /// Last configuration loaded since the most recent invalidation, without
    /// freshness checks. Not for authorization or delivery decisions.
    pub(crate) fn last_known(&self, guild_id: u64) -> Option<Arc<CachedGuildConfig>> {
        self.map
            .get(&(guild_id as i64))
            .map(|entry| Arc::clone(&entry.config))
    }

    #[cfg(test)]
    pub(crate) fn replace_cached_matchers_for_test(
        &self,
        guild_id: u64,
        mut config: CachedGuildConfig,
    ) {
        let mut entry = self.map.get_mut(&(guild_id as i64)).unwrap();
        assert_eq!(config.rules, entry.config.rules);
        config.version = entry.config.version;
        config.durable_version = entry.config.durable_version;
        entry.config = Arc::new(config);
    }

    pub async fn get(&self, db: &Db, guild_id: u64) -> Result<Arc<CachedGuildConfig>> {
        let guild_id = guild_id as i64;
        let mut route = ConfigReadRoute::Replica;
        let mut last_observed = 0;
        let mut last_required = 0;
        let mut attempt = 0;
        let mut load: Option<ConfigLoad<'_>> = None;
        let mut membership = None;
        while attempt < 3 {
            if attempt == 0 {
                let required = self
                    .durable_floor
                    .load(Ordering::SeqCst)
                    .max(db.required_config_version());
                if let Some(entry) = self.map.get(&guild_id)
                    && entry.config.version == self.version.load(Ordering::Relaxed)
                    && entry.validated_at.elapsed() < self.ttl
                    && entry.config.durable_version >= required
                {
                    return Ok(Arc::clone(&entry.config));
                }
            }

            let membership = *membership.get_or_insert_with(|| self.membership(guild_id));
            let version = self.version.load(Ordering::Relaxed);
            let key = (guild_id, version, membership);
            if load.as_ref().is_none_or(|load| load.key != key) {
                drop(load.take());
                let mut invalidated = self.invalidated.subscribe();
                let waiting = {
                    let mut active = self.loads.active.lock();
                    if self.version.load(Ordering::Relaxed) != version {
                        continue;
                    }
                    match active.entry(key) {
                        std::collections::hash_map::Entry::Occupied(entry) => {
                            Some(entry.get().subscribe())
                        }
                        std::collections::hash_map::Entry::Vacant(entry) => {
                            entry.insert(watch::channel(None).0);
                            None
                        }
                    }
                };
                if let Some(mut waiting) = waiting {
                    tokio::select! {
                        biased;
                        // A notification can arrive after this generation's flight
                        // was already registered. Only superseded flights must wake.
                        _ = invalidated.wait_for(|_| self.version.load(Ordering::Relaxed) != version) => {}
                        _ = waiting.changed() => {
                            if self.version.load(Ordering::Relaxed) == version
                                && let Some(failure) = waiting.borrow().as_ref()
                                && (failure.route == route
                                    || (route == ConfigReadRoute::Replica
                                        && failure.rejected_replica.as_ref().is_some_and(
                                            |(version, revision)| {
                                                *version
                                                    < self.durable_floor.load(Ordering::SeqCst)
                                                        .max(db.required_config_version())
                                                    || *revision != *self.accepted_revision.lock()
                                            },
                                        )))
                            {
                                return Err(SharedConfigReadError(Arc::clone(&failure.error)).into());
                            }
                        }
                    }
                } else {
                    load = Some(ConfigLoad {
                        loads: Some(&self.loads),
                        key,
                        rejected_replica: None,
                    });
                }
                // A prior owner may have published while we were entering the
                // flight. Every caller rechecks its own floor before reading.
                continue;
            }
            let owner = load.as_mut().expect("registered config load");
            let required = self
                .durable_floor
                .load(Ordering::SeqCst)
                .max(db.required_config_version());
            let (previous, proof) = self
                .map
                .get(&guild_id)
                .filter(|entry| {
                    entry.config.version == version && entry.config.durable_version >= required
                })
                .and_then(|entry| {
                    entry
                        .proof
                        .clone()
                        .map(|proof| (Arc::clone(&entry.config), proof))
                })
                .unzip();
            attempt += 1;
            let db::BotConfigRead {
                version: durable_version,
                revision,
                proof,
                parts,
            } = db::read_bot_config(db, guild_id, route == ConfigReadRoute::Primary, proof)
                .await
                .map_err(|error| owner.finish_with_error(route, error))?;
            let required_after = self
                .durable_floor
                .load(Ordering::SeqCst)
                .max(db.required_config_version());
            last_observed = durable_version;
            last_required = required_after;
            if route == ConfigReadRoute::Replica
                && (durable_version < required_after || revision != *self.accepted_revision.lock())
            {
                // Replica lag is expected after a successful remote write. Do
                // not drop moderation/commands while waiting for convergence:
                // retry through one primary-routed, single-snapshot read.
                owner.retry_primary(&mut route, durable_version, revision);
                continue;
            }
            let cfg =
                parts.map(|parts| CachedGuildConfig::from_parts(version, durable_version, parts));
            {
                // Publication and invalidation share one lock, closing the
                // check→insert window that could republish a stale snapshot
                // after a same-process write had cleared the cache.
                let _publication = self.publication_lock.lock();
                let current_version = self.version.load(Ordering::Relaxed);
                let revision_matches = revision == *self.accepted_revision.lock();
                let can_publish = self.can_publish_for(guild_id, membership);
                let (publication_version, revision_matches) =
                    if route == ConfigReadRoute::Primary && !revision_matches {
                        // Adopting a revision clears every entry and pending flight.
                        if current_version != version || !can_publish {
                            continue;
                        }
                        self.adopt_primary_revision(durable_version, revision.clone());
                        // This snapshot established the new revision. Publish it
                        // in that generation without re-reading the same inputs.
                        (self.version.load(Ordering::Relaxed), true)
                    } else {
                        (version, revision_matches)
                    };
                let required_now = self
                    .durable_floor
                    .load(Ordering::SeqCst)
                    .max(db.required_config_version());
                let snapshot_matches = durable_version >= required_now && revision_matches;
                // A coherent replica read superseded only by invalidation can
                // reuse a newer publication. An authoritative retry still runs
                // when a floor or revision mismatch required primary routing.
                if current_version != version
                    && route == ConfigReadRoute::Replica
                    && snapshot_matches
                    && let Some(entry) = self.map.get(&guild_id)
                    && entry.config.version == current_version
                    && entry.validated_at.elapsed() < self.ttl
                    && entry.config.durable_version >= required_now
                {
                    return Ok(Arc::clone(&entry.config));
                }
                if current_version != version || !snapshot_matches {
                    owner.retry_primary(&mut route, durable_version, revision);
                    continue;
                }
                let cfg = cfg.map(|mut config| {
                    config.version = publication_version;
                    Arc::new(config)
                });
                if !can_publish {
                    // The caller may use its result, but this read no longer
                    // owns a current membership's cache entry.
                    if let Some(config) = cfg.or(previous) {
                        return Ok(config);
                    }
                    continue;
                }
                let validated_at = tokio::time::Instant::now();
                if let Some(cfg) = cfg {
                    self.map.insert(
                        guild_id,
                        ConfigCacheEntry {
                            config: Arc::clone(&cfg),
                            validated_at,
                            proof,
                        },
                    );
                    return Ok(cfg);
                }
                // Renew only the entry that supplied this snapshot's proof.
                if let Some(previous) = previous
                    && let Some(mut entry) = self.map.get_mut(&guild_id)
                    && Arc::ptr_eq(&entry.config, &previous)
                {
                    entry.validated_at = validated_at;
                    return Ok(previous);
                }
            }
        }
        anyhow::bail!(
            "database config changed repeatedly while loading (version {last_observed}, expected at least {last_required})"
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn rate_limit_waits_match_eager_expiry_for_reordered_timestamps() {
        let start = tokio::time::Instant::now().into_std();
        let mut waits = RateLimitWaits::default();
        let mut expected = HashMap::new();
        for (key, seconds) in [(1, 0), (2, 50), (2, 61), (1, 59), (3, 5), (2, 69), (3, 30)]
            .into_iter()
            .chain((0..2000).map(|i| (i % 17, (i * 37) % 421)))
        {
            let now = start + Duration::from_secs(seconds);
            expected.retain(|_, at| now.saturating_duration_since(*at) < Duration::from_secs(60));
            let key = key.to_string();
            let admit = !expected.contains_key(&key);
            if admit {
                expected.insert(key.clone(), now);
            }
            assert_eq!(waits.admit(key, now), admit);
            assert_eq!(waits.logged_at.len(), expected.len());
            assert!(
                expected
                    .iter()
                    .all(|(key, at)| waits.logged_at.get(key) == Some(at))
            );
            assert!(waits.logged_at.values().is_sorted());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn command_cooldowns_prune_evicts_expired_entries_and_retains_active() {
        let cooldowns = CommandCooldowns::default();
        let start = tokio::time::Instant::now().into_std();
        assert!(
            cooldowns.admit((1, 10, "ping".into()), start, Duration::from_secs(5))
                == CommandAdmission::Allowed
        );
        assert!(
            cooldowns.admit((1, 20, "help".into()), start, Duration::from_secs(60))
                == CommandAdmission::Allowed
        );
        assert!(
            cooldowns.admit(
                (1, 10, "ping".into()),
                start + Duration::from_secs(4),
                Duration::from_secs(5),
            ) == CommandAdmission::CoolingDown
        );
        // Raising cooldown on an active (unpruned) entry enforces the new longer
        // interval and extends its stored prune window so periodic pruning keeps it.
        assert!(
            cooldowns.admit(
                (1, 20, "help".into()),
                start + Duration::from_secs(70),
                Duration::from_secs(300),
            ) == CommandAdmission::CoolingDown
        );
        // Pruning after the original 60s window still retains `help` under its
        // extended 300s window, while evicting expired `ping`.
        cooldowns.prune_at(start + Duration::from_secs(75));
        assert_eq!(cooldowns.admitted.len(), 1);
        assert!(!cooldowns.admitted.contains_key(&(1, 10, "ping".into())));
        assert!(cooldowns.admitted.contains_key(&(1, 20, "help".into())));
        assert!(
            cooldowns.admit(
                (1, 20, "help".into()),
                start + Duration::from_secs(80),
                Duration::from_secs(300),
            ) == CommandAdmission::CoolingDown
        );
        // Once an expired entry has been pruned, raising the cooldown applies
        // starting from the next admission rather than retroactively re-blocking.
        assert!(
            cooldowns.admit(
                (1, 10, "ping".into()),
                start + Duration::from_secs(80),
                Duration::from_secs(300),
            ) == CommandAdmission::Allowed
        );
        assert!(
            cooldowns.admit(
                (1, 10, "ping".into()),
                start + Duration::from_secs(200),
                Duration::from_secs(300),
            ) == CommandAdmission::CoolingDown
        );
        // Pruning once the extended 300s window has elapsed evicts `help`.
        cooldowns.prune_at(start + Duration::from_secs(300));
        assert!(!cooldowns.admitted.contains_key(&(1, 20, "help".into())));
        assert!(cooldowns.admitted.contains_key(&(1, 10, "ping".into())));
        // Lowering a cooldown applies immediately to still-active entries.
        assert!(
            cooldowns.admit(
                (1, 10, "ping".into()),
                start + Duration::from_secs(305),
                Duration::from_secs(5),
            ) == CommandAdmission::Allowed
        );
    }

    #[tokio::test(start_paused = true)]
    async fn command_cooldowns_admit_is_atomic_for_concurrent_callers() {
        use std::sync::{Arc, Barrier};

        const THREADS: usize = 8;
        let cooldowns = Arc::new(CommandCooldowns::default());
        let now = tokio::time::Instant::now().into_std();
        for round in 0..32u64 {
            let barrier = Arc::new(Barrier::new(THREADS));
            let mut handles = Vec::with_capacity(THREADS);
            for _ in 0..THREADS {
                let cooldowns = Arc::clone(&cooldowns);
                let barrier = Arc::clone(&barrier);
                handles.push(std::thread::spawn(move || {
                    barrier.wait();
                    cooldowns.admit((1, round, "ping".into()), now, Duration::from_secs(60))
                        == CommandAdmission::Allowed
                }));
            }
            let allowed = handles
                .into_iter()
                .map(|handle| handle.join().unwrap())
                .filter(|admitted| *admitted)
                .count();
            assert_eq!(allowed, 1, "round {round} must admit exactly one caller");
        }
    }

    #[test]
    fn slash_registrations_share_identical_payloads_until_unused() {
        let defaults = r#"[{"name":"ping","description":"Ping"}]"#;
        let changed = r#"[{"name":"ping","description":"Pong"}]"#;
        let mut registrations = SlashRegistrations::default();
        for guild in 1..=3 {
            registrations.insert(guild, defaults.to_owned());
        }
        assert!(registrations.shares_payload(1, 2));
        assert!(registrations.shares_payload(2, 3));
        assert_eq!(registrations.distinct_payloads(), 1);
        assert_eq!(registrations.payload_bytes(), defaults.len());
        assert!(registrations.matches(3, defaults));
        // Same length, different content: exact comparison detects it.
        assert_eq!(defaults.len(), changed.len());
        assert!(!registrations.matches(3, changed));
        assert!(!registrations.matches(4, defaults));

        registrations.insert(3, changed.to_owned());
        assert!(registrations.matches(3, changed));
        assert!(!registrations.shares_payload(2, 3));
        assert_eq!(registrations.distinct_payloads(), 2);
        registrations.remove(3);
        assert!(!registrations.contains(3));
        assert_eq!(registrations.distinct_payloads(), 1);
        registrations.remove(1);
        assert!(registrations.matches(2, defaults));
        assert_eq!(registrations.distinct_payloads(), 1);
        registrations.insert(2, changed.to_owned());
        assert_eq!(registrations.distinct_payloads(), 1);
        assert_eq!(registrations.payload_bytes(), changed.len());
        registrations.remove(2);
        registrations.remove(2);
        assert_eq!(registrations.distinct_payloads(), 0);
    }

    #[tokio::test]
    async fn ban_observation_release_and_restart_keep_registration_bounded() {
        let directory =
            std::env::temp_dir().join(format!("ban_flight_{:032x}", rand::random::<u128>()));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("core.db");
        const FIRST: i64 = 1_700_000_000_000;
        let app =
            BotState::new_with_start_clock(Default::default(), Db::open(&path, 2).unwrap(), || {
                FIRST
            })
            .unwrap();
        let observation = app.begin_gateway_ban_observation(10, 55).await;
        assert_eq!(observation.audit_after_ms(), FIRST);
        drop(observation);
        assert!(app.gateway_ban_flight(10, 55).lock().subjects.is_empty());
        // Completed observations release their per-subject registrations.
        for user in 1..4096 {
            app.begin_gateway_ban_observation(10, user)
                .await
                .finish()
                .await;
        }
        assert_eq!(app.gateway_ban_flights.len(), 256);
        for flight in &app.gateway_ban_flights {
            let flight = flight.lock();
            assert!(flight.subjects.values().all(|subject| subject.active == 0));
        }
        drop(app);
        const RESTART: i64 = FIRST + 60_000;
        let app =
            BotState::new_with_start_clock(Default::default(), Db::open(&path, 2).unwrap(), || {
                RESTART
            })
            .unwrap();
        let next = app.begin_gateway_ban_observation(10, 55).await;
        assert_eq!(next.audit_after_ms(), RESTART);
        next.finish().await;
        drop(app);
        std::fs::remove_dir_all(directory).unwrap();
    }

    fn config_flight_database() -> (std::path::PathBuf, Db) {
        let directory = std::env::temp_dir().join(format!(
            "jmodguard_config_flight_{:032x}",
            rand::random::<u128>()
        ));
        std::fs::create_dir(&directory).unwrap();
        let db = Db::open(&directory.join("core.db"), 2).unwrap();
        (directory, db)
    }

    async fn hold_config_connection(
        db: &Db,
    ) -> (
        std::sync::mpsc::Sender<()>,
        tokio::task::JoinHandle<Result<()>>,
    ) {
        let (entered, ready) = tokio::sync::oneshot::channel();
        let (release, blocked) = std::sync::mpsc::channel();
        let db = db.clone();
        let task = tokio::spawn(async move {
            db.with_conn(move |_| {
                entered.send(()).unwrap();
                blocked.recv_timeout(Duration::from_secs(15))?;
                Ok(())
            })
            .await
        });
        ready.await.unwrap();
        (release, task)
    }

    async fn poll_config_miss<F: Future>(mut call: Pin<&mut F>) {
        std::future::poll_fn(|cx| {
            assert!(call.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
    }

    #[tokio::test]
    async fn config_flight_shares_one_snapshot_and_compiled_config() {
        let probe = Arc::new(db::StartupProbe::default());
        let _probe = db::enter_startup_probe(Some(Arc::clone(&probe)));
        let (directory, db) = config_flight_database();
        db::patch_settings(&db, 42, Some(Some("guild!".into())), None, None)
            .await
            .unwrap();
        let versions = db::get_primary_versions(&db).await.unwrap();
        let cache = ConfigCache::new(versions.config, versions.config_revision);
        let (release_first, first) = hold_config_connection(&db).await;
        let (release_second, second) = hold_config_connection(&db).await;
        let before = probe.transactions();
        {
            let mut calls: Vec<_> = (0..32).map(|_| Box::pin(cache.get(&db, 42))).collect();
            for call in &mut calls {
                poll_config_miss(call.as_mut()).await;
            }
            release_first.send(()).unwrap();
            release_second.send(()).unwrap();
            let config = calls[0].as_mut().await.unwrap();
            assert_eq!(config.settings.prefix, "guild!");
            let mut reused = 1;
            for call in &mut calls[1..] {
                let loaded = call.as_mut().await.unwrap();
                reused += usize::from(Arc::ptr_eq(&config, &loaded));
            }
            assert_eq!(
                (probe.transactions() - before, reused),
                (1, 32),
                "all callers share one snapshot and compiled result"
            );
        }
        first.await.unwrap().unwrap();
        second.await.unwrap().unwrap();
        assert!(cache.loads.active.lock().is_empty());
        drop(db);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn config_flight_shares_one_expired_revalidation_and_existing_config() {
        let probe = Arc::new(db::StartupProbe::default());
        let _probe = db::enter_startup_probe(Some(Arc::clone(&probe)));
        let (directory, db) = config_flight_database();
        let versions = db::get_primary_versions(&db).await.unwrap();
        let cache = ConfigCache::new(versions.config, versions.config_revision);
        let original = cache.get(&db, 42).await.unwrap();
        assert!(cache.map.get(&42).unwrap().proof.is_some());
        let held = [
            hold_config_connection(&db).await,
            hold_config_connection(&db).await,
        ];
        tokio::time::advance(Duration::from_secs(16)).await;
        let before = probe.transactions();
        {
            let mut calls: Vec<_> = (0..32).map(|_| Box::pin(cache.get(&db, 42))).collect();
            for call in &mut calls {
                poll_config_miss(call.as_mut()).await;
            }
            for (release, task) in held {
                release.send(()).unwrap();
                task.await.unwrap().unwrap();
            }
            for call in calls {
                assert!(Arc::ptr_eq(&original, &call.await.unwrap()));
            }
        }
        assert_eq!(
            probe.transactions() - before,
            1,
            "one lightweight revalidation"
        );
        assert!(Arc::ptr_eq(&original, &cache.get(&db, 42).await.unwrap()));
        assert_eq!(probe.transactions() - before, 1, "fresh hit does no reads");
        assert!(cache.loads.active.lock().is_empty());
        drop(db);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn config_flight_other_guild_and_new_generation_do_not_wait_for_old_load() {
        let (directory, db) = config_flight_database();
        let separate_pool = Db::open(&directory.join("core.db"), 2).unwrap();
        let versions = db::get_primary_versions(&db).await.unwrap();
        let cache = ConfigCache::new(versions.config, versions.config_revision);
        let held = [
            hold_config_connection(&db).await,
            hold_config_connection(&db).await,
        ];
        let mut old_load = Box::pin(cache.get(&db, 42));
        let mut old_waiter = Box::pin(cache.get(&db, 42));
        poll_config_miss(old_load.as_mut()).await;
        poll_config_miss(old_waiter.as_mut()).await;

        let parallel = tokio::time::timeout(Duration::from_secs(10), async {
            let other_guild = cache.get(&separate_pool, 43).await.unwrap();
            assert!(Arc::ptr_eq(&other_guild, &cache.last_known(43).unwrap()));
            assert!(cache.last_known(42).is_none());

            db::patch_settings(
                &separate_pool,
                42,
                Some(Some("new guild!".into())),
                None,
                None,
            )
            .await
            .unwrap();
            let versions = db::get_primary_versions(&separate_pool).await.unwrap();
            cache.require_primary_revision(versions.config, versions.config_revision);
            assert!(cache.last_known(43).is_none());
            let new_generation = cache.get(&separate_pool, 42).await.unwrap();
            assert_eq!(new_generation.settings.prefix, "new guild!");
            let waiter = old_waiter.await.unwrap();
            assert!(Arc::ptr_eq(&new_generation, &waiter));
            new_generation
        })
        .await
        .expect(
            "unrelated guild, new generation and old waiter complete while the old load is held",
        );

        for (release, task) in held {
            release.send(()).unwrap();
            task.await.unwrap().unwrap();
        }
        let previous_caller = old_load.await.unwrap();
        assert_eq!(previous_caller.settings.prefix, "new guild!");
        assert_eq!(previous_caller.durable_version, parallel.durable_version);
        assert!(Arc::ptr_eq(&previous_caller, &parallel));
        assert!(cache.loads.active.lock().is_empty());
        drop((db, separate_pool));
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn primary_dispatch_poll_refreshes_after_unchanged_replica_observation() {
        let probe = Arc::new(db::StartupProbe::default());
        let _probe = db::enter_startup_probe(Some(Arc::clone(&probe)));
        let (directory, db) = config_flight_database();
        let writer = Db::open(&directory.join("core.db"), 2).unwrap();
        let guild = 42;
        let mut rule = db::get_rule(&writer, 0, "invite").await.unwrap().unwrap();
        rule.enabled = true;
        rule.dry_run = false;
        db::upsert_rule(&writer, guild as i64, "invite", &rule)
            .await
            .unwrap();

        let app = BotState::new(BotProcessConfig::default(), db).unwrap();
        let admitted = app.configs.get(&app.db, guild).await.unwrap();
        let recheck = || {
            crate::automod::recheck_live_rule(
                &app,
                guild,
                "invite",
                &admitted.rules["invite"],
                |_| true,
            )
        };
        let primary_version_statements = || {
            probe
                .primary_labels()
                .iter()
                .filter(|label| label.starts_with("db/bootstrap:"))
                .map(|label| probe.primary_statements(label))
                .sum::<u64>()
        };

        // With unchanged metadata, a replica poll has no reason to fall back to the primary.
        let before = primary_version_statements();
        assert!(recheck().await);
        assert!(
            primary_version_statements() > before,
            "dispatch must read the primary version even when the cached version is unchanged"
        );

        let stale = db::get_version_state(&app.db).await.unwrap();
        rule.enabled = false;
        db::upsert_rule(&writer, guild as i64, "invite", &rule)
            .await
            .unwrap();

        // The replica returns exactly what the bot previously observed.
        assert_eq!(
            app.reconcile_version_observation(false, stale)
                .await
                .unwrap(),
            (false, None)
        );
        assert!(Arc::ptr_eq(
            &admitted,
            &app.configs.last_known(guild).unwrap()
        ));

        assert!(!recheck().await);
        let current = app.configs.get(&app.db, guild).await.unwrap();
        assert!(current.durable_version > admitted.durable_version);
        assert!(!current.rules["invite"].enabled);

        drop((app, writer));
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[cfg(debug_assertions)]
    #[tokio::test]
    async fn config_flight_preserves_primary_retry_after_replica_mismatch() {
        let probe = Arc::new(db::StartupProbe::default());
        let _probe = db::enter_startup_probe(Some(Arc::clone(&probe)));
        let (directory, db) = config_flight_database();
        let reader = Db::open(&directory.join("core.db"), 2).unwrap();
        let stale = db::load_config_parts_with_version(&db, 42).await.unwrap();
        db::patch_settings(&reader, 42, Some(Some("primary!".into())), None, None)
            .await
            .unwrap();
        let versions = db::get_primary_versions(&reader).await.unwrap();
        assert!(stale.0 < versions.config);
        let cache = ConfigCache::new(versions.config, versions.config_revision);
        let held = [
            hold_config_connection(&db).await,
            hold_config_connection(&db).await,
        ];
        db.test_inject_next_config_snapshot(stale.clone());
        let mut owner = Box::pin(cache.get(&db, 42));
        poll_config_miss(owner.as_mut()).await;

        cache.invalidate();
        let published = cache.get(&reader, 42).await.unwrap();
        assert!(cache.map.get(&42).unwrap().proof.is_some());
        // An ordinary read would consume this stale snapshot instead of
        // verifying the published proof through the primary route.
        db.test_inject_next_config_snapshot(stale);
        let before = probe.transactions();
        for (release, task) in held {
            release.send(()).unwrap();
            task.await.unwrap().unwrap();
        }
        let verified = owner.await.unwrap();
        assert_eq!(verified.settings.prefix, "primary!");
        assert!(Arc::ptr_eq(&verified, &published));
        assert_eq!(
            probe.transactions() - before,
            2,
            "the caller verifies both the old and new generation on the primary"
        );
        drop((db, reader));
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn config_flight_invalidation_wakes_waiter_in_copied_cache() {
        let (directory, db) = config_flight_database();
        let reader = Db::open(&directory.join("core.db"), 2).unwrap();
        let versions = db::get_primary_versions(&db).await.unwrap();
        let cache = ConfigCache::new(versions.config, versions.config_revision);
        let copied = Arc::new(cache.clone());
        let held = [
            hold_config_connection(&db).await,
            hold_config_connection(&db).await,
        ];
        let mut old_owner = Box::pin(copied.get(&db, 42));
        poll_config_miss(old_owner.as_mut()).await;

        let (joined, ready) = tokio::sync::oneshot::channel();
        let waiter = tokio::spawn({
            let copied = Arc::clone(&copied);
            let reader = reader.clone();
            async move {
                let mut call = Box::pin(copied.get(&reader, 42));
                poll_config_miss(call.as_mut()).await;
                joined.send(()).unwrap();
                call.await
            }
        });
        ready.await.unwrap();
        assert!(!waiter.is_finished());
        assert_eq!(
            copied
                .loads
                .active
                .lock()
                .values()
                .next()
                .unwrap()
                .receiver_count(),
            1
        );

        db::patch_settings(&reader, 42, Some(Some("updated!".into())), None, None)
            .await
            .unwrap();
        cache.require_version(db::get_primary_versions(&reader).await.unwrap().config);
        let config = tokio::time::timeout(Duration::from_secs(5), waiter)
            .await
            .expect("invalidation wakes a copied waiter while its old owner is held")
            .unwrap()
            .unwrap();
        assert_eq!(config.settings.prefix, "updated!");
        assert!(cache.last_known(42).is_none());
        let original = cache.get(&reader, 42).await.unwrap();
        assert!(!Arc::ptr_eq(&config, &original));

        for (release, task) in held {
            release.send(()).unwrap();
            task.await.unwrap().unwrap();
        }
        let late = old_owner.await.unwrap();
        assert!(Arc::ptr_eq(&late, &config));
        assert!(copied.loads.active.lock().is_empty());
        drop((db, reader));
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn config_flight_cancelled_owner_releases_waiter() {
        let (directory, db) = config_flight_database();
        let versions = db::get_primary_versions(&db).await.unwrap();
        let cache = ConfigCache::new(versions.config, versions.config_revision);
        let held = [
            hold_config_connection(&db).await,
            hold_config_connection(&db).await,
        ];
        let mut owner = Box::pin(cache.get(&db, 42));
        let mut waiter = Box::pin(cache.get(&db, 42));
        poll_config_miss(owner.as_mut()).await;
        poll_config_miss(waiter.as_mut()).await;
        drop(owner);
        assert!(cache.loads.active.lock().is_empty());

        for (release, task) in held {
            release.send(()).unwrap();
            task.await.unwrap().unwrap();
        }
        let config = waiter.await.unwrap();
        assert!(Arc::ptr_eq(&config, &cache.last_known(42).unwrap()));
        assert!(cache.loads.active.lock().is_empty());
        drop(db);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn config_flight_shares_one_failed_snapshot_without_caching_the_error() {
        let probe = Arc::new(db::StartupProbe::default());
        let _probe = db::enter_startup_probe(Some(Arc::clone(&probe)));
        let (directory, db) = config_flight_database();
        assert_config_flight_shares_one_failed_snapshot(directory, db, &probe).await;
    }

    #[cfg(debug_assertions)]
    #[tokio::test]
    async fn config_flight_shares_one_primary_failure_after_replica_mismatch() {
        let probe = Arc::new(db::StartupProbe::default());
        let _probe = db::enter_startup_probe(Some(Arc::clone(&probe)));
        let (directory, db) = config_flight_database();
        let (version, _revision, parts) =
            db::load_config_parts_with_version(&db, 42).await.unwrap();
        db.test_inject_next_config_snapshot((version, "old revision".into(), parts));
        assert_config_flight_shares_one_failed_snapshot(directory, db, &probe).await;
    }

    async fn assert_config_flight_shares_one_failed_snapshot(
        directory: std::path::PathBuf,
        db: Db,
        probe: &db::StartupProbe,
    ) {
        let versions = db::get_primary_versions(&db).await.unwrap();
        let cache = ConfigCache::new(versions.config, versions.config_revision);
        // Start the new generation before its invalidation signal arrives.
        cache.version.fetch_add(1, Ordering::Relaxed);
        db.with_conn(|conn| {
            let tx = conn.transaction_immediate()?;
            tx.execute_batch_bounded("ALTER TABLE rules RENAME TO held_rules", 65_536)?;
            tx.commit()
        })
        .await
        .unwrap();
        let held = [
            hold_config_connection(&db).await,
            hold_config_connection(&db).await,
        ];
        let before = probe.transactions();
        {
            let mut calls: Vec<_> = (0..32).map(|_| Box::pin(cache.get(&db, 42))).collect();
            for call in &mut calls {
                poll_config_miss(call.as_mut()).await;
            }
            // Every waiter has joined the new generation. The delayed signal
            // must not detach them from the error that flight is about to send.
            cache.invalidated.send_replace(());
            for (release, task) in held {
                release.send(()).unwrap();
                task.await.unwrap().unwrap();
            }
            for call in calls {
                let Err(error) = call.await else {
                    panic!("a missing config table should fail all joined calls");
                };
                assert!(format!("{error:#}").contains("no such table: rules"));
            }
        }
        assert_eq!(probe.transactions() - before, 1, "one failed snapshot");
        assert!(cache.last_known(42).is_none());
        assert!(cache.loads.active.lock().is_empty());
        assert!(cache.get(&db, 42).await.is_err());
        assert_eq!(
            probe.transactions() - before,
            2,
            "a later caller starts a fresh snapshot during the outage"
        );

        db.with_conn(|conn| {
            let tx = conn.transaction_immediate()?;
            tx.execute_batch_bounded("ALTER TABLE held_rules RENAME TO rules", 65_536)?;
            tx.commit()
        })
        .await
        .unwrap();
        let config = cache.get(&db, 42).await.unwrap();
        assert!(Arc::ptr_eq(&config, &cache.last_known(42).unwrap()));
        assert!(cache.loads.active.lock().is_empty());
        drop(db);
        std::fs::remove_dir_all(directory).unwrap();
    }

    fn colliding_ban_subjects(shards: usize) -> (u64, u64) {
        let guild = 10u64;
        let left = 55u64;
        let left_shard = gateway_ban_flight_index(guild, left, shards);
        let right = (1..20_000u64)
            .find(|user| {
                *user != left && gateway_ban_flight_index(guild, *user, shards) == left_shard
            })
            .expect("two synthetic users share a flight stripe");
        (left, right)
    }

    #[tokio::test]
    async fn same_stripe_member_does_not_gate_the_other_members_audit() {
        let (left, right) = colliding_ban_subjects(256);
        assert_eq!(
            gateway_ban_flight_index(10, left, 256),
            gateway_ban_flight_index(10, right, 256)
        );
        let audit = 1_212_912_186_163_200_001i64;
        let directory = std::env::temp_dir().join(format!(
            "shared_stripe_audit_{:032x}",
            rand::random::<u128>()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let app = BotState::new(
            Default::default(),
            Db::open(&directory.join("core.db"), 2).unwrap(),
        )
        .unwrap();
        let scope = db::enroll_guild(&app.db, 10, 100).await.unwrap().unwrap();
        for user in [left, right] {
            db::record_gateway_ban(
                &app.db,
                Some(scope.clone()),
                db::GatewayBanInput {
                    user_id: user as i64,
                    user_name: None,
                    user_display_name: None,
                    occurred_at: Some("2024-03-01T00:00:00Z"),
                    owned_by_bot: false,
                    operation_id: None,
                    member_was_banned: false,
                },
            )
            .await
            .unwrap();
        }
        let other = Some(app.begin_gateway_ban_observation(10, left).await);
        app.queue_gateway_manual_ban_audit_entry(10, right, audit);
        assert!(
            app.reconcile_gateway_manual_ban_audit_entry(Some(scope.clone()), 10, right, audit)
                .await
                .unwrap()
        );
        app.drop_gateway_manual_ban_audit_entry(10, right, audit);
        let right_events = db::query_enrolled_events(
            &app.db,
            scope.clone(),
            Some("member_ban"),
            Some(right as i64),
            20,
        )
        .await
        .unwrap();
        assert!(right_events.iter().any(|event| {
            event
                .data
                .as_deref()
                .is_some_and(|data| data.contains(&audit.to_string()))
        }));
        app.queue_gateway_manual_ban_audit_entry(10, left, audit);
        assert!(
            !app.reconcile_gateway_manual_ban_audit_entry(Some(scope.clone()), 10, left, audit)
                .await
                .unwrap()
        );
        assert_eq!(
            app.pending_gateway_manual_ban_audit_entries(10, left),
            vec![audit]
        );
        if let Some(other) = other {
            other.finish().await;
        }
        drop(app);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn cancelled_saved_ban_retries_its_queued_audit_after_release() {
        let directory = std::env::temp_dir().join(format!(
            "cancelled_saved_ban_{:032x}",
            rand::random::<u128>()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let app = BotState::new(
            Default::default(),
            Db::open(&directory.join("core.db"), 2).unwrap(),
        )
        .unwrap();
        let scope = db::enroll_guild(&app.db, 10, 100).await.unwrap().unwrap();
        let mut observation = app.begin_gateway_ban_observation(10, 55).await;
        observation.enrollment = Some(scope.clone());
        // A post-startup audit, distinct from the process's uncertainty cutoff.
        observation.observed += chrono::Duration::seconds(1);
        let audit = audit_id_at(observation.observed.timestamp_millis());
        db::record_gateway_ban_with_audit(
            &app.db,
            Some(scope.clone()),
            db::GatewayBanInput {
                user_id: 55,
                user_name: None,
                user_display_name: None,
                occurred_at: Some(&observation.observed.to_rfc3339()),
                owned_by_bot: false,
                operation_id: None,
                member_was_banned: false,
            },
            db::GatewayBanAuditEntries::Observed {
                pending: vec![],
                audit_after_ms: observation.audit_after_ms(),
            },
        )
        .await
        .unwrap();
        app.queue_gateway_manual_ban_audit_entry(10, 55, audit);
        assert!(
            !app.reconcile_gateway_manual_ban_audit_entry(Some(scope.clone()), 10, 55, audit,)
                .await
                .unwrap()
        );
        {
            let finish = observation.finish();
            tokio::pin!(finish);
            tokio::select! {
                biased;
                _ = &mut finish => panic!("audit matched before its window closed"),
                _ = std::future::ready(()) => {}
            }
            // Cancel after release while the detached retry waits for the window.
        }
        tokio::time::timeout(Duration::from_secs(8), async {
            while !app
                .pending_gateway_manual_ban_audit_entries(10, 55)
                .is_empty()
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("release must retry without another gateway event");
        assert!(
            db::gateway_manual_ban_audit_entry_is_known(&app.db, Some(scope), 10, 55, audit,)
                .await
                .unwrap()
        );
        drop(app);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn cleared_audit_cannot_reconcile_a_later_ban() {
        for requeue in [false, true] {
            let directory =
                std::env::temp_dir().join(format!("cleared_audit_{:032x}", rand::random::<u128>()));
            std::fs::create_dir_all(&directory).unwrap();
            let app = BotState::new(
                Default::default(),
                Db::open(&directory.join("core.db"), 2).unwrap(),
            )
            .unwrap();
            let scope = db::enroll_guild(&app.db, 10, 100).await.unwrap().unwrap();
            let observed = app.gateway_ban_now() + chrono::Duration::seconds(1);
            let audit = audit_id_at(observed.timestamp_millis());
            app.queue_gateway_manual_ban_audit_entry(10, 55, audit);
            let reconcile =
                app.reconcile_gateway_manual_ban_audit_entry(Some(scope.clone()), 10, 55, audit);
            tokio::pin!(reconcile);
            tokio::select! {
                biased;
                _ = &mut reconcile => panic!("audit must wait for its match window"),
                _ = std::future::ready(()) => {}
            }
            // Unban removes the pending audit while its pass is asleep.
            app.clear_gateway_manual_ban_audit_entries(10, 55);
            if requeue {
                // A replay must not revive the old pass's captured work.
                app.queue_gateway_manual_ban_audit_entry(10, 55, audit);
            }
            db::record_gateway_ban(
                &app.db,
                Some(scope.clone()),
                db::GatewayBanInput {
                    user_id: 55,
                    user_name: None,
                    user_display_name: None,
                    occurred_at: Some(&observed.to_rfc3339()),
                    owned_by_bot: false,
                    operation_id: None,
                    member_was_banned: false,
                },
            )
            .await
            .unwrap();
            assert!(
                !reconcile.await.unwrap(),
                "cleared pass must not bind a later ban"
            );
            assert!(
                !db::gateway_manual_ban_audit_entry_is_known(
                    &app.db,
                    Some(scope.clone()),
                    10,
                    55,
                    audit,
                )
                .await
                .unwrap()
            );
            if requeue {
                assert!(
                    app.reconcile_gateway_manual_ban_audit_entry(Some(scope), 10, 55, audit,)
                        .await
                        .unwrap(),
                    "fresh replay remains eligible"
                );
            }
            std::fs::remove_dir_all(directory).unwrap();
        }
    }

    #[tokio::test]
    async fn transient_audit_failure_retries_until_recovery_clear_or_expiry() {
        for outcome in ["recover", "clear", "expire"] {
            let directory =
                std::env::temp_dir().join(format!("audit_retry_{:032x}", rand::random::<u128>()));
            std::fs::create_dir_all(&directory).unwrap();
            let app = BotState::new(
                Default::default(),
                Db::open(&directory.join("core.db"), 2).unwrap(),
            )
            .unwrap();
            let scope = db::enroll_guild(&app.db, 10, 100).await.unwrap().unwrap();
            let audit = 1_212_912_186_163_200_001;
            db::record_gateway_ban(
                &app.db,
                Some(scope.clone()),
                db::GatewayBanInput {
                    user_id: 55,
                    user_name: None,
                    user_display_name: None,
                    occurred_at: Some("2024-03-01T00:00:00Z"),
                    owned_by_bot: false,
                    operation_id: None,
                    member_was_banned: false,
                },
            )
            .await
            .unwrap();
            app.queue_gateway_manual_ban_audit_entry(10, 55, audit);
            let retry_slot = Arc::clone(
                &app.gateway_manual_ban_audit_entries.lock().entries[&(10, 55)][0].retrying,
            );
            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let blocker = {
                let app = Arc::clone(&app);
                tokio::spawn(async move {
                    app.db
                        .with_conn(move |conn| {
                            let tx = conn.transaction_immediate()?;
                            let _ = entered_tx.send(());
                            let _ = release_rx.recv_timeout(Duration::from_secs(15));
                            tx.commit()
                        })
                        .await
                        .unwrap();
                })
            };
            entered_rx.await.unwrap();
            // With the writer checked out, this is the other connection in the two-slot pool.
            app.db
                .with_conn(|conn| conn.execute_batch("PRAGMA busy_timeout=0"))
                .await
                .unwrap();
            let callback = {
                let app = Arc::clone(&app);
                let scope = scope.clone();
                tokio::spawn(async move {
                    crate::handlers::reconcile_pending_gateway_ban_audits(
                        &app,
                        Some(scope),
                        10,
                        55,
                    )
                    .await;
                })
            };
            // Keep the actual writer locked until SQLite fails and the callback owns the retry.
            tokio::time::timeout(Duration::from_secs(6), retry_slot.claimed.notified())
                .await
                .expect("SQLite busy must establish the retry owner");
            assert!(!callback.is_finished());
            if outcome == "expire" {
                tokio::time::pause();
                tokio::time::advance(GATEWAY_MANUAL_BAN_AUDIT_TTL).await;
                tokio::time::resume();
            }
            if outcome == "clear" {
                app.clear_gateway_manual_ban_audit_entries(10, 55);
                app.queue_gateway_manual_ban_audit_entry(10, 55, audit);
            }
            release_tx.send(()).unwrap();
            blocker.await.unwrap();
            tokio::time::timeout(Duration::from_secs(8), callback)
                .await
                .unwrap()
                .unwrap();
            let known = db::gateway_manual_ban_audit_entry_is_known(
                &app.db,
                Some(scope.clone()),
                10,
                55,
                audit,
            )
            .await
            .unwrap();
            assert_eq!(known, outcome == "recover", "{outcome}");
            if outcome == "clear" {
                assert_eq!(
                    app.pending_gateway_manual_ban_audit_entries(10, 55),
                    vec![audit]
                );
                assert!(
                    app.reconcile_gateway_manual_ban_audit_entry(Some(scope), 10, 55, audit)
                        .await
                        .unwrap()
                );
            } else {
                assert!(
                    app.pending_gateway_manual_ban_audit_entries(10, 55)
                        .is_empty()
                );
            }
            drop(app);
            std::fs::remove_dir_all(directory).unwrap();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn cancelled_audit_callback_reconciles_without_another_event() {
        let directory =
            std::env::temp_dir().join(format!("cancelled_audit_{:032x}", rand::random::<u128>()));
        std::fs::create_dir_all(&directory).unwrap();
        let app = BotState::new(
            Default::default(),
            Db::open(&directory.join("core.db"), 2).unwrap(),
        )
        .unwrap();
        let scope = db::enroll_guild(&app.db, 10, 100).await.unwrap().unwrap();
        let mut observation = app.begin_gateway_ban_observation(10, 55).await;
        observation.enrollment = Some(scope.clone());
        observation.observed += chrono::Duration::seconds(1);
        let audit = audit_id_at(observation.observed.timestamp_millis());
        db::record_gateway_ban(
            &app.db,
            Some(scope.clone()),
            db::GatewayBanInput {
                user_id: 55,
                user_name: None,
                user_display_name: None,
                occurred_at: Some(&observation.observed.to_rfc3339()),
                owned_by_bot: false,
                operation_id: None,
                member_was_banned: false,
            },
        )
        .await
        .unwrap();
        // The observation's retry has already completed with an empty queue.
        observation.finish().await;
        {
            let callback = crate::handlers::reconcile_received_gateway_ban_audit(
                &app,
                Some(scope.clone()),
                10,
                55,
                audit,
                db::GatewayBanAuditAttribution {
                    moderator_id: 77,
                    moderator_name: Some("moderator".to_owned()),
                    reason: "manual ban".to_owned(),
                },
            );
            tokio::pin!(callback);
            tokio::select! {
                biased;
                _ = &mut callback => panic!("audit must wait for its match window"),
                _ = std::future::ready(()) => {}
            }
            // Dropping the callback must leave its queued reconciliation running.
        }
        tokio::time::timeout(Duration::from_secs(8), async {
            while !app
                .pending_gateway_manual_ban_audit_entries(10, 55)
                .is_empty()
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("audit callback cancellation must not strand its audit");
        assert!(
            db::gateway_manual_ban_audit_entry_is_known(&app.db, Some(scope), 10, 55, audit,)
                .await
                .unwrap()
        );
        drop(app);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn audit_waits_for_delayed_callbacks_before_matching_an_older_ban() {
        let directory =
            std::env::temp_dir().join(format!("audit_window_{:032x}", rand::random::<u128>()));
        std::fs::create_dir_all(&directory).unwrap();
        let app = BotState::new(
            Default::default(),
            Db::open(&directory.join("core.db"), 2).unwrap(),
        )
        .unwrap();
        let scope = db::enroll_guild(&app.db, 10, 100).await.unwrap().unwrap();
        let observed = app.gateway_ban_now();
        let audit = audit_id_at(observed.timestamp_millis());
        // Delayed delivery of the older callback made its saved observation
        // fall inside the newer action's audit window.
        db::record_gateway_ban(
            &app.db,
            Some(scope.clone()),
            db::GatewayBanInput {
                user_id: 55,
                user_name: None,
                user_display_name: None,
                occurred_at: Some(&observed.to_rfc3339()),
                owned_by_bot: false,
                operation_id: None,
                member_was_banned: false,
            },
        )
        .await
        .unwrap();
        app.queue_gateway_manual_ban_audit_entry(10, 55, audit);
        let reconcile = {
            let app = Arc::clone(&app);
            let scope = scope.clone();
            tokio::spawn(async move {
                app.reconcile_gateway_manual_ban_audit_entry(Some(scope), 10, 55, audit)
                    .await
                    .unwrap()
            })
        };
        // Paused time ends this wait only once the pass is idle in its match window.
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            !reconcile.is_finished(),
            "reconciliation must wait for delayed callbacks"
        );
        assert!(
            !db::gateway_manual_ban_audit_entry_is_known(
                &app.db,
                Some(scope.clone()),
                10,
                55,
                audit
            )
            .await
            .unwrap(),
            "an open match window must not permanently select the older ban"
        );
        let mut later = app.begin_gateway_ban_observation(10, 55).await;
        later.enrollment = Some(scope.clone());
        assert!(later.observed.timestamp_millis() - observed.timestamp_millis() <= 5_000);
        db::record_gateway_ban_with_audit(
            &app.db,
            Some(scope.clone()),
            db::GatewayBanInput {
                user_id: 55,
                user_name: None,
                user_display_name: None,
                occurred_at: Some(&later.observed.to_rfc3339()),
                owned_by_bot: false,
                operation_id: None,
                member_was_banned: true,
            },
            db::GatewayBanAuditEntries::Observed {
                pending: vec![],
                audit_after_ms: later.audit_after_ms(),
            },
        )
        .await
        .unwrap();
        later.finish().await;
        assert!(!reconcile.await.unwrap());
        assert!(
            !db::gateway_manual_ban_audit_entry_is_known(&app.db, Some(scope), 10, 55, audit)
                .await
                .unwrap()
        );
        assert_eq!(
            app.pending_gateway_manual_ban_audit_entries(10, 55),
            vec![audit]
        );
        drop(app);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn sql_stall_does_not_delay_ban_observation_or_lose_attribution() {
        let directory =
            std::env::temp_dir().join(format!("sql_flight_stall_{:032x}", rand::random::<u128>()));
        std::fs::create_dir_all(&directory).unwrap();
        let app = BotState::new(
            Default::default(),
            Db::open(&directory.join("core.db"), 2).unwrap(),
        )
        .unwrap();
        let scope = db::enroll_guild(&app.db, 10, 100).await.unwrap().unwrap();
        let old_time = chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        db::record_gateway_ban(
            &app.db,
            Some(scope.clone()),
            db::GatewayBanInput {
                user_id: 55,
                user_name: None,
                user_display_name: None,
                occurred_at: Some(&old_time.to_rfc3339()),
                owned_by_bot: false,
                operation_id: None,
                member_was_banned: false,
            },
        )
        .await
        .unwrap();
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let blocker = {
            let app = Arc::clone(&app);
            tokio::spawn(async move {
                app.db
                    .with_conn(move |conn| {
                        let tx = conn.transaction_immediate()?;
                        let _ = entered_tx.send(());
                        let _ = release_rx.recv_timeout(Duration::from_secs(15));
                        tx.commit()
                    })
                    .await
            })
        };
        entered_rx.await.unwrap();
        let (sql_entered, sql_started) = tokio::sync::oneshot::channel();
        let (resume_sql, wait_for_observation) = std::sync::mpsc::channel();
        // The writer owns the other pool connection. SQLite calls this while
        // preparing the reconciliation transaction on the remaining connection.
        app.db
            .with_conn(move |conn| {
                conn.on_next_transaction_for_test(move || {
                    let _ = sql_entered.send(());
                    let _ = wait_for_observation.recv();
                })
            })
            .await
            .unwrap();
        app.queue_gateway_manual_ban_audit_entry(10, 55, audit_id_at(old_time.timestamp_millis()));
        let retry_slot =
            Arc::clone(&app.gateway_manual_ban_audit_entries.lock().entries[&(10, 55)][0].retrying);
        let reconciliation = {
            let app = Arc::clone(&app);
            let scope = scope.clone();
            tokio::spawn(async move {
                app.reconcile_gateway_manual_ban_audit_entry(
                    Some(scope),
                    10,
                    55,
                    audit_id_at(old_time.timestamp_millis()),
                )
                .await
            })
        };
        tokio::time::timeout(Duration::from_secs(1), sql_started)
            .await
            .expect("SQLite must enter the reconciliation transaction")
            .unwrap();
        let mut observation = tokio::time::timeout(
            Duration::from_secs(1),
            tokio::task::spawn_blocking({
                let app = Arc::clone(&app);
                move || {
                    tokio::runtime::Handle::current()
                        .block_on(app.begin_gateway_ban_observation(10, 55))
                }
            }),
        )
        .await
        .expect("SQL must not hold the callback registration lock")
        .unwrap();
        resume_sql.send(()).unwrap();
        observation.enrollment = Some(scope.clone());
        let audit = audit_id_at(observation.observed.timestamp_millis());
        tokio::time::pause();
        tokio::time::advance(Duration::from_millis(5_200)).await;
        tokio::time::resume();
        assert!(app.gateway_ban_now_ms() - observation.observed.timestamp_millis() > 5_000);
        tokio::time::timeout(Duration::from_secs(6), retry_slot.claimed.notified())
            .await
            .expect("stalled reconciliation must acquire its retry");
        release_tx.send(()).unwrap();
        blocker.await.unwrap().unwrap();
        db::record_gateway_ban_with_audit(
            &app.db,
            Some(scope.clone()),
            db::GatewayBanInput {
                user_id: 55,
                user_name: None,
                user_display_name: None,
                occurred_at: Some(&observation.observed.to_rfc3339()),
                owned_by_bot: false,
                operation_id: None,
                member_was_banned: true,
            },
            db::GatewayBanAuditEntries::Observed {
                pending: vec![],
                audit_after_ms: observation.audit_after_ms(),
            },
        )
        .await
        .unwrap();
        app.queue_attributed_gateway_manual_ban_audit_entry(
            10,
            55,
            audit,
            db::GatewayBanAuditAttribution {
                moderator_id: 77,
                moderator_name: Some("moderator".into()),
                reason: "manual reason".into(),
            },
        );
        observation.finish().await;
        // A busy-error retry now waits for the active observation to finish.
        // Join only after releasing it, preserving the original arrival time.
        let _ = tokio::time::timeout(Duration::from_secs(8), reconciliation)
            .await
            .expect("reconciliation must finish after the observation releases")
            .unwrap();
        let rows = db::list_enrolled_bans(&app.db, scope, 10).await.unwrap();
        let row = rows.iter().find(|row| row.active).unwrap();
        assert_eq!(row.moderator_id, Some(77));
        assert_eq!(row.moderator_name.as_deref(), Some("moderator"));
        assert_eq!(row.reason.as_deref(), Some("manual reason"));
        drop(app);
        std::fs::remove_dir_all(directory).unwrap();
    }

    fn users_on_one_stripe(shards: usize, count: usize) -> Vec<u64> {
        let mut users = Vec::with_capacity(count);
        let mut stripe = None;
        for user in 1..1_000_000u64 {
            let index = gateway_ban_flight_index(10, user, shards);
            if stripe.is_none() || stripe == Some(index) {
                stripe = Some(index);
                users.push(user);
                if users.len() == count {
                    return users;
                }
            }
        }
        panic!("not enough synthetic users on one flight stripe");
    }

    fn audit_id_at(ms: i64) -> i64 {
        (ms - 1_420_070_400_000) << 22
    }

    #[tokio::test]
    async fn invalidated_observation_releases_without_fencing_new_membership_or_other_users() {
        for captured in [false, true] {
            let users = users_on_one_stripe(256, 2);
            let directory = std::env::temp_dir()
                .join(format!("retired_ban_owner_{:032x}", rand::random::<u128>()));
            std::fs::create_dir_all(&directory).unwrap();
            let app = BotState::new(
                Default::default(),
                Db::open(&directory.join("core.db"), 2).unwrap(),
            )
            .unwrap();
            let old = db::enroll_guild(&app.db, 10, 100).await.unwrap().unwrap();
            let base = 1_700_000_000_000;
            app.gateway_ban_flight(10, users[0]).lock().started_at_ms = base - 1;
            let mut observation = app.begin_gateway_ban_observation(10, users[0]).await;
            observation.observed = chrono::DateTime::from_timestamp_millis(base + 1_000).unwrap();
            observation.enrollment = captured.then_some(old);
            db::retire_guild_enrollment(&app.db, 10, 100).await.unwrap();
            let current = db::enroll_guild(&app.db, 10, 200).await.unwrap().unwrap();
            // The retained owner only gives up ordinary work when membership is
            // invalid. Neither captured nor uncaptured exits start a new writer.
            drop(observation);
            assert!(
                app.gateway_ban_flight(10, users[0])
                    .lock()
                    .subjects
                    .is_empty()
            );
            for user in &users {
                let observation = app.begin_gateway_ban_observation(10, *user).await;
                let cutoff = observation.audit_after_ms();
                assert!(
                    cutoff < base,
                    "old work must not seed this membership or stripe"
                );
                db::record_gateway_ban_with_audit(
                    &app.db,
                    Some(current.clone()),
                    db::GatewayBanInput {
                        user_id: *user as i64,
                        user_name: None,
                        user_display_name: None,
                        occurred_at: Some(
                            &chrono::DateTime::from_timestamp_millis(base)
                                .unwrap()
                                .to_rfc3339(),
                        ),
                        owned_by_bot: false,
                        operation_id: None,
                        member_was_banned: false,
                    },
                    db::GatewayBanAuditEntries::Observed {
                        pending: vec![],
                        audit_after_ms: cutoff,
                    },
                )
                .await
                .unwrap();
                observation.finish().await;
                let audit = audit_id_at(base);
                app.queue_gateway_manual_ban_audit_entry(10, *user, audit);
                assert!(
                    app.reconcile_gateway_manual_ban_audit_entry(
                        Some(current.clone()),
                        10,
                        *user,
                        audit
                    )
                    .await
                    .unwrap()
                );
            }
            assert!(
                app.gateway_ban_flight(10, users[0])
                    .lock()
                    .subjects
                    .is_empty()
            );
            drop(app);
            std::fs::remove_dir_all(directory).unwrap();
        }
    }

    #[tokio::test]
    async fn active_ban_subjects_remain_independent_above_the_old_capacity() {
        let users = users_on_one_stripe(256, 65);
        let stripe = gateway_ban_flight_index(10, users[0], 256);
        let directory =
            std::env::temp_dir().join(format!("stripe_active_cap_{:032x}", rand::random::<u128>()));
        std::fs::create_dir_all(&directory).unwrap();
        let app = BotState::new(
            Default::default(),
            Db::open(&directory.join("core.db"), 2).unwrap(),
        )
        .unwrap();
        let scope = db::enroll_guild(&app.db, 10, 100).await.unwrap().unwrap();
        let at_ms = 1_700_000_000_000;
        let at = chrono::DateTime::from_timestamp_millis(at_ms)
            .unwrap()
            .to_rfc3339();
        let audit = audit_id_at(at_ms);
        for user in &users {
            db::record_gateway_ban(
                &app.db,
                Some(scope.clone()),
                db::GatewayBanInput {
                    user_id: *user as i64,
                    user_name: None,
                    user_display_name: None,
                    occurred_at: Some(&at),
                    owned_by_bot: false,
                    operation_id: None,
                    member_was_banned: false,
                },
            )
            .await
            .unwrap();
        }
        let mut held = Vec::with_capacity(users.len());
        for user in &users {
            held.push(app.begin_gateway_ban_observation(10, *user).await);
        }
        {
            let flight = app.gateway_ban_flights[stripe].lock();
            assert!(flight.subjects.len() == 65);
            for user in &users {
                assert!(
                    flight
                        .subjects
                        .get(&(10, *user))
                        .is_some_and(|subject| subject.active > 0),
                    "{user}"
                );
            }
        }
        for user in &users {
            app.queue_gateway_manual_ban_audit_entry(10, *user, audit);
            assert!(
                !app.reconcile_gateway_manual_ban_audit_entry(
                    Some(scope.clone()),
                    10,
                    *user,
                    audit
                )
                .await
                .unwrap(),
                "{user}"
            );
        }
        for (user, observation) in users.iter().zip(held) {
            observation.finish().await;
            assert!(
                app.reconcile_gateway_manual_ban_audit_entry(Some(scope.clone()), 10, *user, audit)
                    .await
                    .unwrap(),
                "the eligible audit must match after releasing user {user}"
            );
        }
        drop(app);
        std::fs::remove_dir_all(directory).unwrap();
    }

    use crate::config::BotProcessConfig;
    use crate::db::{self, Db, DbOpenOptions};
    use crate::types::GuildSettings;

    #[test]
    fn overlapping_ban_observations_remain_contested_until_last_owner_finishes() {
        let tmp = std::env::temp_dir().join(format!(
            "jmodguard_ban_owners_{:032x}.db",
            rand::random::<u128>()
        ));
        let db = Db::open_with(DbOpenOptions {
            read_only: false,
            path: tmp.clone(),
            url: String::new(),
            token: String::new(),
            pool_size: 2,
            migrate: true,
            default_prefix: "!".into(),
            retention_days: 7,
        })
        .unwrap();
        let app = BotState::new(BotProcessConfig::default(), db).unwrap();
        assert!(!app.begin_ban_observation(10, 20));
        assert!(app.begin_ban_observation(10, 20));
        app.end_ban_observation(10, 20);
        assert!(app.begin_ban_observation(10, 20));
        app.end_ban_observation(10, 20);
        app.end_ban_observation(10, 20);
        assert!(!app.begin_ban_observation(10, 20));
        app.end_ban_observation(10, 20);
        drop(app);
        let _ = std::fs::remove_file(&tmp);
        let _ = std::fs::remove_file(format!("{}-wal", tmp.display()));
        let _ = std::fs::remove_file(format!("{}-shm", tmp.display()));
        crate::tenant::remove_sidecars(&tmp);
    }

    #[test]
    fn failed_member_observations_remain_queued_until_the_same_generation_is_acknowledged() {
        let mut gaps = PendingMemberGaps::default();
        gaps.remember(
            42,
            Some("enrollment-a".into()),
            Some(7),
            "member join persistence unavailable",
        );
        let first = gaps.snapshot(42).pop().expect("queued gap");
        gaps.remember(
            42,
            Some("enrollment-a".into()),
            Some(8),
            "member departure persistence unavailable",
        );
        gaps.acknowledge(&first);
        let current = gaps.snapshot(42).pop().expect("newer failure retained");
        assert_eq!(
            current.users,
            vec![
                (7, db::guild_data::MemberVerifyKind::Member),
                (8, db::guild_data::MemberVerifyKind::Member)
            ]
        );
        gaps.acknowledge(&current);
        assert!(gaps.snapshot(42).is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn gateway_case_suppressions_are_scoped_consumed_and_bounded() {
        let mut suppressions = GatewayCaseSuppressions::default();
        suppressions.insert(GatewayCaseAction::Ban, 10, 20, None);
        assert!(!suppressions.remove(GatewayCaseAction::Unban, 10, 20));
        assert!(suppressions.remove(GatewayCaseAction::Ban, 10, 20));
        assert!(!suppressions.remove(GatewayCaseAction::Ban, 10, 20));

        suppressions.entries.insert(
            0,
            GatewayCaseEntry {
                action: GatewayCaseAction::Ban,
                guild: 30,
                user: 40,
                operation_id: None,
                expires: tokio::time::Instant::now().into_std() - Duration::from_secs(1),
                released: Arc::new(SuppressionRelease::default()),
            },
        );
        suppressions.insert(GatewayCaseAction::Unban, 30, 40, None);
        assert!(!suppressions.remove(GatewayCaseAction::Ban, 30, 40));
        assert!(suppressions.remove(GatewayCaseAction::Unban, 30, 40));

        for user in 1..=(MAX_GATEWAY_CASE_SUPPRESSIONS as u64 + 1) {
            suppressions.insert(GatewayCaseAction::Ban, 50, user, None);
        }
        assert_eq!(suppressions.entries.len(), MAX_GATEWAY_CASE_SUPPRESSIONS);
    }

    #[test]
    fn consumed_ban_echo_stays_owned_until_cleared() {
        let mut suppressions = GatewayCaseSuppressions::default();
        suppressions.insert(GatewayCaseAction::Ban, 10, 20, Some("attempt-a".into()));
        assert!(suppressions.remove(GatewayCaseAction::Ban, 10, 20));
        assert_eq!(
            suppressions.ban_echo_operation(10, 20),
            Some(Some("attempt-a".into()))
        );
        assert!(suppressions.ban_echo_operation(10, 20).is_some());
        assert!(suppressions.ban_echo_operation(10, 21).is_none());
        suppressions.insert(GatewayCaseAction::Unban, 10, 21, None);
        assert!(suppressions.remove(GatewayCaseAction::Unban, 10, 21));
        assert!(suppressions.ban_echo_operation(10, 21).is_none());
        suppressions.clear_ban_echo(10, 20);
        assert!(suppressions.ban_echo_operation(10, 20).is_none());
    }

    #[test]
    fn unban_preserves_pending_ban_dispatches_for_its_member() {
        let mut s = GatewayCaseSuppressions::default();
        let old = s.insert(GatewayCaseAction::Ban, 10, 20, Some("old-attempt".into()));
        assert!(s.remove(GatewayCaseAction::Ban, 10, 20));
        // The next dispatch can start before the preceding unban callback.
        s.insert(GatewayCaseAction::Ban, 10, 20, Some("new-attempt".into()));
        s.insert(GatewayCaseAction::Unban, 10, 20, None);
        s.insert(GatewayCaseAction::Ban, 10, 21, Some("other-member".into()));
        s.insert(GatewayCaseAction::Ban, 11, 20, Some("other-guild".into()));
        s.clear_ban_echo(10, 20);
        assert!(s.ban_echo_operation(10, 20).is_none());
        s.release(old.clone());
        assert!(s.remove(GatewayCaseAction::Ban, 10, 20));
        assert_eq!(
            s.ban_echo_operation(10, 20),
            Some(Some("new-attempt".into()))
        );
        assert!(s.remove(GatewayCaseAction::Unban, 10, 20));
        assert!(s.remove(GatewayCaseAction::Ban, 10, 21));
        assert!(s.remove(GatewayCaseAction::Ban, 11, 20));
        s.clear_ban_echo(10, 20);
        s.insert(GatewayCaseAction::Ban, 10, 20, Some("later-attempt".into()));
        s.release(old);
        assert!(s.remove(GatewayCaseAction::Ban, 10, 20));
        assert_eq!(
            s.ban_echo_operation(10, 20),
            Some(Some("later-attempt".into()))
        );
    }

    #[test]
    fn overlapping_gateway_dispatches_keep_individual_ownership() {
        let mut s = GatewayCaseSuppressions::default();
        let a = s.insert(GatewayCaseAction::Ban, 10, 20, None);
        let b = s.insert(GatewayCaseAction::Ban, 10, 20, None);
        s.release(b);
        assert!(s.remove(GatewayCaseAction::Ban, 10, 20));
        assert!(!s.remove(GatewayCaseAction::Ban, 10, 20));
        s.release(a); // Already consumed; cannot release a future marker.
        let a = s.insert(GatewayCaseAction::Ban, 10, 20, None);
        let _b = s.insert(GatewayCaseAction::Ban, 10, 20, None);
        s.release(a);
        assert!(s.remove(GatewayCaseAction::Ban, 10, 20));
        let a = s.insert(GatewayCaseAction::Unban, 10, 20, None);
        assert!(s.remove(GatewayCaseAction::Unban, 10, 20));
        s.insert(GatewayCaseAction::Unban, 10, 20, None);
        s.release(a);
        assert!(s.remove(GatewayCaseAction::Unban, 10, 20));
        s.insert(GatewayCaseAction::Ban, 10, 20, None);
        s.insert(GatewayCaseAction::Ban, 10, 20, None);
        assert!(s.remove(GatewayCaseAction::Ban, 10, 20));
        assert!(s.remove(GatewayCaseAction::Ban, 10, 20));
        assert!(!s.remove(GatewayCaseAction::Ban, 10, 20));
    }

    fn dummy_link(subject: u64) -> PendingAuditLink {
        PendingAuditLink {
            action: crate::db::guild_data::CaseAction::Ban,
            guild: 10,
            subject,
            case_id: crate::db::guild_data::CaseId::new(),
            operation_id: crate::db::guild_data::CaseId::new(),
            enrollment: db::GuildEnrollment {
                guild_id: 10,
                id: "a".repeat(32),
                joined_at_ns: 1,
            },
        }
    }

    #[test]
    fn pending_audit_links_match_oldest_owned_dispatch() {
        let mut pending = PendingAuditLinks::default();
        let first = dummy_link(20);
        let first_id = first.case_id.clone();
        let second = dummy_link(20);
        assert!(pending.remember_application(first).is_none());
        assert!(pending.remember_application(second).is_none());
        let ready = pending
            .remember_audit(crate::db::guild_data::CaseAction::Ban, 10, 20, 123)
            .unwrap();
        assert_eq!(ready.link.case_id, first_id);
        assert_eq!(ready.entry_id, 123);
        pending.finalize_link(ready.origin);
        assert!(
            pending
                .remember_audit(crate::db::guild_data::CaseAction::Unban, 10, 20, 124)
                .is_none()
        );
        assert!(pending.remember_application(dummy_link(21)).is_none());
    }

    #[test]
    fn pending_audit_event_can_arrive_before_the_case() {
        let mut pending = PendingAuditLinks::default();
        assert!(
            pending
                .remember_audit(crate::db::guild_data::CaseAction::Kick, 10, 20, 55)
                .is_none()
        );
        let mut kick = dummy_link(20);
        kick.action = crate::db::guild_data::CaseAction::Kick;
        let ready = pending.remember_application(kick).unwrap();
        assert_eq!(ready.entry_id, 55);
        pending.finalize_link(ready.origin);
        assert!(pending.remember_application(dummy_link(20)).is_none());
    }

    #[test]
    fn pending_audit_match_consumes_live_half() {
        let mut pending = PendingAuditLinks::default();
        pending.remember_audit(crate::db::guild_data::CaseAction::Ban, 10, 20, 123);
        let first = pending.remember_application(dummy_link(20)).unwrap();
        assert_eq!(first.entry_id, 123);
        assert!(pending.remember_application(dummy_link(20)).is_none());
        let later = pending
            .remember_audit(crate::db::guild_data::CaseAction::Ban, 10, 20, 124)
            .unwrap();
        assert_eq!(later.entry_id, 124);
        assert_ne!(later.link.case_id, first.link.case_id);
        assert!(
            pending
                .remember_audit(crate::db::guild_data::CaseAction::Ban, 10, 20, 125)
                .is_none()
        );
    }

    #[test]
    fn deferred_audit_pair_is_quarantined_from_live_maps() {
        let mut pending = PendingAuditLinks::default();
        pending.remember_audit(crate::db::guild_data::CaseAction::Ban, 10, 20, 123);
        let first = pending.remember_application(dummy_link(20)).unwrap();
        let first_id = first.link.case_id.clone();
        pending.defer_link(first);
        assert!(pending.remember_application(dummy_link(20)).is_none());
        let later = pending
            .remember_audit(crate::db::guild_data::CaseAction::Ban, 10, 20, 124)
            .unwrap();
        assert_ne!(later.link.case_id, first_id);
        assert_eq!(later.entry_id, 124);
    }

    #[test]
    fn gateway_unban_clears_queued_manual_ban_audit_entries() {
        let path = std::env::temp_dir().join(format!(
            "gateway_manual_ban_audit_clear_{:032x}",
            rand::random::<u128>()
        ));
        let app =
            BotState::new(Default::default(), crate::db::Db::open(&path, 2).unwrap()).unwrap();
        app.queue_gateway_manual_ban_audit_entry(10, 55, 100);
        app.queue_gateway_manual_ban_audit_entry(10, 55, 101);
        app.clear_gateway_manual_ban_audit_entries(10, 55);
        assert!(
            app.pending_gateway_manual_ban_audit_entries(10, 55)
                .is_empty()
        );
        app.queue_gateway_manual_ban_audit_entry(10, 56, 102);
        app.clear_gateway_manual_ban_audit_entries(10, 55);
        assert_eq!(
            app.pending_gateway_manual_ban_audit_entries(10, 56),
            vec![102]
        );
    }

    #[test]
    fn deferred_audit_queue_is_capped_like_gateway_suppression() {
        let mut pending = PendingAuditLinks::default();
        for subject in 1..=(MAX_GATEWAY_CASE_SUPPRESSIONS as u64 + 1) {
            pending.remember_audit(
                crate::db::guild_data::CaseAction::Ban,
                10,
                subject,
                subject as i64,
            );
            let ready = pending.remember_application(dummy_link(subject)).unwrap();
            pending.defer_link(ready);
        }
        assert_eq!(pending.deferred_links.len(), MAX_GATEWAY_CASE_SUPPRESSIONS);
    }

    fn tokio_test_block_on<F: std::future::Future>(f: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(f)
    }

    #[test]
    fn poll_config_version_invalidates_after_cross_process_write() {
        let tmp =
            std::env::temp_dir().join(format!("jmodguard_poll_{:032x}.db", rand::random::<u128>()));
        let bot_db = Db::open_with(DbOpenOptions {
            read_only: false,
            path: tmp.clone(),
            url: String::new(),
            token: String::new(),
            pool_size: 2,
            migrate: true,
            default_prefix: "!".into(),
            retention_days: 7,
        })
        .unwrap();
        let api_db = Db::open_with(DbOpenOptions {
            read_only: false,
            path: tmp.clone(),
            url: String::new(),
            token: String::new(),
            pool_size: 2,
            migrate: false,
            default_prefix: "!".into(),
            retention_days: 7,
        })
        .unwrap();
        let bot = BotState::new(BotProcessConfig::default(), bot_db).unwrap();
        // Already primed at construction — unchanged version must not invalidate.
        assert!(!tokio_test_block_on(bot.poll_config_version()).unwrap());
        tokio_test_block_on(db::patch_settings(
            &api_db,
            7,
            Some(Some("!api".into())),
            None,
            None,
        ))
        .unwrap();
        assert!(tokio_test_block_on(bot.poll_config_version()).unwrap());
        let _ = std::fs::remove_file(&tmp);
        let _ = std::fs::remove_file(format!("{}-wal", tmp.display()));
        let _ = std::fs::remove_file(format!("{}-shm", tmp.display()));
        crate::tenant::remove_sidecars(&tmp);
    }

    #[test]
    fn poll_invalidates_warm_cache_even_before_first_poll() {
        // Regression: old u64::MAX "first observation" skip left a warm cache
        // stale when a cross-process write landed before the first successful poll.
        let tmp = std::env::temp_dir().join(format!(
            "jmodguard_poll_warm_{:032x}.db",
            rand::random::<u128>()
        ));
        let bot_db = Db::open_with(DbOpenOptions {
            read_only: false,
            path: tmp.clone(),
            url: String::new(),
            token: String::new(),
            pool_size: 2,
            migrate: true,
            default_prefix: "!".into(),
            retention_days: 7,
        })
        .unwrap();
        let api_db = Db::open_with(DbOpenOptions {
            read_only: false,
            path: tmp.clone(),
            url: String::new(),
            token: String::new(),
            pool_size: 2,
            migrate: false,
            default_prefix: "!".into(),
            retention_days: 7,
        })
        .unwrap();
        let bot = BotState::new(BotProcessConfig::default(), bot_db).unwrap();
        let guild_id = 99u64;

        // Warm cache with default prefix — no poll yet.
        let before = tokio_test_block_on(bot.configs.get(&bot.db, guild_id)).unwrap();
        assert_eq!(before.settings.prefix, "!");

        let settings = GuildSettings {
            prefix: "!api-wrote".into(),
            ..Default::default()
        };
        tokio_test_block_on(db::patch_settings(
            &api_db,
            guild_id as i64,
            Some(Some(settings.prefix)),
            None,
            None,
        ))
        .unwrap();

        // First poll after a write must invalidate (primed baseline ≠ remote).
        assert!(tokio_test_block_on(bot.poll_config_version()).unwrap());
        let after = tokio_test_block_on(bot.configs.get(&bot.db, guild_id)).unwrap();
        assert_eq!(after.settings.prefix, "!api-wrote");

        let _ = std::fs::remove_file(&tmp);
        let _ = std::fs::remove_file(format!("{}-wal", tmp.display()));
        let _ = std::fs::remove_file(format!("{}-shm", tmp.display()));
        crate::tenant::remove_sidecars(&tmp);
    }

    #[test]
    fn revision_token_detects_failover_aba_at_same_version() {
        let tmp = std::env::temp_dir().join(format!(
            "jmodguard_revision_aba_{:032x}.db",
            rand::random::<u128>()
        ));
        let bot_db = Db::open_with(DbOpenOptions {
            read_only: false,
            path: tmp.clone(),
            url: String::new(),
            token: String::new(),
            pool_size: 2,
            migrate: true,
            default_prefix: "!".into(),
            retention_days: 7,
        })
        .unwrap();
        let api_db = Db::open_with(DbOpenOptions {
            read_only: false,
            path: tmp.clone(),
            url: String::new(),
            token: String::new(),
            pool_size: 2,
            migrate: false,
            default_prefix: "!".into(),
            retention_days: 7,
        })
        .unwrap();
        let bot = BotState::new(BotProcessConfig::default(), bot_db).unwrap();
        let guild_id = 123u64;
        let baseline = bot.last_config_version.load(Ordering::SeqCst);
        assert_eq!(
            tokio_test_block_on(bot.configs.get(&bot.db, guild_id))
                .unwrap()
                .settings
                .prefix,
            "!"
        );

        tokio_test_block_on(db::patch_settings(
            &api_db,
            guild_id as i64,
            Some(Some("aba-visible".into())),
            None,
            None,
        ))
        .unwrap();
        tokio_test_block_on(api_db.with_conn(move |conn| {
            let tx = conn.transaction_immediate()?;
            tx.execute_batch_bounded(
                &format!("UPDATE meta SET value = '{baseline}' WHERE key = 'config_version'"),
                65_536,
            )?;
            tx.commit()
        }))
        .unwrap();

        assert!(
            tokio_test_block_on(bot.poll_config_version()).unwrap(),
            "a new revision must invalidate even when the restored counter reuses the old value"
        );
        assert_eq!(
            tokio_test_block_on(bot.configs.get(&bot.db, guild_id))
                .unwrap()
                .settings
                .prefix,
            "aba-visible"
        );

        let _ = std::fs::remove_file(&tmp);
        let _ = std::fs::remove_file(format!("{}-wal", tmp.display()));
        let _ = std::fs::remove_file(format!("{}-shm", tmp.display()));
        crate::tenant::remove_sidecars(&tmp);
    }

    #[test]
    fn slash_revision_forces_sync_when_counter_is_reused() {
        let tmp = std::env::temp_dir().join(format!(
            "jmodguard_slash_revision_aba_{:032x}.db",
            rand::random::<u128>()
        ));
        let db = Db::open_with(DbOpenOptions {
            read_only: false,
            path: tmp.clone(),
            url: String::new(),
            token: String::new(),
            pool_size: 2,
            migrate: true,
            default_prefix: "!".into(),
            retention_days: 7,
        })
        .unwrap();
        let app = BotState::new(BotProcessConfig::default(), db).unwrap();
        let versions = db::get_primary_versions_sync(&app.db).unwrap();
        let before_write = app.db.config_write_generation();
        let replacement = "replacement-slash-revision".to_string();
        let mut restored = versions.clone();
        restored.slash_revision = replacement.clone();

        assert_eq!(
            app.reconcile_primary_versions(restored, versions.config, before_write,),
            (false, true)
        );
        assert_eq!(app.slash_registry_revision(), replacement);
        assert!(app.force_slash_registry_retry.load(Ordering::SeqCst));

        let _ = std::fs::remove_file(&tmp);
        let _ = std::fs::remove_file(format!("{}-wal", tmp.display()));
        let _ = std::fs::remove_file(format!("{}-shm", tmp.display()));
        crate::tenant::remove_sidecars(&tmp);
    }

    #[test]
    fn pending_slash_registry_rebaselines_only_after_primary_confirmation() {
        let tmp = std::env::temp_dir().join(format!(
            "jmodguard_slash_pending_{:032x}.db",
            rand::random::<u128>()
        ));
        let db = Db::open_with(DbOpenOptions {
            read_only: false,
            path: tmp.clone(),
            url: String::new(),
            token: String::new(),
            pool_size: 2,
            migrate: true,
            default_prefix: "!".into(),
            retention_days: 7,
        })
        .unwrap();
        let app = BotState::new(BotProcessConfig::default(), db).unwrap();
        let initial_slash = app.acknowledged_slash_registry_version();
        let initial_config = app.last_config_version.load(Ordering::SeqCst);
        assert_eq!(
            tokio_test_block_on(app.pending_slash_registry_version()).unwrap(),
            None
        );
        let cmd = crate::defaults::custom_command_fixture("slashpending");
        tokio_test_block_on(db::upsert_command(&app.db, 1, "slashpending", &cmd)).unwrap();
        let (invalidated, pending) = tokio_test_block_on(app.poll_versions(true)).unwrap();
        assert!(invalidated, "the shared read must observe the config bump");
        assert_eq!(pending, Some(initial_slash + 1));
        let pending = pending.unwrap();
        // Peek again — must still be pending (no auto-advance).
        assert_eq!(
            tokio_test_block_on(app.pending_slash_registry_version()).unwrap(),
            Some(initial_slash + 1)
        );
        app.commit_slash_registry_version(pending);
        assert_eq!(
            tokio_test_block_on(app.pending_slash_registry_version()).unwrap(),
            None
        );
        app.commit_slash_registry_version(10);
        assert_eq!(
            tokio_test_block_on(app.pending_slash_registry_version()).unwrap(),
            Some(initial_slash + 1),
            "an immediate primary transaction confirms an authoritative rollback"
        );
        app.last_config_version.store(10, Ordering::SeqCst);
        app.configs.require_version(10);
        assert!(tokio_test_block_on(app.poll_config_version()).unwrap());
        assert_eq!(
            app.last_config_version.load(Ordering::SeqCst),
            initial_config + 1
        );
        tokio_test_block_on(app.configs.get(&app.db, 1)).expect("cache floor must rebaseline");
        let _ = std::fs::remove_file(&tmp);
        let _ = std::fs::remove_file(format!("{}-wal", tmp.display()));
        let _ = std::fs::remove_file(format!("{}-shm", tmp.display()));
        crate::tenant::remove_sidecars(&tmp);
    }

    #[test]
    fn primary_rebaseline_rejects_snapshot_across_concurrent_local_write() {
        let tmp = std::env::temp_dir().join(format!(
            "jmodguard_rebaseline_generation_{:032x}.db",
            rand::random::<u128>()
        ));
        let db = Db::open_with(DbOpenOptions {
            read_only: false,
            path: tmp.clone(),
            url: String::new(),
            token: String::new(),
            pool_size: 2,
            migrate: true,
            default_prefix: "!".into(),
            retention_days: 7,
        })
        .unwrap();
        let app = BotState::new(BotProcessConfig::default(), db).unwrap();
        app.db.require_config_version(11);
        app.configs.require_version(11);
        app.last_config_version.store(11, Ordering::SeqCst);
        let before_write = app.db.config_write_generation();

        tokio_test_block_on(db::patch_settings(
            &app.db,
            77,
            Some(Some("reused-version-write".into())),
            None,
            None,
        ))
        .unwrap();

        assert_eq!(
            app.reconcile_primary_versions(
                db::VersionState {
                    config: 9,
                    slash: 9,
                    config_revision: "rollback-config".into(),
                    slash_revision: "rollback-slash".into(),
                },
                11,
                before_write,
            ),
            (false, false),
            "a primary snapshot taken before a concurrent local commit must be discarded"
        );
        assert_eq!(app.db.required_config_version(), 11);
        assert_eq!(app.last_config_version.load(Ordering::SeqCst), 11);

        let _ = std::fs::remove_file(&tmp);
        let _ = std::fs::remove_file(format!("{}-wal", tmp.display()));
        let _ = std::fs::remove_file(format!("{}-shm", tmp.display()));
        crate::tenant::remove_sidecars(&tmp);
    }

    #[test]
    fn slash_resync_retries_only_failures_and_defers_empty_cache() {
        let tmp = std::env::temp_dir().join(format!(
            "jmodguard_slash_plan_{:032x}.db",
            rand::random::<u128>()
        ));
        let db = Db::open_with(DbOpenOptions {
            read_only: false,
            path: tmp.clone(),
            url: String::new(),
            token: String::new(),
            pool_size: 2,
            migrate: true,
            default_prefix: "!".into(),
            retention_days: 7,
        })
        .unwrap();
        let app = BotState::new(BotProcessConfig::default(), db).unwrap();
        let remote = 7u64;

        assert_eq!(
            app.plan_slash_resync(remote, &[]),
            SlashResyncPlan::Defer,
            "empty cache must not invalidate or sync"
        );

        match app.plan_slash_resync(remote, &[10, 20, 30]) {
            SlashResyncPlan::Sync { guilds, invalidate } => {
                assert_eq!(guilds, vec![10, 20, 30]);
                assert!(invalidate, "first non-empty pass invalidates once");
            }
            other => panic!("expected Sync, got {other:?}"),
        }
        // Second plan before finish — still full set, but no second invalidate.
        match app.plan_slash_resync(remote, &[10, 20, 30]) {
            SlashResyncPlan::Sync { guilds, invalidate } => {
                assert_eq!(guilds, vec![10, 20, 30]);
                assert!(!invalidate);
            }
            other => panic!("expected Sync, got {other:?}"),
        }

        // A concurrent guild-create failure requests a fresh pass while this
        // one is in flight. The older successful pass must not erase it.
        app.retry_slash_registry_version();
        assert!(!app.finish_slash_resync(remote, HashSet::new()));
        match app.plan_slash_resync(remote, &[10, 20, 30, 40]) {
            SlashResyncPlan::Sync { guilds, .. } => assert_eq!(guilds, vec![10, 20, 30, 40]),
            other => panic!("expected fresh retry plan, got {other:?}"),
        }

        assert!(!app.finish_slash_resync(remote, [20u64].into_iter().collect()));
        match app.plan_slash_resync(remote, &[10, 20, 30]) {
            SlashResyncPlan::Sync { guilds, invalidate } => {
                assert_eq!(guilds, vec![20], "only failures are retried");
                assert!(!invalidate);
            }
            other => panic!("expected Sync, got {other:?}"),
        }

        // A temporarily unavailable guild must keep the durable version
        // pending; otherwise its slash registry is never retried on return.
        assert_eq!(
            app.plan_slash_resync(remote, &[10, 30]),
            SlashResyncPlan::Defer
        );
        assert_eq!(
            app.plan_slash_resync(remote, &[10, 20, 30]),
            SlashResyncPlan::Sync {
                guilds: vec![20],
                invalidate: false,
            }
        );
        match app.plan_slash_resync(remote, &[10, 20, 30]) {
            SlashResyncPlan::Sync { guilds, invalidate } => {
                assert_eq!(guilds, vec![20]);
                assert!(!invalidate);
            }
            other => panic!("expected retry after guild returns, got {other:?}"),
        }

        let _ = std::fs::remove_file(&tmp);
        let _ = std::fs::remove_file(format!("{}-wal", tmp.display()));
        let _ = std::fs::remove_file(format!("{}-shm", tmp.display()));
        crate::tenant::remove_sidecars(&tmp);
    }

    fn config_revalidation_test_database() -> Db {
        let path = std::env::temp_dir().join(format!(
            "jmodguard_config_revalidation_{:032x}.db",
            rand::random::<u128>()
        ));
        Db::open(&path, 2).unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn expired_config_reuses_unchanged_compiled_rules() {
        let probe = Arc::new(db::StartupProbe::default());
        let _probe = db::enter_startup_probe(Some(Arc::clone(&probe)));
        let db = config_revalidation_test_database();
        let current = db::get_primary_versions(&db).await.unwrap();
        let cache = ConfigCache::new(current.config, current.config_revision);
        let before = probe.transactions();
        let first = cache.get(&db, 42).await.unwrap();
        assert_eq!(probe.transactions() - before, 1);
        for reads in 2..=4 {
            tokio::time::advance(Duration::from_secs(16)).await;
            let next = cache.get(&db, 42).await.unwrap();
            assert!(
                Arc::ptr_eq(&first, &next),
                "reuse the one compiled snapshot"
            );
            assert_eq!(probe.transactions() - before, reads);
            assert!(Arc::ptr_eq(&next, &cache.get(&db, 42).await.unwrap()));
            assert_eq!(
                probe.transactions() - before,
                reads,
                "fresh hit does no reads"
            );
        }

        db::patch_settings(&db, 0, Some(Some("global!".into())), None, None)
            .await
            .unwrap();
        let inherited = cache.get(&db, 42).await.unwrap();
        assert_eq!(inherited.settings.prefix, "global!");
        assert!(!Arc::ptr_eq(&inherited, &first));

        db::patch_settings(&db, 42, Some(Some("guild!".into())), None, None)
            .await
            .unwrap();
        let guild = cache.get(&db, 42).await.unwrap();
        assert_eq!(guild.settings.prefix, "guild!");
        assert!(!Arc::ptr_eq(&guild, &inherited));

        cache.invalidate();
        assert!(!Arc::ptr_eq(&guild, &cache.get(&db, 42).await.unwrap()));
    }

    #[tokio::test(start_paused = true)]
    async fn expired_config_reloads_legacy_revision_after_restore() {
        let db = config_revalidation_test_database();
        db.with_conn(|conn| {
            let tx = conn.transaction_immediate()?;
            tx.execute_batch_bounded(
                "DELETE FROM meta WHERE key = 'config_revision';
                 UPDATE rules SET data = json_set(data, '$.name', 'Old invite')
                 WHERE guild_id = 0 AND rule_id = 'invite'",
                65_536,
            )?;
            tx.commit()
        })
        .await
        .unwrap();
        let legacy = db::get_primary_versions(&db).await.unwrap();
        let cache = ConfigCache::new(legacy.config, legacy.config_revision.clone());
        let first = cache.get(&db, 42).await.unwrap();
        assert_eq!(first.rules["invite"].name, "Old invite");

        db.with_conn(|conn| {
            let tx = conn.transaction_immediate()?;
            tx.execute_batch_bounded(
                "UPDATE rules SET data = json_set(data, '$.name', 'Restored invite')
                 WHERE guild_id = 0 AND rule_id = 'invite'",
                65_536,
            )?;
            tx.commit()
        })
        .await
        .unwrap();
        assert_eq!(db::get_primary_versions(&db).await.unwrap(), legacy);
        tokio::time::advance(Duration::from_secs(16)).await;
        let restored = cache.get(&db, 42).await.unwrap();
        assert_eq!(restored.rules["invite"].name, "Restored invite");
        assert!(!Arc::ptr_eq(&first, &restored));
    }

    #[tokio::test(start_paused = true)]
    async fn expired_config_reloads_after_unversioned_rule_markers_change() {
        const LEGACY_INVITE: &str = "Discord invite links (whitelisted servers can be configured in params.allowlist_guilds).";
        const UPGRADED_INVITE: &str =
            "Discord invite links, except invite codes configured in allowlist_codes.";
        let db = config_revalidation_test_database();
        db.with_conn(|conn| {
            let tx = conn.transaction_immediate()?;
            tx.execute_batch_bounded(
                "DELETE FROM meta WHERE key IN ('invite_description_v1', 'velocity_default_dry_run');
                 DELETE FROM rules WHERE guild_id = 0 AND rule_id = 'velocity'",
                65_536,
            )?;
            db::SqlExecutor::execute_bounded(
                &tx,
                "UPDATE rules SET data = json_set(data, '$.description', ?1)
                 WHERE guild_id = 0 AND rule_id = 'invite'",
                db::params![LEGACY_INVITE],
                65_536,
            )?;
            tx.commit()
        })
        .await
        .unwrap();
        let current = db::get_primary_versions(&db).await.unwrap();
        let cache = ConfigCache::new(current.config, current.config_revision.clone());
        let first = cache.get(&db, 42).await.unwrap();
        assert_eq!(first.rules["invite"].description, LEGACY_INVITE);
        assert!(!first.rules["velocity"].dry_run);

        for marker in ["invite_description_v1", "velocity_default_dry_run"] {
            db.with_conn(move |conn| {
                let tx = conn.transaction_immediate()?;
                db::write_meta_string_conn(&tx, marker, "1")?;
                tx.commit()
            })
            .await
            .unwrap();
            assert_eq!(db::get_primary_versions(&db).await.unwrap(), current);
            tokio::time::advance(Duration::from_secs(16)).await;
            let refreshed = cache.get(&db, 42).await.unwrap();
            assert_eq!(refreshed.rules["invite"].description, UPGRADED_INVITE);
            assert_eq!(
                refreshed.rules["velocity"].dry_run,
                marker == "velocity_default_dry_run"
            );
        }
    }

    #[test]
    fn badword_matcher_cache_enforces_byte_budget_and_from_regexes_preserves_builder_options() {
        let make_inner = |estimated_bytes: usize| {
            Arc::new(BadwordMatcherInner {
                sets: Vec::new(),
                fallback: Vec::new(),
                individual: Vec::new(),
                estimated_bytes,
            })
        };
        let mut cache = BadwordMatcherCache::with_limits(8, 1_000);
        let k1: Vec<Box<str>> = vec!["a".into()];
        let k2: Vec<Box<str>> = vec!["b".into()];
        let k3: Vec<Box<str>> = vec!["c".into()];
        let k_huge: Vec<Box<str>> = vec!["huge".into()];

        let e1 = make_inner(600);
        let e2 = make_inner(600);
        let e3 = make_inner(400);
        let e_huge = make_inner(1_001);

        cache.insert(k1.clone(), Arc::clone(&e1));
        assert_eq!(cache.total_bytes, 600);
        assert!(cache.get(&k1).is_some());

        // Inserting a second 600-byte entry must evict k1 under the 1_000-byte cap
        // even though max_entries is 8.
        cache.insert(k2.clone(), Arc::clone(&e2));
        assert!(cache.get(&k1).is_none());
        assert!(cache.get(&k2).is_some());
        assert_eq!(cache.total_bytes, 600);

        // Fitting entry coexists with k2 up to the exact budget.
        cache.insert(k3.clone(), Arc::clone(&e3));
        assert!(cache.get(&k2).is_some());
        assert!(cache.get(&k3).is_some());
        assert_eq!(cache.total_bytes, 1_000);

        // Oversized entry is skipped without evicting cached entries.
        cache.insert(k_huge.clone(), e_huge);
        assert!(cache.get(&k_huge).is_none());
        assert!(cache.get(&k2).is_some());
        assert!(cache.get(&k3).is_some());
        assert_eq!(cache.total_bytes, 1_000);

        // Pre-built Regex values with non-default builder options must preserve
        // their behavior on both ASCII and non-ASCII inputs.
        let ci_re = regex::RegexBuilder::new("secret")
            .case_insensitive(true)
            .build()
            .unwrap();
        let matcher = BadwordMatcher::from_regexes(vec![ci_re]);
        assert!(matcher.is_match("SECRET"));
        assert!(matcher.is_match("café SECRET"));
    }
}
