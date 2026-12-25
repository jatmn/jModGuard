//! Bounded exact-text observations. Punishment uses `spam_actions`, not automod.
use crate::spam_actions::{self, Kind, MatchPolicy};
use crate::spam_detector::{AdmitSubject, KEEP, Key, ReportWindow, remove_indexed_post};
use crate::state::{BotState, CachedGuildConfig};
use jmodguard::custom_rules::spam_scope_admits as may_admit;
use jmodguard::db::guild_data::TextEvidence;
use jmodguard::text_spam::{self, Policy};
use parking_lot::Mutex;
use serenity::{
    client::Context,
    model::{channel::Message, event::MessageUpdateEvent},
};
use std::{
    collections::{BTreeSet, HashMap},
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

const MAX_AUTHORS: usize = 512;
const MAX_AUTHORS_PER_GUILD: usize = 64;
const MAX_POSTS: usize = 16;
const MAX_BYTES: usize = 4 * 1024 * 1024;
const MAX_BYTES_GUILD: usize = 1024 * 1024;
const MAX_TEXT: usize = 4000;

/// Admission result for a single observe/consider call. Wrappers map this to
/// invalidate / report / no-op; do not overload `Option` for multiple meanings.
#[derive(Clone, Debug, Eq, PartialEq)]
enum AdmitOutcome {
    /// Replace path saw the same trimmed text; keep the indexed observation.
    Unchanged,
    /// Observation stored or updated; no cross-channel match yet.
    Admitted,
    /// Cross-channel threshold met.
    Matched(Vec<(u64, u64)>),
    /// Update could not be stored (capacity, stale revision, etc.).
    Rejected,
    /// The superseded observation was retired or its ID is blocked by the retirement watermark.
    Retired,
}

#[derive(Clone)]
struct Post {
    id: u64,
    channel: u64,
    at: Instant,
    edited_ms: i64,
    text: String,
    cost: usize,
    revision: u64,
    own_delete: Weak<AtomicBool>,
}

/// A deleted post can still prove this dispatch if REST succeeded and Gateway
/// echoed the deletion. The observation itself is retired normally.
pub(crate) struct OwnDelete {
    post: Post,
    proof_lifetime: Weak<()>,
    echoed: Arc<AtomicBool>,
    succeeded: bool,
}

impl OwnDelete {
    pub(crate) fn finish(&mut self, succeeded: bool) {
        self.succeeded = succeeded;
    }
}

struct Bucket {
    retired_before: u64,
    window: Duration,
    last_seen: Instant,
    token: (u64, u64),
    proof_lifetime: Arc<()>,
    posts: Vec<Post>,
    report: ReportCooldown,
}
/// Retains the exact deadline even after release, so an older completion
/// cannot release a replacement reservation.
#[derive(Clone, Copy, Debug)]
enum ReportCooldown {
    ReadyAt(Instant),
    ReservedUntil(Instant),
}

impl ReportCooldown {
    fn until(self) -> Instant {
        match self {
            Self::ReadyAt(at) | Self::ReservedUntil(at) => at,
        }
    }

    fn blocks(self, now: Instant) -> bool {
        now < self.until()
    }
}

struct Guild {
    bytes: usize,
    authors: HashMap<u64, Bucket>,
    watermarks: HashMap<u64, Watermark>,
}
struct Watermark {
    retired_before: u64,
    last_seen: Instant,
    // The final own delete can retire the bucket before the ban check.
    proof: Option<((u64, u64), Arc<()>)>,
}
struct State {
    revision: u64,
    guilds: HashMap<u64, Guild>,
    index: HashMap<Key, u64>,
    authors: usize,
    bytes: usize,
}

pub struct Detector {
    state: Mutex<State>,
}
impl Default for Detector {
    fn default() -> Self {
        Self {
            state: Mutex::new(State {
                revision: 0,
                guilds: HashMap::new(),
                index: HashMap::new(),
                authors: 0,
                bytes: 0,
            }),
        }
    }
}
impl Detector {
    pub fn revision(&self) -> u64 {
        self.state.lock().revision
    }
    pub fn prune(&self) {
        let now = Instant::now();
        let mut state = self.state.lock();
        let State {
            guilds,
            index,
            authors,
            bytes,
            ..
        } = &mut *state;
        guilds.retain(|guild, g| {
            let ids: Vec<u64> = g.authors.keys().copied().collect();
            for author in ids {
                if let Some(bucket) = g.authors.get_mut(&author) {
                    let window = bucket.window;
                    retire(bucket, *guild, &mut g.bytes, index, bytes, |p| {
                        now.duration_since(p.at) >= window
                    });
                }
                if g.authors.get(&author).is_some_and(|b| b.posts.is_empty()) {
                    park_author(g, authors, author, now);
                }
            }
            g.watermarks
                .retain(|_, w| now.duration_since(w.last_seen) < KEEP);
            !g.authors.is_empty() || !g.watermarks.is_empty()
        });
        if guilds.capacity() > guilds.len().saturating_mul(4).max(32) {
            guilds.shrink_to_fit();
        }
        if index.capacity() > index.len().saturating_mul(4).max(64) {
            index.shrink_to_fit();
        }
    }
    pub fn invalidate(&self, guild: u64, channel: u64, message: u64) {
        self.invalidate_message(guild, channel, message, false);
    }

    pub(crate) fn deleted(&self, guild: u64, channel: u64, message: u64) {
        self.invalidate_message(guild, channel, message, true);
    }

    fn invalidate_message(&self, guild: u64, channel: u64, message: u64, delete_echo: bool) {
        let mut state = self.state.lock();
        state.revision = state.revision.wrapping_add(1);
        let Some(author) = state.index.get(&(guild, channel, message)).copied() else {
            return;
        };
        drop_author_posts(&mut state, guild, author, |p| {
            if p.id != message || p.channel != channel {
                return false;
            }
            if delete_echo && let Some(echoed) = p.own_delete.upgrade() {
                echoed.store(true, Ordering::Release);
            }
            true
        });
    }
    pub fn invalidate_author(&self, guild: u64, author: u64) {
        let mut state = self.state.lock();
        state.revision = state.revision.wrapping_add(1);
        drop_author_posts(&mut state, guild, author, |_| true);
        if let Some(g) = state.guilds.get_mut(&guild)
            && let Some(watermark) = g.watermarks.get_mut(&author)
        {
            watermark.proof = None;
        }
    }
    pub fn invalidate_guild(&self, guild: u64) {
        let mut state = self.state.lock();
        state.revision = state.revision.wrapping_add(1);
        let authors: Vec<u64> = state
            .guilds
            .get(&guild)
            .map(|g| g.authors.keys().copied().collect())
            .unwrap_or_default();
        for author in authors {
            drop_author_posts(&mut state, guild, author, |_| true);
        }
        if let Some(g) = state.guilds.get_mut(&guild) {
            for watermark in g.watermarks.values_mut() {
                watermark.proof = None;
            }
        }
    }
    pub fn author_of(&self, guild: u64, channel: u64, message: u64) -> Option<u64> {
        self.state
            .lock()
            .index
            .get(&(guild, channel, message))
            .copied()
    }

    pub fn excerpts(&self, guild: u64, author: u64, messages: &[(u64, u64)]) -> Vec<TextEvidence> {
        let state = self.state.lock();
        let Some(bucket) = state
            .guilds
            .get(&guild)
            .and_then(|g| g.authors.get(&author))
        else {
            return Vec::new();
        };
        messages
            .iter()
            .filter_map(|(channel, id)| {
                bucket
                    .posts
                    .iter()
                    .find(|p| p.channel == *channel && p.id == *id)
                    .map(|p| TextEvidence {
                        channel_id: *channel as i64,
                        message_id: *id as i64,
                        author_id: author as i64,
                        occurred_at_ms: p.edited_ms.max(1),
                        text: p.text.clone(),
                    })
            })
            .collect()
    }
    fn begin_report_window(
        &self,
        guild: u64,
        author: u64,
        window_secs: u64,
        now: Instant,
    ) -> Option<ReportWindow> {
        let mut state = self.state.lock();
        let b = state
            .guilds
            .get_mut(&guild)
            .and_then(|g| g.authors.get_mut(&author))?;
        if b.report.blocks(now) {
            return None;
        }
        let reservation = ReportWindow {
            token: b.token,
            until: now + Duration::from_secs(window_secs),
        };
        b.report = ReportCooldown::ReservedUntil(reservation.until);
        Some(reservation)
    }

    fn abort_report_window(
        &self,
        guild: u64,
        author: u64,
        reservation: ReportWindow,
        now: Instant,
    ) {
        let mut state = self.state.lock();
        if let Some(b) = state
            .guilds
            .get_mut(&guild)
            .and_then(|g| g.authors.get_mut(&author))
            && reservation.matches(b.token, b.report.until())
        {
            b.report = ReportCooldown::ReadyAt(now);
        }
    }

    /// True when live observations and confirmed own deletes still form the
    /// cross-channel exact-text match under the admitted config token.
    pub(crate) fn match_still_proving(
        &self,
        (guild, author): (u64, u64),
        token: (u64, u64),
        messages: &[(u64, u64)],
        policy: &Policy,
        now: Instant,
        own_deletes: &[OwnDelete],
    ) -> bool {
        let state = self.state.lock();
        let Some(g) = state.guilds.get(&guild) else {
            return false;
        };
        let bucket = g.authors.get(&author);
        let Some((current_token, proof_lifetime)) =
            bucket.map(|b| (b.token, &b.proof_lifetime)).or_else(|| {
                let (token, lifetime) = g.watermarks.get(&author)?.proof.as_ref()?;
                Some((*token, lifetime))
            })
        else {
            return false;
        };
        if current_token != token || messages.is_empty() {
            return false;
        }
        let proof_lifetime = Arc::downgrade(proof_lifetime);
        let window = Duration::from_secs(policy.window_secs);
        let posts: Vec<_> = messages
            .iter()
            .filter_map(|(channel, message)| {
                if state.index.get(&(guild, *channel, *message)) == Some(&author) {
                    return bucket?
                        .posts
                        .iter()
                        .find(|p| p.channel == *channel && p.id == *message);
                }
                own_deletes
                    .iter()
                    .find(|deleted| {
                        deleted.post.channel == *channel
                            && deleted.post.id == *message
                            && deleted.proof_lifetime.ptr_eq(&proof_lifetime)
                            && deleted.succeeded
                            && deleted.echoed.load(Ordering::Acquire)
                    })
                    .map(|deleted| &deleted.post)
            })
            .collect();
        if posts.len() != messages.len() {
            return false;
        }
        if posts.iter().any(|p| now.duration_since(p.at) >= window) {
            return false;
        }
        let text = &posts[0].text;
        if !posts.iter().all(|p| p.text == *text) {
            return false;
        }
        posts
            .iter()
            .map(|p| p.channel)
            .collect::<BTreeSet<_>>()
            .len()
            >= policy.min_channels
    }

    pub(crate) fn begin_delete(
        &self,
        guild: u64,
        author: u64,
        token: (u64, u64),
        channel: u64,
        message: u64,
    ) -> Option<OwnDelete> {
        let mut state = self.state.lock();
        let bucket = state.guilds.get_mut(&guild)?.authors.get_mut(&author)?;
        if bucket.token != token {
            return None;
        }
        let post = bucket
            .posts
            .iter_mut()
            .find(|p| p.channel == channel && p.id == message)?;
        let echoed = Arc::new(AtomicBool::new(false));
        post.own_delete = Arc::downgrade(&echoed);
        Some(OwnDelete {
            post: post.clone(),
            proof_lifetime: Arc::downgrade(&bucket.proof_lifetime),
            echoed,
            succeeded: false,
        })
    }

    fn admit(
        &self,
        subject: AdmitSubject,
        post: Post,
        token: (u64, u64),
        policy: &Policy,
        now: Instant,
        replace: bool,
    ) -> AdmitOutcome {
        let AdmitSubject { guild, author } = subject;
        let mut state = self.state.lock();
        if post.revision != state.revision {
            return AdmitOutcome::Rejected;
        }
        let key = (guild, post.channel, post.id);
        let window = state
            .guilds
            .get(&guild)
            .and_then(|g| g.authors.get(&author).map(|b| b.window));
        if let Some(window) = window {
            let State {
                guilds,
                index,
                bytes,
                ..
            } = &mut *state;
            if let Some(g) = guilds.get_mut(&guild)
                && let Some(b) = g.authors.get_mut(&author)
            {
                retire(b, guild, &mut g.bytes, index, bytes, |p| {
                    now.duration_since(p.at) >= window
                });
            }
        }
        if state
            .guilds
            .get(&guild)
            .and_then(|g| g.authors.get(&author))
            .is_some_and(|b| b.token != token)
        {
            drop_author_posts(&mut state, guild, author, |_| true);
        }
        if replace && state.index.get(&key).copied() == Some(author) {
            let State { guilds, bytes, .. } = &mut *state;
            if let Some(g) = guilds.get_mut(&guild)
                && let Some(b) = g.authors.get_mut(&author)
                && let Some(idx) = b
                    .posts
                    .iter()
                    .position(|p| p.id == post.id && p.channel == post.channel)
            {
                let previous = &mut b.posts[idx];
                if previous.text == post.text || post.edited_ms < previous.edited_ms {
                    return AdmitOutcome::Unchanged;
                }
                let guild_bytes = g.bytes - previous.cost + post.cost;
                let process_bytes = *bytes - previous.cost + post.cost;
                if !within_byte_budget(guild_bytes, process_bytes) {
                    // The retirement watermark prevents replay of this post
                    // without invalidating observations in other guilds.
                    drop_author_posts(&mut state, guild, author, |previous| {
                        previous.id == post.id && previous.channel == post.channel
                    });
                    return AdmitOutcome::Retired;
                }
                *previous = post;
                g.bytes = guild_bytes;
                *bytes = process_bytes;
                b.last_seen = now;
                return match detect_match(b, policy, now) {
                    Some(matched) => AdmitOutcome::Matched(matched),
                    None => AdmitOutcome::Admitted,
                };
            }
        }
        let retired_before = state.guilds.get(&guild).and_then(|g| {
            g.authors
                .get(&author)
                .map(|b| b.retired_before)
                .or_else(|| g.watermarks.get(&author).map(|w| w.retired_before))
        });
        if state.index.contains_key(&key) {
            return AdmitOutcome::Rejected;
        }
        if retired_before.is_some_and(|id| post.id <= id) {
            return AdmitOutcome::Retired;
        }
        let exists = state
            .guilds
            .get(&guild)
            .is_some_and(|g| g.authors.contains_key(&author));
        if !exists
            && (state.authors >= MAX_AUTHORS
                || state
                    .guilds
                    .get(&guild)
                    .is_some_and(|g| g.authors.len() >= MAX_AUTHORS_PER_GUILD))
        {
            return AdmitOutcome::Rejected;
        }
        let guild_bytes = state.guilds.get(&guild).map_or(0, |g| g.bytes) + post.cost;
        if !within_byte_budget(guild_bytes, state.bytes + post.cost) {
            return AdmitOutcome::Rejected;
        }
        let State {
            guilds,
            index,
            authors,
            bytes,
            ..
        } = &mut *state;
        let g = guilds.entry(guild).or_insert_with(|| Guild {
            bytes: 0,
            authors: HashMap::new(),
            watermarks: HashMap::new(),
        });
        let watermark = g.watermarks.remove(&author);
        let b = g.authors.entry(author).or_insert_with(|| Bucket {
            retired_before: watermark.as_ref().map_or(0, |w| w.retired_before),
            window: Duration::from_secs(policy.window_secs),
            last_seen: now,
            token,
            proof_lifetime: watermark
                .and_then(|w| w.proof)
                .filter(|(proof_token, _)| *proof_token == token)
                .map(|(_, lifetime)| lifetime)
                .unwrap_or_default(),
            posts: vec![],
            report: ReportCooldown::ReadyAt(now),
        });
        if b.posts.len() >= MAX_POSTS {
            return AdmitOutcome::Rejected;
        }
        b.token = token;
        b.window = Duration::from_secs(policy.window_secs);
        b.last_seen = now;
        let cost = post.cost;
        b.posts.push(post);
        g.bytes += cost;
        *bytes += cost;
        if !exists {
            *authors += 1;
        }
        index.insert(key, author);
        match detect_match(b, policy, now) {
            Some(matched) => AdmitOutcome::Matched(matched),
            None => AdmitOutcome::Admitted,
        }
    }

    /// Indexes exact-text posts so a punishment test still has a live proof
    /// after the post-lookup recheck.
    #[cfg(test)]
    pub(crate) fn seed_exact_text(
        &self,
        guild: u64,
        author: u64,
        token: (u64, u64),
        policy: &Policy,
        now: Instant,
        posts: &[(u64, u64, &str)],
    ) -> Option<Vec<(u64, u64)>> {
        let mut matched = None;
        for (id, channel, text) in posts {
            let outcome = self.admit(
                AdmitSubject { guild, author },
                Post {
                    id: *id,
                    channel: *channel,
                    at: now,
                    edited_ms: 0,
                    text: (*text).into(),
                    cost: text.len(),
                    revision: self.revision(),
                    own_delete: Weak::new(),
                },
                token,
                policy,
                now,
                false,
            );
            if let AdmitOutcome::Matched(messages) = outcome {
                matched = Some(messages);
            }
        }
        matched
    }
}

fn within_byte_budget(guild_bytes: usize, process_bytes: usize) -> bool {
    guild_bytes <= MAX_BYTES_GUILD && process_bytes <= MAX_BYTES
}

fn detect_match(b: &Bucket, policy: &Policy, now: Instant) -> Option<Vec<(u64, u64)>> {
    if b.report.blocks(now) {
        return None;
    }
    match_posts(b, policy, now)
}

fn match_posts(b: &Bucket, policy: &Policy, now: Instant) -> Option<Vec<(u64, u64)>> {
    let window = Duration::from_secs(policy.window_secs);
    let live = || b.posts.iter().filter(|p| now.duration_since(p.at) < window);
    if !has_enough_channels(live(), policy.min_channels) {
        return None;
    }

    let mut sorted: Vec<_> = live().enumerate().collect();
    if let Some((_, first)) = sorted.first()
        && sorted
            .iter()
            .skip(1)
            .all(|(_, post)| post.text == first.text)
    {
        return Some(
            sorted
                .iter()
                .map(|(_, post)| (post.channel, post.id))
                .collect(),
        );
    }

    // Original positions keep each group in bucket order and select the first match.
    sorted.sort_unstable_by(|(a_idx, a), (b_idx, b)| {
        a.text
            .len()
            .cmp(&b.text.len())
            .then_with(|| a.text.cmp(&b.text))
            .then_with(|| a_idx.cmp(b_idx))
    });
    let matched = sorted
        .chunk_by(|(_, a), (_, b)| a.text == b.text)
        .filter(|group| {
            has_enough_channels(group.iter().map(|(_, post)| *post), policy.min_channels)
        })
        .min_by_key(|group| group[0].0)?;
    Some(
        matched
            .iter()
            .map(|(_, post)| (post.channel, post.id))
            .collect(),
    )
}

fn has_enough_channels<'a>(mut posts: impl Iterator<Item = &'a Post>, minimum: usize) -> bool {
    let mut channels = [0; MAX_POSTS];
    let mut count = 0;
    posts.any(|post| {
        if !channels[..count].contains(&post.channel) {
            channels[count] = post.channel;
            count += 1;
        }
        count >= minimum
    })
}

fn retire(
    bucket: &mut Bucket,
    guild: u64,
    guild_bytes: &mut usize,
    index: &mut HashMap<Key, u64>,
    bytes: &mut usize,
    mut drop_post: impl FnMut(&Post) -> bool,
) {
    bucket.posts.retain(|p| {
        if !drop_post(p) {
            return true;
        }
        bucket.retired_before = bucket.retired_before.max(p.id);
        remove_indexed_post(index, (guild, p.channel, p.id), p.cost, bytes, guild_bytes);
        false
    });
}

fn park_author(g: &mut Guild, authors: &mut usize, author: u64, now: Instant) {
    let Some(b) = g.authors.remove(&author) else {
        return;
    };
    *authors = authors.saturating_sub(1);
    g.watermarks.insert(
        author,
        Watermark {
            retired_before: b.retired_before,
            last_seen: now,
            proof: Some((b.token, b.proof_lifetime)),
        },
    );
    while g.watermarks.len() > MAX_AUTHORS_PER_GUILD {
        let oldest = g
            .watermarks
            .iter()
            .min_by_key(|(_, w)| w.last_seen)
            .map(|(id, _)| *id);
        if let Some(id) = oldest {
            g.watermarks.remove(&id);
        } else {
            break;
        }
    }
}

fn drop_author_posts(
    state: &mut State,
    guild: u64,
    author: u64,
    drop_post: impl FnMut(&Post) -> bool,
) {
    let Some(g) = state.guilds.get_mut(&guild) else {
        return;
    };
    if let Some(b) = g.authors.get_mut(&author) {
        retire(
            b,
            guild,
            &mut g.bytes,
            &mut state.index,
            &mut state.bytes,
            drop_post,
        );
    }
    if g.authors.get(&author).is_some_and(|b| b.posts.is_empty()) {
        park_author(g, &mut state.authors, author, Instant::now());
    }
}

fn drop_stale_update(detector: &Detector, guild: u64, channel: u64, message: u64, replace: bool) {
    if replace {
        detector.invalidate(guild, channel, message);
    }
}

fn apply_admit_outcome(
    detector: &Detector,
    outcome: AdmitOutcome,
    guild: u64,
    channel: u64,
    message: u64,
    replace: bool,
) -> Option<Vec<(u64, u64)>> {
    match outcome {
        AdmitOutcome::Unchanged | AdmitOutcome::Admitted | AdmitOutcome::Retired => None,
        AdmitOutcome::Rejected => {
            if replace {
                detector.invalidate(guild, channel, message);
            }
            None
        }
        AdmitOutcome::Matched(messages) => Some(messages),
    }
}

fn finish_report_window(
    detector: &Detector,
    guild: u64,
    author: u64,
    reservation: ReportWindow,
    disposition: spam_actions::ReportDisposition,
    now: Instant,
) {
    if disposition == spam_actions::ReportDisposition::Retryable {
        detector.abort_report_window(guild, author, reservation, now);
    }
}

pub fn observe(
    app: &Arc<BotState>,
    ctx: &Context,
    cfg: &CachedGuildConfig,
    msg: &Message,
    received: Instant,
    received_at: chrono::DateTime<chrono::Utc>,
    revision: u64,
) {
    let Some(guild) = msg.guild_id else { return };
    if msg.author.id == ctx.cache.current_user().id || msg.webhook_id.is_some() {
        return;
    }
    if msg.edited_timestamp.is_some() {
        return;
    }
    let Some(member) = &msg.member else { return };
    let roles: Vec<_> = member.roles.iter().map(|r| r.get()).collect();
    let is_moderator =
        crate::commands::cached_is_moderator(app, ctx, guild, msg.author.id.get(), &roles);
    consider(
        app,
        ctx,
        cfg,
        TextObservation {
            guild: guild.get(),
            author: msg.author.id.get(),
            channel: msg.channel_id.get(),
            message: msg.id.get(),
            roles: Some(&roles),
            is_moderator,
            content: Some(msg.content.as_str()),
            edited_ms: msg.timestamp.timestamp_millis(),
            received,
            received_at,
            revision,
            replace: false,
        },
    );
}

pub(crate) fn observe_update(
    app: &Arc<BotState>,
    ctx: &Context,
    cfg: &CachedGuildConfig,
    event: &MessageUpdateEvent,
    update: &crate::handlers::UpdateObservation,
    revision: u64,
) {
    let Some(guild) = event.guild_id else { return };
    if matches!(event.webhook_id, Some(Some(_))) {
        return;
    }
    if event.content.is_none() {
        return;
    }
    let roles = event
        .member
        .as_ref()
        .and_then(|m| m.as_ref())
        .map(|m| m.roles.iter().map(|r| r.get()).collect::<Vec<_>>());
    let Some(author) = update.author else { return };
    if author == ctx.cache.current_user().id.get() {
        return;
    }
    let is_moderator = roles
        .as_deref()
        .is_some_and(|roles| crate::commands::cached_is_moderator(app, ctx, guild, author, roles));
    let edited_ms = event
        .edited_timestamp
        .map(|t| t.timestamp_millis())
        .unwrap_or_else(|| update.received_at.timestamp_millis());
    consider(
        app,
        ctx,
        cfg,
        TextObservation {
            guild: guild.get(),
            author,
            channel: event.channel_id.get(),
            message: event.id.get(),
            roles: roles.as_deref(),
            is_moderator,
            content: event.content.as_deref(),
            edited_ms,
            received: update.received,
            received_at: update.received_at,
            revision,
            replace: true,
        },
    );
}

struct TextObservation<'a> {
    guild: u64,
    author: u64,
    channel: u64,
    message: u64,
    roles: Option<&'a [u64]>,
    is_moderator: bool,
    content: Option<&'a str>,
    edited_ms: i64,
    received: Instant,
    received_at: chrono::DateTime<chrono::Utc>,
    revision: u64,
    replace: bool,
}

fn consider(app: &Arc<BotState>, ctx: &Context, cfg: &CachedGuildConfig, obs: TextObservation<'_>) {
    let TextObservation {
        guild,
        author,
        channel,
        message,
        roles,
        is_moderator,
        content,
        edited_ms,
        received,
        received_at,
        revision,
        replace,
    } = obs;
    let Some(rule) = cfg.rules.get("repeat_text") else {
        drop_stale_update(&app.text_spam, guild, channel, message, replace);
        return;
    };
    let Ok(policy) = Policy::parse(rule) else {
        drop_stale_update(&app.text_spam, guild, channel, message, replace);
        return;
    };
    if !may_admit(rule, author, channel, roles, is_moderator) {
        drop_stale_update(&app.text_spam, guild, channel, message, replace);
        return;
    }
    let Some(raw) = content else {
        drop_stale_update(&app.text_spam, guild, channel, message, replace);
        return;
    };
    if raw.len() > MAX_TEXT {
        drop_stale_update(&app.text_spam, guild, channel, message, replace);
        return;
    }
    let text = text_spam::normalize(raw);
    if !text_spam::long_enough(&text, policy.min_length) {
        drop_stale_update(&app.text_spam, guild, channel, message, replace);
        return;
    }
    let age_ms = received_at.timestamp_millis().saturating_sub(edited_ms);
    if age_ms < 0 || age_ms as u64 >= policy.window_secs * 1000 {
        drop_stale_update(&app.text_spam, guild, channel, message, replace);
        return;
    }
    let Some(at) = received.checked_sub(Duration::from_millis(age_ms as u64)) else {
        drop_stale_update(&app.text_spam, guild, channel, message, replace);
        return;
    };
    let token = (cfg.version, cfg.durable_version);
    let outcome = app.text_spam.admit(
        AdmitSubject { guild, author },
        Post {
            id: message,
            channel,
            at,
            edited_ms,
            cost: 64 + text.len(),
            text: text.clone(),
            revision,
            own_delete: Weak::new(),
        },
        token,
        &policy,
        received,
        replace,
    );
    let messages =
        match apply_admit_outcome(&app.text_spam, outcome, guild, channel, message, replace) {
            Some(messages) => messages,
            None => return,
        };
    let Some(report_window) =
        app.text_spam
            .begin_report_window(guild, author, policy.window_secs, received)
    else {
        return;
    };
    let app = Arc::clone(app);
    let ctx = ctx.clone();
    let excerpts = {
        let mut excerpts = app.text_spam.excerpts(guild, author, &messages);
        if excerpts.is_empty() {
            excerpts.push(TextEvidence {
                channel_id: channel as i64,
                message_id: message as i64,
                author_id: author as i64,
                occurred_at_ms: edited_ms.max(1),
                text,
            });
        }
        excerpts
    };
    tokio::spawn(async move {
        let disposition = async {
            if app.poll_config_version().await.is_err() {
                return spam_actions::ReportDisposition::Retryable;
            }
            let Ok(current) = app.configs.get(&app.db, guild).await else {
                return spam_actions::ReportDisposition::Retryable;
            };
            if (current.version, current.durable_version) != token {
                return spam_actions::ReportDisposition::Consumed;
            }
            let Some(rule) = current.rules.get("repeat_text") else {
                return spam_actions::ReportDisposition::Consumed;
            };
            let Ok(policy) = Policy::parse(rule) else {
                return spam_actions::ReportDisposition::Consumed;
            };
            spam_actions::report(
                &app,
                &ctx,
                spam_actions::Match {
                    kind: Kind::Text,
                    guild,
                    author,
                    channel,
                    policy: MatchPolicy::Text(policy.clone()),
                    token,
                    messages,
                    excerpts,
                    proving_hashes: Vec::new(),
                    attachments: Vec::new(),
                    reason: format!(
                        "Exact trimmed text across {} channels in {} (minimum {} scalars)",
                        policy.min_channels,
                        crate::templates::format_duration(policy.window_secs),
                        policy.min_length
                    ),
                },
            )
            .await
        }
        .await;
        finish_report_window(
            &app.text_spam,
            guild,
            author,
            report_window,
            disposition,
            Instant::now(),
        );
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn gateway_text_app(rule: crate::types::RuleDef) -> (std::path::PathBuf, Arc<BotState>) {
        let directory =
            std::env::temp_dir().join(format!("text_gateway_{:032x}", rand::random::<u128>()));
        std::fs::create_dir_all(&directory).unwrap();
        let app = BotState::new(
            Default::default(),
            crate::db::Db::open(&directory.join("core.db"), 2).unwrap(),
        )
        .unwrap();
        assert!(
            crate::db::claim_active_bot(
                &app.db,
                app.activation.instance(),
                jmodguard::control::now_ms(),
                Arc::new(std::sync::atomic::AtomicBool::new(false)),
            )
            .await
            .unwrap()
        );
        app.activation.mark_lock_held(true);
        app.activation.note_discord_connected();
        let enrollment = crate::db::enroll_guild(&app.db, 10, 100)
            .await
            .unwrap()
            .unwrap();
        app.tenant.activate(enrollment).await.unwrap();
        for (id, mut selected) in jmodguard::types::RULE_IDS
            .iter()
            .copied()
            .zip(crate::defaults::default_rules())
        {
            if id == "repeat_text" {
                selected = rule.clone();
            } else {
                selected.enabled = false;
            }
            crate::db::upsert_rule(&app.db, 10, id, &selected)
                .await
                .unwrap();
        }
        crate::db::upsert_log_channel(&app.db, 10, "automod", 999)
            .await
            .unwrap();
        app.poll_config_version().await.unwrap();
        (directory, app)
    }

    #[tokio::test]
    async fn gateway_text_match_logs_in_dry_run_and_deletes_and_bans_in_live_mode() {
        use crate::spam_actions::tests::{assert_ban_request, serve_discord_stub};
        use serenity::all::{ChannelId, EventHandler, GuildId, MessageId, Timestamp, UserId};
        use std::sync::atomic::{AtomicBool, Ordering};

        const LOG_REQUEST: &str = "POST /api/v10/channels/999/messages";

        for dry_run in [true, false] {
            let mut rule = crate::defaults::default_rules().remove(2);
            rule.dry_run = dry_run;
            if !dry_run {
                rule.actions = serde_json::from_value(serde_json::json!([
                    {"action": "delete"}, {"action": "ban"}
                ]))
                .unwrap();
            }
            let (directory, app) = gateway_text_app(rule).await;
            let handler = crate::handlers::Handler { app };
            let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
            let http = serenity::http::HttpBuilder::new("fixture")
                .proxy(format!("http://{}", listener.local_addr().unwrap()))
                .ratelimiter_disabled(true)
                .build();
            let ctx = crate::commands::mod_reason_dm::fixture_context_for_dm_order_test(
                Arc::new(http),
                Arc::new(serenity::cache::Cache::new()),
            )
            .await;
            let requests = Arc::new(Mutex::new(Vec::new()));
            let reports = Arc::new(Mutex::new(Vec::new()));
            let stop = Arc::new(AtomicBool::new(false));
            let server_requests = Arc::clone(&requests);
            let server_reports = Arc::clone(&reports);
            let server_stop = Arc::clone(&stop);
            let server = std::thread::spawn(move || {
                serve_discord_stub(
                    listener,
                    server_requests,
                    server_stop,
                    move |method, path, body| {
                        if method == "POST" && path == "/api/v10/channels/999/messages" {
                            server_reports.lock().push(body.to_owned());
                        }
                        None
                    },
                );
            });

            let completed = tokio::time::timeout(Duration::from_secs(15), async {
                for (channel, id) in [(11, 101), (12, 102), (13, 103)] {
                    let mut msg = Message::default();
                    msg.id = MessageId::new(id);
                    msg.guild_id = Some(GuildId::new(10));
                    msg.channel_id = ChannelId::new(channel);
                    msg.author.id = UserId::new(99);
                    msg.author.name = "member".into();
                    msg.content = "same repeated message in each channel".into();
                    msg.timestamp = Timestamp::now();
                    msg.member = Some(Box::new(
                        serde_json::from_value(serde_json::json!({
                            "roles": [], "deaf": false, "mute": false, "flags": 0,
                        }))
                        .unwrap(),
                    ));
                    handler.message(ctx.clone(), msg).await;
                }
                // The spawned text report owns a cloned app until its HTTP
                // work is done. The handler is the fixture's only other owner.
                while Arc::strong_count(&handler.app) != 1 {
                    tokio::task::yield_now().await;
                }
            })
            .await;
            stop.store(true, Ordering::Relaxed);
            server.join().unwrap();
            completed.expect("Gateway text handling must complete");
            drop(handler);
            std::fs::remove_dir_all(directory).unwrap();

            let mut seen = requests.lock();
            seen.sort_unstable();
            if dry_run {
                assert_eq!(*seen, [LOG_REQUEST], "dry run must only send the log");
            } else {
                assert_eq!(seen.len(), 7, "unexpected live requests: {seen:?}");
                assert_eq!(
                    seen[..6],
                    [
                        "DELETE /api/v10/channels/11/messages/101",
                        "DELETE /api/v10/channels/12/messages/102",
                        "DELETE /api/v10/channels/13/messages/103",
                        "GET /api/v10/guilds/10/bans/99",
                        "GET /api/v10/guilds/10/members/99",
                        LOG_REQUEST,
                    ],
                );
                assert_ban_request(&seen[6], 10, 99, 0);
            }
            let reports = reports.lock();
            assert_eq!(reports.len(), 1);
            let report = serde_json::from_str(&reports[0]).unwrap();
            let text = crate::logging::tests::log_text(&report);
            if dry_run {
                assert!(
                    text.contains("Repeated text test") && text.contains("log only"),
                    "{text}"
                );
            } else {
                assert!(
                    text.contains("ban Succeeded") && text.contains("deleted 3 messages"),
                    "{text}"
                );
            }
        }
    }

    fn policy() -> Policy {
        Policy {
            mode: "exact_text".into(),
            window_secs: 60,
            min_channels: 3,
            min_length: 4,
            enforce: false,
        }
    }
    fn post(id: u64, channel: u64, at: Instant, text: &str) -> Post {
        Post {
            id,
            channel,
            at,
            edited_ms: 0,
            text: text.into(),
            cost: 8,
            revision: 0,
            own_delete: Weak::new(),
        }
    }

    fn check_replacement_byte_budget(
        guild_post_counts: &[usize],
        full_usage: (usize, usize),
        now: Instant,
    ) {
        let detector = Detector::default();
        let policy = policy();
        let text = "a".repeat(2048 - 64);
        let shorter = &text[1..];
        let longer = format!("{text}b");
        let observed = |id, text: &str, edited_ms| Post {
            edited_ms,
            cost: 64 + text.len(),
            revision: detector.revision(),
            ..post(id, 10, now, text)
        };
        let usage = || {
            let state = detector.state.lock();
            (state.guilds[&1].bytes, state.bytes)
        };
        for (guild_index, count) in guild_post_counts.iter().enumerate() {
            for slot in 0..*count {
                let input = if guild_index == 0 && slot == 0 {
                    shorter
                } else {
                    &text
                };
                assert_eq!(
                    detector.admit(
                        AdmitSubject {
                            guild: guild_index as u64 + 1,
                            author: (slot / MAX_POSTS) as u64 + 1,
                        },
                        observed(slot as u64 + 1, input, 0),
                        (0, 0),
                        &policy,
                        now,
                        false,
                    ),
                    AdmitOutcome::Admitted
                );
            }
        }
        let edit = |text: &str, edited_ms| {
            detector.admit(
                AdmitSubject {
                    guild: 1,
                    author: 1,
                },
                observed(1, text, edited_ms),
                (0, 0),
                &policy,
                now,
                true,
            )
        };

        let (full_guild, full_process) = full_usage;
        let below_limit = (full_guild - 1, full_process - 1);
        assert_eq!(usage(), below_limit);
        assert_eq!(edit(&text, 2), AdmitOutcome::Admitted, "exact fit");
        assert_eq!(usage(), full_usage);
        assert_eq!(edit(&longer, 1), AdmitOutcome::Unchanged, "older edit");
        assert_eq!(edit(&text, 3), AdmitOutcome::Unchanged, "same text");
        assert_eq!(usage(), full_usage);
        assert_eq!(edit(shorter, 4), AdmitOutcome::Admitted, "shrinking edit");
        assert_eq!(usage(), below_limit);
        assert_eq!(edit(&text, 5), AdmitOutcome::Admitted);
        assert_eq!(usage(), full_usage);

        let revision = detector.revision();
        let retry = observed(1, shorter, 7);
        let unrelated_edit = observed(1, shorter, 6);
        let outcome = edit(&longer, 6);
        let retired_usage = (full_guild - 2048, full_process - 2048);
        assert_eq!(
            usage(),
            retired_usage,
            "over-budget edit must retire the previous cost under the lock ({outcome:?})",
        );
        assert_eq!(detector.author_of(1, 10, 1), None);
        assert!(apply_admit_outcome(&detector, outcome, 1, 10, 1, true).is_none());
        assert_eq!(usage(), retired_usage);
        assert_eq!(detector.author_of(1, 10, 2), Some(1));
        let retry_outcome = detector.admit(
            AdmitSubject {
                guild: 1,
                author: 1,
            },
            retry,
            (0, 0),
            &policy,
            now,
            true,
        );
        assert_eq!(retry_outcome, AdmitOutcome::Retired);
        assert!(apply_admit_outcome(&detector, retry_outcome, 1, 10, 1, true).is_none());
        assert_eq!(detector.author_of(1, 10, 1), None);
        assert_eq!(usage(), retired_usage);

        let unrelated = detector.admit(
            AdmitSubject {
                guild: 2,
                author: 1,
            },
            unrelated_edit,
            (0, 0),
            &policy,
            now,
            true,
        );
        assert!(apply_admit_outcome(&detector, unrelated.clone(), 2, 10, 1, true).is_none());
        assert_eq!(
            unrelated,
            AdmitOutcome::Admitted,
            "in-flight edit in another guild"
        );
        assert_eq!(detector.author_of(2, 10, 1), Some(1));
        assert_eq!(detector.revision(), revision);
        assert_eq!(usage(), (retired_usage.0, retired_usage.1 - 1));
    }

    #[tokio::test(start_paused = true)]
    async fn replacement_byte_budget_enforces_the_guild_limit() {
        check_replacement_byte_budget(
            &[512, 1],
            (1_048_576, 1_050_624),
            tokio::time::Instant::now().into_std(),
        );
    }

    #[tokio::test(start_paused = true)]
    async fn replacement_byte_budget_enforces_the_process_limit() {
        check_replacement_byte_budget(
            &[256, 512, 512, 512, 256],
            (524_288, 4_194_304),
            tokio::time::Instant::now().into_std(),
        );
    }
}
