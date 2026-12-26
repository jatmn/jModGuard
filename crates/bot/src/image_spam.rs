//! Bounded exact-image observations. Punishment uses `spam_actions`, not automod.
use crate::spam_detector::{AdmitSubject, KEEP, Key, ReportWindow, remove_indexed_post};
use crate::state::{BotState, CachedGuildConfig};
use jmodguard::custom_rules::spam_scope_admits as may_admit;
use jmodguard::db::guild_data::TextEvidence;
use jmodguard::image_spam::{Attachment, DownloadError, Hash, Hasher, Limits, Policy};
use parking_lot::Mutex;
use serenity::{
    client::Context,
    model::{channel::Message, event::MessageUpdateEvent, id::GuildId},
};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

#[derive(Clone)]
enum AdmitOutcome {
    Unchanged,
    Admitted,
    Matched(Job),
    Rejected,
}

#[derive(Clone)]
enum ReplaceOutcome {
    Unchanged,
    OverBudget,
    Updated(Option<Job>),
}

#[derive(Clone)]
struct Post {
    id: u64,
    channel: u64,
    serial: u64,
    at: Instant,
    files: Vec<Attachment>,
    metadata: Vec<ImageMetadata>,
    /// Distinct computed hashes; no image bytes are retained.
    hashes: Option<Vec<Hash>>,
    valid: bool,
    cost: usize,
    revision: u64,
    edited_ms: i64,
    /// Weak, per-dispatch receipt; never keeps enforcement alive in the detector.
    own_delete: Weak<AtomicBool>,
}

/// Bounded proof owned by one enforcement, usable only after a successful delete
/// and its Gateway echo. The live observation is still retired normally.
pub(crate) struct OwnDelete {
    post: Post,
    proof_lifetime: Weak<()>,
    echoed: Arc<AtomicBool>,
    result: DeleteResult,
}

impl OwnDelete {
    pub(crate) fn finish(&mut self, succeeded: bool) {
        self.result = if succeeded {
            DeleteResult::Succeeded
        } else {
            DeleteResult::Unconfirmed
        };
    }
}
#[derive(Debug, PartialEq)]
struct ImageMatch {
    messages: Vec<(u64, u64)>,
    proving: Vec<Hash>,
    known_bad: bool,
}
/// Reservation kind and deadline remain independent. An expired Match slot
/// does not establish a verified match; only CompleteOutcome supplies proof.
#[derive(Clone, Copy)]
enum WindowOwner {
    Match,
    IncompleteNotice,
}

impl WindowOwner {
    fn is_incomplete(self) -> bool {
        matches!(self, Self::IncompleteNotice)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DeleteResult {
    Unconfirmed,
    Succeeded,
}

struct Bucket {
    retired_before: u64,
    window: Duration,
    last_seen: Instant,
    token: (u64, u64),
    /// Shared with the parked watermark, never kept alive by delete receipts.
    proof_lifetime: Arc<()>,
    posts: Vec<Post>,
    budget: Budget,
    reported_until: Instant,
    /// Kind of the reservation bounded by `reported_until`.
    notice: WindowOwner,
}
/// Replay/rate tombstone after posts are gone; does not occupy live author slots.
struct Watermark {
    proof_lifetime: Arc<()>,
    retired_before: u64,
    last_seen: Instant,
    token: (u64, u64),
    budget: Budget,
    reported_until: Instant,
    notice: WindowOwner,
}
struct Guild {
    bytes: usize,
    authors: HashMap<u64, Bucket>,
    watermarks: HashMap<u64, Watermark>,
    budget: Budget,
}
struct State {
    revision: u64,
    guilds: HashMap<u64, Guild>,
    index: HashMap<Key, u64>,
    authors: usize,
    serial: u64,
    bytes: usize,
    budget: Budget,
}
#[derive(Clone)]
struct Budget {
    start: Instant,
    requests: u64,
    bytes: u64,
}
impl Budget {
    fn new(now: Instant) -> Self {
        Self {
            start: now,
            requests: 0,
            bytes: 0,
        }
    }
    fn reset(&mut self, now: Instant) {
        if now.duration_since(self.start) >= Duration::from_secs(60) {
            *self = Self::new(now);
        }
    }
    fn fits(
        &mut self,
        now: Instant,
        requests: u64,
        bytes: u64,
        request_limit: u64,
        byte_limit: u64,
    ) -> bool {
        self.reset(now);
        self.requests
            .checked_add(requests)
            .is_some_and(|n| n <= request_limit)
            && self
                .bytes
                .checked_add(bytes)
                .is_some_and(|n| n <= byte_limit)
    }
    fn charge(&mut self, requests: u64, bytes: u64) {
        self.requests += requests;
        self.bytes += bytes;
    }
}
struct Occupancy<'a> {
    guilds: &'a mut HashMap<u64, Guild>,
    index: &'a mut HashMap<Key, u64>,
    bytes: &'a mut usize,
    authors: &'a mut usize,
}
impl State {
    fn occupancy(&mut self) -> Occupancy<'_> {
        let Self {
            guilds,
            index,
            bytes,
            authors,
            ..
        } = self;
        Occupancy {
            guilds,
            index,
            bytes,
            authors,
        }
    }
}
/// Replay tombstone is `retired_before` plus index removal — not a full-cost `Post`.
fn retire_posts(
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
fn retire_author(
    occupancy: &mut Occupancy<'_>,
    guild: u64,
    author: u64,
    max_watermarks: usize,
    drop_post: impl FnMut(&Post) -> bool,
) {
    let Some(g) = occupancy.guilds.get_mut(&guild) else {
        return;
    };
    {
        let Some(b) = g.authors.get_mut(&author) else {
            return;
        };
        retire_posts(
            b,
            guild,
            &mut g.bytes,
            occupancy.index,
            occupancy.bytes,
            drop_post,
        );
    }
    if g.authors
        .get(&author)
        .is_some_and(|bucket| bucket.posts.is_empty())
    {
        park_author(g, occupancy.authors, author, max_watermarks);
    }
}
fn park_author(g: &mut Guild, authors: &mut usize, author: u64, max_watermarks: usize) {
    let Some(b) = g.authors.remove(&author) else {
        return;
    };
    *authors -= 1;
    g.watermarks.insert(
        author,
        Watermark {
            proof_lifetime: b.proof_lifetime,
            retired_before: b.retired_before,
            last_seen: b.last_seen,
            token: b.token,
            budget: b.budget,
            reported_until: b.reported_until,
            notice: b.notice,
        },
    );
    while g.watermarks.len() > max_watermarks {
        let Some(oldest) = g
            .watermarks
            .iter()
            .filter(|(id, _)| **id != author)
            .min_by_key(|(_, w)| w.last_seen)
            .map(|(id, _)| *id)
            .or_else(|| {
                g.watermarks
                    .iter()
                    .min_by_key(|(_, w)| w.last_seen)
                    .map(|(id, _)| *id)
            })
        else {
            break;
        };
        g.watermarks.remove(&oldest);
    }
}

pub struct Detector {
    limits: Limits,
    state: Mutex<State>,
    hasher: Hasher,
    slots: Arc<tokio::sync::Semaphore>,
    metadata_slots: Arc<tokio::sync::Semaphore>,
    dropped: std::sync::atomic::AtomicU64,
    /// Fixture time for the clock reads behind `Detector::now`.
    #[cfg(test)]
    fixed_now: std::sync::OnceLock<Instant>,
}
#[derive(Clone)]
struct Job {
    guild: u64,
    author: u64,
    token: (u64, u64),
    posts: Vec<Post>,
}
#[derive(Debug, Clone, PartialEq)]
enum AnalysisGate {
    ProcessBudget {
        requests: u64,
        request_limit: u64,
        bytes: u64,
        byte_limit: u64,
    },
    GuildBudget {
        requests: u64,
        request_limit: u64,
    },
    AuthorBudget {
        requests: u64,
        request_limit: u64,
    },
    HttpStatus {
        status: u16,
    },
    ContentEncoding,
    SizeMismatch {
        declared: u64,
        received: u64,
    },
    Timeout {
        timeout_secs: u64,
        elapsed_ms: u64,
    },
    Transport,
    BodyRead,
    ComparisonSteps {
        steps: usize,
    },
}

impl AnalysisGate {
    fn sentence(&self) -> String {
        match self {
            Self::ProcessBudget {
                requests,
                request_limit,
                bytes,
                byte_limit,
            } => format!(
                "Stopped at the process budget ({requests}/{request_limit} requests, {bytes}/{byte_limit} bytes)."
            ),
            Self::GuildBudget {
                requests,
                request_limit,
            } => format!(
                "Stopped at the guild request budget ({requests}/{request_limit} requests)."
            ),
            Self::AuthorBudget {
                requests,
                request_limit,
            } => format!(
                "Stopped at the author request budget ({requests}/{request_limit} requests)."
            ),
            Self::HttpStatus { status } => format!("Stopped at HTTP status {status}."),
            Self::ContentEncoding => {
                "Stopped because the response was content-encoded.".to_string()
            }
            Self::SizeMismatch { declared, received } => format!(
                "Stopped because the body length did not match the declared size (declared {declared}, received {received})."
            ),
            Self::Timeout {
                timeout_secs,
                elapsed_ms,
            } => format!("Stopped at the {timeout_secs}s download deadline after {elapsed_ms}ms."),
            Self::Transport => "Stopped because the download failed before a response.".to_string(),
            Self::BodyRead => "Stopped because the response body could not be read.".to_string(),
            Self::ComparisonSteps { steps } => {
                format!("Stopped at the comparison step budget ({steps} steps).")
            }
        }
    }

    fn gate_field(&self) -> &'static str {
        match self {
            Self::ProcessBudget { .. } => "process_budget",
            Self::GuildBudget { .. } => "guild_budget",
            Self::AuthorBudget { .. } => "author_budget",
            Self::HttpStatus { .. } => "http_status",
            Self::ContentEncoding => "content_encoding",
            Self::SizeMismatch { .. } => "size_mismatch",
            Self::Timeout { .. } => "timeout",
            Self::Transport => "transport",
            Self::BodyRead => "body_read",
            Self::ComparisonSteps { .. } => "comparison_steps",
        }
    }

    fn scope(&self) -> &'static str {
        match self {
            Self::ProcessBudget { .. } => "process",
            Self::GuildBudget { .. } => "guild",
            Self::AuthorBudget { .. } => "author",
            _ => "job",
        }
    }
}

#[derive(Debug, PartialEq)]
enum Report {
    Verified(ImageMatch),
    Unverified(AnalysisGate),
}

#[derive(Debug, PartialEq)]
enum CompleteOutcome {
    Dropped,
    /// Comparison finished on hashes already stored for every live post, and
    /// there was no match. The job's failure must not open an incomplete notice.
    NoMatch,
    Report(Report),
    Suppressed(AnalysisGate),
}

enum ReserveOutcome {
    Ok,
    Stale,
    Miss(AnalysisGate),
}

pub(crate) struct MatchProof<'a> {
    pub token: (u64, u64),
    pub messages: &'a [(u64, u64)],
    pub evidence: &'a [TextEvidence],
    pub policy: &'a Policy,
    pub now: Instant,
}

impl Detector {
    #[cfg(test)]
    pub(crate) fn author_budget_requests(&self, guild: u64, author: u64) -> u64 {
        self.state
            .lock()
            .guilds
            .get(&guild)
            .and_then(|g| g.authors.get(&author))
            .map(|b| b.budget.requests)
            .unwrap_or(0)
    }

    #[cfg(test)]
    pub(crate) fn process_budget_requests(&self) -> u64 {
        self.state.lock().budget.requests
    }

    #[cfg(test)]
    pub(crate) fn process_budget_bytes(&self) -> u64 {
        self.state.lock().budget.bytes
    }

    #[cfg(test)]
    pub(crate) fn guild_budget_requests(&self, guild: u64) -> u64 {
        self.state
            .lock()
            .guilds
            .get(&guild)
            .map(|guild| guild.budget.requests)
            .unwrap_or(0)
    }

    #[cfg(test)]
    pub(crate) fn try_acquire_job_slot(&self) -> tokio::sync::OwnedSemaphorePermit {
        self.slots
            .clone()
            .try_acquire_owned()
            .expect("test job slot")
    }

    pub fn new(limits: Limits) -> anyhow::Result<Self> {
        Self::new_at(limits, Instant::now())
    }

    fn new_at(limits: Limits, now: Instant) -> anyhow::Result<Self> {
        limits.validate()?;
        Ok(Self {
            slots: Arc::new(tokio::sync::Semaphore::new(limits.concurrency)),
            metadata_slots: Arc::new(tokio::sync::Semaphore::new(limits.concurrency)),
            limits,
            state: Mutex::new(State {
                revision: 0,
                guilds: HashMap::new(),
                index: HashMap::new(),
                authors: 0,
                serial: 0,
                bytes: 0,
                budget: Budget::new(now),
            }),
            hasher: Hasher::default(),
            dropped: std::sync::atomic::AtomicU64::new(0),
            #[cfg(test)]
            fixed_now: std::sync::OnceLock::new(),
        })
    }

    /// Monotonic time for observation windows and download budgets.
    pub(crate) fn now(&self) -> Instant {
        #[cfg(test)]
        if let Some(now) = self.fixed_now.get() {
            return *now;
        }
        Instant::now()
    }

    /// Use this detector's initial budget timestamp for all observations in the test.
    #[cfg(test)]
    fn freeze_clock(&self) -> Instant {
        *self
            .fixed_now
            .get_or_init(|| self.state.lock().budget.start)
    }

    pub(crate) fn hasher(&self) -> &Hasher {
        &self.hasher
    }
    pub(crate) fn download_timeout(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.limits.timeout_secs)
    }
    fn capacity_drop(&self) {
        use std::sync::atomic::Ordering;
        let count = self.dropped.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
        if count.is_power_of_two() {
            tracing::warn!(
                count,
                "image test coverage limited by admission capacity or unsupported attachments"
            );
        }
    }
    /// Timer-only global scan; event work touches just one bounded author bucket.
    pub fn prune(&self) {
        self.prune_at(self.now());
    }
    fn prune_at(&self, now: Instant) {
        let mut state = self.state.lock();
        let max_watermarks = self.limits.max_authors_per_guild;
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
                if let Some(b) = g.authors.get_mut(&author) {
                    let window = b.window;
                    retire_posts(b, *guild, &mut g.bytes, index, bytes, |p| {
                        now.duration_since(p.at) >= window
                    });
                }
                if g.authors.get(&author).is_some_and(|b| b.posts.is_empty()) {
                    park_author(g, authors, author, max_watermarks);
                } else if g
                    .authors
                    .get(&author)
                    .is_some_and(|b| now.duration_since(b.last_seen) >= KEEP)
                    && let Some(b) = g.authors.remove(&author)
                {
                    *authors -= 1;
                    for p in &b.posts {
                        remove_indexed_post(
                            index,
                            (*guild, p.channel, p.id),
                            p.cost,
                            bytes,
                            &mut g.bytes,
                        );
                    }
                }
            }
            g.watermarks
                .retain(|_, w| now.duration_since(w.last_seen) < KEEP);
            !g.authors.is_empty()
                || !g.watermarks.is_empty()
                || now.duration_since(g.budget.start) < Duration::from_secs(60)
        });
        if guilds.capacity() > guilds.len().saturating_mul(4).max(32) {
            guilds.shrink_to_fit();
        }
        if index.capacity() > index.len().saturating_mul(4).max(64) {
            index.shrink_to_fit();
        }
    }
    pub fn author_of(&self, guild: u64, channel: u64, message: u64) -> Option<u64> {
        self.state
            .lock()
            .index
            .get(&(guild, channel, message))
            .copied()
    }
    /// Retain only a short tombstone: a duplicate create must not resurrect an edit/delete.
    pub fn revision(&self) -> u64 {
        self.state.lock().revision
    }

    /// True when every matched message is still indexed under this author with the
    /// same config token and the current stored hashes still prove the exact-image match.
    pub(crate) fn match_still_proving(
        &self,
        guild: u64,
        author: u64,
        proof: MatchProof<'_>,
    ) -> bool {
        self.enforcement_still_proving(guild, author, proof, &[])
    }

    pub(crate) fn enforcement_still_proving(
        &self,
        guild: u64,
        author: u64,
        proof: MatchProof<'_>,
        own_deletes: &[OwnDelete],
    ) -> bool {
        self.check_proof(guild, author, proof, own_deletes, None)
    }

    pub(crate) fn metadata_still_proving(
        &self,
        guild: u64,
        author: u64,
        proof: MatchProof<'_>,
        own_deletes: &[OwnDelete],
        serials: [u64; 2],
    ) -> bool {
        self.check_proof(guild, author, proof, own_deletes, Some(serials))
    }

    fn check_proof(
        &self,
        guild: u64,
        author: u64,
        proof: MatchProof<'_>,
        own_deletes: &[OwnDelete],
        metadata_serials: Option<[u64; 2]>,
    ) -> bool {
        let state = self.state.lock();
        let Some(g) = state.guilds.get(&guild) else {
            return false;
        };
        let bucket = g.authors.get(&author);
        let Some((token, proof_lifetime)) =
            bucket.map(|b| (b.token, &b.proof_lifetime)).or_else(|| {
                g.watermarks
                    .get(&author)
                    .map(|w| (w.token, &w.proof_lifetime))
            })
        else {
            return false;
        };
        if token != proof.token {
            return false;
        }
        let posts: Vec<_> = proof
            .messages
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
                            && deleted
                                .proof_lifetime
                                .ptr_eq(&Arc::downgrade(proof_lifetime))
                            && deleted.result == DeleteResult::Succeeded
                            && deleted.echoed.load(Ordering::Acquire)
                    })
                    .map(|deleted| &deleted.post)
            })
            .collect();
        if posts.len() != proof.messages.len()
            || posts.iter().any(|p| !live(p, proof.policy, proof.now))
        {
            return false;
        }
        if let Some(serials) = metadata_serials {
            return posts.iter().map(|post| post.serial).eq(serials);
        }
        if posts.iter().any(|post| {
            let expected = proof.evidence.iter().find(|item| {
                item.channel_id == post.channel as i64
                    && item.message_id == post.id as i64
                    && item.author_id == author as i64
            });
            !matches!(
                (post.hashes.as_deref(), expected),
                (Some(hashes), Some(item)) if format_hashes(hashes) == item.text
            )
        }) {
            return false;
        }
        let Ok(Some(image_match)) =
            common_images(&posts, proof.policy, self.limits.comparison_steps)
        else {
            return false;
        };
        image_match.messages.len() == proof.messages.len()
            && proof
                .messages
                .iter()
                .all(|message| image_match.messages.contains(message))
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
        if state.index.get(&(guild, channel, message)) != Some(&author) {
            return None;
        }
        let bucket = state.guilds.get_mut(&guild)?.authors.get_mut(&author)?;
        if bucket.token != token {
            return None;
        }
        let post = bucket
            .posts
            .iter_mut()
            .find(|p| p.channel == channel && p.id == message)?;
        let deleted = OwnDelete {
            post: post.clone(),
            proof_lifetime: Arc::downgrade(&bucket.proof_lifetime),
            echoed: Arc::new(AtomicBool::new(false)),
            result: DeleteResult::Unconfirmed,
        };
        post.own_delete = Arc::downgrade(&deleted.echoed);
        Some(deleted)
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
        let mut occupancy = state.occupancy();
        retire_author(
            &mut occupancy,
            guild,
            author,
            self.limits.max_authors_per_guild,
            |p| {
                if p.id != message || p.channel != channel {
                    return false;
                }
                if delete_echo && let Some(echoed) = p.own_delete.upgrade() {
                    echoed.store(true, Ordering::Release);
                }
                true
            },
        );
    }
    pub fn invalidate_author(&self, guild: u64, author: u64) {
        let mut state = self.state.lock();
        state.revision = state.revision.wrapping_add(1);
        let mut occupancy = state.occupancy();
        retire_author(
            &mut occupancy,
            guild,
            author,
            self.limits.max_authors_per_guild,
            |_| true,
        );
        // Own echoes may already have parked the author. Revoke the detached
        // receipts as well as the live posts, without restoring any observations.
        if let Some(w) = state
            .guilds
            .get_mut(&guild)
            .and_then(|g| g.watermarks.get_mut(&author))
        {
            w.proof_lifetime = Arc::new(());
        }
    }
    pub fn invalidate_guild(&self, guild: u64) {
        let mut state = self.state.lock();
        state.revision = state.revision.wrapping_add(1);
        let author_ids: Vec<u64> = state
            .guilds
            .get(&guild)
            .map(|g| g.authors.keys().copied().collect())
            .unwrap_or_default();
        let mut occupancy = state.occupancy();
        for author in author_ids {
            retire_author(
                &mut occupancy,
                guild,
                author,
                self.limits.max_authors_per_guild,
                |_| true,
            );
        }
        if let Some(g) = state.guilds.get_mut(&guild) {
            for w in g.watermarks.values_mut() {
                w.proof_lifetime = Arc::new(());
            }
        }
    }
    fn admit(
        &self,
        subject: AdmitSubject,
        mut post: Post,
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
        // Expire this author in O(posts), keeping a bounded ID watermark
        // so expired/edited creates cannot return after a settings change.
        {
            let mut occupancy = state.occupancy();
            if let Some(window) = occupancy
                .guilds
                .get(&guild)
                .and_then(|g| g.authors.get(&author))
                .map(|b| b.window)
            {
                retire_author(
                    &mut occupancy,
                    guild,
                    author,
                    self.limits.max_authors_per_guild,
                    |p| now.duration_since(p.at) >= window,
                );
            }
            if occupancy
                .guilds
                .get(&guild)
                .and_then(|g| g.authors.get(&author))
                .is_some_and(|b| b.token != token)
            {
                retire_author(
                    &mut occupancy,
                    guild,
                    author,
                    self.limits.max_authors_per_guild,
                    |_| true,
                );
            }
        }
        let retired_before = state.guilds.get(&guild).and_then(|g| {
            g.authors
                .get(&author)
                .map(|b| b.retired_before)
                .or_else(|| g.watermarks.get(&author).map(|w| w.retired_before))
        });
        post.cost = retained_post_bytes(&post);
        if replace
            && let Some(outcome) = replace_existing(
                &mut state,
                ReplaceExistingInput {
                    guild,
                    author,
                    post: &post,
                    token,
                    policy,
                    now,
                    limits: &self.limits,
                },
            )
        {
            return match outcome {
                ReplaceOutcome::Unchanged => AdmitOutcome::Unchanged,
                ReplaceOutcome::OverBudget => {
                    self.capacity_drop();
                    AdmitOutcome::Rejected
                }
                ReplaceOutcome::Updated(None) => AdmitOutcome::Admitted,
                ReplaceOutcome::Updated(Some(job)) => AdmitOutcome::Matched(job),
            };
        }
        if state.index.contains_key(&key) || retired_before.is_some_and(|id| post.id <= id) {
            return AdmitOutcome::Rejected;
        }
        let exists = state
            .guilds
            .get(&guild)
            .is_some_and(|g| g.authors.contains_key(&author));
        if !exists
            && (state.authors >= self.limits.max_authors
                || state
                    .guilds
                    .get(&guild)
                    .is_some_and(|g| g.authors.len() >= self.limits.max_authors_per_guild))
        {
            self.capacity_drop();
            return AdmitOutcome::Rejected;
        }
        if state.bytes + post.cost > self.limits.metadata_bytes
            || state
                .guilds
                .get(&guild)
                .is_some_and(|g| g.bytes + post.cost > self.limits.metadata_bytes_per_guild)
            || post.cost > self.limits.metadata_bytes_per_guild
        {
            self.capacity_drop();
            return AdmitOutcome::Rejected;
        }
        let cost = post.cost;
        let serial = match state.serial.checked_add(1) {
            Some(serial) => serial,
            None => return AdmitOutcome::Rejected,
        };
        state.serial = serial;
        post.serial = serial;
        let g = state.guilds.entry(guild).or_insert_with(|| Guild {
            bytes: 0,
            authors: HashMap::new(),
            watermarks: HashMap::new(),
            budget: Budget::new(now),
        });
        let watermark = g.watermarks.remove(&author);
        let b = g.authors.entry(author).or_insert_with(|| Bucket {
            proof_lifetime: watermark
                .as_ref()
                .map(|w| Arc::clone(&w.proof_lifetime))
                .unwrap_or_default(),
            retired_before: watermark.as_ref().map(|w| w.retired_before).unwrap_or(0),
            window: Duration::from_secs(policy.window_secs),
            last_seen: now,
            token: watermark.as_ref().map(|w| w.token).unwrap_or(token),
            posts: vec![],
            budget: watermark
                .as_ref()
                .map(|w| w.budget.clone())
                .unwrap_or_else(|| Budget::new(now)),
            reported_until: watermark.as_ref().map(|w| w.reported_until).unwrap_or(now),
            notice: watermark
                .as_ref()
                .map(|w| w.notice)
                .unwrap_or(WindowOwner::Match),
        });
        if b.token != token {
            if b.notice.is_incomplete() {
                b.notice = WindowOwner::Match;
                b.reported_until = now;
            }
            b.proof_lifetime = Arc::new(());
        }
        b.token = token;
        if b.posts.len() >= self.limits.max_posts_per_author {
            self.capacity_drop();
            return AdmitOutcome::Rejected;
        }
        b.window = Duration::from_secs(policy.window_secs);
        b.last_seen = now;
        b.posts.push(post);
        g.bytes += cost;
        state.bytes += cost;
        if !exists {
            state.authors += 1;
        }
        state.index.insert(key, author);
        let b = &state.guilds[&guild].authors[&author];
        match candidate_job(guild, author, token, b, policy, now) {
            Some(job) => AdmitOutcome::Matched(job),
            None => AdmitOutcome::Admitted,
        }
    }
    fn claim_metadata_match(
        &self,
        guild: u64,
        author: u64,
        message: (u64, u64),
        token: (u64, u64),
        policy: &Policy,
        now: Instant,
    ) -> Option<MetadataMatch> {
        let mut state = self.state.lock();
        let bucket = state.guilds.get_mut(&guild)?.authors.get_mut(&author)?;
        if bucket.token != token || (now < bucket.reported_until && !bucket.notice.is_incomplete())
        {
            return None;
        }
        let window = Duration::from_secs(policy.window_secs.min(FAST_MATCH_WINDOW_SECS));
        let recent = |post: &Post| post.valid && now.duration_since(post.at) < window;
        let incoming = bucket.posts.iter().find(|post| {
            (post.channel, post.id) == message && recent(post) && !post.metadata.is_empty()
        })?;
        let earlier = bucket.posts.iter().find(|post| {
            post.channel != incoming.channel
                && recent(post)
                && (post.hashes.is_none() || incoming.hashes.is_none())
                && incoming
                    .metadata
                    .iter()
                    .any(|item| post.metadata.contains(item))
        })?;
        let serials = [earlier.serial, incoming.serial];
        let messages = vec![(earlier.channel, earlier.id), message];
        let excerpts = [earlier, incoming]
            .into_iter()
            .map(|post| TextEvidence {
                channel_id: post.channel as i64,
                message_id: post.id as i64,
                author_id: author as i64,
                occurred_at_ms: post.edited_ms.max(1),
                text: "Matching image attachment metadata".into(),
            })
            .collect();
        let until = now + Duration::from_secs(policy.window_secs);
        bucket.notice = WindowOwner::Match;
        bucket.reported_until = until;
        Some(MetadataMatch {
            messages,
            excerpts,
            serials,
            reservation: ReportWindow { token, until },
        })
    }

    fn reserve(&self, job: &mut Job, policy: &Policy, now: Instant) -> ReserveOutcome {
        let mut s = self.state.lock();
        // The job cloned its posts at admission. Another job may have stored
        // hashes since then. Count only attachments that are still missing.
        if let Some(bucket) = s
            .guilds
            .get(&job.guild)
            .and_then(|guild| guild.authors.get(&job.author))
        {
            copy_stored_hashes(job, bucket, policy, now);
        }
        let (requests, bytes) = job
            .posts
            .iter()
            .filter(|post| post.hashes.is_none())
            .flat_map(|post| &post.files)
            .fold((0u64, 0u64), |(n, b), file| (n + 1, b + file.size));
        if !s.budget.fits(
            now,
            requests,
            bytes,
            self.limits.requests_per_minute,
            self.limits.bytes_per_minute,
        ) {
            // `fits` already rolled an expired window. Report that usage, not the previous one.
            return ReserveOutcome::Miss(AnalysisGate::ProcessBudget {
                requests: s.budget.requests,
                request_limit: self.limits.requests_per_minute,
                bytes: s.budget.bytes,
                byte_limit: self.limits.bytes_per_minute,
            });
        }
        let Some(g) = s.guilds.get_mut(&job.guild) else {
            return ReserveOutcome::Stale;
        };
        if !g.budget.fits(
            now,
            requests,
            bytes,
            self.limits.requests_per_guild_minute,
            u64::MAX,
        ) {
            return ReserveOutcome::Miss(AnalysisGate::GuildBudget {
                requests: g.budget.requests,
                request_limit: self.limits.requests_per_guild_minute,
            });
        }
        let Some(b) = g.authors.get_mut(&job.author) else {
            return ReserveOutcome::Stale;
        };
        if b.token != job.token
            || job.posts.iter().any(|old| {
                !b.posts
                    .iter()
                    .any(|p| p.serial == old.serial && live(p, policy, now))
            })
        {
            return ReserveOutcome::Stale;
        }
        if !b.budget.fits(
            now,
            requests,
            bytes,
            self.limits.requests_per_author_minute,
            u64::MAX,
        ) {
            return ReserveOutcome::Miss(AnalysisGate::AuthorBudget {
                requests: b.budget.requests,
                request_limit: self.limits.requests_per_author_minute,
            });
        }
        b.budget.charge(requests, bytes);
        g.budget.charge(requests, bytes);
        s.budget.charge(requests, bytes);
        ReserveOutcome::Ok
    }
    fn complete(
        &self,
        job: Job,
        policy: &Policy,
        failed: bool,
        job_gate: AnalysisGate,
        now: Instant,
    ) -> CompleteOutcome {
        let mut s = self.state.lock();
        let Some(g) = s.guilds.get_mut(&job.guild) else {
            return CompleteOutcome::Dropped;
        };
        let Some(b) = g.authors.get_mut(&job.author) else {
            return CompleteOutcome::Dropped;
        };
        if b.token != job.token {
            return CompleteOutcome::Dropped;
        }
        // A verified hit owns the window. A blocked-analysis notice does not, so an
        // in-flight job that later proves the same posts can still report the match.
        if now < b.reported_until && !b.notice.is_incomplete() {
            return CompleteOutcome::Dropped;
        }
        // Every participating observation must still be the same live post.
        if job.posts.iter().any(|old| {
            !b.posts
                .iter()
                .any(|p| p.serial == old.serial && live(p, policy, now))
        }) {
            return CompleteOutcome::Dropped;
        }
        for old in job.posts {
            if let Some(p) = b.posts.iter_mut().find(|p| p.serial == old.serial)
                && old.hashes.is_some()
            {
                p.hashes = old.hashes;
            }
        }
        let posts: Vec<_> = b
            .posts
            .iter()
            .filter(|p| hash_candidate(p, policy, now))
            .collect();
        let compared = common_images(&posts, policy, self.limits.comparison_steps);
        let covered = posts.iter().all(|post| post.hashes.is_some());
        // Hashes that already prove the common set win over a download or budget failure
        // on some other file. The failure notice is used only when no match was proven
        // and at least one live post still has no hash.
        let report = match compared {
            Ok(Some(matched)) => Report::Verified(matched),
            Ok(None) if failed && covered => return CompleteOutcome::NoMatch,
            Ok(None) if !failed => return CompleteOutcome::Dropped,
            Ok(None) => Report::Unverified(job_gate),
            Err(()) => Report::Unverified(AnalysisGate::ComparisonSteps {
                steps: self.limits.comparison_steps,
            }),
        };
        match &report {
            Report::Verified(_) => {
                b.notice = WindowOwner::Match;
                b.reported_until = now + Duration::from_secs(policy.window_secs);
                CompleteOutcome::Report(report)
            }
            Report::Unverified(gate) => {
                if b.notice.is_incomplete() && now < b.reported_until {
                    return CompleteOutcome::Suppressed(gate.clone());
                }
                b.notice = WindowOwner::IncompleteNotice;
                b.reported_until = now + Duration::from_secs(policy.window_secs);
                CompleteOutcome::Report(report)
            }
        }
    }
    fn abort_report_window(
        &self,
        guild: u64,
        author: u64,
        reservation: ReportWindow,
        now: Instant,
    ) {
        let mut state = self.state.lock();
        if let Some(bucket) = state
            .guilds
            .get_mut(&guild)
            .and_then(|guild| guild.authors.get_mut(&author))
            && reservation.matches(bucket.token, bucket.reported_until)
        {
            bucket.reported_until = now;
        }
    }

    /// Whether this incomplete-notice reservation is still the author's.
    /// A parked author keeps it on the watermark.
    fn incomplete_notice_current(
        &self,
        guild: u64,
        author: u64,
        reservation: ReportWindow,
    ) -> bool {
        let state = self.state.lock();
        let Some(guild_state) = state.guilds.get(&guild) else {
            return false;
        };
        if let Some(bucket) = guild_state.authors.get(&author) {
            return bucket.notice.is_incomplete()
                && reservation.matches(bucket.token, bucket.reported_until);
        }
        guild_state
            .watermarks
            .get(&author)
            .is_some_and(|watermark| {
                watermark.notice.is_incomplete()
                    && reservation.matches(watermark.token, watermark.reported_until)
            })
    }

    /// Give back an incomplete-notice reservation when delivery did not succeed.
    /// A match window has a different owner, so it is left alone.
    fn release_incomplete_notice(
        &self,
        guild: u64,
        author: u64,
        reservation: ReportWindow,
        now: Instant,
    ) {
        let mut state = self.state.lock();
        let Some(guild_state) = state.guilds.get_mut(&guild) else {
            return;
        };
        if let Some(bucket) = guild_state.authors.get_mut(&author) {
            if bucket.notice.is_incomplete()
                && reservation.matches(bucket.token, bucket.reported_until)
            {
                bucket.notice = WindowOwner::Match;
                bucket.reported_until = now;
            }
            return;
        }
        if let Some(watermark) = guild_state.watermarks.get_mut(&author)
            && watermark.notice.is_incomplete()
            && reservation.matches(watermark.token, watermark.reported_until)
        {
            watermark.notice = WindowOwner::Match;
            watermark.reported_until = now;
        }
    }
}

fn copy_stored_hashes(job: &mut Job, bucket: &Bucket, policy: &Policy, now: Instant) {
    if bucket.token != job.token {
        return;
    }
    for post in &mut job.posts {
        if post.hashes.is_some() {
            continue;
        }
        let Some(stored) = bucket
            .posts
            .iter()
            .find(|live_post| live_post.serial == post.serial && live(live_post, policy, now))
            .and_then(|live_post| live_post.hashes.clone())
        else {
            continue;
        };
        post.hashes = Some(stored);
    }
}

fn finish_verified_report_window(
    detector: &Detector,
    guild: u64,
    author: u64,
    reservation: ReportWindow,
    disposition: crate::spam_actions::ReportDisposition,
    now: Instant,
) {
    if disposition == crate::spam_actions::ReportDisposition::Retryable {
        detector.abort_report_window(guild, author, reservation, now);
    }
}

fn retained_post_bytes(post: &Post) -> usize {
    256 + post
        .files
        .iter()
        .map(Attachment::retained_bytes)
        .sum::<usize>()
        + post
            .metadata
            .iter()
            .map(|item| {
                std::mem::size_of::<ImageMetadata>() + item.filename.len() + item.media_type.len()
            })
            .sum::<usize>()
}

fn file_key(post: &Post) -> Vec<(u64, u64)> {
    let mut keys: Vec<_> = post.files.iter().map(|f| (f.id, f.size)).collect();
    keys.sort_unstable();
    keys
}

fn candidate_job(
    guild: u64,
    author: u64,
    token: (u64, u64),
    bucket: &Bucket,
    policy: &Policy,
    now: Instant,
) -> Option<Job> {
    if now < bucket.reported_until && !bucket.notice.is_incomplete() {
        return None;
    }
    let posts: Vec<_> = bucket
        .posts
        .iter()
        .filter(|p| hash_candidate(p, policy, now))
        .cloned()
        .collect();
    if policy.managed_hashes().is_none()
        && (posts
            .iter()
            .map(|p| p.channel)
            .collect::<BTreeSet<_>>()
            .len()
            < policy.min_channels
            || !size_candidate(&posts, policy.min_attachments))
    {
        return None;
    }
    Some(Job {
        guild,
        author,
        token,
        posts,
    })
}

struct ReplaceExistingInput<'a> {
    guild: u64,
    author: u64,
    post: &'a Post,
    token: (u64, u64),
    policy: &'a Policy,
    now: Instant,
    limits: &'a Limits,
}

fn replace_existing(state: &mut State, input: ReplaceExistingInput<'_>) -> Option<ReplaceOutcome> {
    let ReplaceExistingInput {
        guild,
        author,
        post,
        token,
        policy,
        now,
        limits,
    } = input;
    let key = (guild, post.channel, post.id);
    if state.index.get(&key).copied() != Some(author) {
        return None;
    }
    let old = state
        .guilds
        .get(&guild)?
        .authors
        .get(&author)?
        .posts
        .iter()
        .find(|p| p.id == post.id && p.channel == post.channel)?;
    if (file_key(old) == file_key(post) && old.metadata == post.metadata)
        || post.edited_ms < old.edited_ms
    {
        return Some(ReplaceOutcome::Unchanged);
    }
    let growth = post.cost.saturating_sub(old.cost);
    if state.bytes + growth > limits.metadata_bytes
        || state.guilds.get(&guild)?.bytes + growth > limits.metadata_bytes_per_guild
    {
        return Some(ReplaceOutcome::OverBudget);
    }
    let serial = state.serial.checked_add(1)?;
    state.serial = serial;
    let g = state.guilds.get_mut(&guild)?;
    let b = g.authors.get_mut(&author)?;
    let old = b
        .posts
        .iter_mut()
        .find(|p| p.id == post.id && p.channel == post.channel)?;
    g.bytes = g.bytes.saturating_sub(old.cost);
    state.bytes = state.bytes.saturating_sub(old.cost);
    old.serial = serial;
    old.files = post.files.clone();
    old.metadata.clone_from(&post.metadata);
    old.hashes = None;
    old.at = post.at;
    old.edited_ms = post.edited_ms;
    old.revision = post.revision;
    old.valid = true;
    old.own_delete = Weak::new();
    old.cost = post.cost;
    g.bytes += old.cost;
    state.bytes += old.cost;
    // The edited post is a different observation. Drop only the incomplete reservation.
    if b.notice.is_incomplete() {
        b.notice = WindowOwner::Match;
        b.reported_until = now;
    }
    b.token = token;
    b.last_seen = now;
    Some(ReplaceOutcome::Updated(candidate_job(
        guild, author, token, b, policy, now,
    )))
}

fn apply_admit_outcome(
    detector: &Detector,
    outcome: AdmitOutcome,
    guild: u64,
    channel: u64,
    message: u64,
    replace: bool,
) -> Option<Job> {
    match outcome {
        AdmitOutcome::Unchanged | AdmitOutcome::Admitted => None,
        AdmitOutcome::Rejected => {
            if replace {
                detector.invalidate(guild, channel, message);
            }
            None
        }
        AdmitOutcome::Matched(job) => Some(job),
    }
}

fn spawn_image_job(
    app: &Arc<BotState>,
    ctx: &Context,
    detector: &Detector,
    job: Job,
    policy: Policy,
    channel: u64,
) {
    let Ok(permit) = Arc::clone(&detector.slots).try_acquire_owned() else {
        detector.capacity_drop();
        return;
    };
    let app = Arc::clone(app);
    let ctx = ctx.clone();
    tokio::spawn(async move {
        run_job(&app, &ctx, job, policy, channel, permit).await;
    });
}

fn live(p: &Post, policy: &Policy, now: Instant) -> bool {
    p.valid && now.duration_since(p.at) < Duration::from_secs(policy.window_secs)
}
fn size_candidate(posts: &[Post], minimum: usize) -> bool {
    posts.iter().enumerate().any(|(i, a)| {
        posts[i + 1..].iter().any(|b| {
            if a.channel == b.channel {
                return false;
            }
            let mut sizes: Vec<_> = b.files.iter().map(|f| f.size).collect();
            a.files
                .iter()
                .filter(|f| {
                    if let Some(i) = sizes.iter().position(|s| *s == f.size) {
                        sizes.swap_remove(i);
                        true
                    } else {
                        false
                    }
                })
                .count()
                >= minimum
        })
    })
}
/// Enumerate at most 1023 subsets per post (10 files). One common subset must
/// occur in the required number of DISTINCT channels, not a pairwise overlap chain.
fn common_images(
    posts: &[&Post],
    policy: &Policy,
    mut work: usize,
) -> Result<Option<ImageMatch>, ()> {
    // A managed digest recognizes a previously confirmed image on its first post.
    // Missing hashes are never proof. Membership/exemptions/replay guards remain shared.
    if let Some(managed_hashes) = policy.managed_hashes() {
        for anchor in posts {
            let Some(hashes) = &anchor.hashes else {
                continue;
            };
            for hash in hashes {
                work = work.checked_sub(1).ok_or(())?;
                if managed_hashes.contains(hash) {
                    let messages = posts
                        .iter()
                        .filter(|p| p.hashes.as_ref().is_some_and(|hs| hs.contains(hash)))
                        .map(|p| (p.channel, p.id))
                        .collect();
                    return Ok(Some(ImageMatch {
                        messages,
                        proving: vec![*hash],
                        known_bad: true,
                    }));
                }
            }
        }
    }
    for anchor in posts {
        let Some(hashes) = &anchor.hashes else {
            continue;
        };
        for mask in 1usize..(1 << hashes.len()) {
            if mask.count_ones() as usize != policy.min_attachments {
                continue;
            }
            let subset: Vec<_> = hashes
                .iter()
                .enumerate()
                .filter(|(i, _)| mask & (1 << i) != 0)
                .map(|(_, h)| *h)
                .collect();
            let mut matched = Vec::new();
            for p in posts {
                let Some(hs) = &p.hashes else { continue };
                let cost = subset.len() * hs.len() + 1;
                work = work.checked_sub(cost).ok_or(())?;
                if subset.iter().all(|h| hs.contains(h)) {
                    matched.push((p.channel, p.id));
                }
            }
            if matched
                .iter()
                .map(|(c, _)| c)
                .collect::<BTreeSet<_>>()
                .len()
                >= policy.min_channels
            {
                return Ok(Some(ImageMatch {
                    messages: matched,
                    proving: subset,
                    known_bad: false,
                }));
            }
        }
    }
    Ok(None)
}

fn eligible(
    rule: &crate::types::RuleDef,
    author: u64,
    channel: u64,
    roles: &[u64],
    is_moderator: bool,
) -> bool {
    may_admit(rule, author, channel, Some(roles), is_moderator)
}

/// Discord may omit image dimensions or the media type. An explicit image media
/// type is sufficient; without one, require dimensions and an image filename.
fn is_image_attachment(
    has_width: bool,
    has_height: bool,
    content_type: Option<&str>,
    filename: &str,
) -> bool {
    match content_type {
        Some(media_type) => media_type.starts_with("image/"),
        None => {
            has_width
                && has_height
                && filename.rsplit_once('.').is_some_and(|(_, extension)| {
                    ["jpg", "jpeg", "png", "gif", "webp", "avif"]
                        .iter()
                        .any(|image| extension.eq_ignore_ascii_case(image))
                })
        }
    }
}

/// Metadata available on the Gateway event before an attachment download. The
/// byte-hash matcher still uses the rule's configured image/channel thresholds.
const FAST_MATCH_WINDOW_SECS: u64 = 10;

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct ImageMetadata {
    size: u64,
    filename: String,
    media_type: String,
}

impl ImageMetadata {
    fn from_attachment(attachment: &serenity::model::channel::Attachment) -> Option<Self> {
        let filename = &attachment.filename;
        let media_type = attachment
            .content_type
            .as_deref()
            .and_then(|value| value.split(';').next())
            .unwrap_or("")
            .trim();
        // Reject oversized metadata instead of making distinct prefixes equal.
        if filename.is_empty() || filename.len() > 256 || media_type.len() > 128 {
            return None;
        }
        Some(Self {
            size: attachment.size.into(),
            filename: filename.clone(),
            media_type: media_type.to_ascii_lowercase(),
        })
    }
}

struct MetadataMatch {
    messages: Vec<(u64, u64)>,
    excerpts: Vec<TextEvidence>,
    serials: [u64; 2],
    reservation: ReportWindow,
}

struct ObservationDispatch {
    outcome: AdmitOutcome,
    guild: u64,
    author: u64,
    channel: u64,
    message: u64,
    token: (u64, u64),
    policy: Policy,
    replace: bool,
}

fn dispatch_observation(app: &Arc<BotState>, ctx: &Context, dispatch: ObservationDispatch) {
    let ObservationDispatch {
        outcome,
        guild,
        author,
        channel,
        message,
        token,
        policy,
        replace,
    } = dispatch;
    let detector = &app.image_spam;
    if matches!(outcome, AdmitOutcome::Admitted | AdmitOutcome::Matched(_))
        && let Ok(permit) = Arc::clone(&detector.metadata_slots).try_acquire_owned()
        && let Some(found) = detector.claim_metadata_match(
            guild,
            author,
            (channel, message),
            token,
            &policy,
            detector.now(),
        )
    {
        let app = Arc::clone(app);
        let hold = app.activation.hold_rule();
        let ctx = ctx.clone();
        tokio::spawn(async move {
            let _hold = hold;
            let _permit = permit;
            report_metadata_match(&app, &ctx, guild, author, channel, policy, found).await;
        });
        return;
    }
    if let Some(job) = apply_admit_outcome(detector, outcome, guild, channel, message, replace) {
        spawn_image_job(app, ctx, detector, job, policy, channel);
    }
}

async fn report_metadata_match(
    app: &Arc<BotState>,
    ctx: &Context,
    guild: u64,
    author: u64,
    channel: u64,
    policy: Policy,
    found: MetadataMatch,
) {
    use crate::spam_actions::{Kind, Match, MatchPolicy, ReportDisposition};
    let token = found.reservation.token;
    let current = if app.poll_config_version().await.is_ok() {
        app.configs.get(&app.db, guild).await.ok()
    } else {
        None
    };
    let disposition = match current {
        Some(cfg) if (cfg.version, cfg.durable_version) == token => crate::spam_actions::report(
            app,
            ctx,
            Match {
                kind: Kind::Image,
                guild,
                author,
                channel,
                policy: MatchPolicy::ImageMetadata {
                    policy,
                    serials: found.serials,
                },
                token,
                messages: found.messages,
                excerpts: found.excerpts,
                proving_hashes: Vec::new(),
                attachments: Vec::new(),
                reason:
                    "Matching image attachment metadata in two channels before hash verification"
                        .into(),
            },
        )
        .await,
        Some(_) => ReportDisposition::Consumed,
        None => ReportDisposition::Retryable,
    };
    finish_verified_report_window(
        &app.image_spam,
        guild,
        author,
        found.reservation,
        disposition,
        app.image_spam.now(),
    );
}

/// Called before the generic automod bot-author exemption. Unknown membership and
/// webhooks are skipped; no privileged role/bot exemption is inferred.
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
    let Some(rule) = cfg
        .rules
        .get("attachment_flood")
        .filter(|rule| rule.enabled)
    else {
        return;
    };
    let mut images = msg
        .attachments
        .iter()
        .filter(|a| {
            is_image_attachment(
                a.width.is_some(),
                a.height.is_some(),
                a.content_type.as_deref(),
                &a.filename,
            )
        })
        .peekable();
    if images.peek().is_none() {
        return;
    }
    let Some(policy) = policy_for_config(cfg, rule) else {
        return;
    };
    let Some(member) = &msg.member else { return };
    let roles: Vec<_> = member.roles.iter().map(|r| r.get()).collect();
    use crate::commands::ModeratorStatus;
    let status = crate::commands::cached_moderator_status(
        app,
        &ctx.cache,
        guild,
        msg.author.id.get(),
        &roles,
    );
    if !eligible(
        rule,
        msg.author.id.get(),
        msg.channel_id.get(),
        &roles,
        status == ModeratorStatus::Moderator,
    ) {
        return;
    }
    // A replay cannot acquire a new window. Use the Discord create time, clamped
    // to this callback's monotonic reception time; old/future timestamps are skipped.
    // Age is measured at handler entry so async config load cannot shrink coverage.
    let age_ms = received_at.timestamp_millis() - msg.timestamp.timestamp_millis();
    if age_ms < 0 || age_ms as u64 >= policy.window_secs * 1000 || msg.edited_timestamp.is_some() {
        return;
    }
    let Some(at) = received.checked_sub(Duration::from_millis(age_ms as u64)) else {
        return;
    };
    let images: Vec<_> = images.collect();
    let detector = &app.image_spam;
    if images.len() > detector.limits.max_files_per_post {
        detector.capacity_drop();
        return;
    }
    let mut files = vec![];
    let mut metadata = vec![];
    for a in images {
        let Ok(file) = Attachment::new(
            msg.channel_id.get(),
            a.id.get(),
            a.size as u64,
            &a.url,
            detector.limits.max_file_bytes,
        ) else {
            detector.capacity_drop();
            return;
        };
        if !files.iter().any(|f: &Attachment| f.id == file.id) {
            files.push(file);
            metadata.extend(ImageMetadata::from_attachment(a));
        }
    }
    if files.len() < minimum_files(&policy)
        && (metadata.is_empty() || age_ms as u64 >= FAST_MATCH_WINDOW_SECS * 1000)
    {
        return;
    }
    metadata.sort_unstable();
    let token = (cfg.version, cfg.durable_version);
    let outcome = detector.admit(
        AdmitSubject {
            guild: guild.get(),
            author: msg.author.id.get(),
        },
        Post {
            id: msg.id.get(),
            channel: msg.channel_id.get(),
            serial: 0,
            at,
            metadata,
            files,
            hashes: None,
            valid: true,
            own_delete: Weak::new(),
            cost: 0,
            revision,
            edited_ms: msg.timestamp.timestamp_millis(),
        },
        token,
        &policy,
        received,
        false,
    );
    dispatch_observation(
        app,
        ctx,
        ObservationDispatch {
            outcome,
            guild: guild.get(),
            author: msg.author.id.get(),
            channel: msg.channel_id.get(),
            message: msg.id.get(),
            token,
            policy,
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
    let Some(attachments) = event.attachments.as_ref() else {
        return;
    };
    let channel = event.channel_id.get();
    let message = event.id.get();
    let guild_id = guild.get();
    let Some(rule) = cfg.rules.get("attachment_flood") else {
        app.image_spam.invalidate(guild_id, channel, message);
        return;
    };
    let Some(policy) = policy_for_config(cfg, rule) else {
        app.image_spam.invalidate(guild_id, channel, message);
        return;
    };
    let Some(author) = update.author else { return };
    if author == ctx.cache.current_user().id.get() {
        return;
    }
    let roles = event
        .member
        .as_ref()
        .and_then(|m| m.as_ref())
        .map(|m| m.roles.iter().map(|r| r.get()).collect::<Vec<_>>());
    use crate::commands::ModeratorStatus;
    let status = roles.as_deref().map_or(ModeratorStatus::Unknown, |roles| {
        crate::commands::cached_moderator_status(app, &ctx.cache, guild, author, roles)
    });
    if !may_admit(
        rule,
        author,
        channel,
        roles.as_deref(),
        status == ModeratorStatus::Moderator,
    ) {
        app.image_spam.invalidate(guild_id, channel, message);
        return;
    }
    let images: Vec<_> = attachments
        .iter()
        .filter(|a| {
            is_image_attachment(
                a.width.is_some(),
                a.height.is_some(),
                a.content_type.as_deref(),
                &a.filename,
            )
        })
        .collect();
    if images.is_empty() {
        app.image_spam.invalidate(guild_id, channel, message);
        return;
    }
    let detector = &app.image_spam;
    if images.len() > detector.limits.max_files_per_post {
        detector.invalidate(guild_id, channel, message);
        detector.capacity_drop();
        return;
    }
    let mut files = vec![];
    let mut metadata = vec![];
    for a in images {
        let Ok(file) = Attachment::new(
            event.channel_id.get(),
            a.id.get(),
            a.size as u64,
            &a.url,
            detector.limits.max_file_bytes,
        ) else {
            detector.invalidate(guild_id, channel, message);
            detector.capacity_drop();
            return;
        };
        if !files.iter().any(|f: &Attachment| f.id == file.id) {
            files.push(file);
            metadata.extend(ImageMetadata::from_attachment(a));
        }
    }
    let edited_ms = event
        .edited_timestamp
        .map(|t| t.timestamp_millis())
        .unwrap_or_else(|| update.received_at.timestamp_millis());
    let age_ms = update
        .received_at
        .timestamp_millis()
        .saturating_sub(edited_ms);
    if age_ms < 0 || age_ms as u64 >= policy.window_secs * 1000 {
        detector.invalidate(guild_id, channel, message);
        return;
    }
    let Some(at) = update
        .received
        .checked_sub(Duration::from_millis(age_ms as u64))
    else {
        detector.invalidate(guild_id, channel, message);
        return;
    };
    if files.len() < minimum_files(&policy)
        && (metadata.is_empty() || age_ms as u64 >= FAST_MATCH_WINDOW_SECS * 1000)
    {
        detector.invalidate(guild_id, channel, message);
        return;
    }
    metadata.sort_unstable();
    let token = (cfg.version, cfg.durable_version);
    let outcome = detector.admit(
        AdmitSubject {
            guild: guild.get(),
            author,
        },
        Post {
            id: event.id.get(),
            channel: event.channel_id.get(),
            serial: 0,
            at,
            metadata,
            files,
            hashes: None,
            valid: true,
            own_delete: Weak::new(),
            cost: 0,
            revision,
            edited_ms,
        },
        token,
        &policy,
        update.received,
        true,
    );
    dispatch_observation(
        app,
        ctx,
        ObservationDispatch {
            outcome,
            guild: guild_id,
            author,
            channel,
            message,
            token,
            policy,
            replace: true,
        },
    );
}

fn analysis_gate_from_download(
    error: DownloadError,
    timeout_secs: u64,
    started: Instant,
) -> AnalysisGate {
    match error {
        DownloadError::Transport => AnalysisGate::Transport,
        DownloadError::BodyRead => AnalysisGate::BodyRead,
        DownloadError::HttpStatus(status) => AnalysisGate::HttpStatus { status },
        DownloadError::ContentEncoding => AnalysisGate::ContentEncoding,
        DownloadError::SizeMismatch {
            declared, received, ..
        } => AnalysisGate::SizeMismatch { declared, received },
        DownloadError::ByteAllowance { .. } => {
            unreachable!("byte admission returns its captured process-budget gate");
        }
        DownloadError::Capture => {
            unreachable!("in-memory exact-image hashing does not write a capture file");
        }
        DownloadError::Timeout => AnalysisGate::Timeout {
            timeout_secs,
            elapsed_ms: started.elapsed().as_millis().min(u64::MAX as u128) as u64,
        },
    }
}

fn warn_incomplete_analysis(gate: &AnalysisGate, guild: u64, author: u64) {
    let gate_name = gate.gate_field();
    let scope = gate.scope();
    let sentence = gate.sentence();
    match gate {
        AnalysisGate::ProcessBudget {
            requests,
            request_limit,
            bytes,
            byte_limit,
        } => tracing::warn!(
            gate = gate_name,
            scope,
            guild_id = guild,
            author_id = author,
            requests,
            request_limit,
            bytes,
            byte_limit,
            sentence
        ),
        AnalysisGate::GuildBudget {
            requests,
            request_limit,
        } => tracing::warn!(
            gate = gate_name,
            scope,
            guild_id = guild,
            author_id = author,
            requests,
            request_limit,
            sentence
        ),
        AnalysisGate::AuthorBudget {
            requests,
            request_limit,
        } => tracing::warn!(
            gate = gate_name,
            scope,
            guild_id = guild,
            author_id = author,
            requests,
            request_limit,
            sentence
        ),
        AnalysisGate::HttpStatus { status } => tracing::warn!(
            gate = gate_name,
            scope,
            guild_id = guild,
            author_id = author,
            status,
            sentence
        ),
        AnalysisGate::ComparisonSteps { steps } => tracing::warn!(
            gate = gate_name,
            scope,
            guild_id = guild,
            author_id = author,
            comparison_steps = steps,
            sentence
        ),
        AnalysisGate::Timeout {
            timeout_secs,
            elapsed_ms,
        } => tracing::warn!(
            gate = gate_name,
            scope,
            guild_id = guild,
            author_id = author,
            timeout_secs,
            elapsed_ms,
            sentence
        ),
        AnalysisGate::SizeMismatch { declared, received } => tracing::warn!(
            gate = gate_name,
            scope,
            guild_id = guild,
            author_id = author,
            declared_size = declared,
            received_size = received,
            sentence
        ),
        AnalysisGate::ContentEncoding | AnalysisGate::Transport | AnalysisGate::BodyRead => {
            tracing::warn!(
                gate = gate_name,
                scope,
                guild_id = guild,
                author_id = author,
                sentence
            );
        }
    }
}

enum RetryAdmit {
    Ready,
    Miss(AnalysisGate),
    Stale,
}

enum ExactCheckFailure {
    Download(DownloadError),
    Gate(AnalysisGate),
}

#[derive(Clone, Copy)]
struct DownloadAccount {
    guild: u64,
    author: u64,
    token: (u64, u64),
}

impl Detector {
    fn process_budget_gate_locked(budget: &Budget, limits: &Limits) -> AnalysisGate {
        AnalysisGate::ProcessBudget {
            requests: budget.requests,
            request_limit: limits.requests_per_minute,
            bytes: budget.bytes,
            byte_limit: limits.bytes_per_minute,
        }
    }

    /// Admit one extra GET in the current budget window. Request capacity is
    /// charged only when the byte budget can cover a non-empty body.
    fn admit_exact_retry(&self, account: DownloadAccount) -> RetryAdmit {
        let mut state = self.state.lock();
        let now = self.now();
        if !state.budget.fits(
            now,
            1,
            0,
            self.limits.requests_per_minute,
            self.limits.bytes_per_minute,
        ) {
            return RetryAdmit::Miss(Self::process_budget_gate_locked(
                &state.budget,
                &self.limits,
            ));
        }
        let spare = self
            .limits
            .bytes_per_minute
            .saturating_sub(state.budget.bytes);
        let Some(guild) = state.guilds.get_mut(&account.guild) else {
            return RetryAdmit::Stale;
        };
        if !guild
            .budget
            .fits(now, 1, 0, self.limits.requests_per_guild_minute, u64::MAX)
        {
            return RetryAdmit::Miss(AnalysisGate::GuildBudget {
                requests: guild.budget.requests,
                request_limit: self.limits.requests_per_guild_minute,
            });
        }
        let Some(author) = guild.authors.get_mut(&account.author) else {
            return RetryAdmit::Stale;
        };
        if author.token != account.token {
            return RetryAdmit::Stale;
        }
        if !author
            .budget
            .fits(now, 1, 0, self.limits.requests_per_author_minute, u64::MAX)
        {
            return RetryAdmit::Miss(AnalysisGate::AuthorBudget {
                requests: author.budget.requests,
                request_limit: self.limits.requests_per_author_minute,
            });
        }
        if spare == 0 || self.limits.max_file_bytes == 0 {
            return RetryAdmit::Miss(Self::process_budget_gate_locked(
                &state.budget,
                &self.limits,
            ));
        }
        author.budget.charge(1, 0);
        guild.budget.charge(1, 0);
        state.budget.charge(1, 0);
        RetryAdmit::Ready
    }

    fn charge_downloaded_bytes(
        &self,
        bytes: u64,
        account: DownloadAccount,
    ) -> Result<(), AnalysisGate> {
        if bytes == 0 {
            return Ok(());
        }
        let mut state = self.state.lock();
        let now = self.now();
        if !state.budget.fits(
            now,
            0,
            bytes,
            self.limits.requests_per_minute,
            self.limits.bytes_per_minute,
        ) {
            return Err(Self::process_budget_gate_locked(
                &state.budget,
                &self.limits,
            ));
        }
        state.budget.charge(0, bytes);
        if let Some(guild) = state.guilds.get_mut(&account.guild) {
            if guild.budget.fits(
                now,
                0,
                bytes,
                self.limits.requests_per_guild_minute,
                u64::MAX,
            ) {
                guild.budget.charge(0, bytes);
            }
            if let Some(author) = guild.authors.get_mut(&account.author)
                && author.token == account.token
                && author.budget.fits(
                    now,
                    0,
                    bytes,
                    self.limits.requests_per_author_minute,
                    u64::MAX,
                )
            {
                author.budget.charge(0, bytes);
            }
        }
        Ok(())
    }
}

/// Declared bytes were charged when the job was reserved. Charge each chunk's
/// excess in the current window under the process budget lock before hashing.
/// Consumed capacity therefore survives stream failure, timeout and cancellation.
fn admit_stream_bytes<'a>(
    detector: &'a Detector,
    account: DownloadAccount,
    mut prepaid: u64,
    denied: &'a mut Option<AnalysisGate>,
) -> impl FnMut(u64) -> bool + 'a {
    move |bytes| {
        let covered = bytes.min(prepaid);
        if let Err(gate) = detector.charge_downloaded_bytes(bytes - covered, account) {
            // Keep the denial-time totals even if another job renews or charges
            // the process window before this attempt's error is reported.
            *denied = Some(gate);
            return false;
        }
        prepaid -= covered;
        true
    }
}

/// Hash one exact-check attachment. A body that ends short of the declared size
/// is fetched once more when process, guild, and author request budgets and the
/// process byte budget admit that GET. Oversized bodies and every other download
/// error are not retried. The hash is streamed; image bytes are not retained.
async fn hash_for_exact_check(
    detector: &Detector,
    account: DownloadAccount,
    file: &Attachment,
    timeout: Duration,
) -> Result<Hash, ExactCheckFailure> {
    let max_file_bytes = detector.limits.max_file_bytes;
    let mut denied = None;
    match detector
        .hasher()
        .hash(
            file,
            timeout,
            max_file_bytes,
            admit_stream_bytes(detector, account, file.size, &mut denied),
        )
        .await
    {
        Ok((hash, _)) => Ok(hash),
        Err(error) if error.is_retryable_size_mismatch() => {
            retry_exact_check(detector, account, file, timeout, error).await
        }
        Err(error) => {
            Err(denied.map_or(ExactCheckFailure::Download(error), ExactCheckFailure::Gate))
        }
    }
}

async fn retry_exact_check(
    detector: &Detector,
    account: DownloadAccount,
    file: &Attachment,
    timeout: Duration,
    truncated: DownloadError,
) -> Result<Hash, ExactCheckFailure> {
    let max_file_bytes = detector.limits.max_file_bytes;
    match detector.admit_exact_retry(account) {
        RetryAdmit::Ready => {}
        RetryAdmit::Miss(gate) => return Err(ExactCheckFailure::Gate(gate)),
        RetryAdmit::Stale => return Err(ExactCheckFailure::Download(truncated)),
    }
    let mut denied = None;
    detector
        .hasher()
        .hash(
            file,
            timeout,
            max_file_bytes,
            admit_stream_bytes(detector, account, 0, &mut denied),
        )
        .await
        .map(|(hash, _)| hash)
        .map_err(|error| denied.map_or(ExactCheckFailure::Download(error), ExactCheckFailure::Gate))
}

async fn run_job(
    app: &Arc<BotState>,
    ctx: &Context,
    mut job: Job,
    policy: Policy,
    channel: u64,
    permit: tokio::sync::OwnedSemaphorePermit,
) {
    let detector = &app.image_spam;
    let (guild, author, token) = (job.guild, job.author, job.token);
    let started = Instant::now();
    let timeout_secs = detector.limits.timeout_secs;
    let job_timeout = Duration::from_secs(timeout_secs);
    let mut job_gate = AnalysisGate::Transport;
    let mut failed = false;
    match detector.reserve(&mut job, &policy, detector.now()) {
        ReserveOutcome::Ok => {}
        ReserveOutcome::Stale => return,
        ReserveOutcome::Miss(gate) => {
            failed = true;
            job_gate = gate;
        }
    }
    if !failed {
        // One whole job deadline, not a fresh unbounded deadline per attachment.
        let outcome = tokio::time::timeout(job_timeout, async {
            let account = DownloadAccount {
                guild: job.guild,
                author: job.author,
                token: job.token,
            };
            for post in &mut job.posts {
                if post.hashes.is_some() {
                    continue;
                }
                let mut unique = BTreeSet::new();
                for file in &post.files {
                    match hash_for_exact_check(detector, account, file, job_timeout).await {
                        Ok(hash) => {
                            unique.insert(hash);
                        }
                        Err(ExactCheckFailure::Download(error)) => {
                            job_gate = analysis_gate_from_download(error, timeout_secs, started);
                            return Err(());
                        }
                        Err(ExactCheckFailure::Gate(gate)) => {
                            job_gate = gate;
                            return Err(());
                        }
                    };
                }
                post.hashes = Some(unique.into_iter().collect());
            }
            Ok(())
        })
        .await;
        failed = match outcome {
            Ok(Ok(())) => false,
            Ok(Err(())) => true,
            Err(_) => {
                job_gate = AnalysisGate::Timeout {
                    timeout_secs,
                    elapsed_ms: started.elapsed().as_millis().min(u64::MAX as u128) as u64,
                };
                true
            }
        };
    }
    // Reconcile configuration before report/enforce. Hashing above is already bounded;
    // delete/ban below rely on per-operation Discord timeouts in spam_actions.
    if app.poll_config_version().await.is_err() {
        if failed {
            warn_incomplete_analysis(&job_gate, guild, author);
        }
        return;
    }
    let Ok(current) = app.configs.get(&app.db, guild).await else {
        if failed {
            warn_incomplete_analysis(&job_gate, guild, author);
        }
        return;
    };
    if (current.version, current.durable_version) != token {
        if failed {
            warn_incomplete_analysis(&job_gate, guild, author);
        }
        return;
    }
    let Some(rule) = current.rules.get("attachment_flood") else {
        if failed {
            warn_incomplete_analysis(&job_gate, guild, author);
        }
        return;
    };
    let Some(current_policy) = policy_for_config(&current, rule) else {
        if failed {
            warn_incomplete_analysis(&job_gate, guild, author);
        }
        return;
    };
    let excerpts: Vec<_> = job
        .posts
        .iter()
        .map(|p| {
            (
                p.channel,
                p.id,
                p.edited_ms,
                p.hashes.as_deref().map(format_hashes).unwrap_or_default(),
            )
        })
        .collect();
    let completed_at = detector.now();
    let outcome = detector.complete(job, &policy, failed, job_gate.clone(), completed_at);
    let report = match outcome {
        CompleteOutcome::Dropped => {
            if failed {
                warn_incomplete_analysis(&job_gate, guild, author);
            }
            return;
        }
        CompleteOutcome::NoMatch => return,
        CompleteOutcome::Suppressed(gate) => {
            warn_incomplete_analysis(&gate, guild, author);
            return;
        }
        CompleteOutcome::Report(report) => report,
    };
    let report_window = ReportWindow {
        token,
        until: completed_at + Duration::from_secs(policy.window_secs),
    };
    // The detector slot bounds hash/download and match verification only.
    // Discord logging and enforcement have their own concurrency/deadline controls.
    drop(permit);
    match report {
        Report::Unverified(gate) => {
            warn_incomplete_analysis(&gate, guild, author);
            let vars = report_vars(Report::Unverified(gate), author, channel, &policy);
            // Reserve the window before delivery so overlapping jobs do not each
            // send. Give it back when this notice is not actually sent.
            let delivery = crate::logging::emit_to_if_after_rate_limit(
                app,
                ctx.http.as_ref(),
                GuildId::new(guild),
                "automod",
                vars,
                || detector.incomplete_notice_current(guild, author, report_window),
            )
            .await;
            if delivery != crate::logging::Delivery::Sent {
                detector.release_incomplete_notice(guild, author, report_window, detector.now());
            }
        }
        Report::Verified(image_match) => {
            let messages = &image_match.messages;
            let excerpts = excerpts
                .into_iter()
                .filter(|(c, m, _, _)| messages.iter().any(|found| found == &(*c, *m)))
                .map(|(channel_id, message_id, occurred_at_ms, text)| {
                    jmodguard::db::guild_data::TextEvidence {
                        channel_id: channel_id as i64,
                        message_id: message_id as i64,
                        author_id: author as i64,
                        occurred_at_ms: occurred_at_ms.max(1),
                        text,
                    }
                })
                .collect();
            let disposition = crate::spam_actions::report(
                app,
                ctx,
                verified_spam_match(
                    DownloadAccount {
                        guild,
                        author,
                        token,
                    },
                    channel,
                    current_policy,
                    match_reason(&image_match, &policy),
                    image_match,
                    excerpts,
                ),
            )
            .await;
            finish_verified_report_window(
                detector,
                guild,
                author,
                report_window,
                disposition,
                detector.now(),
            );
        }
    }
}
fn verified_spam_match(
    account: DownloadAccount,
    channel: u64,
    policy: Policy,
    reason: String,
    image_match: ImageMatch,
    excerpts: Vec<jmodguard::db::guild_data::TextEvidence>,
) -> crate::spam_actions::Match {
    crate::spam_actions::Match {
        kind: crate::spam_actions::Kind::Image,
        guild: account.guild,
        author: account.author,
        channel,
        policy: crate::spam_actions::MatchPolicy::Image(policy),
        token: account.token,
        messages: image_match.messages,
        excerpts,
        proving_hashes: image_match.proving,
        attachments: Vec::new(), // Exact-image evidence is hash-only.
        reason,
    }
}

fn format_hashes(hashes: &[Hash]) -> String {
    hashes
        .iter()
        .map(|h| h.iter().map(|b| format!("{b:02x}")).collect::<String>())
        .collect::<Vec<_>>()
        .join(",")
}
fn match_reason(found: &ImageMatch, policy: &Policy) -> String {
    if found.known_bad {
        "Verified image bytes match an operator-managed known-bad SHA-256 digest".into()
    } else {
        verified_reason(policy)
    }
}

pub(crate) fn policy_for_config(
    cfg: &CachedGuildConfig,
    rule: &crate::types::RuleDef,
) -> Option<Policy> {
    if !rule.enabled {
        return None;
    }
    let mut policy = Policy::parse(rule).ok()?;
    policy.known_bad_hashes.clone_from(&cfg.known_bad_hashes);
    Some(policy)
}

fn hash_candidate(post: &Post, policy: &Policy, now: Instant) -> bool {
    live(post, policy, now) && post.files.len() >= minimum_files(policy)
}

fn minimum_files(policy: &Policy) -> usize {
    if policy.managed_hashes().is_some() {
        1
    } else {
        policy.min_attachments
    }
}

fn verified_reason(policy: &Policy) -> String {
    format!(
        "Verified identical image bytes: at least {} common distinct images across {} channels in {}",
        policy.min_attachments,
        policy.min_channels,
        crate::templates::format_duration(policy.window_secs)
    )
}
/// Safe automod evidence: message locations and proving hashes. Never image bytes or URLs.
pub(crate) fn image_notice_evidence(messages: &[(u64, u64)], proving: &[Hash]) -> String {
    let locations = messages
        .iter()
        .map(|(channel, message)| format!("channel {channel}, message {message}"))
        .collect::<Vec<_>>()
        .join("; ");
    let mut hashes = proving.to_vec();
    hashes.sort_unstable();
    hashes.dedup();
    let hashes = format_hashes(&hashes);
    if hashes.is_empty() {
        locations
    } else if locations.is_empty() {
        format!("sha256 {hashes}")
    } else {
        format!("sha256 {hashes}; {locations}")
    }
}
fn report_vars(
    report: Report,
    author: u64,
    channel: u64,
    policy: &Policy,
) -> BTreeMap<String, String> {
    let (rule, action, reason, content) = match report {
        Report::Verified(image_match) => (
            "Exact image spam test".to_string(),
            "log only; no punishment".to_string(),
            match_reason(&image_match, policy),
            image_notice_evidence(&image_match.messages, &image_match.proving),
        ),
        Report::Unverified(gate) => (
            "Exact image check incomplete".to_string(),
            "no action; check did not finish".to_string(),
            "No spam match was established and no spam action was taken.".to_string(),
            gate.sentence(),
        ),
    };
    BTreeMap::from([
        ("rule".into(), rule),
        ("mention".into(), format!("<@{author}>")),
        ("user_id".into(), author.to_string()),
        ("source_channel_id".into(), channel.to_string()),
        ("channel".into(), format!("<#{}>", channel)),
        ("action".into(), action),
        ("reason".into(), reason),
        ("content".into(), content),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logging::persistence_log_tests::CapturedLog;
    use crate::spam_detector::TEST_SUBJECT;
    use std::sync::OnceLock;

    fn fixture_epoch() -> Instant {
        // Instant is opaque. Every fixture timestamp is an explicit offset from this origin.
        static EPOCH: OnceLock<Instant> = OnceLock::new();
        *EPOCH.get_or_init(Instant::now)
    }

    fn fixture_detector(limits: Limits) -> Detector {
        Detector::new_at(limits, fixture_epoch()).unwrap()
    }

    struct TempDb(std::path::PathBuf);

    impl TempDb {
        fn from_core(core: &crate::logging::CoreTemplate, prefix: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("{prefix}_{:032x}.db", rand::random::<u128>()));
            core.copy_to(&path);
            Self(path)
        }

        fn copy_to(&self, path: &std::path::Path) {
            std::fs::copy(&self.0, path).unwrap();
            let wal = format!("{}-wal", self.0.display());
            if std::path::Path::new(&wal).exists() {
                std::fs::copy(wal, format!("{}-wal", path.display())).unwrap();
            }
        }

        fn open(&self) -> crate::db::Db {
            crate::db::Db::open(&self.0, 2).unwrap()
        }
    }

    struct RunJobTemplate {
        template: TempDb,
    }

    impl RunJobTemplate {
        async fn new() -> Self {
            let core = crate::logging::CoreTemplate::new();
            let template = TempDb::from_core(&core, "image_run_job_tpl");
            {
                let db = template.open();
                crate::db::enroll_guild(&db, 1, 1).await.unwrap().unwrap();
                let mut rule = crate::defaults::default_rules().remove(1);
                rule.enabled = true;
                rule.dry_run = true;
                rule.params["mode"] = "exact_image_test".into();
                crate::db::upsert_rule(&db, 1, "attachment_flood", &rule)
                    .await
                    .unwrap();
                crate::db::upsert_log_channel(&db, 1, "automod", 999)
                    .await
                    .unwrap();
            }
            Self { template }
        }

        async fn open_app(&self, limits: Limits) -> (TestApp, Policy, (u64, u64)) {
            let path = std::env::temp_dir()
                .join(format!("image_run_job_{:032x}.db", rand::random::<u128>()));
            self.template.copy_to(&path);
            let temp = TempDb(path);
            let process = jmodguard::config::BotProcessConfig {
                image_spam: limits,
                ..Default::default()
            };
            let app = BotState::new(process, temp.open()).unwrap();
            app.poll_config_version().await.unwrap();
            let cfg = app.configs.get(&app.db, 1).await.unwrap();
            let policy =
                policy_for_config(&cfg, cfg.rules.get("attachment_flood").unwrap()).unwrap();
            let token = (cfg.version, cfg.durable_version);
            (TestApp { app, _db: temp }, policy, token)
        }
    }

    impl Drop for TempDb {
        fn drop(&mut self) {
            jmodguard::tenant::remove_sidecars(&self.0);
            for suffix in ["", "-wal", "-shm"] {
                let _ = std::fs::remove_file(format!("{}{suffix}", self.0.display()));
            }
        }
    }

    struct TestApp {
        app: Arc<BotState>,
        _db: TempDb,
    }

    impl std::ops::Deref for TestApp {
        type Target = Arc<BotState>;
        fn deref(&self) -> &Self::Target {
            &self.app
        }
    }

    fn policy() -> Policy {
        Policy {
            mode: "exact_image_test".into(),
            window_secs: 60,
            min_channels: 3,
            min_attachments: 2,
            enforce: false,
            known_bad_hashes: Default::default(),
        }
    }

    fn transport_gate() -> AnalysisGate {
        AnalysisGate::Transport
    }

    fn make_attachment(channel: u64, id: u64, size: u64) -> Attachment {
        Attachment::new(
            channel,
            id,
            size,
            &format!("https://cdn.discordapp.com/attachments/{channel}/{id}/a.png"),
            10,
        )
        .unwrap()
    }

    fn mutate_author_bucket(d: &Detector, author: u64, f: impl FnOnce(&mut Bucket)) {
        f(d.state
            .lock()
            .guilds
            .get_mut(&1)
            .unwrap()
            .authors
            .get_mut(&author)
            .unwrap());
    }

    fn clear_stored_hashes_for(d: &Detector, author: u64) {
        let mut s = d.state.lock();
        if let Some(bucket) = s
            .guilds
            .get_mut(&1)
            .and_then(|g| g.authors.get_mut(&author))
        {
            clear_hashes(&mut bucket.posts);
        }
    }

    fn clear_stored_hashes(d: &Detector) {
        clear_stored_hashes_for(d, 2);
    }

    fn complete_report(
        d: &Detector,
        job: Job,
        policy: &Policy,
        failed: bool,
        now: Instant,
    ) -> Option<Report> {
        match d.complete(job, policy, failed, transport_gate(), now) {
            CompleteOutcome::Report(report) => Some(report),
            _ => None,
        }
    }

    fn post(id: u64, channel: u64, at: Instant, values: &[u8]) -> Post {
        let hashes: BTreeSet<Hash> = values.iter().map(|v| [*v; 32]).collect();
        Post {
            id,
            channel,
            serial: 0,
            at,
            valid: true,
            own_delete: Weak::new(),
            cost: 0,
            revision: 0,
            metadata: Vec::new(),
            files: (0..values.len())
                .map(|i| make_attachment(channel, i as u64 + 1, 3))
                .collect(),
            hashes: Some(hashes.into_iter().collect()),
            edited_ms: 0,
        }
    }

    fn admit_post(
        d: &Detector,
        subject: AdmitSubject,
        mut post: Post,
        token: (u64, u64),
        policy: &Policy,
        at: Instant,
        edited: bool,
    ) -> AdmitOutcome {
        post.revision = d.revision();
        d.admit(subject, post, token, policy, at, edited)
    }

    fn admit(d: &Detector, id: u64, channel: u64, at: Instant) -> Option<Job> {
        admit_channel_with_token(d, id, channel, at, (0, 0), &policy())
    }

    fn clear_hashes(posts: &mut [Post]) {
        for post in posts {
            post.hashes = None;
        }
    }

    fn evidence(messages: &[(u64, u64)], author: u64, values: &[u8]) -> Vec<TextEvidence> {
        let hashes: BTreeSet<Hash> = values.iter().map(|value| [*value; 32]).collect();
        let text = format_hashes(&hashes.into_iter().collect::<Vec<_>>());
        messages
            .iter()
            .map(|(channel, message)| TextEvidence {
                channel_id: *channel as i64,
                message_id: *message as i64,
                author_id: author as i64,
                occurred_at_ms: 1,
                text: text.clone(),
            })
            .collect()
    }

    fn automod_template() -> &'static str {
        crate::defaults::default_templates()
            .into_iter()
            .find(|(event, _)| *event == "automod")
            .map(|(_, template)| template)
            .expect("automod template")
    }

    fn automod_notice(vars: &BTreeMap<String, String>) -> String {
        crate::templates::render(automod_template(), vars)
    }

    fn assert_verified_automod(vars: &BTreeMap<String, String>, expected_hashes: &[&str]) {
        let notice = automod_notice(vars);
        assert!(
            notice.contains("Verified identical image bytes"),
            "{notice}"
        );
        assert!(!notice.contains("Exact image check incomplete"), "{notice}");
        assert!(!notice.contains("http://"), "{notice}");
        assert!(!notice.contains("cdn.discordapp.com"), "{notice}");
        for hash in expected_hashes {
            assert!(notice.contains(hash), "missing {hash}: {notice}");
        }
    }

    #[test]
    fn exact_common_set_allows_extras_order_and_rejects_overlap_chain() {
        let now = fixture_epoch();
        // `post` sorts hashes: the shared pair is not the first two in every post.
        let a = post(1, 1, now, &[2, 3]);
        let b = post(2, 2, now, &[3, 2, 1]);
        let c = post(3, 3, now, &[2, 3]);
        assert_eq!(
            common_images(&[&a, &b, &c], &policy(), 100_000)
                .unwrap()
                .unwrap()
                .messages,
            vec![(1, 1), (2, 2), (3, 3)]
        );
        for (channel, values) in [(3, &[3, 1][..]), (3, &[2, 2]), (2, &[2, 3])] {
            let c = post(3, channel, now, values);
            assert_eq!(common_images(&[&a, &b, &c], &policy(), 100_000), Ok(None));
        }
        assert_eq!(common_images(&[&a, &b, &c], &policy(), 1), Err(()));
    }

    #[test]
    fn candidates_are_author_guild_and_channel_scoped_and_metadata_is_not_proof() {
        let now = fixture_epoch();
        let d = fixture_detector(Limits::default());
        assert!(admit(&d, 1, 10, now).is_none());
        assert!(admit(&d, 2, 10, now).is_none());
        for (subject, id, channel) in [
            (
                AdmitSubject {
                    guild: 2,
                    author: 2,
                },
                3,
                11,
            ),
            (
                AdmitSubject {
                    guild: 1,
                    author: 3,
                },
                4,
                12,
            ),
        ] {
            assert!(matches!(
                d.admit(
                    subject,
                    post(id, channel, now, &[1, 2]),
                    (0, 0),
                    &policy(),
                    now,
                    false
                ),
                AdmitOutcome::Admitted
            ));
        }
        assert!(admit(&d, 5, 11, now).is_none());
        let mut j = admit(&d, 6, 12, now).unwrap();
        for (i, p) in j.posts.iter_mut().enumerate() {
            p.hashes = Some(vec![[i as u8; 32], [i as u8 + 10; 32]]);
        }
        assert_eq!(
            d.complete(j, &policy(), false, transport_gate(), now),
            CompleteOutcome::Dropped
        );
    }

    #[derive(Clone, Copy, Debug)]
    enum DispatchChange {
        None,
        PurgeLastHour,
        UnrelatedRuleDuringBan,
        AddHashDuringSweep,
        DryRunPurge,
        EditRule,
        RemoveRule,
        RemoveHash,
        Invalidate,
        Expire,
        OwnDeleteEcho,
        OwnBulkDeleteEcho,
        ExternalDeleteDuringRequest,
        UnknownMessageWithoutEcho,
        OwnEchoAndExternalDelete,
        OwnEchoAndExternalBulkDelete,
        OwnEchoAndRemoveHash,
        LateOwnDeleteEcho,
        OwnEchoAndWhitelistRole,
        OwnEchoAndMemberRemoval,
    }

    impl DispatchChange {
        fn is_purge(self) -> bool {
            matches!(
                self,
                Self::PurgeLastHour | Self::UnrelatedRuleDuringBan | Self::AddHashDuringSweep
            )
        }

        fn echoes_own_delete(self) -> bool {
            matches!(
                self,
                Self::OwnDeleteEcho
                    | Self::OwnBulkDeleteEcho
                    | Self::ExternalDeleteDuringRequest
                    | Self::OwnEchoAndExternalDelete
                    | Self::OwnEchoAndExternalBulkDelete
                    | Self::OwnEchoAndRemoveHash
                    | Self::OwnEchoAndWhitelistRole
                    | Self::OwnEchoAndMemberRemoval
            )
        }

        fn checks_deleted_observations(self) -> bool {
            self.echoes_own_delete() || matches!(self, Self::LateOwnDeleteEcho)
        }
    }

    type DispatchRow = (
        bool,
        DispatchChange,
        &'static str,
        &'static str,
        usize,
        usize,
    );

    async fn delete_context(http: Arc<serenity::http::Http>) -> Context {
        crate::commands::mod_reason_dm::fixture_context_for_dm_order_test(
            http,
            Arc::new(serenity::cache::Cache::new()),
        )
        .await
    }

    async fn job_context() -> Context {
        delete_context(Arc::new(
            serenity::http::HttpBuilder::new("token")
                .ratelimiter_disabled(true)
                .build(),
        ))
        .await
    }

    mod gateway_tests;

    async fn image_dispatch_race_case(
        core: &crate::logging::CoreTemplate,
        (known_bad, change, trigger_method, trigger_path, deletes, bans): DispatchRow,
    ) {
        use crate::spam_actions::{Kind, Match, MatchPolicy, ReportDisposition};
        use serenity::client::EventHandler;
        use serenity::model::id::{ChannelId, MessageId};
        use std::sync::atomic::{AtomicBool, Ordering};

        let _serial = crate::spam_actions::tests::IMAGE_ENFORCEMENT_TEST_LOCK
            .lock()
            .await;

        let temp = TempDb::from_core(core, "image_dispatch");
        let app = BotState::new(Default::default(), temp.open()).unwrap();
        assert!(
            crate::db::claim_active_bot(
                &app.db,
                app.activation.instance(),
                jmodguard::control::now_ms(),
                Arc::new(AtomicBool::new(false)),
            )
            .await
            .unwrap()
        );
        app.activation.mark_lock_held(true);
        app.activation.note_discord_connected();
        assert!(app.activation.allows_rule_trigger());
        let enrollment = crate::db::enroll_guild(&app.db, 1, 1)
            .await
            .unwrap()
            .unwrap();
        app.tenant.activate(enrollment.clone()).await.unwrap();
        let scope = crate::db::ScopeWire {
            global: false,
            guild_id: 1,
            enrollment_id: enrollment.id.clone(),
            joined_at_ns: enrollment.joined_at_ns,
        };

        let purge = change.is_purge();
        let add_hash_during_sweep = matches!(change, DispatchChange::AddHashDuringSweep);
        let mut rule = crate::defaults::default_rules().remove(1);
        rule.enabled = true;
        rule.skip_moderators = false;
        rule.whitelist_roles = vec![7];
        rule.dry_run = matches!(change, DispatchChange::DryRunPurge);
        rule.params["mode"] = "exact_image".into();
        rule.actions = if rule.dry_run {
            serde_json::from_value(serde_json::json!([
                {"action": "log", "purge_last_hour": true}
            ]))
            .unwrap()
        } else {
            serde_json::from_value(serde_json::json!([
                {"action": "delete"},
                {"action": "ban", "purge_last_hour": purge}
            ]))
            .unwrap()
        };
        crate::db::upsert_rule(&app.db, 1, "attachment_flood", &rule)
            .await
            .unwrap();
        if known_bad {
            crate::db::apply_control(
                &app.db,
                None,
                crate::db::ControlOp::AddKnownBadImage {
                    scope: scope.clone(),
                    hash: "01".repeat(32),
                    note: None,
                },
                None,
            )
            .await
            .unwrap();
        }
        crate::db::upsert_log_channel(&app.db, 1, "automod", 999)
            .await
            .unwrap();
        // A separate writer does not update the bot's in-process configuration floor.
        let sweep_writer = add_hash_during_sweep.then(|| temp.open());
        if purge {
            for event in ["automod_delete", "message_delete", "message_bulk_delete"] {
                crate::db::upsert_log_channel(&app.db, 1, event, 998)
                    .await
                    .unwrap();
            }
        }
        app.poll_config_version().await.unwrap();
        let cfg = app.configs.get(&app.db, 1).await.unwrap();
        let policy = policy_for_config(&cfg, cfg.rules.get("attachment_flood").unwrap()).unwrap();
        let mut unrelated_rule = cfg.rules["velocity"].clone();
        unrelated_rule.log_automod = !unrelated_rule.log_automod;
        assert_eq!(
            policy.enforce,
            !matches!(change, DispatchChange::DryRunPurge)
        );

        let token = (cfg.version, cfg.durable_version);
        let now = app.image_spam.freeze_clock();
        let mut matched = None;
        for i in 0..if known_bad { 1 } else { 3 } {
            if let AdmitOutcome::Matched(job) = app.image_spam.admit(
                AdmitSubject {
                    guild: 1,
                    author: 99,
                },
                post(10 + i, 100 + i, now, &[1, 2]),
                token,
                &policy,
                now,
                false,
            ) {
                matched = complete_report(&app.image_spam, job, &policy, false, now);
            }
        }
        let Some(Report::Verified(matched)) = matched else {
            panic!("the real detector must prove the admitted image match");
        };
        assert_eq!(matched.known_bad, known_bad);
        let found = Match {
            kind: Kind::Image,
            guild: 1,
            author: 99,
            channel: 100,
            token,
            excerpts: evidence(&matched.messages, 99, &[1, 2]),
            reason: match_reason(&matched, &policy),
            policy: MatchPolicy::Image(policy.clone()),
            messages: matched.messages,
            proving_hashes: matched.proving,
            attachments: Vec::new(),
        };

        let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let http = Arc::new(
            serenity::http::HttpBuilder::new("token")
                .proxy(format!("http://{addr}"))
                .ratelimiter_disabled(true)
                .build(),
        );
        let ctx = delete_context(Arc::clone(&http)).await;
        if purge {
            let mut message = Message::default();
            message.id = 990.into();
            message.channel_id = 199.into();
            message.guild_id = Some(GuildId::new(1));
            message.author.id = 99.into();
            message.author.bot = true; // Image rules also see Discord bot authors.
            message.timestamp = serenity::model::timestamp::Timestamp::from_millis(
                chrono::Utc::now().timestamp_millis() - 120_000,
            )
            .unwrap();
            let handler = crate::handlers::Handler {
                app: Arc::clone(&app),
            };
            handler.message(ctx.clone(), message.clone()).await;
            if add_hash_during_sweep {
                app.recent_messages
                    .remember(1, 99, 198, 989, message.timestamp.timestamp_millis());
            }
            message.id = 991.into();
            handler.message(ctx.clone(), message).await;
        }

        let lines = Arc::new(Mutex::new(Vec::new()));
        let reports = Arc::new(Mutex::new(Vec::new()));
        let cleanup_reports = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let changed = Arc::new(AtomicBool::new(false));
        struct Server(Arc<AtomicBool>, Option<std::thread::JoinHandle<()>>);
        impl Drop for Server {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Relaxed);
                self.1.take().unwrap().join().unwrap();
            }
        }
        let server = {
            let server_app = Arc::clone(&app);
            let server_changed = Arc::clone(&changed);
            let server_lines = Arc::clone(&lines);
            let server_reports = Arc::clone(&reports);
            let server_cleanup = Arc::clone(&cleanup_reports);
            let server_stop = Arc::clone(&stop);
            let server_ctx = ctx.clone();
            let runtime = tokio::runtime::Handle::current();
            let scope = scope.clone();
            Server(
                stop,
                Some(std::thread::spawn(move || {
                    crate::spam_actions::tests::serve_discord_stub(
                        listener,
                        server_lines,
                        server_stop,
                        move |method, path, body| {
                            if method == "POST" && path.ends_with("/messages") {
                                if purge && path.ends_with("/channels/998/messages") {
                                    server_cleanup.lock().push(
                                        serde_json::from_str::<serde_json::Value>(body).unwrap(),
                                    );
                                }
                                if path.ends_with("/channels/999/messages") {
                                    server_reports.lock().push(
                                        serde_json::from_str::<serde_json::Value>(body).unwrap(),
                                    );
                                }
                            }
                            let status = match change {
                                DispatchChange::ExternalDeleteDuringRequest
                                    if method == "DELETE" =>
                                {
                                    Some(("404 Not Found", ""))
                                }
                                DispatchChange::UnknownMessageWithoutEcho
                                    if method == trigger_method && path.ends_with(trigger_path) =>
                                {
                                    Some((
                                        "404 Not Found",
                                        r#"{"code":10008,"message":"Unknown Message"}"#,
                                    ))
                                }
                                _ => None,
                            };
                            let handler = crate::handlers::Handler {
                                app: Arc::clone(&server_app),
                            };
                            let del_one = |ch: u64, msg: u64| {
                                runtime.block_on(handler.message_delete(
                                    server_ctx.clone(),
                                    ChannelId::new(ch),
                                    MessageId::new(msg),
                                    Some(GuildId::new(1)),
                                ));
                            };
                            let del_bulk = |ch: u64, msgs: Vec<u64>| {
                                runtime.block_on(handler.message_delete_bulk(
                                    server_ctx.clone(),
                                    ChannelId::new(ch),
                                    msgs.into_iter().map(MessageId::new).collect(),
                                    Some(GuildId::new(1)),
                                ));
                            };
                            if method == "DELETE" && change.echoes_own_delete() {
                                let parts: Vec<_> = path.split('/').collect();
                                let message = parts.last().unwrap().parse::<u64>().unwrap();
                                let channel = parts[parts.len() - 3].parse::<u64>().unwrap();
                                if matches!(change, DispatchChange::OwnBulkDeleteEcho) {
                                    del_bulk(channel, vec![message, 80]);
                                } else {
                                    del_one(channel, message);
                                }
                                assert_eq!(
                                    server_app.image_spam.author_of(1, channel, message),
                                    None,
                                    "own echoes must remove the live observation"
                                );
                            }
                            if purge && method == "PUT" && path.ends_with("/bans/99") {
                                del_bulk(199, vec![991]);
                            }
                            if method != trigger_method
                                || !path.ends_with(trigger_path)
                                || server_changed.swap(true, Ordering::SeqCst)
                            {
                                return status;
                            }
                            match change {
                                DispatchChange::None
                                | DispatchChange::PurgeLastHour
                                | DispatchChange::DryRunPurge
                                | DispatchChange::OwnDeleteEcho
                                | DispatchChange::OwnBulkDeleteEcho
                                | DispatchChange::UnknownMessageWithoutEcho
                                | DispatchChange::ExternalDeleteDuringRequest => {}
                                DispatchChange::EditRule => {
                                    rule.whitelist_users.push(99);
                                    runtime
                                        .block_on(crate::db::upsert_rule(
                                            &server_app.db,
                                            1,
                                            "attachment_flood",
                                            &rule,
                                        ))
                                        .unwrap();
                                }
                                DispatchChange::RemoveRule => {
                                    runtime
                                        .block_on(crate::db::delete_rule(
                                            &server_app.db,
                                            1,
                                            "attachment_flood",
                                        ))
                                        .unwrap();
                                }
                                DispatchChange::UnrelatedRuleDuringBan => {
                                    runtime
                                        .block_on(crate::db::upsert_rule(
                                            &server_app.db,
                                            1,
                                            "velocity",
                                            &unrelated_rule,
                                        ))
                                        .unwrap();
                                }
                                DispatchChange::AddHashDuringSweep => {
                                    let saved = runtime
                                        .block_on(crate::db::apply_control(
                                            sweep_writer.as_ref().unwrap(),
                                            None,
                                            crate::db::ControlOp::AddKnownBadImage {
                                                scope: scope.clone(),
                                                hash: "03".repeat(32),
                                                note: None,
                                            },
                                            None,
                                        ))
                                        .unwrap();
                                    assert!(matches!(saved, crate::db::ControlReply::Saved { .. }));
                                }
                                DispatchChange::OwnEchoAndWhitelistRole => {
                                    let event = serde_json::from_value(serde_json::json!({
                                        "guild_id": "1",
                                        "user": {"id": "99", "username": "fixture", "discriminator": "0001", "avatar": null},
                                        "roles": ["7"],
                                        "joined_at": "2026-01-01T00:00:00Z"
                                    }))
                                    .unwrap();
                                    runtime.block_on(handler.guild_member_update(
                                        server_ctx.clone(),
                                        None,
                                        None,
                                        event,
                                    ));
                                }
                                DispatchChange::OwnEchoAndMemberRemoval => {
                                    let user = serde_json::from_value(serde_json::json!({
                                        "id": "99", "username": "fixture", "discriminator": "0001", "avatar": null
                                    }))
                                    .unwrap();
                                    runtime.block_on(handler.guild_member_removal(
                                        server_ctx.clone(),
                                        GuildId::new(1),
                                        user,
                                        None,
                                    ));
                                }
                                DispatchChange::OwnEchoAndExternalDelete => del_one(102, 12),
                                DispatchChange::OwnEchoAndExternalBulkDelete => {
                                    del_bulk(102, vec![12]);
                                }
                                DispatchChange::LateOwnDeleteEcho => {
                                    for i in 0..if known_bad { 1 } else { 3 } {
                                        del_one(100 + i, 10 + i);
                                        assert_eq!(
                                            server_app.image_spam.author_of(1, 100 + i, 10 + i),
                                            None
                                        );
                                    }
                                }
                                DispatchChange::RemoveHash
                                | DispatchChange::OwnEchoAndRemoveHash => {
                                    let reply = runtime
                                        .block_on(crate::db::apply_control(
                                            &server_app.db,
                                            None,
                                            crate::db::ControlOp::RemoveKnownBadImage {
                                                scope: scope.clone(),
                                                hash: "01".repeat(32),
                                            },
                                            None,
                                        ))
                                        .unwrap();
                                    assert!(matches!(reply, crate::db::ControlReply::Saved { .. }));
                                }
                                DispatchChange::Invalidate => {
                                    server_app.image_spam.invalidate(1, 102, 12);
                                }
                                DispatchChange::Expire => {
                                    mutate_author_bucket(&server_app.image_spam, 99, |b| {
                                        b.posts[0].at =
                                            now - Duration::from_secs(policy.window_secs);
                                    });
                                }
                            }
                            status
                        },
                    );
                })),
            )
        };

        let disposition = crate::spam_actions::enforce(
            &app,
            Arc::clone(&http),
            &serenity::cache::Cache::new(),
            found,
            "attachment_flood",
            "Exact image spam",
        )
        .await;
        if purge {
            crate::handlers::Handler {
                app: Arc::clone(&app),
            }
            .message_delete(ctx, 100.into(), 10.into(), Some(GuildId::new(1)))
            .await;
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(11)).await;
            tokio::time::resume();
            crate::logging::flush_cleanup_reports(&app, http.as_ref(), false).await;
            let reports = cleanup_reports.lock();
            assert_eq!(reports.len(), 1, "{reports:?}");
            let report = crate::logging::tests::log_text(&reports[0]);
            assert!(report.contains("**Deleted:** 5"), "{report}");
            assert!(
                report.contains("<#100> 1, <#101> 1, <#102> 1, <#199> 2"),
                "{report}"
            );
            assert!(report.contains("Banned"), "{report}");
        }
        drop(server);

        assert_eq!(disposition, ReportDisposition::Consumed);
        assert_eq!(
            changed.load(Ordering::SeqCst),
            !matches!(change, DispatchChange::DryRunPurge),
            "live enforcement reaches the request boundary; dry-run never dispatches"
        );
        let seen = lines.lock().clone();
        let seconds = if purge { 3600 } else { 0 };
        for ban in seen
            .iter()
            .filter(|line| line.starts_with("PUT ") && line.contains("/bans/"))
        {
            crate::spam_actions::tests::assert_ban_request(ban, 1, 99, seconds);
        }
        assert!(
            !seen
                .iter()
                .any(|line| line.starts_with("GET ") && line.contains("/messages")),
            "no history scan: {seen:?}"
        );
        if matches!(change, DispatchChange::DryRunPurge) {
            assert!(seen.is_empty(), "{seen:?}");
        }
        if matches!(change, DispatchChange::UnknownMessageWithoutEcho) {
            let missing = deletes as u64 - 1;
            assert_eq!(
                app.image_spam.author_of(1, 100 + missing, 10 + missing),
                None
            );
            if !known_bad {
                assert_eq!(app.image_spam.author_of(1, 102, 12), Some(99));
            }
            assert!(seen.iter().all(|line| !line.contains("/bans/")), "{seen:?}");
        }
        if add_hash_during_sweep {
            assert!(
                seen.iter()
                    .all(|line| line != "DELETE /api/v10/channels/198/messages/989"),
                "sweep delete must stop after hash list changes: {seen:?}"
            );
        }
        if purge {
            assert!(
                seen.iter()
                    .any(|line| line == "DELETE /api/v10/channels/199/messages/990"),
                "{seen:?}"
            );
        }
        assert_eq!(
            seen.iter()
                .filter(|line| line.starts_with("DELETE "))
                .count(),
            deletes + usize::from(purge),
            "unexpected message deletes: {seen:?}"
        );
        assert_eq!(
            seen.iter()
                .filter(|line| line.starts_with("PUT ") && line.contains("/bans/"))
                .count(),
            bans,
            "unexpected bans: {seen:?}"
        );
        for i in 0..deletes as u64 {
            assert!(
                seen.iter().any(|line| line
                    == &format!("DELETE /api/v10/channels/{}/messages/{}", 100 + i, 10 + i)),
                "every expected matched message must be deleted: {seen:?}"
            );
            if change.checks_deleted_observations() {
                assert_eq!(
                    app.image_spam.author_of(1, 100 + i, 10 + i),
                    None,
                    "enforcement must not resurrect deleted observations"
                );
            }
        }
        let reports = reports.lock().clone();
        if deletes > 0 {
            assert_eq!(reports.len(), 1, "enforcement must report its outcome");
            let report = crate::logging::tests::log_text(&reports[0]);
            if bans == 0 {
                assert!(report.contains("remaining actions skipped"), "{report}");
                assert!(report.contains("100/10 Succeeded"), "{report}");
            }
        }
        let (store, scope) = app.tenant.live(enrollment).await.unwrap();
        let mut already_gone_cases = 0;
        for id in store
            .case_ids(scope.clone(), None, 20, crate::tenant::case_limits())
            .await
            .unwrap()
        {
            let entry = store
                .case(scope.clone(), id, crate::tenant::case_limits())
                .await
                .unwrap()
                .unwrap();
            if matches!(change, DispatchChange::ExternalDeleteDuringRequest)
                && entry.action == crate::db::guild_data::CaseAction::Delete
            {
                already_gone_cases += 1;
                assert_eq!(
                    entry.outcome,
                    crate::db::guild_data::CaseOutcome::Succeeded,
                    "already-gone deletions retain idempotent case reporting"
                );
            }
            assert_ne!(
                entry.outcome,
                crate::db::guild_data::CaseOutcome::Attempted,
                "a skipped ban must settle its prepared case"
            );
        }
        if matches!(change, DispatchChange::ExternalDeleteDuringRequest) {
            assert_eq!(already_gone_cases, 1, "the 404 must produce a delete case");
        }
    }

    async fn run_dispatch_cases(rows: &[DispatchRow]) {
        let core = crate::logging::CoreTemplate::new();
        for &row in rows {
            eprintln!("dispatch race scenario: {row:?}");
            image_dispatch_race_case(&core, row).await;
        }
    }

    #[tokio::test]
    async fn image_dispatch_rule_and_purge_races() {
        use DispatchChange::*;
        run_dispatch_cases(&[
            (false, None, "GET", "/members/99", 3, 1),
            (true, None, "GET", "/members/99", 1, 1),
            (false, PurgeLastHour, "GET", "/members/99", 3, 1),
            (false, DryRunPurge, "GET", "/members/99", 0, 0),
            (false, EditRule, "GET", "/members/99", 0, 0),
            (false, EditRule, "GET", "/bans/99", 3, 0),
            (false, RemoveRule, "GET", "/members/99", 0, 0),
            (false, RemoveRule, "GET", "/bans/99", 3, 0),
            (false, UnrelatedRuleDuringBan, "PUT", "/bans/99", 3, 1),
        ])
        .await;
    }

    #[tokio::test]
    async fn image_dispatch_hash_invalidation_and_expiry_races() {
        use DispatchChange::*;
        run_dispatch_cases(&[
            (false, AddHashDuringSweep, "DELETE", "/messages/990", 3, 1),
            (true, RemoveHash, "GET", "/members/99", 0, 0),
            (true, RemoveHash, "DELETE", "/messages/10", 1, 0),
            (true, RemoveHash, "GET", "/bans/99", 1, 0),
            (false, Invalidate, "DELETE", "/messages/10", 1, 0),
            (false, Expire, "DELETE", "/messages/10", 1, 0),
            (false, Invalidate, "GET", "/bans/99", 3, 0),
            (false, Expire, "GET", "/bans/99", 3, 0),
        ])
        .await;
    }

    #[tokio::test]
    async fn image_dispatch_external_delete_and_unknown_message_races() {
        use DispatchChange::*;
        run_dispatch_cases(&[
            (
                true,
                ExternalDeleteDuringRequest,
                "DELETE",
                "/messages/10",
                1,
                0,
            ),
            (
                false,
                ExternalDeleteDuringRequest,
                "DELETE",
                "/messages/10",
                1,
                0,
            ),
            (
                false,
                UnknownMessageWithoutEcho,
                "DELETE",
                "/messages/10",
                1,
                0,
            ),
            (
                true,
                UnknownMessageWithoutEcho,
                "DELETE",
                "/messages/10",
                1,
                0,
            ),
            (
                false,
                UnknownMessageWithoutEcho,
                "DELETE",
                "/messages/11",
                2,
                0,
            ),
            (
                false,
                OwnEchoAndExternalDelete,
                "DELETE",
                "/messages/10",
                1,
                0,
            ),
            (
                false,
                OwnEchoAndExternalDelete,
                "DELETE",
                "/messages/11",
                2,
                0,
            ),
            (
                false,
                OwnEchoAndExternalBulkDelete,
                "DELETE",
                "/messages/10",
                1,
                0,
            ),
            (true, OwnEchoAndRemoveHash, "GET", "/bans/99", 1, 0),
        ])
        .await;
    }

    #[tokio::test]
    async fn image_dispatch_own_delete_echo_and_membership_races() {
        use DispatchChange::*;
        run_dispatch_cases(&[
            (false, OwnDeleteEcho, "DELETE", "/messages/10", 3, 1),
            (false, OwnBulkDeleteEcho, "DELETE", "/messages/10", 3, 1),
            (true, OwnDeleteEcho, "DELETE", "/messages/10", 1, 1),
            (true, LateOwnDeleteEcho, "GET", "/bans/99", 1, 1),
            (false, LateOwnDeleteEcho, "GET", "/bans/99", 3, 1),
            (true, OwnEchoAndWhitelistRole, "GET", "/bans/99", 1, 0),
            (true, OwnEchoAndMemberRemoval, "GET", "/bans/99", 1, 0),
            (false, OwnEchoAndWhitelistRole, "GET", "/bans/99", 3, 0),
            (false, OwnEchoAndMemberRemoval, "GET", "/bans/99", 3, 0),
        ])
        .await;
    }

    struct LoopbackState {
        hits: std::sync::atomic::AtomicUsize,
        retry0: std::sync::atomic::AtomicUsize,
        retry1: std::sync::atomic::AtomicUsize,
    }

    struct LoopbackFixture {
        state: Arc<LoopbackState>,
        task: tokio::task::JoinHandle<()>,
        addr: std::net::SocketAddr,
    }

    impl LoopbackFixture {
        fn start() -> Self {
            use hyper::{
                Body, Response, Server,
                service::{make_service_fn, service_fn},
            };
            use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

            let state = Arc::new(LoopbackState {
                hits: AtomicUsize::new(0),
                retry0: AtomicUsize::new(0),
                retry1: AtomicUsize::new(0),
            });

            let http_state = Arc::clone(&state);
            let server =
                Server::bind(&"127.0.0.1:0".parse().unwrap()).serve(make_service_fn(move |_| {
                    let s = Arc::clone(&http_state);
                    async move {
                        Ok::<_, std::convert::Infallible>(service_fn(
                            move |request: hyper::Request<Body>| {
                                let s = Arc::clone(&s);
                                s.hits.fetch_add(1, SeqCst);
                                let path = request.uri().path().to_string();
                                async move {
                                    let response = match path.as_str() {
                                        "/short" => Response::new(Body::from("ab")),
                                        "/long0" => Response::new(Body::from("aaaa")),
                                        "/long1" => Response::new(Body::from("bbbb")),
                                        "/retry0" => Response::new(Body::from(
                                            if s.retry0.fetch_add(1, SeqCst) == 0 {
                                                "aa"
                                            } else {
                                                "aaa"
                                            },
                                        )),
                                        "/retry1" => Response::new(Body::from(
                                            if s.retry1.fetch_add(1, SeqCst) == 0 {
                                                "bb"
                                            } else {
                                                "bbb"
                                            },
                                        )),
                                        "/hash0" => Response::new(Body::from("aaa")),
                                        "/hash1" => Response::new(Body::from("bbb")),
                                        _ => Response::new(Body::from("abc")),
                                    };
                                    Ok::<_, std::convert::Infallible>(response)
                                }
                            },
                        ))
                    }
                }));
            let addr = server.local_addr();
            let task = tokio::spawn(async move {
                let _ = server.await;
            });
            Self { state, task, addr }
        }

        fn url(&self, path: &str) -> String {
            format!("http://{}{}", self.addr, path)
        }

        fn hit_count(&self) -> usize {
            self.state.hits.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    impl Drop for LoopbackFixture {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    fn admit_channel_with_token(
        d: &Detector,
        id: u64,
        channel: u64,
        at: Instant,
        token: (u64, u64),
        policy: &Policy,
    ) -> Option<Job> {
        match admit_post(
            d,
            TEST_SUBJECT,
            post(id, channel, at, &[1, 2]),
            token,
            policy,
            at,
            false,
        ) {
            AdmitOutcome::Matched(job) => Some(job),
            _ => None,
        }
    }

    fn admit_three_channel_job(
        d: &Detector,
        token: (u64, u64),
        policy: &Policy,
        now: Instant,
    ) -> Job {
        assert!(admit_channel_with_token(d, 10, 100, now, token, policy).is_none());
        assert!(admit_channel_with_token(d, 11, 101, now, token, policy).is_none());
        admit_channel_with_token(d, 12, 102, now, token, policy)
            .expect("third channel starts hash job")
    }

    fn rewrite_job_downloads(job: &mut Job, uri: &str, size: u64) {
        for post in &mut job.posts {
            post.hashes = None;
            for file in &mut post.files {
                file.size = size;
                file.set_request_uri_str_for_test(uri);
            }
        }
    }

    fn rewrite_job_downloads_pair(
        job: &mut Job,
        fixture: &LoopbackFixture,
        size: u64,
        even_path: &str,
        odd_path: &str,
    ) {
        for post in &mut job.posts {
            post.hashes = None;
            for (index, file) in post.files.iter_mut().enumerate() {
                file.size = size;
                let path = if index % 2 == 0 { even_path } else { odd_path };
                file.set_request_uri_str_for_test(&fixture.url(path));
            }
        }
    }

    async fn run_job_capture_all(
        app: &Arc<BotState>,
        ctx: &Context,
        job: Job,
        policy: Policy,
        channel: u64,
    ) -> Vec<BTreeMap<String, String>> {
        let capture = Arc::new(parking_lot::Mutex::new(Vec::new()));
        crate::logging::with_automod_vars_capture(Arc::clone(&capture), async {
            let permit = app.image_spam.try_acquire_job_slot();
            run_job(app, ctx, job, policy, channel, permit).await;
        })
        .await;
        capture.lock().clone()
    }

    async fn run_job_capture_automod(
        app: &Arc<BotState>,
        ctx: &Context,
        job: Job,
        policy: Policy,
        channel: u64,
    ) -> BTreeMap<String, String> {
        let notices = run_job_capture_all(app, ctx, job, policy, channel).await;
        assert_eq!(
            notices.len(),
            1,
            "run_job must emit one automod notice, got {}",
            notices.len()
        );
        notices.into_iter().next().unwrap()
    }

    fn assert_incomplete_automod(vars: &BTreeMap<String, String>, evidence: &str) {
        let notice = automod_notice(vars);
        assert!(notice.contains("Exact image check incomplete"), "{notice}");
        assert!(
            vars["content"].contains(evidence),
            "content={} expected={evidence}",
            vars["content"]
        );
        assert!(
            !notice.contains("Verified identical image bytes"),
            "{notice}"
        );
        assert!(!notice.contains("log only"), "{notice}");
        assert!(!notice.contains("http://"), "{notice}");
        assert!(!notice.contains("cdn.discordapp.com"), "{notice}");
    }

    fn with_captured_logs<F>(future: F) -> String
    where
        F: std::future::Future<Output = ()>,
    {
        let log = CapturedLog::default();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        tracing::dispatcher::with_default(&log.dispatch(), || {
            runtime.block_on(future);
        });
        log.text()
    }

    #[test]
    fn run_job_body_size_and_retry_outcomes() {
        const SHA_AAA: &str = "9834876dcfb05cb167a5c24953eba58c4ac89b1adf57f28f2f9d09af107ee8f0";
        const SHA_BBB: &str = "3e744b9dc39389baf0c5a0660589b8402f3dbb49b89b3e75f2c9355852a3c677";
        const SHA_AA: &str = "961b6dd3ede3cb8ecbaacbd68de040cd78eb2ed5889130cceb4c49268ea4d506";
        const SHA_AAAA: &str = "61be55a8e2f6b4e172338bddf184d6dbee29c98853e0a0485ecee7f27b9af0b4";
        const SHA_BBBB: &str = "81cc5b17018674b401b42f35ba07bb79e211239c23bffe658da1577e3e646877";

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (tpl, ctx) = rt.block_on(async { (RunJobTemplate::new().await, job_context().await) });
        for (label, paths, expected_hits, reqs, bytes, hashes, must_logs, forbid_logs) in [
            (
                "short_body_gate",
                ("/short", "/short"),
                2usize,
                7u64,
                20u64,
                &[][..],
                &["declared_size=3", "received_size=2", "size_mismatch"][..],
                &["http://", "cdn.discordapp.com"][..],
            ),
            (
                "matching_declared_size",
                ("/hash0", "/hash1"),
                6,
                6,
                18,
                &[SHA_AAA, SHA_BBB],
                &[],
                &["declared_size", "size_mismatch"],
            ),
            (
                "declared_smaller_completed",
                ("/long0", "/long1"),
                6,
                6,
                24,
                &[SHA_AAAA, SHA_BBBB],
                &["declared_size=3", "received_size=4"],
                &["http://", "cdn.discordapp.com"],
            ),
            (
                "short_body_retry_succeeds",
                ("/retry0", "/retry1"),
                8,
                8,
                24,
                &[SHA_AAA, SHA_BBB],
                &[],
                &["size_mismatch"],
            ),
        ] {
            let log = CapturedLog::default();
            tracing::dispatcher::with_default(&log.dispatch(), || {
                rt.block_on(async {
                    let fixture = LoopbackFixture::start();
                    let (app, policy, token) = tpl.open_app(Limits::default()).await;
                    let now = app.image_spam.freeze_clock();
                    let mut job = admit_three_channel_job(&app.image_spam, token, &policy, now);
                    clear_stored_hashes(&app.image_spam);
                    rewrite_job_downloads_pair(&mut job, &fixture, 3, paths.0, paths.1);
                    let vars = run_job_capture_automod(&app, &ctx, job, policy, 102).await;
                    assert_eq!(fixture.hit_count(), expected_hits, "{label}");
                    if hashes.is_empty() {
                        assert_incomplete_automod(
                            &vars,
                            "Stopped because the body length did not match the declared size",
                        );
                        assert!(
                            vars["content"].contains("declared 3")
                                && vars["content"].contains("received 2"),
                            "{label}: {}",
                            vars["content"]
                        );
                    } else {
                        assert_verified_automod(&vars, hashes);
                        if label == "short_body_retry_succeeds" {
                            assert!(!automod_notice(&vars).contains(SHA_AA));
                            assert_eq!(app.image_spam.guild_budget_requests(1), reqs);
                            assert_eq!(app.image_spam.author_budget_requests(1, 2), reqs);
                        }
                    }
                    assert_eq!(app.image_spam.process_budget_requests(), reqs, "{label}");
                    assert_eq!(app.image_spam.process_budget_bytes(), bytes, "{label}");
                });
            });
            let logs = log.text();
            for needle in must_logs {
                assert!(logs.contains(needle), "{label} missing {needle}: {logs}");
            }
            for needle in forbid_logs {
                assert!(
                    !logs.contains(needle),
                    "{label} unexpected {needle}: {logs}"
                );
            }
        }
    }

    #[test]
    fn byte_denial_keeps_its_budget_window() {
        let policy = policy();
        for retry in [false, true] {
            let logs = with_captured_logs(async {
                let fixture = LoopbackFixture::start();
                let byte_limit = if retry { 20 } else { 18 };
                let detector = fixture_detector(Limits {
                    bytes_per_minute: byte_limit,
                    ..Limits::default()
                });
                let started = detector.freeze_clock();
                let mut job = admit_three_channel_job(&detector, (0, 0), &policy, started);
                clear_stored_hashes(&detector);
                rewrite_job_downloads(
                    &mut job,
                    &fixture.url(if retry { "/retry0" } else { "/long0" }),
                    3,
                );
                assert!(matches!(
                    detector.reserve(&mut job, &policy, started),
                    ReserveOutcome::Ok
                ));
                let account = DownloadAccount {
                    guild: 1,
                    author: 2,
                    token: (0, 0),
                };
                let failure = hash_for_exact_check(
                    &detector,
                    account,
                    &job.posts[0].files[0],
                    Duration::from_secs(1),
                )
                .await
                .expect_err("the actual body must exhaust byte admission");
                let requests = if retry { 7 } else { 6 };
                assert_eq!(fixture.hit_count(), if retry { 2 } else { 1 });
                assert_eq!(detector.process_budget_requests(), requests);
                assert_eq!(detector.process_budget_bytes(), 18);

                // Model another job renewing and charging the process window before rendering.
                detector.state.lock().budget.start = started - Duration::from_secs(60);
                assert!(detector.charge_downloaded_bytes(1, account).is_ok());
                assert_eq!(detector.process_budget_requests(), 0);
                assert_eq!(detector.process_budget_bytes(), 1);
                let gate = match failure {
                    ExactCheckFailure::Download(error) => {
                        analysis_gate_from_download(error, 1, started)
                    }
                    ExactCheckFailure::Gate(gate) => gate,
                };
                warn_incomplete_analysis(&gate, 1, 2);
                let vars = report_vars(Report::Unverified(gate), 2, 102, &policy);
                assert_incomplete_automod(
                    &vars,
                    &format!(
                        "Stopped at the process budget ({requests}/120 requests, 18/{byte_limit} bytes)."
                    ),
                );
            });
            assert!(
                logs.contains(if retry { "requests=7" } else { "requests=6" }),
                "{logs}"
            );
            assert!(logs.contains("bytes=18"), "{logs}");
            assert!(!logs.contains("http://"), "{logs}");
        }
    }
}
