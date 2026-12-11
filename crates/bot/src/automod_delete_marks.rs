//! In-memory marks tying automod REST deletes to later gateway delete logs.

use crate::db::guild_data::MessageSnapshot;
use parking_lot::Mutex;
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

#[cfg(not(test))]
type ScanTrackedMap<K, V> = HashMap<K, V>;
#[cfg(test)]
use scan_tracking::ScanTrackedMap;

#[cfg(test)]
mod scan_tracking {
    use std::cell::Cell;
    use std::collections::HashMap;
    use std::collections::hash_map::{Entry, Iter, Keys, Values};
    use std::hash::Hash;

    // Count iterator creation at the map boundary, including short-circuiting
    // scans. Keep the raw map private so new traversal APIs must opt in here.
    pub(super) struct ScanTrackedMap<K, V> {
        map: HashMap<K, V>,
        scans: Cell<u64>,
    }

    impl<K, V> Default for ScanTrackedMap<K, V> {
        fn default() -> Self {
            Self {
                map: HashMap::new(),
                scans: Cell::new(0),
            }
        }
    }

    impl<K: Eq + Hash, V> ScanTrackedMap<K, V> {
        pub(super) fn len(&self) -> usize {
            self.map.len()
        }

        pub(super) fn contains_key(&self, key: &K) -> bool {
            self.map.contains_key(key)
        }

        pub(super) fn get(&self, key: &K) -> Option<&V> {
            self.map.get(key)
        }

        pub(super) fn get_mut(&mut self, key: &K) -> Option<&mut V> {
            self.map.get_mut(key)
        }

        pub(super) fn insert(&mut self, key: K, value: V) -> Option<V> {
            self.map.insert(key, value)
        }

        pub(super) fn entry(&mut self, key: K) -> Entry<'_, K, V> {
            self.map.entry(key)
        }

        pub(super) fn remove(&mut self, key: &K) -> Option<V> {
            self.map.remove(key)
        }

        pub(super) fn scans(&self) -> u64 {
            self.scans.get()
        }

        pub(super) fn iter(&self) -> Iter<'_, K, V> {
            self.scans.set(self.scans.get() + 1);
            self.map.iter()
        }

        pub(super) fn keys(&self) -> Keys<'_, K, V> {
            self.scans.set(self.scans.get() + 1);
            self.map.keys()
        }

        pub(super) fn values(&self) -> Values<'_, K, V> {
            self.scans.set(self.scans.get() + 1);
            self.map.values()
        }
    }

    impl<'a, K: Eq + Hash, V> IntoIterator for &'a ScanTrackedMap<K, V> {
        type Item = (&'a K, &'a V);
        type IntoIter = Iter<'a, K, V>;

        fn into_iter(self) -> Self::IntoIter {
            self.iter()
        }
    }
}

const AUTOMOD_DELETE_MARK_TTL: Duration = Duration::from_secs(10 * 60);
pub(crate) const MAX_AUTOMOD_DELETE_MARKS: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UnconfirmedMarkRemoval {
    /// Mark removed without a gateway observation to replay.
    Removed,
    /// Gateway suppressed a plain delete while REST was pending; emit `message_delete`.
    ReplayPlainDelete,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum GatewayDeleteOrigin {
    Single,
    Bulk,
}

#[derive(Clone, Copy)]
pub(crate) enum CleanupDeleteClaim {
    Rest(PreparedAutomodDelete),
    Gateway(GatewayDeleteOrigin),
    Observed(PreparedAutomodDelete),
    AlreadyGone(PreparedAutomodDelete),
}

impl CleanupDeleteClaim {
    pub(crate) fn prepared(self) -> Option<PreparedAutomodDelete> {
        match self {
            Self::Rest(prepared) | Self::Observed(prepared) | Self::AlreadyGone(prepared) => {
                Some(prepared)
            }
            Self::Gateway(_) => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GatewayDeleteObservation {
    Automod {
        rule_id: String,
        rule_name: String,
        reason: String,
    },
    /// Gateway arrived before REST confirmation; suppress interim plain logging.
    PendingAutomod,
    Plain,
    /// This delete was already reported, or a bulk transcript still owns it.
    Suppressed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AutomodSettlement {
    pub rule_id: String,
    pub rule_name: String,
    pub reason: String,
    pub retained: Option<MessageSnapshot>,
    /// No individual channel is required. If `automod_delete` and
    /// `message_delete` are both absent at send time and `message_bulk_delete`
    /// remains, send one bulk report. Delivered and ambiguous bulk sends do
    /// not use this path.
    pub fallback_to_bulk: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UnconfirmedRemoval {
    pub action: UnconfirmedMarkRemoval,
    pub retained: Option<MessageSnapshot>,
    /// Automod settlement for a younger confirmed sibling deferred until this removal.
    pub released_settlement: Option<AutomodSettlement>,
    /// The bulk transcript that included this delete was delivered.
    pub covered_by_bulk: bool,
    /// This delete is in a bulk transcript whose delivery has not settled.
    pub bulk_inflight: bool,
}

pub(crate) struct DeferredBulkReplay {
    pub message: u64,
    pub retained: Option<MessageSnapshot>,
    /// REST succeeded while the bulk send was still in flight. Emit this instead
    /// of a plain replay when that send fails.
    pub automod: Option<AutomodSettlement>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BulkHold {
    /// The transcript was delivered or its send was ambiguous.
    Retained,
    /// The transcript send has not finished.
    Inflight,
}

/// Where bulk placement assigned a pending automod delete.
/// Later config reloads must not move that assignment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReportOwner {
    /// The id stayed in the bulk transcript.
    BulkTranscript,
    /// The id was peeled because an individual route existed.
    Individual,
}

/// How [`AutomodDeleteMarkAccess::prepare_delete`] recorded one REST attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DeleteDisposition {
    /// A live mark holds the rule until REST settles.
    Stored,
    /// The live-mark cap rejected this attempt and a bounded suppression row
    /// remembers it so the gateway path cannot relabel the delete.
    Unmarked,
    /// The cap rejected another attempt for a message that already has a mark.
    /// That mark still owns correlation.
    Shadowed,
    /// Both the mark cache and the suppression map were full. The delete still
    /// runs, and the gateway owns the only report without automod attribution.
    Untracked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PreparedAutomodDelete {
    pub attempt: AutomodDeleteAttempt,
    pub disposition: DeleteDisposition,
}

/// What a failed REST delete should do with a pending id that stayed in a bulk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BulkPlainReplay {
    /// The transcript that kept this delete was delivered, or its delivery is ambiguous.
    Covered,
    /// Delivery has not settled; emit only if it fails.
    Deferred,
    /// No delivered or in-flight bulk covers this delete.
    Emit,
}

/// Result of one bulk-transcript attempt.
/// Ambiguous means Discord may already have the body, so a deferred replay stays unsent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BulkDeliveryOutcome {
    Delivered,
    Failed,
    Ambiguous,
}

/// Per-REST-delete attempt identity for one message target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct AutomodDeleteAttempt(pub(crate) u64);

type MarkKey = (u64, u64, u64, u64);
type MessageTarget = (u64, u64, u64);

#[derive(Clone, Copy, Default)]
enum RestConfirmation {
    #[default]
    Pending,
    Confirmed,
}

impl RestConfirmation {
    fn is_confirmed(self) -> bool {
        matches!(self, Self::Confirmed)
    }
}

#[derive(Clone, Copy, Default)]
enum GatewayReceipt {
    #[default]
    Unseen,
    Observed,
}

impl GatewayReceipt {
    fn is_observed(self) -> bool {
        matches!(self, Self::Observed)
    }
}

#[derive(Clone, Copy, Default)]
enum ReportProgress {
    #[default]
    Pending,
    Settled,
}

impl ReportProgress {
    fn is_settled(self) -> bool {
        matches!(self, Self::Settled)
    }
}

#[derive(Clone)]
struct AutomodDeleteMark {
    rule_id: String,
    rule_name: String,
    reason: String,
    confirmation: RestConfirmation,
    expires: Instant,
    retained: Option<MessageSnapshot>,
}

#[derive(Clone, Default)]
struct MessageGatewayState {
    receipt: GatewayReceipt,
    retained: Option<MessageSnapshot>,
    /// Gateway delete already produced or reserved a report class for this message.
    report: ReportProgress,
    /// First bulk-placement decision for this message. Not replaced by a reload.
    report_owner: Option<ReportOwner>,
    bulk_observed: bool,
}

/// Delivery and REST settlement are independent: ambiguous delivery keeps
/// suppressing replay until every REST attempt settles and its window expires.
#[derive(Clone, Copy, PartialEq, Eq)]
enum BulkSendState {
    InFlight,
    Delivered,
    Ambiguous,
}

impl BulkSendState {
    fn retains_report(self) -> bool {
        matches!(self, Self::Delivered | Self::Ambiguous)
    }
}

enum DeferredPlainReport {
    None,
    Requested,
}

struct BulkLogState {
    delivery: BulkSendState,
    plain: DeferredPlainReport,
    deferred_retained: Option<MessageSnapshot>,
    /// Success report held back while this transcript send is still in flight.
    deferred_automod: Option<AutomodSettlement>,
    started: Instant,
    terminal_at: Option<Instant>,
}

impl BulkLogState {
    fn sending(now: Instant) -> Self {
        Self {
            delivery: BulkSendState::InFlight,
            plain: DeferredPlainReport::None,
            deferred_retained: None,
            deferred_automod: None,
            started: now,
            terminal_at: None,
        }
    }

    fn begin(&mut self, now: Instant) -> bool {
        if self.delivery.retains_report() {
            return false;
        }
        self.started = now;
        true
    }

    fn retain(&mut self, outcome: BulkSendState) {
        self.delivery = outcome;
        self.plain = DeferredPlainReport::None;
        self.deferred_retained = None;
        self.deferred_automod = None;
    }
}

/// Outstanding attempt ids remembered on one overflow row. Further overlapping
/// deletes share that row and only increment `extra`, so one message cannot
/// grow the overflow map.
const MAX_OVERFLOW_ATTEMPTS: usize = 64;

/// One automod delete that could not take a live mark. Keyed by message, not
/// walked at prune time: expiry only pops the due prefix of `unmarked_expiry`.
/// Every overlapping attempt for that message shares this row.
struct UnmarkedDelete {
    attempts: Vec<u64>,
    /// Attempts that arrived after `attempts` was full. They share this row
    /// without another id slot.
    extra: u32,
    rule_id: String,
    rule_name: String,
    reason: String,
    expires: Instant,
    receipt: GatewayReceipt,
    report: ReportProgress,
    /// REST already succeeded and no individual route existed yet. The next
    /// gateway observation classifies as `automod_delete` instead of a plain delete.
    confirmation: RestConfirmation,
}

impl UnmarkedDelete {
    fn note_attempt(&mut self, attempt: u64) {
        if self.attempts.contains(&attempt) {
            return;
        }
        if self.attempts.len() < MAX_OVERFLOW_ATTEMPTS {
            self.attempts.push(attempt);
        } else {
            self.extra = self.extra.saturating_add(1);
        }
    }

    fn owns_attempt(&self, attempt: u64) -> bool {
        self.attempts.contains(&attempt) || self.extra > 0
    }

    /// Drop one outstanding attempt. An id that was stored is removed first.
    /// A full-row extra only counts down when the id was not stored.
    fn claim_attempt(&mut self, attempt: u64) -> bool {
        if let Some(index) = self.attempts.iter().position(|id| *id == attempt) {
            self.attempts.swap_remove(index);
            true
        } else if self.extra > 0 {
            self.extra -= 1;
            true
        } else {
            false
        }
    }

    fn pending(&self) -> bool {
        !self.attempts.is_empty() || self.extra > 0
    }
}

#[derive(Default)]
pub(crate) struct AutomodDeleteMarks {
    next_attempt: u64,
    order: VecDeque<MarkKey>,
    entries: ScanTrackedMap<MarkKey, AutomodDeleteMark>,
    by_message: HashMap<MessageTarget, Vec<MarkKey>>,
    gateway: HashMap<MessageTarget, MessageGatewayState>,
    // Incidents own later echoes while pending and for a bounded time after delivery.
    cleanup_receipts: HashSet<MessageTarget>,
    cleanup_expiry: VecDeque<(Instant, MessageTarget)>,
    /// Pending ids kept in a bulk transcript, keyed until delivery settles.
    bulk_logs: ScanTrackedMap<MessageTarget, BulkLogState>,
    /// Deadlines for delivered rows and for ambiguous rows whose REST attempts
    /// have settled, earliest at the front. In-flight, deferred, and unsettled
    /// ambiguous rows are not indexed. Prune only pops entries that are already due.
    bulk_expiry: VecDeque<(Instant, MessageTarget)>,
    /// Cap misses that still need an `automod_delete` report. Own cap, own
    /// expiry index. Not scanned when the live mark map is full.
    unmarked: HashMap<MessageTarget, UnmarkedDelete>,
    unmarked_expiry: VecDeque<(Instant, MessageTarget)>,
    unmarked_overflow_warned: bool,
    mark_expiry_heap: BinaryHeap<Reverse<(Instant, MarkKey)>>,
    gateway_retained_expiry_heap: BinaryHeap<Reverse<(i64, MessageTarget)>>,
    #[cfg(test)]
    bulk_expiry_pops: u64,
    /// Front peeks inside `expire_bulk_logs`, including the peek that stops
    /// because the next deadline is still in the future.
    #[cfg(test)]
    bulk_expiry_visits: u64,
    // Heap peeks during prune, including the first deadline that is not due.
    #[cfg(test)]
    mark_expiry_visits: u64,
    wall_clock: WallClock,
}

fn snapshot_still_valid(row: &MessageSnapshot, now_ms: i64) -> bool {
    row.expires_at_ms > now_ms
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// Drop retained snapshot text when the fixed expiry has passed at settlement time.
pub(crate) fn settlement_retained(row: Option<MessageSnapshot>) -> Option<MessageSnapshot> {
    settlement_retained_at(row, now_ms())
}

pub(crate) fn settlement_retained_at(
    row: Option<MessageSnapshot>,
    wall: i64,
) -> Option<MessageSnapshot> {
    row.filter(|snapshot| snapshot_still_valid(snapshot, wall))
}

#[derive(Default)]
struct WallClock {
    #[cfg(test)]
    fixed_ms: Option<i64>,
}

impl WallClock {
    fn now_ms(&self) -> i64 {
        #[cfg(test)]
        if let Some(wall) = self.fixed_ms {
            return wall;
        }
        now_ms()
    }
}

#[derive(Clone, Copy, Default)]
pub(crate) struct AutomodDeleteRoutes {
    pub(crate) individual: bool,
    pub(crate) bulk: bool,
}

impl AutomodDeleteMarks {
    fn mark_key(guild: u64, channel: u64, message: u64, attempt: AutomodDeleteAttempt) -> MarkKey {
        (guild, channel, message, attempt.0)
    }

    fn message_target(guild: u64, channel: u64, message: u64) -> MessageTarget {
        (guild, channel, message)
    }

    fn mark_keys_for_message(&self, guild: u64, channel: u64, message: u64) -> Vec<MarkKey> {
        self.by_message
            .get(&Self::message_target(guild, channel, message))
            .cloned()
            .unwrap_or_default()
    }

    fn push_mark_expiry(&mut self, key: MarkKey, expires: Instant) {
        self.mark_expiry_heap.push(Reverse((expires, key)));
        self.compact_heaps_if_needed();
    }

    fn compact_mark_expiry_heap(&mut self) {
        let mut fresh = BinaryHeap::new();
        for (key, entry) in &self.entries {
            fresh.push(Reverse((entry.expires, *key)));
        }
        self.mark_expiry_heap = fresh;
    }

    fn compact_gateway_retained_expiry_heap(&mut self) {
        let mut fresh = BinaryHeap::new();
        for (target, state) in &self.gateway {
            if let Some(row) = &state.retained {
                fresh.push(Reverse((row.expires_at_ms, *target)));
            }
        }
        self.gateway_retained_expiry_heap = fresh;
    }

    fn compact_heaps_if_needed(&mut self) {
        let entry_bound = self.entries.len().saturating_mul(2).max(1);
        if self.mark_expiry_heap.len() > entry_bound {
            self.compact_mark_expiry_heap();
        }
        let gateway_bound = self.gateway.len().saturating_mul(2).max(1);
        if self.gateway_retained_expiry_heap.len() > gateway_bound {
            self.compact_gateway_retained_expiry_heap();
        }
    }

    fn store_gateway_retained(&mut self, target: MessageTarget, row: MessageSnapshot, wall: i64) {
        if !snapshot_still_valid(&row, wall) {
            return;
        }
        let expires_at_ms = row.expires_at_ms;
        if let Some(state) = self.gateway.get_mut(&target) {
            state.retained = Some(row);
        }
        self.gateway_retained_expiry_heap
            .push(Reverse((expires_at_ms, target)));
        self.compact_heaps_if_needed();
    }

    fn settlement_retained_for(
        &self,
        gateway: &MessageGatewayState,
        entry_retained: Option<MessageSnapshot>,
    ) -> Option<MessageSnapshot> {
        settlement_retained_at(
            gateway.retained.clone().or(entry_retained),
            self.wall_clock.now_ms(),
        )
    }

    fn compact_order_if_needed(&mut self) {
        if self.order.len() <= self.entries.len().saturating_mul(2).max(1) {
            return;
        }
        let live: VecDeque<MarkKey> = self
            .order
            .iter()
            .copied()
            .filter(|key| self.entries.contains_key(key))
            .collect();
        self.order = live;
    }

    fn remove_key(&mut self, key: MarkKey, now: Instant) {
        self.entries.remove(&key);
        self.compact_order_if_needed();
        let target = Self::message_target(key.0, key.1, key.2);
        if let Some(keys) = self.by_message.get_mut(&target) {
            keys.retain(|candidate| *candidate != key);
            if keys.is_empty() {
                self.by_message.remove(&target);
                self.gateway.remove(&target);
            }
        }
        self.compact_heaps_if_needed();
        self.note_ambiguous_settled(target, now);
    }

    fn finalize_automod_settlement(
        &mut self,
        target: MessageTarget,
        key: MarkKey,
        gateway: &MessageGatewayState,
        now: Instant,
    ) -> AutomodSettlement {
        let entry = self.entries.get(&key).expect("settling mark");
        let rule_id = entry.rule_id.clone();
        let rule_name = entry.rule_name.clone();
        let reason = entry.reason.clone();
        let retained = self.settlement_retained_for(gateway, entry.retained.clone());
        let fallback_to_bulk = self
            .gateway
            .get(&target)
            .and_then(|state| state.report_owner)
            == Some(ReportOwner::Individual);
        self.remove_key(key, now);
        if let Some(state) = self.gateway.get_mut(&target) {
            state.report = ReportProgress::Settled;
        }
        AutomodSettlement {
            rule_id,
            rule_name,
            reason,
            retained,
            fallback_to_bulk,
        }
    }

    fn bulk_hold(&self, target: MessageTarget) -> Option<BulkHold> {
        if self
            .gateway
            .get(&target)
            .and_then(|state| state.report_owner)
            != Some(ReportOwner::BulkTranscript)
        {
            return None;
        }
        let state = self.bulk_logs.get(&target)?;
        if state.delivery.retains_report() {
            Some(BulkHold::Retained)
        } else if state.delivery == BulkSendState::InFlight {
            Some(BulkHold::Inflight)
        } else {
            None
        }
    }

    /// The bulk transcript already owns this delete. Consume the mark so the
    /// caller does not emit a second success report. An in-flight send keeps
    /// the settlement and releases it only if that send fails.
    fn consume_if_bulk_owns(
        &mut self,
        target: MessageTarget,
        key: MarkKey,
        gateway: &MessageGatewayState,
        now: Instant,
    ) -> bool {
        let Some(hold) = self.bulk_hold(target) else {
            return false;
        };
        let settlement = self.finalize_automod_settlement(target, key, gateway, now);
        if matches!(hold, BulkHold::Inflight)
            && let Some(state) = self.bulk_logs.get_mut(&target)
        {
            // The in-flight send has not reached Discord yet. A later definite
            // failure must still have a destination when the guild only
            // configured message_bulk_delete. Delivered and ambiguous finishes
            // clear this settlement instead of sending it.
            state.deferred_automod = Some(AutomodSettlement {
                fallback_to_bulk: true,
                ..settlement
            });
        }
        true
    }

    fn note_report_owner(&mut self, guild: u64, channel: u64, message: u64, owner: ReportOwner) {
        let state = self
            .gateway
            .entry(Self::message_target(guild, channel, message))
            .or_default();
        if state.report_owner.is_none() {
            state.report_owner = Some(owner);
        }
    }

    fn remember_unmarked(
        &mut self,
        target: MessageTarget,
        attempt: u64,
        rule_id: &str,
        rule_name: &str,
        reason: &str,
        now: Instant,
    ) {
        self.expire_unmarked(now);
        if let Some(row) = self.unmarked.get_mut(&target) {
            // The first overflow row owns the report. Later attempts share it
            // until one of them is confirmed, which replaces this identity.
            row.note_attempt(attempt);
            return;
        }
        if self.unmarked.len() >= MAX_AUTOMOD_DELETE_MARKS {
            if !self.unmarked_overflow_warned {
                self.unmarked_overflow_warned = true;
                tracing::warn!(
                    cap = MAX_AUTOMOD_DELETE_MARKS,
                    "automod delete marks and overflow suppression are full; the delete still runs, and only the gateway reports it without automod attribution"
                );
            }
            return;
        }
        let expires = now + AUTOMOD_DELETE_MARK_TTL;
        self.unmarked.insert(
            target,
            UnmarkedDelete {
                attempts: vec![attempt],
                extra: 0,
                rule_id: rule_id.to_owned(),
                rule_name: rule_name.to_owned(),
                reason: reason.to_owned(),
                expires,
                receipt: GatewayReceipt::Unseen,
                report: ReportProgress::Pending,
                confirmation: RestConfirmation::Pending,
            },
        );
        if self
            .unmarked_expiry
            .back()
            .is_none_or(|(at, _)| *at <= expires)
        {
            self.unmarked_expiry.push_back((expires, target));
        } else {
            let index = self
                .unmarked_expiry
                .partition_point(|(at, _)| *at <= expires);
            self.unmarked_expiry.insert(index, (expires, target));
        }
        self.compact_unmarked_expiry_if_needed();
    }

    fn expire_unmarked(&mut self, now: Instant) {
        while let Some((deadline, target)) = self.unmarked_expiry.front().copied() {
            if deadline > now {
                break;
            }
            self.unmarked_expiry.pop_front();
            let Some(row) = self.unmarked.get(&target) else {
                continue;
            };
            if row.expires > now {
                continue;
            }
            self.unmarked.remove(&target);
            self.reclaim_overflow_gateway(target);
        }
        if self.unmarked.len() < MAX_AUTOMOD_DELETE_MARKS {
            self.unmarked_overflow_warned = false;
        }
    }

    /// Drop the expiry cell for a failed overflow row.
    ///
    /// A matching end cell unlinks in place. Anything left above the live-row
    /// bound is rebuilt from the rows that still exist, so failed attempts
    /// cannot grow this index until the ten-minute deadline. The bound is the
    /// 4096-row budget, and compaction does not walk the map on every removal.
    fn reclaim_unmarked_expiry(&mut self, target: MessageTarget, expires: Instant) {
        if self
            .unmarked_expiry
            .front()
            .is_some_and(|(at, key)| *key == target && *at == expires)
        {
            self.unmarked_expiry.pop_front();
        } else if self
            .unmarked_expiry
            .back()
            .is_some_and(|(at, key)| *key == target && *at == expires)
        {
            self.unmarked_expiry.pop_back();
        }
        self.compact_unmarked_expiry_if_needed();
    }

    fn compact_unmarked_expiry_if_needed(&mut self) {
        let bound = self
            .unmarked
            .len()
            .saturating_mul(2)
            .clamp(1, MAX_AUTOMOD_DELETE_MARKS);
        if self.unmarked_expiry.len() <= bound {
            return;
        }
        let mut fresh: Vec<(Instant, MessageTarget)> = self
            .unmarked
            .iter()
            .map(|(target, row)| (row.expires, *target))
            .collect();
        fresh.sort_unstable_by_key(|(at, target)| (*at, *target));
        self.unmarked_expiry = VecDeque::from(fresh);
    }

    fn bulk_row_owns(&self, target: MessageTarget) -> bool {
        self.bulk_logs.contains_key(&target)
    }

    fn observe_unmarked(
        &mut self,
        target: MessageTarget,
        retained: Option<MessageSnapshot>,
    ) -> Option<GatewayDeleteObservation> {
        let row = self.unmarked.get(&target)?;
        if row.report.is_settled() {
            return Some(GatewayDeleteObservation::Suppressed);
        }
        if row.confirmation.is_confirmed() {
            let rule_id = row.rule_id.clone();
            let rule_name = row.rule_name.clone();
            let reason = row.reason.clone();
            if let Some(row) = self.unmarked.get_mut(&target) {
                row.report = ReportProgress::Settled;
            }
            if let Some(state) = self.gateway.get_mut(&target) {
                state.report = ReportProgress::Settled;
            }
            return Some(GatewayDeleteObservation::Automod {
                rule_id,
                rule_name,
                reason,
            });
        }
        if let Some(row) = self.unmarked.get_mut(&target) {
            row.receipt = GatewayReceipt::Observed;
        }
        let gateway = self.gateway.entry(target).or_default();
        if !gateway.receipt.is_observed() {
            gateway.receipt = GatewayReceipt::Observed;
        }
        if let Some(row) = retained {
            self.store_gateway_retained(target, row, self.wall_clock.now_ms());
        }
        Some(GatewayDeleteObservation::PendingAutomod)
    }

    fn settle_unmarked(
        &mut self,
        attempt: AutomodDeleteAttempt,
        routes: AutomodDeleteRoutes,
        ctx: crate::logging::AutomodDeleteContext<'_>,
        now: Instant,
    ) -> Option<AutomodSettlement> {
        let crate::logging::AutomodDeleteContext {
            guild_id: guild,
            channel,
            message,
            rule_id,
            rule_name,
            reason,
        } = ctx;
        let AutomodDeleteRoutes {
            individual: individual_route,
            bulk: bulk_route,
        } = routes;
        self.prune(now);
        let target = Self::message_target(guild, channel, message);
        let row = self.unmarked.get(&target)?;
        if !row.owns_attempt(attempt.0) {
            return None;
        }
        if row.report.is_settled() {
            if let Some(row) = self.unmarked.get_mut(&target) {
                row.claim_attempt(attempt.0);
            }
            return None;
        }
        if let Some(row) = self.unmarked.get_mut(&target) {
            row.rule_id = rule_id.to_owned();
            row.rule_name = rule_name.to_owned();
            row.reason = reason.to_owned();
        }
        let rule_id = rule_id.to_owned();
        let rule_name = rule_name.to_owned();
        let reason = reason.to_owned();
        let retained = self.gateway.get(&target).and_then(|state| {
            settlement_retained_at(state.retained.clone(), self.wall_clock.now_ms())
        });
        let owner = self
            .gateway
            .get(&target)
            .and_then(|state| state.report_owner);
        let hold = self.bulk_hold(target);
        let settlement = AutomodSettlement {
            rule_id,
            rule_name,
            reason,
            retained,
            fallback_to_bulk: bulk_route
                && !matches!(hold, Some(BulkHold::Retained | BulkHold::Inflight)),
        };
        match hold {
            Some(BulkHold::Retained) => {
                self.mark_unmarked_emitted(target, attempt.0);
                None
            }
            Some(BulkHold::Inflight) => {
                if let Some(state) = self.bulk_logs.get_mut(&target) {
                    state.deferred_automod = Some(AutomodSettlement {
                        fallback_to_bulk: true,
                        ..settlement
                    });
                }
                self.mark_unmarked_emitted(target, attempt.0);
                None
            }
            None => match owner {
                Some(ReportOwner::BulkTranscript) => {
                    self.mark_unmarked_emitted(target, attempt.0);
                    if individual_route || bulk_route {
                        Some(settlement)
                    } else {
                        None
                    }
                }
                Some(ReportOwner::Individual) | None => {
                    if individual_route || (owner == Some(ReportOwner::Individual) && bulk_route) {
                        self.mark_unmarked_emitted(target, attempt.0);
                        Some(settlement)
                    } else if owner.is_none() {
                        if let Some(row) = self.unmarked.get_mut(&target) {
                            row.confirmation = RestConfirmation::Confirmed;
                            row.claim_attempt(attempt.0);
                        }
                        None
                    } else {
                        self.mark_unmarked_emitted(target, attempt.0);
                        None
                    }
                }
            },
        }
    }

    fn mark_unmarked_emitted(&mut self, target: MessageTarget, attempt: u64) {
        if let Some(row) = self.unmarked.get_mut(&target) {
            row.report = ReportProgress::Settled;
            row.claim_attempt(attempt);
        }
        if let Some(state) = self.gateway.get_mut(&target) {
            state.report = ReportProgress::Settled;
        }
    }

    /// Drop Gateway state that existed only to correlate an overflow delete,
    /// once that row and any bulk owner are gone. A live mark still needs it.
    fn reclaim_overflow_gateway(&mut self, target: MessageTarget) {
        if self.live_marks(target)
            || self.unmarked.contains_key(&target)
            || self.bulk_logs.contains_key(&target)
        {
            return;
        }
        self.gateway.remove(&target);
    }

    fn remove_unmarked(
        &mut self,
        target: MessageTarget,
        attempt: AutomodDeleteAttempt,
    ) -> Option<UnconfirmedRemoval> {
        let row = self.unmarked.get(&target)?;
        if !row.owns_attempt(attempt.0) {
            return None;
        }
        if row.report.is_settled() || row.confirmation.is_confirmed() {
            if let Some(row) = self.unmarked.get_mut(&target) {
                row.claim_attempt(attempt.0);
            }
            return Some(UnconfirmedRemoval {
                action: UnconfirmedMarkRemoval::Removed,
                retained: None,
                released_settlement: None,
                covered_by_bulk: false,
                bulk_inflight: false,
            });
        }
        let observed = row.receipt.is_observed();
        let retained = self.gateway.get(&target).and_then(|state| {
            settlement_retained_at(state.retained.clone(), self.wall_clock.now_ms())
        });
        let still_pending = self.unmarked.get_mut(&target).is_some_and(|row| {
            row.claim_attempt(attempt.0);
            row.pending()
        });
        if still_pending {
            return Some(UnconfirmedRemoval {
                action: UnconfirmedMarkRemoval::Removed,
                retained: None,
                released_settlement: None,
                covered_by_bulk: false,
                bulk_inflight: false,
            });
        }
        let expires = self.unmarked.get(&target).map(|row| row.expires);
        self.unmarked.remove(&target);
        if let Some(expires) = expires {
            self.reclaim_unmarked_expiry(target, expires);
        }
        if !observed {
            self.reclaim_overflow_gateway(target);
            return Some(UnconfirmedRemoval {
                action: UnconfirmedMarkRemoval::Removed,
                retained: None,
                released_settlement: None,
                covered_by_bulk: false,
                bulk_inflight: false,
            });
        }
        let (covered_by_bulk, bulk_inflight) = self.bulk_coverage(target);
        if covered_by_bulk {
            self.reclaim_overflow_gateway(target);
            return Some(UnconfirmedRemoval {
                action: UnconfirmedMarkRemoval::Removed,
                retained,
                released_settlement: None,
                covered_by_bulk: true,
                bulk_inflight,
            });
        }
        if let Some(state) = self.gateway.get_mut(&target) {
            state.report = ReportProgress::Settled;
        }
        self.reclaim_overflow_gateway(target);
        Some(UnconfirmedRemoval {
            action: UnconfirmedMarkRemoval::ReplayPlainDelete,
            retained,
            released_settlement: None,
            covered_by_bulk: false,
            bulk_inflight,
        })
    }

    fn take_unmarked_uncertain(
        &mut self,
        target: MessageTarget,
        attempt: AutomodDeleteAttempt,
    ) -> Option<AutomodSettlement> {
        let row = self.unmarked.get(&target)?;
        if !row.owns_attempt(attempt.0) {
            return None;
        }
        // Gateway observation is not a confirmed delete. `remove_unconfirmed`
        // keeps a successful sibling's row and replays a plain delete otherwise.
        None
    }

    fn try_release_deferred_settlement(
        &mut self,
        target: MessageTarget,
        now: Instant,
    ) -> Option<AutomodSettlement> {
        let gateway = self.gateway.get(&target)?.clone();
        if !gateway.receipt.is_observed() || gateway.report.is_settled() {
            return None;
        }
        let keys = self.by_message.get(&target)?.clone();
        for key in keys {
            if !self
                .entries
                .get(&key)
                .is_some_and(|entry| entry.confirmation.is_confirmed())
            {
                continue;
            }
            if self.has_older_unconfirmed(target, key) {
                continue;
            }
            if self.consume_if_bulk_owns(target, key, &gateway, now) {
                return None;
            }
            return Some(self.finalize_automod_settlement(target, key, &gateway, now));
        }
        None
    }

    fn has_older_unconfirmed(&self, target: MessageTarget, key: MarkKey) -> bool {
        let attempt_id = key.3;
        self.by_message.get(&target).is_some_and(|keys| {
            keys.iter().any(|candidate| {
                candidate.3 < attempt_id
                    && self
                        .entries
                        .get(candidate)
                        .is_some_and(|entry| !entry.confirmation.is_confirmed())
            })
        })
    }

    fn clear_expired_retained(&mut self, wall: i64) {
        while let Some(Reverse((heap_expires, target))) =
            self.gateway_retained_expiry_heap.peek().copied()
        {
            if heap_expires > wall {
                break;
            }
            self.gateway_retained_expiry_heap.pop();
            let Some(state) = self.gateway.get_mut(&target) else {
                continue;
            };
            if state
                .retained
                .as_ref()
                .is_some_and(|row| row.expires_at_ms <= wall)
            {
                state.retained = None;
            }
        }
    }

    fn prune(&mut self, now: Instant) {
        while self
            .cleanup_expiry
            .front()
            .is_some_and(|(expires, _)| *expires <= now)
        {
            if let Some((_, target)) = self.cleanup_expiry.pop_front() {
                self.cleanup_receipts.remove(&target);
            }
        }
        self.expire_bulk_logs(now);
        self.expire_unmarked(now);
        self.clear_expired_retained(self.wall_clock.now_ms());
        while let Some(Reverse((heap_expires, key))) = self.mark_expiry_heap.peek().copied() {
            #[cfg(test)]
            {
                self.mark_expiry_visits = self.mark_expiry_visits.saturating_add(1);
            }
            if heap_expires > now {
                break;
            }
            self.mark_expiry_heap.pop();
            let target = Self::message_target(key.0, key.1, key.2);
            let gateway = self.gateway.get(&target).cloned().unwrap_or_default();
            let action = self.entries.get(&key).map(|entry| {
                if entry.expires > now {
                    return None;
                }
                if gateway.receipt.is_observed()
                    && !gateway.report.is_settled()
                    && !entry.confirmation.is_confirmed()
                {
                    Some(true)
                } else {
                    Some(false)
                }
            });
            match action {
                None => {}
                Some(None) => {}
                Some(Some(true)) => {
                    let new_expires = now + AUTOMOD_DELETE_MARK_TTL;
                    if let Some(entry) = self.entries.get_mut(&key) {
                        entry.expires = new_expires;
                    }
                    self.push_mark_expiry(key, new_expires);
                }
                Some(Some(false)) => self.remove_key(key, now),
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn insert(
        &mut self,
        guild: u64,
        channel: u64,
        message: u64,
        rule_id: &str,
        rule_name: &str,
        now: Instant,
    ) -> AutomodDeleteAttempt {
        self.insert_attempt(
            crate::logging::AutomodDeleteContext {
                guild_id: guild,
                channel,
                message,
                rule_id,
                rule_name,
                reason: "",
            },
            now,
        )
    }

    pub(crate) fn insert_attempt(
        &mut self,
        ctx: crate::logging::AutomodDeleteContext<'_>,
        now: Instant,
    ) -> AutomodDeleteAttempt {
        let crate::logging::AutomodDeleteContext {
            guild_id: guild,
            channel,
            message,
            rule_id,
            rule_name,
            reason,
        } = ctx;
        self.prune(now);
        let attempt = AutomodDeleteAttempt(self.next_attempt);
        self.next_attempt += 1;
        let key = Self::mark_key(guild, channel, message, attempt);
        let target = Self::message_target(guild, channel, message);
        // Prune already removed every expired mark that capacity eviction could
        // take, and renewed protected pending marks. A full cache means reject.
        // The delete still runs. A suppression row keeps the gateway path from
        // relabeling it as a plain message_delete when this message has no mark.
        if self.entries.len() >= MAX_AUTOMOD_DELETE_MARKS && !self.entries.contains_key(&key) {
            if !self.live_marks(target) {
                self.remember_unmarked(target, attempt.0, rule_id, rule_name, reason, now);
            }
            return attempt;
        }
        // The overflow row already owns this message, including a successful
        // delete's emitted state. A newly freed live slot must not replace it.
        if self.unmarked.contains_key(&target) {
            self.remember_unmarked(target, attempt.0, rule_id, rule_name, reason, now);
            return attempt;
        }
        let expires = now + AUTOMOD_DELETE_MARK_TTL;
        // Insert before indexing expiry. Compaction rebuilds the heap from
        // `entries`, so a push beforehand drops this mark's deadline.
        self.entries.insert(
            key,
            AutomodDeleteMark {
                rule_id: rule_id.to_owned(),
                rule_name: rule_name.to_owned(),
                reason: reason.to_owned(),
                confirmation: RestConfirmation::Pending,
                expires,
                retained: None,
            },
        );
        self.order.push_back(key);
        self.by_message
            .entry(Self::message_target(guild, channel, message))
            .or_default()
            .push(key);
        self.push_mark_expiry(key, expires);
        if let Some(state) = self.bulk_logs.get_mut(&target) {
            // A new attempt can still fail and needs the ambiguous row.
            if state.delivery == BulkSendState::Ambiguous {
                state.terminal_at = None;
            }
        }
        attempt
    }

    /// Records a gateway delete and classifies it under one lock so REST
    /// confirmation cannot race between observation and retained snapshot storage.
    pub(crate) fn observe_gateway_delete(
        &mut self,
        guild: u64,
        channel: u64,
        message: u64,
        retained: Option<MessageSnapshot>,
        now: Instant,
    ) -> GatewayDeleteObservation {
        self.prune(now);
        let target = Self::message_target(guild, channel, message);
        if self.cleanup_receipts.contains(&target) {
            return GatewayDeleteObservation::Suppressed;
        }
        let keys = self.mark_keys_for_message(guild, channel, message);
        if keys.is_empty() {
            if let Some(observation) = self.observe_unmarked(target, retained) {
                return observation;
            }
            if self.bulk_row_owns(target)
                || self
                    .gateway
                    .get(&target)
                    .is_some_and(|state| state.report.is_settled())
            {
                return GatewayDeleteObservation::Suppressed;
            }
            return GatewayDeleteObservation::Plain;
        }
        let already_settled = self
            .gateway
            .get(&target)
            .is_some_and(|state| state.report.is_settled());
        if !already_settled {
            for key in &keys {
                let Some(entry) = self.entries.get(key) else {
                    continue;
                };
                if entry.confirmation.is_confirmed() {
                    let rule_id = entry.rule_id.clone();
                    let rule_name = entry.rule_name.clone();
                    let reason = entry.reason.clone();
                    let siblings_remain = self
                        .by_message
                        .get(&target)
                        .is_some_and(|keys| keys.iter().any(|candidate| candidate != key));
                    self.remove_key(*key, now);
                    if siblings_remain {
                        let state = self.gateway.entry(target).or_default();
                        state.receipt = GatewayReceipt::Observed;
                        state.report = ReportProgress::Settled;
                    }
                    return GatewayDeleteObservation::Automod {
                        rule_id,
                        rule_name,
                        reason,
                    };
                }
            }
        }
        let gateway = self.gateway.entry(target).or_default();
        if gateway.report.is_settled() {
            return GatewayDeleteObservation::PendingAutomod;
        }
        if !gateway.receipt.is_observed() {
            gateway.receipt = GatewayReceipt::Observed;
        }
        if let Some(row) = retained {
            self.store_gateway_retained(target, row, self.wall_clock.now_ms());
        }
        GatewayDeleteObservation::PendingAutomod
    }

    /// Marks REST success. When the gateway delete already logged as plain
    /// `message_delete`, returns rule identity so the caller can emit
    /// `automod_delete` after settlement.
    pub(crate) fn confirm(
        &mut self,
        guild: u64,
        channel: u64,
        message: u64,
        attempt: AutomodDeleteAttempt,
        now: Instant,
    ) -> Option<AutomodSettlement> {
        self.prune(now);
        let key = Self::mark_key(guild, channel, message, attempt);
        let target = Self::message_target(guild, channel, message);
        let gateway = self.gateway.get(&target).cloned().unwrap_or_default();
        let defer_settlement = gateway.receipt.is_observed()
            && !gateway.report.is_settled()
            && self.has_older_unconfirmed(target, key);
        let entry = self.entries.get_mut(&key)?;
        entry.confirmation = RestConfirmation::Confirmed;
        if !gateway.receipt.is_observed() || gateway.report.is_settled() || defer_settlement {
            return None;
        }
        if self.consume_if_bulk_owns(target, key, &gateway, now) {
            return None;
        }
        Some(self.finalize_automod_settlement(target, key, &gateway, now))
    }

    pub(crate) fn remove_unconfirmed(
        &mut self,
        guild: u64,
        channel: u64,
        message: u64,
        attempt: AutomodDeleteAttempt,
        now: Instant,
    ) -> UnconfirmedRemoval {
        self.prune(now);
        let key = Self::mark_key(guild, channel, message, attempt);
        let target = Self::message_target(guild, channel, message);
        let Some(entry) = self.entries.get(&key) else {
            if let Some(removal) = self.remove_unmarked(target, attempt) {
                return removal;
            }
            return UnconfirmedRemoval {
                action: UnconfirmedMarkRemoval::Removed,
                retained: None,
                released_settlement: None,
                covered_by_bulk: false,
                bulk_inflight: false,
            };
        };
        if entry.confirmation.is_confirmed() {
            return UnconfirmedRemoval {
                action: UnconfirmedMarkRemoval::Removed,
                retained: None,
                released_settlement: None,
                covered_by_bulk: false,
                bulk_inflight: false,
            };
        }
        let (covered_by_bulk, bulk_inflight) = self.bulk_coverage(target);
        let gateway = self.gateway.get(&target).cloned().unwrap_or_default();
        let retained = self.settlement_retained_for(&gateway, entry.retained.clone());
        let remaining_attempts = self
            .mark_keys_for_message(guild, channel, message)
            .into_iter()
            .filter(|candidate| *candidate != key && self.entries.contains_key(candidate))
            .count();
        self.remove_key(key, now);
        let released_settlement = self.try_release_deferred_settlement(target, now);
        let replay = gateway.receipt.is_observed()
            && !gateway.report.is_settled()
            && remaining_attempts == 0
            && released_settlement.is_none();
        if replay && let Some(state) = self.gateway.get_mut(&target) {
            state.report = ReportProgress::Settled;
        }
        UnconfirmedRemoval {
            action: if replay {
                UnconfirmedMarkRemoval::ReplayPlainDelete
            } else {
                UnconfirmedMarkRemoval::Removed
            },
            retained,
            released_settlement,
            covered_by_bulk,
            bulk_inflight,
        }
    }

    fn bulk_log_deadline(state: &BulkLogState) -> Option<Instant> {
        if state.delivery == BulkSendState::InFlight
            || matches!(state.plain, DeferredPlainReport::Requested)
        {
            return None;
        }
        if state.delivery == BulkSendState::Ambiguous {
            return state
                .terminal_at
                .and_then(|at| at.checked_add(AUTOMOD_DELETE_MARK_TTL));
        }
        state.started.checked_add(AUTOMOD_DELETE_MARK_TTL)
    }

    fn live_marks(&self, target: MessageTarget) -> bool {
        self.by_message
            .get(&target)
            .is_some_and(|keys| keys.iter().any(|key| self.entries.contains_key(key)))
    }

    /// Start the bounded suppression window once an ambiguous row can no longer
    /// be needed by an in-flight send or an unsettled REST attempt.
    fn note_ambiguous_settled(&mut self, target: MessageTarget, now: Instant) {
        if self.live_marks(target) {
            return;
        }
        let ready = self.bulk_logs.get(&target).is_some_and(|state| {
            state.delivery == BulkSendState::Ambiguous
                && matches!(state.plain, DeferredPlainReport::None)
                && state.terminal_at.is_none()
        });
        if !ready {
            return;
        }
        if let Some(state) = self.bulk_logs.get_mut(&target) {
            state.terminal_at = Some(now);
        }
        self.schedule_bulk_expiry(target);
    }

    fn schedule_bulk_expiry(&mut self, target: MessageTarget) {
        let Some(deadline) = self
            .bulk_logs
            .get(&target)
            .and_then(Self::bulk_log_deadline)
        else {
            return;
        };
        if self
            .bulk_expiry
            .back()
            .is_none_or(|(at, _)| *at <= deadline)
        {
            self.bulk_expiry.push_back((deadline, target));
            return;
        }
        let index = self.bulk_expiry.partition_point(|(at, _)| *at <= deadline);
        self.bulk_expiry.insert(index, (deadline, target));
    }

    fn expire_bulk_logs(&mut self, now: Instant) {
        // Pop only the due prefix. Fresh rows and unsettled ambiguous rows sit
        // behind that prefix or are absent from the index.
        while let Some((deadline, target)) = self.bulk_expiry.front().copied() {
            #[cfg(test)]
            {
                self.bulk_expiry_visits = self.bulk_expiry_visits.saturating_add(1);
            }
            if deadline > now {
                break;
            }
            self.bulk_expiry.pop_front();
            #[cfg(test)]
            {
                self.bulk_expiry_pops = self.bulk_expiry_pops.saturating_add(1);
            }
            let Some(state) = self.bulk_logs.get(&target) else {
                continue;
            };
            let Some(current) = Self::bulk_log_deadline(state) else {
                continue;
            };
            if current > now {
                continue;
            }
            self.bulk_logs.remove(&target);
            self.reclaim_overflow_gateway(target);
        }
    }

    fn bulk_coverage(&self, target: MessageTarget) -> (bool, bool) {
        match self.bulk_logs.get(&target) {
            Some(state) => (
                state.delivery.retains_report(),
                state.delivery == BulkSendState::InFlight,
            ),
            None => (false, false),
        }
    }

    /// Mark one pending gateway delete as in a bulk transcript.
    /// Returns false when the gateway state is already gone, covered, ambiguous, or at cap.
    fn reserve_bulk_delivery(
        &mut self,
        guild: u64,
        channel: u64,
        message: u64,
        now: Instant,
    ) -> bool {
        let target = Self::message_target(guild, channel, message);
        let pending = self
            .gateway
            .get(&target)
            .is_some_and(|state| state.receipt.is_observed() && !state.report.is_settled());
        if !pending {
            return false;
        }
        if self.bulk_logs.len() >= MAX_AUTOMOD_DELETE_MARKS && !self.bulk_logs.contains_key(&target)
        {
            return false;
        }
        self.bulk_logs
            .entry(target)
            .or_insert_with(|| BulkLogState::sending(now))
            .begin(now)
    }

    pub(crate) fn begin_bulk_delivery(
        &mut self,
        guild: u64,
        channel: u64,
        ids: &[u64],
        now: Instant,
    ) {
        self.expire_bulk_logs(now);
        for message in ids {
            let _ = self.reserve_bulk_delivery(guild, channel, *message, now);
        }
    }

    pub(crate) fn finish_bulk_delivery(
        &mut self,
        guild: u64,
        channel: u64,
        ids: &[u64],
        outcome: BulkDeliveryOutcome,
        monotonic_now: impl Fn() -> Instant,
    ) -> Vec<DeferredBulkReplay> {
        let mut replay = Vec::new();
        for message in ids {
            let target = Self::message_target(guild, channel, *message);
            match outcome {
                BulkDeliveryOutcome::Delivered => {
                    if let Some(state) = self.bulk_logs.get_mut(&target) {
                        state.retain(BulkSendState::Delivered);
                    }
                    self.schedule_bulk_expiry(target);
                }
                BulkDeliveryOutcome::Ambiguous => {
                    // Keep the entry so a later REST failure cannot emit a second report.
                    // Drop any deferred replay: Discord may already have the transcript.
                    if let Some(state) = self.bulk_logs.get_mut(&target) {
                        if state.delivery == BulkSendState::Delivered {
                            continue;
                        }
                        state.retain(BulkSendState::Ambiguous);
                    }
                    self.note_ambiguous_settled(target, monotonic_now());
                }
                BulkDeliveryOutcome::Failed => {
                    if self
                        .bulk_logs
                        .get(&target)
                        .is_some_and(|state| state.delivery.retains_report())
                    {
                        continue;
                    }
                    let Some(state) = self.bulk_logs.remove(&target) else {
                        continue;
                    };
                    if let Some(automod) = state.deferred_automod {
                        replay.push(DeferredBulkReplay {
                            message: *message,
                            retained: automod.retained.clone(),
                            automod: Some(automod),
                        });
                    } else if matches!(state.plain, DeferredPlainReport::Requested) {
                        replay.push(DeferredBulkReplay {
                            message: *message,
                            retained: settlement_retained_at(
                                state.deferred_retained,
                                self.wall_clock.now_ms(),
                            ),
                            automod: None,
                        });
                    }
                    self.reclaim_overflow_gateway(target);
                }
            }
        }
        replay
    }

    /// Decide under one lock so a delivery settlement cannot land between the
    /// coverage read and storing the fallback.
    pub(crate) fn claim_or_defer_plain_replay(
        &mut self,
        guild: u64,
        channel: u64,
        message: u64,
        retained: Option<MessageSnapshot>,
    ) -> BulkPlainReplay {
        let Some(state) = self
            .bulk_logs
            .get_mut(&Self::message_target(guild, channel, message))
        else {
            return BulkPlainReplay::Emit;
        };
        if state.delivery.retains_report() {
            return BulkPlainReplay::Covered;
        }
        if state.delivery == BulkSendState::InFlight {
            state.plain = DeferredPlainReport::Requested;
            state.deferred_retained = settlement_retained_at(retained, self.wall_clock.now_ms());
            return BulkPlainReplay::Deferred;
        }
        BulkPlainReplay::Emit
    }

    /// REST remained uncertain after a gateway observation.
    /// Returns a settlement only when a confirmed sibling already owns the delete.
    pub(crate) fn take_uncertain_gateway_settlement(
        &mut self,
        guild: u64,
        channel: u64,
        message: u64,
        attempt: AutomodDeleteAttempt,
        now: Instant,
    ) -> Option<AutomodSettlement> {
        self.prune(now);
        let key = Self::mark_key(guild, channel, message, attempt);
        let target = Self::message_target(guild, channel, message);
        let gateway = self.gateway.get(&target).cloned().unwrap_or_default();
        let Some(entry) = self.entries.get(&key) else {
            return self.take_unmarked_uncertain(target, attempt);
        };
        if entry.confirmation.is_confirmed()
            || !gateway.receipt.is_observed()
            || gateway.report.is_settled()
        {
            return None;
        }
        if self.by_message.get(&target).is_some_and(|keys| {
            keys.iter().any(|candidate| {
                *candidate != key
                    && self
                        .entries
                        .get(candidate)
                        .is_some_and(|sibling| sibling.confirmation.is_confirmed())
            })
        }) {
            self.remove_key(key, now);
            return self.try_release_deferred_settlement(target, now);
        }
        // Gateway observation does not prove this attempt deleted the message.
        // The caller removes the mark and replays a plain delete when nothing
        // confirmed, including when an external bulk delete arrived first.
        None
    }

    pub(crate) fn take_stored_retained(
        &mut self,
        guild: u64,
        channel: u64,
        message: u64,
        now: Instant,
    ) -> Option<MessageSnapshot> {
        self.prune(now);
        let clock = &self.wall_clock;
        let target = Self::message_target(guild, channel, message);
        if let Some(row) = self
            .gateway
            .get_mut(&target)
            .and_then(|state| settlement_retained_at(state.retained.take(), clock.now_ms()))
        {
            return Some(row);
        }
        for key in self.mark_keys_for_message(guild, channel, message) {
            if let Some(entry) = self.entries.get_mut(&key)
                && let Some(row) = settlement_retained_at(entry.retained.take(), clock.now_ms())
            {
                return Some(row);
            }
        }
        None
    }

    #[cfg(test)]
    pub(crate) fn mark_expiry_heap_len(&self) -> usize {
        self.mark_expiry_heap.len()
    }

    #[cfg(test)]
    pub(crate) fn gateway_retained_expiry_heap_len(&self) -> usize {
        self.gateway_retained_expiry_heap.len()
    }

    #[cfg(test)]
    fn assert_heaps_bounded(&self) {
        let entry_bound = self.entries.len().saturating_mul(2).max(1);
        assert!(
            self.mark_expiry_heap_len() <= entry_bound,
            "mark expiry heap {} exceeds bound {}",
            self.mark_expiry_heap_len(),
            entry_bound
        );
        let gateway_bound = self.gateway.len().saturating_mul(2).max(1);
        assert!(
            self.gateway_retained_expiry_heap_len() <= gateway_bound,
            "gateway retained heap {} exceeds bound {}",
            self.gateway_retained_expiry_heap_len(),
            gateway_bound
        );
    }

    #[cfg(test)]
    pub(crate) fn retained_count(&self) -> usize {
        let gateway_retained = self
            .gateway
            .values()
            .filter(|state| state.retained.is_some())
            .count();
        let mark_retained = self
            .entries
            .values()
            .filter(|entry| entry.retained.is_some())
            .count();
        gateway_retained + mark_retained
    }

    #[cfg(test)]
    fn assert_indexes_consistent(&self) {
        assert_eq!(
            self.order
                .iter()
                .filter(|key| self.entries.contains_key(key))
                .count(),
            self.entries.len()
        );
        let indexed = self
            .by_message
            .values()
            .map(|keys| keys.len())
            .sum::<usize>();
        assert_eq!(indexed, self.entries.len());
        for (target, keys) in &self.by_message {
            for key in keys {
                assert!(self.entries.contains_key(key));
                assert_eq!(key.0, target.0);
                assert_eq!(key.1, target.1);
                assert_eq!(key.2, target.2);
            }
        }
    }

    /// Consumes a confirmed mark for one gateway delete. Unconfirmed marks are
    /// left in place until REST settles or `remove_unconfirmed` runs.
    #[cfg(test)]
    pub(crate) fn take(
        &mut self,
        guild: u64,
        channel: u64,
        message: u64,
        now: Instant,
    ) -> Option<(String, String)> {
        self.prune(now);
        for key in self.mark_keys_for_message(guild, channel, message) {
            let Some(entry) = self.entries.get(&key) else {
                continue;
            };
            if !entry.confirmation.is_confirmed() {
                continue;
            }
            let rule_id = entry.rule_id.clone();
            let rule_name = entry.rule_name.clone();
            self.remove_key(key, now);
            self.assert_indexes_consistent();
            return Some((rule_id, rule_name));
        }
        None
    }

    #[cfg(test)]
    pub(crate) fn contains(&self, guild: u64, channel: u64, message: u64) -> bool {
        self.mark_keys_for_message(guild, channel, message)
            .iter()
            .any(|key| self.entries.contains_key(key))
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    pub(crate) fn by_message_index_len(&self) -> usize {
        self.by_message.values().map(|keys| keys.len()).sum()
    }
}

pub(crate) struct AutomodDeleteMarkAccess {
    pub(crate) inner: Mutex<AutomodDeleteMarks>,
}

impl AutomodDeleteMarkAccess {
    pub(crate) fn prune_now(&self) {
        self.inner.lock().prune(Instant::now());
    }

    pub(crate) fn observe_gateway_delete(
        &self,
        guild: u64,
        channel: u64,
        message: u64,
        retained: Option<MessageSnapshot>,
    ) -> GatewayDeleteObservation {
        let mut marks = self.inner.lock();
        let observation =
            marks.observe_gateway_delete(guild, channel, message, retained, Instant::now());
        if matches!(observation, GatewayDeleteObservation::PendingAutomod) {
            marks.note_report_owner(guild, channel, message, ReportOwner::Individual);
        }
        observation
    }

    /// Transfer one confirmed REST delete or author-attributed purge echo to an
    /// incident. Any older reconciliation or bulk owner keeps its existing path.
    pub(crate) fn claim_cleanup_delete(
        &self,
        target: MessageTarget,
        claim: CleanupDeleteClaim,
        retained: Option<&MessageSnapshot>,
    ) -> Option<(Option<MessageSnapshot>, Option<GatewayDeleteOrigin>)> {
        let mut marks = self.inner.lock();
        let now = Instant::now();
        marks.prune(now);
        if marks.cleanup_receipts.len() >= MAX_AUTOMOD_DELETE_MARKS
            || marks.cleanup_receipts.contains(&target)
            || marks.bulk_row_owns(target)
            || marks.unmarked.contains_key(&target)
        {
            return None;
        }
        let gateway = marks.gateway.get(&target);
        if gateway.is_some_and(|state| state.report.is_settled()) {
            return None;
        }
        let (guild, channel, message) = target;
        let (snapshot, origin) = match claim {
            CleanupDeleteClaim::Gateway(origin) => {
                if marks.live_marks(target) {
                    // The raw Gateway handler can run before snapshot placement.
                    // Keep the echo's identity for the pending REST attempt to settle.
                    let keys = marks.mark_keys_for_message(guild, channel, message);
                    if keys.iter().all(|key| {
                        marks
                            .entries
                            .get(key)
                            .is_some_and(|entry| !entry.confirmation.is_confirmed())
                    }) {
                        let gateway = marks.gateway.entry(target).or_default();
                        gateway.receipt = GatewayReceipt::Observed;
                        gateway.bulk_observed |= origin == GatewayDeleteOrigin::Bulk;
                        if let Some(row) = retained.cloned() {
                            marks.store_gateway_retained(target, row, now_ms());
                        }
                    }
                    return None;
                }
                (retained.cloned(), Some(origin))
            }
            claim => {
                let prepared = claim.prepared()?;
                let key = AutomodDeleteMarks::mark_key(guild, channel, message, prepared.attempt);
                let entry = marks.entries.get(&key)?;
                if entry.confirmation.is_confirmed()
                    || !marks
                        .by_message
                        .get(&target)
                        .is_some_and(|keys| keys.len() == 1)
                {
                    return None;
                }
                let origin = match claim {
                    CleanupDeleteClaim::Rest(_) => None,
                    _ => {
                        let Some(gateway) = gateway.filter(|state| state.receipt.is_observed())
                        else {
                            if matches!(claim, CleanupDeleteClaim::AlreadyGone(_)) {
                                // Release under the same lock that checks for a receipt.
                                // A later echo can now claim directly using the saved identity.
                                marks.remove_key(key, now);
                            }
                            return None;
                        };
                        Some(if gateway.bulk_observed {
                            GatewayDeleteOrigin::Bulk
                        } else {
                            GatewayDeleteOrigin::Single
                        })
                    }
                };
                let snapshot = gateway
                    .and_then(|state| state.retained.clone())
                    .or_else(|| entry.retained.clone());
                marks.remove_key(key, now);
                (snapshot, origin)
            }
        };
        marks.cleanup_receipts.insert(target);
        Some((settlement_retained(snapshot), origin))
    }

    pub(crate) fn finish_cleanup_delete(&self, target: MessageTarget) {
        self.inner
            .lock()
            .cleanup_expiry
            .push_back((Instant::now() + AUTOMOD_DELETE_MARK_TTL, target));
    }

    /// A pending id stayed in a bulk transcript.
    /// Coverage stays false until [`Self::finish_bulk_delivery`] reports success.
    pub(crate) fn begin_bulk_delivery(&self, guild: u64, channel: u64, ids: &[u64]) {
        self.inner
            .lock()
            .begin_bulk_delivery(guild, channel, ids, Instant::now());
    }

    /// Observe a gateway delete and, when `reserve` is set, mark a pending automod
    /// id in-flight before releasing the lock. A concurrent REST failure then defers
    /// instead of emitting while the caller also keeps the id in the transcript.
    pub(crate) fn observe_and_reserve_bulk_delete(
        &self,
        guild: u64,
        channel: u64,
        message: u64,
        retained: Option<MessageSnapshot>,
        reserve: bool,
    ) -> (GatewayDeleteObservation, bool) {
        let mut marks = self.inner.lock();
        let now = Instant::now();
        let observation = marks.observe_gateway_delete(guild, channel, message, retained, now);
        if let Some(state) = marks.gateway.get_mut(&(guild, channel, message)) {
            state.bulk_observed = true;
        }
        let mut reserved = false;
        if reserve && matches!(observation, GatewayDeleteObservation::PendingAutomod) {
            // The regression test injects a REST failure here. It must run
            // before reserve and while this lock is still held.
            #[cfg(test)]
            run_bulk_reserve_gap_hook();
            reserved = marks.reserve_bulk_delivery(guild, channel, message, now);
        }
        if matches!(observation, GatewayDeleteObservation::PendingAutomod) {
            if reserved {
                marks.note_report_owner(guild, channel, message, ReportOwner::BulkTranscript);
            } else if !reserve {
                marks.note_report_owner(guild, channel, message, ReportOwner::Individual);
            }
        }
        (observation, reserved)
    }

    /// Record the attempt before the Discord delete. A full mark cache still
    /// returns an attempt so the caller deletes the message.
    pub(crate) fn prepare_delete(
        &self,
        guild: u64,
        channel: u64,
        message: u64,
        rule_id: &str,
        rule_name: &str,
        reason: &str,
    ) -> PreparedAutomodDelete {
        let mut marks = self.inner.lock();
        let attempt = marks.insert_attempt(
            crate::logging::AutomodDeleteContext {
                guild_id: guild,
                channel,
                message,
                rule_id,
                rule_name,
                reason,
            },
            Instant::now(),
        );
        let key = AutomodDeleteMarks::mark_key(guild, channel, message, attempt);
        let target = AutomodDeleteMarks::message_target(guild, channel, message);
        let disposition = if marks.entries.contains_key(&key) {
            DeleteDisposition::Stored
        } else if marks.live_marks(target) {
            DeleteDisposition::Shadowed
        } else if marks.unmarked.contains_key(&target) {
            DeleteDisposition::Unmarked
        } else {
            DeleteDisposition::Untracked
        };
        PreparedAutomodDelete {
            attempt,
            disposition,
        }
    }

    /// Settle a prepared delete after REST success.
    /// `routes.individual` is `automod_delete` or its `message_delete` fallback.
    /// `routes.bulk` is `message_bulk_delete`. Stored marks ignore those flags
    /// and use the placement owner recorded earlier.
    pub(crate) fn confirm_prepared(
        &self,
        prepared: &PreparedAutomodDelete,
        routes: AutomodDeleteRoutes,
        ctx: crate::logging::AutomodDeleteContext<'_>,
    ) -> Option<AutomodSettlement> {
        let crate::logging::AutomodDeleteContext {
            guild_id: guild,
            channel,
            message,
            rule_id,
            rule_name,
            reason,
        } = ctx;
        let AutomodDeleteRoutes {
            individual: individual_route,
            bulk: bulk_route,
        } = routes;
        let mut marks = self.inner.lock();
        let now = Instant::now();
        match prepared.disposition {
            DeleteDisposition::Stored | DeleteDisposition::Shadowed => {
                marks.confirm(guild, channel, message, prepared.attempt, now)
            }
            DeleteDisposition::Unmarked => marks.settle_unmarked(
                prepared.attempt,
                AutomodDeleteRoutes {
                    individual: individual_route,
                    bulk: bulk_route,
                },
                crate::logging::AutomodDeleteContext {
                    guild_id: guild,
                    channel,
                    message,
                    rule_id,
                    rule_name,
                    reason,
                },
                now,
            ),
            // No identity can suppress a gateway echo at this capacity. Keep
            // the gateway as the sole report owner instead of emitting twice.
            DeleteDisposition::Untracked => None,
        }
    }

    pub(crate) fn finish_bulk_delivery(
        &self,
        guild: u64,
        channel: u64,
        ids: &[u64],
        outcome: BulkDeliveryOutcome,
    ) -> Vec<DeferredBulkReplay> {
        self.inner
            .lock()
            .finish_bulk_delivery(guild, channel, ids, outcome, Instant::now)
    }

    pub(crate) fn claim_or_defer_plain_replay(
        &self,
        guild: u64,
        channel: u64,
        message: u64,
        retained: Option<MessageSnapshot>,
    ) -> BulkPlainReplay {
        self.inner
            .lock()
            .claim_or_defer_plain_replay(guild, channel, message, retained)
    }

    pub(crate) fn remove_unconfirmed(
        &self,
        guild: u64,
        channel: u64,
        message: u64,
        attempt: AutomodDeleteAttempt,
    ) -> UnconfirmedRemoval {
        self.inner
            .lock()
            .remove_unconfirmed(guild, channel, message, attempt, Instant::now())
    }

    pub(crate) fn take_uncertain_gateway_settlement(
        &self,
        guild: u64,
        channel: u64,
        message: u64,
        attempt: AutomodDeleteAttempt,
    ) -> Option<AutomodSettlement> {
        self.inner.lock().take_uncertain_gateway_settlement(
            guild,
            channel,
            message,
            attempt,
            Instant::now(),
        )
    }

    pub(crate) fn take_stored_retained(
        &self,
        guild: u64,
        channel: u64,
        message: u64,
    ) -> Option<MessageSnapshot> {
        self.inner
            .lock()
            .take_stored_retained(guild, channel, message, Instant::now())
    }

    #[cfg(test)]
    pub(crate) fn gateway_observed_unsettled(
        &self,
        guild: u64,
        channel: u64,
        message: u64,
    ) -> bool {
        self.inner
            .lock()
            .gateway
            .get(&(guild, channel, message))
            .is_some_and(|state| state.receipt.is_observed() && !state.report.is_settled())
    }

    #[cfg(test)]
    pub(crate) fn bulk_log_contains(&self, guild: u64, channel: u64, message: u64) -> bool {
        self.inner
            .lock()
            .bulk_logs
            .contains_key(&(guild, channel, message))
    }

    #[cfg(test)]
    pub(crate) fn bulk_settled_at(
        &self,
        guild: u64,
        channel: u64,
        message: u64,
    ) -> Option<Instant> {
        self.inner
            .lock()
            .bulk_logs
            .get(&(guild, channel, message))?
            .terminal_at
    }

    #[cfg(test)]
    pub(crate) fn prune_at(&self, now: Instant) {
        self.inner.lock().prune(now);
    }
}

#[cfg(test)]
type BulkReserveGapHook = Box<dyn FnOnce()>;

#[cfg(test)]
thread_local! {
    static BULK_RESERVE_GAP_HOOK: std::cell::Cell<Option<BulkReserveGapHook>> = const { std::cell::Cell::new(None) };
}

/// Install a one-shot hook between observation and bulk reservation on this thread.
#[cfg(test)]
pub(crate) fn set_bulk_reserve_gap_hook(hook: Option<BulkReserveGapHook>) {
    BULK_RESERVE_GAP_HOOK.set(hook);
}

#[cfg(test)]
fn run_bulk_reserve_gap_hook() {
    if let Some(hook) = BULK_RESERVE_GAP_HOOK.take() {
        hook();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::guild_data::{MessageSnapshot, SnapshotFields};
    use std::sync::OnceLock;

    const WALL_MS: i64 = 1_000_000;
    const SNAPSHOT_EXPIRY_MS: i64 = WALL_MS + 3_600_000;

    fn fixture_marks() -> AutomodDeleteMarks {
        AutomodDeleteMarks {
            wall_clock: WallClock {
                fixed_ms: Some(WALL_MS),
            },
            ..Default::default()
        }
    }

    fn fixture_epoch() -> Instant {
        // Instant is opaque. Sample one origin and advance only through
        // explicit durations; the tests never measure elapsed host time.
        static EPOCH: OnceLock<Instant> = OnceLock::new();
        *EPOCH.get_or_init(Instant::now)
    }

    fn attempt_for_message(marks: &AutomodDeleteMarks, message: u64) -> AutomodDeleteAttempt {
        AutomodDeleteAttempt(
            marks
                .entries
                .keys()
                .find(|key| key.2 == message)
                .expect("mark")
                .3,
        )
    }

    fn set_mark_expires(marks: &mut AutomodDeleteMarks, message: u64, expires: Instant) {
        let keys: Vec<MarkKey> = marks
            .entries
            .keys()
            .filter(|key| key.2 == message)
            .copied()
            .collect();
        for key in keys {
            if let Some(entry) = marks.entries.get_mut(&key) {
                entry.expires = expires;
            }
            marks.push_mark_expiry(key, expires);
        }
    }

    fn sample_retained(message: u64, content: &str) -> MessageSnapshot {
        MessageSnapshot {
            guild_id: 1,
            channel_id: 2,
            message_id: message as i64,
            fields: SnapshotFields {
                content: Some(content.into()),
                author_id: Some(9),
                ..Default::default()
            },
            created_at_ms: 1,
            first_observed_at_ms: 1,
            last_observed_at_ms: 1,
            edit_at_ms: None,
            expires_at_ms: SNAPSHOT_EXPIRY_MS,
            generation: 1,
            coverage_epoch: 1,
            continuous: true,
            content_supplied: true,
            attachments_supplied: false,
        }
    }

    #[test]
    fn failed_overflow_expiry_stays_inside_the_cap() {
        let mut marks = fixture_marks();
        let now = fixture_epoch();
        for message in 0..MAX_AUTOMOD_DELETE_MARKS as u64 {
            marks.insert(1, 2, message, "filler", "Filler", now);
        }
        const CHURN: u64 = 8_192;
        for offset in 0..CHURN {
            let message = 100_000 + offset;
            let attempt = marks.insert(1, 2, message, "badword", "Bad words", now);
            let removal = marks.remove_unconfirmed(1, 2, message, attempt, now);
            assert_eq!(removal.action, UnconfirmedMarkRemoval::Removed);
        }
        assert!(marks.unmarked.is_empty());
        assert!(
            marks.unmarked_expiry.len() <= MAX_AUTOMOD_DELETE_MARKS,
            "expiry {} after {CHURN} failed overflow removals",
            marks.unmarked_expiry.len()
        );

        let base = now + Duration::from_secs(1);
        let mut created = Vec::new();
        for offset in 0..4u64 {
            let at = base + Duration::from_secs(offset);
            let message = 200_000 + offset;
            created.push((
                message,
                marks.insert(1, 2, message, "badword", "Bad words", at),
                at,
            ));
        }
        for index in [1usize, 2, 0, 3] {
            let (message, attempt, at) = created[index];
            let removal = marks.remove_unconfirmed(1, 2, message, attempt, at);
            assert_eq!(removal.action, UnconfirmedMarkRemoval::Removed);
        }
        assert!(marks.unmarked.is_empty());
        let bound = marks
            .unmarked
            .len()
            .saturating_mul(2)
            .clamp(1, MAX_AUTOMOD_DELETE_MARKS);
        assert!(
            marks.unmarked_expiry.len() <= bound,
            "expiry {} after staggered overflow removals",
            marks.unmarked_expiry.len()
        );

        let mut refilled = Vec::new();
        for offset in 0..MAX_AUTOMOD_DELETE_MARKS as u64 {
            let message = 300_000 + offset;
            refilled.push((
                message,
                marks.insert(1, 2, message, "badword", "Bad words", now),
            ));
        }
        assert_eq!(marks.unmarked.len(), MAX_AUTOMOD_DELETE_MARKS);
        for (message, attempt) in refilled.iter().skip(1024).take(2048) {
            let removal = marks.remove_unconfirmed(1, 2, *message, *attempt, now);
            assert_eq!(removal.action, UnconfirmedMarkRemoval::Removed);
        }
        assert_eq!(marks.unmarked.len(), MAX_AUTOMOD_DELETE_MARKS / 2);
        for offset in 0..MAX_AUTOMOD_DELETE_MARKS as u64 / 2 {
            let message = 400_000 + offset;
            marks.insert(1, 2, message, "badword", "Bad words", now);
        }
        assert_eq!(marks.unmarked.len(), MAX_AUTOMOD_DELETE_MARKS);
        assert!(
            marks.unmarked_expiry.len() <= MAX_AUTOMOD_DELETE_MARKS,
            "expiry {} after removing the middle half and refilling",
            marks.unmarked_expiry.len()
        );
    }

    #[test]
    fn insert_after_consume_prunes_at_ttl() {
        let mut marks = fixture_marks();
        let now = fixture_epoch();
        let mut attempts = Vec::new();
        for message in 0..4u64 {
            attempts.push(marks.insert(1, 2, message, "badword", "Bad word", now));
        }
        marks.remove_unconfirmed(1, 2, 0, attempts[0], now);
        marks.remove_unconfirmed(1, 2, 1, attempts[1], now);
        let fresh = marks.insert(1, 2, 99, "badword", "Bad word", now);
        assert!(marks.confirm(1, 2, 99, fresh, now).is_none());
        let expired = now + AUTOMOD_DELETE_MARK_TTL + Duration::from_secs(1);
        assert_eq!(
            marks.observe_gateway_delete(1, 2, 99, None, expired),
            GatewayDeleteObservation::Plain
        );
        assert!(!marks.contains(1, 2, 99));
    }

    #[test]
    fn ttl_expired_marks_do_not_relabel() {
        let mut marks = fixture_marks();
        let now = fixture_epoch();
        marks.insert(1, 2, 3, "badword", "Bad word", now);
        assert!(
            marks
                .confirm(1, 2, 3, attempt_for_message(&marks, 3), now)
                .is_none()
        );
        let expired = now + AUTOMOD_DELETE_MARK_TTL + Duration::from_secs(1);
        marks.prune(expired);
        assert!(marks.take(1, 2, 3, expired).is_none());
        assert!(!marks.contains(1, 2, 3));
        marks.assert_indexes_consistent();
    }

    #[test]
    fn cap_evicts_oldest_without_unbounded_growth() {
        let mut marks = fixture_marks();
        let now = fixture_epoch();
        for message in 0..MAX_AUTOMOD_DELETE_MARKS as u64 {
            marks.insert(1, 2, message, "badword", "Bad word", now);
        }
        let later = now + Duration::from_secs(30);
        for message in 0..8 {
            set_mark_expires(&mut marks, message, later - Duration::from_millis(1));
        }
        for message in MAX_AUTOMOD_DELETE_MARKS as u64..MAX_AUTOMOD_DELETE_MARKS as u64 + 8 {
            marks.insert(1, 2, message, "badword", "Bad word", later);
        }
        assert_eq!(marks.len(), MAX_AUTOMOD_DELETE_MARKS);
        assert!(!marks.contains(1, 2, 0));
        assert!(marks.contains(1, 2, MAX_AUTOMOD_DELETE_MARKS as u64 + 7));
        marks.assert_indexes_consistent();
    }

    #[test]
    fn cap_does_not_evict_unsettled_in_flight_marks() {
        let mut marks = fixture_marks();
        let now = fixture_epoch();
        for message in 0..MAX_AUTOMOD_DELETE_MARKS as u64 {
            marks.insert(1, 2, message, "badword", "Bad word", now);
        }
        marks.insert(1, 2, 9_999, "badword", "Bad word", now);
        assert_eq!(marks.len(), MAX_AUTOMOD_DELETE_MARKS);
        assert!(marks.contains(1, 2, 0));
        assert!(!marks.contains(1, 2, 9_999));
    }

    #[test]
    fn expired_confirmed_mark_pruned_behind_refreshed_pending_does_not_relabel() {
        let mut marks = fixture_marks();
        let now = fixture_epoch();
        marks.insert(1, 2, 1, "stale", "Stale rule", now);
        assert!(
            marks
                .confirm(1, 2, 1, attempt_for_message(&marks, 1), now)
                .is_none()
        );
        marks.insert(1, 2, 2, "front", "Front rule", now);
        assert_eq!(
            marks.observe_gateway_delete(1, 2, 2, None, now),
            GatewayDeleteObservation::PendingAutomod
        );
        let expired = now + AUTOMOD_DELETE_MARK_TTL + Duration::from_secs(1);
        marks.prune(expired);
        assert!(!marks.contains(1, 2, 1));
        assert!(marks.contains(1, 2, 2));
        assert_eq!(
            marks.observe_gateway_delete(1, 2, 1, None, expired),
            GatewayDeleteObservation::Plain
        );
    }

    #[test]
    fn cap_does_not_evict_gateway_pending_mark() {
        let mut marks = fixture_marks();
        let now = fixture_epoch();
        for message in 0..MAX_AUTOMOD_DELETE_MARKS as u64 {
            marks.insert(1, 2, message, "badword", "Bad word", now);
        }
        assert_eq!(
            marks.observe_gateway_delete(1, 2, 0, None, now),
            GatewayDeleteObservation::PendingAutomod
        );
        marks.insert(1, 2, 9_999, "badword", "Bad word", now);
        assert!(marks.contains(1, 2, 0));
        assert!(!marks.contains(1, 2, 9_999));
    }

    #[test]
    fn prune_drops_expired_mark_behind_extended_front_pending() {
        let mut marks = fixture_marks();
        let now = fixture_epoch();
        marks.insert(1, 2, 1, "front", "Front", now);
        assert_eq!(
            marks.observe_gateway_delete(1, 2, 1, None, now),
            GatewayDeleteObservation::PendingAutomod
        );
        marks.insert(1, 2, 2, "stale", "Stale", now);
        let expired = now + AUTOMOD_DELETE_MARK_TTL + Duration::from_secs(1);
        marks.prune(expired);
        assert!(marks.contains(1, 2, 1));
        assert!(!marks.contains(1, 2, 2));
    }

    #[test]
    fn prune_clears_expired_retained_behind_extended_front_mark() {
        let mut marks = fixture_marks();
        let now = fixture_epoch();
        marks.insert(1, 2, 1, "front", "Front", now);
        marks.observe_gateway_delete(1, 2, 1, None, now);
        marks.insert(1, 2, 2, "later", "Later", now);
        marks.observe_gateway_delete(1, 2, 2, Some(sample_retained(2, "stale")), now);
        let renewed_at = now + AUTOMOD_DELETE_MARK_TTL;
        marks.wall_clock.fixed_ms = Some(SNAPSHOT_EXPIRY_MS);
        marks.prune(renewed_at);
        assert!(marks.contains(1, 2, 1));
        assert!(marks.gateway[&(1, 2, 2)].retained.is_none());
        let settlement = marks
            .confirm(1, 2, 2, attempt_for_message(&marks, 2), renewed_at)
            .unwrap();
        assert!(settlement.retained.is_none());
    }

    #[test]
    fn retained_payload_count_tracks_mark_capacity() {
        let mut marks = fixture_marks();
        let now = fixture_epoch();
        for message in 0..MAX_AUTOMOD_DELETE_MARKS as u64 {
            marks.insert(1, 2, message, "badword", "Bad word", now);
        }
        let later = now + Duration::from_secs(30);
        for message in 0..8 {
            set_mark_expires(&mut marks, message, later - Duration::from_millis(1));
        }
        for message in MAX_AUTOMOD_DELETE_MARKS as u64..MAX_AUTOMOD_DELETE_MARKS as u64 + 8 {
            marks.insert(1, 2, message, "badword", "Bad word", later);
            marks.observe_gateway_delete(
                1,
                2,
                message,
                Some(sample_retained(message, "body")),
                later,
            );
        }
        assert_eq!(marks.len(), MAX_AUTOMOD_DELETE_MARKS);
        assert!(marks.retained_count() <= MAX_AUTOMOD_DELETE_MARKS);
    }

    #[test]
    fn take_is_single_consumer() {
        let mut marks = fixture_marks();
        let now = fixture_epoch();
        marks.insert(1, 2, 3, "invite", "Invites", now);
        assert!(
            marks
                .confirm(1, 2, 3, attempt_for_message(&marks, 3), now)
                .is_none()
        );
        assert_eq!(
            marks.take(1, 2, 3, now),
            Some(("invite".into(), "Invites".into()))
        );
        assert!(marks.take(1, 2, 3, now).is_none());
    }

    #[test]
    fn failed_delete_removes_unconfirmed_mark() {
        let mut marks = fixture_marks();
        let now = fixture_epoch();
        marks.insert(1, 2, 3, "badword", "Bad word", now);
        marks.remove_unconfirmed(1, 2, 3, attempt_for_message(&marks, 3), now);
        assert!(!marks.contains(1, 2, 3));
    }

    #[test]
    fn race_take_before_confirm_then_failure_leaves_no_mark() {
        let mut marks = fixture_marks();
        let now = fixture_epoch();
        marks.insert(1, 2, 3, "badword", "Bad word", now);
        assert!(marks.take(1, 2, 3, now).is_none());
        marks.remove_unconfirmed(1, 2, 3, attempt_for_message(&marks, 3), now);
        assert!(!marks.contains(1, 2, 3));
    }

    #[test]
    fn unconfirmed_mark_stays_until_confirm_or_remove() {
        let mut marks = fixture_marks();
        let now = fixture_epoch();
        marks.insert(1, 2, 3, "badword", "Bad word", now);
        assert!(marks.contains(1, 2, 3));
        assert!(marks.take(1, 2, 3, now).is_none());
        assert!(
            marks
                .confirm(1, 2, 3, attempt_for_message(&marks, 3), now)
                .is_none()
        );
        assert_eq!(
            marks.take(1, 2, 3, now),
            Some(("badword".into(), "Bad word".into()))
        );
    }

    #[test]
    fn gateway_pending_mark_survives_prune_until_settled() {
        let mut marks = fixture_marks();
        let now = fixture_epoch();
        marks.insert(1, 2, 3, "badword", "Bad word", now);
        assert_eq!(
            marks.observe_gateway_delete(1, 2, 3, None, now),
            GatewayDeleteObservation::PendingAutomod
        );
        marks.prune(now + AUTOMOD_DELETE_MARK_TTL + Duration::from_secs(1));
        assert!(marks.contains(1, 2, 3));
    }

    #[test]
    fn gateway_first_confirm_returns_rule_for_reconcile_emit() {
        let mut marks = fixture_marks();
        let now = fixture_epoch();
        marks.insert(1, 2, 3, "badword", "Bad word", now);
        assert_eq!(
            marks.observe_gateway_delete(1, 2, 3, None, now),
            GatewayDeleteObservation::PendingAutomod
        );
        let settlement = marks
            .confirm(1, 2, 3, attempt_for_message(&marks, 3), now)
            .unwrap();
        assert_eq!(settlement.rule_id, "badword");
        assert!(!marks.contains(1, 2, 3));
    }

    #[test]
    fn observe_gateway_delete_is_atomic_with_confirm() {
        let mut marks = fixture_marks();
        let now = fixture_epoch();
        marks.insert(1, 2, 3, "badword", "Bad word", now);
        marks.confirm(1, 2, 3, attempt_for_message(&marks, 3), now);
        assert_eq!(
            marks.observe_gateway_delete(1, 2, 3, None, now),
            GatewayDeleteObservation::Automod {
                rule_id: "badword".into(),
                rule_name: "Bad word".into(),
                reason: "".into(),
            }
        );
        assert!(!marks.contains(1, 2, 3));
        assert_eq!(marks.by_message_index_len(), 0);
    }

    #[test]
    fn retained_snapshot_is_stored_with_gateway_pending_observation() {
        let mut marks = fixture_marks();
        let now = fixture_epoch();
        let row = sample_retained(3, "atomic body");
        marks.insert(1, 2, 3, "badword", "Bad word", now);
        assert_eq!(
            marks.observe_gateway_delete(1, 2, 3, Some(row.clone()), now),
            GatewayDeleteObservation::PendingAutomod
        );
        let settlement = marks
            .confirm(1, 2, 3, attempt_for_message(&marks, 3), now)
            .unwrap();
        assert_eq!(
            settlement
                .retained
                .as_ref()
                .map(|r| r.fields.content.clone()),
            Some(Some("atomic body".into()))
        );
    }

    #[test]
    fn settlement_drops_expired_retained_snapshot() {
        let mut marks = fixture_marks();
        let now = fixture_epoch();
        marks.insert(1, 2, 3, "badword", "Bad word", now);
        marks.observe_gateway_delete(1, 2, 3, Some(sample_retained(3, "stale body")), now);
        // Leave the expiry index unchanged to exercise the settlement check
        // even when the heap has not already stripped the payload.
        marks
            .gateway
            .get_mut(&(1, 2, 3))
            .unwrap()
            .retained
            .as_mut()
            .unwrap()
            .expires_at_ms = WALL_MS;
        let settlement = marks
            .confirm(1, 2, 3, attempt_for_message(&marks, 3), now)
            .unwrap();
        assert!(settlement.retained.is_none());
        let mut marks = fixture_marks();
        marks.insert(1, 2, 4, "badword", "Bad word", now);
        marks.observe_gateway_delete(1, 2, 4, Some(sample_retained(4, "stale uncertain")), now);
        marks.wall_clock.fixed_ms = Some(SNAPSHOT_EXPIRY_MS);
        marks.prune(now);
        assert!(
            marks
                .take_uncertain_gateway_settlement(1, 2, 4, attempt_for_message(&marks, 4), now)
                .is_none(),
            "an unconfirmed gateway observation is not an automod delete"
        );
        assert!(
            marks
                .gateway
                .get(&(1, 2, 4))
                .is_none_or(|state| state.retained.is_none()),
            "prune drops an expired retained snapshot before plain replay"
        );
    }

    #[test]
    fn cancel_without_gateway_observation_clears_unconfirmed_mark() {
        let mut marks = fixture_marks();
        let now = fixture_epoch();
        marks.insert(1, 2, 3, "badword", "Bad word", now);
        assert!(marks.contains(1, 2, 3));
        assert!(
            marks
                .take_uncertain_gateway_settlement(1, 2, 3, attempt_for_message(&marks, 3), now)
                .is_none()
        );
        marks.remove_unconfirmed(1, 2, 3, attempt_for_message(&marks, 3), now);
        assert!(!marks.contains(1, 2, 3));
    }

    #[test]
    fn uncertain_gateway_observation_keeps_plain_delete_attribution() {
        let mut marks = fixture_marks();
        let now = fixture_epoch();
        marks.insert(1, 2, 3, "badword", "Bad word", now);
        marks.observe_gateway_delete(1, 2, 3, Some(sample_retained(3, "uncertain")), now);
        assert!(
            marks
                .take_uncertain_gateway_settlement(1, 2, 3, attempt_for_message(&marks, 3), now)
                .is_none()
        );
        let removal = marks.remove_unconfirmed(1, 2, 3, attempt_for_message(&marks, 3), now);
        assert_eq!(removal.action, UnconfirmedMarkRemoval::ReplayPlainDelete);
        assert!(removal.released_settlement.is_none());
        assert!(
            removal
                .retained
                .as_ref()
                .and_then(|r| r.fields.content.as_deref())
                .is_some_and(|c| c.contains("uncertain"))
        );
        assert!(!marks.contains(1, 2, 3));
    }

    #[test]
    fn overlapping_delete_attempts_settle_with_own_rule_identity() {
        let mut marks = fixture_marks();
        let now = fixture_epoch();
        let first = marks.insert(1, 2, 3, "badword", "Bad word", now);
        let second = marks.insert(1, 2, 3, "repeat_text", "Repeated text", now);
        assert_eq!(
            marks.observe_gateway_delete(1, 2, 3, None, now),
            GatewayDeleteObservation::PendingAutomod
        );
        let settlement = marks.confirm(1, 2, 3, first, now).unwrap();
        assert_eq!(settlement.rule_id, "badword");
        assert!(marks.contains(1, 2, 3));
        let removal = marks.remove_unconfirmed(1, 2, 3, second, now);
        assert_eq!(removal.action, UnconfirmedMarkRemoval::Removed);
        marks.assert_indexes_consistent();
    }

    #[test]
    fn overlapping_gateway_success_then_sibling_failure_emits_one_report_class() {
        let mut marks = fixture_marks();
        let now = fixture_epoch();
        let first = marks.insert(1, 2, 3, "badword", "Bad word", now);
        let second = marks.insert(1, 2, 3, "repeat_text", "Repeated text", now);
        assert_eq!(
            marks.observe_gateway_delete(1, 2, 3, None, now),
            GatewayDeleteObservation::PendingAutomod
        );
        marks.confirm(1, 2, 3, first, now).unwrap();
        let removal = marks.remove_unconfirmed(1, 2, 3, second, now);
        assert_eq!(removal.action, UnconfirmedMarkRemoval::Removed);
    }

    #[test]
    fn overlapping_gateway_owner_failure_transfers_to_sibling_before_plain_replay() {
        let mut marks = fixture_marks();
        let now = fixture_epoch();
        let first = marks.insert(1, 2, 3, "badword", "Bad word", now);
        let second = marks.insert(1, 2, 3, "repeat_text", "Repeated text", now);
        marks.observe_gateway_delete(1, 2, 3, None, now);
        let first_removal = marks.remove_unconfirmed(1, 2, 3, first, now);
        assert_eq!(first_removal.action, UnconfirmedMarkRemoval::Removed);
        let settlement = marks.confirm(1, 2, 3, second, now).unwrap();
        assert_eq!(settlement.rule_id, "repeat_text");
        assert!(!marks.contains(1, 2, 3));
    }

    #[test]
    fn overlapping_gateway_all_fail_replays_plain_once() {
        let mut marks = fixture_marks();
        let now = fixture_epoch();
        let first = marks.insert(1, 2, 3, "badword", "Bad word", now);
        let second = marks.insert(1, 2, 3, "repeat_text", "Repeated text", now);
        marks.observe_gateway_delete(1, 2, 3, None, now);
        assert_eq!(
            marks.remove_unconfirmed(1, 2, 3, first, now).action,
            UnconfirmedMarkRemoval::Removed
        );
        assert_eq!(
            marks.remove_unconfirmed(1, 2, 3, second, now).action,
            UnconfirmedMarkRemoval::ReplayPlainDelete
        );
    }

    #[test]
    fn later_insert_does_not_erase_gateway_pending_on_earlier_attempt() {
        let mut marks = fixture_marks();
        let now = fixture_epoch();
        let first = marks.insert(1, 2, 3, "badword", "Bad word", now);
        assert_eq!(
            marks.observe_gateway_delete(1, 2, 3, None, now),
            GatewayDeleteObservation::PendingAutomod
        );
        let _second = marks.insert(1, 2, 3, "repeat_text", "Repeated text", now);
        assert!(marks.confirm(1, 2, 3, first, now).is_some());
    }

    #[test]
    fn confirmed_sibling_blocks_plain_replay_when_owner_cancelled() {
        let mut marks = fixture_marks();
        let now = fixture_epoch();
        let first = marks.insert(1, 2, 3, "badword", "Bad word", now);
        let second = marks.insert(1, 2, 3, "repeat_text", "Repeated text", now);
        assert!(marks.confirm(1, 2, 3, second, now).is_none());
        assert_eq!(
            marks.observe_gateway_delete(1, 2, 3, None, now),
            GatewayDeleteObservation::Automod {
                rule_id: "repeat_text".into(),
                rule_name: "Repeated text".into(),
                reason: "".into(),
            }
        );
        let removal = marks.remove_unconfirmed(1, 2, 3, first, now);
        assert_eq!(removal.action, UnconfirmedMarkRemoval::Removed);
        marks.assert_indexes_consistent();
        assert_eq!(marks.by_message_index_len(), 0);
    }

    #[test]
    fn gateway_retained_survives_owner_transfer_to_sibling() {
        let mut marks = fixture_marks();
        let now = fixture_epoch();
        let first = marks.insert(1, 2, 3, "badword", "Bad word", now);
        let second = marks.insert(1, 2, 3, "repeat_text", "Repeated text", now);
        marks.observe_gateway_delete(1, 2, 3, Some(sample_retained(3, "transferred body")), now);
        marks.remove_unconfirmed(1, 2, 3, first, now);
        let settlement = marks.confirm(1, 2, 3, second, now).unwrap();
        assert_eq!(
            settlement
                .retained
                .as_ref()
                .and_then(|r| r.fields.content.as_deref()),
            Some("transferred body")
        );
    }

    #[test]
    fn review_successful_consumption_must_not_grow_forever() {
        use std::time::Duration;

        let mut marks = fixture_marks();
        let now = fixture_epoch();
        for batch in 0..2u64 {
            let at = now + Duration::from_secs(batch * 601);
            for message in batch * 256..(batch + 1) * 256 {
                let attempt = marks.insert(1, 2, message, "badword", "Bad words", at);
                assert!(marks.confirm(1, 2, message, attempt, at).is_none());
                assert!(matches!(
                    marks.observe_gateway_delete(1, 2, message, None, at),
                    GatewayDeleteObservation::Automod { .. }
                ));
            }
            let expired = at + Duration::from_secs(601);
            assert_eq!(
                marks.observe_gateway_delete(1, 2, u64::MAX, None, expired),
                GatewayDeleteObservation::Plain
            );
            assert_eq!(marks.len(), 0);
            marks.assert_indexes_consistent();
            assert_eq!(marks.by_message_index_len(), 0);
            assert!(marks.gateway.is_empty());
            marks.assert_heaps_bounded();
        }
    }

    #[test]
    fn expiry_heaps_stay_bounded_across_many_completed_marks() {
        let mut marks = fixture_marks();
        let now = fixture_epoch();
        for message in 0..5_000u64 {
            let attempt = marks.insert(1, 2, message, "badword", "Bad words", now);
            assert!(marks.confirm(1, 2, message, attempt, now).is_none());
            assert!(matches!(
                marks.observe_gateway_delete(1, 2, message, None, now),
                GatewayDeleteObservation::Automod { .. }
            ));
            marks.assert_heaps_bounded();
        }
        assert_eq!(marks.len(), 0);
        marks.assert_heaps_bounded();
        assert!(
            marks.order.len() <= 1,
            "insertion order retained {} stale keys",
            marks.order.len()
        );
    }

    #[test]
    fn gateway_after_younger_confirm_does_not_replay_plain_on_older_failure() {
        let mut marks = fixture_marks();
        let now = fixture_epoch();
        let first = marks.insert(1, 2, 3, "badword", "Bad words", now);
        let second = marks.insert(1, 2, 3, "repeat_text", "Repeated text", now);
        assert!(marks.confirm(1, 2, 3, second, now).is_none());
        assert!(matches!(
            marks.observe_gateway_delete(1, 2, 3, None, now),
            GatewayDeleteObservation::Automod { rule_id, .. } if rule_id == "repeat_text"
        ));
        let removal = marks.remove_unconfirmed(1, 2, 3, first, now);
        assert_eq!(removal.action, UnconfirmedMarkRemoval::Removed);
        assert!(removal.released_settlement.is_none());
    }

    #[test]
    fn uncertain_older_attempt_releases_deferred_younger_success() {
        let mut marks = fixture_marks();
        let now = fixture_epoch();
        let first = marks.insert(1, 2, 3, "badword", "Bad words", now);
        let second = marks.insert(1, 2, 3, "repeat_text", "Repeated text", now);
        assert_eq!(
            marks.observe_gateway_delete(1, 2, 3, None, now),
            GatewayDeleteObservation::PendingAutomod
        );
        assert!(marks.confirm(1, 2, 3, second, now).is_none());
        let settlement = marks
            .take_uncertain_gateway_settlement(1, 2, 3, first, now)
            .expect("older uncertainty releases younger automod settlement");
        assert_eq!(settlement.rule_id, "repeat_text");
        assert!(marks.confirm(1, 2, 3, second, now).is_none());
    }

    #[test]
    fn review_confirmed_sibling_must_not_replay_plain() {
        let mut marks = fixture_marks();
        let now = fixture_epoch();
        let first = marks.insert(1, 2, 3, "badword", "Bad words", now);
        let second = marks.insert(1, 2, 3, "repeat_text", "Repeated text", now);
        assert_eq!(
            marks.observe_gateway_delete(1, 2, 3, None, now),
            GatewayDeleteObservation::PendingAutomod
        );
        assert!(marks.confirm(1, 2, 3, second, now).is_none());
        let removal = marks.remove_unconfirmed(1, 2, 3, first, now);
        assert_ne!(removal.action, UnconfirmedMarkRemoval::ReplayPlainDelete);
        let settlement = removal
            .released_settlement
            .expect("deferred younger success released on older failure");
        assert_eq!(settlement.rule_id, "repeat_text");
    }

    #[test]
    fn review_owner_transfer_must_keep_retained_snapshot() {
        let mut marks = fixture_marks();
        let now = fixture_epoch();
        let first = marks.insert(1, 2, 3, "badword", "Bad words", now);
        let second = marks.insert(1, 2, 3, "repeat_text", "Repeated text", now);
        let snapshot = sample_retained(3, "retained observation");
        marks.observe_gateway_delete(1, 2, 3, Some(snapshot.clone()), now);
        let removal = marks.remove_unconfirmed(1, 2, 3, first, now);
        assert_eq!(removal.action, UnconfirmedMarkRemoval::Removed);
        let settlement = marks.confirm(1, 2, 3, second, now).unwrap();
        assert_eq!(settlement.rule_id, "repeat_text");
        assert_eq!(settlement.retained, Some(snapshot));
    }

    #[test]
    fn prune_uses_retained_expiry_heap_without_full_map_scan() {
        let mut marks = fixture_marks();
        let now = fixture_epoch();
        marks.insert(1, 2, 3, "badword", "Bad word", now);
        marks.observe_gateway_delete(1, 2, 3, Some(sample_retained(3, "heap body")), now);
        let target = AutomodDeleteMarks::message_target(1, 2, 3);
        marks.wall_clock.fixed_ms = Some(SNAPSHOT_EXPIRY_MS);
        marks.prune(now);
        assert!(marks.gateway[&target].retained.is_none());
        assert_eq!(marks.gateway_retained_expiry_heap_len(), 0);
        let settlement = marks
            .confirm(1, 2, 3, attempt_for_message(&marks, 3), now)
            .unwrap();
        assert!(settlement.retained.is_none());
    }

    #[test]
    fn bulk_log_ttl_keeps_ambiguous_inflight_and_deferred_rows() {
        let mut marks = fixture_marks();
        let now = fixture_epoch();
        for message in 1..=4 {
            marks.insert(1, 2, message, "badword", "Bad words", now);
            assert_eq!(
                marks.observe_gateway_delete(1, 2, message, None, now),
                GatewayDeleteObservation::PendingAutomod
            );
            assert!(marks.reserve_bulk_delivery(1, 2, message, now));
        }
        marks.finish_bulk_delivery(1, 2, &[1], BulkDeliveryOutcome::Ambiguous, || now);
        assert_eq!(
            marks.claim_or_defer_plain_replay(1, 2, 3, None),
            BulkPlainReplay::Deferred
        );
        marks.finish_bulk_delivery(1, 2, &[4], BulkDeliveryOutcome::Delivered, || now);

        let expired = now + AUTOMOD_DELETE_MARK_TTL + Duration::from_secs(1);
        marks.prune(expired);

        assert!(
            marks.bulk_logs.contains_key(&(1, 2, 1)),
            "ambiguous suppression expired"
        );
        assert_eq!(
            marks.claim_or_defer_plain_replay(1, 2, 1, None),
            BulkPlainReplay::Covered
        );
        assert!(
            marks.bulk_logs.contains_key(&(1, 2, 2)),
            "in-flight bulk row expired"
        );
        assert_eq!(
            marks.claim_or_defer_plain_replay(1, 2, 2, None),
            BulkPlainReplay::Deferred
        );
        assert!(
            marks.bulk_logs.contains_key(&(1, 2, 3)),
            "deferred bulk row expired"
        );
        assert_eq!(
            marks.claim_or_defer_plain_replay(1, 2, 3, None),
            BulkPlainReplay::Deferred
        );
        assert!(
            !marks.bulk_logs.contains_key(&(1, 2, 4)),
            "a delivered row should expire so the cap stays usable"
        );
        let replay =
            marks.finish_bulk_delivery(1, 2, &[2, 3], BulkDeliveryOutcome::Failed, || expired);
        assert_eq!(replay.len(), 2, "TTL dropped a deferred replay");
        assert_eq!(
            marks.claim_or_defer_plain_replay(1, 2, 1, None),
            BulkPlainReplay::Covered
        );
    }

    fn deliver_covered_bulk(marks: &mut AutomodDeleteMarks, message: u64, now: Instant) {
        marks.insert(1, 2, message, "badword", "Bad word", now);
        assert_eq!(
            marks.observe_gateway_delete(1, 2, message, None, now),
            GatewayDeleteObservation::PendingAutomod
        );
        assert!(marks.reserve_bulk_delivery(1, 2, message, now));
        marks.finish_bulk_delivery(1, 2, &[message], BulkDeliveryOutcome::Delivered, || now);
    }

    fn hold_bulk_row(
        marks: &mut AutomodDeleteMarks,
        message: u64,
        now: Instant,
        outcome: Option<BulkDeliveryOutcome>,
    ) {
        marks.insert(1, 2, message, "badword", "Bad word", now);
        assert_eq!(
            marks.observe_gateway_delete(1, 2, message, None, now),
            GatewayDeleteObservation::PendingAutomod
        );
        assert!(marks.reserve_bulk_delivery(1, 2, message, now));
        if let Some(outcome) = outcome {
            marks.finish_bulk_delivery(1, 2, &[message], outcome, || now);
        }
    }

    #[test]
    fn bulk_expiry_pops_only_due_entries() {
        let mut marks = fixture_marks();
        let early = fixture_epoch();
        let later = early + Duration::from_secs(30);
        // A fresher deadline is indexed first. The older delivered row has to
        // land at the front without a scan of the live map.
        deliver_covered_bulk(&mut marks, 1, later);
        hold_bulk_row(&mut marks, 2, early, None);
        hold_bulk_row(&mut marks, 3, early, None);
        assert_eq!(
            marks.claim_or_defer_plain_replay(1, 2, 3, None),
            BulkPlainReplay::Deferred
        );
        hold_bulk_row(&mut marks, 4, early, Some(BulkDeliveryOutcome::Ambiguous));
        deliver_covered_bulk(&mut marks, 0, early);
        for message in 5..37 {
            deliver_covered_bulk(&mut marks, message, later);
        }
        let pops = marks.bulk_expiry_pops;
        let visits = marks.bulk_expiry_visits;
        let scans = marks.bulk_logs.scans();
        let due = early + AUTOMOD_DELETE_MARK_TTL + Duration::from_secs(1);
        assert!(due < later + AUTOMOD_DELETE_MARK_TTL);
        marks.prune(due);
        assert_eq!(
            marks.bulk_logs.scans(),
            scans,
            "prune scanned live bulk logs"
        );
        assert_eq!(marks.bulk_expiry_pops, pops + 1);
        assert_eq!(
            marks.bulk_expiry_visits,
            visits + 2,
            "prune walked past the first deadline that was not due"
        );
        assert!(!marks.bulk_logs.contains_key(&(1, 2, 0)));
        assert!(marks.bulk_logs.contains_key(&(1, 2, 1)));
        assert!(
            marks.bulk_logs.contains_key(&(1, 2, 2)),
            "in-flight bulk row expired"
        );
        assert!(
            marks.bulk_logs.contains_key(&(1, 2, 3)),
            "deferred bulk row expired"
        );
        assert!(
            marks.bulk_logs.contains_key(&(1, 2, 4)),
            "ambiguous suppression expired"
        );
        assert_eq!(marks.bulk_logs.len(), 1 + 3 + 32);
        assert_eq!(
            marks.claim_or_defer_plain_replay(1, 2, 2, None),
            BulkPlainReplay::Deferred
        );
        assert_eq!(
            marks.claim_or_defer_plain_replay(1, 2, 4, None),
            BulkPlainReplay::Covered
        );
    }

    #[test]
    fn fresh_bulk_coverage_does_not_slow_unrelated_observations() {
        let mut marks = fixture_marks();
        let now = fixture_epoch();
        for message in 0..MAX_AUTOMOD_DELETE_MARKS as u64 {
            deliver_covered_bulk(&mut marks, message, now);
        }
        assert_eq!(marks.bulk_logs.len(), MAX_AUTOMOD_DELETE_MARKS);
        assert_eq!(marks.bulk_expiry.len(), MAX_AUTOMOD_DELETE_MARKS);
        let pops = marks.bulk_expiry_pops;
        let visits = marks.bulk_expiry_visits;
        let scans = marks.bulk_logs.scans();
        for message in 0..10_000u64 {
            assert_eq!(
                marks.observe_gateway_delete(9, 9, message, None, now),
                GatewayDeleteObservation::Plain
            );
        }
        assert_eq!(
            marks.bulk_logs.scans(),
            scans,
            "prune scanned live bulk logs"
        );
        assert_eq!(
            marks.bulk_expiry_pops, pops,
            "prune popped bulk rows when nothing was due"
        );
        assert_eq!(
            marks.bulk_expiry_visits,
            visits + 10_000,
            "each observation should peek only the first deadline that was not due"
        );
        assert_eq!(marks.bulk_logs.len(), MAX_AUTOMOD_DELETE_MARKS);
        assert_eq!(marks.bulk_expiry.len(), MAX_AUTOMOD_DELETE_MARKS);
    }

    #[test]
    fn capacity_rejection_does_not_walk_live_marks() {
        let mut marks = fixture_marks();
        let now = fixture_epoch();
        for message in 0..MAX_AUTOMOD_DELETE_MARKS as u64 {
            marks.insert(1, 2, message, "badword", "Bad word", now);
        }
        let visits = marks.mark_expiry_visits;
        let scans = marks.entries.scans();
        for offset in 0..10_000u64 {
            marks.insert(
                1,
                2,
                MAX_AUTOMOD_DELETE_MARKS as u64 + offset,
                "badword",
                "Bad word",
                now,
            );
        }
        assert_eq!(
            marks.entries.scans(),
            scans,
            "capacity rejection scanned live marks"
        );
        assert_eq!(marks.len(), MAX_AUTOMOD_DELETE_MARKS);
        assert_eq!(marks.order.len(), MAX_AUTOMOD_DELETE_MARKS);
        assert!(marks.contains(1, 2, 0));
        assert!(!marks.contains(1, 2, MAX_AUTOMOD_DELETE_MARKS as u64));
        assert!(!marks.contains(1, 2, MAX_AUTOMOD_DELETE_MARKS as u64 + 9_999));
        assert_eq!(
            marks.bulk_expiry_visits, 0,
            "capacity rejection walked bulk expiry"
        );
        assert_eq!(
            marks.mark_expiry_visits,
            visits + 10_000,
            "each rejected insert should peek only the first live deadline"
        );
    }

    #[test]
    fn settled_ambiguous_coverage_expires_after_its_suppression_window() {
        let mut marks = fixture_marks();
        let now = fixture_epoch();
        hold_bulk_row(&mut marks, 1, now, Some(BulkDeliveryOutcome::Ambiguous));
        hold_bulk_row(&mut marks, 2, now, None);
        let settled_at = now + AUTOMOD_DELETE_MARK_TTL + Duration::from_secs(1);
        marks.prune(settled_at);
        assert!(
            marks.bulk_logs.contains_key(&(1, 2, 1)),
            "unsettled ambiguous coverage expired"
        );
        assert!(
            marks.bulk_logs.contains_key(&(1, 2, 2)),
            "in-flight bulk row expired"
        );
        let attempt = attempt_for_message(&marks, 1);
        assert!(marks.confirm(1, 2, 1, attempt, settled_at).is_some());
        let expires_at = settled_at + AUTOMOD_DELETE_MARK_TTL;
        marks.prune(expires_at - Duration::from_secs(1));
        assert!(marks.bulk_logs.contains_key(&(1, 2, 1)));
        assert_eq!(
            marks.claim_or_defer_plain_replay(1, 2, 1, None),
            BulkPlainReplay::Covered
        );
        let pops = marks.bulk_expiry_pops;
        marks.prune(expires_at);
        assert_eq!(marks.bulk_expiry_pops, pops + 1);
        assert!(
            !marks.bulk_logs.contains_key(&(1, 2, 1)),
            "settled ambiguous coverage stayed after its window"
        );
        assert!(marks.bulk_logs.contains_key(&(1, 2, 2)));
        marks.insert(1, 2, 9, "badword", "Bad word", expires_at);
        assert_eq!(
            marks.observe_gateway_delete(1, 2, 9, None, expires_at),
            GatewayDeleteObservation::PendingAutomod
        );
        assert!(marks.reserve_bulk_delivery(1, 2, 9, expires_at));
    }

    #[test]
    fn failed_rest_settlement_also_starts_the_ambiguous_window() {
        let mut marks = fixture_marks();
        let now = fixture_epoch();
        hold_bulk_row(&mut marks, 4, now, Some(BulkDeliveryOutcome::Ambiguous));
        let settled_at = now + AUTOMOD_DELETE_MARK_TTL + Duration::from_secs(1);
        marks.prune(settled_at);
        assert!(marks.bulk_logs.contains_key(&(1, 2, 4)));
        let attempt = attempt_for_message(&marks, 4);
        let removal = marks.remove_unconfirmed(1, 2, 4, attempt, settled_at);
        assert!(removal.covered_by_bulk);
        assert_eq!(
            marks.claim_or_defer_plain_replay(1, 2, 4, None),
            BulkPlainReplay::Covered
        );
        assert!(marks.bulk_logs.contains_key(&(1, 2, 4)));
        marks.prune(settled_at + AUTOMOD_DELETE_MARK_TTL);
        assert!(!marks.bulk_logs.contains_key(&(1, 2, 4)));
    }

    #[test]
    fn a_new_attempt_keeps_ambiguous_coverage_until_it_settles() {
        let mut marks = fixture_marks();
        let now = fixture_epoch();
        hold_bulk_row(&mut marks, 5, now, Some(BulkDeliveryOutcome::Ambiguous));
        let first = attempt_for_message(&marks, 5);
        assert!(marks.confirm(1, 2, 5, first, now).is_some());
        let later = now + Duration::from_secs(30);
        marks.insert(1, 2, 5, "badword", "Bad word", later);
        let settled_at = now + AUTOMOD_DELETE_MARK_TTL + Duration::from_secs(1);
        marks.prune(settled_at);
        assert!(
            marks.bulk_logs.contains_key(&(1, 2, 5)),
            "a new attempt lost ambiguous suppression"
        );
        assert!(marks.contains(1, 2, 5));
        let second = attempt_for_message(&marks, 5);
        let removal = marks.remove_unconfirmed(1, 2, 5, second, settled_at);
        assert!(removal.covered_by_bulk);
        marks.prune(settled_at + AUTOMOD_DELETE_MARK_TTL);
        assert!(!marks.bulk_logs.contains_key(&(1, 2, 5)));
    }

    #[test]
    fn bulk_placement_owner_suppresses_a_second_success_report() {
        let mut marks = fixture_marks();
        let now = fixture_epoch();
        let attempt = marks.insert(1, 2, 3, "badword", "Bad words", now);
        assert_eq!(
            marks.observe_gateway_delete(1, 2, 3, None, now),
            GatewayDeleteObservation::PendingAutomod
        );
        assert!(marks.reserve_bulk_delivery(1, 2, 3, now));
        marks.note_report_owner(1, 2, 3, ReportOwner::BulkTranscript);
        assert!(marks.confirm(1, 2, 3, attempt, now).is_none());
        assert_eq!(
            marks.observe_gateway_delete(1, 2, 3, None, now),
            GatewayDeleteObservation::Suppressed
        );
        let replay = marks.finish_bulk_delivery(1, 2, &[3], BulkDeliveryOutcome::Failed, || now);
        assert_eq!(replay.len(), 1);
        let automod = replay[0]
            .automod
            .clone()
            .expect("failed bulk releases the success");
        assert!(
            automod.fallback_to_bulk,
            "a deferred success keeps a bulk destination"
        );
    }

    #[test]
    fn delivered_and_ambiguous_bulk_drop_deferred_success() {
        let mut marks = fixture_marks();
        let now = fixture_epoch();
        for (message, outcome) in [
            (3, BulkDeliveryOutcome::Delivered),
            (4, BulkDeliveryOutcome::Ambiguous),
        ] {
            let attempt = marks.insert(1, 2, message, "badword", "Bad words", now);
            assert_eq!(
                marks.observe_gateway_delete(1, 2, message, None, now),
                GatewayDeleteObservation::PendingAutomod
            );
            assert!(marks.reserve_bulk_delivery(1, 2, message, now));
            marks.note_report_owner(1, 2, message, ReportOwner::BulkTranscript);
            assert!(marks.confirm(1, 2, message, attempt, now).is_none());
            let replay = marks.finish_bulk_delivery(1, 2, &[message], outcome, || now);
            assert!(
                replay.is_empty(),
                "settled bulk send must not release a second report: {outcome:?}"
            );
        }
    }

    #[test]
    fn peeled_placement_keeps_bulk_fallback_on_the_settlement() {
        let mut marks = fixture_marks();
        let now = fixture_epoch();
        let attempt = marks.insert(1, 2, 3, "badword", "Bad words", now);
        assert_eq!(
            marks.observe_gateway_delete(1, 2, 3, None, now),
            GatewayDeleteObservation::PendingAutomod
        );
        marks.note_report_owner(1, 2, 3, ReportOwner::Individual);
        let settlement = marks.confirm(1, 2, 3, attempt, now).unwrap();
        assert!(settlement.fallback_to_bulk);
        assert_eq!(settlement.rule_id, "badword");
    }

    #[test]
    fn saturated_insert_stays_automod_until_the_action_path_emits() {
        let mut marks = fixture_marks();
        let now = fixture_epoch();
        for message in 0..MAX_AUTOMOD_DELETE_MARKS as u64 {
            marks.insert(1, 2, message, "filler", "Filler", now);
        }
        let message = MAX_AUTOMOD_DELETE_MARKS as u64;
        let attempt = marks.insert(1, 2, message, "badword", "Bad words", now);
        assert!(!marks.contains(1, 2, message));
        assert_eq!(marks.len(), MAX_AUTOMOD_DELETE_MARKS);
        assert_eq!(
            marks.observe_gateway_delete(1, 2, message, None, now),
            GatewayDeleteObservation::PendingAutomod
        );
        let settlement = marks
            .settle_unmarked(
                attempt,
                AutomodDeleteRoutes {
                    individual: true,
                    bulk: true,
                },
                crate::logging::AutomodDeleteContext {
                    guild_id: 1,
                    channel: 2,
                    message,
                    rule_id: "badword",
                    rule_name: "Bad words",
                    reason: "",
                },
                now,
            )
            .expect("saturated success still carries the rule");
        assert_eq!(settlement.rule_id, "badword");
        assert_eq!(settlement.rule_name, "Bad words");
        assert_eq!(
            marks.observe_gateway_delete(1, 2, message, None, now),
            GatewayDeleteObservation::Suppressed
        );
    }

    fn fill_live_marks(marks: &mut AutomodDeleteMarks, now: Instant) {
        for message in 0..MAX_AUTOMOD_DELETE_MARKS as u64 {
            marks.insert(1, 2, message, "filler", "Filler", now);
        }
    }

    #[test]
    fn overlapping_overflow_attempts_share_one_owner() {
        let mut marks = fixture_marks();
        let now = fixture_epoch();
        fill_live_marks(&mut marks, now);
        let message = 50_000;
        let first = marks.insert(1, 2, message, "badword", "Bad words", now);
        let second = marks.insert(1, 2, message, "badword", "Bad words", now);
        assert_eq!(marks.unmarked.len(), 1);
        assert!(marks.unmarked[&(1, 2, message)].owns_attempt(first.0));
        assert!(marks.unmarked[&(1, 2, message)].owns_attempt(second.0));
        assert_eq!(
            marks.observe_gateway_delete(1, 2, message, None, now),
            GatewayDeleteObservation::PendingAutomod
        );

        let settlement = marks
            .settle_unmarked(
                second,
                AutomodDeleteRoutes {
                    individual: true,
                    bulk: true,
                },
                crate::logging::AutomodDeleteContext {
                    guild_id: 1,
                    channel: 2,
                    message,
                    rule_id: "badword",
                    rule_name: "Bad words",
                    reason: "",
                },
                now,
            )
            .expect("the later success owns the only report");
        assert_eq!(settlement.rule_id, "badword");
        let removal = marks.remove_unconfirmed(1, 2, message, first, now);
        assert_eq!(removal.action, UnconfirmedMarkRemoval::Removed);
        assert_eq!(
            marks.observe_gateway_delete(1, 2, message, None, now),
            GatewayDeleteObservation::Suppressed
        );

        let mut marks = fixture_marks();
        fill_live_marks(&mut marks, now);
        let first = marks.insert(1, 2, message, "badword", "Bad words", now);
        let second = marks.insert(1, 2, message, "badword", "Bad words", now);
        assert_eq!(
            marks.observe_gateway_delete(1, 2, message, None, now),
            GatewayDeleteObservation::PendingAutomod
        );
        let early = marks.remove_unconfirmed(1, 2, message, first, now);
        assert_eq!(early.action, UnconfirmedMarkRemoval::Removed);
        let settlement = marks
            .settle_unmarked(
                second,
                AutomodDeleteRoutes {
                    individual: true,
                    bulk: true,
                },
                crate::logging::AutomodDeleteContext {
                    guild_id: 1,
                    channel: 2,
                    message,
                    rule_id: "badword",
                    rule_name: "Bad words",
                    reason: "",
                },
                now,
            )
            .expect("the surviving attempt still reports once");
        assert_eq!(settlement.rule_name, "Bad words");
        assert_eq!(
            marks.observe_gateway_delete(1, 2, message, None, now),
            GatewayDeleteObservation::Suppressed
        );

        let mut marks = fixture_marks();
        fill_live_marks(&mut marks, now);
        let first = marks.insert(1, 2, message, "badword", "Bad words", now);
        let second = marks.insert(1, 2, message, "badword", "Bad words", now);
        assert_eq!(
            marks.observe_gateway_delete(1, 2, message, None, now),
            GatewayDeleteObservation::PendingAutomod
        );
        assert_eq!(
            marks.remove_unconfirmed(1, 2, message, first, now).action,
            UnconfirmedMarkRemoval::Removed
        );
        assert_eq!(
            marks.remove_unconfirmed(1, 2, message, second, now).action,
            UnconfirmedMarkRemoval::ReplayPlainDelete
        );
        assert!(!marks.unmarked.contains_key(&(1, 2, message)));
        assert!(!marks.gateway.contains_key(&(1, 2, message)));
    }

    #[test]
    fn overflow_success_keeps_the_successful_attempts_rule() {
        let mut marks = fixture_marks();
        let now = fixture_epoch();
        fill_live_marks(&mut marks, now);
        let message = 50_020;
        let first = marks.insert(1, 2, message, "badword", "Bad words", now);
        let second = marks.insert(1, 2, message, "repeat_text", "Repeated text", now);
        assert_eq!(marks.unmarked.len(), 1);
        assert_eq!(
            marks.observe_gateway_delete(1, 2, message, None, now),
            GatewayDeleteObservation::PendingAutomod
        );
        let removal = marks.remove_unconfirmed(1, 2, message, first, now);
        assert_eq!(removal.action, UnconfirmedMarkRemoval::Removed);
        let settlement = marks
            .settle_unmarked(
                second,
                AutomodDeleteRoutes {
                    individual: true,
                    bulk: false,
                },
                crate::logging::AutomodDeleteContext {
                    guild_id: 1,
                    channel: 2,
                    message,
                    rule_id: "repeat_text",
                    rule_name: "Repeated text",
                    reason: "",
                },
                now,
            )
            .expect("the successful overflow attempt still reports once");
        assert_eq!(settlement.rule_id, "repeat_text");
        assert_eq!(settlement.rule_name, "Repeated text");
    }

    #[test]
    fn overflow_gateway_state_is_reclaimed_with_its_owner() {
        let mut marks = fixture_marks();
        let now = fixture_epoch();
        // Fillers outlive both overflow batches so the cap stays full while
        // those rows expire.
        let fillers_at = now + AUTOMOD_DELETE_MARK_TTL * 4;
        fill_live_marks(&mut marks, fillers_at);
        let fillers = marks.gateway.len();
        assert_eq!(marks.entries.len(), MAX_AUTOMOD_DELETE_MARKS);

        for batch in 0..2u64 {
            let batch_at =
                now + AUTOMOD_DELETE_MARK_TTL * (batch as u32) + Duration::from_secs(batch);
            if batch > 0 {
                marks.prune(batch_at);
                assert!(marks.unmarked.is_empty());
                assert_eq!(
                    marks.gateway.len(),
                    fillers,
                    "the previous overflow batch left gateway state behind"
                );
            }
            for offset in 0..MAX_AUTOMOD_DELETE_MARKS as u64 {
                let message = 100_000 + batch * MAX_AUTOMOD_DELETE_MARKS as u64 + offset;
                let attempt = marks.insert(1, 2, message, "badword", "Bad words", batch_at);
                assert!(
                    marks
                        .settle_unmarked(
                            attempt,
                            AutomodDeleteRoutes {
                                individual: true,
                                bulk: false,
                            },
                            crate::logging::AutomodDeleteContext {
                                guild_id: 1,
                                channel: 2,
                                message,
                                rule_id: "badword",
                                rule_name: "Bad words",
                                reason: "",
                            },
                            batch_at,
                        )
                        .is_some()
                );
            }
            assert_eq!(marks.unmarked.len(), MAX_AUTOMOD_DELETE_MARKS);
            assert_eq!(marks.gateway.len(), fillers);
        }

        let past_both = now + AUTOMOD_DELETE_MARK_TTL * 3;
        marks.prune(past_both);
        assert!(marks.unmarked.is_empty());
        assert_eq!(marks.entries.len(), MAX_AUTOMOD_DELETE_MARKS);
        assert_eq!(marks.gateway.len(), fillers);

        let observed_at = past_both;
        let message = 300_000;
        let attempt = marks.insert(1, 2, message, "badword", "Bad words", observed_at);
        assert_eq!(
            marks.observe_gateway_delete(1, 2, message, None, observed_at),
            GatewayDeleteObservation::PendingAutomod
        );
        assert!(marks.gateway.contains_key(&(1, 2, message)));
        let removal = marks.remove_unconfirmed(1, 2, message, attempt, observed_at);
        assert_eq!(removal.action, UnconfirmedMarkRemoval::ReplayPlainDelete);
        assert!(!marks.gateway.contains_key(&(1, 2, message)));
        assert!(!marks.unmarked.contains_key(&(1, 2, message)));

        let message = 300_001;
        let attempt = marks.insert(1, 2, message, "badword", "Bad words", observed_at);
        assert_eq!(
            marks.observe_gateway_delete(1, 2, message, None, observed_at),
            GatewayDeleteObservation::PendingAutomod
        );
        assert!(
            marks
                .take_uncertain_gateway_settlement(1, 2, message, attempt, observed_at)
                .is_none()
        );
        assert!(marks.unmarked.contains_key(&(1, 2, message)));
        marks.prune(observed_at + AUTOMOD_DELETE_MARK_TTL + Duration::from_secs(1));
        assert!(!marks.unmarked.contains_key(&(1, 2, message)));
        assert!(!marks.gateway.contains_key(&(1, 2, message)));
        assert_eq!(marks.entries.len(), MAX_AUTOMOD_DELETE_MARKS);
        assert_eq!(marks.gateway.len(), fillers);
    }

    #[test]
    fn inflight_overflow_success_keeps_a_bulk_destination() {
        let mut marks = fixture_marks();
        let now = fixture_epoch();
        fill_live_marks(&mut marks, now);
        let message = 50_010;
        let attempt = marks.insert(1, 2, message, "badword", "Bad words", now);
        assert_eq!(
            marks.observe_gateway_delete(1, 2, message, None, now),
            GatewayDeleteObservation::PendingAutomod
        );
        assert!(marks.reserve_bulk_delivery(1, 2, message, now));
        marks.note_report_owner(1, 2, message, ReportOwner::BulkTranscript);
        assert!(
            marks
                .settle_unmarked(
                    attempt,
                    AutomodDeleteRoutes {
                        individual: false,
                        bulk: true,
                    },
                    crate::logging::AutomodDeleteContext {
                        guild_id: 1,
                        channel: 2,
                        message,
                        rule_id: "badword",
                        rule_name: "Bad words",
                        reason: "",
                    },
                    now,
                )
                .is_none()
        );
        let replay =
            marks.finish_bulk_delivery(1, 2, &[message], BulkDeliveryOutcome::Failed, || now);
        let automod = replay[0]
            .automod
            .clone()
            .expect("bulk-only failure still reports");
        assert!(automod.fallback_to_bulk);
        assert_eq!(automod.rule_id, "badword");
        assert!(marks.unmarked.contains_key(&(1, 2, message)));
        marks.prune(now + AUTOMOD_DELETE_MARK_TTL + Duration::from_secs(1));
        assert!(!marks.unmarked.contains_key(&(1, 2, message)));
        assert!(!marks.gateway.contains_key(&(1, 2, message)));
        assert_eq!(marks.gateway.len(), 0);
    }
}
