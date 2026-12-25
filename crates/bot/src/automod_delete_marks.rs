//! In-memory marks tying automod REST deletes to later gateway delete logs.

use crate::db::guild_data::MessageSnapshot;
use parking_lot::Mutex;
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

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
    entries: HashMap<MarkKey, AutomodDeleteMark>,
    by_message: HashMap<MessageTarget, Vec<MarkKey>>,
    gateway: HashMap<MessageTarget, MessageGatewayState>,
    // Incidents own later echoes while pending and for a bounded time after delivery.
    cleanup_receipts: HashSet<MessageTarget>,
    cleanup_expiry: VecDeque<(Instant, MessageTarget)>,
    /// Pending ids kept in a bulk transcript, keyed until delivery settles.
    bulk_logs: HashMap<MessageTarget, BulkLogState>,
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
            if deadline > now {
                break;
            }
            self.bulk_expiry.pop_front();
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
    pub(crate) fn contains(&self, guild: u64, channel: u64, message: u64) -> bool {
        self.mark_keys_for_message(guild, channel, message)
            .iter()
            .any(|key| self.entries.contains_key(key))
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
mod tests {
    use super::*;
    use std::sync::OnceLock;

    const WALL_MS: i64 = 1_000_000;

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
}
