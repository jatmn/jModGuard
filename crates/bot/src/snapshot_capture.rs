//! Bounded, ordered admission for routine message observations. Serenity spawns
//! each high-level callback, so this serializes callback ingress before SQL
//! awaits. Timestamps and tombstones reject stale callbacks; coverage remains
//! explicitly last-observed rather than claiming a complete Gateway history.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serenity::cache::Cache;
use serenity::client::Context;
use serenity::gateway::CollectorCallback;
use serenity::model::channel::Message;
use serenity::model::event::{Event, MessageUpdateEvent};
use serenity::model::id::{ChannelId, GuildId, MessageId};
use tokio::sync::mpsc;

use crate::db::guild_data::{
    GuildDataScope, GuildDataStore, MessageSnapshot, SNAPSHOT_CAPTURE_BATCH, SnapshotAttachment,
    SnapshotError, SnapshotFields, SnapshotHealthState, SnapshotHealthUpdate, SnapshotObservation,
    SnapshotOutcome, SnapshotTransition,
};
use crate::logging::{self, MessageReport};
use crate::state::BotState;

const MAX_PENDING: usize = 4096;
const MAX_PENDING_BYTES: usize = 16 * 1024 * 1024;
const MAX_TEXT_BYTES: usize = 32 * 1024;
const MAX_ATTACHMENTS_BYTES: usize = 16 * 1024;
const MAX_KNOWN: usize = 4096;
const TOMBSTONE_KEEP: Duration = Duration::from_secs(86_400);
const MAX_RECENT: usize = 8192;
const MAX_RECENT_BYTES: usize = 16 * 1024 * 1024;
const RECENT_LIFETIME_MS: i64 = 86_400_000;

type Key = (u64, u64, u64);

pub(crate) fn unique_ids(ids: &[MessageId]) -> Vec<MessageId> {
    let mut seen = HashSet::with_capacity(ids.len());
    ids.iter().copied().filter(|id| seen.insert(*id)).collect()
}

/// Fixed-memory reminder of deleted identities after the exact tombstone map
/// reaches its 4096-entry limit. False positives leave a marked capture gap;
/// they cannot recreate a deleted row.
struct DeletionBloom {
    started: Instant,
    epochs: [u64; 24],
    bits: Vec<Vec<u8>>,
}

impl DeletionBloom {
    const BUCKET_BYTES: usize = 64 * 1024;

    fn new() -> Self {
        Self {
            started: Instant::now(),
            epochs: [u64::MAX; 24],
            bits: vec![Vec::new(); 24],
        }
    }

    fn hour(&self) -> u64 {
        self.started.elapsed().as_secs() / 3600
    }

    fn positions(key: Key) -> [usize; 5] {
        use std::hash::{Hash, Hasher};
        std::array::from_fn(|seed| {
            let mut hash = std::collections::hash_map::DefaultHasher::new();
            seed.hash(&mut hash);
            key.hash(&mut hash);
            hash.finish() as usize % (Self::BUCKET_BYTES * 8)
        })
    }

    fn insert(&mut self, key: Key) {
        self.insert_at(key, self.hour());
    }

    fn insert_at(&mut self, key: Key, hour: u64) {
        let bucket = hour as usize % self.bits.len();
        if self.epochs[bucket] != hour {
            self.bits[bucket].clear();
            self.bits[bucket].resize(Self::BUCKET_BYTES, 0);
            self.epochs[bucket] = hour;
        }
        for position in Self::positions(key) {
            self.bits[bucket][position / 8] |= 1 << (position % 8);
        }
    }

    fn contains(&self, key: Key) -> bool {
        self.contains_at(key, self.hour())
    }

    fn contains_at(&self, key: Key, hour: u64) -> bool {
        let mut positions = None;
        self.bits.iter().enumerate().any(|(index, bits)| {
            hour.checked_sub(self.epochs[index])
                .is_some_and(|age| age < 24)
                && positions
                    .get_or_insert_with(|| Self::positions(key))
                    .iter()
                    .all(|position| bits[position / 8] & (1 << (position % 8)) != 0)
        })
    }

    fn prune_expired(&mut self) {
        self.prune_expired_at(self.hour());
    }

    fn prune_expired_at(&mut self, hour: u64) {
        for (index, bits) in self.bits.iter_mut().enumerate() {
            if !bits.is_empty()
                && !hour
                    .checked_sub(self.epochs[index])
                    .is_some_and(|age| age < 24)
            {
                *bits = Vec::new();
                self.epochs[index] = u64::MAX;
            }
        }
    }
}

#[derive(Default)]
struct KnownHumans {
    entries: HashSet<Key>,
    order: VecDeque<(Key, Instant)>,
}

struct DeletedIdentities {
    exact: HashMap<Key, Instant>,
    order: VecDeque<(Key, Instant)>,
    bloom: DeletionBloom,
}

impl Default for DeletedIdentities {
    fn default() -> Self {
        Self {
            exact: HashMap::new(),
            order: VecDeque::new(),
            bloom: DeletionBloom::new(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DeletionKnowledge {
    Unseen,
    Exact,
    Possible,
}

impl DeletionKnowledge {
    fn blocks_capture(self) -> bool {
        !matches!(self, Self::Unseen)
    }
}

impl DeletedIdentities {
    fn knowledge(&self, key: Key) -> DeletionKnowledge {
        if self.exact.contains_key(&key) {
            DeletionKnowledge::Exact
        } else if self.bloom.contains(key) {
            DeletionKnowledge::Possible
        } else {
            DeletionKnowledge::Unseen
        }
    }
}

/// Process-only copy of the latest observation of recent eligible messages.
/// Delete and edit reports use it when the guild store cannot supply a row, so
/// a store outage does not drop text this process already observed. It follows
/// snapshot eligibility and expiry, is bounded by count and bytes, drops deleted
/// identities and is lost on restart. Each row keeps the captured scope it was
/// observed under and is only used by work with that same scope.
#[derive(Default)]
struct RecentMessages {
    entries: HashMap<Key, RecentEntry>,
    order: VecDeque<Key>,
    /// Shared per-guild scope handle so thousands of entries do not each
    /// allocate their own copy of placement/enrollment strings.
    scopes: HashMap<u64, Arc<GuildDataScope>>,
    bytes: usize,
}

struct RecentEntry {
    row: MessageSnapshot,
    scope: Arc<GuildDataScope>,
    size: usize,
}

fn same_scope(a: &GuildDataScope, b: &GuildDataScope) -> bool {
    a.placement() == b.placement() && a.enrollment() == b.enrollment()
}

impl RecentMessages {
    fn intern_scope(&mut self, guild: u64, scope: &GuildDataScope) -> Arc<GuildDataScope> {
        if let Some(existing) = self.scopes.get(&guild)
            && same_scope(existing, scope)
        {
            return Arc::clone(existing);
        }
        let shared = Arc::new(scope.clone());
        self.scopes.insert(guild, Arc::clone(&shared));
        shared
    }
    fn row(guild: u64, observation: &SnapshotObservation) -> MessageSnapshot {
        MessageSnapshot {
            guild_id: guild as i64,
            channel_id: observation.channel_id,
            message_id: observation.message_id,
            fields: observation.fields.clone(),
            created_at_ms: observation.created_at_ms,
            first_observed_at_ms: observation.observed_at_ms,
            last_observed_at_ms: observation.observed_at_ms,
            edit_at_ms: observation.edit_at_ms,
            expires_at_ms: observation.created_at_ms.saturating_add(RECENT_LIFETIME_MS),
            generation: logging::MEMORY_CACHE_GENERATION,
            coverage_epoch: 0,
            continuous: false,
            content_supplied: observation.fields.content.is_some(),
            attachments_supplied: observation.fields.attachments.is_some(),
        }
    }

    /// Records an observation and returns the cached state before the update.
    /// Fields an edit does not supply keep their earlier value; an older edit
    /// is ignored.
    /// As in the guild store, a field already supplied at one edit timestamp
    /// keeps its first value at that timestamp.
    fn observe(
        &mut self,
        scope: &GuildDataScope,
        observation: &SnapshotObservation,
        allow_insert: bool,
        now_ms: i64,
    ) -> Option<MessageSnapshot> {
        let guild = scope.guild_id() as u64;
        let key = (
            guild,
            observation.channel_id as u64,
            observation.message_id as u64,
        );
        let cached = self.get(key, scope, now_ms);
        let before = cached.clone();
        let row = match cached {
            Some(old) if old.edit_at_ms > observation.edit_at_ms => return None,
            Some(mut row) => {
                if row.edit_at_ms != observation.edit_at_ms {
                    row.content_supplied = false;
                    row.attachments_supplied = false;
                }
                let fields = &observation.fields;
                if fields.content.is_some() && !row.content_supplied {
                    row.fields.content = fields.content.clone();
                    row.fields.content_truncated = fields.content_truncated;
                    row.fields.content_original_bytes = fields.content_original_bytes;
                    row.content_supplied = true;
                }
                if fields.attachments.is_some() && !row.attachments_supplied {
                    row.fields.attachments = fields.attachments.clone();
                    row.fields.attachments_truncated = fields.attachments_truncated;
                    row.fields.attachments_omitted = fields.attachments_omitted;
                    row.attachments_supplied = true;
                }
                if fields.author_id.is_some() {
                    row.fields.author_id = fields.author_id;
                }
                if fields.author_name.is_some() {
                    row.fields.author_name = fields.author_name.clone();
                }
                row.last_observed_at_ms = observation.observed_at_ms;
                row.edit_at_ms = observation.edit_at_ms.or(row.edit_at_ms);
                row
            }
            None if allow_insert => Self::row(guild, observation),
            None => return None,
        };
        if row.expires_at_ms <= now_ms {
            return before;
        }
        let size = fields_bytes(&row.fields);
        let shared_scope = self.intern_scope(guild, scope);
        let entry = RecentEntry {
            row,
            scope: shared_scope,
            size,
        };
        if let Some(old) = self.entries.insert(key, entry) {
            self.bytes -= old.size;
        } else {
            self.order.push_back(key);
        }
        self.bytes += size;
        self.trim(now_ms);
        before
    }

    fn get(&self, key: Key, scope: &GuildDataScope, now_ms: i64) -> Option<MessageSnapshot> {
        self.entries
            .get(&key)
            .filter(|entry| entry.row.expires_at_ms > now_ms && same_scope(&entry.scope, scope))
            .map(|entry| entry.row.clone())
    }

    /// Removes the cached copy. It is returned only to work of the same scope.
    fn take(&mut self, key: Key, scope: &GuildDataScope, now_ms: i64) -> Option<MessageSnapshot> {
        let entry = self.entries.remove(&key)?;
        self.bytes -= entry.size;
        (entry.row.expires_at_ms > now_ms && same_scope(&entry.scope, scope)).then_some(entry.row)
    }

    fn remove(&mut self, key: Key) {
        if let Some(entry) = self.entries.remove(&key) {
            self.bytes -= entry.size;
        }
    }

    fn clear_author(&mut self, guild: u64, author: i64) {
        self.entries
            .retain(|(g, _, _), entry| *g != guild || entry.row.fields.author_id != Some(author));
        let entries = &self.entries;
        self.order.retain(|key| entries.contains_key(key));
        self.bytes = self.entries.values().map(|entry| entry.size).sum();
    }

    fn clear_guild(&mut self, guild: u64) {
        self.entries.retain(|(g, _, _), _| *g != guild);
        self.order.retain(|(g, _, _)| *g != guild);
        self.scopes.remove(&guild);
        self.bytes = self.entries.values().map(|entry| entry.size).sum();
    }

    /// Releases every expired entry. Creation time can differ from insertion
    /// order, so `trim` alone can leave expired entries behind a live one.
    fn expire(&mut self, now_ms: i64) {
        self.entries
            .retain(|_, entry| entry.row.expires_at_ms > now_ms);
        let entries = &self.entries;
        self.order.retain(|key| entries.contains_key(key));
        if !self.scopes.is_empty() {
            let mut active_guilds =
                HashSet::with_capacity(self.scopes.len().min(self.entries.len()));
            for &(guild, _, _) in self.entries.keys() {
                active_guilds.insert(guild);
            }
            self.scopes.retain(|guild, _| active_guilds.contains(guild));
            if self.scopes.capacity() > self.scopes.len().saturating_mul(4).max(16) {
                self.scopes.shrink_to_fit();
            }
        }
        self.bytes = self.entries.values().map(|entry| entry.size).sum();
        if self.entries.capacity() > self.entries.len().saturating_mul(4).max(64) {
            self.entries.shrink_to_fit();
        }
        if self.order.capacity() > self.order.len().saturating_mul(4).max(64) {
            self.order.shrink_to_fit();
        }
    }

    /// Oldest observations leave first. Keys already taken or removed are
    /// dropped from the order lazily and compacted once they dominate it.
    fn trim(&mut self, now_ms: i64) {
        if self.order.len() > MAX_RECENT.saturating_mul(2) {
            let entries = &self.entries;
            self.order.retain(|key| entries.contains_key(key));
        }
        while let Some(&oldest) = self.order.front() {
            let over = self.entries.len() > MAX_RECENT || self.bytes > MAX_RECENT_BYTES;
            let expired = self
                .entries
                .get(&oldest)
                .is_none_or(|entry| entry.row.expires_at_ms <= now_ms);
            if !over && !expired {
                break;
            }
            self.order.pop_front();
            self.remove(oldest);
        }
    }
}

struct CoverageEpoch(AtomicU64);

impl CoverageEpoch {
    fn current(&self) -> u64 {
        self.0.load(Ordering::Acquire)
    }

    fn mark_gap(&self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ByteAdmission {
    Reserved,
    Refused,
}

enum CaptureWorker {
    Ready(mpsc::Receiver<Work>),
    Started,
}

impl CaptureWorker {
    fn start(&mut self) -> Option<mpsc::Receiver<Work>> {
        match std::mem::replace(self, Self::Started) {
            Self::Ready(receiver) => Some(receiver),
            Self::Started => None,
        }
    }
}

struct Work {
    scope: GuildDataScope,
    context: Context,
    body: Body,
    bytes: usize,
    epoch: u64,
}

#[derive(Clone)]
struct PendingEditReport {
    report: MessageReport,
    window: Arc<logging::EditReportWindow>,
}

impl PendingEditReport {
    fn from_gateway(
        app: &BotState,
        context: &Context,
        event: &MessageUpdateEvent,
        known_author_id: Option<u64>,
    ) -> Option<Self> {
        let report = logging::message_update_report(
            event,
            known_author_id,
            Some(context.cache.current_user().id.get()),
            Some(&context.cache),
        )?;
        let Some(window) = app
            .edit_reports
            .window((report.guild_id, event.channel_id, event.id))
        else {
            logging::record_delivery_failure(app);
            return None;
        };
        Some(Self { report, window })
    }
}

enum Body {
    Create(SnapshotObservation),
    Edit(SnapshotObservation, Option<PendingEditReport>, bool),
    Delete {
        guild: GuildId,
        channel: ChannelId,
        ids: Vec<MessageId>,
        bulk: bool,
    },
}

impl Body {
    fn pending_bytes(&self) -> usize {
        // The edit report owns another copy of supplied text and metadata.
        const ITEM_OVERHEAD: usize = 1024;
        match self {
            Self::Create(observation) => ITEM_OVERHEAD.saturating_add(estimated_bytes(observation)),
            Self::Edit(observation, report, _) => ITEM_OVERHEAD
                .saturating_add(estimated_bytes(observation))
                .saturating_add(report.as_ref().map_or(0, |pending| {
                    pending
                        .report
                        .vars
                        .iter()
                        .map(|(key, value)| {
                            key.len().saturating_add(value.len()).saturating_add(32)
                        })
                        .sum()
                })),
            Self::Delete { ids, .. } => ITEM_OVERHEAD.saturating_add(ids.len().saturating_mul(16)),
        }
    }
}

pub struct SnapshotIngress {
    sender: mpsc::Sender<Work>,
    receiver: Mutex<CaptureWorker>,
    bytes: AtomicUsize,
    epoch: CoverageEpoch,
    started_at_ms: i64,
    /// Loss is charged only to the physical store whose scoped work failed.
    /// Unknown gateway/catalog gaps still advance the observation epoch.
    lost_pending: Mutex<HashMap<String, u64>>,
    /// Each scope is kept with the exact Gateway join it was published for.
    scopes: Mutex<HashMap<u64, (i64, GuildDataScope)>>,
    scope_refreshes: Mutex<HashMap<u64, Arc<i64>>>,
    known_humans: Mutex<KnownHumans>,
    deleted: Mutex<DeletedIdentities>,
    recent: Mutex<RecentMessages>,
    content_access: Mutex<HashSet<u64>>,
    #[cfg(test)]
    clearing_recent: Mutex<Option<std::sync::mpsc::Sender<()>>>,
    contexts: Mutex<HashMap<u64, (u64, Context)>>,
    collectors: Mutex<HashMap<u64, u64>>,
    cleanup_paused: Mutex<HashSet<String>>,
    health_initialized: Mutex<HashSet<String>>,
    /// Report tasks are bounded separately from snapshot work.
    report_slots: Arc<tokio::sync::Semaphore>,
}

struct ScopeRefresh<'a> {
    ingress: &'a SnapshotIngress,
    guild: GuildId,
    token: Arc<i64>,
}

impl ScopeRefresh<'_> {
    fn is_current(&self, refreshes: &HashMap<u64, Arc<i64>>) -> bool {
        refreshes
            .get(&self.guild.get())
            .is_some_and(|token| Arc::ptr_eq(token, &self.token))
    }

    fn publish(self, cache: &Cache, scope: Option<GuildDataScope>) {
        let refreshes = self.ingress.scope_refreshes.lock();
        if !self.is_current(&refreshes) {
            return;
        }
        // Keep the cache reference through publication so a concurrent Gateway
        // cache update cannot invalidate the observed membership mid-publish.
        let Some(guild) = cache.guild(self.guild) else {
            return;
        };
        if guild.unavailable || guild.joined_at.timestamp_nanos_opt() != Some(*self.token) {
            return;
        }
        let mut scopes = self.ingress.scopes.lock();
        if let Some(scope) = scope {
            scopes.insert(self.guild.get(), (*self.token, scope));
        } else if scopes.remove(&self.guild.get()).is_some() {
            self.ingress.gap();
        }
    }
}

impl Drop for ScopeRefresh<'_> {
    fn drop(&mut self) {
        let mut refreshes = self.ingress.scope_refreshes.lock();
        if self.is_current(&refreshes) {
            refreshes.remove(&self.guild.get());
        }
    }
}

fn scope_membership_matches(gateway_join: i64, enrolled_join: i64) -> bool {
    // REST enrollment repair can save a join without subseconds.
    gateway_join == enrolled_join
        || (enrolled_join % 1_000_000_000 == 0
            && crate::enrollment_repair::membership_joined_at_matches(gateway_join, enrolled_join))
}

impl Default for SnapshotIngress {
    fn default() -> Self {
        let (sender, receiver) = mpsc::channel(MAX_PENDING);
        Self {
            sender,
            receiver: Mutex::new(CaptureWorker::Ready(receiver)),
            bytes: AtomicUsize::new(0),
            epoch: CoverageEpoch(AtomicU64::new(chrono::Utc::now().timestamp_micros() as u64)),
            started_at_ms: chrono::Utc::now().timestamp_millis(),
            lost_pending: Mutex::new(HashMap::new()),
            scopes: Mutex::new(HashMap::new()),
            scope_refreshes: Mutex::new(HashMap::new()),
            known_humans: Mutex::new(KnownHumans::default()),
            deleted: Mutex::new(DeletedIdentities::default()),
            recent: Mutex::new(RecentMessages::default()),
            content_access: Mutex::new(HashSet::new()),
            #[cfg(test)]
            clearing_recent: Mutex::default(),
            contexts: Mutex::new(HashMap::new()),
            collectors: Mutex::new(HashMap::new()),
            cleanup_paused: Mutex::new(HashSet::new()),
            health_initialized: Mutex::new(HashSet::new()),
            report_slots: Arc::new(tokio::sync::Semaphore::new(32)),
        }
    }
}

impl SnapshotIngress {
    /// Queued capture items and their reserved bytes, for Bot Resources.
    pub fn pending(&self) -> (usize, usize) {
        (
            self.sender.max_capacity() - self.sender.capacity(),
            self.bytes.load(Ordering::Acquire),
        )
    }

    /// Called before the first await in READY/RESUME. Serenity invokes this
    /// callback on the shard runner before spawning either event handler.
    pub fn install_collector(&self, app: &Arc<BotState>, context: &Context) {
        let shard = context.shard_id.get() as u64;
        let generation = {
            let collectors = self.collectors.lock();
            collectors.get(&shard).copied().unwrap_or(0).wrapping_add(1)
        };
        let weak = Arc::downgrade(app);
        context
            .shard
            .add_collector(CollectorCallback(Box::new(move |event| {
                let Some(app) = weak.upgrade() else {
                    return false;
                };
                if app.snapshots.collectors.lock().get(&shard).copied() != Some(generation) {
                    return false;
                }
                if !matches!(
                    event,
                    Event::MessageCreate(_)
                        | Event::MessageUpdate(_)
                        | Event::MessageDelete(_)
                        | Event::MessageDeleteBulk(_)
                ) {
                    return true;
                }
                let context = app
                    .snapshots
                    .contexts
                    .lock()
                    .get(&shard)
                    .filter(|(current, _)| *current == generation)
                    .map(|(_, context)| context.clone());
                if let Some(context) = context {
                    app.snapshots.on_gateway_event(&app, context, event);
                } else {
                    return false;
                }
                true
            })));
        let mut collectors = self.collectors.lock();
        collectors.insert(shard, generation);
        self.contexts
            .lock()
            .insert(shard, (generation, context.clone()));
    }

    pub fn collector_active(&self, context: &Context) -> bool {
        let shard = context.shard_id.get() as u64;
        let collectors = self.collectors.lock();
        let contexts = self.contexts.lock();
        matches!(
            (collectors.get(&shard), contexts.get(&shard)),
            (Some(generation), Some((current, _))) if generation == current
        )
    }

    pub fn unhooked_delete(&self, guild: GuildId, channel: ChannelId, ids: &[MessageId]) {
        self.gap();
        self.mark_deleted(guild, channel, ids);
    }

    fn on_gateway_event(&self, app: &Arc<BotState>, context: Context, event: &Event) {
        match event {
            Event::MessageCreate(event) => self.create(app, context, &event.message),
            Event::MessageUpdate(event) => {
                let Some(observation) = edit_observation(event, chrono::Utc::now()) else {
                    return;
                };
                let known = event
                    .guild_id
                    .filter(|_| event.author.is_none())
                    .and_then(|guild| {
                        crate::logging::known_message_author(
                            app,
                            guild.get(),
                            event.channel_id.get(),
                            event.id.get(),
                        )
                    });
                let report = PendingEditReport::from_gateway(app, &context, event, known);
                let scope = event.guild_id.and_then(|guild| self.scope(guild.get()));
                let queued = self.edit(
                    app,
                    context.clone(),
                    event,
                    &observation,
                    report.clone(),
                    scope.as_ref(),
                );
                if !queued && let Some(report) = report {
                    self.submit_unqueued_edit(app, &context, scope, observation, report, false);
                }
            }
            Event::MessageDelete(event) => {
                if let Some(guild) = event.guild_id {
                    let queued = self.delete(
                        app,
                        context.clone(),
                        guild,
                        event.channel_id,
                        vec![event.message_id],
                        false,
                    );
                    if !queued
                        && let Some(report) = logging::observed_delete_report(
                            app,
                            guild,
                            event.channel_id,
                            event.message_id,
                            None,
                        )
                    {
                        submit_report(app, &context, report);
                    }
                }
            }
            Event::MessageDeleteBulk(event) => {
                if let Some(guild) = event.guild_id {
                    let ids = unique_ids(&event.ids);
                    let queued = self.delete(
                        app,
                        context.clone(),
                        guild,
                        event.channel_id,
                        ids.clone(),
                        true,
                    );
                    if !queued {
                        // No collector queue. Admit one report task when a slot
                        // is free. When it is not, observe inline: do not spawn
                        // a task that waits on configuration.
                        schedule_unqueued_bulk_delete(app, context, guild, event.channel_id, ids);
                    }
                }
            }
            _ => {}
        }
    }

    pub async fn maintain(&self, app: &BotState) -> std::time::Duration {
        self.maintain_at(app, None).await
    }

    async fn maintain_at(&self, app: &BotState, now_override: Option<i64>) -> std::time::Duration {
        self.recent
            .lock()
            .expire(now_override.unwrap_or_else(|| chrono::Utc::now().timestamp_millis()));
        self.deleted.lock().bloom.prune_expired();
        let stores = match app.tenant.usage_stores().await {
            Ok(stores) => stores,
            Err(error) => {
                if !crate::db::is_primary_outage(&error) {
                    tracing::warn!("snapshot maintenance catalog unavailable: {error:#}");
                }
                self.gap();
                return std::time::Duration::from_secs(30);
            }
        };
        let mut idle = true;
        let mut active = vec![true; stores.len()];
        // One batch per store per round. A known backlog gets prompt follow-up,
        // with a scheduler yield so gateway and scope refresh keep running.
        while active.iter().any(|pending| *pending) {
            for (index, entry) in stores.iter().enumerate() {
                if !active[index] {
                    continue;
                }
                let store_id = entry.registration.id().as_str();
                let Some(store) = entry.handle.as_ref() else {
                    self.cleanup_paused.lock().insert(store_id.to_owned());
                    idle = false;
                    active[index] = false;
                    self.gap_store(store_id);
                    continue;
                };
                let now = now_override.unwrap_or_else(|| chrono::Utc::now().timestamp_millis());
                if !self.health_initialized.lock().contains(store_id) {
                    let lost = self.take_loss(store_id);
                    let initialized = store
                        .update_snapshot_health(SnapshotHealthUpdate {
                            epoch: self.epoch.current(),
                            state: SnapshotHealthState::Paused,
                            reason: Some("gateway_gap"),
                            observed_at_ms: None,
                            lost_delta: lost,
                            now_ms: now,
                        })
                        .await
                        .is_ok();
                    if initialized {
                        self.health_initialized.lock().insert(store_id.to_owned());
                    } else {
                        idle = false;
                        self.restore_loss(store_id, lost);
                        self.cleanup_paused.lock().insert(store_id.to_owned());
                    }
                }
                let expired = match store.expire_snapshots(100, now).await {
                    Ok(count) => count,
                    Err(error) => {
                        if !crate::db::is_primary_outage(&error) {
                            tracing::warn!(store_id, "snapshot cleanup unavailable: {error:#}");
                        }
                        self.cleanup_paused.lock().insert(store_id.to_owned());
                        idle = false;
                        active[index] = false;
                        self.gap_store(store_id);
                        self.write_maintenance_pause(store_id, store, "cleanup_failed", now)
                            .await;
                        continue;
                    }
                };
                let usage = match store.measure_usage(false).await {
                    Ok(usage) => usage,
                    Err(error) => {
                        if !crate::db::is_primary_outage(&error) {
                            tracing::warn!(
                                store_id,
                                "snapshot usage measurement unavailable: {error:#}"
                            );
                        }
                        self.cleanup_paused.lock().insert(store_id.to_owned());
                        idle = false;
                        active[index] = false;
                        self.gap_store(store_id);
                        self.write_maintenance_pause(store_id, store, "measurement_failed", now)
                            .await;
                        continue;
                    }
                };
                let evicted = if pressure_cleanup_due(usage.allocated_bytes, usage.snapshot_count) {
                    match store.evict_snapshots(100, now).await {
                        Ok(count) => count,
                        Err(error) => {
                            if !crate::db::is_primary_outage(&error) {
                                tracing::warn!(
                                    store_id,
                                    "snapshot pressure cleanup unavailable: {error:#}"
                                );
                            }
                            self.cleanup_paused.lock().insert(store_id.to_owned());
                            idle = false;
                            active[index] = false;
                            self.gap_store(store_id);
                            self.write_maintenance_pause(store_id, store, "cleanup_failed", now)
                                .await;
                            continue;
                        }
                    }
                } else {
                    0
                };
                if usage.allocated_bytes < jmodguard::capacity::SNAPSHOT_PAUSE_BYTES
                    && !app.db.capacity_runtime_status().startup_deferred
                    && self.health_initialized.lock().contains(store_id)
                {
                    self.cleanup_paused.lock().remove(store_id);
                }
                idle &= expired == 0 && evicted == 0;
                active[index] = expired == 100 || evicted == 100;
                let verified_content = {
                    let access = self.content_access.lock();
                    self.scopes.lock().iter().any(|(guild, (_, candidate))| {
                        candidate.placement().store_id().as_str() == store_id
                            && access.contains(guild)
                    })
                };
                let status = if !app.cfg.bot.message_capture_enabled {
                    (SnapshotHealthState::Disabled, Some("disabled"))
                } else if app.db.capacity_runtime_status().startup_deferred {
                    (SnapshotHealthState::Paused, Some("startup_deferred"))
                } else if usage.allocated_bytes >= jmodguard::capacity::SNAPSHOT_PAUSE_BYTES
                    || usage
                        .snapshot_health
                        .as_ref()
                        .is_some_and(|health| health.capacity_paused)
                {
                    (SnapshotHealthState::Paused, Some("capacity"))
                } else if self.cleanup_paused.lock().contains(store_id) {
                    (SnapshotHealthState::Paused, Some("cleanup_failed"))
                } else if !verified_content {
                    (SnapshotHealthState::Unavailable, Some("content_access"))
                } else {
                    (SnapshotHealthState::Active, None)
                };
                let (state, reason) = status;
                let lost = self.take_loss(store_id);
                if store
                    .update_snapshot_health(SnapshotHealthUpdate {
                        epoch: self.epoch.current(),
                        state,
                        reason,
                        observed_at_ms: None,
                        lost_delta: lost,
                        now_ms: now,
                    })
                    .await
                    .is_err()
                {
                    idle = false;
                    self.restore_loss(store_id, lost);
                }
            }
            tokio::task::yield_now().await;
        }
        std::time::Duration::from_secs(if idle { 120 } else { 30 })
    }

    async fn write_maintenance_pause(
        &self,
        store_id: &str,
        store: &GuildDataStore,
        reason: &'static str,
        now_ms: i64,
    ) {
        let lost = self.take_loss(store_id);
        if store
            .update_snapshot_health(SnapshotHealthUpdate {
                epoch: self.epoch.current(),
                state: SnapshotHealthState::Paused,
                reason: Some(reason),
                observed_at_ms: None,
                lost_delta: lost,
                now_ms,
            })
            .await
            .is_err()
        {
            self.restore_loss(store_id, lost);
        }
    }

    fn begin_scope_refresh(&self, cache: &Cache, guild: GuildId) -> Option<ScopeRefresh<'_>> {
        let mut refreshes = self.scope_refreshes.lock();
        let cached = cache.guild(guild).filter(|guild| !guild.unavailable)?;
        let joined_at_ns = cached
            .joined_at
            .timestamp_nanos_opt()
            .filter(|joined| *joined > 0)?;
        let token = Arc::new(joined_at_ns);
        refreshes.insert(guild.get(), Arc::clone(&token));
        Some(ScopeRefresh {
            ingress: self,
            guild,
            token,
        })
    }

    pub async fn refresh_scope(&self, app: &BotState, cache: &Cache, guild: GuildId) {
        let Ok(guild_id) = i64::try_from(guild.get()) else {
            self.gap();
            return;
        };
        let Some(refresh) = self.begin_scope_refresh(cache, guild) else {
            return;
        };
        let (enrollment, placement) =
            match crate::db::guild_stores::enrolled_guild_placement(&app.db, guild_id).await {
                Ok(Some((enrollment, placement))) => {
                    if !scope_membership_matches(*refresh.token, enrollment.joined_at_ns) {
                        refresh.publish(cache, None);
                        return;
                    }
                    (enrollment, placement)
                }
                Ok(None) => {
                    refresh.publish(cache, None);
                    return;
                }
                Err(error) => {
                    tracing::warn!(
                        guild_id,
                        "snapshot scope refresh enrollment unavailable: {error:#}"
                    );
                    return;
                }
            };
        let Some(placement) = placement else {
            tracing::warn!(
                guild_id,
                "snapshot scope refresh tenant scope unavailable: this server is not assigned a guild store"
            );
            return;
        };
        match GuildDataScope::new(placement, enrollment) {
            Ok(scope) => refresh.publish(cache, Some(scope)),
            Err(error) => {
                tracing::warn!(
                    guild_id,
                    "snapshot scope refresh tenant scope unavailable: {error:#}"
                );
            }
        }
    }

    pub fn clear_guild(&self, cache: &Cache, guild_id: GuildId) {
        let guild = guild_id.get();
        {
            // GuildDelete can finish after GuildCreate has installed a new
            // cache entry. Match publication's lock order and keep that membership.
            let mut refreshes = self.scope_refreshes.lock();
            let cached = cache.guild(guild_id);
            let current_join = cached
                .as_ref()
                .filter(|guild| !guild.unavailable)
                .and_then(|guild| guild.joined_at.timestamp_nanos_opt())
                .filter(|joined| *joined > 0);
            if !refreshes
                .get(&guild)
                .is_some_and(|join| Some(**join) == current_join)
            {
                refreshes.remove(&guild);
            }
            let mut scopes = self.scopes.lock();
            if !scopes
                .get(&guild)
                .is_some_and(|(join, _)| Some(*join) == current_join)
            {
                scopes.remove(&guild);
            }
        }
        {
            // `mark_deleted` takes this lock while holding `deleted`, and
            // `remember_recent` takes `deleted` while holding `recent`. Release
            // it before `recent` so the three cannot form a cycle.
            let mut known = self.known_humans.lock();
            known.entries.retain(|(g, _, _)| *g != guild);
            known.order.retain(|((g, _, _), _)| *g != guild);
        }
        self.content_access.lock().remove(&guild);
        #[cfg(test)]
        if let Some(clearing) = self.clearing_recent.lock().take() {
            clearing.send(()).unwrap();
        }
        self.recent.lock().clear_guild(guild);
        self.gap();
    }

    pub fn gap(&self) {
        self.epoch.mark_gap();
    }

    /// Drop one author's messages from the process-only copy, for a deletion request.
    pub fn forget_author(&self, guild: i64, author: i64) {
        if let Ok(guild) = u64::try_from(guild) {
            self.recent.lock().clear_author(guild, author);
        }
    }

    fn gap_scope(&self, scope: &GuildDataScope) {
        self.gap_scope_messages(scope, 1);
    }

    /// One coverage discontinuity for a failed shared write, with `messages`
    /// added to the store's pending loss. A single message stays on `gap_scope`.
    fn gap_scope_messages(&self, scope: &GuildDataScope, messages: u64) {
        if messages == 0 {
            return;
        }
        if messages == 1 {
            self.gap_store(scope.placement().store_id().as_str());
            return;
        }
        self.gap();
        let key = scope.placement().store_id().as_str().to_owned();
        let mut pending = self.lost_pending.lock();
        let count = pending.entry(key).or_default();
        *count = count.saturating_add(messages);
    }

    fn gap_store(&self, store_id: &str) {
        self.gap();
        let key = store_id.to_owned();
        let mut pending = self.lost_pending.lock();
        let count = pending.entry(key).or_default();
        *count = count.saturating_add(1);
    }

    fn take_loss(&self, store_id: &str) -> u64 {
        self.lost_pending.lock().remove(store_id).unwrap_or(0)
    }

    fn restore_loss(&self, store_id: &str, lost: u64) {
        if lost == 0 {
            return;
        }
        let mut pending = self.lost_pending.lock();
        let count = pending.entry(store_id.to_owned()).or_default();
        *count = count.saturating_add(lost);
    }

    fn capture_paused(&self, scope: &GuildDataScope) -> bool {
        self.cleanup_paused
            .lock()
            .contains(scope.placement().store_id().as_str())
    }

    fn scope(&self, guild: u64) -> Option<GuildDataScope> {
        self.scopes
            .lock()
            .get(&guild)
            .map(|(_, scope)| scope.clone())
    }

    fn remember_human(&self, key: Key) {
        let mut known = self.known_humans.lock();
        if known.entries.contains(&key) {
            return;
        }
        while known
            .order
            .front()
            .is_some_and(|(_, at)| at.elapsed() >= Duration::from_secs(86400))
            || known.order.len() >= MAX_KNOWN
        {
            let Some((oldest, at)) = known.order.pop_front() else {
                break;
            };
            if known.entries.remove(&oldest) && at.elapsed() < Duration::from_secs(86400) {
                self.gap();
            }
        }
        known.entries.insert(key);
        known.order.push_back((key, Instant::now()));
    }

    fn known_human(&self, key: Key) -> bool {
        self.known_humans.lock().entries.contains(&key)
    }

    fn deleted(&self, key: Key) -> bool {
        let deleted = self.deleted.lock();
        deleted.knowledge(key).blocks_capture()
    }

    pub(crate) fn deletion_recorded(
        &self,
        guild: GuildId,
        channel: ChannelId,
        id: MessageId,
    ) -> bool {
        self.deleted((guild.get(), channel.get(), id.get()))
    }

    pub(crate) fn mark_deleted(&self, guild: GuildId, channel: ChannelId, ids: &[MessageId]) {
        let mut deleted = self.deleted.lock();
        for id in ids {
            let key = (guild.get(), channel.get(), id.get());
            deleted.bloom.insert(key);
            if let std::collections::hash_map::Entry::Vacant(entry) = deleted.exact.entry(key) {
                let at = Instant::now();
                entry.insert(at);
                deleted.order.push_back((key, at));
            }
        }
        while deleted
            .order
            .front()
            .is_some_and(|(_, at)| at.elapsed() >= TOMBSTONE_KEEP)
            || deleted.order.len() > MAX_KNOWN
        {
            let Some((key, at)) = deleted.order.pop_front() else {
                break;
            };
            if deleted
                .exact
                .get(&key)
                .is_some_and(|current| *current == at)
            {
                deleted.exact.remove(&key);
            }
        }
        let mut known = self.known_humans.lock();
        for id in ids {
            known
                .entries
                .remove(&(guild.get(), channel.get(), id.get()));
        }
        drop(known);
        drop(deleted);
        // `remember_recent` checks deletion while holding this lock, so a
        // concurrent observation cannot leave a deleted message cached.
        let mut recent = self.recent.lock();
        for id in ids {
            recent.remove((guild.get(), channel.get(), id.get()));
        }
    }

    fn remember_recent(
        &self,
        scope: &GuildDataScope,
        observation: &SnapshotObservation,
        allow_insert: bool,
    ) -> Option<MessageSnapshot> {
        let guild = scope.guild_id() as u64;
        let key = (
            guild,
            observation.channel_id as u64,
            observation.message_id as u64,
        );
        let mut recent = self.recent.lock();
        // `clear_guild` removes the captured scope before it clears this cache,
        // and scope refresh replaces it. Checking it under this lock keeps work
        // queued under an old membership from restoring or reading old rows.
        if !self.scope_is_current(scope) || self.deleted.lock().knowledge(key).blocks_capture() {
            return None;
        }
        recent.observe(
            scope,
            observation,
            allow_insert,
            chrono::Utc::now().timestamp_millis(),
        )
    }

    fn scope_is_current(&self, scope: &GuildDataScope) -> bool {
        self.scopes
            .lock()
            .get(&(scope.guild_id() as u64))
            .is_some_and(|(_, current)| same_scope(current, scope))
    }

    /// Always removes the cached copy; it is returned only while the deleting
    /// work's scope is still the captured one.
    fn take_recent(
        &self,
        scope: &GuildDataScope,
        channel: ChannelId,
        id: MessageId,
    ) -> Option<MessageSnapshot> {
        let mut recent = self.recent.lock();
        let row = recent.take(
            (scope.guild_id() as u64, channel.get(), id.get()),
            scope,
            chrono::Utc::now().timestamp_millis(),
        )?;
        self.scope_is_current(scope).then_some(row)
    }

    fn enqueue(
        &self,
        app: &Arc<BotState>,
        context: Context,
        scope: GuildDataScope,
        body: Body,
    ) -> bool {
        let bytes = body.pending_bytes();
        if bytes > MAX_PENDING_BYTES {
            self.gap_scope(&scope);
            return false;
        }
        if self.reserve_bytes(bytes) == ByteAdmission::Refused {
            self.gap_scope(&scope);
            return false;
        }
        self.start_worker(app);
        let item = Work {
            scope: scope.clone(),
            context,
            body,
            bytes,
            epoch: self.epoch.current(),
        };
        if self.sender.try_send(item).is_err() {
            self.bytes.fetch_sub(bytes, Ordering::AcqRel);
            self.gap_scope(&scope);
            return false;
        }
        true
    }

    fn reserve_bytes(&self, bytes: usize) -> ByteAdmission {
        if self
            .bytes
            .try_update(Ordering::AcqRel, Ordering::Acquire, |old| {
                old.checked_add(bytes)
                    .filter(|next| *next <= MAX_PENDING_BYTES)
            })
            .is_ok()
        {
            ByteAdmission::Reserved
        } else {
            ByteAdmission::Refused
        }
    }

    fn start_worker(&self, app: &Arc<BotState>) {
        let receiver = self.receiver.lock().start();
        if let Some(receiver) = receiver {
            let app = Arc::clone(app);
            tokio::spawn(async move { run(app, receiver).await });
        }
    }

    pub fn create(&self, app: &Arc<BotState>, context: Context, message: &Message) {
        if !app.cfg.bot.message_capture_enabled
            || app.db.capacity_runtime_status().startup_deferred
            || message.author.bot
            || message.webhook_id.is_some()
        {
            return;
        }
        let Some(guild) = message.guild_id else {
            return;
        };
        if message.id.created_at().timestamp_millis() < self.started_at_ms {
            self.gap();
            return;
        }
        // A nonempty ordinary human message that does not mention this bot is
        // our observable proof that the privileged content field is delivered.
        // Discord can supply mention messages without the content intent.
        let bot_id = context.cache.current_user().id;
        if !message.content.is_empty() && !message.mentions.iter().any(|user| user.id == bot_id) {
            self.content_access.lock().insert(guild.get());
        }
        if !self.content_access.lock().contains(&guild.get()) {
            self.gap();
            return;
        }
        let Some(scope) = self.scope(guild.get()) else {
            self.gap();
            return;
        };
        let key = (guild.get(), message.channel_id.get(), message.id.get());
        self.remember_human(key);
        let observation = SnapshotObservation {
            channel_id: message.channel_id.get() as i64,
            message_id: message.id.get() as i64,
            created_at_ms: message.id.created_at().timestamp_millis(),
            observed_at_ms: chrono::Utc::now().timestamp_millis(),
            edit_at_ms: None,
            coverage_epoch: 0,
            fields: fields(
                Some(message.content.as_str()),
                Some(message.attachments.as_slice()),
                Some(message.author.id.get()),
                Some(message.author.name.as_str()),
            ),
        };
        let _ = self.enqueue(app, context, scope, Body::Create(observation));
    }

    fn edit(
        &self,
        app: &Arc<BotState>,
        context: Context,
        event: &MessageUpdateEvent,
        observation: &SnapshotObservation,
        report: Option<PendingEditReport>,
        scope: Option<&GuildDataScope>,
    ) -> bool {
        if !app.cfg.bot.message_capture_enabled
            || app.db.capacity_runtime_status().startup_deferred
            || event.author.as_ref().is_some_and(|author| author.bot)
            || event.webhook_id.flatten().is_some()
        {
            return false;
        }
        let Some(guild) = event.guild_id else {
            return false;
        };
        if !self.content_access.lock().contains(&guild.get()) {
            self.gap();
            return false;
        }
        let key = (guild.get(), event.channel_id.get(), event.id.get());
        let known_human = self.known_human(key);
        let explicit_non_webhook = event.webhook_id == Some(None);
        let allow_insert = event.author.as_ref().is_some_and(|author| !author.bot)
            && (known_human || explicit_non_webhook);
        if allow_insert {
            self.remember_human(key);
        }
        let Some(scope) = scope else {
            self.gap();
            return false;
        };
        self.enqueue(
            app,
            context,
            scope.clone(),
            Body::Edit(observation.clone(), report, allow_insert),
        )
    }

    pub(crate) fn report_unhooked_edit(
        &self,
        app: &Arc<BotState>,
        context: &Context,
        event: &MessageUpdateEvent,
        known_author_id: Option<u64>,
        received_at: chrono::DateTime<chrono::Utc>,
    ) {
        if let Some(report) = PendingEditReport::from_gateway(app, context, event, known_author_id)
            && let Some(observation) = edit_observation(event, received_at)
        {
            let scope = self.scope(report.report.guild_id.get());
            self.submit_unqueued_edit(app, context, scope, observation, report, true);
        }
    }

    fn submit_unqueued_edit(
        &self,
        app: &Arc<BotState>,
        context: &Context,
        scope: Option<GuildDataScope>,
        observation: SnapshotObservation,
        pending: PendingEditReport,
        unhooked: bool,
    ) {
        let guild = pending.report.guild_id.get();
        let channel = observation.channel_id;
        let message = observation.message_id;
        let key = (guild, channel as u64, message as u64);
        let scope = scope.filter(|_| self.content_access.lock().contains(&guild));
        let received_at_ms = observation.observed_at_ms;
        let within_retention =
            observation.created_at_ms.saturating_add(RECENT_LIFETIME_MS) > received_at_ms;
        let recent = self.recent.lock();
        let scope = scope.filter(|scope| self.scope_is_current(scope) && !self.deleted(key));
        let prior = scope
            .as_ref()
            .and_then(|scope| recent.get(key, scope, observation.observed_at_ms));
        drop(recent);

        let finish = move |ingress: &SnapshotIngress, prior: Option<&MessageSnapshot>| {
            let mut report = ingress.admit_edit_report(&observation, prior, pending)?;
            if let Some(before) = prior {
                logging::apply_retained_edit(&mut report, Some(before), None);
            }
            if unhooked {
                ingress.gap();
            }
            Some(report)
        };
        let Some(scope) = scope.filter(|_| {
            prior.is_none()
                && within_retention
                && app.cfg.bot.message_capture_enabled
                && !app.db.capacity_runtime_status().startup_deferred
        }) else {
            if let Some(report) = finish(self, prior.as_ref()) {
                submit_report(app, context, report);
            }
            return;
        };

        // A rejected capture must never write out of Gateway order. Read the
        // original membership's row inside an already bounded report task.
        let state = Arc::clone(app);
        dispatch_report_when_ready(app, context, async move {
            let read = async {
                let config = state.configs.get(&state.db, guild).await?;
                if !config.log_channels.contains_key("message_edit") {
                    return Ok(None);
                }
                let store = state.tenant.store(&scope).await?;
                store
                    .retained_snapshot(scope.clone(), channel, message)
                    .await
            };
            let prior = match tokio::time::timeout(
                Duration::from_secs(state.cfg.log.discord_timeout_secs),
                read,
            )
            .await
            {
                Ok(Ok(row)) => row,
                Ok(Err(error)) => {
                    tracing::debug!(
                        guild_id = guild,
                        "edit report snapshot unavailable: {error:#}"
                    );
                    None
                }
                Err(_) => None,
            };
            // A newer observation cannot establish what was known at receipt.
            // Millisecond ties are also unordered outside the capture worker.
            if !state.snapshots.scope_is_current(&scope)
                || state.snapshots.deleted(key)
                || prior
                    .as_ref()
                    .is_some_and(|row| row.last_observed_at_ms >= received_at_ms)
            {
                return None;
            }
            finish(&state.snapshots, prior.as_ref())
        });
    }

    fn admit_edit_report(
        &self,
        observation: &SnapshotObservation,
        prior: Option<&MessageSnapshot>,
        pending: PendingEditReport,
    ) -> Option<MessageReport> {
        let PendingEditReport { mut report, window } = pending;
        let edited_at_ms = observation.edit_at_ms?;
        let latest_cutoff =
            observation.observed_at_ms - logging::EDIT_REPORT_KEEP.as_millis() as i64;
        let stale = edited_at_ms < latest_cutoff.max(self.started_at_ms);
        if !prior.map_or(!stale, |row| observation.changes_retained_edit(row)) {
            if stale {
                tracing::debug!(
                    guild_id = report.guild_id.get(),
                    channel_id = observation.channel_id,
                    message_id = observation.message_id,
                    "suppressed stale message edit without a retained change"
                );
            }
            return None;
        }
        if !window.claim(edited_at_ms) {
            return None;
        }
        if stale
            && let Some(at) = chrono::DateTime::from_timestamp_millis(observation.observed_at_ms)
        {
            report.vars.insert(
                "edit_observed_at".into(),
                crate::templates::format_timestamp(at),
            );
        }
        Some(report)
    }

    pub fn delete(
        &self,
        app: &Arc<BotState>,
        context: Context,
        guild: GuildId,
        channel: ChannelId,
        ids: Vec<MessageId>,
        bulk: bool,
    ) -> bool {
        let ids = unique_ids(&ids);
        let Some(scope) = self.scope(guild.get()) else {
            self.gap();
            self.mark_deleted(guild, channel, &ids);
            return false;
        };
        let queued = self.enqueue(
            app,
            context,
            scope,
            Body::Delete {
                guild,
                channel,
                ids: ids.clone(),
                bulk,
            },
        );
        if !queued {
            self.mark_deleted(guild, channel, &ids);
        }
        queued
    }
}

fn pressure_cleanup_due(allocated_bytes: u64, snapshot_count: Option<u64>) -> bool {
    allocated_bytes >= jmodguard::capacity::PRESSURE_BYTES && snapshot_count != Some(0)
}

fn edit_observation(
    event: &MessageUpdateEvent,
    received_at: chrono::DateTime<chrono::Utc>,
) -> Option<SnapshotObservation> {
    let edit_at = event.edited_timestamp?;
    if event.content.is_none() && event.attachments.is_none() {
        return None;
    }
    Some(SnapshotObservation {
        channel_id: event.channel_id.get() as i64,
        message_id: event.id.get() as i64,
        created_at_ms: event.id.created_at().timestamp_millis(),
        observed_at_ms: received_at.timestamp_millis(),
        edit_at_ms: Some(edit_at.timestamp_millis()),
        coverage_epoch: 0,
        fields: fields(
            event.content.as_deref(),
            event.attachments.as_deref(),
            event.author.as_ref().map(|author| author.id.get()),
            event.author.as_ref().map(|author| author.name.as_str()),
        ),
    })
}

fn clip_bytes(value: &str, limit: usize) -> (String, bool) {
    if value.len() <= limit {
        return (value.to_string(), false);
    }
    let mut cut = limit;
    while !value.is_char_boundary(cut) {
        cut -= 1;
    }
    (value[..cut].to_string(), true)
}

fn fields(
    content: Option<&str>,
    attachments: Option<&[serenity::model::channel::Attachment]>,
    author_id: Option<u64>,
    author_name: Option<&str>,
) -> SnapshotFields {
    let (content, content_truncated, content_original_bytes) = match content {
        Some(value) => {
            let (clipped, truncated) = clip_bytes(value, MAX_TEXT_BYTES);
            (Some(clipped), truncated, Some(value.len() as i64))
        }
        None => (None, false, None),
    };
    let (attachments, attachments_truncated, attachments_omitted) = match attachments {
        Some(items) => {
            let mut out = Vec::new();
            let mut bytes = 0usize;
            let mut metadata_clipped = false;
            for attachment in items {
                let (filename, filename_clipped) = clip_bytes(&attachment.filename, 256);
                let (url, url_clipped) = clip_bytes(&attachment.url, 1024);
                let (content_type, type_clipped) = match attachment.content_type.as_deref() {
                    Some(value) => {
                        let (clipped, truncated) = clip_bytes(value, 128);
                        (Some(clipped), truncated)
                    }
                    None => (None, false),
                };
                let (description, description_clipped) = clip_bytes(
                    attachment.description.as_deref().unwrap_or_default(),
                    SnapshotAttachment::MAX_DESCRIPTION_BYTES,
                );
                let entry = SnapshotAttachment {
                    description: Some(description),
                    id: attachment.id.get() as i64,
                    filename,
                    size: u64::from(attachment.size),
                    content_type,
                    url,
                };
                let encoded =
                    serde_json::to_vec(&entry).map_or(MAX_ATTACHMENTS_BYTES + 1, |v| v.len());
                if bytes.saturating_add(encoded) > MAX_ATTACHMENTS_BYTES {
                    break;
                }
                bytes += encoded;
                metadata_clipped |=
                    filename_clipped || url_clipped || type_clipped || description_clipped;
                out.push(entry);
            }
            let omitted = items.len().saturating_sub(out.len());
            (
                Some(out),
                metadata_clipped || omitted > 0,
                Some(omitted as i64),
            )
        }
        None => (None, false, None),
    };
    SnapshotFields {
        content,
        content_truncated,
        content_original_bytes,
        attachments,
        attachments_truncated,
        attachments_omitted,
        author_id: author_id.map(|id| id as i64),
        author_name: author_name.map(|name| clip_bytes(name, 256).0),
    }
}

fn estimated_bytes(observation: &SnapshotObservation) -> usize {
    fields_bytes(&observation.fields)
}

fn fields_bytes(fields: &SnapshotFields) -> usize {
    256usize
        .saturating_add(fields.content.as_ref().map_or(0, String::len))
        .saturating_add(fields.author_name.as_ref().map_or(0, String::len))
        .saturating_add(fields.attachments.as_ref().map_or(0, |items| {
            items
                .iter()
                .map(|item| {
                    item.filename.len()
                        + item.description.as_ref().map_or(0, String::len)
                        + item.url.len()
                        + item.content_type.as_ref().map_or(0, String::len)
                        + 64
                })
                .sum()
        }))
}

fn capture_enabled(config: &crate::state::CachedGuildConfig) -> bool {
    [
        "message_edit",
        "message_delete",
        "message_bulk_delete",
        "automod_delete",
    ]
    .iter()
    .any(|event| config.log_channels.contains_key(*event))
}

// Admission stays next to the write for both a drain and each pressure-split
// item. Recheck cleanup pause and deletion identity after the configuration
// await: a deletion can arrive while a preceding split item finishes eviction.
async fn observe_configured_creates(
    app: &BotState,
    store: &GuildDataStore,
    scope: &GuildDataScope,
    observations: Vec<SnapshotObservation>,
) -> anyhow::Result<Vec<Option<SnapshotOutcome>>> {
    let mut outcomes = vec![None; observations.len()];
    let mut admitted = Vec::with_capacity(observations.len());
    let mut indices = Vec::with_capacity(observations.len());
    for (index, observation) in observations.into_iter().enumerate() {
        let guild = scope.guild_id() as u64;
        match app.configs.get(&app.db, guild).await {
            Ok(config) if capture_enabled(&config) => {
                // The memory copy follows this per-row decision, so a drained
                // create is not cached under an earlier item's configuration.
                app.snapshots.remember_recent(scope, &observation, true);
                let key = (
                    scope.guild_id() as u64,
                    observation.channel_id as u64,
                    observation.message_id as u64,
                );
                if app.snapshots.capture_paused(scope) || app.snapshots.deleted(key) {
                    app.snapshots.gap_scope(scope);
                    continue;
                }
                indices.push(index);
                admitted.push(observation);
            }
            Ok(_) => {}
            Err(error) => {
                tracing::warn!("message snapshot config unavailable: {error:#}");
                app.snapshots.gap_scope(scope);
                if app
                    .configs
                    .last_known(guild)
                    .is_some_and(|cfg| capture_enabled(&cfg))
                {
                    app.snapshots.remember_recent(scope, &observation, true);
                }
            }
        }
    }
    if admitted.is_empty() {
        return Ok(outcomes);
    }
    // Configuration loads are the awaits in this function. Yield once so a
    // cleanup pause or deletion that arrived during those loads is visible,
    // then re-check every row that is about to share one write.
    tokio::task::yield_now().await;
    if app.snapshots.capture_paused(scope) {
        for _ in &admitted {
            app.snapshots.gap_scope(scope);
        }
        return Ok(outcomes);
    }
    let mut ready = Vec::with_capacity(admitted.len());
    let mut ready_indices = Vec::with_capacity(admitted.len());
    for (index, observation) in indices.into_iter().zip(admitted) {
        let key = (
            scope.guild_id() as u64,
            observation.channel_id as u64,
            observation.message_id as u64,
        );
        if app.snapshots.deleted(key) {
            app.snapshots.gap_scope(scope);
            continue;
        }
        ready_indices.push(index);
        ready.push(observation);
    }
    if ready.is_empty() {
        return Ok(outcomes);
    }
    let stored = match store.observe_snapshots(scope.clone(), ready).await {
        Ok(stored) => stored,
        Err(error) => {
            // Capacity splits roll back and are retried one row at a time.
            // Any other failure is one store call: one discontinuity, and one
            // lost message per row that call was responsible for.
            if !matches!(
                error.downcast_ref::<SnapshotError>(),
                Some(SnapshotError::BatchCapacity)
            ) {
                app.snapshots
                    .gap_scope_messages(scope, ready_indices.len() as u64);
            }
            return Err(error);
        }
    };
    for (index, outcome) in ready_indices.into_iter().zip(stored) {
        outcomes[index] = Some(outcome);
    }
    Ok(outcomes)
}

async fn run(app: Arc<BotState>, mut receiver: mpsc::Receiver<Work>) {
    let mut health: HashMap<String, (Instant, SnapshotHealthState, Option<&'static str>)> =
        HashMap::new();
    let mut pending = None;
    while let Some(mut work) = match pending.take() {
        Some(work) => Some(work),
        None => receiver.recv().await,
    } {
        app.snapshots.bytes.fetch_sub(work.bytes, Ordering::AcqRel);
        let guild = work.scope.guild_id() as u64;
        let (config, config_load_failed) = match app.configs.get(&app.db, guild).await {
            Ok(cfg) => (Some(cfg), false),
            Err(error) => {
                tracing::warn!("message snapshot config unavailable: {error:#}");
                app.snapshots.gap_scope(&work.scope);
                (None, true)
            }
        };
        let configured = config.as_ref().is_some_and(|cfg| capture_enabled(cfg));
        // The memory cache keeps the last loaded eligibility while configuration
        // reads fail, so a database stall does not also empty it.
        let cache_configured = configured
            || (config_load_failed
                && app
                    .configs
                    .last_known(guild)
                    .is_some_and(|cfg| capture_enabled(&cfg)));
        let cached_row = match &work.body {
            Body::Create(observation) if cache_configured => {
                app.snapshots
                    .remember_recent(&work.scope, observation, true);
                None
            }
            Body::Edit(observation, _, allow_insert) if cache_configured => app
                .snapshots
                .remember_recent(&work.scope, observation, *allow_insert),
            _ => None,
        };
        let cached_before = cached_row.as_ref();
        let store = match app.tenant.store(&work.scope).await {
            Ok(store) => store,
            Err(error) => {
                tracing::warn!("message snapshot store unavailable: {error:#}");
                // A failed configuration read already charged this item.
                if !config_load_failed {
                    app.snapshots.gap_scope(&work.scope);
                }
                match work.body {
                    Body::Edit(observation, Some(report), _) => {
                        let Some(mut report) =
                            app.snapshots
                                .admit_edit_report(&observation, cached_before, report)
                        else {
                            continue;
                        };
                        if cached_before.is_some() {
                            logging::apply_retained_edit(&mut report, cached_before, None);
                        } else {
                            report
                                .vars
                                .insert("coverage".into(), "snapshot storage unavailable".into());
                        }
                        submit_report(&app, &work.context, report);
                    }
                    Body::Delete {
                        guild,
                        channel,
                        ids,
                        bulk: false,
                    } => {
                        let cached = ids
                            .first()
                            .and_then(|id| app.snapshots.take_recent(&work.scope, channel, *id));
                        app.snapshots.mark_deleted(guild, channel, &ids);
                        if let Some(id) = ids.first()
                            && let Some(mut report) = logging::observed_delete_report(
                                &app,
                                guild,
                                channel,
                                *id,
                                cached.as_ref(),
                            )
                        {
                            if cached.is_none() {
                                report.vars.insert(
                                    "coverage".into(),
                                    "snapshot storage unavailable".into(),
                                );
                            }
                            submit_report(&app, &work.context, report);
                        }
                    }
                    Body::Delete {
                        guild,
                        channel,
                        ids,
                        bulk: true,
                    } => {
                        let cached = ids
                            .iter()
                            .map(|id| app.snapshots.take_recent(&work.scope, channel, *id))
                            .collect();
                        app.snapshots.mark_deleted(guild, channel, &ids);
                        submit_peeled_bulk_deletes(
                            &app,
                            &work.context,
                            guild,
                            channel,
                            ids,
                            cached,
                        )
                        .await;
                    }
                    _ => {}
                }
                continue;
            }
        };
        match &mut work.body {
            Body::Create(observation) => {
                if !configured {
                    continue;
                }
                if app.snapshots.capture_paused(&work.scope) {
                    app.snapshots.gap_scope(&work.scope);
                    continue;
                }
                let key = (
                    guild,
                    observation.channel_id as u64,
                    observation.message_id as u64,
                );
                if app.snapshots.deleted(key) {
                    app.snapshots.gap_scope(&work.scope);
                    continue;
                }
                observation.coverage_epoch = work.epoch;
                let mut observations = vec![observation.clone()];
                for _ in 1..SNAPSHOT_CAPTURE_BATCH {
                    let Ok(mut next) = receiver.try_recv() else {
                        break;
                    };
                    // Stop at any event/scope boundary. In particular, never
                    // move a create across a queued edit or deletion.
                    let same_scope = next.scope.placement() == work.scope.placement()
                        && next.scope.enrollment() == work.scope.enrollment();
                    if !same_scope || !matches!(next.body, Body::Create(_)) {
                        pending = Some(next);
                        break;
                    }
                    app.snapshots.bytes.fetch_sub(next.bytes, Ordering::AcqRel);
                    let Body::Create(next_observation) = &mut next.body else {
                        unreachable!()
                    };
                    let key = (
                        guild,
                        next_observation.channel_id as u64,
                        next_observation.message_id as u64,
                    );
                    if app.snapshots.deleted(key) {
                        app.snapshots.gap_scope(&next.scope);
                        continue;
                    }
                    next_observation.coverage_epoch = next.epoch;
                    observations.push(next_observation.clone());
                }
                let count = observations.len();
                let outcomes =
                    observe_configured_creates(&app, &store, &work.scope, observations.clone())
                        .await;
                let split = matches!(
                    outcomes
                        .as_ref()
                        .err()
                        .and_then(|e| e.downcast_ref::<SnapshotError>()),
                    Some(SnapshotError::BatchCapacity)
                );
                // A shared store error is one call, not one outcome per index.
                // `observe_configured_creates` already recorded its loss.
                if !split && let Err(error) = &outcomes {
                    tracing::warn!("message snapshot create unavailable: {error:#}");
                    update_health(
                        &app,
                        &store,
                        &work.scope,
                        &mut health,
                        SnapshotHealthState::Unavailable,
                        Some("database"),
                    )
                    .await;
                } else {
                    for index in 0..count {
                        // A split batch made no writes. Preserve the complete
                        // per-event sequence, including eviction and cleanup pause.
                        let single;
                        let outcome = if split {
                            if app.snapshots.capture_paused(&work.scope) {
                                app.snapshots.gap_scope(&work.scope);
                                continue;
                            }
                            single = observe_configured_creates(
                                &app,
                                &store,
                                &work.scope,
                                vec![observations[index].clone()],
                            )
                            .await;
                            single.as_ref().map(|outcomes| outcomes[0])
                        } else {
                            outcomes.as_ref().map(|outcomes| outcomes[index])
                        };
                        match outcome {
                            Ok(Some(SnapshotOutcome::Stored)) => {
                                update_health(
                                    &app,
                                    &store,
                                    &work.scope,
                                    &mut health,
                                    SnapshotHealthState::Active,
                                    None,
                                )
                                .await;
                            }
                            Ok(Some(SnapshotOutcome::Duplicate | SnapshotOutcome::Stale)) => {}
                            Ok(Some(SnapshotOutcome::CapacityRefused)) => {
                                app.snapshots.gap_scope(&work.scope);
                                handle_snapshot_capacity_refused(
                                    &app,
                                    &store,
                                    &work.scope,
                                    &mut health,
                                )
                                .await;
                            }
                            Ok(None) => {}
                            Ok(Some(_)) => app.snapshots.gap(),
                            Err(error) => {
                                tracing::warn!("message snapshot create unavailable: {error:#}");
                                update_health(
                                    &app,
                                    &store,
                                    &work.scope,
                                    &mut health,
                                    SnapshotHealthState::Unavailable,
                                    Some("database"),
                                )
                                .await;
                            }
                        }
                    }
                }
            }
            Body::Edit(observation, report, allow_insert) => {
                if app.snapshots.capture_paused(&work.scope) {
                    app.snapshots.gap_scope(&work.scope);
                    if let Some(mut report) = report.take().and_then(|report| {
                        app.snapshots
                            .admit_edit_report(observation, cached_before, report)
                    }) {
                        // The pause stops durable growth only; an eligible prior
                        // this process already observed still describes the edit.
                        let coverage = if cached_before.is_some() {
                            logging::apply_retained_edit(&mut report, cached_before, None);
                            "from memory cache; capture paused after cleanup failure"
                        } else {
                            "capture paused after cleanup failure"
                        };
                        report.vars.insert("coverage".into(), coverage.into());
                        submit_report(&app, &work.context, report);
                    }
                    continue;
                }
                let key = (
                    guild,
                    observation.channel_id as u64,
                    observation.message_id as u64,
                );
                if app.snapshots.deleted(key) {
                    app.snapshots.gap_scope(&work.scope);
                    if let Some(mut report) = report.take().and_then(|report| {
                        app.snapshots.admit_edit_report(observation, None, report)
                    }) {
                        report
                            .vars
                            .insert("before".into(), "unavailable (capture gap)".into());
                        report.vars.insert(
                            "coverage".into(),
                            "deletion identity saturation; capture unavailable".into(),
                        );
                        submit_report(&app, &work.context, report);
                    }
                    continue;
                }
                if !configured {
                    if config_load_failed
                        && let Some(mut report) = report.take().and_then(|report| {
                            app.snapshots
                                .admit_edit_report(observation, cached_before, report)
                        })
                    {
                        if cached_before.is_some() {
                            logging::apply_retained_edit(&mut report, cached_before, None);
                        } else {
                            report
                                .vars
                                .insert("coverage".into(), "configuration unavailable".into());
                        }
                        submit_report(&app, &work.context, report);
                    }
                    continue;
                }
                observation.coverage_epoch = work.epoch;
                let result = if *allow_insert {
                    store
                        .apply_snapshot_edit(work.scope.clone(), observation.clone())
                        .await
                } else {
                    store
                        .apply_snapshot_edit_existing(work.scope.clone(), observation.clone())
                        .await
                };
                match result {
                    Ok(transition) => {
                        if transition.outcome == SnapshotOutcome::Stale
                            || (transition.outcome == SnapshotOutcome::Duplicate
                                && transition.same_revision_before.is_none())
                        {
                            continue;
                        }
                        if !matches!(
                            transition.outcome,
                            SnapshotOutcome::Stored | SnapshotOutcome::Duplicate
                        ) {
                            app.snapshots.gap_scope(&work.scope);
                        }
                        match transition.outcome {
                            SnapshotOutcome::Stored => {
                                update_health(
                                    &app,
                                    &store,
                                    &work.scope,
                                    &mut health,
                                    SnapshotHealthState::Active,
                                    None,
                                )
                                .await
                            }
                            SnapshotOutcome::CapacityRefused => {
                                handle_snapshot_capacity_refused(
                                    &app,
                                    &store,
                                    &work.scope,
                                    &mut health,
                                )
                                .await;
                            }
                            _ => {}
                        }
                        let prior = match transition.outcome {
                            SnapshotOutcome::Stored => transition.before.as_ref().or(cached_before),
                            SnapshotOutcome::Duplicate => transition.same_revision_before.as_ref(),
                            SnapshotOutcome::CapacityRefused => {
                                transition.after.as_ref().or(cached_before)
                            }
                            SnapshotOutcome::Missing => cached_before,
                            _ => None,
                        };
                        if let Some(mut report) = report.take().and_then(|report| {
                            app.snapshots.admit_edit_report(observation, prior, report)
                        }) {
                            apply_transition_report(&mut report, &transition);
                            apply_cached_edit_prior(&mut report, &transition, cached_before);
                            submit_report(&app, &work.context, report);
                        }
                    }
                    Err(error) => {
                        tracing::warn!("message snapshot edit unavailable: {error:#}");
                        app.snapshots.gap_scope(&work.scope);
                        update_health(
                            &app,
                            &store,
                            &work.scope,
                            &mut health,
                            SnapshotHealthState::Unavailable,
                            Some("database"),
                        )
                        .await;
                        if let Some(mut report) = report.take().and_then(|report| {
                            app.snapshots
                                .admit_edit_report(observation, cached_before, report)
                        }) {
                            if cached_before.is_some() {
                                logging::apply_retained_edit(&mut report, cached_before, None);
                            } else {
                                report.vars.insert(
                                    "coverage".into(),
                                    "snapshot storage unavailable".into(),
                                );
                            }
                            submit_report(&app, &work.context, report);
                        }
                    }
                }
            }
            Body::Delete {
                guild,
                channel,
                ids,
                bulk,
            } => {
                if *bulk {
                    ids.retain(|id| !app.snapshots.deletion_recorded(*guild, *channel, *id));
                    if ids.is_empty() {
                        continue;
                    }
                }
                if !*bulk
                    && ids
                        .first()
                        .is_some_and(|id| app.snapshots.deletion_recorded(*guild, *channel, *id))
                {
                    continue;
                }
                let now = chrono::Utc::now().timestamp_millis();
                let mut transcript = logging::BulkTranscript::new(ids.len());
                let mut peeled_reports = Vec::new();
                let ignored_authors = bulk_ignored_authors(config.as_deref());
                let automod_individual = config
                    .as_ref()
                    .is_some_and(|cfg| logging::channel_for(cfg, "automod_delete").is_some());
                // Always consume the cached copy; it fills in only for a missing
                // or unreadable stored row.
                let cached: Vec<_> = ids
                    .iter()
                    .map(|id| app.snapshots.take_recent(&work.scope, *channel, *id))
                    .collect();
                let mut single = None;
                let mut single_unknown = false;
                for (chunk, cached_chunk) in ids.chunks(100).zip(cached.chunks(100)) {
                    let values = chunk.iter().map(|id| id.get() as i64).collect();
                    match store
                        .take_snapshots_at_epoch(
                            work.scope.clone(),
                            channel.get() as i64,
                            values,
                            now,
                            app.snapshots.epoch.current(),
                        )
                        .await
                    {
                        Ok(rows) => {
                            for ((id, row), cached) in chunk.iter().zip(rows).zip(cached_chunk) {
                                let row = row.or_else(|| cached.clone());
                                if *bulk {
                                    let placement = logging::place_bulk_delete(
                                        &app,
                                        *guild,
                                        *channel,
                                        *id,
                                        row.as_ref(),
                                        !automod_individual,
                                    );
                                    let author_filtered = row
                                        .as_ref()
                                        .and_then(|row| row.fields.author_id)
                                        .is_some_and(|author| ignored_authors.contains(&author));
                                    if let Some(report) = record_observed_bulk_member(
                                        &mut transcript,
                                        *id,
                                        row.as_ref(),
                                        placement,
                                        automod_individual,
                                        author_filtered,
                                        false,
                                    ) {
                                        peeled_reports.push(report);
                                    }
                                } else {
                                    single = row;
                                }
                            }
                        }
                        Err(error) => {
                            tracing::warn!("message snapshot delete unavailable: {error:#}");
                            app.snapshots.gap_scope(&work.scope);
                            if *bulk {
                                for (id, cached) in chunk.iter().zip(cached_chunk) {
                                    peeled_reports.extend(record_unread_bulk_member(
                                        &app,
                                        UnreadBulkMember {
                                            guild: *guild,
                                            channel: *channel,
                                            id: *id,
                                            cached: cached.as_ref(),
                                            automod_individual,
                                            ignored_authors: &ignored_authors,
                                        },
                                        &mut transcript,
                                    ));
                                }
                            } else {
                                single = cached_chunk.first().cloned().flatten();
                                single_unknown = single.is_none();
                            }
                        }
                    }
                }
                app.snapshots.mark_deleted(*guild, *channel, ids);
                for report in peeled_reports {
                    dispatch_observed_report(&app, &work.context, report);
                }
                if *bulk {
                    let pending = transcript.pending_automod.clone();
                    if transcript.worth_sending() {
                        submit_bulk_report(&app, &work.context, *guild, *channel, transcript).await;
                    } else if !pending.is_empty() {
                        logging::settle_bulk_delivery(
                            &app,
                            work.context.http.as_ref(),
                            *guild,
                            *channel,
                            &pending,
                            logging::BulkDeliveryOutcome::Failed,
                        )
                        .await;
                    }
                } else if let Some(id) = ids.first()
                    && let Some(mut report) = logging::observed_delete_report(
                        &app,
                        *guild,
                        *channel,
                        *id,
                        single.as_ref(),
                    )
                {
                    if single_unknown {
                        report
                            .vars
                            .insert("coverage".into(), "snapshot storage unavailable".into());
                    }
                    submit_report(&app, &work.context, report);
                }
            }
        }
    }
}

fn apply_transition_report(report: &mut MessageReport, transition: &SnapshotTransition) {
    match transition.outcome {
        SnapshotOutcome::Stored | SnapshotOutcome::Duplicate => logging::apply_retained_edit(
            report,
            transition
                .before
                .as_ref()
                .or(transition.same_revision_before.as_ref()),
            transition.after.as_ref(),
        ),
        SnapshotOutcome::CapacityRefused => {
            // Storage returns the unchanged old row in `after` on refusal.
            // It can describe a prior retained observation, never this edit's
            // accepted after-state. Keep the update's supplied text/attachments.
            logging::apply_retained_edit(report, transition.after.as_ref(), None);
            report.vars.insert(
                "coverage".into(),
                if transition.after.is_some() {
                    "last retained observation; current edit not retained (capacity); observation gap"
                } else {
                    "prior observation unavailable; current edit not retained (capacity); observation gap"
                }
                .into(),
            );
        }
        outcome => {
            logging::apply_retained_edit(report, None, None);
            report.vars.insert(
                "coverage".into(),
                format!("retention unavailable: {outcome:?}; current edit not retained"),
            );
        }
    }
}

/// The store had no earlier row, e.g. its create write was lost while the
/// store was unavailable. Use the memory copy as the edit's prior observation;
/// the event's own fields stay the after-state.
fn apply_cached_edit_prior(
    report: &mut MessageReport,
    transition: &SnapshotTransition,
    cached_before: Option<&MessageSnapshot>,
) {
    let prior_absent = match transition.outcome {
        SnapshotOutcome::Stored => transition.before.is_none(),
        SnapshotOutcome::Missing => true,
        SnapshotOutcome::CapacityRefused => transition.after.is_none(),
        _ => false,
    };
    if !prior_absent || cached_before.is_none() {
        return;
    }
    logging::apply_retained_edit(report, cached_before, None);
    if transition.outcome == SnapshotOutcome::CapacityRefused {
        report.vars.insert(
            "coverage".into(),
            "from memory cache; current edit not retained (capacity); observation gap".into(),
        );
    }
}

async fn handle_snapshot_capacity_refused(
    app: &BotState,
    store: &GuildDataStore,
    scope: &GuildDataScope,
    health: &mut HashMap<String, (Instant, SnapshotHealthState, Option<&'static str>)>,
) {
    update_health(
        app,
        store,
        scope,
        health,
        SnapshotHealthState::Paused,
        Some("capacity"),
    )
    .await;
    if let Err(error) = store
        .evict_snapshots(100, chrono::Utc::now().timestamp_millis())
        .await
    {
        tracing::warn!("snapshot pressure eviction unavailable: {error:#}");
        app.snapshots
            .cleanup_paused
            .lock()
            .insert(scope.placement().store_id().as_str().to_owned());
        update_health(
            app,
            store,
            scope,
            health,
            SnapshotHealthState::Paused,
            Some("cleanup_failed"),
        )
        .await;
    }
    tokio::task::yield_now().await;
}

async fn update_health(
    app: &BotState,
    store: &GuildDataStore,
    scope: &GuildDataScope,
    recent: &mut HashMap<String, (Instant, SnapshotHealthState, Option<&'static str>)>,
    state: SnapshotHealthState,
    reason: Option<&'static str>,
) {
    let key = scope.placement().store_id().as_str().to_owned();
    if recent.get(&key).is_some_and(|(at, old, old_reason)| {
        *old == state && *old_reason == reason && at.elapsed() < Duration::from_secs(30)
    }) {
        return;
    }
    let now = chrono::Utc::now().timestamp_millis();
    let lost = app.snapshots.take_loss(&key);
    let update = SnapshotHealthUpdate {
        epoch: app.snapshots.epoch.current(),
        state,
        reason,
        observed_at_ms: (state == SnapshotHealthState::Active).then_some(now),
        lost_delta: lost,
        now_ms: now,
    };
    if store.update_snapshot_health(update).await.is_ok() {
        recent.insert(key, (Instant::now(), state, reason));
    } else {
        app.snapshots.restore_loss(&key, lost);
    }
}

pub(crate) fn acquire_report_slot(app: &BotState) -> Option<tokio::sync::OwnedSemaphorePermit> {
    match Arc::clone(&app.snapshots.report_slots).try_acquire_owned() {
        Ok(permit) => Some(permit),
        Err(_) => {
            logging::record_delivery_failure(app);
            None
        }
    }
}

fn schedule_unqueued_bulk_delete(
    app: &Arc<BotState>,
    context: Context,
    guild: GuildId,
    channel: ChannelId,
    ids: Vec<MessageId>,
) {
    if let Some(permit) = acquire_report_slot(app) {
        let app = Arc::clone(app);
        let context = context.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let cached = vec![None; ids.len()];
            submit_peeled_bulk_deletes_admitted(&app, &context, guild, channel, ids, cached).await;
        });
    } else {
        observe_unadmitted_bulk_delete(app, &context, guild, channel, &ids);
    }
}

/// Report slots are full. Observe on this caller. A confirmed automod report
/// is spawned only after a delivery permit is already held.
fn observe_unadmitted_bulk_delete(
    app: &Arc<BotState>,
    context: &Context,
    guild: GuildId,
    channel: ChannelId,
    ids: &[MessageId],
) {
    for id in ids {
        let placement = logging::place_bulk_delete(app, guild, channel, *id, None, false);
        if let Some(report) = placement
            .report
            .filter(|report| report.event == "automod_delete")
        {
            dispatch_delivery_admitted_report(app, context, report);
        }
    }
}

fn dispatch_observed_report(app: &Arc<BotState>, context: &Context, report: MessageReport) {
    dispatch_report_when_ready(app, context, std::future::ready(Some(report)));
}

fn dispatch_report_when_ready(
    app: &Arc<BotState>,
    context: &Context,
    report: impl Future<Output = Option<MessageReport>> + Send + 'static,
) {
    let slot = Arc::clone(&app.snapshots.report_slots)
        .try_acquire_owned()
        .ok();
    let reservation = if slot.is_none() {
        let Some(reservation) = logging::reserve_log_delivery(app) else {
            return;
        };
        Some(reservation)
    } else {
        None
    };
    let app = Arc::clone(app);
    let context = context.clone();
    tokio::spawn(async move {
        let _slot = slot;
        if let Some(report) = report.await {
            logging::emit_message_report(&app, context.http.as_ref(), report, reservation).await;
        }
    });
}

fn dispatch_delivery_admitted_report(
    app: &Arc<BotState>,
    context: &Context,
    report: MessageReport,
) {
    let Some(reservation) = logging::reserve_log_delivery(app) else {
        return;
    };
    let app = Arc::clone(app);
    let context = context.clone();
    tokio::spawn(async move {
        logging::emit_message_report(&app, context.http.as_ref(), report, Some(reservation)).await;
    });
}

fn record_observed_bulk_member(
    transcript: &mut logging::BulkTranscript,
    id: MessageId,
    row: Option<&crate::db::guild_data::MessageSnapshot>,
    placement: logging::BulkDeletePlacement,
    automod_individual: bool,
    author_filtered: bool,
    storage_unknown: bool,
) -> Option<MessageReport> {
    let report = placement.report;
    if logging::peel_automod_from_bulk(&report, automod_individual) {
        transcript.peel_automod_delete();
        return report;
    }
    // Cap miss or a concurrent REST replay: the id has no bulk row, so it must
    // not stay in a transcript that can still be sent.
    if report.is_none() && !placement.reserved_pending {
        transcript.drop_unreserved();
        return None;
    }
    if placement.reserved_pending {
        transcript.keep_pending_automod(id);
    }
    if author_filtered {
        transcript.push_filtered();
    } else if storage_unknown {
        transcript.push_unknown(id);
    } else {
        transcript.push(id, row);
    }
    None
}

pub(crate) fn peel_automod_bulk_chunk(
    app: &Arc<BotState>,
    guild: GuildId,
    channel: ChannelId,
    ids: &[MessageId],
    transcript: &mut logging::BulkTranscript,
    automod_individual: bool,
) -> Vec<MessageReport> {
    let mut peeled = Vec::new();
    for id in ids {
        let placement =
            logging::place_bulk_delete(app, guild, channel, *id, None, !automod_individual);
        if let Some(report) = record_observed_bulk_member(
            transcript,
            *id,
            None,
            placement,
            automod_individual,
            false,
            true,
        ) {
            peeled.push(report);
        }
    }
    peeled
}

fn bulk_ignored_authors(config: Option<&crate::state::CachedGuildConfig>) -> HashSet<i64> {
    config
        .and_then(|cfg| cfg.log_filters.get("message_bulk_delete"))
        .map(|filter| {
            filter
                .users
                .iter()
                .filter_map(|id| id.parse::<i64>().ok())
                .collect()
        })
        .unwrap_or_default()
}

struct UnreadBulkMember<'a> {
    guild: GuildId,
    channel: ChannelId,
    id: MessageId,
    cached: Option<&'a MessageSnapshot>,
    automod_individual: bool,
    ignored_authors: &'a HashSet<i64>,
}

/// A bulk member the guild store could not read. A memory-cache row is
/// recorded like a retained row; without one the member stays storage unknown.
fn record_unread_bulk_member(
    app: &Arc<BotState>,
    member: UnreadBulkMember<'_>,
    transcript: &mut logging::BulkTranscript,
) -> Option<MessageReport> {
    let UnreadBulkMember {
        guild,
        channel,
        id,
        cached,
        automod_individual,
        ignored_authors,
    } = member;
    let Some(row) = cached else {
        return peel_automod_bulk_chunk(app, guild, channel, &[id], transcript, automod_individual)
            .pop();
    };
    let placement =
        logging::place_bulk_delete(app, guild, channel, id, Some(row), !automod_individual);
    let author_filtered = row
        .fields
        .author_id
        .is_some_and(|author| ignored_authors.contains(&author));
    record_observed_bulk_member(
        transcript,
        id,
        Some(row),
        placement,
        automod_individual,
        author_filtered,
        false,
    )
}

async fn submit_peeled_bulk_deletes(
    app: &Arc<BotState>,
    context: &Context,
    guild: GuildId,
    channel: ChannelId,
    ids: Vec<MessageId>,
    cached: Vec<Option<MessageSnapshot>>,
) {
    let Some(permit) = acquire_report_slot(app) else {
        // The transcript cannot be sent. Observe pending ids on this worker
        // instead of spawning a task that waits on configuration.
        observe_unadmitted_bulk_delete(app, context, guild, channel, &ids);
        return;
    };
    let app = Arc::clone(app);
    let context = context.clone();
    tokio::spawn(async move {
        let _permit = permit;
        submit_peeled_bulk_deletes_admitted(&app, &context, guild, channel, ids, cached).await;
    });
}

async fn submit_peeled_bulk_deletes_admitted(
    app: &Arc<BotState>,
    context: &Context,
    guild: GuildId,
    channel: ChannelId,
    ids: Vec<MessageId>,
    cached: Vec<Option<MessageSnapshot>>,
) {
    let cfg = app.configs.get(&app.db, guild.get()).await.ok();
    let automod_individual = cfg
        .as_ref()
        .is_some_and(|cfg| logging::channel_for(cfg, "automod_delete").is_some());
    let ignored_authors = bulk_ignored_authors(cfg.as_deref());
    let mut transcript = logging::BulkTranscript::new(ids.len());
    let mut peeled = Vec::new();
    for (id, cached) in ids.iter().zip(&cached) {
        peeled.extend(record_unread_bulk_member(
            app,
            UnreadBulkMember {
                guild,
                channel,
                id: *id,
                cached: cached.as_ref(),
                automod_individual,
                ignored_authors: &ignored_authors,
            },
            &mut transcript,
        ));
    }
    // This task already holds the report permit. Emit peeled automod reports
    // here instead of acquiring a second report slot.
    for report in peeled {
        logging::emit_message_report(app, context.http.as_ref(), report, None).await;
    }
    let pending = transcript.pending_automod.clone();
    if !transcript.worth_sending() {
        if !pending.is_empty() {
            logging::settle_bulk_delivery(
                app,
                context.http.as_ref(),
                guild,
                channel,
                &pending,
                logging::BulkDeliveryOutcome::Failed,
            )
            .await;
        }
        return;
    }
    if !pending.is_empty() {
        logging::begin_bulk_delivery(app, guild, channel, &pending);
    }
    let outcome = logging::emit_retained_bulk(app, context, guild, channel, transcript).await;
    if !pending.is_empty() {
        logging::settle_bulk_delivery(
            app,
            context.http.as_ref(),
            guild,
            channel,
            &pending,
            outcome,
        )
        .await;
    }
}

async fn submit_bulk_report(
    app: &Arc<BotState>,
    context: &Context,
    guild: GuildId,
    channel: ChannelId,
    transcript: logging::BulkTranscript,
) {
    let pending = transcript.pending_automod.clone();
    if !pending.is_empty() {
        logging::begin_bulk_delivery(app, guild, channel, &pending);
    }
    let Some(permit) = acquire_report_slot(app) else {
        if !pending.is_empty() {
            logging::settle_bulk_delivery(
                app,
                context.http.as_ref(),
                guild,
                channel,
                &pending,
                logging::BulkDeliveryOutcome::Failed,
            )
            .await;
        }
        return;
    };
    let app = Arc::clone(app);
    let context = context.clone();
    tokio::spawn(async move {
        let _permit = permit;
        let outcome = logging::emit_retained_bulk(&app, &context, guild, channel, transcript).await;
        if !pending.is_empty() {
            logging::settle_bulk_delivery(
                &app,
                context.http.as_ref(),
                guild,
                channel,
                &pending,
                outcome,
            )
            .await;
        }
    });
}

fn submit_report(app: &Arc<BotState>, context: &Context, report: MessageReport) {
    // Report slot first. If those are saturated, a free delivery slot still
    // admits the send. Neither branch spawns before its permit is held.
    dispatch_observed_report(app, context, report);
}

#[cfg(test)]
pub(crate) use tests::test_delete_context_with;

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::path::{Path, PathBuf};
    use std::pin::Pin;

    use crate::automod_delete_marks::{
        AutomodDeleteRoutes, AutomodSettlement, MAX_AUTOMOD_DELETE_MARKS, PreparedAutomodDelete,
        UnconfirmedMarkRemoval,
    };
    use crate::db::guild_data::GuildDataStore;
    use crate::logging::CoreTemplate;

    use super::*;

    const GUILD: i64 = 789;
    const CHAN: i64 = 456;
    const GID: GuildId = GuildId::new(789);
    const CID: ChannelId = ChannelId::new(456);

    fn temp_path() -> PathBuf {
        std::env::temp_dir().join(format!("snap_{:032x}.db", rand::random::<u128>()))
    }

    fn copy_dir_all(src: &Path, dst: &Path) {
        std::fs::create_dir_all(dst).unwrap();
        let meta = std::fs::metadata(src).unwrap();
        for entry in std::fs::read_dir(src).unwrap() {
            let entry = entry.unwrap();
            let dst_path = dst.join(entry.file_name());
            if entry.file_type().unwrap().is_dir() {
                copy_dir_all(&entry.path(), &dst_path);
            } else {
                std::fs::copy(entry.path(), &dst_path).unwrap();
            }
        }
        std::fs::set_permissions(dst, meta.permissions()).unwrap();
    }

    fn remove_files(path: &Path) {
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
        jmodguard::tenant::remove_sidecars(path);
    }

    fn open_state(path: &Path, mut cfg: crate::config::BotProcessConfig) -> Arc<BotState> {
        cfg.db.path = path.to_path_buf();
        cfg.db.pool_size = 1;
        cfg.log.discord_concurrency = 4;
        let app = BotState::new(cfg, crate::db::Db::open(path, 1).unwrap()).unwrap();
        app.activation.mark_lock_held(true);
        app
    }

    /// Pre-migrated core + enrolled guild 789 (joined_at_ns = 100) + migrated
    /// guild store copied to a fresh writable path per scenario.
    struct EnrolledTemplate(PathBuf);

    impl EnrolledTemplate {
        async fn new(core: Option<&CoreTemplate>) -> Self {
            let path = temp_path();
            if let Some(core) = core {
                core.copy_to(&path);
            }
            let app = open_state(&path, Default::default());
            let enr = crate::db::enroll_guild(&app.db, GUILD, 100)
                .await
                .unwrap()
                .unwrap();
            app.tenant.activate(enr).await.unwrap().unwrap();
            drop(app);
            Self(path)
        }

        fn copy_to(&self, dst: &Path) {
            for suffix in ["", "-wal", ".guild.db", ".guild.db-wal"] {
                let src = PathBuf::from(format!("{}{suffix}", self.0.display()));
                if src.exists() {
                    std::fs::copy(src, format!("{}{suffix}", dst.display())).unwrap();
                }
            }
            let ev = PathBuf::from(format!("{}.evidence", self.0.display()));
            if ev.exists() {
                copy_dir_all(&ev, &PathBuf::from(format!("{}.evidence", dst.display())));
            }
        }
    }

    impl Drop for EnrolledTemplate {
        fn drop(&mut self) {
            remove_files(&self.0);
        }
    }

    struct Fixture {
        path: PathBuf,
        app: Option<Arc<BotState>>,
    }

    impl Fixture {
        fn open_path(path: PathBuf, cfg: crate::config::BotProcessConfig) -> Self {
            let app = open_state(&path, cfg);
            Self {
                path,
                app: Some(app),
            }
        }

        fn new() -> Self {
            Self::open_path(temp_path(), Default::default())
        }

        fn from_core(core: &CoreTemplate) -> Self {
            let path = temp_path();
            core.copy_to(&path);
            Self::open_path(path, Default::default())
        }

        async fn from_enrolled_cfg(
            tpl: &EnrolledTemplate,
            cfg: crate::config::BotProcessConfig,
        ) -> (Self, GuildDataScope) {
            let path = temp_path();
            tpl.copy_to(&path);
            let app = Self::open_path(path, cfg);
            let enr = crate::db::guild_enrollment(&app.db, GUILD)
                .await
                .unwrap()
                .unwrap();
            let scope = app.tenant.scope(enr).await.unwrap();
            let joined = scope.enrollment().joined_at_ns;
            app.snapshots
                .scopes
                .lock()
                .insert(789, (joined, scope.clone()));
            (app, scope)
        }

        async fn from_enrolled(tpl: &EnrolledTemplate) -> (Self, GuildDataScope) {
            Self::from_enrolled_cfg(tpl, Default::default()).await
        }

        async fn with_store(
            tpl: &EnrolledTemplate,
            logs: &[&str],
        ) -> (Self, GuildDataScope, GuildDataStore) {
            let (app, scope) = Self::from_enrolled(tpl).await;
            let store = app.store(&scope).await;
            if !logs.is_empty() {
                app.enable_logs(GUILD, CHAN, logs).await;
            }
            (app, scope, store)
        }

        async fn enroll(&self, guild: i64, joined_at_ns: i64) -> GuildDataScope {
            let enr = crate::db::enroll_guild(&self.db, guild, joined_at_ns)
                .await
                .unwrap()
                .unwrap();
            let scope = self.tenant.activate(enr).await.unwrap().unwrap();
            let joined = scope.enrollment().joined_at_ns;
            self.snapshots
                .scopes
                .lock()
                .insert(guild as u64, (joined, scope.clone()));
            scope
        }

        async fn enable_logs(&self, guild: i64, channel: i64, events: &[&str]) {
            for event in events {
                crate::db::upsert_log_channel(&self.db, guild, event, channel)
                    .await
                    .unwrap();
            }
            self.invalidate_configs();
        }

        async fn store(&self, scope: &GuildDataScope) -> GuildDataStore {
            self.tenant.store(scope).await.unwrap()
        }

        fn now_ms(&self) -> i64 {
            self.snapshots.started_at_ms
        }

        fn sf(&self, offset: u64) -> MessageId {
            snowflake_at(self.now_ms(), offset)
        }

        fn send(&self, ctx: &Context, ev: Event) {
            self.snapshots.on_gateway_event(self, ctx.clone(), &ev);
        }

        fn send_create(&self, ctx: &Context, id: MessageId, content: &str) {
            let ev = serde_json::from_value(message_json(id, content)).unwrap();
            self.send(ctx, Event::MessageCreate(ev));
        }

        async fn observe_ids(
            &self,
            store: &GuildDataStore,
            scope: &GuildDataScope,
            ids: &[i64],
        ) -> anyhow::Result<Vec<Option<SnapshotOutcome>>> {
            let now = self.now_ms();
            let items = ids.iter().map(|&id| obs(id, now, "captured")).collect();
            observe_configured_creates(self, store, scope, items).await
        }

        async fn hold_db_conn(&self) -> (std::sync::mpsc::Sender<()>, tokio::task::JoinHandle<()>) {
            let (in_tx, in_rx) = tokio::sync::oneshot::channel();
            let (rel_tx, rel_rx) = std::sync::mpsc::channel();
            let db = self.db.clone();
            let task = tokio::spawn(async move {
                db.with_conn(move |_| {
                    in_tx.send(()).unwrap();
                    rel_rx.recv_timeout(Duration::from_secs(10)).unwrap();
                    Ok(())
                })
                .await
                .unwrap();
            });
            in_rx.await.unwrap();
            (rel_tx, task)
        }
    }

    impl std::ops::Deref for Fixture {
        type Target = Arc<BotState>;
        fn deref(&self) -> &Self::Target {
            self.app.as_ref().unwrap()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            drop(self.app.take());
            remove_files(&self.path);
        }
    }

    async fn poll_pending<F: Future>(fut: &mut Pin<Box<F>>, msg: &str) {
        std::future::poll_fn(|cx| match fut.as_mut().poll(cx) {
            std::task::Poll::Pending => std::task::Poll::Ready(()),
            std::task::Poll::Ready(_) => panic!("{msg}"),
        })
        .await;
    }

    async fn wait_until<T, F: Future<Output = Option<T>>>(
        msg: &str,
        mut check: impl FnMut() -> F,
    ) -> T {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(val) = check().await {
                    return val;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect(msg)
    }

    #[derive(Default)]
    struct RecordingSink {
        messages: parking_lot::Mutex<Vec<String>>,
    }

    #[serenity::async_trait]
    impl logging::LogDelivery for RecordingSink {
        async fn send(
            &self,
            channel: ChannelId,
            message: serenity::builder::CreateMessage,
        ) -> anyhow::Result<()> {
            let body = serde_json::to_value(message)?;
            self.messages.lock().push(format!("{channel} {body}"));
            Ok(())
        }
    }

    struct Proxy {
        http: Arc<serenity::http::Http>,
        bodies: Arc<parking_lot::Mutex<Vec<String>>>,
        notify: Arc<tokio::sync::Notify>,
        server: tokio::task::JoinHandle<()>,
    }

    impl Proxy {
        async fn start() -> Self {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let bodies = Arc::new(parking_lot::Mutex::new(Vec::new()));
            let notify = Arc::new(tokio::sync::Notify::new());
            let (rec, wake) = (Arc::clone(&bodies), Arc::clone(&notify));
            let server = tokio::spawn(async move {
                while let Ok((mut s, _)) = listener.accept().await {
                    let (mut req, mut buf) = (Vec::new(), [0u8; 4096]);
                    let end = loop {
                        let n = s.read(&mut buf).await.unwrap_or(0);
                        if n == 0 {
                            break None;
                        }
                        req.extend_from_slice(&buf[..n]);
                        if let Some(p) = req.windows(4).position(|w| w == b"\r\n\r\n") {
                            break Some(p + 4);
                        }
                    };
                    let Some(end) = end else { break };
                    let hdr = String::from_utf8_lossy(&req[..end]).into_owned();
                    let len = hdr
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse().ok())?
                        })
                        .unwrap_or(0);
                    while req.len() < end + len {
                        let n = s.read(&mut buf).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        req.extend_from_slice(&buf[..n]);
                    }
                    let (status, body) = if hdr.starts_with("GET /api/v10/channels/456 ") {
                        (
                            "200 OK",
                            r#"{"id":"456","guild_id":"789","type":11,"name":"archived-thread","position":0,"permission_overwrites":[],"thread_metadata":{"archived":true,"auto_archive_duration":1440,"locked":false}}"#,
                        )
                    } else if hdr.starts_with("GET ") {
                        (
                            "404 Not Found",
                            r#"{"code":10003,"message":"Unknown Channel"}"#,
                        )
                    } else {
                        (
                            "200 OK",
                            r#"{"id":"1","channel_id":"901","author":{"id":"1","username":"bot","discriminator":"0","avatar":null},"content":"ok","timestamp":"2020-01-01T00:00:00+00:00","edited_timestamp":null,"tts":false,"mention_everyone":false,"mentions":[],"mention_roles":[],"attachments":[],"embeds":[],"pinned":false,"type":0}"#,
                        )
                    };
                    rec.lock().push(String::from_utf8_lossy(&req).into_owned());
                    wake.notify_waiters();
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = s.write_all(resp.as_bytes()).await;
                }
            });
            let http = serenity::http::HttpBuilder::new("fixture")
                .proxy(format!("http://{addr}"))
                .application_id(serenity::model::id::ApplicationId::new(1))
                .ratelimiter_disabled(true)
                .build();
            Self {
                http: Arc::new(http),
                bodies,
                notify,
                server,
            }
        }

        async fn wait_for(&self, what: &str, matches: impl Fn(&str) -> bool) -> String {
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let notified = self.notify.notified();
                    if let Some(body) = self.bodies.lock().iter().find(|b| matches(b)).cloned() {
                        return body;
                    }
                    notified.await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("no {what} report: {:#?}", self.bodies.lock()))
        }

        async fn ctx(&self) -> Context {
            test_delete_context_with(Arc::clone(&self.http)).await
        }
    }

    impl Drop for Proxy {
        fn drop(&mut self) {
            self.server.abort();
        }
    }

    async fn test_delete_context() -> Context {
        test_delete_context_with(Arc::new(serenity::http::Http::new("fixture"))).await
    }

    pub(crate) async fn test_delete_context_with(http: Arc<serenity::http::Http>) -> Context {
        let (ctx, manager, _, _) = test_gateway_with(http, None).await;
        manager.shutdown_all().await;
        ctx
    }

    async fn test_gateway_with(
        http: Arc<serenity::http::Http>,
        observer: Option<Arc<dyn serenity::gateway::VoiceGatewayManager>>,
    ) -> (
        Context,
        Arc<serenity::gateway::ShardManager>,
        serenity::gateway::ShardRunner,
        tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
    ) {
        use serenity::gateway::*;
        use serenity::model::gateway::{GatewayIntents, ShardInfo};
        use serenity::model::id::ShardId;
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        // Test-only loopback WebSocket URL for a local accept() fixture, not production traffic.
        let url = Arc::new(tokio::sync::Mutex::new(format!(
            "ws://127.0.0.1:{}", // nosemgrep: javascript.lang.security.detect-insecure-websocket
            listener.local_addr().unwrap().port()
        )));
        let accept = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            tokio_tungstenite::accept_async(stream).await.unwrap()
        });
        let intents = GatewayIntents::empty();
        let info = ShardInfo {
            id: ShardId(0),
            total: 1,
        };
        let shard = Shard::new(Arc::clone(&url), "fixture", info, intents, None)
            .await
            .unwrap();
        let socket = accept.await.unwrap();
        let (data, cache) = (Arc::default(), Arc::new(Cache::new()));
        let (manager, _) = ShardManager::new(ShardManagerOptions {
            data: Arc::clone(&data),
            event_handlers: vec![],
            raw_event_handlers: vec![],
            voice_manager: observer.clone(),
            shard_index: 0,
            shard_init: 0,
            shard_total: 1,
            ws_url: url,
            cache: Arc::clone(&cache),
            http: Arc::clone(&http),
            intents,
            presence: None,
        });
        let runner = ShardRunner::new(ShardRunnerOptions {
            data: Arc::clone(&data),
            event_handlers: vec![],
            raw_event_handlers: vec![],
            voice_manager: observer,
            manager: Arc::clone(&manager),
            shard,
            cache: Arc::clone(&cache),
            http: Arc::clone(&http),
        });
        let ctx = Context {
            data,
            shard: ShardMessenger::new(&runner),
            shard_id: ShardId(0),
            http,
            cache,
        };
        (ctx, manager, runner, socket)
    }

    fn snowflake_at(ms: i64, offset: u64) -> MessageId {
        MessageId::new((((ms as u64) - 1_420_070_400_000) << 22) + offset)
    }

    fn obs(id: i64, ts: i64, text: &str) -> SnapshotObservation {
        SnapshotObservation {
            channel_id: CHAN,
            message_id: id,
            created_at_ms: ts,
            observed_at_ms: ts,
            edit_at_ms: None,
            coverage_epoch: 1,
            fields: SnapshotFields {
                content: Some(text.into()),
                author_id: Some(42),
                ..Default::default()
            },
        }
    }

    fn test_snapshot(generation: i64, text: &str) -> MessageSnapshot {
        MessageSnapshot {
            guild_id: GUILD,
            channel_id: CHAN,
            message_id: 1,
            fields: SnapshotFields {
                content: Some(text.into()),
                author_id: Some(42),
                ..Default::default()
            },
            created_at_ms: 1,
            first_observed_at_ms: 1,
            last_observed_at_ms: 1,
            edit_at_ms: None,
            expires_at_ms: i64::MAX,
            generation,
            coverage_epoch: 0,
            continuous: false,
            content_supplied: true,
            attachments_supplied: false,
        }
    }

    fn edit_report(guild: u64, after: &str) -> MessageReport {
        MessageReport {
            retained_expiries: Default::default(),
            guild_id: GuildId::new(guild),
            event: "message_edit",
            vars: std::collections::BTreeMap::from([("after".into(), after.into())]),
        }
    }

    fn message_json(id: MessageId, content: &str) -> serde_json::Value {
        serde_json::json!({
            "id": id.to_string(), "channel_id": "456", "guild_id": "789",
            "author": {"id": "42", "username": "advisor", "discriminator": "0"},
            "content": content, "timestamp": id.created_at().to_rfc3339(),
            "edited_timestamp": null, "tts": false, "mention_everyone": false,
            "mentions": [], "mention_roles": [], "attachments": [], "embeds": [],
            "pinned": false, "type": 0
        })
    }

    fn att_json(id: &str, name: &str) -> serde_json::Value {
        let url = format!("https://cdn.discordapp.com/{name}?ex=refreshed");
        serde_json::json!([{"id": id, "filename": name, "size": 10, "url": url, "proxy_url": url}])
    }

    fn update_event(
        id: MessageId,
        channel: u64,
        at: chrono::DateTime<chrono::Utc>,
        with_author: bool,
        content: Option<&str>,
        attachments: Option<serde_json::Value>,
    ) -> MessageUpdateEvent {
        let mut v = serde_json::json!({
            "id": id.to_string(), "channel_id": channel.to_string(), "guild_id": "789",
            "content": content, "attachments": attachments, "edited_timestamp": at.to_rfc3339()
        });
        if with_author {
            v["author"] =
                serde_json::json!({"id": "42", "username": "advisor", "discriminator": "0"});
        }
        serde_json::from_value(v).unwrap()
    }

    fn del_ev(id: MessageId) -> Event {
        let v = serde_json::json!({"id": id.to_string(), "channel_id": "456", "guild_id": "789"});
        Event::MessageDelete(serde_json::from_value(v).unwrap())
    }

    fn bulk_ev(ids: &[u64]) -> Event {
        let ids: Vec<_> = ids.iter().map(ToString::to_string).collect();
        let v = serde_json::json!({"guild_id": "789", "channel_id": "456", "ids": ids});
        Event::MessageDeleteBulk(serde_json::from_value(v).unwrap())
    }

    fn ready_json(guilds: serde_json::Value) -> serde_json::Value {
        serde_json::json!({
            "v": 10, "user": {"id": "4242", "username": "our-bot", "bot": true},
            "guilds": guilds, "session_id": "fixture",
            "resume_gateway_url": "wss://gateway.example.test",
            "application": {"id": "4242", "flags": 0}
        })
    }

    fn cache_guild(
        cache: &Cache,
        guild: u64,
        joined: i64,
    ) -> serenity::model::event::GuildCreateEvent {
        let mut g = serenity::model::guild::Guild::default();
        g.id = GuildId::new(guild);
        g.joined_at = chrono::DateTime::from_timestamp_nanos(joined).into();
        let mut ev = serde_json::from_value(serde_json::to_value(g).unwrap()).unwrap();
        cache.update(&mut ev);
        ev
    }

    fn prep_mark(app: &BotState, msg: u64) -> PreparedAutomodDelete {
        app.automod_delete_marks
            .prepare_delete(789, 456, msg, "badword", "Bad words", "")
    }

    fn confirm_mark(
        app: &BotState,
        prep: &PreparedAutomodDelete,
        msg: u64,
    ) -> Option<AutomodSettlement> {
        let routes = AutomodDeleteRoutes {
            individual: false,
            bulk: false,
        };
        let ctx = logging::AutomodDeleteContext {
            guild_id: 789,
            channel: 456,
            message: msg,
            rule_id: "badword",
            rule_name: "Bad words",
            reason: "",
        };
        app.automod_delete_marks.confirm_prepared(prep, routes, ctx)
    }

    fn peel_ids(
        app: &Arc<BotState>,
        ids: &[u64],
        storage_failed: bool,
    ) -> (Vec<MessageReport>, logging::BulkTranscript) {
        let mut tx = logging::BulkTranscript::new(ids.len());
        let ids: Vec<_> = ids.iter().copied().map(MessageId::new).collect();
        let peeled = peel_automod_bulk_chunk(app, GID, CID, &ids, &mut tx, storage_failed);
        (peeled, tx)
    }

    async fn setup_outage(
        core: &CoreTemplate,
        tpl: &EnrolledTemplate,
        events: &[&str],
    ) -> (Fixture, Fixture, GuildDataScope, Proxy, Context) {
        let app = Fixture::from_core(core);
        let (other, scope) = Fixture::from_enrolled(tpl).await;
        assert!(app.tenant.store(&scope).await.is_err());
        app.enable_logs(GUILD, 901, events).await;
        let joined = scope.enrollment().joined_at_ns;
        app.snapshots
            .scopes
            .lock()
            .insert(789, (joined, scope.clone()));
        let proxy = Proxy::start().await;
        let ctx = proxy.ctx().await;
        (app, other, scope, proxy, ctx)
    }

    #[tokio::test]
    async fn configured_create_admission_rechecks_deletions_pause_and_config() {
        let tpl = EnrolledTemplate::new(None).await;

        // 1. Pressure split rechecks deletions before each admission (pre-deleted and mid-reload).
        {
            let (app, scope, store) = Fixture::with_store(&tpl, &["message_delete"]).await;
            let now = app.now_ms();
            let item = obs(100, now, "captured");
            store.observe_snapshot(scope.clone(), item).await.unwrap();
            let gpath = format!("{}.guild.db", app.path.display());
            let raw = libsql::Builder::new_local(gpath).build().await.unwrap();
            let conn = raw.connect().unwrap();
            let budget = jmodguard::capacity::SNAPSHOT_BUDGET_BYTES as i64 - 2000;
            conn.execute(
                "UPDATE guild_snapshot_health SET estimated_snapshot_bytes=?1 WHERE singleton=1",
                libsql::params![budget],
            )
            .await
            .unwrap();
            for id in 1..=4 {
                assert!(!app.snapshots.deleted((789, 456, id)));
            }
            let err = app
                .observe_ids(&store, &scope, &[1, 2, 3, 4])
                .await
                .unwrap_err();
            assert!(matches!(
                err.downcast_ref::<SnapshotError>(),
                Some(SnapshotError::BatchCapacity)
            ));
            let res = app.observe_ids(&store, &scope, &[1]).await.unwrap();
            assert_eq!(res, vec![Some(SnapshotOutcome::CapacityRefused)]);

            app.snapshots
                .unhooked_delete(GID, CID, &[MessageId::new(2)]);
            assert_eq!(store.evict_snapshots(100, now).await.unwrap(), 1);
            let sid = scope.placement().store_id().as_str();
            app.snapshots.take_loss(sid);
            for id in [2, 3] {
                let outcomes = if id == 3 {
                    app.invalidate_configs();
                    let (rel, task) = app.hold_db_conn().await;
                    let one = [id];
                    let mut write = Box::pin(app.observe_ids(&store, &scope, &one));
                    poll_pending(&mut write, "configuration reload did not wait").await;
                    app.snapshots
                        .unhooked_delete(GID, CID, &[MessageId::new(id as u64)]);
                    rel.send(()).unwrap();
                    task.await.unwrap();
                    write.await.unwrap()
                } else {
                    app.observe_ids(&store, &scope, &[id]).await.unwrap()
                };
                let row = store
                    .take_snapshot(scope.clone(), CHAN, id, now + 1)
                    .await
                    .unwrap();
                assert!(
                    row.is_none(),
                    "deleted message {id} persisted: {outcomes:?}"
                );
                assert_eq!(outcomes, vec![None]);
            }
            assert_eq!(app.snapshots.take_loss(sid), 2);
            let res = app.observe_ids(&store, &scope, &[4]).await.unwrap();
            assert_eq!(res, vec![Some(SnapshotOutcome::Stored)]);
            let row = store
                .take_snapshot(scope, CHAN, 4, now + 1)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(row.fields.content.as_deref(), Some("captured"));
            drop((conn, raw));
        }

        // 2. Cleanup pause after config reload blocks batch & single creates, then recovers.
        {
            let (app, scope, store) = Fixture::with_store(&tpl, &["message_delete"]).await;
            let now = app.now_ms();
            let sid = scope.placement().store_id().as_str();
            for ids in [&[1i64, 2][..], &[3][..]] {
                let cfg = app.configs.get(&app.db, 789).await.unwrap();
                assert!(capture_enabled(&cfg));
                assert!(!app.snapshots.capture_paused(&scope));
                app.invalidate_configs();
                let (rel, task) = app.hold_db_conn().await;
                let mut writes = Box::pin(app.observe_ids(&store, &scope, ids));
                poll_pending(&mut writes, "configuration reload did not wait").await;
                rel.send(()).unwrap();
                task.await.unwrap();
                app.snapshots.maintain_at(&app, Some(-1)).await;
                assert!(app.snapshots.capture_paused(&scope));
                app.snapshots.take_loss(sid);
                let out = writes.await.unwrap();
                let rows = store
                    .take_snapshots(scope.clone(), CHAN, ids.to_vec(), now + 1)
                    .await
                    .unwrap();
                assert!(
                    rows.iter().all(Option::is_none),
                    "persisted while paused: {out:?}"
                );
                assert_eq!(out, vec![None; ids.len()]);
                assert_eq!(app.snapshots.take_loss(sid), ids.len() as u64);

                app.snapshots.maintain_at(&app, Some(now)).await;
                assert!(!app.snapshots.capture_paused(&scope));
                let out = app.observe_ids(&store, &scope, ids).await.unwrap();
                assert_eq!(out, vec![Some(SnapshotOutcome::Stored); ids.len()]);
                let rows = store
                    .take_snapshots(scope.clone(), CHAN, ids.to_vec(), now + 1)
                    .await
                    .unwrap();
                for (row, &id) in rows.into_iter().zip(ids) {
                    let row = row.unwrap();
                    assert_eq!(row.message_id, id);
                    assert_eq!(row.fields.content.as_deref(), Some("captured"));
                }
            }
        }

        // 3. Disabling config drops batches and split items from store & memory; re-enabling resumes.
        {
            let (app, scope, store) = Fixture::with_store(&tpl, &["message_delete"]).await;
            let now = app.now_ms();
            let first = app.configs.get(&app.db, 789).await.unwrap();
            assert!(capture_enabled(&first));
            let res = app.observe_ids(&store, &scope, &[1, 2]).await.unwrap();
            assert_eq!(res, vec![Some(SnapshotOutcome::Stored); 2]);
            crate::db::delete_log_channel(&app.db, GUILD, "message_delete")
                .await
                .unwrap();
            app.invalidate_configs();
            assert!(capture_enabled(&first), "the old admission is stale");
            for ids in [&[3i64, 4][..], &[5][..]] {
                let out = app.observe_ids(&store, &scope, ids).await.unwrap();
                assert_eq!(out, vec![None; ids.len()]);
            }
            app.enable_logs(GUILD, CHAN, &["message_edit"]).await;
            let res = app.observe_ids(&store, &scope, &[6]).await.unwrap();
            assert_eq!(res, vec![Some(SnapshotOutcome::Stored)]);
            let mut cached: Vec<_> = app
                .snapshots
                .recent
                .lock()
                .entries
                .keys()
                .map(|k| k.2)
                .collect();
            cached.sort_unstable();
            assert_eq!(cached, vec![1, 2, 6]);
            let rows = store
                .take_snapshots(scope, CHAN, vec![1, 2, 3, 4, 5, 6], now + 1)
                .await
                .unwrap();
            let mut ids: Vec<_> = rows.into_iter().flatten().map(|r| r.message_id).collect();
            ids.sort_unstable();
            assert_eq!(ids, vec![1, 2, 6]);
        }

        // 4 & 5. Post-admission yield rechecks cleanup pause and deletion tombstones.
        for pause in [true, false] {
            let (app, scope, store) = Fixture::with_store(&tpl, &["message_delete"]).await;
            assert!(capture_enabled(
                &app.configs.get(&app.db, 789).await.unwrap()
            ));
            let now = app.now_ms();
            let ids: &[i64] = if pause { &[1] } else { &[1, 2] };
            let mut write = Box::pin(app.observe_ids(&store, &scope, ids));
            poll_pending(&mut write, "batch admission did not yield before write").await;
            if pause {
                app.snapshots.maintain_at(&app, Some(-1)).await;
                assert!(app.snapshots.capture_paused(&scope));
                assert_eq!(write.await.unwrap(), vec![None]);
                assert!(
                    store
                        .retained_snapshot(scope, CHAN, 1)
                        .await
                        .unwrap()
                        .is_none()
                );
            } else {
                app.snapshots
                    .unhooked_delete(GID, CID, &[MessageId::new(1)]);
                assert_eq!(
                    write.await.unwrap(),
                    vec![None, Some(SnapshotOutcome::Stored)]
                );
                let rows = store
                    .take_snapshots(scope, CHAN, vec![1, 2], now + 1)
                    .await
                    .unwrap();
                assert!(rows[0].is_none(), "deleted row was stored: {rows:?}");
                assert_eq!(
                    rows[1].as_ref().unwrap().fields.content.as_deref(),
                    Some("captured")
                );
            }
        }

        // 6. Batched store failure is one coverage gap and counts loss for every admitted row.
        {
            let (app, scope, store) = Fixture::with_store(&tpl, &["message_delete"]).await;
            store.close_membership(scope.clone()).await.unwrap();
            let before = app.snapshots.epoch.current();
            let err = app.observe_ids(&store, &scope, &[1, 2]).await.unwrap_err();
            assert!(
                !matches!(
                    err.downcast_ref::<SnapshotError>(),
                    Some(SnapshotError::BatchCapacity)
                ),
                "{err:#}"
            );
            assert_eq!(app.snapshots.epoch.current(), before + 1);
            let sid = scope.placement().store_id().as_str();
            assert_eq!(app.snapshots.take_loss(sid), 2);
        }

        // 7. Config DB read failures keep the last-eligible memory copy for batched & queued creates.
        {
            let (app, scope, store) = Fixture::with_store(&tpl, &[]).await;
            crate::db::upsert_log_channel(&app.db, GUILD, "message_delete", CHAN)
                .await
                .unwrap();
            assert!(capture_enabled(
                &app.configs.get(&app.db, 789).await.unwrap()
            ));
            crate::db::upsert_log_channel(&app.db, GUILD, "message_delete", 457)
                .await
                .unwrap();
            app.db
                .with_conn(|c| {
                    c.execute_batch_bounded(
                        "ALTER TABLE log_channels RENAME TO offline_log_channels",
                        65_536,
                    )
                })
                .await
                .unwrap();
            assert!(app.configs.get(&app.db, 789).await.is_err());

            let now = app.now_ms();
            let out =
                observe_configured_creates(&app, &store, &scope, vec![obs(1, now, "batched")])
                    .await
                    .unwrap();
            assert_eq!(out, vec![None]);
            let mut rx = app.snapshots.receiver.lock().start().unwrap();
            let ctx = test_delete_context().await;
            assert!(app.snapshots.enqueue(
                &app,
                ctx,
                scope.clone(),
                Body::Create(obs(2, now, "queued"))
            ));
            rx.close();
            run(Arc::clone(&app), rx).await;
            for (id, expected) in [(1, "batched"), (2, "queued")] {
                assert!(
                    store
                        .retained_snapshot(scope.clone(), CHAN, id)
                        .await
                        .unwrap()
                        .is_none()
                );
                let row = app
                    .snapshots
                    .take_recent(&scope, CID, MessageId::new(id as u64))
                    .unwrap();
                assert_eq!(row.fields.content.as_deref(), Some(expected));
            }
        }
    }

    #[tokio::test]
    async fn snapshot_purge_handoff_journals_and_replays_single_and_bulk() {
        use crate::automod_delete_marks::GatewayDeleteObservation;
        use crate::db::{self, SqlExecutor as _};

        let tpl = EnrolledTemplate::new(None).await;
        for bulk in [false, true] {
            let (mut app, scope, store) = Fixture::with_store(&tpl, &[]).await;
            let healthy_scope = app.enroll(790, 100).await;
            let healthy_store = app.store(&healthy_scope).await;
            app.enable_logs(GUILD, 901, &["message_delete"]).await;
            app.enable_logs(790, 902, &["message_delete"]).await;
            let now = app.now_ms();
            store
                .observe_snapshot(scope.clone(), obs(111, now, "purge echo"))
                .await
                .unwrap();
            let rule = logging::CleanupRule {
                id: "fixture",
                name: "Fixture",
                reason: "Fixture purge",
                action: "ban",
                join_only: false,
                sample: None,
                hash: None,
            };
            let cleanup = logging::begin_cleanup(&app, 789, 42, rule).await.unwrap();
            cleanup.begin_purge(3_600, now + 1_000);

            let proxy = Proxy::start().await;
            let ctx = proxy.ctx().await;
            let writer = app.cleanup_incidents.hold_journal_writer().await;
            let worker = tokio::spawn(logging::run_cleanup_reports(
                Arc::clone(&app),
                Arc::clone(&proxy.http),
            ));
            let mut rx = app.snapshots.receiver.lock().start().unwrap();
            let del_body = Body::Delete {
                guild: GID,
                channel: CID,
                ids: vec![MessageId::new(111)],
                bulk,
            };
            assert!(
                app.snapshots
                    .enqueue(&app, ctx.clone(), scope.clone(), del_body)
            );
            let create_body = Body::Create(obs(222, now, "healthy guild snapshot"));
            assert!(
                app.snapshots
                    .enqueue(&app, ctx, healthy_scope.clone(), create_body)
            );
            rx.close();
            tokio::time::timeout(Duration::from_secs(5), run(Arc::clone(&app), rx))
                .await
                .expect("consumer must finish while cleanup writer is blocked");
            let captured = healthy_store
                .retained_snapshot(healthy_scope, CHAN, 222)
                .await
                .unwrap()
                .expect("unrelated guild snapshot must reach store");
            assert_eq!(
                captured.fields.content.as_deref(),
                Some("healthy guild snapshot"),
                "bulk={bulk}"
            );
            assert_eq!(
                app.automod_delete_marks
                    .observe_gateway_delete(789, 456, 111, None),
                GatewayDeleteObservation::Suppressed,
                "bulk={bulk}: collector must have claimed purge echo"
            );
            assert!(
                db::recovered_cleanup_deletes(&app.db, "fixture-reader".into(), 0)
                    .await
                    .unwrap()
                    .is_empty()
            );
            assert!(proxy.bodies.lock().is_empty());

            drop(writer);
            let saved = wait_until("cleanup worker must write delayed observation", || async {
                let rows = db::recovered_cleanup_deletes(&app.db, "fixture-reader".into(), 0)
                    .await
                    .unwrap();
                (!rows.is_empty()).then_some(rows)
            })
            .await;
            let [(_, row)] = saved.as_slice() else {
                panic!("bulk={bulk}: expected one journal row, got {saved:?}");
            };
            assert_eq!(
                (row.guild_id, row.channel_id, row.message_id),
                (GUILD, CHAN, 111)
            );
            assert_eq!(
                row.enrollment_id.as_deref(),
                Some(scope.enrollment().id.as_str())
            );
            assert!(row.purge);
            worker.abort();
            assert!(worker.await.unwrap_err().is_cancelled());
            drop((cleanup, healthy_store, store));
            drop(app.app.take());
            assert!(proxy.bodies.lock().is_empty());

            let restarted =
                BotState::new(Default::default(), db::Db::open(&app.path, 1).unwrap()).unwrap();
            restarted.activation.mark_lock_held(true);
            let rec = tokio::spawn(logging::run_cleanup_reports(
                Arc::clone(&restarted),
                Arc::clone(&proxy.http),
            ));
            proxy
                .wait_for("recovered purge delete", |b| {
                    b.starts_with("POST ")
                        && b.contains("Message deleted")
                        && b.contains("/456/111")
                })
                .await;
            wait_until("recovery must settle journal row", || async {
                let exists = restarted
                    .db
                    .with_conn(|c| {
                        c.query_row(
                            "SELECT EXISTS (SELECT 1 FROM cleanup_delete_journal)",
                            (),
                            |r| Ok(r.get::<bool>(0)?),
                        )
                    })
                    .await
                    .unwrap();
                (!exists).then_some(())
            })
            .await;
            let posts = proxy
                .bodies
                .lock()
                .iter()
                .filter(|b| b.starts_with("POST "))
                .count();
            assert_eq!(posts, 1, "bulk={bulk}");
            rec.abort();
            assert!(rec.await.unwrap_err().is_cancelled());
            drop(restarted);
        }
    }

    #[tokio::test]
    async fn gateway_capture_eligibility_and_off_switch() {
        use serenity::model::event::{MessageCreateEvent, ReadyEvent};

        let tpl = EnrolledTemplate::new(None).await;
        for enabled in [true, false] {
            let mut cfg = crate::config::BotProcessConfig::default();
            cfg.bot.message_capture_enabled = enabled;
            let (app, scope) = Fixture::from_enrolled_cfg(&tpl, cfg).await;
            let store = app.store(&scope).await;
            app.enable_logs(GUILD, 901, &["message_delete"]).await;
            let ctx = test_delete_context().await;
            let mut ready: ReadyEvent =
                serde_json::from_value(ready_json(serde_json::json!([]))).unwrap();
            ctx.cache.update(&mut ready);

            let mut rx = app.snapshots.receiver.lock().start().unwrap();
            app.snapshots.content_access.lock().insert(789);
            let now = app.now_ms();
            let mut expected = Vec::new();
            let cases = [
                ("human", "42", false, None, true),
                ("other bot", "43", true, None, false),
                ("webhook", "44", false, Some("45"), false),
                ("own bot", "4242", true, None, false),
            ];
            for (i, (text, author, bot, hook, ok)) in cases.into_iter().enumerate() {
                let id = snowflake_at(now, i as u64);
                let mut msg = message_json(id, text);
                msg["author"]["id"] = author.into();
                msg["author"]["bot"] = bot.into();
                msg["webhook_id"] = serde_json::json!(hook);
                let ev: MessageCreateEvent = serde_json::from_value(msg).unwrap();
                app.send(&ctx, Event::MessageCreate(ev));
                expected.push((id.get(), (enabled && ok).then(|| text.to_owned())));
            }

            let edited = snowflake_at(now, 4);
            let mut edit = message_json(edited, "human edit");
            let edited_at = chrono::DateTime::from_timestamp_millis(now).unwrap();
            edit["edited_timestamp"] = edited_at.to_rfc3339().into();
            edit["webhook_id"] = serde_json::Value::Null;
            app.send(
                &ctx,
                Event::MessageUpdate(serde_json::from_value(edit).unwrap()),
            );
            expected.push((edited.get(), enabled.then(|| "human edit".to_owned())));

            rx.close();
            run(Arc::clone(&app), rx).await;
            let (mut durable, mut cached) = (Vec::new(), Vec::new());
            for &(id, _) in &expected {
                let row = store
                    .retained_snapshot(scope.clone(), CHAN, id as i64)
                    .await
                    .unwrap();
                durable.push((id, row.map(|r| r.fields.content.unwrap())));
                let row = app.snapshots.recent.lock().get((789, 456, id), &scope, now);
                cached.push((id, row.map(|r| r.fields.content.unwrap())));
            }
            assert_eq!(durable, expected, "enabled={enabled}: guild-store");
            assert_eq!(cached, expected, "enabled={enabled}: memory");
        }
    }

    #[tokio::test]
    async fn gateway_member_removal_reports_unknown_join_without_fetching_roster() {
        use serenity::client::EventHandler;

        let app = Fixture::new();
        app.activation.note_discord_connected();
        let scope = app.enroll(GUILD, 100).await;
        assert!(
            app.store(&scope)
                .await
                .get_member(scope, 42)
                .await
                .unwrap()
                .is_none()
        );
        app.enable_logs(GUILD, 901, &["member_leave"]).await;
        let proxy = Proxy::start().await;
        let ctx = proxy.ctx().await;
        let mut user = serenity::model::user::User::default();
        user.id = serenity::model::id::UserId::new(42);
        user.name = "departed-member".into();
        crate::handlers::Handler {
            app: Arc::clone(&app),
        }
        .guild_member_removal(ctx, GID, user, None)
        .await;

        let reqs = proxy.bodies.lock();
        let [req] = reqs.as_slice() else {
            panic!("expected only the leave log POST, got {reqs:?}");
        };
        let (hdr, body) = req.split_once("\r\n\r\n").unwrap();
        assert_eq!(
            hdr.lines().next(),
            Some("POST /api/v10/channels/901/messages HTTP/1.1")
        );
        let payload: serde_json::Value = serde_json::from_str(body).unwrap();
        let [report] = payload["embeds"].as_array().unwrap().as_slice() else {
            panic!("expected one leave report, got {payload}");
        };
        assert!(report["title"].as_str().unwrap().ends_with("Member left"));
        let fields = report["fields"].as_array().unwrap();
        for label in ["Time in server", "Joined at"] {
            let f = fields
                .iter()
                .find(|f| f["name"].as_str().unwrap().ends_with(label))
                .unwrap_or_else(|| panic!("missing {label} in {report}"));
            assert_eq!(f["value"], "`Unavailable`", "{label}");
        }
    }

    #[tokio::test]
    async fn queued_work_from_a_departed_guild_does_not_republish_its_configuration() {
        use crate::state::ConfigCacheGateway;
        use serenity::client::EventHandler;
        use serenity::model::event::GuildDeleteEvent;

        let app = Fixture::new();
        app.activation.note_discord_connected();
        let scope = app.enroll(GUILD, 100).await;
        app.enable_logs(GUILD, CHAN, &["message_delete"]).await;
        let ctx = test_delete_context().await;
        let _gw = ConfigCacheGateway::new(&app);
        let col = ConfigCacheGateway::collector(Arc::downgrade(&app), ctx.shard_id);
        assert!((col.0)(&Event::GuildCreate(cache_guild(
            &ctx.cache, 789, 100
        ))));

        let mut rx = app.snapshots.receiver.lock().start().unwrap();
        let body = Body::Create(obs(1, app.now_ms(), "queued"));
        assert!(app.snapshots.enqueue(&app, ctx.clone(), scope, body));
        let mut del: GuildDeleteEvent =
            serde_json::from_value(serde_json::json!({"id": "789", "unavailable": false})).unwrap();
        assert!((col.0)(&Event::GuildDelete(del.clone())));
        ctx.cache.update(&mut del);
        crate::handlers::Handler {
            app: Arc::clone(&app),
        }
        .guild_delete(ctx.clone(), del.guild, None)
        .await;
        rx.close();
        run(Arc::clone(&app), rx).await;
        assert!(
            app.configs.last_known(789).is_none(),
            "departed work repopulated config cache"
        );

        assert!((col.0)(&Event::GuildCreate(cache_guild(
            &ctx.cache, 789, 200
        ))));
        let rejoined = app.configs.get(&app.db, 789).await.unwrap();
        assert!(
            app.configs
                .last_known(789)
                .is_some_and(|c| Arc::ptr_eq(&c, &rejoined))
        );
    }

    #[tokio::test]
    async fn ordered_config_collector_receives_ready_and_departure_on_the_shard_runner() {
        use crate::state::ConfigCacheGateway;
        use serenity::futures::SinkExt;
        use serenity::gateway::{ConnectionStage, ShardRunnerInfo};
        use tokio_tungstenite::tungstenite::Message as Frame;

        let app = Fixture::new();
        let obs_gw = Arc::new(ConfigCacheGateway::new(&app));
        let http = Arc::new(serenity::http::Http::new("fixture"));
        let (ctx, manager, mut runner, mut sock) =
            test_gateway_with(http, Some(obs_gw.clone())).await;
        obs_gw.attach(&manager);
        let info = ShardRunnerInfo {
            latency: None,
            runner_tx: ctx.shard.clone(),
            stage: ConnectionStage::Disconnected,
        };
        manager.runners.lock().await.insert(ctx.shard_id, info);
        let runner = tokio::spawn(async move { runner.run().await });
        let ready_d = ready_json(serde_json::json!([{"id": "789", "unavailable": true}]));
        for frame in [
            serde_json::json!({"op": 10, "d": {"heartbeat_interval": 60_000}}),
            serde_json::json!({"op": 0, "t": "READY", "s": 1, "d": ready_d}),
        ] {
            sock.send(Frame::Text(frame.to_string().into()))
                .await
                .unwrap();
        }
        wait_until("READY must reach Serenity's cache", || async {
            (ctx.cache.current_user().id.get() == 4242).then_some(())
        })
        .await;
        let config = app.configs.get(&app.db, 789).await.unwrap();
        assert!(Arc::ptr_eq(&config, &app.configs.last_known(789).unwrap()));
        let weak = Arc::downgrade(&config);
        drop(config);

        let del = serde_json::json!({"op": 0, "t": "GUILD_DELETE", "s": 2, "d": {"id": "789", "unavailable": false}});
        sock.send(Frame::Text(del.to_string().into()))
            .await
            .unwrap();
        wait_until(
            "departure must release compiled config before handler",
            || async { weak.upgrade().is_none().then_some(()) },
        )
        .await;
        assert!(app.configs.last_known(789).is_none());

        runner.abort();
        assert!(runner.await.unwrap_err().is_cancelled());
        manager.runners.lock().await.remove(&ctx.shard_id);
        manager.shutdown_all().await;
    }

    #[tokio::test(start_paused = true)]
    async fn ready_resolves_each_cached_snapshot_scope_once() {
        use serenity::client::EventHandler;

        let repair_start = tokio::time::Instant::now().into_std();
        tokio::time::resume();
        let probe = Arc::new(crate::db::StartupProbe::default());
        let _probe = crate::db::enter_startup_probe(Some(probe.clone()));
        let app = Fixture::new();
        let proxy = Proxy::start().await;
        let ctx = proxy.ctx().await;
        let enr = crate::db::enroll_guild(&app.db, GUILD, 100)
            .await
            .unwrap()
            .unwrap();
        app.tenant.activate(enr).await.unwrap().unwrap();
        cache_guild(&ctx.cache, 789, 100);

        struct RestMembership;
        #[serenity::async_trait]
        impl crate::enrollment_repair::MembershipSource for RestMembership {
            async fn guilds_after(&self, _: Option<u64>, _: u32) -> anyhow::Result<Vec<u64>> {
                Ok(vec![790])
            }
            async fn joined_at_ns(&self, _: u64) -> anyhow::Result<i64> {
                Ok(1_000_000_000)
            }
        }
        let mut repair =
            crate::enrollment_repair::EnrollmentRepair::new(Default::default(), repair_start)
                .unwrap();
        assert_eq!(
            repair
                .step_for_bot(&app, &RestMembership)
                .await
                .unwrap()
                .unwrap()
                .confirmed,
            1
        );
        cache_guild(&ctx.cache, 790, 1_000_000_123);
        let read_cost = || {
            probe
                .primary_labels()
                .iter()
                .filter(|l| l.starts_with("db/enrollments:") || l.starts_with("db/guild_stores:"))
                .map(|l| probe.primary_statements(l))
                .sum::<u64>()
        };
        let before = read_cost();
        crate::db::guild_stores::enrolled_guild_placement(&app.db, GUILD)
            .await
            .unwrap()
            .unwrap();
        let one_read = read_cost() - before;
        assert!(one_read > 0);

        let before_ready = read_cost();
        let ready = serde_json::from_value(ready_json(serde_json::json!([]))).unwrap();
        let regs = app.slash_registrations.lock().await;
        crate::handlers::Handler {
            app: Arc::clone(&app),
        }
        .ready(ctx, ready)
        .await;
        wait_until(
            "scopes resolve while slash registration is blocked",
            || async {
                [789, 790]
                    .iter()
                    .all(|g| app.snapshots.scope(*g).is_some())
                    .then_some(())
            },
        )
        .await;
        drop(regs);
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let n = proxy.notify.notified();
                if proxy
                    .bodies
                    .lock()
                    .iter()
                    .filter(|r| r.starts_with("PUT "))
                    .count()
                    >= 2
                {
                    break;
                }
                n.await;
            }
        })
        .await
        .expect("both startup slash registrations reach loopback HTTP");
        app.stop_startup_notice_task().await;
        assert_eq!(read_cost() - before_ready, 2 * one_read);
    }

    #[tokio::test]
    async fn gateway_edit_reports_require_freshness_or_a_captured_change() {
        let app = Fixture::new();
        let scope = app.enroll(GUILD, 100).await;
        let store = app.store(&scope).await;
        app.enable_logs(GUILD, 901, &["message_edit"]).await;
        app.snapshots.content_access.lock().insert(789);
        let proxy = Proxy::start().await;
        let ctx = proxy.ctx().await;
        let mut rx = app.snapshots.receiver.lock().start().unwrap();
        let now = chrono::DateTime::from_timestamp_millis(app.now_ms()).unwrap();
        let created = now - chrono::Duration::minutes(1);
        let sf = |at: chrono::DateTime<chrono::Utc>, off| snowflake_at(at.timestamp_millis(), off);
        let (unchanged, changed, partial, described, meta_ref) = (
            sf(created, 1),
            sf(created, 2),
            sf(created, 3),
            sf(now, 4),
            sf(created, 5),
        );
        for id in [unchanged, changed, partial, meta_ref] {
            let mut prior = obs(id.get() as i64, created.timestamp_millis(), "retained text");
            prior.fields.attachments = Some(vec![SnapshotAttachment {
                description: None,
                id: 10,
                filename: "old.png".into(),
                size: 10,
                content_type: Some("application/octet-stream".into()),
                url: "https://cdn.discordapp.com/old.png?ex=old".into(),
            }]);
            store.observe_snapshot(scope.clone(), prior).await.unwrap();
        }
        let stale = now - chrono::Duration::seconds(30);
        let very_old = now - chrono::Duration::days(700);
        let before_start = chrono::DateTime::from_timestamp_millis(app.now_ms() - 1).unwrap();
        let no_prior = sf(very_old, 1);
        let mut refreshed = att_json("10", "old.png");
        refreshed[0]["content_type"] = "image/png".into();
        let mut create = message_json(described, "retained text");
        create["attachments"] = att_json("10", "old.png");
        app.send(
            &ctx,
            Event::MessageCreate(serde_json::from_value(create).unwrap()),
        );
        let mut with_desc = att_json("10", "old.png");
        with_desc[0]["description"] = "new alt text".into();
        let upd = |id, at, text, att| update_event(id, 456, at, true, text, att);
        let slots = app.snapshots.report_slots.available_permits() as u32;

        let later = sf(created, 6);
        let mut row = obs(
            later.get() as i64,
            created.timestamp_millis(),
            "later observation",
        );
        row.observed_at_ms = now.timestamp_millis();
        store.observe_snapshot(scope.clone(), row).await.unwrap();
        let s = &app.snapshots;
        s.report_unhooked_edit(
            &app,
            &ctx,
            &upd(later, stale, Some("earlier replay"), None),
            None,
            now,
        );
        let deleted = sf(created, 7);
        s.report_unhooked_edit(
            &app,
            &ctx,
            &upd(deleted, now, Some("invalidated"), None),
            None,
            now,
        );
        s.mark_deleted(GID, CID, &[deleted]);
        s.report_unhooked_edit(
            &app,
            &ctx,
            &upd(no_prior, before_start, Some("before startup"), None),
            None,
            before_start + chrono::Duration::milliseconds(2),
        );
        for ev in [
            upd(changed, stale, Some("changed text"), None),
            upd(meta_ref, stale, None, Some(refreshed)),
            upd(no_prior, very_old, Some("very old replay"), None),
            upd(
                unchanged,
                now,
                Some("retained text"),
                Some(with_desc.clone()),
            ),
            upd(described, now, None, Some(with_desc.clone())),
            upd(
                described,
                now + chrono::Duration::milliseconds(1),
                None,
                Some(with_desc),
            ),
            upd(changed, stale, Some("changed text"), None),
            upd(changed, stale, None, Some(att_json("12", "complement.png"))),
            upd(partial, stale, Some("retained text"), None),
            upd(partial, stale, None, Some(att_json("11", "new.png"))),
            update_event(
                sf(very_old, 2),
                457,
                now,
                true,
                Some("fresh without a capture"),
                None,
            ),
        ] {
            app.send(&ctx, Event::MessageUpdate(ev));
        }
        rx.close();
        let (first, initial) = mpsc::channel(2);
        for _ in 0..2 {
            first.send(rx.recv().await.unwrap()).await.unwrap();
        }
        drop(first);
        run(Arc::clone(&app), initial).await;
        proxy
            .wait_for("first partial", |b| b.contains("changed text"))
            .await;
        tokio::time::pause();
        tokio::time::advance(logging::EDIT_REPORT_KEEP + Duration::from_secs(1)).await;
        tokio::time::resume();
        run(Arc::clone(&app), rx).await;
        let _ = Arc::clone(&s.report_slots)
            .acquire_many_owned(slots)
            .await
            .unwrap();

        let reqs = proxy.bodies.lock();
        let reports: Vec<_> = reqs
            .iter()
            .filter(|b| b.starts_with("POST ") && b.contains("Message edited"))
            .collect();
        let desc_count = reports
            .iter()
            .filter(|b| b.contains(&format!("/456/{described}")))
            .count();
        assert_eq!(
            desc_count, 1,
            "description-only change and replay: {reqs:#?}"
        );
        assert!(
            !reports.iter().any(|b| b.contains("complement.png")),
            "delayed partial duplicated"
        );
        assert_eq!(reports.len(), 4, "{reqs:#?}");
        let ch = reports.iter().find(|b| b.contains("changed text")).unwrap();
        let jump = format!("https://discord.com/channels/789/456/{changed}");
        for needle in [
            "retained text",
            "Edited at",
            "Observed at",
            "#archived-thread",
            &jump,
        ] {
            assert!(ch.contains(needle), "{ch}");
        }
        let att = reports.iter().find(|b| b.contains("new.png")).unwrap();
        assert!(att.contains(&format!("https://discord.com/channels/789/456/{partial}")));
        let json: serde_json::Value =
            serde_json::from_str(att.split_once("\r\n\r\n").unwrap().1).unwrap();
        let has_before = json["embeds"][0]["fields"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| {
                f["name"]
                    .as_str()
                    .unwrap()
                    .ends_with("Before (last observed)")
                    && f["value"] == "retained text"
            });
        assert!(has_before, "{att}");
        let fresh = reports
            .iter()
            .find(|b| b.contains("fresh without a capture"))
            .unwrap();
        assert!(
            fresh.contains("https://discord.com/channels/789/457/"),
            "{fresh}"
        );
        assert!(fresh.contains("#457"), "{fresh}");
        assert!(!fresh.contains("Observed at"), "{fresh}");
    }

    #[tokio::test]
    async fn unqueued_edits_compare_with_durable_snapshots_on_a_memory_miss() {
        use serenity::client::EventHandler;

        let app = Fixture::new();
        app.activation.note_discord_connected();
        assert!(app.activation.allows_rule_trigger());
        let scope = app.enroll(GUILD, 100).await;
        let store = app.store(&scope).await;
        app.enable_logs(GUILD, 901, &["message_edit"]).await;
        app.snapshots.content_access.lock().insert(789);
        let proxy = Proxy::start().await;
        let ctx = proxy.ctx().await;
        let handler = crate::handlers::Handler {
            app: Arc::clone(&app),
        };
        let mut rx = app.snapshots.receiver.lock().start().unwrap();
        let now = chrono::DateTime::from_timestamp_millis(app.now_ms()).unwrap();
        let created = now - chrono::Duration::minutes(2);
        let mut expected = Vec::new();
        let cases = [(false, true), (true, false), (true, true), (false, false)];
        for (idx, (unhooked, changed)) in cases.into_iter().enumerate() {
            let id = snowflake_at(created.timestamp_millis(), idx as u64);
            let prior = obs(
                id.get() as i64,
                created.timestamp_millis(),
                "retained original",
            );
            store.observe_snapshot(scope.clone(), prior).await.unwrap();
            let (at, text) = if changed {
                expected.push(id.get());
                (created + chrono::Duration::seconds(10), "real change")
            } else {
                (now, "retained original")
            };
            let ev = update_event(id, 456, at, false, Some(text), None);
            if idx == 0 {
                app.send(&ctx, Event::MessageUpdate(ev.clone()));
                rx.close();
                tokio::time::pause();
                tokio::time::advance(logging::EDIT_REPORT_KEEP + Duration::from_secs(1)).await;
                tokio::time::resume();
            }
            if unhooked {
                handler.message_update(ctx.clone(), None, None, ev).await;
            } else {
                app.send(&ctx, Event::MessageUpdate(ev));
            }
        }
        let slots = &app.snapshots.report_slots;
        drop(Arc::clone(slots).acquire_many_owned(32).await.unwrap());
        run(Arc::clone(&app), rx).await;
        let _ = Arc::clone(slots).acquire_many_owned(32).await.unwrap();
        let reqs = proxy.bodies.lock();
        let reports: Vec<_> = reqs
            .iter()
            .filter(|b| b.starts_with("POST ") && b.contains("Message edited"))
            .collect();
        assert_eq!(reports.len(), expected.len(), "{reports:#?}");
        for id in expected {
            let found = reports.iter().any(|b| {
                b.contains(&format!("/456/{id}"))
                    && b.contains("retained original")
                    && b.contains("real change")
                    && b.contains("Observed at")
            });
            assert!(found, "missing changed edit for {id}: {reports:#?}");
        }
    }

    #[tokio::test]
    async fn memory_cache_outage_fallbacks_for_edits_and_deletes() {
        let core = CoreTemplate::new();
        let tpl = EnrolledTemplate::new(Some(&core)).await;

        // 1. #633: unreachable guild store logs edit, single delete, and bulk delete from memory cache.
        {
            let events = &["message_edit", "message_delete", "message_bulk_delete"];
            let (app, _other, _scope, proxy, ctx) = setup_outage(&core, &tpl, events).await;
            let (edited, bulk_hit, bulk_miss) = (app.sf(1), app.sf(2), app.sf(3));
            app.send_create(&ctx, edited, "first draft text");
            app.send_create(&ctx, bulk_hit, "bulk member text");
            let at = chrono::DateTime::from_timestamp_millis(app.now_ms() + 1).unwrap();
            let upd = update_event(edited, 456, at, true, Some("second draft text"), None);
            app.send(&ctx, Event::MessageUpdate(upd));
            app.send(&ctx, del_ev(edited));
            app.send(&ctx, bulk_ev(&[bulk_hit.get(), bulk_miss.get()]));

            let edit = proxy
                .wait_for("edit", |b| b.contains("Message edited"))
                .await;
            for needle in ["first draft text", "second draft text", "from memory cache"] {
                assert!(edit.contains(needle), "{edit}");
            }
            let single = proxy
                .wait_for("delete", |b| {
                    b.contains("Message deleted") && !b.contains("Bulk")
                })
                .await;
            for needle in ["second draft text", "from memory cache", "<@42>"] {
                assert!(single.contains(needle), "{single}");
            }
            assert!(!single.contains("not captured"), "{single}");
            let bulk = proxy
                .wait_for("bulk", |b| b.contains("bulk member text"))
                .await;
            assert!(
                bulk.contains(&format!(
                    "Message {bulk_hit} | author 42 | from memory cache"
                )),
                "{bulk}"
            );
            assert!(
                bulk.contains(&format!(
                    "Message {bulk_miss} | snapshot storage unavailable"
                )),
                "{bulk}"
            );
            assert!(
                app.snapshots.recent.lock().entries.is_empty(),
                "deleted stayed in memory"
            );
        }

        // 2. Store opens, but closed membership fails create write & delete read -> uses memory cache.
        {
            let (app, scope, store) = Fixture::with_store(&tpl, &[]).await;
            app.enable_logs(GUILD, 901, &["message_delete"]).await;
            store.close_membership(scope).await.unwrap();
            let proxy = Proxy::start().await;
            let ctx = proxy.ctx().await;
            let id = app.sf(1);
            app.send_create(&ctx, id, "observed before the outage");
            app.send(&ctx, del_ev(id));
            let rep = proxy
                .wait_for("delete", |b| b.contains("Message deleted"))
                .await;
            assert!(rep.contains("observed before the outage"), "{rep}");
            assert!(rep.contains("from memory cache"), "{rep}");
            assert!(!rep.contains("snapshot storage unavailable"), "{rep}");
        }

        // 3. Author-omitted edit uses cached prior when durable row is missing OR capture is paused.
        for paused in [false, true] {
            let (app, scope) = Fixture::from_enrolled(&tpl).await;
            app.enable_logs(GUILD, 901, &["message_edit"]).await;
            app.snapshots.content_access.lock().insert(789);
            let proxy = Proxy::start().await;
            let ctx = proxy.ctx().await;
            let now = app.now_ms();
            let id = app.sf(1);
            app.snapshots.remember_recent(
                &scope,
                &obs(id.get() as i64, now, "cached original"),
                true,
            );
            if paused {
                app.snapshots.maintain_at(&app, Some(-1)).await;
                assert!(app.snapshots.capture_paused(&scope));
            }
            let at = chrono::DateTime::from_timestamp_millis(now + 1).unwrap();
            let upd = update_event(id, 456, at, false, Some("current edit"), None);
            app.send(&ctx, Event::MessageUpdate(upd));
            let body = proxy
                .wait_for("edit", |b| b.contains("Message edited"))
                .await;
            for needle in ["cached original", "current edit", "from memory cache"] {
                assert!(body.contains(needle), "paused={paused}: {body}");
            }
            assert!(!body.contains("not captured"), "paused={paused}: {body}");
            if paused {
                assert!(
                    body.contains("capture paused after cleanup failure"),
                    "{body}"
                );
                let store = app.store(&scope).await;
                let rows = store
                    .take_snapshots(scope, CHAN, vec![id.get() as i64], now + 1)
                    .await
                    .unwrap();
                assert!(
                    rows.iter().all(Option::is_none),
                    "paused capture stored a row"
                );
            }
        }

        // 4. Store outage + out-of-order edit does not report newer cached revision as Before.
        {
            let (app, _other, scope, proxy, ctx) =
                setup_outage(&core, &tpl, &["message_edit"]).await;
            let now = chrono::DateTime::from_timestamp_millis(app.now_ms()).unwrap();
            let id = app.sf(1);
            app.send_create(&ctx, id, "original create text");
            let newer = now + chrono::Duration::seconds(2);
            let upd = update_event(id, 456, newer, true, Some("newer edit text"), None);
            app.send(&ctx, Event::MessageUpdate(upd));
            let first = proxy
                .wait_for("newer edit", |b| b.contains("newer edit text"))
                .await;
            assert!(first.contains("original create text"), "{first}");
            let older = newer - chrono::Duration::seconds(1);
            let upd = update_event(id, 456, older, true, Some("older edit text"), None);
            app.send(&ctx, Event::MessageUpdate(upd));
            let body = proxy
                .wait_for("older edit", |b| b.contains("older edit text"))
                .await;
            let json: serde_json::Value =
                serde_json::from_str(body.split("\r\n\r\n").last().unwrap()).unwrap();
            let before = json["embeds"][0]["fields"]
                .as_array()
                .unwrap()
                .iter()
                .find(|f| f["name"].as_str().unwrap().contains("Before"))
                .unwrap()["value"]
                .as_str()
                .unwrap();
            assert!(!before.contains("newer edit text"), "{body}");
            assert!(!body.contains("from memory cache"), "{body}");
            let cached = app.snapshots.take_recent(&scope, CID, id).unwrap();
            assert_eq!(cached.fields.content.as_deref(), Some("newer edit text"));
        }
    }

    #[tokio::test]
    async fn memory_cache_caps_expiry_and_edit_merge_invariants() {
        let tpl = EnrolledTemplate::new(None).await;
        let (app, scope) = Fixture::from_enrolled(&tpl).await;
        let key = |id| (789, 456, id);

        // 1. Count, byte, and age caps.
        let now = 1_800_000_000_000;
        let mut recent = RecentMessages::default();
        for id in 1..=(MAX_RECENT as i64 + 10) {
            recent.observe(&scope, &obs(id, now, "short"), true, now);
        }
        assert_eq!(recent.entries.len(), MAX_RECENT);
        assert!(recent.get(key(10), &scope, now).is_none(), "oldest kept");
        assert!(
            recent
                .get(key(MAX_RECENT as u64 + 10), &scope, now)
                .is_some()
        );

        let mut recent = RecentMessages::default();
        let large = "x".repeat(MAX_TEXT_BYTES);
        for id in 1..=1000 {
            recent.observe(&scope, &obs(id, now, &large), true, now);
            assert!(recent.bytes <= MAX_RECENT_BYTES);
        }
        assert!(recent.entries.len() < 1000);
        let sum: usize = recent.entries.values().map(|e| e.size).sum();
        assert_eq!(recent.bytes, sum);
        assert!(recent.get(key(1000), &scope, now).is_some());

        let mut recent = RecentMessages::default();
        let old = now - (23 * 60 + 59) * 60_000;
        let mut late = obs(1, old, "late arrival");
        late.observed_at_ms = now;
        recent.observe(&scope, &late, true, now);
        assert!(recent.get(key(1), &scope, now).is_some());

        let edit_at = now + 30_000;
        late.observed_at_ms = edit_at;
        late.edit_at_ms = Some(edit_at);
        late.fields.content = Some("late edit".into());
        recent.observe(&scope, &late, true, edit_at);
        let later = now + 60_000;
        let before = recent.get(key(1), &scope, later - 1).unwrap();
        assert_eq!(before.fields.content.as_deref(), Some("late edit"));
        assert!(
            recent.get(key(1), &scope, later).is_none(),
            "expired row still readable"
        );
        recent.observe(&scope, &obs(2, later, "new"), true, later);
        assert!(recent.take(key(1), &scope, later).is_none(), "expired row");
        assert!(!recent.entries.contains_key(&key(1)));
        assert!(
            recent
                .observe(&scope, &obs(3, old - 2000, "late"), true, later)
                .is_none()
        );
        assert!(!recent.entries.contains_key(&key(3)));

        // 2. Out-of-order expiry and idle maintenance release.
        let now_app = app.now_ms();
        let mut recent = RecentMessages::default();
        recent.observe(&scope, &obs(1, now_app, "live head"), true, now_app);
        recent.observe(
            &scope,
            &obs(2, now_app - RECENT_LIFETIME_MS + 1000, "older"),
            true,
            now_app,
        );
        let later = now_app + 2000;
        recent.observe(&scope, &obs(3, later, "newest"), true, later);
        assert!(
            recent.entries.contains_key(&key(2)),
            "front-only trim stops at live head"
        );
        recent.expire(later);
        assert!(!recent.entries.contains_key(&key(2)));
        assert_eq!(recent.entries.len(), 2);
        assert!(!recent.order.contains(&key(2)));
        let sum: usize = recent.entries.values().map(|e| e.size).sum();
        assert_eq!(recent.bytes, sum);

        app.snapshots
            .remember_recent(&scope, &obs(4, now_app, "idle message"), true);
        assert_eq!(app.snapshots.recent.lock().entries.len(), 1);
        app.snapshots
            .maintain_at(&app, Some(now_app + RECENT_LIFETIME_MS))
            .await;
        {
            let recent = app.snapshots.recent.lock();
            assert!(
                recent.entries.is_empty(),
                "idle cache kept an expired entry"
            );
            assert_eq!(recent.bytes, 0);
        }

        // 3. First-supplied fields win at a single edit timestamp.
        let edit = |at, text: Option<&str>, att: Option<(i64, i64)>| SnapshotObservation {
            edit_at_ms: at,
            coverage_epoch: 0,
            fields: SnapshotFields {
                content: text.map(Into::into),
                content_original_bytes: text.map(|t| t.len() as i64),
                attachments: att.map(|(id, _)| {
                    vec![SnapshotAttachment {
                        description: None,
                        id,
                        filename: format!("file-{id}"),
                        size: 1,
                        content_type: None,
                        url: String::new(),
                    }]
                }),
                attachments_omitted: att.map(|(_, o)| o),
                attachments_truncated: att.is_some_and(|(_, o)| o > 0),
                author_id: Some(42),
                ..Default::default()
            },
            ..obs(1, now, "")
        };
        let mut recent = RecentMessages::default();
        let at = now + 10;
        for (ev, create) in [
            (edit(None, Some("A"), Some((1, 0))), true),
            (edit(Some(at), Some("B"), None), false),
            (edit(Some(at), Some("conflict"), None), false),
            (edit(Some(at), None, Some((2, 3))), false),
            (edit(Some(at), None, Some((9, 0))), false),
            (edit(Some(at - 1), Some("stale"), None), false),
        ] {
            recent.observe(&scope, &ev, create, now);
        }
        let att_ids = |r: &MessageSnapshot| -> Vec<_> {
            r.fields
                .attachments
                .iter()
                .flatten()
                .map(|a| a.id)
                .collect()
        };
        let row = recent.get(key(1), &scope, now).unwrap();
        assert_eq!(row.fields.content.as_deref(), Some("B"));
        assert_eq!(row.fields.content_original_bytes, Some(1));
        assert_eq!(att_ids(&row), vec![2]);
        assert_eq!(row.fields.attachments_omitted, Some(3));
        assert!(row.fields.attachments_truncated);

        recent.observe(&scope, &edit(Some(at + 1), Some("later"), None), false, now);
        let row = recent.take(key(1), &scope, now).unwrap();
        assert_eq!(row.fields.content.as_deref(), Some("later"));
        assert_eq!(row.fields.content_original_bytes, Some(5));
        assert_eq!(att_ids(&row), vec![2]);

        // 4. Edit merging, older-edit rejection, replay detection, textless edits, and delete tombstones.
        let (app, scope) = Fixture::from_enrolled(&tpl).await;
        let now = app.now_ms();
        let s = &app.snapshots;
        let mk = |at, text: Option<&str>| SnapshotObservation {
            edit_at_ms: at,
            fields: SnapshotFields {
                content: text.map(Into::into),
                author_id: Some(42),
                ..Default::default()
            },
            ..obs(1, now, "")
        };
        assert!(
            s.remember_recent(&scope, &mk(Some(now), Some("edit")), false)
                .is_none()
        );
        assert!(s.recent.lock().entries.is_empty());
        s.remember_recent(&scope, &mk(None, Some("original")), true);
        let before = s
            .remember_recent(&scope, &mk(Some(now + 2), Some("second")), false)
            .unwrap();
        assert_eq!(before.fields.content.as_deref(), Some("original"));
        assert_eq!(before.generation, logging::MEMORY_CACHE_GENERATION);
        assert!(
            s.remember_recent(&scope, &mk(Some(now + 1), Some("first")), false)
                .is_none(),
            "newer cached revision returned as older edit prior"
        );
        let replay = mk(Some(now + 2), Some("second"));
        let same_rev = s.remember_recent(&scope, &replay, false).unwrap();
        assert_eq!(same_rev.edit_at_ms, replay.edit_at_ms);
        assert!(!replay.changes_retained_edit(&same_rev));
        let before = s
            .remember_recent(&scope, &mk(Some(now + 3), None), false)
            .unwrap();
        assert_eq!(before.fields.content.as_deref(), Some("second"));
        s.unhooked_delete(GID, CID, &[MessageId::new(1)]);
        assert!(s.recent.lock().entries.is_empty());
        s.remember_recent(&scope, &mk(None, Some("replayed")), true);
        assert!(
            s.recent.lock().entries.is_empty(),
            "deleted identity cached again"
        );
    }

    #[tokio::test]
    async fn memory_cache_is_bound_to_the_captured_scope() {
        let app = Fixture::new();
        let first = app.enroll(GUILD, 100).await;
        let cache = Cache::new();
        cache_guild(&cache, 789, 100);
        let now = app.now_ms();
        let s = &app.snapshots;
        let edit = |id| SnapshotObservation {
            edit_at_ms: Some(now + 1),
            ..obs(id, now, "edited")
        };
        s.remember_recent(&first, &obs(1, now, "old membership text"), true);
        assert_eq!(s.recent.lock().entries.len(), 1);
        s.clear_guild(&Cache::new(), GID);
        assert!(s.recent.lock().entries.is_empty());
        s.remember_recent(&first, &obs(1, now, "old membership text"), true);
        assert!(
            s.recent.lock().entries.is_empty(),
            "stale work restored old membership"
        );

        s.refresh_scope(&app, &cache, GID).await;
        assert!(s.scope(789).is_some_and(|sc| same_scope(&sc, &first)));
        for id in [2, 5] {
            s.remember_recent(&first, &obs(id, now, "first membership text"), true);
        }
        crate::db::enroll_guild(&app.db, GUILD, 200)
            .await
            .unwrap()
            .unwrap();
        cache_guild(&cache, 789, 200);
        s.refresh_scope(&app, &cache, GID).await;
        let second = s.scope(789).unwrap();
        assert!(!same_scope(&first, &second), "membership was not replaced");
        assert!(s.take_recent(&first, CID, MessageId::new(5)).is_none());
        assert!(
            s.remember_recent(&first, &obs(3, now, "late old work"), true)
                .is_none()
        );
        assert!(!s.recent.lock().entries.contains_key(&(789, 456, 3)));
        assert!(s.remember_recent(&second, &edit(2), false).is_none());
        assert!(s.take_recent(&second, CID, MessageId::new(2)).is_none());
        assert!(s.recent.lock().entries.is_empty());
        s.remember_recent(&second, &obs(4, now, "current membership text"), true);
        let row = s.take_recent(&second, CID, MessageId::new(4)).unwrap();
        assert_eq!(
            row.fields.content.as_deref(),
            Some("current membership text")
        );
    }

    #[test]
    fn clear_guild_does_not_hold_known_humans_while_waiting_for_recent() {
        let s = Arc::new(SnapshotIngress::default());
        s.content_access.lock().insert(789);
        s.remember_human((789, 456, 1));
        let recent = s.recent.lock();
        let (tx, rx) = std::sync::mpsc::channel();
        *s.clearing_recent.lock() = Some(tx);
        let s2 = Arc::clone(&s);
        let clearing = std::thread::spawn(move || s2.clear_guild(&Cache::new(), GID));
        rx.recv_timeout(Duration::from_secs(5))
            .expect("guild clear did not reach recent cache");
        assert!(!s.content_access.lock().contains(&789));
        let deleted = s.deleted.lock();
        let known = s.known_humans.try_lock_for(Duration::from_secs(2));
        let progressed = known.is_some();
        drop((known, deleted, recent));
        clearing.join().unwrap();
        assert!(
            progressed,
            "guild clear held known_humans while waiting for recent"
        );
        assert!(!s.known_human((789, 456, 1)));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn saturated_report_slots_block_and_observe_pending_automod_without_spawning() {
        let app = Fixture::new();
        app.enable_logs(GUILD, 903, &["message_bulk_delete"]).await;
        let attempt = prep_mark(&app, 1_000).attempt;
        let held: Vec<_> = (0..32)
            .map(|_| acquire_report_slot(&app).unwrap())
            .collect();
        let before_fail = app.log_delivery_failures.load(Ordering::Relaxed);
        assert!(acquire_report_slot(&app).is_none());
        assert_eq!(
            app.log_delivery_failures.load(Ordering::Relaxed),
            before_fail + 1
        );

        let ctx = test_delete_context().await;
        let before_refs = Arc::strong_count(&app);
        for offset in 0..128u64 {
            app.send(&ctx, bulk_ev(&[1_000 + offset]));
        }
        assert_eq!(
            Arc::strong_count(&app),
            before_refs,
            "saturated bulk deletes spawned tasks"
        );
        let m = &app.automod_delete_marks;
        assert!(m.gateway_observed_unsettled(789, 456, 1_000));
        assert!(!m.bulk_log_contains(789, 456, 1_000));
        let rem = m.remove_unconfirmed(789, 456, 1_000, attempt);
        assert_eq!(rem.action, UnconfirmedMarkRemoval::ReplayPlainDelete);
        let sink = RecordingSink::default();
        logging::replay_unconfirmed_plain_delete(
            &app,
            &sink,
            GID,
            CID,
            MessageId::new(1_000),
            &rem,
        )
        .await;
        let messages = sink.messages.lock();
        assert_eq!(messages.len(), 1, "{messages:?}");
        drop(messages);
        drop((held, ctx));
        assert!(acquire_report_slot(&app).is_some());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn peeled_automod_delivers_under_held_report_slots() {
        let core = CoreTemplate::new();
        for held_slots in [32, 31] {
            let app = Fixture::from_core(&core);
            app.enable_logs(GUILD, 901, &["automod_delete"]).await;
            let confirmed = prep_mark(&app, 123);
            assert!(confirm_mark(&app, &confirmed, 123).is_none());
            let pending = prep_mark(&app, 124).attempt;
            let proxy = Proxy::start().await;
            let ctx = proxy.ctx().await;
            let held: Vec<_> = (0..held_slots)
                .map(|_| acquire_report_slot(&app).unwrap())
                .collect();
            let before = Arc::strong_count(&app);
            app.send(&ctx, bulk_ev(&[123, 124]));
            assert_eq!(
                Arc::strong_count(&app),
                before + 1,
                "held_slots={held_slots}"
            );
            proxy
                .wait_for("peeled automod report", |b| {
                    b.contains("Bad words") && b.contains("123") && b.contains("901")
                })
                .await;
            let m = &app.automod_delete_marks;
            assert!(
                m.gateway_observed_unsettled(789, 456, 124),
                "held_slots={held_slots}"
            );
            assert!(!m.bulk_log_contains(789, 456, 124));
            let rem = m.remove_unconfirmed(789, 456, 124, pending);
            assert_eq!(rem.action, UnconfirmedMarkRemoval::ReplayPlainDelete);
            drop((held, ctx));
        }
    }

    #[tokio::test]
    async fn bulk_delete_snapshot_storage_failure_peels_automod_marks() {
        let app = Fixture::new();
        let scope = app.enroll(GUILD, 100).await;
        let store = app.store(&scope).await;
        app.enable_logs(GUILD, CHAN, &["automod_delete", "message_bulk_delete"])
            .await;
        app.snapshots.content_access.lock().insert(789);
        let prep = prep_mark(&app, 10);
        confirm_mark(&app, &prep, 10);
        store.close_membership(scope.clone()).await.unwrap();
        let epoch = app.snapshots.epoch.current();
        let res = store
            .take_snapshots_at_epoch(scope, CHAN, vec![10, 11], app.now_ms(), epoch)
            .await;
        assert!(res.is_err(), "closed membership must fail snapshot reads");
        let (peeled, tx) = peel_ids(&app, &[10, 11], true);
        assert_eq!(peeled.len(), 1);
        assert_eq!(peeled[0].event, "automod_delete");
        assert_eq!(tx.unknown, 1);
        assert!(!app.automod_delete_marks.inner.lock().contains(789, 456, 10));
    }

    #[tokio::test]
    async fn automod_bulk_cap_omits_unreserved_ids_and_releases_after_ambiguous_settlement() {
        let core = CoreTemplate::new();
        let reserve = |app: &BotState, id| {
            app.automod_delete_marks
                .observe_and_reserve_bulk_delete(789, 456, id, None, true)
                .1
        };

        // 1. Cap miss omits unreserved id from transcript so REST failure replays plain delete once.
        {
            let app = Fixture::from_core(&core);
            app.enable_logs(GUILD, 903, &["message_bulk_delete"]).await;
            let mut first = None;
            for msg in 1..=MAX_AUTOMOD_DELETE_MARKS as u64 {
                let attempt = prep_mark(&app, msg).attempt;
                if msg == 1 {
                    first = Some(attempt);
                }
                assert!(reserve(&app, msg), "setup reservation failed at {msg}");
            }
            let m = &app.automod_delete_marks;
            m.remove_unconfirmed(789, 456, 1, first.unwrap());
            let overflow = MAX_AUTOMOD_DELETE_MARKS as u64 + 1;
            let attempt = prep_mark(&app, overflow).attempt;
            let (peeled, tx) = peel_ids(&app, &[overflow], false);
            assert!(peeled.is_empty());
            assert!(
                tx.pending_automod.is_empty(),
                "cap-missed id stayed in transcript"
            );
            assert_eq!(tx.total, 0);
            assert!(!tx.worth_sending());
            assert!(!m.bulk_log_contains(789, 456, overflow));
            let rem = m.remove_unconfirmed(789, 456, overflow, attempt);
            assert_eq!(rem.action, UnconfirmedMarkRemoval::ReplayPlainDelete);
            let sink = RecordingSink::default();
            logging::replay_unconfirmed_plain_delete(
                &app,
                &sink,
                GID,
                CID,
                MessageId::new(overflow),
                &rem,
            )
            .await;
            let messages = sink.messages.lock();
            assert_eq!(messages.len(), 1, "{messages:?}");
        }

        // 2. Settled ambiguous rows retain suppression capacity until pruned, then accept new reservations.
        {
            let app = Fixture::from_core(&core);
            app.enable_logs(GUILD, 903, &["message_bulk_delete"]).await;
            let m = &app.automod_delete_marks;
            for msg in 1..=MAX_AUTOMOD_DELETE_MARKS as u64 {
                let attempt = prep_mark(&app, msg);
                assert!(reserve(&app, msg), "setup reservation failed at {msg}");
                let done = m.finish_bulk_delivery(
                    789,
                    456,
                    &[msg],
                    logging::BulkDeliveryOutcome::Ambiguous,
                );
                assert!(done.is_empty());
                assert!(
                    confirm_mark(&app, &attempt, msg).is_none(),
                    "ambiguous bulk owns {msg}"
                );
            }
            let blocked = MAX_AUTOMOD_DELETE_MARKS as u64 + 1;
            let blocked_att = prep_mark(&app, blocked);
            let (peeled, tx) = peel_ids(&app, &[blocked], false);
            assert!(peeled.is_empty());
            assert!(
                tx.pending_automod.is_empty(),
                "full ambiguous cache kept unreserved id"
            );
            assert!(!tx.worth_sending());
            let sink = RecordingSink::default();
            let s = confirm_mark(&app, &blocked_att, blocked).expect("unreserved mark settles");
            let ctx = logging::AutomodDeleteContext {
                guild_id: 789,
                channel: 456,
                message: blocked,
                rule_id: &s.rule_id,
                rule_name: &s.rule_name,
                reason: &s.reason,
            };
            logging::emit_reconciled_automod_delete(
                &app,
                &sink,
                ctx,
                s.retained.as_ref(),
                s.fallback_to_bulk,
            )
            .await;
            let messages = sink.messages.lock();
            assert!(messages.is_empty(), "{messages:?}");
            drop(messages);

            let still = blocked + 1;
            prep_mark(&app, still);
            assert!(
                !reserve(&app, still),
                "suppression window released capacity immediately"
            );
            let settled = m.bulk_settled_at(789, 456, 1).unwrap();
            m.prune_at(settled + Duration::from_secs(10 * 60));

            let rec = still + 1;
            prep_mark(&app, rec);
            let (peeled, tx) = peel_ids(&app, &[rec], false);
            assert!(peeled.is_empty());
            assert_eq!(tx.pending_automod, vec![MessageId::new(rec)]);
            assert!(tx.worth_sending());
            assert!(m.bulk_log_contains(789, 456, rec));
        }
    }

    #[tokio::test]
    async fn maintenance_drains_expiry_batches_and_reports_health_states() {
        let tpl = EnrolledTemplate::new(None).await;

        // 1. Drains >4 expiry batches (401 rows), reports active/unavailable, pauses & recovers.
        {
            let (app, scope, store) = Fixture::with_store(&tpl, &[]).await;
            let now = 1_700_000_000_000;
            for id in 1..=401 {
                let mut item = obs(id, now - 23 * 3_600_000, "A");
                item.observed_at_ms = now;
                let out = store
                    .observe_snapshot_at_for_test(scope.clone(), item, now)
                    .await
                    .unwrap();
                assert_eq!(out, SnapshotOutcome::Stored);
            }
            let s = &app.snapshots;
            s.content_access.lock().insert(789);
            assert_eq!(
                s.maintain_at(&app, Some(now + 2 * 3_600_000)).await,
                Duration::from_secs(30)
            );
            assert_eq!(
                s.maintain_at(&app, Some(now + 2 * 3_600_000 + 1)).await,
                Duration::from_secs(120)
            );
            let usage = store.measure_usage(false).await.unwrap();
            let health = usage.snapshot_health.unwrap();
            assert_eq!(usage.snapshot_count, Some(0));
            assert_eq!(health.expired_count, 401);
            assert_eq!(health.state, "active");
            assert_eq!(health.reason, None);

            s.content_access.lock().remove(&789);
            s.maintain_at(&app, Some(now + 2 * 3_600_000 + 2)).await;
            let health = store
                .measure_usage(false)
                .await
                .unwrap()
                .snapshot_health
                .unwrap();
            assert_eq!(health.state, "unavailable");
            assert_eq!(health.reason.as_deref(), Some("content_access"));

            s.maintain_at(&app, Some(-1)).await;
            assert!(s.capture_paused(&scope));
            s.maintain_at(&app, Some(now + 2 * 3_600_000 + 1)).await;
            assert!(!s.capture_paused(&scope));
        }

        // 2. Disabled capture reports disabled health even with content access.
        {
            let mut cfg = crate::config::BotProcessConfig::default();
            cfg.bot.message_capture_enabled = false;
            let (app, scope) = Fixture::from_enrolled_cfg(&tpl, cfg).await;
            let store = app.store(&scope).await;
            app.snapshots.content_access.lock().insert(789);
            app.snapshots.maintain_at(&app, None).await;
            let health = store
                .measure_usage(false)
                .await
                .unwrap()
                .snapshot_health
                .unwrap();
            assert_eq!(health.state, "disabled");
            assert_eq!(health.reason.as_deref(), Some("disabled"));
        }
    }

    #[tokio::test]
    async fn scope_refresh_and_delayed_guild_clear_invariants() {
        use serenity::model::event::GuildDeleteEvent;

        let tpl = EnrolledTemplate::new(None).await;
        async fn observe_join(app: &BotState, joined: i64) {
            crate::enrollment_repair::observe_gateway_membership(
                &app.db,
                &app.tenant,
                789,
                Some(joined),
                false,
                true,
            )
            .await
            .unwrap();
        }
        let joined_of = |app: &BotState| {
            app.snapshots
                .scope(789)
                .map(|s| s.enrollment().joined_at_ns)
        };

        // 1. Lookup failure preserves cached scope; absent enrollment clears cached scope.
        for (label, retire, expect) in [
            ("tenant_lookup_error_preserves_scope", false, true),
            ("absent_enrollment_clears_scope", true, false),
        ] {
            let (app, _scope) = Fixture::from_enrolled(&tpl).await;
            app.snapshots.content_access.lock().insert(789);
            if retire {
                crate::db::retire_guild_enrollment(&app.db, GUILD, 100)
                    .await
                    .unwrap();
            } else {
                app.db
                    .with_conn(|c| {
                        c.execute_batch_bounded(
                            "DELETE FROM guild_store_placements WHERE guild_id=789",
                            64 * 1024 * 1024,
                        )
                    })
                    .await
                    .unwrap();
            }
            let cache = Cache::new();
            cache_guild(&cache, 789, 100);
            app.snapshots.refresh_scope(&app, &cache, GID).await;
            assert_eq!(
                app.snapshots.scopes.lock().contains_key(&789),
                expect,
                "{label}"
            );
        }

        // 2. Pending scope refresh cannot restore unavailable, departed, or rejoined guilds.
        {
            let (app, old) = Fixture::from_enrolled(&tpl).await;
            let (s, cache) = (&app.snapshots, Cache::new());
            for unavail in [true, false] {
                cache_guild(&cache, 789, 100);
                let pending = s.begin_scope_refresh(&cache, GID).unwrap();
                let enr = crate::db::guild_enrollment(&app.db, GUILD)
                    .await
                    .unwrap()
                    .unwrap();
                let delayed = app.tenant.scope(enr).await.unwrap();
                let mut del: GuildDeleteEvent = serde_json::from_value(
                    serde_json::json!({"id": "789", "unavailable": unavail}),
                )
                .unwrap();
                cache.update(&mut del);
                s.clear_guild(&cache, GID);
                pending.publish(&cache, Some(delayed));
                s.refresh_scope(&app, &cache, GID).await;
                assert!(joined_of(&app).is_none(), "unavailable={unavail}");
            }

            cache_guild(&cache, 789, 100);
            let pending = s.begin_scope_refresh(&cache, GID).unwrap();
            cache_guild(&cache, 789, 200);
            pending.publish(&cache, Some(old.clone()));
            assert!(
                joined_of(&app).is_none(),
                "cache transition fences old result"
            );
            s.scopes
                .lock()
                .insert(789, (old.enrollment().joined_at_ns, old));
            s.refresh_scope(&app, &cache, GID).await;
            assert!(
                joined_of(&app).is_none(),
                "membership mismatch must evict old scope"
            );

            let pending = s.begin_scope_refresh(&cache, GID).unwrap();
            observe_join(&app, 200).await;
            s.refresh_scope(&app, &cache, GID).await;
            pending.publish(&cache, None);
            assert_eq!(joined_of(&app), Some(200));
            assert!(s.scope_refreshes.lock().is_empty());
        }

        // 3. Delayed guild clear keeps replacement scope, but drops earlier same-second REST join.
        {
            let (app, old) = Fixture::from_enrolled(&tpl).await;
            let (s, cache) = (&app.snapshots, Cache::new());
            cache_guild(&cache, 789, 200);
            observe_join(&app, 200).await;
            let pending = s.begin_scope_refresh(&cache, GID).unwrap();
            let enr = crate::db::guild_enrollment(&app.db, GUILD)
                .await
                .unwrap()
                .unwrap();
            let replacement = app.tenant.scope(enr).await.unwrap();
            s.scopes
                .lock()
                .insert(789, (old.enrollment().joined_at_ns, old));
            s.clear_guild(&cache, GID);
            assert!(joined_of(&app).is_none());

            pending.publish(&cache, Some(replacement));
            assert_eq!(joined_of(&app), Some(200));
            s.clear_guild(&cache, GID);
            assert_eq!(joined_of(&app), Some(200));

            observe_join(&app, 1_000_000_000).await;
            cache_guild(&cache, 789, 1_100_000_000);
            s.refresh_scope(&app, &cache, GID).await;
            assert_eq!(joined_of(&app), Some(1_000_000_000));
            cache_guild(&cache, 789, 1_900_000_000);
            s.clear_guild(&cache, GID);
            assert!(
                joined_of(&app).is_none(),
                "earlier Gateway join scope must not survive cleanup"
            );
        }
    }

    #[test]
    fn fields_capture_distinguishes_empty_from_missing_and_clips_unicode() {
        let missing = fields(None, None, Some(9), None);
        let empty = fields(Some(""), Some(&[]), Some(9), None);
        assert_eq!(missing.content, None);
        assert_eq!(missing.attachments, None);
        assert_eq!(empty.content.as_deref(), Some(""));
        assert!(empty.attachments.as_ref().unwrap().is_empty());

        let long = "🦀".repeat(MAX_TEXT_BYTES / 4 + 1);
        let retained = fields(Some(&long), None, Some(9), None);
        assert!(retained.content_truncated);
        assert_eq!(retained.content_original_bytes, Some(long.len() as i64));
        assert_eq!(retained.content.as_deref().unwrap().len(), MAX_TEXT_BYTES);

        let url = format!("https://example.invalid/{}", "🌕".repeat(300));
        let att: serenity::model::channel::Attachment = serde_json::from_value(serde_json::json!({
            "id": "1", "filename": "🦀".repeat(80), "url": url, "proxy_url": url,
            "size": 100, "content_type": format!("image/{}", "🦀".repeat(40)),
            "description": "🦀".repeat(1025)
        }))
        .unwrap();
        let obs = fields(None, Some(&[att]), Some(9), None);
        assert!(obs.attachments_truncated);
        assert_eq!(obs.attachments_omitted, Some(0));
        let [att] = obs.attachments.unwrap().try_into().unwrap();
        assert_eq!(att.description.as_deref(), Some("🦀".repeat(1024).as_str()));
        assert!(att.filename.len() <= 256);
        assert!(att.url.len() <= 1024);
        assert!(att.content_type.unwrap().len() <= 128);
    }

    #[test]
    fn transition_report_handles_capacity_refusal_and_memory_cache_priors() {
        let cached = test_snapshot(logging::MEMORY_CACHE_GENERATION, "cached prior");
        let report_for = |outcome, before, after| {
            let mut r = edit_report(789, "event text");
            let tr = SnapshotTransition {
                outcome,
                before,
                after,
                same_revision_before: None,
            };
            apply_transition_report(&mut r, &tr);
            apply_cached_edit_prior(&mut r, &tr, Some(&cached));
            r
        };
        for outcome in [SnapshotOutcome::Missing, SnapshotOutcome::Stored] {
            let r = report_for(outcome, None, None);
            assert!(r.vars["before"].contains("cached prior"), "{outcome:?}");
            assert_eq!(r.vars["after"], "event text");
            assert_eq!(r.vars["coverage"], "from memory cache");
        }
        let refused = report_for(SnapshotOutcome::CapacityRefused, None, None);
        assert!(refused.vars["before"].contains("cached prior"));
        assert_eq!(refused.vars["after"], "event text");
        assert!(refused.vars["coverage"].starts_with("from memory cache"));
        assert!(refused.vars["coverage"].contains("not retained (capacity)"));

        let stored = report_for(
            SnapshotOutcome::CapacityRefused,
            None,
            Some(test_snapshot(3, "stored")),
        );
        assert!(stored.vars["before"].contains("stored"));
        assert!(stored.vars["coverage"].starts_with("last retained observation"));
        let stored = report_for(
            SnapshotOutcome::Stored,
            Some(test_snapshot(3, "stored")),
            None,
        );
        assert!(stored.vars["before"].contains("stored"));

        let prior = MessageSnapshot {
            guild_id: 1,
            channel_id: 2,
            message_id: 3,
            first_observed_at_ms: 2,
            last_observed_at_ms: 3,
            expires_at_ms: 86_400_001,
            coverage_epoch: 10,
            continuous: true,
            content_supplied: false,
            ..test_snapshot(1, "A")
        };
        let mut r = edit_report(1, "B");
        r.vars.insert("attachments".into(), "2".into());
        let refused = SnapshotTransition {
            outcome: SnapshotOutcome::CapacityRefused,
            before: None,
            after: Some(prior),
            same_revision_before: None,
        };
        apply_transition_report(&mut r, &refused);
        assert_eq!(r.vars["before"], "A");
        assert_eq!(r.vars["after"], "B");
        assert_eq!(r.vars["attachments"], "2");
        assert!(r.vars["coverage"].contains("not retained"));
        assert!(r.vars["coverage"].contains("gap"));

        apply_transition_report(
            &mut r,
            &SnapshotTransition {
                after: None,
                ..refused
            },
        );
        assert_eq!(r.vars["before"], "unavailable (not captured)");
        assert_eq!(r.vars["after"], "B");
        assert!(r.vars["coverage"].contains("prior observation unavailable"));
    }

    #[test]
    fn deletion_bloom_allocates_by_hour_and_reuses_full_ring() {
        let mut bloom = DeletionBloom::new();
        let cap = |b: &DeletionBloom| b.bits.iter().map(Vec::capacity).sum::<usize>();
        let (first, second, third) = ((1, 2, 3), (1, 2, 4), (1, 2, 5));
        assert_eq!(cap(&bloom), 0, "no bitmap payload at startup");
        assert!(!bloom.contains(first));
        for key in [first, second] {
            bloom.insert_at(key, 0);
            assert!(bloom.contains_at(key, 0));
            assert_eq!(cap(&bloom), DeletionBloom::BUCKET_BYTES);
        }
        bloom.insert_at(third, 23);
        for key in [first, second, third] {
            assert!(bloom.contains_at(key, 23));
        }
        assert_eq!(cap(&bloom), 2 * DeletionBloom::BUCKET_BYTES);
        assert!(!bloom.contains_at(first, 24));
        assert!(bloom.contains_at(third, 24));
        for hour in 24..=47 {
            bloom.insert_at((1, 2, hour), hour);
        }
        assert_eq!(cap(&bloom), 24 * DeletionBloom::BUCKET_BYTES);
        for hour in 24..=47 {
            assert!(bloom.contains_at((1, 2, hour), 47));
        }
        assert!(!bloom.contains_at(first, 47));
        assert!(!bloom.contains_at(third, 47));
    }

    #[test]
    fn ingress_bounds_deletions_losses_and_pressure_invariants() {
        // 1. Author provenance cap & gap epoch bump.
        let ingress = SnapshotIngress::default();
        let start_epoch = ingress.epoch.current();
        for id in 1..=(MAX_KNOWN as u64 + 1) {
            ingress.remember_human((1, 2, id));
        }
        assert!(!ingress.known_human((1, 2, 1)));
        assert!(ingress.known_human((1, 2, MAX_KNOWN as u64 + 1)));
        assert_eq!(ingress.known_humans.lock().entries.len(), MAX_KNOWN);
        assert!(ingress.epoch.current() > start_epoch);

        // 2. Deleted identity survives exact-map overflow via bloom; unhooked_delete blocks late creates/edits.
        let (g, c) = (GuildId::new(1), ChannelId::new(2));
        let ids: Vec<_> = (1..=MAX_KNOWN as u64 + 1).map(MessageId::new).collect();
        ingress.mark_deleted(g, c, &ids);
        {
            let d = ingress.deleted.lock();
            assert!(matches!(
                d.knowledge((1, 2, 1)),
                DeletionKnowledge::Possible
            ));
            assert!(matches!(
                d.knowledge((1, 2, MAX_KNOWN as u64 + 1)),
                DeletionKnowledge::Exact
            ));
        }
        assert!(ingress.deletion_recorded(g, c, ids[0]));
        assert!(ingress.deletion_recorded(g, c, ids[MAX_KNOWN]));

        assert!(!ingress.deleted((789, 456, 123)));
        ingress.unhooked_delete(GID, CID, &[MessageId::new(123)]);
        assert!(ingress.deleted((789, 456, 123)));

        // 3. Item & byte overload refusal without exceeding bounds.
        let permits: Vec<_> = (0..MAX_PENDING)
            .map(|_| ingress.sender.try_reserve().unwrap())
            .collect();
        assert!(ingress.sender.try_reserve().is_err());
        drop(permits);
        assert_eq!(
            ingress.reserve_bytes(MAX_PENDING_BYTES),
            ByteAdmission::Reserved
        );
        assert_eq!(ingress.reserve_bytes(1), ByteAdmission::Refused);
        assert_eq!(ingress.bytes.load(Ordering::Acquire), MAX_PENDING_BYTES);
        ingress.bytes.fetch_sub(MAX_PENDING_BYTES, Ordering::AcqRel);
        assert_eq!(ingress.reserve_bytes(1), ByteAdmission::Reserved);

        // 4. Known store losses are isolated per physical store and unbounded across stores.
        let loss = SnapshotIngress::default();
        loss.gap_store("store-a");
        loss.gap();
        assert_eq!(loss.take_loss("store-b"), 0);
        assert_eq!(loss.take_loss("store-a"), 1);
        assert_eq!(loss.take_loss("store-a"), 0);
        for i in 0..1025 {
            loss.gap_store(&format!("store-{i}"));
            loss.health_initialized.lock().insert(format!("store-{i}"));
        }
        assert_eq!(loss.lost_pending.lock().len(), 1025);
        assert_eq!(loss.take_loss("store-1024"), 1);
        assert!(loss.health_initialized.lock().contains("store-1024"));

        // 5. Bulk ID deduplication before 100-id storage chunks.
        let ids: Vec<_> = (1..=101)
            .map(MessageId::new)
            .chain([MessageId::new(1), MessageId::new(101)])
            .collect();
        let unique = unique_ids(&ids);
        assert_eq!(unique.len(), 101);
        assert_eq!(unique.chunks(100).count(), 2);
        assert_eq!(unique[0], MessageId::new(1));
        assert_eq!(unique[100], MessageId::new(101));

        // 6. Overview usage pressure cleanup thresholds.
        let p = jmodguard::capacity::PRESSURE_BYTES;
        for (bytes, count, due) in [
            (p, None, true),
            (p, Some(1), true),
            (p, Some(0), false),
            (p - 1, None, false),
        ] {
            assert_eq!(
                pressure_cleanup_due(bytes, count),
                due,
                "bytes={bytes}, count={count:?}"
            );
        }
    }
}
