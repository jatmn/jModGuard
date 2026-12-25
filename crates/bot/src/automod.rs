//! Automod engine: sliding-window state per (guild, user) with per-rule
//! strike buckets, 6 generic detection rules with per-rule action escalation,
//! whitelists, and dry-run mode.
//!
//! Buckets are pruned on a timer, and velocity history is bounded by time and
//! count. Lookups are O(1) per message (per-user bucket), never a scan of all
//! tracked users.

use dashmap::DashMap;
use jmodguard::custom_rules::word_tokens;
use parking_lot::Mutex;
use regex::Regex;
use serenity::client::Context;
use serenity::model::guild::Member;
use serenity::model::id::{ChannelId, GuildId, MessageId, UserId};
use serenity::model::prelude::Timestamp;
use std::cell::{LazyCell, OnceCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::time::Instant as AutomodInstant;

use crate::db::guild_data::CaseOutcome;
use crate::normalize;
use crate::state::{BadwordMatcher, BotState, CachedGuildConfig};
use crate::types::{ActionDef, RULE_IDS, RuleDef};
use crate::{db, logging};

mod channel_reply;

pub struct AutomodEngine {
    /// (guild, user) -> window history and per-rule strike buckets
    state: DashMap<(u64, u64), AuthorState>,
    member_joins: DashMap<(u64, u64), Instant>,
    pub(crate) onboarding_matches: crate::onboarding_trap::RecentMatches,
    last_prune: Mutex<AutomodInstant>,
    replies: channel_reply::Replies,
}

#[derive(Default)]
struct AuthorState {
    /// Strike ladders keyed by (rule, dry-run). Dry-run strikes are simulated,
    /// so each mode keeps its own ladder: simulated strikes never use up live
    /// escalation, and live strikes never count toward dry-run.
    rules: HashMap<(&'static str, bool), RuleState>,
    // Normal traffic keeps the velocity window alive without refreshing strikes.
    velocity_events: VecDeque<AutomodInstant>,
    // Mention observations are detection history shared across live and dry-run.
    mention_events: VecDeque<MentionEvent>,
}

/// Bounded per-author mention history cap. Retaining exact timestamps for up to
/// 4096 distinct observations inside `STRIKE_RETENTION` (600s) preserves exact
/// sliding-window cutoffs across every realistic threshold while capping memory
/// per author (~96 KiB worst case; 0 bytes for normal users).
const MAX_MENTION_EVENTS: usize = 4096;

#[derive(Clone, Copy)]
struct MentionEvent {
    at: AutomodInstant,
    count: usize,
}

impl AuthorState {
    /// Records mention counts from a message containing at least one mention
    /// and returns whether the author's total mentions in `window` exceed the
    /// configured limit.
    fn record_mentions(&mut self, rule: &RuleDef, count: usize, now: AutomodInstant) -> bool {
        if count == 0 {
            return false;
        }
        let now = self
            .mention_events
            .back()
            .map_or(now, |back| back.at.max(now));
        while self
            .mention_events
            .front()
            .is_some_and(|e| now.duration_since(e.at) >= STRIKE_RETENTION)
        {
            self.mention_events.pop_front();
        }
        if let Some(back) = self.mention_events.back_mut()
            && back.at == now
        {
            back.count = back.count.saturating_add(count);
        } else {
            if self.mention_events.len() == MAX_MENTION_EVENTS {
                self.mention_events.pop_front();
            }
            self.mention_events
                .push_back(MentionEvent { at: now, count });
        }
        self.mentions_over_limit(rule, 0, now)
    }

    /// Returns whether `current_mentions` plus recorded in-window mention
    /// observations exceed `rule`'s limit.
    fn mentions_over_limit(
        &self,
        rule: &RuleDef,
        current_mentions: usize,
        now: AutomodInstant,
    ) -> bool {
        let window = Duration::from_secs(
            param_u64(rule, "window_secs", 10).clamp(1, crate::types::AUTOMOD_WINDOW_MAX_SECS),
        );
        let max_total = param_u64(rule, "max_mentions_in_window", 5) as usize;
        let total: usize = self
            .mention_events
            .iter()
            .filter(|e| now.duration_since(e.at) < window)
            .map(|e| e.count)
            .fold(current_mentions, usize::saturating_add);
        total > max_total
    }

    /// Records a message at its arrival time. Evaluations can finish out of
    /// arrival order, so the history stays sorted rather than clamping a late
    /// message forward.
    fn record_velocity(&mut self, rule: &RuleDef, arrived: AutomodInstant) -> bool {
        // Retain enough history for the highest supported threshold so a
        // config update can raise the threshold without losing observations.
        if self.velocity_events.len() == crate::types::AUTOMOD_VELOCITY_MAX_MESSAGES + 1 {
            if self
                .velocity_events
                .front()
                .is_some_and(|oldest| arrived < *oldest)
            {
                // Delayed behind the whole retained history: too old to count.
                return false;
            }
            self.velocity_events.pop_front();
        }
        let index = self.velocity_events.partition_point(|at| *at <= arrived);
        self.velocity_events.insert(index, arrived);
        // Each message is judged on the messages that arrived before it, so a
        // strike always lands on a message that is itself over the limit. If
        // an earlier arrival is evaluated after a later one, the later
        // message's strike can be missed, but none is charged to the wrong one.
        self.velocity_over_limit(rule, index)
    }

    /// Counts the messages that arrived in the window ending at the message at
    /// `index`, including it. If the (max + 1)th of them is still inside the
    /// window, the rule is over its limit. Legacy thresholds above the
    /// supported limit have no such observation.
    fn velocity_over_limit(&self, rule: &RuleDef, index: usize) -> bool {
        let max = crate::types::velocity_max_messages(&rule.params);
        let window = velocity_window(rule);
        let arrived = self.velocity_events[index];
        usize::try_from(max)
            .ok()
            .and_then(|max| index.checked_sub(max))
            .and_then(|first| self.velocity_events.get(first))
            .is_some_and(|first| arrived.duration_since(*first) < window)
    }
}

fn velocity_window(rule: &RuleDef) -> Duration {
    Duration::from_secs(crate::types::velocity_window_secs(&rule.params))
}

#[derive(Default)]
struct RuleState {
    strikes: u32,
    fired: ThresholdReservations,
    last_velocity_fallback_delete: Option<AutomodInstant>,
    last_event: Option<AutomodInstant>,
}

/// Reservation is independent of whether the selected Discord action runs.
#[derive(Default)]
struct ThresholdReservations(HashMap<u32, String>);

#[derive(Clone, Copy, PartialEq, Eq)]
enum ThresholdState {
    Available,
    Reserved,
}

impl ThresholdReservations {
    fn state(&self, threshold: u32) -> ThresholdState {
        if self.0.contains_key(&threshold) {
            ThresholdState::Reserved
        } else {
            ThresholdState::Available
        }
    }

    fn reserve(&mut self, step: &ActionDef) {
        self.0.insert(step.at, step.action.clone());
    }

    fn reserved_for(&self, step: &ActionDef) -> bool {
        self.0.get(&step.at) == Some(&step.action)
    }

    fn release(&mut self, threshold: u32) {
        self.0.remove(&threshold);
    }
}

#[derive(PartialEq, Eq)]
enum RuleRetention {
    Retained,
    Expired,
}

/// Strike state lives for 10 minutes after the last strike. Cleanup and
/// strike recording both apply this, so expiry never waits for a cleanup tick.
const STRIKE_RETENTION: Duration = Duration::from_secs(crate::types::AUTOMOD_WINDOW_MAX_SECS);
const VELOCITY_FALLBACK_DELETE_INTERVAL: Duration = Duration::from_secs(1);

impl RuleState {
    fn velocity_fallback_available(&self, step: &ActionDef, now: AutomodInstant) -> bool {
        self.fired.reserved_for(step)
            && self
                .last_velocity_fallback_delete
                .is_none_or(|last| now.duration_since(last) >= VELOCITY_FALLBACK_DELETE_INTERVAL)
    }

    /// Starts a new ladder when the previous one expired.
    fn record_strike(&mut self, now: AutomodInstant) -> u32 {
        // Events never postdate the last strike, so it alone decides expiry.
        if self
            .last_event
            .is_some_and(|last| now.duration_since(last) >= STRIKE_RETENTION)
        {
            *self = RuleState::default();
        }
        self.strikes += 1;
        // Concurrent evaluations can record strikes out of clock order; the
        // retention deadline never moves backwards.
        self.last_event = Some(self.last_event.map_or(now, |last| last.max(now)));
        self.strikes
    }

    fn prune(&mut self, now: AutomodInstant, keep: Duration) -> RuleRetention {
        if self
            .last_event
            .is_some_and(|t| now.duration_since(t) < keep)
        {
            RuleRetention::Retained
        } else {
            RuleRetention::Expired
        }
    }
}

/// Everything the engine needs to know about an incoming message.
pub struct MsgCtx<'a> {
    pub guild_id: u64,
    pub message_id: u64,
    pub channel_id: u64,
    pub author_id: u64,
    pub content: &'a str,
    pub attachment_count: usize,
    pub sticker_count: usize,
    pub everyone_mentions: usize,
    pub here_mentions: usize,
    pub role_mentions: usize,
    pub joined_secs_ago: Option<u64>,
    pub account_age_days: Option<u64>,
    pub member_roles: &'a [u64],
    pub is_moderator: bool,
    pub can_mention_everyone: bool,
    /// Set when the channel, active thread, or thread parent was not cached.
    /// The everyone-attempt rule still matches. Kick and ban are withheld.
    pub mention_permission_unknown: bool,
    /// When the bot received the message, before any configuration read.
    /// Velocity counts by it; callers without one use the evaluation time.
    pub received: Option<AutomodInstant>,
}

type WordForms<'a> = (HashSet<&'a str>, HashSet<&'a str>);

struct MessageText<'a> {
    raw: &'a str,
    normalized: OnceCell<String>,
    compact: OnceCell<String>,
}

impl<'a> MessageText<'a> {
    fn new(raw: &'a str) -> Self {
        Self {
            raw,
            normalized: OnceCell::new(),
            compact: OnceCell::new(),
        }
    }

    fn normalized(&self) -> &str {
        // Pure ASCII without uppercase or leetspeak bytes is already normalized.
        if self.raw.bytes().all(|b| {
            b.is_ascii()
                && !matches!(
                    b,
                    b'A'..=b'Z' | b'0'..=b'9' | b'!' | b'@' | b'$' | b'+' | b'|'
                )
        }) {
            return self.raw;
        }
        self.normalized
            .get_or_init(|| normalize::normalize_lenient(self.raw))
    }

    fn compact(&self) -> &str {
        let normalized = self.normalized();
        if !normalized.chars().any(char::is_whitespace) {
            return normalized;
        }
        self.compact
            .get_or_init(|| normalize::compact_normalized(normalized))
    }

    fn matches_pattern(&self, pattern: &Regex) -> bool {
        if pattern.is_match(self.raw) {
            return true;
        }
        let normalized = self.normalized();
        if normalized != self.raw && pattern.is_match(normalized) {
            return true;
        }
        let compact = self.compact();
        compact != normalized && pattern.is_match(compact)
    }

    fn matches_badword(&self, patterns: &BadwordMatcher) -> bool {
        if patterns.is_empty() {
            return false;
        }
        // Check raw text across all patterns in one pass first so raw matches
        // skip Unicode normalization and space compaction completely.
        if patterns.is_match(self.raw) {
            return true;
        }
        let normalized = self.normalized();
        if normalized != self.raw && patterns.is_match(normalized) {
            return true;
        }
        let compact = self.compact();
        compact != normalized && patterns.is_match(compact)
    }

    fn matches_known_spam(&self, cfg: &CachedGuildConfig) -> bool {
        cfg.known_spam
            .matches_lazy_forms(self.raw, || self.normalized(), || self.compact())
    }

    fn word_forms<'b>(&'b self, lowercase: &'b str) -> WordForms<'b> {
        (word_tokens(lowercase), word_tokens(self.normalized()))
    }

    fn matches_custom_text<'b>(
        &self,
        cfg: &CachedGuildConfig,
        rule_id: &str,
        kind: &str,
        words: impl FnOnce() -> &'b WordForms<'b>,
    ) -> bool {
        match kind {
            "pattern" => cfg
                .custom_patterns
                .get(rule_id)
                .is_some_and(|pattern| self.matches_pattern(pattern)),
            "word" => cfg.custom_words.get(rule_id).is_some_and(|dictionary| {
                let (literal, normalized) = words();
                dictionary.matches(literal, normalized)
            }),
            _ => false,
        }
    }
}

/// A rule fired and an action decided (highest severity across rules wins).
pub struct PendingAction {
    pub rule_id: String,
    pub rule_name: String,
    pub action: ActionDef,
    pub strikes: u32,
    pub evidence: serde_json::Value,
    /// Original input for badword, pattern and word rechecks. The case excerpt can be truncated.
    pub(crate) match_content: Option<String>,
    /// The winning action is an everyone-attempt whose channel permission
    /// could not be resolved. Kick and ban delete the message and stop.
    pub mention_permission_unknown: bool,
    /// The rule as it was when the message matched. Built-in rules can fall
    /// back to these dry-run and exemption settings if configuration is
    /// unavailable. Message deletes and replies require current settings,
    /// and unavailable configuration withholds kicks and bans. Custom rules
    /// snapshot the ordered action plan here and require live configuration.
    pub matched_rule: Option<RuleDef>,
    /// Whether the rule was in dry-run when this action was selected. Its
    /// strike ladder belongs to that mode, so execution never runs it live.
    pub dry_run: bool,
}

impl PendingAction {
    pub fn from_custom(
        rule_id: &str,
        rule: &RuleDef,
        primary: &ActionDef,
        evidence: serde_json::Value,
        mention_permission_unknown: bool,
    ) -> Self {
        Self {
            rule_id: rule_id.to_owned(),
            rule_name: rule.name.clone(),
            action: primary.clone(),
            strikes: 1,
            evidence,
            match_content: None,
            mention_permission_unknown,
            matched_rule: Some(rule.clone()),
            dry_run: rule.dry_run,
        }
    }

    fn actions(&self) -> &[ActionDef] {
        if jmodguard::custom_rules::is_custom_id(&self.rule_id)
            && let Some(rule) = &self.matched_rule
        {
            &rule.actions
        } else {
            std::slice::from_ref(&self.action)
        }
    }

    fn known_spam_matches(&self, cfg: &CachedGuildConfig) -> bool {
        self.evidence["content"]
            .as_str()
            .is_some_and(|raw| MessageText::new(raw).matches_known_spam(cfg))
    }
}

static URL_RE: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:https?://|www\.)[^\s<>]+|(?:discord\.gg|discord(?:app)?\.com/invite)/[^\s<>]+",
    )
    .expect("valid constant URL regex")
});

static INVITE_RE: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
    Regex::new(r"(?i)(?:discord\.gg/|discord(?:app)?\.com/invite/)([a-z0-9-]+)")
        .expect("valid constant invite regex")
});

impl Default for AutomodEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl AutomodEngine {
    pub fn new() -> Self {
        Self {
            state: DashMap::with_shard_amount(16),
            member_joins: DashMap::with_shard_amount(8),
            onboarding_matches: Default::default(),
            last_prune: Mutex::new(AutomodInstant::now()),
            replies: channel_reply::Replies::default(),
        }
    }

    pub fn member_joined(&self, guild: u64, user: u64) {
        self.member_joins.insert((guild, user), Instant::now());
    }

    pub fn member_joined_at(&self, guild: u64, user: u64) -> Option<Instant> {
        self.member_joins.get(&(guild, user)).map(|e| *e.value())
    }

    /// `evaluate` marks a strike fired before Discord runs. Release it only
    /// when this process did not attempt the ban, so a later message can try
    /// again. A retention-marker failure still bans and must not release.
    pub fn release_fired(&self, guild: u64, user: u64, rule_id: &str, dry_run: bool, at: u32) {
        let Some(mut bucket) = self.state.get_mut(&(guild, user)) else {
            return;
        };
        let Some(rule_id) = RULE_IDS.into_iter().find(|id| *id == rule_id) else {
            return;
        };
        if let Some(state) = bucket.rules.get_mut(&(rule_id, dry_run)) {
            state.fired.release(at);
        }
    }

    /// Removes stale state. Runs on a timer from the cleanup task.
    pub fn prune(&self) {
        let now = AutomodInstant::now();
        let keep = STRIKE_RETENTION;
        self.state.retain(|_, bucket| {
            bucket
                .rules
                .retain(|_, s| s.prune(now, keep) == RuleRetention::Retained);
            while bucket
                .velocity_events
                .front()
                .is_some_and(|at| now.duration_since(*at) >= keep)
            {
                bucket.velocity_events.pop_front();
            }
            if bucket.velocity_events.is_empty() {
                bucket.velocity_events = VecDeque::new();
            }
            while bucket
                .mention_events
                .front()
                .is_some_and(|e| now.duration_since(e.at) >= keep)
            {
                bucket.mention_events.pop_front();
            }
            if bucket.mention_events.is_empty() {
                bucket.mention_events = VecDeque::new();
            }
            !bucket.rules.is_empty()
                || !bucket.velocity_events.is_empty()
                || !bucket.mention_events.is_empty()
        });
        let joined_now = Instant::now();
        self.member_joins
            .retain(|_, t| joined_now.duration_since(*t) < Duration::from_secs(24 * 3600));
        if self.state.capacity() > self.state.len().saturating_mul(4).max(64) {
            self.state.shrink_to_fit();
        }
        if self.member_joins.capacity() > self.member_joins.len().saturating_mul(4).max(64) {
            self.member_joins.shrink_to_fit();
        }
        self.onboarding_matches.prune();
        self.replies.prune(now);
        *self.last_prune.lock() = now;
    }

    /// Cheap periodic prune: only runs at most once a minute.
    pub fn maybe_prune(&self) {
        let Some(last) = self.last_prune.try_lock() else {
            return;
        };
        if last.elapsed() <= Duration::from_secs(60) {
            return;
        }
        drop(last);
        self.prune();
    }

    /// Evaluates all enabled rules for a message. Returns the pending action
    pub fn evaluate(&self, cfg: &CachedGuildConfig, ctx: &MsgCtx<'_>) -> Option<PendingAction> {
        let now = AutomodInstant::now();
        // Only velocity counts by arrival; other windows and strikes keep the
        // evaluation clock, which never runs backwards for one author.
        let arrived = ctx.received.unwrap_or(now);
        let text = MessageText::new(ctx.content);
        let literal = LazyCell::new(|| ctx.content.to_lowercase());
        let message_words = LazyCell::new(|| text.word_forms(&literal));
        let has_url = LazyCell::new(|| URL_RE.is_match(ctx.content));
        let has_invite = LazyCell::new(|| INVITE_RE.is_match(ctx.content));

        enum CandidateReservation {
            None,
            BuiltinThreshold {
                rule_id: &'static str,
                dry_run: bool,
                step: ActionDef,
            },
            VelocityFallback {
                dry_run: bool,
                step: ActionDef,
            },
        }

        let mut candidates: Vec<(PendingAction, CandidateReservation)> = Vec::new();
        for rule_id in RULE_IDS {
            let Some(rule) = cfg.rules.get(rule_id) else {
                continue;
            };
            if !rule.enabled {
                continue;
            }
            if jmodguard::custom_rules::rule_scope_skips(
                rule,
                ctx.author_id,
                ctx.channel_id,
                ctx.member_roles,
                ctx.is_moderator,
                true,
            ) {
                continue;
            }

            let triggered = match rule_id {
                // Mention spam observes every message with >= 1 mention under
                // the strike bucket lock so sub-threshold bursts accumulate.
                "mention_spam" => ctx.everyone_mentions + ctx.here_mentions + ctx.role_mentions > 0,
                // Exact-image observations have a separate bounded log-only path.
                "attachment_flood" => false,
                "repeat_text" => false,
                "new_member_url" => {
                    ctx.joined_secs_ago
                        .map(|s| s <= param_u64(rule, "grace_secs", 120))
                        .unwrap_or(false)
                        && (*has_url || *has_invite)
                }
                "badword" => text.matches_badword(&cfg.regexes),
                "known_spam" => text.matches_known_spam(cfg),
                "invite" => *has_invite && !self.invite_allowed(rule, ctx.content),
                // Velocity observes each eligible message under the strike bucket lock.
                "velocity" => true,
                "account_age" => ctx
                    .account_age_days
                    .map(|d| d < param_u64(rule, "min_age_days", 3))
                    .unwrap_or(false),
                _ => false,
            };

            if !triggered {
                continue;
            }

            if rule_id == "known_spam" {
                let pending = PendingAction {
                    rule_id: rule_id.into(),
                    rule_name: rule.name.clone(),
                    action: jmodguard::known_spam::action(),
                    strikes: 1,
                    mention_permission_unknown: false,
                    evidence: serde_json::json!({ "content": ctx.content,
                        "channel_id": ctx.channel_id, "message_id": ctx.message_id }),
                    match_content: None,
                    matched_rule: Some(rule.clone()),
                    dry_run: rule.dry_run,
                };
                // This list promises the same fixed one-hour action even when
                // another detector would also ban with a different window.
                if !rule.dry_run {
                    return Some(pending);
                }
                // A dry-run match is only logged, so it must not stop a live
                // rule from acting on the same message.
                candidates.push((pending, CandidateReservation::None));
                continue;
            }

            let mut bucket = self.state.entry((ctx.guild_id, ctx.author_id)).or_default();
            if rule_id == "mention_spam" {
                // Capture the mention timestamp inside the per-author bucket
                // guard so concurrent evaluations record events in strictly
                // non-decreasing order.
                let mention_now = AutomodInstant::now();
                if !bucket.record_mentions(
                    rule,
                    ctx.everyone_mentions + ctx.here_mentions + ctx.role_mentions,
                    mention_now,
                ) {
                    continue;
                }
            }
            if rule_id == "velocity" && !bucket.record_velocity(rule, arrived) {
                continue;
            }
            let state = bucket.rules.entry((rule_id, rule.dry_run)).or_default();
            let strikes = state.record_strike(now);
            let Some(step) = rule.action_for_strike(strikes) else {
                continue;
            };
            let mut fallback_step = None;
            let action = if state.fired.state(step.at) == ThresholdState::Available {
                step.clone()
            } else {
                // Keep deliberate log/warn-only terminal steps and gaps in the ladder.
                if rule_id != "velocity"
                    || !matches!(step.action.as_str(), "delete" | "timeout" | "kick" | "ban")
                    || rule.actions.iter().any(|action| action.at > step.at)
                    || !state.velocity_fallback_available(step, AutomodInstant::now())
                {
                    continue;
                }
                fallback_step = Some(step);
                ActionDef {
                    at: step.at,
                    action: "delete".into(),
                    duration_minutes: 0,
                    delete_days: 0,
                    purge_last_hour: false,
                    reason: "Message velocity".into(),
                }
            };

            let pending = PendingAction {
                rule_id: rule_id.to_string(),
                rule_name: rule.name.clone(),
                action,
                strikes,
                mention_permission_unknown: false,
                evidence: serde_json::json!({
                    "content": truncate(ctx.content, 2000),
                    "channel_id": ctx.channel_id,
                    "message_id": ctx.message_id,
                    "attachments": ctx.attachment_count,
                    "mentions": ctx.everyone_mentions + ctx.here_mentions + ctx.role_mentions,
                }),
                match_content: (rule_id == "badword").then(|| ctx.content.to_owned()),
                matched_rule: Some(rule.clone()),
                dry_run: rule.dry_run,
            };
            let reservation = if let Some(step) = fallback_step {
                CandidateReservation::VelocityFallback {
                    dry_run: pending.dry_run,
                    step: step.clone(),
                }
            } else {
                CandidateReservation::BuiltinThreshold {
                    rule_id,
                    dry_run: rule.dry_run,
                    step: step.clone(),
                }
            };
            candidates.push((pending, reservation));
        }

        let mut best_custom: Option<PendingAction> = None;
        for (rule_id, rule) in &cfg.rules {
            if !jmodguard::custom_rules::is_custom_id(rule_id) || !rule.enabled {
                continue;
            }
            if jmodguard::custom_rules::rule_scope_skips(
                rule,
                ctx.author_id,
                ctx.channel_id,
                ctx.member_roles,
                ctx.is_moderator,
                true,
            ) {
                continue;
            }
            let kind = rule
                .params
                .get("kind")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let triggered = match kind {
                "pattern" | "word" => {
                    text.matches_custom_text(cfg, rule_id, kind, || &message_words)
                }
                "channel_content" => {
                    use jmodguard::custom_rules::{channel_link_blocked, content_toggle};
                    (content_toggle(rule, "attachments") && ctx.attachment_count > 0)
                        || (content_toggle(rule, "stickers") && ctx.sticker_count > 0)
                        || (*has_url
                            && URL_RE
                                .find_iter(ctx.content)
                                .any(|m| channel_link_blocked(rule, m.as_str())))
                }
                "everyone_attempt" => {
                    !ctx.can_mention_everyone
                        && jmodguard::custom_rules::everyone_attempt_matches(
                            ctx.content,
                            ctx.everyone_mentions > 0,
                        )
                }
                "honeypot_role" => false,
                _ => false,
            };
            if !triggered {
                continue;
            }
            let Some(action) = jmodguard::custom_rules::primary_custom_action(rule) else {
                continue;
            };
            let mut pending = PendingAction::from_custom(
                rule_id,
                rule,
                action,
                serde_json::json!({
                    "content": truncate(ctx.content, 2000),
                    "channel_id": ctx.channel_id,
                    "message_id": ctx.message_id,
                    "attachments": ctx.attachment_count,
                    "stickers": ctx.sticker_count,
                }),
                kind == "everyone_attempt" && ctx.mention_permission_unknown,
            );
            if matches!(kind, "pattern" | "word") {
                pending.match_content = Some(ctx.content.to_owned());
            }
            if is_more_severe(&pending, best_custom.as_ref()) {
                best_custom = Some(pending);
            }
        }
        if let Some(custom) = best_custom {
            candidates.push((custom, CandidateReservation::None));
        }

        // Stable descending sort preserves RULE_IDS tie-breaking (including
        // velocity fallback winning ties with later rules) and built-in
        // precedence over equal-severity custom rules, while falling back to
        // the next highest-ranked eligible candidate if a concurrent evaluation
        // already reserved the top candidate's threshold or cooldown.
        candidates.sort_by(|(a, _), (b, _)| {
            (
                !b.dry_run,
                jmodguard::custom_rules::action_rank(&b.action.action),
            )
                .cmp(&(
                    !a.dry_run,
                    jmodguard::custom_rules::action_rank(&a.action.action),
                ))
        });

        for (pending, reservation) in candidates {
            let reserved = match reservation {
                CandidateReservation::None => true,
                CandidateReservation::BuiltinThreshold {
                    rule_id,
                    dry_run,
                    step,
                } => self.reserve_fired((ctx.guild_id, ctx.author_id), rule_id, dry_run, &step),
                CandidateReservation::VelocityFallback { dry_run, step } => {
                    self.reserve_velocity_fallback((ctx.guild_id, ctx.author_id), dry_run, &step)
                }
            };
            if reserved {
                return Some(pending);
            }
        }
        None
    }

    fn reserve_fired(
        &self,
        key: (u64, u64),
        rule_id: &'static str,
        dry_run: bool,
        step: &ActionDef,
    ) -> bool {
        let Some(mut bucket) = self.state.get_mut(&key) else {
            return false;
        };
        let Some(state) = bucket.rules.get_mut(&(rule_id, dry_run)) else {
            return false;
        };
        if state.fired.state(step.at) != ThresholdState::Available {
            return false;
        }
        state.fired.reserve(step);
        true
    }

    fn reserve_velocity_fallback(&self, key: (u64, u64), dry_run: bool, step: &ActionDef) -> bool {
        let Some(mut bucket) = self.state.get_mut(&key) else {
            return false;
        };
        let Some(state) = bucket.rules.get_mut(&("velocity", dry_run)) else {
            return false;
        };
        let now = AutomodInstant::now();
        if !state.velocity_fallback_available(step, now) {
            return false;
        }
        state.last_velocity_fallback_delete = Some(now);
        true
    }

    /// Returns true only when `content` contains at least one invite link and
    /// every invite code in `content` is explicitly allowlisted.
    fn invite_allowed(&self, rule: &RuleDef, content: &str) -> bool {
        let Some(allow) = rule
            .params
            .get("allowlist_codes")
            .and_then(serde_json::Value::as_array)
        else {
            return false;
        };
        if allow.is_empty() || !allow.iter().all(serde_json::Value::is_string) {
            return false;
        }
        let mut saw_invite = false;
        for capture in INVITE_RE.captures_iter(content) {
            saw_invite = true;
            let allowed = capture
                .get(1)
                .is_some_and(|m| allow.iter().any(|a| a.as_str() == Some(m.as_str())));
            if !allowed {
                return false;
            }
        }
        saw_invite
    }
}

// ---------------------------------------------------------------------------
// action execution
// ---------------------------------------------------------------------------

/// A live action outranks any dry-run one, so testing a rule in dry-run never
/// displaces another rule's enforcement on the same message.
fn is_more_severe(cand: &PendingAction, best: Option<&PendingAction>) -> bool {
    use jmodguard::custom_rules::action_rank;
    best.is_none_or(|b| {
        (!cand.dry_run, action_rank(&cand.action.action))
            > (!b.dry_run, action_rank(&b.action.action))
    })
}

fn param_u64(rule: &RuleDef, key: &str, default: u64) -> u64 {
    rule.params
        .get(key)
        .and_then(|v| v.as_u64())
        .unwrap_or(default)
}

fn truncate(s: &str, max: usize) -> String {
    let (prefix, fit) = jmodguard::scalars::clip(s, max);
    if fit == jmodguard::scalars::ScalarFit::Under {
        return prefix.to_owned();
    }
    let mut out = String::with_capacity(prefix.len() + '…'.len_utf8());
    out.push_str(prefix);
    out.push('…');
    out
}

pub(crate) fn automod_delete_target(guild: u64, channel: u64) -> crate::discord::DiscordRestTarget {
    crate::discord::DiscordRestTarget::AutomodDelete { guild, channel }
}

fn automod_member_target(
    guild: u64,
    user: u64,
    action: &str,
) -> Option<crate::discord::DiscordRestTarget> {
    crate::discord::AutomodRestAction::from_action(action).map(|kind| {
        crate::discord::DiscordRestTarget::AutomodMember {
            guild,
            user,
            action: kind,
        }
    })
}

pub(crate) struct SweepDeleteDispatch<'a> {
    pub deadline: AutomodInstant,
    pub audit_reason: &'a str,
    pub log_http: &'a Arc<serenity::http::Http>,
    pub admit: &'a (dyn Fn() -> bool + Sync),
    pub refresh: &'a SweepDeleteRefresh<'a>,
}

pub(crate) type SweepDeleteRefresh<'a> =
    dyn Fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + 'a>> + Sync + 'a;

pub(crate) async fn automod_try_delete_message(
    app: &std::sync::Arc<BotState>,
    http: &serenity::http::Http,
    ctx: logging::AutomodDeleteContext<'_>,
    cleanup: Option<&logging::Cleanup<'_>>,
    sweep_dispatch: Option<SweepDeleteDispatch<'_>>,
) -> Option<CaseOutcome> {
    use crate::discord::{
        DeleteDispatch, DiscordCall, delete_before_dispatch_deadline, race_discord_call,
    };

    let logging::AutomodDeleteContext {
        guild_id,
        channel,
        message,
        rule_id,
        rule_name,
        reason,
    } = ctx;

    let target = automod_delete_target(guild_id, channel);
    if app
        .remembered_discord_targets
        .blocked(target, Instant::now())
    {
        if let Some(cleanup) = cleanup {
            cleanup.failed(channel, message, "delete destination unavailable");
        }
        return None;
    }
    let prepared = app
        .automod_delete_marks
        .prepare_delete(guild_id, channel, message, rule_id, rule_name, reason);
    let delete_attempt = prepared.attempt;
    let recovery = app
        .remembered_discord_targets
        .capture_recovery_epoch(target);
    let dispatched = if let Some(sweep) = &sweep_dispatch {
        match race_discord_call(
            &app.activation,
            delete_before_dispatch_deadline(
                app,
                http,
                serenity::http::Route::ChannelMessage {
                    channel_id: channel.into(),
                    message_id: message.into(),
                },
                sweep.audit_reason,
                sweep.deadline,
                || {
                    (sweep.admit)()
                        && !app
                            .remembered_discord_targets
                            .blocked(target, Instant::now())
                },
                sweep.refresh,
            ),
        )
        .await
        {
            DiscordCall::Finished(dispatched) => dispatched,
            DiscordCall::Cancelled => DeleteDispatch::Uncertain,
        }
    } else {
        match tokio::time::timeout(
            Duration::from_secs(10),
            race_discord_call(
                &app.activation,
                http.delete_message(channel.into(), message.into(), None),
            ),
        )
        .await
        {
            Ok(DiscordCall::Finished(result)) => DeleteDispatch::Finished(result),
            Ok(DiscordCall::Cancelled) | Err(_) => DeleteDispatch::Uncertain,
        }
    };
    match dispatched {
        DeleteDispatch::Finished(Ok(())) => {
            app.recent_messages.forget(guild_id, channel, message);
            let grouped = match cleanup {
                Some(cleanup) => {
                    cleanup
                        .deleted(app, channel, message, prepared, false)
                        .await
                }
                None => false,
            };
            if !grouped {
                if let Some(sweep) = sweep_dispatch {
                    logging::spawn_prepared_automod_delete(
                        Arc::clone(app),
                        Arc::clone(sweep.log_http),
                        prepared,
                        logging::OwnedAutomodDeleteContext {
                            guild_id,
                            channel,
                            message,
                            rule_id: rule_id.to_owned(),
                            rule_name: rule_name.to_owned(),
                            reason: reason.to_owned(),
                        },
                    )
                    .await;
                } else {
                    logging::complete_prepared_automod_delete(
                        app,
                        http,
                        &prepared,
                        logging::AutomodDeleteContext {
                            guild_id,
                            channel,
                            message,
                            rule_id,
                            rule_name,
                            reason,
                        },
                    )
                    .await;
                }
            }
            Some(CaseOutcome::Succeeded)
        }
        DeleteDispatch::Unsent | DeleteDispatch::Finished(Err(_)) => {
            let error = if let DeleteDispatch::Finished(Err(error)) = &dispatched {
                Some(error)
            } else {
                None
            };
            if let (Some(cleanup), Some(error)) = (cleanup, error)
                && !crate::discord::http_error_response(error)
                    .is_some_and(|(_, code)| code == 10008)
            {
                cleanup.failed(channel, message, logging::cleanup_delete_failure(error));
            }
            let removal = app.automod_delete_marks.remove_unconfirmed(
                guild_id,
                channel,
                message,
                delete_attempt,
            );
            if let Some(settlement) = removal.released_settlement.as_ref() {
                logging::emit_reconciled_automod_delete(
                    app,
                    http,
                    logging::AutomodDeleteContext {
                        guild_id,
                        channel,
                        message,
                        rule_id: &settlement.rule_id,
                        rule_name: &settlement.rule_name,
                        reason: &settlement.reason,
                    },
                    settlement.retained.as_ref(),
                    settlement.fallback_to_bulk,
                )
                .await;
            }
            if removal.action
                == crate::automod_delete_marks::UnconfirmedMarkRemoval::ReplayPlainDelete
            {
                logging::replay_unconfirmed_plain_delete(
                    app,
                    http,
                    GuildId::new(guild_id),
                    ChannelId::new(channel),
                    MessageId::new(message),
                    &removal,
                )
                .await;
            }
            error.map(|error| {
                app.remembered_discord_targets.remember_rest_rejection(
                    recovery,
                    error,
                    target,
                    Instant::now(),
                );
                crate::cases::classify_discord(Some(error))
            })
        }
        DeleteDispatch::Uncertain => {
            if let Some(cleanup) = cleanup {
                cleanup.failed(channel, message, "delete outcome unknown");
            }
            if let Some(settlement) = app.automod_delete_marks.take_uncertain_gateway_settlement(
                guild_id,
                channel,
                message,
                delete_attempt,
            ) {
                logging::emit_reconciled_automod_delete(
                    app,
                    http,
                    logging::AutomodDeleteContext {
                        guild_id,
                        channel,
                        message,
                        rule_id: &settlement.rule_id,
                        rule_name: &settlement.rule_name,
                        reason: &settlement.reason,
                    },
                    settlement.retained.as_ref(),
                    settlement.fallback_to_bulk,
                )
                .await;
            } else {
                let removal = app.automod_delete_marks.remove_unconfirmed(
                    guild_id,
                    channel,
                    message,
                    delete_attempt,
                );
                if let Some(settlement) = removal.released_settlement.as_ref() {
                    logging::emit_reconciled_automod_delete(
                        app,
                        http,
                        logging::AutomodDeleteContext {
                            guild_id,
                            channel,
                            message,
                            rule_id: &settlement.rule_id,
                            rule_name: &settlement.rule_name,
                            reason: &settlement.reason,
                        },
                        settlement.retained.as_ref(),
                        settlement.fallback_to_bulk,
                    )
                    .await;
                }
                if removal.action
                    == crate::automod_delete_marks::UnconfirmedMarkRemoval::ReplayPlainDelete
                {
                    logging::replay_unconfirmed_plain_delete(
                        app,
                        http,
                        GuildId::new(guild_id),
                        ChannelId::new(channel),
                        MessageId::new(message),
                        &removal,
                    )
                    .await;
                }
            }
            Some(CaseOutcome::Uncertain)
        }
    }
}

pub(crate) fn automod_member_blocked(app: &BotState, guild: u64, user: u64, action: &str) -> bool {
    automod_member_target(guild, user, action).is_some_and(|target| {
        app.remembered_discord_targets
            .blocked(target, Instant::now())
    })
}

fn automod_remember_member_failure(
    app: &BotState,
    since: crate::discord::RecoveryEpoch,
    guild: u64,
    user: u64,
    action: &str,
    error: &serenity::Error,
) {
    if let Some(target) = automod_member_target(guild, user, action) {
        app.remembered_discord_targets.remember_rest_rejection(
            since,
            error,
            target,
            Instant::now(),
        );
    }
}

pub(crate) fn capture_kick_recovery(
    app: &BotState,
    guild_id: GuildId,
    user_id: serenity::all::UserId,
) -> impl FnOnce(&serenity::Error) + '_ {
    let guild = guild_id.get();
    let user = user_id.get();
    let recovery = automod_member_target(guild, user, "kick").map(|target| {
        app.remembered_discord_targets
            .capture_recovery_epoch(target)
    });
    move |error| {
        if let Some(recovery) = recovery {
            automod_remember_member_failure(app, recovery, guild, user, "kick", error);
        }
    }
}

async fn kick_with_recovery(
    app: &BotState,
    http: &serenity::http::Http,
    guild_id: GuildId,
    member: &Member,
    reason: &str,
) -> Option<serenity::Error> {
    let remember = capture_kick_recovery(app, guild_id, member.user.id);
    let result = member.kick_with_reason(http, reason).await;
    if let Err(error) = &result {
        remember(error);
    }
    result.err()
}

pub(crate) fn action_vars(
    target: &serenity::model::user::User,
    display_name: &str,
    rule_name: &str,
    rule: &ActionDef,
    strikes: u32,
    msg_channel: Option<u64>,
) -> (std::collections::BTreeMap<String, String>, String) {
    let mut vars = crate::templates::user_vars(target.id.get(), &target.name, display_name);
    if let Some(channel) = msg_channel {
        vars.insert("source_channel_id".into(), channel.to_string());
    }
    vars.insert("rule".into(), rule_name.to_owned());
    vars.insert("action".into(), rule.action.clone());
    vars.insert("strikes".into(), strikes.to_string());
    vars.insert("time".into(), chrono::Utc::now().to_rfc3339());
    let rendered_reason = crate::templates::render(&rule.reason, &vars);
    let reason = jmodguard::ban_reason::without_tag(&rendered_reason).to_owned();
    vars.insert("reason".into(), reason.clone());
    (vars, reason)
}

/// Caller context for [`execute_pending`] and [`execute_pending_with`].
pub struct PendingInvocation<'a> {
    pub guild_id: GuildId,
    pub target: &'a serenity::model::user::User,
    pub provided_member: Option<Member>,
    pub display_name: &'a str,
    pub msg_id: Option<u64>,
    pub msg_channel: Option<u64>,
    pub pending: &'a PendingAction,
}

/// Executes a decided automod action. Returns true if the action entered the
/// live path, even when an execution guard later skips the Discord action.
pub async fn execute_pending(
    app: &Arc<BotState>,
    ctx: &Context,
    invocation: PendingInvocation<'_>,
) -> bool {
    execute_pending_with(app, &ctx.http, ctx.cache.as_ref(), invocation).await
}

/// [`execute_pending`] for a caller that already holds the HTTP client and cache.
#[tracing::instrument(
    name = "bot.automod.execute_pending",
    skip_all,
    fields(
        guild_id = invocation.guild_id.get(),
        target_user_id = invocation.target.id.get(),
        rule_id = %invocation.pending.rule_id,
    )
)]
pub(crate) async fn execute_pending_with(
    app: &Arc<BotState>,
    http: &Arc<serenity::http::Http>,
    cache: &serenity::cache::Cache,
    invocation: PendingInvocation<'_>,
) -> bool {
    let PendingInvocation {
        guild_id,
        target,
        provided_member,
        display_name,
        msg_id,
        msg_channel,
        pending,
    } = invocation;
    let enrollment = crate::cases::capture(app, guild_id.get()).await;
    let loaded = app.configs.get(&app.db, guild_id.get()).await;
    if pending.rule_id == "known_spam" {
        let Ok(cfg) = loaded.as_ref() else {
            return false;
        };
        let Some(current) = cfg.rules.get("known_spam") else {
            return false;
        };
        if !current.enabled || !pending.known_spam_matches(cfg) {
            return false;
        }
        if jmodguard::custom_rules::rule_scope_skips(
            current,
            target.id.get(),
            msg_channel.unwrap_or(0),
            &[],
            false,
            true,
        ) {
            return false;
        }
    }
    let current = loaded
        .as_ref()
        .ok()
        .and_then(|cfg| cfg.rules.get(&pending.rule_id));
    let config_unknown = current.is_none();
    let custom = jmodguard::custom_rules::is_custom_id(&pending.rule_id);
    let settings = if custom {
        current
    } else {
        current.or(pending.matched_rule.as_ref())
    };
    let Some(settings) = settings else {
        tracing::warn!(
            guild_id = guild_id.get(),
            rule_id = pending.rule_id.as_str(),
            "{}",
            if custom {
                jmodguard::custom_rules::CUSTOM_RULE_UNAVAILABLE_WARNING
            } else {
                "rule configuration unavailable; skipping the action"
            }
        );
        return false;
    };
    let media_preset = jmodguard::custom_rules::requires_include_channels(settings)
        || pending
            .matched_rule
            .as_ref()
            .is_some_and(jmodguard::custom_rules::requires_include_channels);
    if media_preset
        && (pending.matched_rule.as_ref() != Some(settings)
            || !preset_scope_allows(settings, target.id, msg_channel, &[], false))
    {
        return false;
    }
    let mut vars = crate::templates::user_vars(target.id.get(), &target.name, display_name);
    if let Some(channel) = msg_channel {
        vars.insert("source_channel_id".into(), channel.to_string());
    }
    vars.insert("rule".into(), pending.rule_name.clone());
    vars.insert("strikes".into(), pending.strikes.to_string());
    vars.insert("time".into(), chrono::Utc::now().to_rfc3339());
    let actions = pending.actions();

    // Either the selection or this configuration check can keep a rule log-only.
    if pending.dry_run || settings.dry_run {
        let summary = actions
            .iter()
            .map(|action| format!("{}: {}", action.action, action.reason))
            .collect::<Vec<_>>()
            .join(", ");
        vars.insert("action".into(), pending.action.action.clone());
        let rendered_reason = crate::templates::render(&pending.action.reason, &vars);
        vars.insert(
            "reason".into(),
            jmodguard::ban_reason::without_tag(&rendered_reason).to_owned(),
        );
        vars.insert("action".into(), format!("[DRY RUN] would {summary}"));
        vars.insert(
            "content".into(),
            pending.evidence["content"]
                .as_str()
                .unwrap_or("")
                .to_owned(),
        );
        logging::emit_to(app, http, guild_id, "automod", vars).await;
        return false;
    }

    let explicit_log = custom && actions.iter().any(|action| action.action == "log");
    let enforces = actions.iter().any(|action| action.action != "log");
    let resolved_member = resolve_rule_member(
        app,
        http,
        cache,
        RuleMemberTarget {
            guild_id,
            user_id: target.id,
            provided: provided_member,
        },
        settings,
        enforces,
    )
    .await;
    let mut preset_dispatch = None;
    if media_preset {
        let Some(dispatch) = recheck_preset(
            app,
            cache,
            guild_id,
            target.id,
            msg_channel,
            pending,
            resolved_member.as_ref().ok().and_then(Option::as_ref),
        )
        .await
        else {
            return false;
        };
        preset_dispatch = Some(dispatch);
    }
    let provided_member = match resolved_member {
        Ok(member) => member,
        Err(RuleExemption::Exempt) => return true,
        Err(RuleExemption::Unknown(reason)) => {
            tracing::warn!(
                guild_id = guild_id.get(),
                user_id = target.id.get(),
                rule_id = pending.rule_id.as_str(),
                reason,
                "automod enforcement skipped"
            );
            if explicit_log || settings.log_automod {
                let skipped = actions
                    .iter()
                    .filter(|action| action.action != "log")
                    .map(|action| format!("{} (skipped)", action.action))
                    .collect::<Vec<_>>()
                    .join(", ");
                vars.insert("action".into(), skipped);
                vars.insert("reason".into(), reason.into());
                vars.insert(
                    "content".into(),
                    pending.evidence["content"].as_str().unwrap_or("").into(),
                );
                logging::emit_to(app, http, guild_id, "automod", vars).await;
            }
            return true;
        }
    };
    let mut earlier_actions = Vec::new();
    let mut earlier_reasons = Vec::new();
    let mut explicit_log_pending = explicit_log;
    let mut has_action_outcome = false;
    for (index, action) in actions.iter().enumerate() {
        // The previous action may have awaited Discord, logging or persistence.
        if media_preset && index != 0 {
            let Some(dispatch) = recheck_preset(
                app,
                cache,
                guild_id,
                target.id,
                msg_channel,
                pending,
                provided_member.as_ref(),
            )
            .await
            else {
                if explicit_log_pending && has_action_outcome {
                    apply_action_outcomes(&mut vars, &earlier_actions, &earlier_reasons, "");
                    emit_action_report(app, http, guild_id, pending, vars).await;
                }
                break;
            };
            preset_dispatch = Some(dispatch);
        }
        let mut vars = vars.clone();
        vars.insert("action".into(), action.action.clone());
        let rendered_reason = crate::templates::render(&action.reason, &vars);
        let reason = jmodguard::ban_reason::without_tag(&rendered_reason).to_owned();
        vars.insert("reason".into(), reason.clone());
        if explicit_log_pending && action.action == "log" {
            apply_action_outcomes(&mut vars, &earlier_actions, &earlier_reasons, &reason);
            emit_action_report(app, http, guild_id, pending, vars).await;
            explicit_log_pending = false;
            continue;
        }
        let outcome = execute_live(
            app,
            http,
            cache,
            LiveExecutionContext {
                guild_id,
                target,
                provided_member: provided_member.as_ref(),
                msg_id,
                msg_channel,
                pending,
                rule: action,
                settings,
                enrollment: enrollment.clone(),
                vars,
                reason: &reason,
                preset_dispatch: preset_dispatch.as_ref(),
                config_unknown,
                log_automod: !explicit_log && settings.log_automod,
                open_case: settings.open_case,
            },
        )
        .await;
        if explicit_log_pending {
            has_action_outcome |= outcome.is_some();
            let (name, status) = match outcome {
                Some((name, CaseOutcome::Succeeded)) => (name, "succeeded"),
                Some((name, CaseOutcome::Failed)) => (name, "failed"),
                Some((name, CaseOutcome::Uncertain)) => (name, "unconfirmed"),
                Some((name, CaseOutcome::Attempted)) => (name, "attempted"),
                None => (action.action.as_str(), "skipped"),
            };
            earlier_actions.push(format!("{name} ({status})"));
            if !reason.is_empty() {
                earlier_reasons.push(format!("{name}: {reason}"));
            }
        }
    }
    true
}

fn apply_action_outcomes(
    vars: &mut std::collections::BTreeMap<String, String>,
    earlier_actions: &[String],
    earlier_reasons: &[String],
    log_reason: &str,
) {
    if !earlier_actions.is_empty() {
        vars.insert("action".into(), earlier_actions.join(", "));
    }
    if !earlier_reasons.is_empty() {
        let mut reason = earlier_reasons.join("; ");
        if !log_reason.is_empty() {
            reason.push_str("; log: ");
            reason.push_str(log_reason);
        }
        vars.insert("reason".into(), reason);
    }
}

async fn emit_action_report(
    app: &Arc<BotState>,
    http: &serenity::http::Http,
    guild_id: GuildId,
    pending: &PendingAction,
    mut vars: std::collections::BTreeMap<String, String>,
) {
    vars.insert(
        "content".into(),
        pending.evidence["content"]
            .as_str()
            .unwrap_or("")
            .to_owned(),
    );
    logging::emit_to(app, http, guild_id, "automod", vars).await;
}

fn preset_scope_allows(
    rule: &RuleDef,
    user_id: UserId,
    channel: Option<u64>,
    roles: &[u64],
    moderator: bool,
) -> bool {
    rule.enabled
        && channel.is_some_and(|channel| {
            rule.include_channels.contains(&channel)
                && !jmodguard::custom_rules::rule_scope_skips(
                    rule,
                    user_id.get(),
                    channel,
                    roles,
                    moderator,
                    true,
                )
        })
}

/// A configuration snapshot admitted for Discord dispatch.
#[derive(Clone, Copy)]
pub(crate) struct ConfigDispatch {
    guild_id: u64,
    cache_version: u64,
    durable_version: u64,
    write_generation: u64,
}

impl ConfigDispatch {
    pub(crate) fn new(guild_id: u64, cfg: &CachedGuildConfig, write_generation: u64) -> Self {
        Self {
            guild_id,
            cache_version: cfg.version,
            durable_version: cfg.durable_version,
            write_generation,
        }
    }

    pub(crate) fn is_current(&self, app: &BotState) -> bool {
        self.write_generation & 1 == 0
            && self.durable_version >= app.db.required_config_version()
            && app.configs.last_known(self.guild_id).is_some_and(|cfg| {
                cfg.version == self.cache_version && cfg.durable_version == self.durable_version
            })
            && self.write_generation == app.db.config_write_generation()
    }
}

async fn recheck_preset(
    app: &BotState,
    cache: &serenity::cache::Cache,
    guild_id: GuildId,
    user: UserId,
    channel: Option<u64>,
    pending: &PendingAction,
    member: Option<&Member>,
) -> Option<ConfigDispatch> {
    // A separate writer can commit while the replica still reports the old rule.
    app.poll_primary_config_version().await.ok()?;
    let write_generation = app.db.config_write_generation();
    // The cache honors the bot writer's committed-version floor and falls
    // back to the primary when a replica is behind an acknowledged save.
    let cfg = app.configs.get(&app.db, guild_id.get()).await.ok()?;
    let current = cfg.rules.get(&pending.rule_id)?;
    // A change to the rule invalidates both the ordered plan and the exemption
    // decision made from it. A later message can be judged under the edit.
    if current != pending.matched_rule.as_ref()? || current.dry_run {
        return None;
    }

    let roles: Vec<_> = member
        .map(|member| member.roles.iter().map(|role| role.get()).collect())
        .unwrap_or_default();
    let mut moderator = false;
    if let Some(guild) = cache.guild(guild_id) {
        if (current.skip_moderators || !current.whitelist_roles.is_empty())
            && let Some(cached) = guild.members.get(&user)
            && member.is_some_and(|member| member.roles != cached.roles)
        {
            // The membership changed since the exemption lookup.
            return None;
        }
        moderator = current.skip_moderators
            && (guild.owner_id == user
                || crate::commands::permission_level(
                    app.cfg.bot.owner_id,
                    &guild.roles,
                    user.get(),
                    roles.iter().copied().chain([guild_id.get()]),
                ) >= crate::commands::PermLevel::Mod);
    }
    if !preset_scope_allows(current, user, channel, &roles, moderator) {
        return None;
    }
    let dispatch = ConfigDispatch::new(guild_id.get(), &cfg, write_generation);
    dispatch.is_current(app).then_some(dispatch)
}

fn custom_text_kind(rule: &RuleDef) -> Option<&str> {
    match rule.params["kind"].as_str() {
        Some(kind @ ("pattern" | "word")) => Some(kind),
        _ => None,
    }
}

struct MessageRuleScope<'a> {
    user: u64,
    channel: Option<u64>,
    member: Option<&'a Member>,
}

async fn recheck_message_rule(
    app: &BotState,
    guild: u64,
    pending: &PendingAction,
    checked_rule: &RuleDef,
    is_ban: bool,
    preset: Option<&ConfigDispatch>,
    scope: &MessageRuleScope<'_>,
) -> bool {
    if let Some(preset) = preset {
        // A primary change invalidates the cached snapshot this dispatch admitted.
        return app.poll_primary_config_version().await.is_ok() && preset.is_current(app);
    }
    // The pending action came from the match. An edit before the first read
    // can otherwise make both config reads agree on a different action plan.
    let Some(matched) = pending.matched_rule.as_ref() else {
        return false;
    };
    // A ban and its sweep also require the admitted trigger and scope.
    if matched.actions != checked_rule.actions || (is_ban && matched != checked_rule) {
        return false;
    }
    recheck_live_rule(app, guild, &pending.rule_id, checked_rule, |cfg| {
        // These lists can change independently of the matched rule row.
        match pending.rule_id.as_str() {
            "badword" => pending
                .match_content
                .as_deref()
                .is_some_and(|raw| MessageText::new(raw).matches_badword(&cfg.regexes)),
            "known_spam" => pending.known_spam_matches(cfg),
            id if jmodguard::custom_rules::is_custom_id(id) => {
                let Some(kind) = custom_text_kind(checked_rule) else {
                    return custom_text_kind(matched).is_none();
                };
                if !same_rule_scope(matched, checked_rule) {
                    return false;
                }
                let Some(channel) = scope.channel else {
                    return false;
                };
                let roles: Vec<_> = scope
                    .member
                    .map(|member| member.roles.iter().map(|role| role.get()).collect())
                    .unwrap_or_default();
                // The rule fence also covers the settings used by the earlier
                // member and moderator exemption lookup.
                if jmodguard::custom_rules::rule_scope_skips(
                    checked_rule,
                    scope.user,
                    channel,
                    &roles,
                    false,
                    true,
                ) {
                    return false;
                }
                pending.match_content.as_deref().is_some_and(|raw| {
                    let text = MessageText::new(raw);
                    let lowercase = LazyCell::new(|| raw.to_lowercase());
                    let words = LazyCell::new(|| text.word_forms(&lowercase));
                    text.matches_custom_text(cfg, id, kind, || &words)
                })
            }
            _ => true,
        }
    })
    .await
}

fn same_rule_scope(matched: &RuleDef, current: &RuleDef) -> bool {
    matched.include_channels == current.include_channels
        && matched.whitelist_channels == current.whitelist_channels
        && matched.whitelist_users == current.whitelist_users
        && matched.whitelist_roles == current.whitelist_roles
        && matched.skip_moderators == current.skip_moderators
}

fn reply_match_is_current(pending: &PendingAction, checked_rule: &RuleDef) -> bool {
    let Some(matched) = pending.matched_rule.as_ref() else {
        return false;
    };
    let (Some(matched_params), Some(checked_params)) =
        (matched.params.as_object(), checked_rule.params.as_object())
    else {
        return false;
    };

    // The pending match can justify updated reply settings only while the
    // trigger and scope that selected it still agree with the live rule.
    same_rule_scope(matched, checked_rule)
        && matched_params
            .keys()
            .chain(checked_params.keys())
            .filter(|key| key.as_str() != "channel_reply")
            .all(|key| matched_params.get(key) == checked_params.get(key))
}

pub(crate) async fn recheck_live_rule(
    app: &BotState,
    guild: u64,
    rule_id: &str,
    checked_rule: &RuleDef,
    extra_admission: impl FnOnce(&CachedGuildConfig) -> bool,
) -> bool {
    // A separate writer can commit while the replica still reports the old rule.
    if app.poll_primary_config_version().await.is_err() {
        return false;
    }
    let write_generation = app.db.config_write_generation();
    let Ok(cfg) = app.configs.get(&app.db, guild).await else {
        return false;
    };
    // Revalidate the admitted rule, then fence the snapshot that supplied it.
    // An unrelated save can advance the version while leaving the decision valid.
    cfg.rules
        .get(rule_id)
        .is_some_and(|current| current.enabled && !current.dry_run && current == checked_rule)
        && extra_admission(&cfg)
        && ConfigDispatch::new(guild, &cfg, write_generation).is_current(app)
}

enum RuleExemption {
    Exempt,
    Unknown(&'static str),
}

struct RuleMemberTarget {
    guild_id: GuildId,
    user_id: UserId,
    provided: Option<Member>,
}

async fn resolve_rule_member(
    app: &BotState,
    http: &serenity::http::Http,
    cache: &serenity::cache::Cache,
    target: RuleMemberTarget,
    settings: &RuleDef,
    enforces: bool,
) -> Result<Option<Member>, RuleExemption> {
    use crate::commands::{ModeratorStatus, PermLevel, permission_level};

    let RuleMemberTarget {
        guild_id,
        user_id,
        provided,
    } = target;

    if !settings.skip_moderators && settings.whitelist_roles.is_empty() {
        return Ok(provided);
    }
    let (cached_owner, cached_member) = cache
        .guild(guild_id)
        .map(|guild| (Some(guild.owner_id), guild.members.get(&user_id).cloned()))
        .unwrap_or_default();
    if settings.skip_moderators
        && (cached_owner == Some(user_id) || app.cfg.bot.owner_id == user_id.get())
    {
        return Err(RuleExemption::Exempt);
    }
    let fetched_guild = if settings.skip_moderators && cached_owner.is_none() && enforces {
        if let Ok(crate::discord::DiscordCall::Finished(Ok(guild))) = tokio::time::timeout(
            Duration::from_secs(2),
            crate::discord::race_discord_call(&app.activation, http.get_guild(guild_id)),
        )
        .await
        {
            if guild.owner_id == user_id {
                return Err(RuleExemption::Exempt);
            }
            Some(guild)
        } else {
            return Err(RuleExemption::Unknown(
                "moderator status could not be confirmed",
            ));
        }
    } else {
        None
    };

    // Gateway PartialMember roles are useful even when the user field was
    // omitted. The author ID comes from the event, not the partial member.
    let mut member = provided.or(cached_member);
    if member.is_none()
        && enforces
        && let Ok(crate::discord::DiscordCall::Finished(Ok(fetched))) = tokio::time::timeout(
            Duration::from_secs(2),
            crate::discord::race_discord_call(&app.activation, http.get_member(guild_id, user_id)),
        )
        .await
        && fetched.user.id == user_id
    {
        member = Some(fetched);
    }
    let Some(roles) = member.as_ref().map(|member| &member.roles) else {
        return if enforces {
            Err(RuleExemption::Unknown(
                "member roles could not be confirmed",
            ))
        } else {
            Ok(member)
        };
    };
    if roles
        .iter()
        .any(|role| settings.whitelist_roles.contains(&role.get()))
    {
        return Err(RuleExemption::Exempt);
    }
    if !settings.skip_moderators {
        return Ok(member);
    }

    // Include the implicit @everyone role. A missing definition is unknown.
    let role_ids: Vec<_> = roles
        .iter()
        .map(|role| role.get())
        .chain([guild_id.get()])
        .collect();
    let check_roles = |roles: &HashMap<_, _>| {
        if permission_level(
            app.cfg.bot.owner_id,
            roles,
            user_id.get(),
            role_ids.iter().copied(),
        ) >= PermLevel::Mod
        {
            ModeratorStatus::Moderator
        } else if role_ids.iter().all(|id| roles.contains_key(&(*id).into())) {
            ModeratorStatus::Member
        } else {
            ModeratorStatus::Unknown
        }
    };
    let mut status = fetched_guild.as_ref().map_or_else(
        || {
            cache
                .guild(guild_id)
                .map_or(ModeratorStatus::Unknown, |guild| check_roles(&guild.roles))
        },
        |guild| check_roles(&guild.roles),
    );
    if status == ModeratorStatus::Unknown
        && cached_owner.is_some()
        && enforces
        && let Ok(crate::discord::DiscordCall::Finished(Ok(roles))) = tokio::time::timeout(
            Duration::from_secs(2),
            crate::discord::race_discord_call(&app.activation, http.get_guild_roles(guild_id)),
        )
        .await
    {
        status = check_roles(&roles.into_iter().map(|role| (role.id, role)).collect());
    }
    match status {
        ModeratorStatus::Moderator => Err(RuleExemption::Exempt),
        ModeratorStatus::Unknown if enforces => Err(RuleExemption::Unknown(
            "moderator status could not be confirmed",
        )),
        _ => Ok(member),
    }
}

struct LiveExecutionContext<'a> {
    guild_id: GuildId,
    target: &'a serenity::model::user::User,
    provided_member: Option<&'a Member>,
    msg_id: Option<u64>,
    msg_channel: Option<u64>,
    pending: &'a PendingAction,
    rule: &'a ActionDef,
    settings: &'a RuleDef,
    enrollment: Option<db::GuildEnrollment>,
    vars: std::collections::BTreeMap<String, String>,
    reason: &'a str,
    preset_dispatch: Option<&'a ConfigDispatch>,
    config_unknown: bool,
    log_automod: bool,
    open_case: bool,
}

/// The enforcement path of [`execute_pending_with`], after the dry-run decision.
#[tracing::instrument(
    name = "bot.automod.execute_live",
    skip_all,
    fields(
        guild_id = ctx.guild_id.get(),
        target_user_id = ctx.target.id.get(),
        rule_id = %ctx.pending.rule_id,
        action = %ctx.rule.action,
    )
)]
async fn execute_live<'a>(
    app: &Arc<BotState>,
    http: &Arc<serenity::http::Http>,
    cache: &serenity::cache::Cache,
    ctx: LiveExecutionContext<'a>,
) -> Option<(&'a str, CaseOutcome)> {
    let LiveExecutionContext {
        guild_id,
        target,
        provided_member,
        msg_id,
        msg_channel,
        pending,
        rule,
        settings,
        enrollment,
        mut vars,
        reason,
        preset_dispatch,
        config_unknown,
        log_automod,
        open_case,
    } = ctx;
    let warning = if config_unknown {
        Some("kick, ban, and message deletion withheld because rule configuration is unavailable")
    } else if pending.mention_permission_unknown {
        Some(jmodguard::custom_rules::UNKNOWN_MENTION_PERMISSION_WARNING)
    } else {
        None
    };

    if matches!(
        rule.action.as_str(),
        "delete" | "timeout" | "kick" | "ban" | "channel_reply"
    ) && db::guild_stores::guild_is_write_fenced(&app.db, guild_id.get() as i64)
        .await
        .unwrap_or(true)
    {
        tracing::warn!(
            guild_id = guild_id.get(),
            action = rule.action,
            "automod Discord mutation skipped because the guild is write-fenced"
        );
        return None;
    }

    let is_ban = rule.action == "ban";
    let preset_dispatch = preset_dispatch.filter(|_| !is_ban);
    if preset_dispatch.is_some_and(|dispatch| !dispatch.is_current(app)) {
        return None;
    }
    let scope = MessageRuleScope {
        user: target.id.get(),
        channel: msg_channel,
        member: provided_member,
    };
    let message_rule_is_current = || {
        recheck_message_rule(
            app,
            guild_id.get(),
            pending,
            settings,
            is_ban,
            preset_dispatch,
            &scope,
        )
    };

    if let Some(warning) = warning
        && matches!(rule.action.as_str(), "kick" | "ban")
    {
        tracing::warn!(
            guild_id = guild_id.get(),
            user_id = target.id.get(),
            rule_id = pending.rule_id.as_str(),
            "{warning}"
        );
        let outcome = if let (Some(ch), Some(id)) = (msg_channel, msg_id) {
            if config_unknown || !message_rule_is_current().await || !app.activation.may_record() {
                return None;
            }
            automod_try_delete_message(
                app,
                http,
                logging::AutomodDeleteContext {
                    guild_id: guild_id.get(),
                    channel: ch,
                    message: id,
                    rule_id: pending.rule_id.as_str(),
                    rule_name: pending.rule_name.as_str(),
                    reason,
                },
                None,
                None,
            )
            .await
        } else {
            None
        };
        // This return precedes the ban handoff and operation identity creation.
        if log_automod {
            let mut v = vars;
            v.insert("action".into(), format!("delete; {warning}"));
            v.insert(
                "content".into(),
                pending.evidence["content"]
                    .as_str()
                    .unwrap_or("")
                    .to_string(),
            );
            logging::emit_to(app, http, guild_id, "automod", v).await;
        }
        return outcome.map(|outcome| ("delete", outcome));
    }

    // A terminal velocity kick already has an explicit late-strike delete path.
    // Join only that kick when executing its fallback deletes.
    let kick_cleanup = if pending.rule_id == "velocity"
        && matches!(rule.action.as_str(), "kick" | "delete")
        && pending.matched_rule.as_ref().is_some_and(|matched| {
            matched
                .actions
                .iter()
                .max_by_key(|step| step.at)
                .is_some_and(|step| step.at == rule.at && step.action == "kick")
        }) {
        logging::begin_cleanup(
            app,
            guild_id.get(),
            target.id.get(),
            logging::CleanupRule {
                id: &pending.rule_id,
                name: &pending.rule_name,
                reason,
                action: "kick",
                join_only: rule.action == "delete",
                sample: msg_channel
                    .zip(msg_id)
                    .filter(|_| rule.action == "delete")
                    .map(|(channel, message)| {
                        (
                            channel,
                            message,
                            pending.evidence["content"].as_str().unwrap_or(""),
                        )
                    }),
                hash: None,
            },
        )
        .await
    } else {
        None
    };
    let custom_text = jmodguard::custom_rules::is_custom_id(&pending.rule_id)
        && pending
            .matched_rule
            .as_ref()
            .and_then(custom_text_kind)
            .is_some();
    // Ban and reply recheck at their own dispatch boundaries below.
    if ((rule.action == "delete" && msg_channel.zip(msg_id).is_some())
        || ((custom_text || preset_dispatch.is_some())
            && matches!(rule.action.as_str(), "warn" | "kick" | "timeout")))
        && (!message_rule_is_current().await || !app.activation.may_record())
    {
        return None;
    }
    let mut publish_report = true;
    let outcome = match rule.action.as_str() {
        "log" => None,
        "delete" => {
            if let (Some(ch), Some(id)) = (msg_channel, msg_id) {
                automod_try_delete_message(
                    app,
                    http,
                    logging::AutomodDeleteContext {
                        guild_id: guild_id.get(),
                        channel: ch,
                        message: id,
                        rule_id: pending.rule_id.as_str(),
                        rule_name: pending.rule_name.as_str(),
                        reason,
                    },
                    kick_cleanup.as_ref(),
                    None,
                )
                .await
            } else {
                None
            }
        }
        "channel_reply" => {
            let outcome = if let Some(channel) = msg_channel
                && let Ok((template, delete_after)) =
                    jmodguard::custom_rules::channel_reply(settings)
                && reply_match_is_current(pending, settings)
                && message_rule_is_current().await
            {
                app.automod
                    .replies
                    .send(
                        &app.activation,
                        http,
                        channel_reply::ChannelReplyRequest {
                            guild: guild_id,
                            channel: ChannelId::new(channel),
                            user: target.id,
                            template,
                            delete_after_seconds: delete_after,
                        },
                    )
                    .await
            } else {
                None
            };
            publish_report = outcome == Some(CaseOutcome::Succeeded);
            outcome
        }
        "warn" => {
            if !app.activation.may_record() {
                return None;
            }
            let warn_result = db::add_enrolled_warn(
                &app.db,
                enrollment.clone(),
                target.id.get() as i64,
                0,
                &format!("[automod:{}] {}", pending.rule_id, reason),
            )
            .await;
            if !app.activation.may_record() {
                return None;
            }
            let outcome = crate::cases::classify_db_commit(&warn_result);
            if open_case {
                crate::cases::record(
                    app,
                    enrollment.clone(),
                    crate::cases::CaseEntry {
                        action: crate::db::guild_data::CaseAction::Warning,
                        outcome: outcome.clone(),
                        subject: target.id.get(),
                        actor: None,
                        reason: Some(reason.to_owned()),
                        evidence: crate::cases::text_excerpt(
                            msg_channel.unwrap_or(0),
                            msg_id.unwrap_or(0),
                            target.id.get(),
                            pending.evidence["content"].as_str().unwrap_or(""),
                        ),
                    },
                    crate::cases::application_source(),
                )
                .await;
            }
            Some(outcome)
        }
        "timeout" => {
            let minutes = rule.duration_minutes.max(1) as i64;
            let member = member_for_selected_action(
                provided_member.cloned(),
                cache
                    .guild(guild_id)
                    .and_then(|g| g.members.get(&target.id).cloned()),
                target.id,
            );
            let mut called = false;
            let mut discord_err = None;
            if let Some(mut member) = member {
                if let Ok(until) =
                    Timestamp::from_unix_timestamp(chrono::Utc::now().timestamp() + minutes * 60)
                {
                    if !app.activation.may_record() {
                        return None;
                    }
                    if automod_member_blocked(app, guild_id.get(), target.id.get(), "timeout") {
                        called = false;
                    } else {
                        let recovery =
                            automod_member_target(guild_id.get(), target.id.get(), "timeout").map(
                                |member_target| {
                                    app.remembered_discord_targets
                                        .capture_recovery_epoch(member_target)
                                },
                            );
                        match crate::discord::race_discord_call(
                            &app.activation,
                            member.disable_communication_until_datetime(http, until),
                        )
                        .await
                        {
                            crate::discord::DiscordCall::Cancelled => {
                                discord_err = Some(crate::discord::cutoff_discord_error());
                            }
                            crate::discord::DiscordCall::Finished(result) => {
                                if let (Some(recovery), Err(error)) = (recovery, &result) {
                                    automod_remember_member_failure(
                                        app,
                                        recovery,
                                        guild_id.get(),
                                        target.id.get(),
                                        "timeout",
                                        error,
                                    );
                                }
                                discord_err = result.err();
                            }
                        }
                        called = true;
                    }
                } else {
                    tracing::warn!("automod timeout: could not build Discord timeout timestamp");
                }
            } else {
                tracing::warn!("automod timeout: no guild member for {}", target.id);
            }
            if !app.activation.may_record() {
                return None;
            }
            let outcome = crate::cases::discord_attempt_outcome(called, discord_err.as_ref());
            if open_case && let Some(outcome) = &outcome {
                crate::cases::record(
                    app,
                    enrollment.clone(),
                    crate::cases::CaseEntry {
                        action: crate::db::guild_data::CaseAction::Timeout,
                        outcome: outcome.clone(),
                        subject: target.id.get(),
                        actor: None,
                        reason: Some(reason.to_owned()),
                        evidence: crate::cases::text_excerpt(
                            msg_channel.unwrap_or(0),
                            msg_id.unwrap_or(0),
                            target.id.get(),
                            pending.evidence["content"].as_str().unwrap_or(""),
                        ),
                    },
                    crate::cases::application_source(),
                )
                .await;
            }
            outcome
        }
        "kick" => {
            let member = member_for_selected_action(
                provided_member.cloned(),
                cache
                    .guild(guild_id)
                    .and_then(|g| g.members.get(&target.id).cloned()),
                target.id,
            );
            let (called, discord_err) = if let Some(member) = member {
                if !app.activation.may_record() {
                    return None;
                }
                if automod_member_blocked(app, guild_id.get(), target.id.get(), "kick") {
                    (false, None)
                } else {
                    let discord_err = match crate::discord::race_discord_call(
                        &app.activation,
                        kick_with_recovery(app, http, guild_id, &member, reason),
                    )
                    .await
                    {
                        crate::discord::DiscordCall::Cancelled => {
                            Some(crate::discord::cutoff_discord_error())
                        }
                        crate::discord::DiscordCall::Finished(error) => error,
                    };
                    (true, discord_err)
                }
            } else {
                tracing::warn!("automod kick: no guild member for {}", target.id);
                (false, None)
            };
            let outcome = crate::cases::discord_attempt_outcome(called, discord_err.as_ref());
            if let Some(cleanup) = &kick_cleanup {
                cleanup.outcome(
                    outcome
                        .clone()
                        .unwrap_or(crate::db::guild_data::CaseOutcome::Failed),
                    None,
                );
            }
            if !app.activation.may_record() {
                return None;
            }
            if open_case && let Some(outcome) = &outcome {
                let case = crate::cases::record_application(
                    app,
                    enrollment.clone(),
                    crate::cases::CaseEntry {
                        action: crate::db::guild_data::CaseAction::Kick,
                        outcome: outcome.clone(),
                        subject: target.id.get(),
                        actor: None,
                        reason: Some(reason.to_owned()),
                        evidence: crate::cases::text_excerpt(
                            msg_channel.unwrap_or(0),
                            msg_id.unwrap_or(0),
                            target.id.get(),
                            pending.evidence["content"].as_str().unwrap_or(""),
                        ),
                    },
                )
                .await;
                if let Some(cleanup) = &kick_cleanup {
                    cleanup.case(outcome, case);
                }
            }
            outcome
        }
        "ban" => {
            let mut ban_outcome = None;
            let decision = crate::member_directory::observe_ban_handoff(
                app,
                http,
                guild_id.get(),
                target.id.get(),
                crate::member_directory::MarkerSave::Missing,
            )
            .await;
            match decision {
                crate::member_directory::BanContinuation::Stop => {
                    publish_report = false;
                }
                crate::member_directory::BanContinuation::AlreadyFinished { reason } => {
                    if open_case {
                        crate::cases::settle_present_application_ban(
                            app,
                            enrollment.clone(),
                            target.id.get(),
                            reason.as_deref(),
                        )
                        .await;
                    }
                    publish_report = false;
                }
                crate::member_directory::BanContinuation::RecordOnly {
                    reason: discord_reason,
                } => {
                    if open_case {
                        crate::cases::settle_present_application_ban(
                            app,
                            enrollment.clone(),
                            target.id.get(),
                            discord_reason.as_deref(),
                        )
                        .await;
                    }
                    publish_report = app.activation.may_record()
                        && db::record_enrolled_ban_if_absent(
                            &app.db,
                            enrollment.clone(),
                            db::EnrolledBanInput {
                                user_id: target.id.get() as i64,
                                user_name: Some(&target.name),
                                user_display_name: target.global_name.as_deref(),
                                moderator_id: None,
                                moderator_name: None,
                                reason: &format!("[automod:{}] {}", pending.rule_id, reason),
                                occurred_at: None,
                            },
                            db::BanRecord::Retry,
                            None,
                        )
                        .await
                        .ok()
                        .flatten()
                        .is_some();
                }
                crate::member_directory::BanContinuation::BanThenRecord => {
                    if !app.activation.may_record() {
                        publish_report = false;
                    } else {
                        let pending_ban = crate::member_directory::begin_ban_attempt(
                            app,
                            guild_id.get(),
                            target.id.get(),
                        )
                        .await;
                        if !app.activation.may_record() {
                            publish_report = false;
                        } else {
                            let attempted = if open_case {
                                match crate::db::guild_data::CaseId::try_from(
                                    pending_ban.operation_id().to_owned(),
                                ) {
                                    Ok(operation_id) => {
                                        crate::cases::begin_application_attempt(
                                            app,
                                            enrollment.clone(),
                                            crate::cases::AttemptCaseEntry {
                                                action: crate::db::guild_data::CaseAction::Ban,
                                                subject: target.id.get(),
                                                actor: None,
                                                reason: Some(reason.to_owned()),
                                                evidence: crate::cases::text_excerpt(
                                                    msg_channel.unwrap_or(0),
                                                    msg_id.unwrap_or(0),
                                                    target.id.get(),
                                                    pending.evidence["content"]
                                                        .as_str()
                                                        .unwrap_or(""),
                                                ),
                                                operation_id,
                                            },
                                        )
                                        .await
                                    }
                                    Err(_) => None,
                                }
                            } else {
                                None
                            };
                            let discord_reason =
                                crate::cases::ban_dispatch_reason(reason, attempted.as_ref());
                            let operation_id = pending_ban.operation_id().to_owned();
                            let suppression = app.suppress_next_gateway_case(
                                crate::state::GatewayCaseAction::Ban,
                                guild_id.get(),
                                target.id.get(),
                                Some(&operation_id),
                            );
                            let purge_seconds = rule.ban_delete_message_seconds();
                            let cleanup = if purge_seconds > 0 {
                                logging::begin_cleanup(
                                    app,
                                    guild_id.get(),
                                    target.id.get(),
                                    logging::CleanupRule {
                                        id: &pending.rule_id,
                                        name: &pending.rule_name,
                                        reason,
                                        action: "ban",
                                        join_only: false,
                                        sample: msg_channel.zip(msg_id).map(
                                            |(channel, message)| {
                                                (
                                                    channel,
                                                    message,
                                                    pending.evidence["content"]
                                                        .as_str()
                                                        .unwrap_or(""),
                                                )
                                            },
                                        ),
                                        hash: None,
                                    },
                                )
                                .await
                            } else {
                                None
                            };
                            let raced = if !message_rule_is_current().await
                                || automod_member_blocked(
                                    app,
                                    guild_id.get(),
                                    target.id.get(),
                                    "ban",
                                ) {
                                None
                            } else {
                                let recovery =
                                    automod_member_target(guild_id.get(), target.id.get(), "ban")
                                        .map(|member_target| {
                                            app.remembered_discord_targets
                                                .capture_recovery_epoch(member_target)
                                        });
                                if let Some(cleanup) = &cleanup {
                                    cleanup.begin_purge(
                                        purge_seconds,
                                        chrono::Utc::now().timestamp_millis(),
                                    );
                                }
                                Some((
                                    recovery,
                                    crate::discord::race_discord_call(
                                        &app.activation,
                                        crate::discord::automod_ban(
                                            http,
                                            guild_id,
                                            target.id,
                                            rule,
                                            &discord_reason,
                                            pending_ban.token(),
                                        ),
                                    )
                                    .await,
                                ))
                            };
                            match raced {
                                None => {
                                    if let Some(cleanup) = &cleanup {
                                        cleanup.outcome(
                                            crate::db::guild_data::CaseOutcome::Failed,
                                            None,
                                        );
                                    }
                                    app.release_gateway_case_suppression(suppression);
                                    if app.activation.may_record() {
                                        if let Some(attempt) = attempted {
                                            attempt
                                                .finish(
                                                    app,
                                                    crate::db::guild_data::CaseOutcome::Failed,
                                                )
                                                .await;
                                        }
                                        pending_ban
                                            .finish(app, crate::db::guild_data::CaseOutcome::Failed)
                                            .await;
                                    }
                                    publish_report = false;
                                }
                                Some((_, crate::discord::DiscordCall::Cancelled)) => {
                                    ban_outcome = Some(CaseOutcome::Uncertain);
                                    if let Some(cleanup) = &cleanup {
                                        cleanup.outcome(
                                            crate::db::guild_data::CaseOutcome::Uncertain,
                                            None,
                                        );
                                    }
                                    pending_ban
                                        .finish(app, crate::db::guild_data::CaseOutcome::Uncertain)
                                        .await;
                                    publish_report = false;
                                }
                                Some((
                                    recovery,
                                    crate::discord::DiscordCall::Finished(discord),
                                )) => {
                                    if let (Some(recovery), Err(error)) = (recovery, &discord) {
                                        automod_remember_member_failure(
                                            app,
                                            recovery,
                                            guild_id.get(),
                                            target.id.get(),
                                            "ban",
                                            error,
                                        );
                                    }
                                    let outcome =
                                        crate::cases::classify_discord(discord.err().as_deref());
                                    if let Some(cleanup) = &cleanup {
                                        cleanup.outcome(outcome.clone(), None);
                                    }
                                    ban_outcome = Some(outcome.clone());
                                    if matches!(outcome, CaseOutcome::Failed) {
                                        app.release_gateway_case_suppression(suppression);
                                    }
                                    if app.activation.may_record() {
                                        let case = if let Some(attempt) = attempted {
                                            attempt.finish(app, outcome.clone()).await
                                        } else {
                                            None
                                        };
                                        if let Some(cleanup) = &cleanup {
                                            cleanup.case(&outcome, case);
                                        }
                                        pending_ban.finish(app, outcome.clone()).await;
                                    }
                                    if !app.activation.may_record() {
                                        publish_report = false;
                                    } else if matches!(
                                        outcome,
                                        crate::db::guild_data::CaseOutcome::Succeeded
                                    ) {
                                        publish_report = db::record_enrolled_ban_if_absent(
                                            &app.db,
                                            enrollment.clone(),
                                            db::EnrolledBanInput {
                                                user_id: target.id.get() as i64,
                                                user_name: Some(&target.name),
                                                user_display_name: target.global_name.as_deref(),
                                                moderator_id: None,
                                                moderator_name: None,
                                                reason: &format!(
                                                    "[automod:{}] {}",
                                                    pending.rule_id, reason
                                                ),
                                                occurred_at: None,
                                            },
                                            db::BanRecord::Fresh,
                                            Some(&operation_id),
                                        )
                                        .await
                                        .ok()
                                        .flatten()
                                        .is_some();
                                        if let Some(enrollment) = &enrollment
                                            && purge_seconds > 0
                                        {
                                            let deleted = crate::recent_messages::sweep_after_ban(
                                                app,
                                                http,
                                                enrollment,
                                                crate::recent_messages::BanSweep {
                                                    author: target.id.get(),
                                                    seconds: purge_seconds,
                                                    sweep_at_ms: chrono::Utc::now()
                                                        .timestamp_millis(),
                                                },
                                                cleanup.as_ref(),
                                                message_rule_is_current,
                                            )
                                            .await;
                                            vars.insert(
                                                "action".into(),
                                                format!("ban, deleted {deleted} tracked messages"),
                                            );
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            ban_outcome
        }
        other => {
            tracing::warn!("unknown automod action `{other}`");
            None
        }
    };
    let report = outcome.map(|outcome| (rule.action.as_str(), outcome));

    if !publish_report {
        return report;
    }
    // Log-only/delete-only observations are routine Discord reports. Retain
    // selected moderation records until the typed case model replaces this table.
    if open_case && matches!(rule.action.as_str(), "warn" | "timeout" | "kick" | "ban") {
        if !app.activation.may_record() {
            return report;
        }
        let evidence = serde_json::json!({
            "rule": pending.rule_id, "action": rule.action,
            "reason": reason, "evidence": pending.evidence,
        });
        crate::logging::log_persistence_result(
            "automod event",
            db::insert_enrolled_event(
                &app.db,
                enrollment.clone(),
                "automod",
                Some(target.id.get() as i64),
                None,
                &evidence,
            )
            .await,
        );
    }

    if !log_automod {
        return report;
    }
    emit_action_report(app, http, guild_id, pending, vars).await;
    report
}

fn member_for_selected_action(
    provided: Option<Member>,
    cached: Option<Member>,
    target: UserId,
) -> Option<Member> {
    provided
        .filter(|member| member.user.id == target)
        .or_else(|| cached.filter(|member| member.user.id == target))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    use serde_json::json;
    use serenity::all::{
        ChannelId, Guild, GuildCreateEvent, GuildId, Member, MessageId, Permissions, Role, RoleId,
        User, UserId,
    };
    use tracing::instrument::WithSubscriber;

    use crate::db;
    use crate::logging::{CoreTemplate, observed_delete_report};
    use crate::normalize;
    use crate::spam_actions::tests::{assert_ban_request, read_http_request};
    use crate::state::{BotState, CachedGuildConfig};
    use crate::types::{ActionDef, GuildSettings, RuleDef};

    use super::{
        AuthorState, AutomodEngine, AutomodInstant, ConfigDispatch, MentionEvent, MessageRuleScope,
        MsgCtx, PendingAction, PendingInvocation, RuleRetention, RuleState, STRIKE_RETENTION,
        ThresholdState, VELOCITY_FALLBACK_DELETE_INTERVAL, automod_try_delete_message,
        execute_live, execute_pending_with, recheck_message_rule,
    };

    const CUSTOM_ID: &str = "custom:0123456789abcdef";

    #[derive(Clone)]
    struct CapturedLog(Arc<parking_lot::Mutex<Vec<u8>>>);
    impl std::io::Write for CapturedLog {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().write(bytes)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl CapturedLog {
        fn text(&self) -> String {
            String::from_utf8(self.0.lock().clone()).unwrap()
        }
    }

    fn captured_log_dispatch() -> (CapturedLog, tracing::Dispatch) {
        let log = CapturedLog(Arc::new(parking_lot::Mutex::new(Vec::new())));
        let writer = log.clone();
        let sub = tracing::Dispatch::new(
            tracing_subscriber::fmt()
                .without_time()
                .with_ansi(false)
                .with_writer(move || writer.clone())
                .finish(),
        );
        (log, sub)
    }

    struct TestApp {
        path: std::path::PathBuf,
        app: Option<Arc<BotState>>,
        now_ms: i64,
    }

    impl TestApp {
        async fn open(prefix: &str, core: Option<&CoreTemplate>, claim: bool) -> Self {
            let path =
                std::env::temp_dir().join(format!("{prefix}_{:032x}.db", rand::random::<u128>()));
            if let Some(core) = core {
                core.copy_to(&path);
            }
            let app = BotState::new(Default::default(), db::Db::open(&path, 2).unwrap()).unwrap();
            let now_ms = jmodguard::control::now_ms();
            if claim {
                let stop = Arc::new(AtomicBool::new(false));
                let ok = db::claim_active_bot(&app.db, app.activation.instance(), now_ms, stop)
                    .await
                    .unwrap();
                assert!(ok);
                app.activation.mark_lock_held(true);
            }
            Self {
                path,
                app: Some(app),
                now_ms,
            }
        }

        async fn active(prefix: &str, core: Option<&CoreTemplate>) -> Self {
            Self::open(prefix, core, true).await
        }

        async fn enroll(&self) -> db::GuildEnrollment {
            let e = db::enroll_guild(&self.db, 10, 100).await.unwrap().unwrap();
            self.tenant.activate(e.clone()).await.unwrap();
            e
        }

        async fn upsert_and_load(&self, id: &str, rule: &RuleDef) -> Arc<CachedGuildConfig> {
            db::upsert_rule(&self.db, 10, id, rule).await.unwrap();
            self.poll_config_version().await.unwrap();
            self.configs.invalidate();
            self.configs.get(&self.db, 10).await.unwrap()
        }

        async fn drop_rules(&self) {
            self.db
                .with_conn(|c| c.execute_batch_bounded("DROP TABLE rules", 65_536))
                .await
                .unwrap();
            self.configs.invalidate();
        }

        fn open_writer(&self) -> db::Db {
            db::Db::open(&self.path, 2).unwrap()
        }
    }

    impl std::ops::Deref for TestApp {
        type Target = Arc<BotState>;
        fn deref(&self) -> &Self::Target {
            self.app.as_ref().unwrap()
        }
    }

    impl Drop for TestApp {
        fn drop(&mut self) {
            drop(self.app.take());
            let _ = std::fs::remove_file(&self.path);
            crate::tenant::remove_sidecars(&self.path);
        }
    }

    fn scope_wire(e: &db::GuildEnrollment) -> db::ScopeWire {
        db::ScopeWire {
            global: false,
            guild_id: e.guild_id,
            enrollment_id: e.id.clone(),
            joined_at_ns: e.joined_at_ns,
        }
    }

    async fn control_upsert_rule(
        app: &BotState,
        wire: &db::ScopeWire,
        id: &str,
        rule: RuleDef,
    ) -> anyhow::Result<db::ControlReply> {
        let op = db::ControlOp::UpsertRule {
            request: wire.clone(),
            target: wire.clone(),
            id: id.into(),
            rule,
            clear_guild_override: false,
            replace_velocity_limit: false,
        };
        db::apply_control(&app.db, Some(&app.tenant), op, None).await
    }

    fn action_def(action: &str) -> ActionDef {
        ActionDef {
            at: 1,
            action: action.into(),
            duration_minutes: 0,
            delete_days: 0,
            purge_last_hour: false,
            reason: "r".into(),
        }
    }

    fn custom_rule(params: serde_json::Value, action: &str) -> RuleDef {
        RuleDef {
            name: "custom".into(),
            description: String::new(),
            enabled: true,
            dry_run: true,
            params,
            actions: vec![action_def(action)],
            whitelist_roles: vec![],
            whitelist_channels: vec![],
            whitelist_users: vec![],
            skip_moderators: false,
            include_channels: vec![],
            log_automod: true,
            open_case: true,
        }
    }

    fn live_rule(params: serde_json::Value, action: &str) -> RuleDef {
        RuleDef {
            dry_run: false,
            ..custom_rule(params, action)
        }
    }

    fn media_rule() -> RuleDef {
        let params = json!({
            "kind": "channel_content",
            "preset": jmodguard::custom_rules::NO_LINKS_OR_MEDIA_PRESET,
            "links": true,
            "attachments": true,
            "stickers": true,
            "gifs": true,
            "allowed_domains": ["example.test"],
        });
        RuleDef {
            include_channels: vec![70],
            skip_moderators: true,
            whitelist_roles: vec![7],
            ..custom_rule(params, "delete")
        }
    }

    fn word_ban_rule(dry_run: bool) -> RuleDef {
        let params = json!({ "kind": "word", "words": ["spamword"] });
        RuleDef {
            dry_run,
            ..custom_rule(params, "ban")
        }
    }

    fn test_cfg(
        rules: &HashMap<String, RuleDef>,
        patterns: &HashMap<String, regex::Regex>,
    ) -> CachedGuildConfig {
        CachedGuildConfig {
            version: 1,
            durable_version: 1,
            loaded_at: Instant::now(),
            settings: GuildSettings::default(),
            rules: rules.clone(),
            commands: HashMap::new(),
            templates: HashMap::new(),
            log_channels: HashMap::new(),
            known_bad_hashes: Default::default(),
            known_spam: Default::default(),
            log_filters: HashMap::new(),
            regexes: crate::state::BadwordMatcher::default(),
            custom_words: CachedGuildConfig::compile_custom_words(rules),
            custom_patterns: patterns.clone(),
        }
    }

    fn single_rule_cfg(
        id: &str,
        rule: RuleDef,
        patterns: HashMap<String, regex::Regex>,
    ) -> CachedGuildConfig {
        test_cfg(&HashMap::from([(id.to_owned(), rule)]), &patterns)
    }

    fn default_automod_config() -> CachedGuildConfig {
        let rules = crate::types::RULE_IDS
            .into_iter()
            .zip(crate::defaults::default_rules())
            .map(|(id, rule)| (id.into(), rule))
            .collect();
        test_cfg(&rules, &HashMap::new())
    }

    fn ch_msg(channel: u64, content: &str) -> MsgCtx<'_> {
        MsgCtx {
            guild_id: 1,
            message_id: 1,
            channel_id: channel,
            author_id: 42,
            content,
            attachment_count: 0,
            sticker_count: 0,
            everyone_mentions: 0,
            here_mentions: 0,
            role_mentions: 0,
            joined_secs_ago: None,
            account_age_days: Some(30),
            member_roles: &[],
            is_moderator: false,
            can_mention_everyone: false,
            mention_permission_unknown: false,
            received: None,
        }
    }

    fn plain(content: &str) -> MsgCtx<'_> {
        ch_msg(1, content)
    }

    fn word_message<'a>(roles: &'a [u64]) -> MsgCtx<'a> {
        MsgCtx {
            guild_id: 10,
            message_id: 42,
            author_id: 99,
            member_roles: roles,
            can_mention_everyone: true,
            ..ch_msg(70, "spamword")
        }
    }

    fn test_user(id: u64) -> User {
        let mut user = User::default();
        user.id = UserId::new(id);
        user.name = "member".into();
        user
    }

    fn test_member(guild: u64, user_id: u64, roles: &[u64]) -> Member {
        let mut member = Member::default();
        member.guild_id = GuildId::new(guild);
        member.user = test_user(user_id);
        member.roles = roles.iter().copied().map(RoleId::new).collect();
        member
    }

    fn cache_guild(
        cache: &serenity::cache::Cache,
        roles: &[(u64, Permissions)],
        members: &[(u64, &[u64])],
    ) -> Guild {
        let mut guild = Guild::default();
        guild.id = GuildId::new(10);
        guild.owner_id = UserId::new(1);
        for &(id, permissions) in roles {
            let mut role = Role::default();
            role.id = RoleId::new(id);
            role.permissions = permissions;
            guild.roles.insert(role.id, role);
        }
        for &(user_id, member_roles) in members {
            let member = test_member(10, user_id, member_roles);
            guild.members.insert(member.user.id, member);
        }
        let mut event: GuildCreateEvent =
            serde_json::from_value(serde_json::to_value(&guild).unwrap()).unwrap();
        cache.update(&mut event);
        guild
    }

    fn pending_inv<'a>(target: &'a User, pending: &'a PendingAction) -> PendingInvocation<'a> {
        PendingInvocation {
            guild_id: GuildId::new(10),
            target,
            provided_member: None,
            display_name: "member",
            msg_id: Some(42),
            msg_channel: Some(70),
            pending,
        }
    }

    async fn exec(
        app: &Arc<BotState>,
        stub: &DiscordStub,
        user: &User,
        pending: &PendingAction,
    ) -> bool {
        execute_pending_with(app, &stub.http, &stub.cache, pending_inv(user, pending)).await
    }

    async fn exec_inv(app: &Arc<BotState>, stub: &DiscordStub, inv: PendingInvocation<'_>) -> bool {
        execute_pending_with(app, &stub.http, &stub.cache, inv).await
    }

    /// Routes the automod log to a stub that keeps its posts.
    async fn automod_log_stub(app: &TestApp) -> (DiscordStub, Arc<ReplyRequests>) {
        db::upsert_log_channel(&app.db, 10, "automod", 90)
            .await
            .unwrap();
        let reqs = Arc::new(ReplyRequests::default());
        (DiscordStub::bind(Some(Arc::clone(&reqs))), reqs)
    }

    fn embed_field<'a>(log: &'a serde_json::Value, name: &str) -> &'a str {
        let fields = log["embeds"][0]["fields"].as_array().unwrap();
        fields
            .iter()
            .find(|f| f["name"].as_str().unwrap().ends_with(name))
            .unwrap()["value"]
            .as_str()
            .unwrap()
    }

    fn delete_ctx() -> crate::logging::AutomodDeleteContext<'static> {
        crate::logging::AutomodDeleteContext {
            guild_id: 10,
            channel: 70,
            message: 42,
            rule_id: "badword",
            rule_name: "Bad words",
            reason: "blocked term",
        }
    }

    struct DiscordRequestGate {
        method: &'static str,
        path: &'static str,
        entered: tokio::sync::Notify,
        release: parking_lot::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    }

    impl DiscordRequestGate {
        fn wait_if_selected(&self, method: &str, path: &str) {
            if method == self.method
                && path == self.path
                && let Some(release) = self.release.lock().take()
            {
                self.entered.notify_one();
                let _ = release.blocking_recv();
            }
        }
    }

    type RuleEdit = fn(&mut RuleDef);

    #[derive(Default)]
    struct ReplyRequests {
        gate: Option<DiscordRequestGate>,
        member: Option<Member>,
        posts: parking_lot::Mutex<Vec<serde_json::Value>>,
        logs: parking_lot::Mutex<Vec<serde_json::Value>>,
        deleted: tokio::sync::Notify,
    }

    fn request_gate(
        method: &'static str,
        path: &'static str,
    ) -> (tokio::sync::oneshot::Sender<()>, Arc<ReplyRequests>) {
        let (release, rx) = tokio::sync::oneshot::channel();
        let gate = DiscordRequestGate {
            method,
            path,
            entered: tokio::sync::Notify::new(),
            release: parking_lot::Mutex::new(Some(rx)),
        };
        let reqs = Arc::new(ReplyRequests {
            gate: Some(gate),
            ..Default::default()
        });
        (release, reqs)
    }

    async fn wait_gate(requests: &ReplyRequests) {
        let gate = requests.gate.as_ref().unwrap();
        tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
            .await
            .unwrap();
    }

    fn http_resp(status: &str, body: &str) -> String {
        if body.is_empty() {
            format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
        } else {
            format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
        }
    }

    struct DiscordStub {
        http: Arc<serenity::http::Http>,
        cache: serenity::cache::Cache,
        lines: Arc<parking_lot::Mutex<Vec<String>>>,
        addr: std::net::SocketAddr,
        stop: Arc<AtomicBool>,
        server: Option<std::thread::JoinHandle<()>>,
    }

    impl DiscordStub {
        fn start() -> Self {
            Self::bind(None)
        }

        fn stop_server(&mut self) {
            if let Some(server) = self.server.take() {
                self.stop.store(true, Ordering::SeqCst);
                let _ = std::net::TcpStream::connect(self.addr);
                let _ = server.join();
            }
        }

        fn finish(mut self) -> Vec<String> {
            self.stop_server();
            self.lines.lock().clone()
        }

        fn bind(replies: Option<Arc<ReplyRequests>>) -> Self {
            use std::io::Write;
            let lines = Arc::new(parking_lot::Mutex::new(Vec::new()));
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let (s_lines, s_stop) = (Arc::clone(&lines), Arc::clone(&stop));
            let server = std::thread::spawn(move || {
                for stream in listener.incoming() {
                    if s_stop.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok(mut stream) = stream else { break };
                    let Some(req) = read_http_request(&mut stream) else {
                        continue;
                    };
                    s_lines.lock().push(req.summary());
                    if let Some(gate) = replies.as_ref().and_then(|r| r.gate.as_ref()) {
                        gate.wait_if_selected(&req.method, &req.path);
                    }
                    if let Some(r) = &replies {
                        if req.method == "DELETE" && req.path == "/api/v10/channels/70/messages/81"
                        {
                            r.deleted.notify_one();
                        }
                        if req.method == "POST" && req.path == "/api/v10/channels/90/messages" {
                            r.logs.lock().push(serde_json::from_str(&req.body).unwrap());
                        }
                    }
                    let resp = if req.method == "GET"
                        && req.path == "/api/v10/guilds/10/members/99"
                        && let Some(member) = replies.as_ref().and_then(|r| r.member.as_ref())
                    {
                        http_resp("200 OK", &serde_json::to_string(member).unwrap())
                    } else if let Some(r) = &replies
                        && req.method == "POST"
                        && req.path == "/api/v10/channels/70/messages"
                    {
                        let mut posts = r.posts.lock();
                        posts.push(serde_json::from_str(&req.body).unwrap());
                        let body = json!({
                            "id": (80 + posts.len()).to_string(), "channel_id": "70",
                            "author": { "id": "7", "username": "bot", "discriminator": "0" },
                            "content": "", "timestamp": "2020-01-01T00:00:00Z", "tts": false,
                            "mention_everyone": false, "mentions": [], "mention_roles": [],
                            "attachments": [], "embeds": [], "pinned": false, "type": 0,
                        })
                        .to_string();
                        http_resp("200 OK", &body)
                    } else if replies.is_some()
                        && req.method == "DELETE"
                        && req.path == "/api/v10/channels/70/messages/14"
                    {
                        http_resp(
                            "403 Forbidden",
                            r#"{"message":"Missing Permissions","code":50013}"#,
                        )
                    } else if req.method == "GET" {
                        http_resp("404 Not Found", "")
                    } else {
                        http_resp("204 No Content", "")
                    };
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.flush();
                    let _ = stream.shutdown(std::net::Shutdown::Both);
                }
            });
            let http = Arc::new(
                serenity::http::HttpBuilder::new("token")
                    .proxy(format!("http://{addr}"))
                    .ratelimiter_disabled(true)
                    .build(),
            );
            Self {
                http,
                cache: serenity::cache::Cache::new(),
                lines,
                addr,
                stop,
                server: Some(server),
            }
        }
    }

    impl Drop for DiscordStub {
        fn drop(&mut self) {
            self.stop_server();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn default_velocity_counts_plain_messages_and_escalates() {
        let cfg = default_automod_config();
        let engine = AutomodEngine::new();
        for id in 1..=16 {
            if id == 15 {
                tokio::time::advance(Duration::from_millis(999)).await;
            } else if id == 16 {
                tokio::time::advance(Duration::from_millis(1)).await;
            }
            let text = format!("ordinary message {id}");
            let mut m = ch_msg(if id == 14 { 2 } else { 1 }, &text);
            m.message_id = id;
            let got = engine.evaluate(&cfg, &m).map(|a| {
                assert_eq!(a.rule_id, "velocity");
                (a.strikes, a.action.action)
            });
            let want = match id {
                9 => Some((1, "delete")),
                10 => Some((2, "timeout")),
                12 => Some((4, "kick")),
                13 => Some((5, "delete")),
                16 => Some((8, "delete")),
                _ => None,
            };
            assert_eq!(
                got.as_ref().map(|(s, a)| (*s, a.as_str())),
                want,
                "msg {id}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn velocity_counts_each_guild_and_author_separately() {
        let cfg = default_automod_config();
        let engine = AutomodEngine::new();
        let mut m = plain("ordinary message");
        for _ in 0..8 {
            for (guild, author) in [(1, 42), (2, 42), (1, 50)] {
                (m.guild_id, m.author_id) = (guild, author);
                m.message_id += 1;
                assert!(engine.evaluate(&cfg, &m).is_none(), "g={guild} a={author}");
            }
        }
        (m.guild_id, m.author_id) = (1, 42);
        m.message_id += 1;
        let a = engine.evaluate(&cfg, &m).expect("ninth message");
        assert_eq!(a.rule_id, "velocity");
    }

    #[tokio::test(start_paused = true)]
    async fn velocity_fallback_terminal_kind_and_winner_cooldown() {
        let terminal_cfg = |action: &str| {
            let mut cfg = default_automod_config();
            let rule = cfg.rules.get_mut("velocity").unwrap();
            rule.params["max_messages"] = json!(0);
            rule.actions.truncate(1);
            rule.actions[0].action = action.into();
            cfg
        };
        let p = plain("ordinary message");

        for terminal in ["log", "warn"] {
            let cfg = terminal_cfg(terminal);
            let engine = AutomodEngine::new();
            assert_eq!(engine.evaluate(&cfg, &p).unwrap().action.action, terminal);
            assert!(engine.evaluate(&cfg, &p).is_none());
        }

        for original in ["log", "timeout"] {
            let mut cfg = terminal_cfg(original);
            let engine = AutomodEngine::new();
            assert_eq!(engine.evaluate(&cfg, &p).unwrap().action.action, original);
            cfg.rules.get_mut("velocity").unwrap().actions[0].action = "kick".into();
            assert!(
                engine.evaluate(&cfg, &p).is_none(),
                "old {original} reservation"
            );
            tokio::time::advance(STRIKE_RETENTION).await;
            assert_eq!(engine.evaluate(&cfg, &p).unwrap().action.action, "kick");
            assert_eq!(engine.evaluate(&cfg, &p).unwrap().action.action, "delete");
        }

        let mut cfg = terminal_cfg("kick");
        cfg.rules.insert(
            CUSTOM_ID.into(),
            live_rule(json!({ "kind": "channel_content", "links": true }), "warn"),
        );
        let engine = AutomodEngine::new();
        assert_eq!(engine.evaluate(&cfg, &p).unwrap().action.action, "kick");

        let link = plain("https://example.com");
        let w = engine.evaluate(&cfg, &link).unwrap();
        assert_eq!(
            (w.rule_id.as_str(), w.action.action.as_str()),
            (CUSTOM_ID, "warn")
        );
        let del = engine.evaluate(&cfg, &p).expect("warning used no cooldown");
        assert_eq!(
            (del.rule_id.as_str(), del.action.action.as_str()),
            ("velocity", "delete")
        );
        assert!(engine.evaluate(&cfg, &p).is_none());

        cfg.rules.get_mut(CUSTOM_ID).unwrap().actions[0].action = "delete".into();
        assert_eq!(engine.evaluate(&cfg, &link).unwrap().rule_id, CUSTOM_ID);
        tokio::time::advance(VELOCITY_FALLBACK_DELETE_INTERVAL).await;
        assert_eq!(engine.evaluate(&cfg, &link).unwrap().rule_id, "velocity");
    }

    #[tokio::test]
    async fn velocity_fallback_after_rejoin_dispatches_only_when_live() {
        let app = TestApp::active("velocity_rejoin", None).await;
        app.enroll().await;

        let mut rule = default_automod_config().rules.remove("velocity").unwrap();
        rule.whitelist_channels = vec![71];
        rule.params["window_secs"] = json!(600);

        for (dry_run, author) in [(false, 99), (true, 100)] {
            rule.dry_run = dry_run;
            let (stub, reqs) = automod_log_stub(&app).await;
            let cfg = app.upsert_and_load("velocity", &rule).await;
            let member = test_member(10, author, &[]);
            let mut m = MsgCtx {
                author_id: author,
                content: "ordinary message",
                ..word_message(&[])
            };
            for id in 1..12 {
                m.message_id = id;
                app.automod.evaluate(&cfg, &m);
            }
            m.message_id = 12;
            let kick = app.automod.evaluate(&cfg, &m).unwrap();
            assert_eq!(kick.action.action, "kick");
            let inv = PendingInvocation {
                provided_member: Some(member.clone()),
                msg_id: Some(12),
                ..pending_inv(&member.user, &kick)
            };
            assert_eq!(exec_inv(&app, &stub, inv).await, !dry_run);

            app.automod.member_joined(10, author);
            m.message_id = 13;
            m.channel_id = 71;
            assert!(app.automod.evaluate(&cfg, &m).is_none());

            m.message_id = 14;
            m.channel_id = 70;
            let del = app
                .automod
                .evaluate(&cfg, &m)
                .expect("post-rejoin fallback");
            assert_eq!(
                (
                    del.rule_id.as_str(),
                    del.action.action.as_str(),
                    del.dry_run
                ),
                ("velocity", "delete", dry_run)
            );
            let inv = PendingInvocation {
                provided_member: Some(member.clone()),
                msg_id: Some(14),
                ..pending_inv(&member.user, &del)
            };
            assert_eq!(exec_inv(&app, &stub, inv).await, !dry_run);
            let seen = stub.finish();
            let log = "POST /api/v10/channels/90/messages";
            if dry_run {
                assert_eq!(seen, [log, log]);
            } else {
                assert_eq!(
                    seen,
                    [
                        "DELETE /api/v10/guilds/10/members/99",
                        log,
                        "DELETE /api/v10/channels/70/messages/14",
                        log,
                    ]
                );
            }
            for report in reqs.logs.lock().iter() {
                assert_eq!(embed_field(report, "Channel"), "<#70>");
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn velocity_history_is_bounded_and_supports_threshold_changes() {
        let mut cfg = default_automod_config();
        let engine = AutomodEngine::new();
        let mut m = plain("ordinary message");
        cfg.rules.get_mut("velocity").unwrap().params["max_messages"] = json!(u64::MAX);
        for _ in 0..20 {
            m.message_id += 1;
            assert!(engine.evaluate(&cfg, &m).is_none());
        }
        tokio::time::advance(Duration::from_secs(1)).await;
        for _ in 0..1023 {
            m.message_id += 1;
            assert!(engine.evaluate(&cfg, &m).is_none());
        }
        let key = (m.guild_id, m.author_id);
        assert_eq!(engine.state.get(&key).unwrap().velocity_events.len(), 1024);

        cfg.rules.get_mut("velocity").unwrap().params["max_messages"] = json!(1024);
        m.message_id += 1;
        assert!(engine.evaluate(&cfg, &m).is_none());

        cfg.rules.get_mut("velocity").unwrap().params["max_messages"] = json!(1023);
        tokio::time::advance(Duration::from_secs(9)).await;
        m.message_id += 1;
        let a = engine.evaluate(&cfg, &m).expect("over the limit");
        assert_eq!(
            (a.rule_id.as_str(), a.strikes, a.action.action.as_str()),
            ("velocity", 1, "delete")
        );

        tokio::time::advance(Duration::from_secs(1)).await;
        m.message_id += 1;
        assert!(engine.evaluate(&cfg, &m).is_none());

        tokio::time::advance(Duration::from_secs(590)).await;
        engine.prune();
        assert_eq!(engine.state.get(&key).unwrap().velocity_events.len(), 2);
        tokio::time::advance(Duration::from_secs(10)).await;
        engine.prune();
        assert!(!engine.state.contains_key(&key));
    }

    #[tokio::test(start_paused = true)]
    async fn strike_retention_expiry_and_out_of_order_timestamps() {
        let mut cfg = default_automod_config();
        cfg.rules.get_mut("velocity").unwrap().params["max_messages"] = json!(1);
        let retention = crate::types::AUTOMOD_WINDOW_MAX_SECS;

        // Ordinary messages before expiry do not keep expired velocity strikes alive.
        let engine = AutomodEngine::new();
        let mut m = plain("ordinary message");
        assert!(engine.evaluate(&cfg, &m).is_none());
        m.message_id += 1;
        assert_eq!(engine.evaluate(&cfg, &m).unwrap().strikes, 1);
        tokio::time::advance(Duration::from_secs(retention - 1)).await;
        m.message_id += 1;
        assert!(engine.evaluate(&cfg, &m).is_none());
        tokio::time::advance(Duration::from_secs(1)).await;
        engine.prune();
        m.message_id += 1;
        let a = engine.evaluate(&cfg, &m).expect("new velocity strike");
        assert_eq!((a.strikes, a.action.action.as_str()), (1, "delete"));

        // Expired strikes reset on the next burst without waiting for cleanup.
        let engine = AutomodEngine::new();
        let mut m = plain("ordinary message");
        assert!(engine.evaluate(&cfg, &m).is_none());
        m.message_id += 1;
        assert_eq!(engine.evaluate(&cfg, &m).unwrap().strikes, 1);
        tokio::time::advance(Duration::from_secs(retention - 1)).await;
        engine.prune();
        tokio::time::advance(Duration::from_secs(2)).await;
        m.message_id += 1;
        assert!(engine.evaluate(&cfg, &m).is_none());
        m.message_id += 1;
        let a = engine.evaluate(&cfg, &m).expect("new burst");
        assert_eq!((a.strikes, a.action.action.as_str()), (1, "delete"));

        // An older strike timestamp recorded out of order cannot shorten retention.
        let older = AutomodInstant::now();
        let newer = older + Duration::from_secs(10);
        let mut state = RuleState::default();
        assert_eq!(state.record_strike(newer), 1);
        assert_eq!(state.record_strike(older), 2);
        let check = older + STRIKE_RETENTION + Duration::from_secs(5);
        assert!(state.prune(check, STRIKE_RETENTION) == RuleRetention::Retained);
        assert_eq!(state.record_strike(check), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn dry_run_rules_log_alone_without_displacing_live_actions() {
        let mut cfg = default_automod_config();
        cfg.rules.get_mut("velocity").unwrap().dry_run = true;
        cfg.regexes = vec![normalize::compile_user_regex("scam").unwrap()].into();
        let engine = AutomodEngine::new();
        let mut m = plain("ordinary message");
        for id in 1..=9 {
            m.message_id = id;
            let got = engine.evaluate(&cfg, &m).map(|a| a.rule_id);
            assert_eq!(got, (id == 9).then(|| "velocity".to_owned()), "msg {id}");
        }
        m.message_id = 10;
        m.content = "scam";
        let a = engine.evaluate(&cfg, &m).expect("live badword");
        assert_eq!(
            (a.rule_id.as_str(), a.action.action.as_str()),
            ("badword", "delete")
        );

        let mut cfg = default_automod_config();
        cfg.rules.get_mut("known_spam").unwrap().dry_run = true;
        cfg.regexes = vec![normalize::compile_user_regex("scam").unwrap()].into();
        cfg.known_spam =
            jmodguard::known_spam::CompiledList::new(&[jmodguard::known_spam::Entry::new(
                "url",
                "tinyurl.com/*",
                None,
            )
            .unwrap()]);
        let engine = AutomodEngine::new();
        let alone = engine
            .evaluate(&cfg, &plain("link tinyurl.com/abc"))
            .unwrap();
        assert_eq!(alone.rule_id, "known_spam");
        let both = engine
            .evaluate(&cfg, &ch_msg(2, "scam tinyurl.com/abc"))
            .unwrap();
        assert_eq!(
            (both.rule_id.as_str(), both.action.action.as_str()),
            ("badword", "delete")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn dry_run_and_live_strike_ladders_stay_isolated() {
        // Dry-run strikes do not carry into live enforcement.
        let mut cfg = default_automod_config();
        cfg.rules.get_mut("velocity").unwrap().dry_run = true;
        let engine = AutomodEngine::new();
        let mut m = plain("ordinary message");
        for id in 1..=12 {
            m.message_id = id;
            let a = engine.evaluate(&cfg, &m);
            if id == 12 {
                assert_eq!(a.unwrap().action.action, "kick");
            }
        }
        cfg.rules.get_mut("velocity").unwrap().dry_run = false;
        m.message_id = 13;
        let a = engine.evaluate(&cfg, &m).expect("first live action");
        assert_eq!(
            (a.rule_id.as_str(), a.strikes, a.action.action.as_str()),
            ("velocity", 1, "delete")
        );

        // A dry-run trial neither adds to nor erases live strikes.
        let mut cfg = default_automod_config();
        cfg.rules.get_mut("velocity").unwrap().params["max_messages"] = json!(1);
        let engine = AutomodEngine::new();
        let mut m = plain("ordinary message");
        assert!(engine.evaluate(&cfg, &m).is_none());
        m.message_id += 1;
        assert_eq!(engine.evaluate(&cfg, &m).unwrap().strikes, 1);
        cfg.rules.get_mut("velocity").unwrap().dry_run = true;
        tokio::time::advance(Duration::from_secs(20)).await;
        for strikes in [None, Some(1), Some(2)] {
            m.message_id += 1;
            assert_eq!(engine.evaluate(&cfg, &m).map(|a| a.strikes), strikes);
        }
        cfg.rules.get_mut("velocity").unwrap().dry_run = false;
        tokio::time::advance(Duration::from_secs(20)).await;
        m.message_id += 1;
        assert!(engine.evaluate(&cfg, &m).is_none());
        m.message_id += 1;
        let a = engine.evaluate(&cfg, &m).expect("live escalation");
        assert_eq!((a.strikes, a.action.action.as_str()), (2, "timeout"));

        // A late stale dry-run evaluation cannot reset the live ladder.
        let mut stale = default_automod_config();
        let v = stale.rules.get_mut("velocity").unwrap();
        v.params["max_messages"] = json!(1);
        v.dry_run = true;
        let engine = AutomodEngine::new();
        let mut m = plain("ordinary message");
        assert!(engine.evaluate(&cfg, &m).is_none());
        m.message_id += 1;
        assert_eq!(engine.evaluate(&cfg, &m).unwrap().strikes, 1);
        m.message_id += 1;
        assert!(engine.evaluate(&stale, &m).unwrap().dry_run);
        m.message_id += 1;
        let a = engine.evaluate(&cfg, &m).expect("escalation");
        assert_eq!((a.strikes, a.action.action.as_str()), (2, "timeout"));
    }

    // The mode can change while the executor awaits enrollment and reloads configuration.
    #[tokio::test]
    async fn a_mode_switch_before_execution_never_makes_an_action_live() {
        let core = CoreTemplate::new();
        let user = test_user(99);
        for selected_dry in [true, false] {
            let app = TestApp::active("mode_switch", Some(&core)).await;
            app.enroll().await;
            let mut rule = crate::defaults::default_rules().remove(0);
            rule.dry_run = selected_dry;
            let cfg = app.upsert_and_load("mention_spam", &rule).await;
            let m = MsgCtx {
                everyone_mentions: 6,
                ..word_message(&[])
            };
            let pending = AutomodEngine::new()
                .evaluate(&cfg, &m)
                .expect("mention spam ban");
            assert_eq!(
                (pending.action.action.as_str(), pending.dry_run),
                ("ban", selected_dry)
            );

            rule.dry_run = !selected_dry;
            app.upsert_and_load("mention_spam", &rule).await;
            let stub = DiscordStub::start();
            let live = exec(&app, &stub, &user, &pending).await;
            let seen = stub.finish();
            assert!(!live, "selected dry-run={selected_dry}");
            assert!(seen.is_empty(), "selected dry-run={selected_dry}: {seen:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn velocity_evaluates_by_arrival_time_even_out_of_order() {
        let mut cfg = default_automod_config();
        let velocity = cfg.rules.get_mut("velocity").unwrap();
        velocity.params["max_messages"] = json!(1);
        velocity.params["window_secs"] = json!(1);
        let start = AutomodInstant::now();
        let at_ms = |id: u64, ms: u64| MsgCtx {
            message_id: id,
            received: Some(start + Duration::from_millis(ms)),
            ..plain("ordinary message")
        };
        tokio::time::advance(Duration::from_secs(5)).await;

        for order in [[0, 1500], [1500, 0]] {
            let engine = AutomodEngine::new();
            for (id, ms) in order.into_iter().enumerate() {
                assert!(
                    engine.evaluate(&cfg, &at_ms(id as u64, ms)).is_none(),
                    "{order:?}"
                );
            }
        }
        let engine = AutomodEngine::new();
        assert!(engine.evaluate(&cfg, &at_ms(1, 0)).is_none());
        assert_eq!(engine.evaluate(&cfg, &at_ms(2, 500)).unwrap().strikes, 1);

        let run = |order: &[u64]| {
            let engine = AutomodEngine::new();
            order
                .iter()
                .filter_map(|&ms| {
                    engine.evaluate(&cfg, &at_ms(ms, ms)).map(|a| {
                        assert_eq!(a.evidence["message_id"], ms);
                        (ms, a.action.action)
                    })
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            run(&[0, 750, 1500]),
            [(750, "delete".to_owned()), (1500, "timeout".to_owned())]
        );
        for order in [
            [750, 0, 1500],
            [0, 1500, 750],
            [1500, 750, 0],
            [750, 1500, 0],
        ] {
            for (struck, _) in run(&order) {
                assert_ne!(struck, 0, "order {order:?} struck message under limit");
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn builtin_legacy_windows_clamp_to_retained_history() {
        tokio::time::advance(Duration::from_secs(700)).await;
        let cases = [
            (0, 500, true),
            (0, 2000, false),
            (601, 599_000, true),
            (601, 600_500, false),
            (u64::MAX, 599_000, true),
            (u64::MAX, 601_000, false),
        ];
        for id in ["mention_spam", "velocity"] {
            for (window, age_ms, expected) in cases {
                let engine = AutomodEngine::new();
                let now = AutomodInstant::now();
                let idx = if id == "mention_spam" { 0 } else { 6 };
                let mut rule = crate::defaults::default_rules()[idx].clone();
                rule.params =
                    json!({"window_secs": window, "max_mentions_in_window": 1, "max_messages": 1});
                let at = now - Duration::from_millis(age_ms);
                let mut bucket = AuthorState::default();
                if id == "velocity" {
                    bucket.velocity_events.extend([at, now]);
                } else {
                    bucket
                        .mention_events
                        .push_back(MentionEvent { at, count: 1 });
                }
                engine.state.insert((1, 42), bucket);
                let triggered = || {
                    let Some(b) = engine.state.get(&(1, 42)) else {
                        return false;
                    };
                    if id == "mention_spam" {
                        b.mentions_over_limit(&rule, 1, now)
                    } else {
                        b.velocity_over_limit(&rule, b.velocity_events.len() - 1)
                    }
                };
                assert_eq!(triggered(), expected, "{id}: window {window}, age {age_ms}");
                engine.prune();
                assert_eq!(
                    triggered(),
                    expected,
                    "pruning must agree with effective window"
                );
            }
        }
    }

    #[tokio::test]
    async fn honeypot_role_added_helper() {
        let mut honeypot = live_rule(json!({ "kind": "honeypot_role", "role_id": "99" }), "kick");
        honeypot.actions.insert(0, action_def("log"));
        let mut rules = HashMap::from([(CUSTOM_ID.to_owned(), honeypot)]);
        let (matched_id, rule, primary) =
            jmodguard::custom_rules::honeypot_role_added(&rules, &[99], 42, &[], false).unwrap();
        assert_eq!((matched_id, primary.action.as_str()), (CUSTOM_ID, "kick"));
        let pending = PendingAction::from_custom(matched_id, rule, primary, json!({}), false);
        let acts: Vec<_> = pending
            .actions()
            .iter()
            .map(|a| a.action.as_str())
            .collect();
        assert_eq!(acts, ["log", "kick"]);
        let app = TestApp::active("honeypot_log", None).await;
        let (stub, reqs) = automod_log_stub(&app).await;
        app.upsert_and_load(CUSTOM_ID, rule).await;
        let user = test_user(42);
        let inv = PendingInvocation {
            msg_id: None,
            msg_channel: None,
            ..pending_inv(&user, &pending)
        };
        exec_inv(&app, &stub, inv).await;
        assert_eq!(embed_field(&reqs.logs.lock()[0], "Channel"), "none");
        assert!(
            jmodguard::custom_rules::honeypot_role_added(&rules, &[], 42, &[], false).is_none()
        );
        rules.get_mut(CUSTOM_ID).unwrap().whitelist_users = vec![42];
        assert!(
            jmodguard::custom_rules::honeypot_role_added(&rules, &[99], 42, &[], false).is_none()
        );
        rules.get_mut(CUSTOM_ID).unwrap().whitelist_users.clear();
        rules.get_mut(CUSTOM_ID).unwrap().dry_run = true;
        assert!(
            jmodguard::custom_rules::honeypot_role_added(&rules, &[99], 42, &[], false).is_some()
        );
        rules.get_mut(CUSTOM_ID).unwrap().dry_run = false;
        rules.get_mut(CUSTOM_ID).unwrap().skip_moderators = true;
        assert!(
            jmodguard::custom_rules::honeypot_role_added(&rules, &[99], 42, &[], true).is_none()
        );
    }

    #[tokio::test]
    async fn unknown_mention_permission_deletes_without_kick_or_ban() {
        // The guild is cached but the author's member data is not.
        let guild = Guild::default();
        let scope = crate::commands::author_message_scope(
            0,
            Some(&guild),
            ChannelId::new(70),
            UserId::new(99),
            None,
        );
        assert_eq!(scope.mention, crate::commands::MentionPermission::Unknown);
        let rule = live_rule(json!({ "kind": "everyone_attempt" }), "ban");
        let cfg = single_rule_cfg(CUSTOM_ID, rule.clone(), HashMap::new());
        let m = MsgCtx {
            content: "@everyone",
            everyone_mentions: 1,
            is_moderator: scope.is_moderator,
            can_mention_everyone: scope.mention == crate::commands::MentionPermission::Allowed,
            mention_permission_unknown: scope.mention
                == crate::commands::MentionPermission::Unknown,
            ..word_message(&[])
        };
        let pending = AutomodEngine::new()
            .evaluate(&cfg, &m)
            .expect("unknown permission matches");
        assert!(pending.mention_permission_unknown && pending.action.action == "ban");

        let app = TestApp::active("mention_unknown", None).await;
        let (stub, _) = automod_log_stub(&app).await;
        app.upsert_and_load(CUSTOM_ID, &rule).await;
        exec(&app, &stub, &test_user(99), &pending).await;
        let seen = stub.finish();
        assert!(
            seen.contains(&"DELETE /api/v10/channels/70/messages/42".to_owned()),
            "{seen:?}"
        );
        assert!(
            seen.iter()
                .all(|l| !l.contains("/bans/") && !l.contains("/members/")),
            "{seen:?}"
        );
    }

    // Exercise persisted action JSON -> matcher -> executor -> actual HTTP request.
    #[tokio::test]
    async fn ban_purge_mention_spam_preserves_legacy_and_dry_run() {
        let id = "mention_spam";
        #[derive(Clone, Copy)]
        enum ConfigEdit {
            Disable,
            Unrelated,
        }
        use ConfigEdit::{Disable, Unrelated};

        let ban_lookup = ("GET", "/api/v10/guilds/10/bans/99");
        let ban = ("PUT", "/api/v10/guilds/10/bans/99");
        let first_sweep = ("DELETE", "/api/v10/channels/71/messages/41");
        let core = CoreTemplate::new();
        let user = test_user(99);
        for (stored_purge, days, dry, seconds, edit_on) in [
            (None, 0, false, 0, None),
            (Some(false), 0, false, 0, None),
            (Some(true), 0, false, 3600, None),
            (None, 1, false, 86400, None),
            (None, 7, false, 604800, None),
            (Some(true), 1, false, 3600, None),
            (Some(true), 0, true, 3600, None),
            (Some(false), 0, false, 0, Some((ban_lookup, Disable))),
            (Some(true), 0, false, 3600, Some((ban_lookup, Disable))),
            (Some(true), 0, false, 3600, Some((ban, Disable))),
            (Some(true), 0, false, 3600, Some((ban, Unrelated))),
            (Some(true), 0, false, 3600, Some((first_sweep, Disable))),
        ] {
            let app = TestApp::active("ban_purge", Some(&core)).await;
            app.enroll().await;
            let mut rule = crate::defaults::default_rules().remove(0);
            assert_eq!(
                rule.actions[0].delete_days, 1,
                "shipped default remains one day"
            );
            rule.dry_run = dry;
            rule.actions[0].delete_days = days;
            let mut val = serde_json::to_value(&rule).unwrap();
            val["actions"][0]
                .as_object_mut()
                .unwrap()
                .remove("purge_last_hour");
            if let Some(value) = stored_purge {
                val["actions"][0]["purge_last_hour"] = value.into();
            }
            let (data, rule_id) = (val.to_string(), id.to_owned());
            app.db
                .with_conn(move |conn| {
                    use db::SqlExecutor;
                    conn.execute_bounded(
                        "INSERT OR REPLACE INTO rules(guild_id,rule_id,data) VALUES (10,?1,?2)",
                        db::params![rule_id, data],
                        1,
                    )?;
                    Ok(())
                })
                .await
                .unwrap();
            let cfg = app.configs.get(&app.db, 10).await.unwrap();
            let m = MsgCtx {
                everyone_mentions: 6,
                ..word_message(&[])
            };
            let pending = AutomodEngine::new()
                .evaluate(&cfg, &m)
                .expect("real rule match");
            assert_eq!(pending.rule_id, id);
            app.recent_messages
                .remember(10, 99, 71, 41, app.now_ms - 1_800_000);
            if edit_on.is_some_and(|(route, _)| route == first_sweep) {
                app.recent_messages
                    .remember(10, 99, 72, 40, app.now_ms - 2_000_000);
            }
            let gate_pair = edit_on.map(|((method, path), _)| request_gate(method, path));
            let stub = DiscordStub::bind(gate_pair.as_ref().map(|(_, r)| Arc::clone(r)));
            let execute = exec(&app, &stub, &user, &pending);
            let edit = async {
                if let (Some((route, edit)), Some((release, requests))) = (edit_on, gate_pair) {
                    wait_gate(&requests).await;
                    let write_gen = app.db.config_write_generation();
                    let writer = (route == first_sweep).then(|| app.open_writer());
                    let db = writer.as_ref().unwrap_or(&app.db);
                    let saved = match edit {
                        Disable => {
                            rule.enabled = false;
                            db::upsert_rule(db, 10, id, &rule).await
                        }
                        Unrelated => {
                            let mut u = cfg.rules["velocity"].clone();
                            u.log_automod = !u.log_automod;
                            db::upsert_rule(db, 10, "velocity", &u).await
                        }
                    };
                    release.send(()).unwrap();
                    saved.unwrap();
                    assert_eq!(
                        app.db.config_write_generation() == write_gen,
                        writer.is_some()
                    );
                }
            };
            tokio::join!(execute, edit);
            let seen = stub.finish();
            let dis_before = edit_on.is_some_and(|(r, _)| r == ban_lookup);
            let dis_during = edit_on.is_some_and(|(r, e)| r == ban && matches!(e, Disable));
            let bans: Vec<_> = seen
                .iter()
                .filter(|l| l.starts_with("PUT ") && l.contains("/bans/99"))
                .collect();
            if dry {
                assert!(seen.is_empty(), "dry-run must not ban/purge: {seen:?}");
            } else if dis_before {
                assert_eq!(seen, ["GET /api/v10/guilds/10/bans/99"]);
            } else {
                assert_eq!(
                    bans.len(),
                    1,
                    "{id} purge={stored_purge:?}, days={days}: {seen:?}"
                );
                assert_ban_request(bans[0], 10, 99, seconds);
            }
            assert_eq!(
                seen.iter()
                    .any(|l| l == "DELETE /api/v10/channels/71/messages/41"),
                !dry && seconds > 0 && !dis_before && !dis_during,
                "{seen:?}"
            );
            assert!(
                !seen
                    .iter()
                    .any(|l| l == "DELETE /api/v10/channels/72/messages/40"),
                "{seen:?}"
            );
            assert!(
                !seen
                    .iter()
                    .any(|l| l.starts_with("GET ") && l.contains("/messages")),
                "{seen:?}"
            );
        }
    }

    #[tokio::test]
    async fn badword_ban_purge_rechecks_after_concurrent_save() {
        let core = CoreTemplate::new();
        let user = test_user(99);
        let content = format!("{} s c 4 m", "z".repeat(2000));
        for (method, remove_pattern) in
            [("GET", true), ("PUT", true), ("GET", false), ("PUT", false)]
        {
            let app = TestApp::active("badword_ban_purge", Some(&core)).await;
            app.enroll().await;
            let mut rule = word_ban_rule(false);
            rule.params = json!({});
            rule.actions[0].purge_last_hour = true;
            db::upsert_rule(&app.db, 10, "badword", &rule)
                .await
                .unwrap();
            let pattern_id = db::add_badword(&app.db, 10, "scam$", None).await.unwrap();
            db::add_badword(&app.db, 10, "unmatched-pattern", None)
                .await
                .unwrap();
            let cfg = app.configs.get(&app.db, 10).await.unwrap();
            let m = MsgCtx {
                content: &content,
                ..word_message(&[])
            };
            let pending = app.automod.evaluate(&cfg, &m).expect("badword match");
            assert_eq!(pending.rule_id, "badword");
            assert!(
                !pending.evidence["content"]
                    .as_str()
                    .unwrap()
                    .contains("s c 4 m")
            );
            app.recent_messages
                .remember(10, 99, 71, 41, app.now_ms - 1_800_000);

            let (release, requests) = request_gate(method, "/api/v10/guilds/10/bans/99");
            let stub = DiscordStub::bind(Some(Arc::clone(&requests)));
            let execute = exec(&app, &stub, &user, &pending);
            let save = async {
                wait_gate(&requests).await;
                let generation = app.db.config_write_generation();
                if remove_pattern {
                    db::delete_badword(&app.db, pattern_id, 10).await.unwrap();
                } else {
                    let mut u = cfg.rules["velocity"].clone();
                    u.log_automod = !u.log_automod;
                    db::upsert_rule(&app.db, 10, "velocity", &u).await.unwrap();
                }
                assert_ne!(app.db.config_write_generation(), generation);
                release.send(()).unwrap();
            };
            tokio::join!(execute, save);
            let seen = stub.finish();
            match (method, remove_pattern) {
                ("GET", true) => assert_eq!(seen, ["GET /api/v10/guilds/10/bans/99"]),
                ("PUT", true) => {
                    assert_eq!(seen.len(), 2, "{seen:?}");
                    assert_eq!(seen[0], "GET /api/v10/guilds/10/bans/99");
                    assert_ban_request(&seen[1], 10, 99, 3600);
                }
                (_, false) => {
                    assert_eq!(seen.len(), 3, "{method}: {seen:?}");
                    assert_eq!(seen[0], "GET /api/v10/guilds/10/bans/99");
                    assert_ban_request(&seen[1], 10, 99, 3600);
                    assert_eq!(seen[2], "DELETE /api/v10/channels/71/messages/41");
                }
                _ => unreachable!(),
            }
        }
    }

    #[tokio::test]
    async fn custom_ban_purge_rechecks_effective_matchers_with_unchanged_rule_rows() {
        const SWEEP: &str = "DELETE /api/v10/channels/71/messages/41";
        let core = CoreTemplate::new();
        let user = test_user(99);
        for kind in ["pattern", "word"] {
            for still_matches in [false, true] {
                let app = TestApp::active("custom_ban_purge", Some(&core)).await;
                app.enroll().await;
                let mut rule = word_ban_rule(false);
                if kind == "pattern" {
                    rule.params = json!({"kind": kind, "pattern": "scam$"});
                }
                rule.actions[0].purge_last_hour = true;
                let cfg = app.upsert_and_load(CUSTOM_ID, &rule).await;
                let tail = if kind == "pattern" {
                    "s c 4 m"
                } else {
                    "sp4mw0rd"
                };
                let content = format!("{} {tail}", "z".repeat(2000));
                let m = MsgCtx {
                    content: &content,
                    ..word_message(&[])
                };
                let pending = app.automod.evaluate(&cfg, &m).expect("custom match");
                assert_eq!(pending.rule_id, CUSTOM_ID);
                assert!(!pending.evidence["content"].as_str().unwrap().contains(tail));
                app.recent_messages
                    .remember(10, 99, 71, 41, app.now_ms - 1_800_000);

                let mut edited = test_cfg(&cfg.rules, &cfg.custom_patterns);
                if kind == "pattern" {
                    let pat = if still_matches { "cam$" } else { "innocent$" };
                    edited.custom_patterns.insert(
                        CUSTOM_ID.into(),
                        normalize::compile_user_regex(pat).unwrap(),
                    );
                } else {
                    let words = if still_matches {
                        ["spamword", "extra"]
                    } else {
                        ["safe", "extra"]
                    };
                    let mut er = cfg.rules[CUSTOM_ID].clone();
                    er.params["words"] = json!(words);
                    let dict = jmodguard::custom_rules::WordDictionary::from_rule(&er).unwrap();
                    edited.custom_words.insert(CUSTOM_ID.into(), dict);
                }
                assert_eq!(app.automod.evaluate(&edited, &m).is_some(), still_matches);

                let (release, requests) = request_gate("PUT", "/api/v10/guilds/10/bans/99");
                let stub = DiscordStub::bind(Some(Arc::clone(&requests)));
                let execute = exec(&app, &stub, &user, &pending);
                let edit = async {
                    wait_gate(&requests).await;
                    app.configs.replace_cached_matchers_for_test(10, edited);
                    release.send(()).unwrap();
                };
                tokio::join!(execute, edit);
                let seen = stub.finish();
                assert_eq!(seen[0], "GET /api/v10/guilds/10/bans/99");
                assert_ban_request(&seen[1], 10, 99, 3600);
                assert_eq!(
                    &seen[2..],
                    if still_matches { &[SWEEP][..] } else { &[] },
                    "{kind}, still={still_matches}: {seen:?}",
                );
            }
        }
    }

    #[tokio::test]
    async fn custom_actions_recheck_matchers_and_scope_before_dispatch() {
        let app = TestApp::active("custom_action_matcher", None).await;
        db::enroll_guild(&app.db, 10, 100).await.unwrap().unwrap();
        let writer = app.open_writer();
        let member = test_member(10, 99, &[7]);
        let mut expected_warns = 0;
        let edits: &[(&str, bool, RuleEdit)] = &[
            ("user exemption on separate connection", true, |r| {
                r.whitelist_users = vec![99]
            }),
            ("channel allowlist", false, |r| {
                r.include_channels = vec![71]
            }),
            ("changed channel allowlist admitting channel", false, |r| {
                r.include_channels = vec![70, 71]
            }),
            ("channel exemption", false, |r| {
                r.whitelist_channels = vec![70]
            }),
            ("role exemption", false, |r| r.whitelist_roles = vec![7]),
        ];
        for (action, request) in [
            ("delete", Some("DELETE /api/v10/channels/70/messages/42")),
            ("kick", Some("DELETE /api/v10/guilds/10/members/99")),
            ("timeout", Some("PATCH /api/v10/guilds/10/members/99")),
            ("warn", None),
        ] {
            for kind in ["pattern", "word"] {
                let mut rule = word_ban_rule(false);
                (rule.log_automod, rule.open_case) = (false, false);
                rule.actions[0].action = action.into();
                rule.actions[0].duration_minutes = if action == "timeout" { 5 } else { 0 };
                if kind == "pattern" {
                    rule.params = json!({ "kind": kind, "pattern": "^spamword$" });
                }
                let cfg = app.upsert_and_load(CUSTOM_ID, &rule).await;
                let pending = AutomodEngine::new()
                    .evaluate(&cfg, &word_message(&[7]))
                    .unwrap_or_else(|| panic!("{action}/{kind} must match"));
                assert_eq!(pending.rule_id, CUSTOM_ID);
                let stub = DiscordStub::start();
                let run = || {
                    exec_inv(
                        &app,
                        &stub,
                        PendingInvocation {
                            provided_member: Some(member.clone()),
                            ..pending_inv(&member.user, &pending)
                        },
                    )
                };
                run().await;
                expected_warns += usize::from(action == "warn");
                assert_eq!(
                    db::list_warns(&app.db, 10, 99).await.unwrap().len(),
                    expected_warns
                );
                for &(scope, use_writer, mutate) in edits {
                    let mut edited = rule.clone();
                    mutate(&mut edited);
                    let write_gen = app.db.config_write_generation();
                    let db = if use_writer { &writer } else { &app.db };
                    db::upsert_rule(db, 10, CUSTOM_ID, &edited).await.unwrap();
                    assert_eq!(app.db.config_write_generation() == write_gen, use_writer);
                    run().await;
                    assert_eq!(
                        stub.lines.lock().as_slice(),
                        request.as_slice(),
                        "{action}/{kind} {scope}"
                    );
                    assert_eq!(
                        db::list_warns(&app.db, 10, 99).await.unwrap().len(),
                        expected_warns,
                        "{action}/{kind} {scope}"
                    );
                }
                if kind == "pattern" {
                    rule.params["pattern"] = "^safe$".into();
                } else {
                    rule.params["words"] = json!(["safe"]);
                }
                db::upsert_rule(&app.db, 10, CUSTOM_ID, &rule)
                    .await
                    .unwrap();
                run().await;
                assert_eq!(stub.finish(), request.as_slice(), "{action}/{kind}");
                assert_eq!(
                    db::list_warns(&app.db, 10, 99).await.unwrap().len(),
                    expected_warns
                );
            }
        }
        drop(writer);
    }

    #[tokio::test]
    async fn pending_custom_delete_rechecks_rule_after_wait() {
        const OTHER: &str = "custom:fedcba9876543210";
        let core = CoreTemplate::new();
        let user = test_user(99);
        for (method, path) in [
            ("GET", "/api/v10/guilds/10/members/99"),
            ("POST", "/api/v10/channels/90/messages"),
        ] {
            let app = TestApp::active("delete_disabled", Some(&core)).await;
            let mut rule = word_ban_rule(false);
            rule.log_automod = false;
            rule.actions[0].action = "delete".into();
            rule.include_channels = vec![70];
            let mut other = rule.clone();
            other.include_channels = vec![71];
            if method == "GET" {
                rule.whitelist_roles = vec![77];
                rule.actions[0].action = "ban".into();
            } else {
                rule.actions.insert(0, action_def("log"));
                db::upsert_log_channel(&app.db, 10, "automod", 90)
                    .await
                    .unwrap();
            }
            db::upsert_rule(&app.db, 10, CUSTOM_ID, &rule)
                .await
                .unwrap();
            let cfg = app.upsert_and_load(OTHER, &other).await;
            let mut m = word_message(&[]);
            let engine = AutomodEngine::new();
            let mut pending = engine.evaluate(&cfg, &m).unwrap();
            assert_eq!(pending.rule_id, CUSTOM_ID);
            pending.mention_permission_unknown = method == "GET";
            (m.channel_id, m.message_id) = (71, 43);
            let unrelated = engine.evaluate(&cfg, &m).unwrap();
            assert_eq!(unrelated.rule_id, OTHER);

            let (release, mut reqs) = request_gate(method, path);
            Arc::get_mut(&mut reqs).unwrap().member = Some(test_member(10, 99, &[]));
            let stub = DiscordStub::bind(Some(Arc::clone(&reqs)));
            let run = |p, ch, mid| {
                exec_inv(
                    &app,
                    &stub,
                    PendingInvocation {
                        msg_id: Some(mid),
                        msg_channel: Some(ch),
                        ..pending_inv(&user, p)
                    },
                )
            };
            let disable = async {
                wait_gate(&reqs).await;
                rule.enabled = false;
                let saved = db::upsert_rule(&app.db, 10, CUSTOM_ID, &rule).await;
                release.send(()).unwrap();
                saved.unwrap();
            };
            tokio::join!(run(&pending, 70, 42), disable);
            run(&unrelated, 71, 43).await;

            (m.channel_id, m.message_id) = (70, 44);
            assert!(
                engine
                    .evaluate(&app.configs.get(&app.db, 10).await.unwrap(), &m)
                    .is_none()
            );
            rule.enabled = true;
            let cfg = app.upsert_and_load(CUSTOM_ID, &rule).await;
            let mut fresh = engine.evaluate(&cfg, &m).unwrap();
            fresh.mention_permission_unknown = method == "GET";
            run(&fresh, 70, 44).await;

            let seen = stub.finish();
            let deletes: Vec<_> = seen.iter().filter(|l| l.starts_with("DELETE ")).collect();
            assert_eq!(
                deletes,
                [
                    "DELETE /api/v10/channels/71/messages/43",
                    "DELETE /api/v10/channels/70/messages/44"
                ],
                "{method} {path}: {seen:?}"
            );
        }
    }

    #[tokio::test]
    async fn channel_reply_uses_the_rule_admitted_for_delete() {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum Edit {
            BeforeDispatch,
            TriggerBeforeDispatch,
            ScopeBeforeDispatch,
            UnrelatedDuringDelete,
            TemplateDuringDelete,
            DisableDuringDelete,
        }
        use Edit::*;

        const DELETE: &str = "/api/v10/channels/70/messages/42";
        let core = CoreTemplate::new();
        let user = test_user(99);
        for edit in [
            BeforeDispatch,
            TriggerBeforeDispatch,
            ScopeBeforeDispatch,
            UnrelatedDuringDelete,
            TemplateDuringDelete,
            DisableDuringDelete,
        ] {
            let app = TestApp::active("reply_dispatch", Some(&core)).await;
            let mut rule = word_ban_rule(false);
            (rule.log_automod, rule.open_case) = (false, false);
            rule.actions[0].action = "delete".into();
            rule.actions.push(action_def("channel_reply"));
            rule.params["channel_reply"] =
                json!({ "template": "Original", "delete_after_seconds": 0 });
            let cfg = app.upsert_and_load(CUSTOM_ID, &rule).await;
            let pending = app.automod.evaluate(&cfg, &word_message(&[])).unwrap();
            assert_eq!(pending.rule_id, CUSTOM_ID);

            let changes_match = matches!(edit, TriggerBeforeDispatch | ScopeBeforeDispatch);
            let gated = edit != BeforeDispatch && !changes_match;
            let (release, requests) = if gated {
                let (tx, req) = request_gate("DELETE", DELETE);
                (Some(tx), req)
            } else {
                (None, Arc::new(ReplyRequests::default()))
            };
            let stub = DiscordStub::bind(Some(Arc::clone(&requests)));
            let execution = exec(&app, &stub, &user, &pending);
            let save = async {
                if gated {
                    wait_gate(&requests).await;
                }
                match edit {
                    UnrelatedDuringDelete => {
                        let mut v = cfg.rules["velocity"].clone();
                        v.log_automod = !v.log_automod;
                        db::upsert_rule(&app.db, 10, "velocity", &v).await.unwrap();
                    }
                    _ => {
                        rule.enabled = edit != DisableDuringDelete;
                        rule.params["channel_reply"] =
                            json!({ "template": "Updated", "delete_after_seconds": 1 });
                        if edit == TriggerBeforeDispatch {
                            rule.params["words"] = json!(["differentword"]);
                        } else if edit == ScopeBeforeDispatch {
                            rule.whitelist_channels.push(70);
                        }
                        db::upsert_rule(&app.db, 10, CUSTOM_ID, &rule)
                            .await
                            .unwrap();
                    }
                }
                if let Some(release) = release {
                    release.send(()).unwrap();
                }
            };
            if gated {
                assert!(tokio::join!(execution, save).0);
            } else {
                save.await;
                if changes_match {
                    let cur = app.configs.get(&app.db, 10).await.unwrap();
                    assert_eq!(cur.rules[CUSTOM_ID].actions, cfg.rules[CUSTOM_ID].actions);
                    let hit = AutomodEngine::new().evaluate(&cur, &word_message(&[]));
                    assert!(hit.is_none_or(|m| m.rule_id != CUSTOM_ID), "{edit:?}");
                }
                assert!(execution.await);
            }
            let observed = requests.posts.lock().clone();
            if edit == BeforeDispatch && observed.first().is_some_and(|p| p["content"] == "Updated")
            {
                tokio::time::timeout(Duration::from_secs(5), requests.deleted.notified())
                    .await
                    .expect("reply uses updated expiry");
            }
            let seen = stub.finish();
            if changes_match {
                assert!(seen.is_empty(), "{edit:?}: {seen:?}");
            } else {
                assert_eq!(seen.first(), Some(&format!("DELETE {DELETE}")), "{edit:?}");
            }
            let content: Vec<_> = observed.iter().map(|p| p["content"].as_str()).collect();
            let expected: &[_] = match edit {
                BeforeDispatch => &[Some("Updated")],
                UnrelatedDuringDelete => &[Some("Original")],
                _ => &[],
            };
            assert_eq!(content, expected, "{edit:?}");
        }
    }

    #[derive(Clone, Copy)]
    enum PresetEdit {
        Disable,
        DisableOnSeparateConnection,
        RemoveChannel,
        DryRun,
        SkipRole,
        LogOnly,
        ReplyText,
    }

    #[derive(Clone, Copy)]
    enum DiscordWait {
        BeforeDispatch,
        Member,
        Delete,
        DeleteAfterLog,
        BanLookup,
    }

    async fn edit_preset_during_discord_wait(
        core: &CoreTemplate,
        edit: PresetEdit,
        wait: DiscordWait,
    ) {
        let app = TestApp::active("preset_dispatch", Some(core)).await;
        let enrollment = app.enroll().await;
        let wire = scope_wire(&enrollment);
        let (store, scope) = app.tenant.live(enrollment).await.unwrap();
        let channels = [70, 71]
            .into_iter()
            .map(|id| db::guild_data::ServerChannelName {
                id: id.to_string(),
                name: format!("channel-{id}"),
                kind: "text".into(),
                parent_id: None,
                position: 0,
            })
            .collect();
        store
            .replace_server_names(
                scope,
                db::guild_data::ServerNames {
                    channels,
                    ..Default::default()
                },
                1,
            )
            .await
            .unwrap();
        db::upsert_log_channel(&app.db, 10, "automod", 90)
            .await
            .unwrap();

        let mut rule = media_rule();
        rule.include_channels.push(71);
        rule.log_automod = false;
        rule.actions[0].reason = "Links or media are blocked here".into();
        if matches!(wait, DiscordWait::BanLookup) {
            rule.actions[0].action = "ban".into();
        }
        for (action, reason) in [("log", ""), ("channel_reply", "Explain the channel rule")] {
            rule.actions.push(ActionDef {
                reason: reason.into(),
                ..action_def(action)
            });
        }
        if matches!(wait, DiscordWait::DeleteAfterLog) {
            rule.actions.swap(0, 1);
        }
        rule.params["channel_reply"] =
            json!({ "template": "{user} No links", "delete_after_seconds": 0 });
        assert!(matches!(
            control_upsert_rule(&app, &wire, CUSTOM_ID, rule.clone())
                .await
                .unwrap(),
            db::ControlReply::Saved { .. }
        ));
        rule.dry_run = false;
        assert!(matches!(
            control_upsert_rule(&app, &wire, CUSTOM_ID, rule.clone())
                .await
                .unwrap(),
            db::ControlReply::Saved { .. }
        ));

        let user = test_user(99);
        let gate_route = match wait {
            DiscordWait::BeforeDispatch => None,
            DiscordWait::Member => Some(("GET", "/api/v10/guilds/10/members/99")),
            DiscordWait::Delete | DiscordWait::DeleteAfterLog => {
                Some(("DELETE", "/api/v10/channels/70/messages/42"))
            }
            DiscordWait::BanLookup => Some(("GET", "/api/v10/guilds/10/bans/99")),
        };
        let (release, mut reqs) = match gate_route {
            Some((m, p)) => {
                let (tx, r) = request_gate(m, p);
                (Some(tx), r)
            }
            None => (None, Arc::new(ReplyRequests::default())),
        };
        Arc::get_mut(&mut reqs).unwrap().member = Some(test_member(10, 99, &[77]));
        let stub = DiscordStub::bind(Some(Arc::clone(&reqs)));
        cache_guild(
            &stub.cache,
            &[(10, Permissions::empty()), (77, Permissions::empty())],
            &[],
        );

        let cfg = app.configs.get(&app.db, 10).await.unwrap();
        let m = MsgCtx {
            guild_id: 10,
            author_id: 99,
            message_id: 42,
            ..ch_msg(70, "https://other.test")
        };
        let pending = app.automod.evaluate(&cfg, &m).unwrap();
        assert_eq!(pending.rule_id, CUSTOM_ID);
        let execution = exec(&app, &stub, &user, &pending);
        let edit_and_save = async {
            if gate_route.is_some() {
                wait_gate(&reqs).await;
            }
            let separate = matches!(edit, PresetEdit::DisableOnSeparateConnection);
            match edit {
                PresetEdit::Disable | PresetEdit::DisableOnSeparateConnection => {
                    rule.enabled = false
                }
                PresetEdit::RemoveChannel => {
                    rule.include_channels.remove(0);
                }
                PresetEdit::DryRun => rule.dry_run = true,
                PresetEdit::SkipRole => rule.whitelist_roles.push(77),
                PresetEdit::LogOnly => rule.actions.retain(|a| a.action == "log"),
                PresetEdit::ReplyText => {
                    rule.params["channel_reply"]["template"] = "Updated text".into()
                }
            }
            if separate {
                let writer = app.open_writer();
                let write_gen = app.db.config_write_generation();
                let result = db::upsert_rule(&writer, 10, CUSTOM_ID, &rule).await;
                release.unwrap().send(()).unwrap();
                result.unwrap();
                assert_eq!(app.db.config_write_generation(), write_gen);
                return;
            }
            let result = control_upsert_rule(&app, &wire, CUSTOM_ID, rule).await;
            if let Some(release) = release {
                release.send(()).unwrap();
            }
            assert!(matches!(result.unwrap(), db::ControlReply::Saved { .. }));
        };
        let started = if matches!(wait, DiscordWait::BeforeDispatch) {
            edit_and_save.await;
            execution.await
        } else {
            tokio::join!(execution, edit_and_save).0
        };
        let seen = stub.finish();
        let member = "GET /api/v10/guilds/10/members/99";
        assert_eq!(
            started,
            matches!(
                wait,
                DiscordWait::Delete | DiscordWait::DeleteAfterLog | DiscordWait::BanLookup
            ),
            "{seen:?}"
        );
        let expected: &[&str] = match wait {
            DiscordWait::BeforeDispatch => &[],
            DiscordWait::Member => &[member],
            DiscordWait::Delete => &[
                member,
                "DELETE /api/v10/channels/70/messages/42",
                "POST /api/v10/channels/90/messages",
            ],
            DiscordWait::DeleteAfterLog => &[
                member,
                "POST /api/v10/channels/90/messages",
                "DELETE /api/v10/channels/70/messages/42",
            ],
            DiscordWait::BanLookup => &[member, "GET /api/v10/guilds/10/bans/99"],
        };
        assert_eq!(seen, expected);
        let logs = reqs.logs.lock();
        if matches!(wait, DiscordWait::Delete | DiscordWait::DeleteAfterLog) {
            assert_eq!(logs.len(), 1);
            if matches!(wait, DiscordWait::Delete) {
                assert_eq!(embed_field(&logs[0], "Action"), "delete (succeeded)");
                assert_eq!(
                    embed_field(&logs[0], "Reason"),
                    "delete: Links or media are blocked here"
                );
            } else {
                assert_eq!(embed_field(&logs[0], "Action"), "log");
            }
        } else {
            assert!(logs.is_empty());
        }
    }

    #[tokio::test]
    async fn pending_media_preset_rechecks_before_dispatch_and_member_waits() {
        let core = CoreTemplate::new();
        for (edit, wait) in [
            (PresetEdit::Disable, DiscordWait::Member),
            (PresetEdit::DisableOnSeparateConnection, DiscordWait::Member),
            (PresetEdit::RemoveChannel, DiscordWait::Member),
            (PresetEdit::DryRun, DiscordWait::Member),
            (PresetEdit::SkipRole, DiscordWait::Member),
            (PresetEdit::LogOnly, DiscordWait::BeforeDispatch),
            (PresetEdit::ReplyText, DiscordWait::BeforeDispatch),
        ] {
            edit_preset_during_discord_wait(&core, edit, wait).await;
        }
    }

    #[tokio::test]
    async fn pending_media_preset_rechecks_delete_and_ban_waits() {
        let core = CoreTemplate::new();
        for (edit, wait) in [
            (PresetEdit::Disable, DiscordWait::Delete),
            (PresetEdit::DisableOnSeparateConnection, DiscordWait::Delete),
            (PresetEdit::Disable, DiscordWait::DeleteAfterLog),
            (PresetEdit::Disable, DiscordWait::BanLookup),
        ] {
            edit_preset_during_discord_wait(&core, edit, wait).await;
        }
    }

    #[tokio::test]
    async fn media_preset_separate_connection_disable_rechecks_dispatch_and_member_actions() {
        let core = CoreTemplate::new();
        let m = MsgCtx {
            guild_id: 10,
            author_id: 99,
            ..ch_msg(70, "https://other.test")
        };
        {
            let app = TestApp::open("preset_recheck", Some(&core), false).await;
            let writer = app.open_writer();
            let mut rule = media_rule();
            rule.dry_run = false;
            let cfg = app.upsert_and_load(CUSTOM_ID, &rule).await;
            let pending = app.automod.evaluate(&cfg, &m).unwrap();
            assert_eq!(pending.rule_id, CUSTOM_ID);
            let dispatch = ConfigDispatch::new(10, &cfg, app.db.config_write_generation());
            let scope = MessageRuleScope {
                user: 99,
                channel: Some(70),
                member: None,
            };
            let recheck = || {
                recheck_message_rule(
                    &app,
                    10,
                    &pending,
                    &cfg.rules[CUSTOM_ID],
                    false,
                    Some(&dispatch),
                    &scope,
                )
            };
            assert!(recheck().await);
            let write_gen = app.db.config_write_generation();
            rule.enabled = false;
            db::upsert_rule(&writer, 10, CUSTOM_ID, &rule)
                .await
                .unwrap();
            assert_eq!(app.db.config_write_generation(), write_gen);
            assert!(dispatch.is_current(&app));
            assert!(!recheck().await);
            drop(writer);
        }

        for action in ["warn", "kick", "timeout"] {
            for disable in [false, true] {
                let app = TestApp::active("preset_member", Some(&core)).await;
                let enrollment = db::enroll_guild(&app.db, 10, 100).await.unwrap().unwrap();
                let mut rule = media_rule();
                (rule.dry_run, rule.log_automod, rule.open_case) = (false, false, false);
                rule.actions[0].action = action.into();
                rule.actions[0].duration_minutes = if action == "timeout" { 5 } else { 0 };
                let cfg = app.upsert_and_load(CUSTOM_ID, &rule).await;
                let pending = app.automod.evaluate(&cfg, &m).unwrap();
                let dispatch = ConfigDispatch::new(10, &cfg, app.db.config_write_generation());
                if disable {
                    let writer = app.open_writer();
                    rule.enabled = false;
                    db::upsert_rule(&writer, 10, CUSTOM_ID, &rule)
                        .await
                        .unwrap();
                    assert!(dispatch.is_current(&app));
                }
                let member = test_member(10, 99, &[]);
                let stub = DiscordStub::start();
                let settings = &cfg.rules[CUSTOM_ID];
                let live_ctx = super::LiveExecutionContext {
                    guild_id: GuildId::new(10),
                    target: &member.user,
                    provided_member: Some(&member),
                    msg_id: Some(42),
                    msg_channel: Some(70),
                    pending: &pending,
                    rule: &settings.actions[0],
                    settings,
                    enrollment: Some(enrollment),
                    vars: Default::default(),
                    reason: "r",
                    preset_dispatch: Some(&dispatch),
                    config_unknown: false,
                    log_automod: false,
                    open_case: false,
                };
                let outcome = execute_live(&app, &stub.http, &stub.cache, live_ctx).await;
                let seen = stub.finish();
                assert_eq!(outcome.is_some(), !disable, "{action}: {seen:?}");
                let expected: &[&str] = match (disable, action) {
                    (true, _) | (false, "warn") => &[],
                    (false, "kick") => &["DELETE /api/v10/guilds/10/members/99"],
                    (false, _) => &["PATCH /api/v10/guilds/10/members/99"],
                };
                assert_eq!(seen, expected, "{action}");
                assert_eq!(
                    db::list_warns(&app.db, 10, 99).await.unwrap().len(),
                    usize::from(!disable && action == "warn")
                );
            }
        }
    }

    // Omitted gateway membership still uses cached author roles at execution.
    #[tokio::test]
    async fn cached_author_exemptions_without_gateway_member() {
        let core = CoreTemplate::new();
        let user = test_user(99);
        for (action, moderator, skipped_role) in [
            ("delete", true, false),
            ("warn", true, false),
            ("timeout", true, false),
            ("kick", true, false),
            ("ban", true, false),
            ("delete", false, true),
            ("warn", false, true),
            ("timeout", false, true),
            ("kick", false, true),
            ("ban", false, true),
            ("ban", false, false),
        ] {
            let app = TestApp::active("cached_author", Some(&core)).await;
            let enrollment = app.enroll().await;
            let mut rule = word_ban_rule(false);
            rule.skip_moderators = true;
            rule.whitelist_roles = if skipped_role { vec![55] } else { vec![56] };
            rule.actions[0].action = action.into();
            rule.actions[0].duration_minutes = 5;
            let cfg = app.upsert_and_load(CUSTOM_ID, &rule).await;

            let stub = DiscordStub::start();
            let perms = if moderator {
                Permissions::MANAGE_MESSAGES
            } else {
                Permissions::empty()
            };
            let guild = cache_guild(
                &stub.cache,
                &[(10, Permissions::empty()), (55, perms)],
                &[(99, &[55])],
            );
            let scope = crate::commands::author_message_scope(
                app.cfg.bot.owner_id,
                Some(&guild),
                ChannelId::new(70),
                user.id,
                None,
            );
            assert!(!scope.is_moderator);
            let m = MsgCtx {
                is_moderator: scope.is_moderator,
                mention_permission_unknown: scope.mention
                    == crate::commands::MentionPermission::Unknown,
                ..word_message(&[])
            };
            let pending = AutomodEngine::new()
                .evaluate(&cfg, &m)
                .expect("custom word matches");
            assert_eq!(pending.action.action, action);
            assert!(!pending.mention_permission_unknown);
            assert!(exec(&app, &stub, &user, &pending).await);
            let seen = stub.finish();
            if moderator || skipped_role {
                assert!(seen.is_empty(), "{action}: {seen:?}");
                assert!(db::list_warns(&app.db, 10, 99).await.unwrap().is_empty());
                assert!(db::list_bans(&app.db, 10, 100).await.unwrap().is_empty());
                assert!(app.gateway_ban_echo_operation(10, 99).is_none());
                let scope = app.tenant.scope(enrollment).await.unwrap();
                let store = app.tenant.store(&scope).await.unwrap();
                assert_eq!(
                    store
                        .case_count(scope.clone(), Default::default())
                        .await
                        .unwrap(),
                    0
                );
                assert!(
                    store
                        .next_member_pending_ban_verification(scope, i64::MAX)
                        .await
                        .unwrap()
                        .is_none()
                );
            } else {
                assert!(
                    seen.iter()
                        .any(|l| l.starts_with("PUT ") && l.contains("/bans/99")),
                    "{seen:?}"
                );
                assert_eq!(db::list_bans(&app.db, 10, 100).await.unwrap().len(), 1);
            }
        }
    }

    #[tokio::test]
    async fn unavailable_rule_config_withholds_custom_and_builtin_actions() {
        let core = CoreTemplate::new();
        let user = test_user(99);

        for drop_table in [false, true] {
            let app = TestApp::active("custom_unavail", Some(&core)).await;
            let cfg = if drop_table {
                Arc::new(single_rule_cfg(
                    CUSTOM_ID,
                    word_ban_rule(true),
                    HashMap::new(),
                ))
            } else {
                app.enroll().await;
                app.upsert_and_load(CUSTOM_ID, &word_ban_rule(true)).await
            };
            let pending = AutomodEngine::new()
                .evaluate(&cfg, &word_message(&[]))
                .unwrap();
            assert_eq!(pending.action.action, "ban");
            if drop_table {
                app.drop_rules().await;
            } else {
                db::delete_rule(&app.db, 10, CUSTOM_ID).await.unwrap();
                app.configs.invalidate();
            }
            let (log, sub) = captured_log_dispatch();
            let stub = DiscordStub::start();
            exec(&app, &stub, &user, &pending)
                .with_subscriber(sub)
                .await;
            let seen = stub.finish();
            let out = log.text();
            assert!(
                seen.iter().all(|l| !l.contains("/bans/")),
                "drop={drop_table}: {seen:?}"
            );
            assert!(
                seen.iter()
                    .all(|l| !(l.starts_with("DELETE ") && l.contains("/messages/"))),
                "drop={drop_table}: {seen:?}"
            );
            assert!(
                out.contains("WARN")
                    && out.contains(jmodguard::custom_rules::CUSTOM_RULE_UNAVAILABLE_WARNING),
                "{out}"
            );
        }

        let badword_idx = crate::types::RULE_IDS
            .iter()
            .position(|id| *id == "badword")
            .unwrap();
        for dry_run in [false, true] {
            let app = TestApp::active("builtin_read_fail", Some(&core)).await;
            app.drop_rules().await;
            let mut matched = crate::defaults::default_rules().remove(badword_idx);
            matched.dry_run = dry_run;
            let pending = PendingAction {
                rule_id: "badword".into(),
                rule_name: "Badwords".into(),
                action: ActionDef {
                    reason: "Banned word".into(),
                    ..action_def("delete")
                },
                strikes: 1,
                evidence: json!({ "content": "spamword", "channel_id": 70, "message_id": 42 }),
                match_content: Some("spamword".into()),
                mention_permission_unknown: false,
                matched_rule: Some(matched),
                dry_run: false,
            };
            let stub = DiscordStub::start();
            exec(&app, &stub, &user, &pending).await;
            let seen = stub.finish();
            assert!(
                !seen
                    .iter()
                    .any(|l| l.starts_with("DELETE ") && l.contains("/messages/42")),
                "dry={dry_run}: {seen:?}"
            );
        }
    }

    #[tokio::test]
    async fn stalled_automod_delete_times_out_and_clears_its_mark() {
        use tokio::io::AsyncReadExt;

        let app = TestApp::open("automod_timeout", None, false).await;
        app.activation.mark_lock_held(true);
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let (entered, received) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut req = Vec::new();
            loop {
                let mut bytes = [0; 1024];
                let n = stream.read(&mut bytes).await.unwrap();
                assert_ne!(n, 0);
                req.extend_from_slice(&bytes[..n]);
                if req.windows(4).any(|p| p == b"\r\n\r\n") {
                    break;
                }
            }
            assert!(String::from_utf8_lossy(&req).starts_with("DELETE "));
            entered.send(()).unwrap();
            std::future::pending::<()>().await;
        });
        let http = serenity::http::HttpBuilder::new("fixture")
            .proxy(format!("http://{addr}"))
            .ratelimiter_disabled(true)
            .build();
        let task_app = Arc::clone(&app);
        let task = tokio::spawn(async move {
            automod_try_delete_message(&task_app, &http, delete_ctx(), None, None).await;
        });
        received.await.unwrap();
        assert!(app.automod_delete_marks.inner.lock().contains(10, 70, 42));
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(9)).await;
        assert!(!task.is_finished(), "delete timed out before ten seconds");
        tokio::time::advance(Duration::from_millis(1001)).await;
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        let finished = task.is_finished();
        if !finished {
            task.abort();
        }
        let _ = task.await;
        server.abort();
        let _ = server.await;
        assert!(finished, "stalled REST delete exceeded ten-second deadline");
        assert!(!app.automod_delete_marks.inner.lock().contains(10, 70, 42));
        let report = observed_delete_report(
            &app,
            GuildId::new(10),
            ChannelId::new(70),
            MessageId::new(42),
            None,
        )
        .unwrap();
        assert_eq!(report.event, "message_delete");
    }

    #[tokio::test(start_paused = true)]
    async fn mention_spam_window_expires_by_evaluation_time() {
        let mut cfg = default_automod_config();
        let velocity = cfg.rules["velocity"].actions.clone();
        let rule = cfg.rules.get_mut("mention_spam").unwrap();
        rule.params["window_secs"] = json!(1);
        rule.params["max_mentions_in_window"] = json!(5);
        rule.actions = velocity;
        let engine = AutomodEngine::new();
        let start = AutomodInstant::now();
        let ping = |message_id, role_mentions, received| MsgCtx {
            message_id,
            role_mentions,
            received: Some(received),
            ..plain("ping")
        };
        tokio::time::advance(Duration::from_secs(2)).await;
        let later = ping(2, 6, start + Duration::from_secs(2));
        assert_eq!(
            engine.evaluate(&cfg, &later).unwrap().rule_id,
            "mention_spam"
        );
        tokio::time::advance(Duration::from_secs(2)).await;
        assert!(engine.evaluate(&cfg, &ping(1, 5, start)).is_none());
    }

    #[test]
    fn smt_automod_evaluation_invite_mentions_and_reservation_conservation() {
        // 1. Invite allowlist 2x2 truth table through live evaluate().
        {
            let mut cfg = default_automod_config();
            for (id, rule) in &mut cfg.rules {
                rule.enabled = id == "invite";
            }
            let invite = cfg.rules.get_mut("invite").unwrap();
            invite.params["allowlist_codes"] = json!(["good1", "good2"]);
            invite.actions = vec![action_def("warn")];
            for (idx, (a, b, content)) in [
                (
                    true,
                    true,
                    "https://discord.gg/good1 https://discord.gg/good2",
                ),
                (
                    true,
                    false,
                    "https://discord.gg/good1 https://discord.gg/bad2",
                ),
                (
                    false,
                    true,
                    "https://discord.gg/bad1 https://discord.gg/good2",
                ),
                (
                    false,
                    false,
                    "https://discord.gg/bad1 https://discord.gg/bad2",
                ),
            ]
            .into_iter()
            .enumerate()
            {
                let m = MsgCtx {
                    message_id: idx as u64 + 1,
                    ..ch_msg(100 + idx as u64, content)
                };
                let verdict = AutomodEngine::new().evaluate(&cfg, &m);
                assert_eq!(verdict.is_none(), a && b, "invite ({a}, {b})");
                if !(a && b) {
                    assert_eq!(verdict.unwrap().rule_id, "invite");
                }
            }
        }

        // 2. Mention-spam sliding window boundary matrix: triggers iff curr > 0 && prior + curr > max_total.
        {
            let max_total = 3_usize;
            for (idx, (prior, curr, expected)) in [
                (0, 3, false),
                (1, 2, false),
                (2, 2, true),
                (3, 1, true),
                (5, 0, false),
            ]
            .into_iter()
            .enumerate()
            {
                let mut cfg = default_automod_config();
                for (id, rule) in &mut cfg.rules {
                    rule.enabled = id == "mention_spam";
                }
                let mention = cfg.rules.get_mut("mention_spam").unwrap();
                (
                    mention.params["max_mentions_in_window"],
                    mention.params["window_secs"],
                ) = (json!(max_total), json!(60));
                mention.actions = vec![action_def("warn")];
                let engine = AutomodEngine::new();
                let ch = 200 + idx as u64;
                for step in 0..prior {
                    let seed = MsgCtx {
                        message_id: (step + 1) as u64,
                        role_mentions: 1,
                        ..ch_msg(ch, "seed")
                    };
                    let _ = engine.evaluate(&cfg, &seed);
                }
                if prior > max_total {
                    engine.release_fired(1, 42, "mention_spam", false, 1);
                }
                let probe = MsgCtx {
                    message_id: 1_000,
                    role_mentions: curr,
                    ..ch_msg(ch, "probe")
                };
                let verdict = engine.evaluate(&cfg, &probe);
                assert_eq!(verdict.is_some(), expected, "prior={prior} curr={curr}");
                if expected {
                    assert_eq!(verdict.unwrap().rule_id, "mention_spam");
                } else if prior > max_total && curr == 0 {
                    let follow = MsgCtx {
                        message_id: 1_001,
                        role_mentions: 1,
                        ..ch_msg(ch, "follow-up")
                    };
                    assert_eq!(
                        engine.evaluate(&cfg, &follow).map(|p| p.rule_id),
                        Some("mention_spam".to_owned())
                    );
                }
            }
        }

        // 3. Threshold reservation conservation across all 16 combinations of (r1, r2, r2_beats, external).
        for r1 in [false, true] {
            for r2 in [false, true] {
                for r2_beats in [false, true] {
                    for ext in [false, true] {
                        let mut cfg = default_automod_config();
                        for (id, rule) in &mut cfg.rules {
                            rule.enabled = matches!(id.as_str(), "mention_spam" | "badword");
                        }
                        cfg.regexes =
                            vec![normalize::compile_user_regex("scamword").unwrap()].into();
                        let mention = cfg.rules.get_mut("mention_spam").unwrap();
                        mention.params["max_mentions_in_window"] = json!(1);
                        mention.actions = vec![action_def(if r2_beats { "warn" } else { "kick" })];
                        cfg.rules.get_mut("badword").unwrap().actions =
                            vec![action_def(if r2_beats { "kick" } else { "warn" })];
                        cfg.rules.insert(
                            CUSTOM_ID.to_owned(),
                            live_rule(
                                json!({ "kind": "channel_content", "attachments": true }),
                                "ban",
                            ),
                        );

                        let engine = AutomodEngine::new();
                        let first = MsgCtx {
                            role_mentions: usize::from(r1) * 2,
                            attachment_count: usize::from(ext),
                            ..ch_msg(500, if r2 { "scamword" } else { "clean" })
                        };
                        let winner = engine.evaluate(&cfg, &first);
                        let exp_r1 = r1 && !ext && !(r2 && r2_beats);
                        let exp_r2 = r2 && !ext && (!r1 || r2_beats);
                        assert!(usize::from(exp_r1) + usize::from(exp_r2) <= 1);
                        let exp_winner = if ext {
                            Some(CUSTOM_ID)
                        } else if exp_r1 {
                            Some("mention_spam")
                        } else if exp_r2 {
                            Some("badword")
                        } else {
                            None
                        };
                        assert_eq!(winner.as_ref().map(|p| p.rule_id.as_str()), exp_winner);

                        let is_res = |id: &'static str| {
                            engine.state.get(&(1, 42)).is_some_and(|b| {
                                b.rules
                                    .get(&(id, false))
                                    .is_some_and(|s| s.fired.state(1) != ThresholdState::Available)
                            })
                        };
                        let (r1_res, r2_res) = (is_res("mention_spam"), is_res("badword"));
                        assert_eq!(
                            (r1_res, r2_res),
                            (exp_r1, exp_r2),
                            "r1={r1} r2={r2} beats={r2_beats} ext={ext}"
                        );
                        assert!(usize::from(r1_res) + usize::from(r2_res) <= 1);
                        if ext {
                            assert!(!r1_res && !r2_res);
                        }
                    }
                }
            }
        }
    }
}
