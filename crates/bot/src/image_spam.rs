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

    #[test]
    fn images_without_media_type_are_admitted_by_dimensions_and_filename() {
        for (width, height, media_type, name, expected) in [
            (true, true, None, "image.jpg", true),
            (true, true, None, "IMAGE.PNG", true),
            (true, true, Some("image/jpeg"), "upload.bin", true),
            (false, false, Some("image/jpeg"), "upload.bin", true),
            (true, true, Some("video/mp4"), "image.jpg", false),
            (true, true, None, "movie.mp4", false),
            (false, true, None, "image.jpg", false),
        ] {
            assert_eq!(
                is_image_attachment(width, height, media_type, name),
                expected,
                "{width} {height} {media_type:?} {name}"
            );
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

    fn known_bad_policy() -> Policy {
        Policy {
            known_bad_hashes: Some(Arc::new(BTreeSet::from([[1; 32]]))),
            ..policy()
        }
    }

    fn budget_miss_limits() -> Limits {
        Limits {
            requests_per_minute: 100,
            requests_per_guild_minute: 100,
            requests_per_author_minute: 5,
            ..Limits::default()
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

    fn bucket_posts(d: &Detector) -> Vec<Post> {
        d.state.lock().guilds[&1].authors[&2].posts.clone()
    }

    fn bucket_is_incomplete(d: &Detector, author: u64) -> bool {
        d.state.lock().guilds[&1].authors[&author]
            .notice
            .is_incomplete()
    }

    fn bucket_reported_until(d: &Detector, author: u64) -> Instant {
        d.state.lock().guilds[&1].authors[&author].reported_until
    }

    fn watermark_is_incomplete(d: &Detector, author: u64) -> bool {
        d.state.lock().guilds[&1].watermarks[&author]
            .notice
            .is_incomplete()
    }

    fn make_job(posts: Vec<Post>) -> Job {
        Job {
            guild: 1,
            author: 2,
            token: (0, 0),
            posts,
        }
    }

    fn job_with_hashes(d: &Detector, mut hashes: impl FnMut(usize) -> Option<Vec<Hash>>) -> Job {
        make_job(
            bucket_posts(d)
                .into_iter()
                .enumerate()
                .map(|(index, mut post)| {
                    post.hashes = hashes(index);
                    post
                })
                .collect(),
        )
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

    fn job(d: &Detector, at: Instant) -> Job {
        admit_three_channel_job(d, (0, 0), &policy(), at)
    }

    fn clear_hashes(posts: &mut [Post]) {
        for post in posts {
            post.hashes = None;
        }
    }

    fn unhashed_job(d: &Detector, now: Instant) -> Job {
        admit_unhashed_job(d, (0, 0), &policy(), now)
    }

    fn proof<'a>(
        token: (u64, u64),
        messages: &'a [(u64, u64)],
        evidence: &'a [TextEvidence],
        policy: &'a Policy,
        now: Instant,
    ) -> MatchProof<'a> {
        MatchProof {
            token,
            messages,
            evidence,
            policy,
            now,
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

    fn complete_verified_window(d: &Detector, now: Instant) -> ReportWindow {
        let policy = policy();
        assert!(matches!(
            d.complete(job(d, now), &policy, false, transport_gate(), now),
            CompleteOutcome::Report(Report::Verified(_))
        ));
        ReportWindow {
            token: (0, 0),
            until: now + Duration::from_secs(policy.window_secs),
        }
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

    fn automod_notice_bounded(vars: &BTreeMap<String, String>) -> String {
        let mut vars = vars.clone();
        crate::logging::render_log_template("automod", automod_template(), &mut vars)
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

    #[tokio::test(start_paused = true)]
    async fn metadata_claim_enforces_both_windows_after_admission() {
        let start = tokio::time::Instant::now().into_std();
        for (window_secs, elapsed_secs, expected) in
            [(5, 4, true), (5, 5, false), (60, 9, true), (60, 10, false)]
        {
            let policy = Policy {
                window_secs,
                ..policy()
            };
            let detector = Detector::new(Limits::default()).unwrap();
            let admitted_at = start + Duration::from_secs(2);
            for (id, channel, at) in [(10, 100, start), (11, 101, admitted_at)] {
                let mut message = post(id, channel, at, &[1, 2]);
                message.hashes = None;
                message.metadata.push(ImageMetadata {
                    size: 3,
                    filename: "image.png".into(),
                    media_type: "image/png".into(),
                });
                assert!(matches!(
                    detector.admit(TEST_SUBJECT, message, (0, 0), &policy, admitted_at, false),
                    AdmitOutcome::Admitted
                ));
            }
            // Both observations were within the rule window at admission.
            let claimed = detector.claim_metadata_match(
                1,
                2,
                (101, 11),
                (0, 0),
                &policy,
                start + Duration::from_secs(elapsed_secs),
            );
            assert_eq!(
                claimed.is_some(),
                expected,
                "rule window {window_secs}s, first post age {elapsed_secs}s"
            );
        }
    }

    #[test]
    fn admission_invalidation_edit_replacement_and_apply_outcome() {
        let now = fixture_epoch();
        let p = policy();

        // Invalidation during config load prevents late admission.
        let late = fixture_detector(Limits::default());
        let mut stale = post(1, 1, now, &[1, 2]);
        stale.revision = late.revision();
        late.invalidate(1, 1, 1);
        assert!(matches!(
            late.admit(TEST_SUBJECT, stale, (0, 0), &p, now, false),
            AdmitOutcome::Rejected
        ));
        assert!(late.state.lock().index.is_empty());

        // Unchanged files do not refresh; changed files replace metadata, files, hashes, and timestamp.
        let d = fixture_detector(Limits::default());
        let mut first = post(1, 10, now, &[1, 2]);
        first.edited_ms = 1;
        first.metadata = vec![ImageMetadata {
            size: 10,
            filename: "first.png".into(),
            media_type: "image/png".into(),
        }];
        assert!(matches!(
            admit_post(&d, TEST_SUBJECT, first.clone(), (0, 0), &p, now, false),
            AdmitOutcome::Admitted
        ));
        let mut same = first.clone();
        same.edited_ms = 5;
        same.at = now + Duration::from_secs(1);
        assert!(matches!(
            admit_post(&d, TEST_SUBJECT, same, (0, 0), &p, now, true),
            AdmitOutcome::Unchanged
        ));
        assert_eq!(d.state.lock().guilds[&1].authors[&2].posts[0].at, now);
        assert!(d.state.lock().index.contains_key(&(1, 10, 1)));

        let mut changed = first;
        changed.at = now + Duration::from_secs(2);
        changed.edited_ms = 9;
        changed.hashes = None;
        changed.metadata = vec![ImageMetadata {
            size: 3,
            filename: "changed.png".into(),
            media_type: "image/png".into(),
        }];
        changed.files = vec![make_attachment(10, 50, 3), make_attachment(10, 51, 3)];
        assert!(matches!(
            admit_post(&d, TEST_SUBJECT, changed, (0, 0), &p, now, true),
            AdmitOutcome::Admitted
        ));
        {
            let state = d.state.lock();
            let stored = &state.guilds[&1].authors[&2].posts[0];
            assert_eq!(file_key(stored), vec![(50, 3), (51, 3)]);
            assert_eq!(stored.metadata[0].filename, "changed.png");
            assert!(stored.hashes.is_none());
            assert_eq!(stored.at, now + Duration::from_secs(2));
        }

        // apply_admit_outcome preserves unchanged entries and removes rejected stale entries.
        assert!(apply_admit_outcome(&d, AdmitOutcome::Unchanged, 1, 10, 1, true).is_none());
        assert!(d.state.lock().index.contains_key(&(1, 10, 1)));
        assert!(apply_admit_outcome(&d, AdmitOutcome::Rejected, 1, 10, 1, true).is_none());
        assert!(!d.state.lock().index.contains_key(&(1, 10, 1)));
    }

    #[test]
    fn only_retryable_verified_reports_release_the_exact_image_window() {
        use crate::spam_actions::ReportDisposition::{Consumed, Retryable};
        let now = fixture_epoch();
        let next = now + Duration::from_secs(1);
        let newer = now + Duration::from_secs(120);
        for (disposition, override_until, expected) in [
            (Consumed, None, None),
            (Retryable, None, Some(next)),
            (Retryable, Some(newer), Some(newer)),
        ] {
            let d = fixture_detector(Limits::default());
            let window = complete_verified_window(&d, now);
            if let Some(until) = override_until {
                mutate_author_bucket(&d, 2, |b| b.reported_until = until);
            }
            finish_verified_report_window(&d, 1, 2, window, disposition, next);
            assert_eq!(
                bucket_reported_until(&d, 2),
                expected.unwrap_or(window.until)
            );
        }
    }

    #[test]
    fn match_proof_and_inflight_jobs_reject_invalidation_and_replacement() {
        let now = fixture_epoch();
        let p = policy();
        let replaced_post = |at| {
            let mut replacement = post(11, 101, at, &[3, 4]);
            replacement.edited_ms = 1;
            replacement.files = vec![make_attachment(101, 50, 3), make_attachment(101, 51, 3)];
            replacement
        };

        for replace_attachments in [false, true] {
            let d = fixture_detector(Limits::default());
            let Report::Verified(found) =
                complete_report(&d, job(&d, now), &p, false, now).unwrap()
            else {
                panic!("expected verified match");
            };
            let ev = evidence(&found.messages, 2, &[1, 2]);
            assert!(d.match_still_proving(1, 2, proof((0, 0), &found.messages, &ev, &p, now)));
            let check_at = if replace_attachments {
                let later = now + Duration::from_secs(1);
                assert!(matches!(
                    admit_post(
                        &d,
                        TEST_SUBJECT,
                        replaced_post(later),
                        (0, 0),
                        &p,
                        later,
                        true
                    ),
                    AdmitOutcome::Admitted
                ));
                later
            } else {
                d.invalidate(1, 101, 11);
                now
            };
            assert!(!d.match_still_proving(
                1,
                2,
                proof((0, 0), &found.messages, &ev, &p, check_at)
            ));
        }

        // Attachment replacement cancels an in-flight hash job.
        let d = fixture_detector(Limits::default());
        let old_job = job(&d, now);
        let later = now + Duration::from_secs(1);
        assert!(matches!(
            admit_post(
                &d,
                TEST_SUBJECT,
                replaced_post(later),
                (0, 0),
                &p,
                later,
                true
            ),
            AdmitOutcome::Admitted | AdmitOutcome::Matched(_)
        ));
        assert_eq!(
            d.complete(old_job, &p, false, transport_gate(), later),
            CompleteOutcome::Dropped
        );
    }

    #[test]
    fn exact_common_set_allows_extras_order_and_rejects_overlap_chain() {
        let now = fixture_epoch();
        let a = post(1, 1, now, &[1, 2]);
        let b = post(2, 2, now, &[2, 1, 3]);
        let c = post(3, 3, now, &[1, 2]);
        assert_eq!(
            common_images(&[&a, &b, &c], &policy(), 100_000)
                .unwrap()
                .unwrap()
                .messages,
            vec![(1, 1), (2, 2), (3, 3)]
        );
        for (channel, values) in [(3, &[2, 3][..]), (3, &[1, 1]), (2, &[1, 2])] {
            let c = post(3, channel, now, values);
            assert_eq!(common_images(&[&a, &b, &c], &policy(), 100_000), Ok(None));
        }
        assert_eq!(common_images(&[&a, &b, &c], &policy(), 1), Err(()));
    }

    #[test]
    fn matcher_agrees_with_small_exhaustive_common_intersection_oracle() {
        let now = fixture_epoch();
        let values = |mask: u8| (0..4).filter(|i| mask & (1 << i) != 0).collect::<Vec<u8>>();
        for a in 0u8..16 {
            for b in 0u8..16 {
                for c in 0u8..16 {
                    let posts = [
                        post(1, 1, now, &values(a)),
                        post(2, 2, now, &values(b)),
                        post(3, 3, now, &values(c)),
                    ];
                    let refs: Vec<_> = posts.iter().collect();
                    assert_eq!(
                        common_images(&refs, &policy(), 100_000).unwrap().is_some(),
                        (a & b & c).count_ones() >= 2,
                        "{a} {b} {c}"
                    );
                }
            }
        }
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

    #[test]
    fn edit_delete_and_guild_loss_cancel_inflight_results_and_duplicate_creates() {
        for kind in 0..3 {
            let now = fixture_epoch();
            let d = fixture_detector(Limits::default());
            let j = job(&d, now);
            match kind {
                0 => d.invalidate(1, 100, 10),
                1 => d.invalidate_guild(1),
                _ => d.invalidate_author(1, 2),
            }
            assert_eq!(
                d.complete(j, &policy(), false, transport_gate(), now),
                CompleteOutcome::Dropped
            );
            assert!(admit(&d, 10, 100, now + Duration::from_secs(1)).is_none());
        }
    }

    #[test]
    fn invalidation_reclaims_slots_bytes_and_parks_replay_watermark() {
        let now = fixture_epoch();
        let d = fixture_detector(Limits {
            max_posts_per_author: 2,
            metadata_bytes: 4096,
            metadata_bytes_per_guild: 4096,
            ..Limits::default()
        });
        for (id, channel) in [(1, 10), (2, 11), (3, 12)] {
            assert!(admit(&d, id, channel, now).is_none());
        }
        let occupied = {
            let s = d.state.lock();
            assert_eq!(s.guilds[&1].authors[&2].posts.len(), 2);
            s.bytes
        };
        d.invalidate(1, 10, 1);
        {
            let s = d.state.lock();
            let b = &s.guilds[&1].authors[&2];
            assert_eq!(b.posts.len(), 1);
            assert_eq!(b.posts[0].id, 2);
            assert!(b.retired_before >= 1);
            assert!(!s.index.contains_key(&(1, 10, 1)));
            assert!(s.bytes < occupied);
        }
        assert!(admit(&d, 1, 10, now).is_none());
        assert!(admit(&d, 3, 12, now).is_none());
        assert_eq!(
            bucket_posts(&d).iter().map(|p| p.id).collect::<Vec<_>>(),
            vec![2, 3]
        );
        d.invalidate_author(1, 2);
        {
            let s = d.state.lock();
            assert!(!s.guilds[&1].authors.contains_key(&2));
            assert_eq!(s.bytes, 0);
            assert!(s.index.is_empty());
            assert_eq!(s.authors, 0);
            assert!(s.guilds[&1].watermarks[&2].retired_before >= 3);
        }
        assert!(admit(&d, 3, 12, now).is_none());
        assert!(admit(&d, 4, 13, now).is_none());
        assert_eq!(
            bucket_posts(&d).iter().map(|p| p.id).collect::<Vec<_>>(),
            vec![4]
        );

        // Invalidation parks replay watermark without holding author slots.
        let capped = fixture_detector(Limits {
            max_authors: 1,
            max_authors_per_guild: 1,
            ..Limits::default()
        });
        assert!(admit(&capped, 1, 10, now).is_none());
        assert!(matches!(
            capped.admit(
                AdmitSubject {
                    guild: 1,
                    author: 3
                },
                post(2, 11, now, &[1, 2]),
                (0, 0),
                &policy(),
                now,
                false,
            ),
            AdmitOutcome::Rejected
        ));
        capped.invalidate_author(1, 2);
        assert_eq!(capped.state.lock().authors, 0);
        assert!(matches!(
            admit_post(
                &capped,
                AdmitSubject {
                    guild: 1,
                    author: 3
                },
                post(3, 12, now, &[1, 2]),
                (0, 0),
                &policy(),
                now,
                false,
            ),
            AdmitOutcome::Admitted
        ));
        {
            let s = capped.state.lock();
            assert!(s.guilds[&1].authors.contains_key(&3));
            assert!(!s.guilds[&1].authors.contains_key(&2));
            assert!(s.guilds[&1].watermarks[&2].retired_before >= 1);
            assert_eq!(s.authors, 1);
        }
        assert!(admit(&capped, 1, 10, now).is_none());
    }

    #[test]
    fn original_window_expires_even_when_hashes_arrive_late() {
        let now = fixture_epoch();
        let d = fixture_detector(Limits::default());
        let j = job(&d, now);
        assert_eq!(
            d.complete(
                j,
                &policy(),
                false,
                transport_gate(),
                now + Duration::from_secs(60)
            ),
            CompleteOutcome::Dropped
        );
        assert!(admit(&d, 10, 100, now + Duration::from_secs(61)).is_none());
        let s = d.state.lock();
        assert!(s.index.is_empty());
        assert_eq!(s.bytes, 0);
        assert_eq!(s.guilds[&1].watermarks[&2].retired_before, 12);
    }

    #[test]
    fn settings_change_drops_old_observations_and_old_job() {
        let now = fixture_epoch();
        let d = fixture_detector(Limits::default());
        let j = job(&d, now);
        assert!(matches!(
            d.admit(
                TEST_SUBJECT,
                post(13, 103, now, &[1, 2]),
                (1, 1),
                &policy(),
                now,
                false
            ),
            AdmitOutcome::Admitted
        ));
        assert_eq!(
            d.complete(j, &policy(), false, transport_gate(), now),
            CompleteOutcome::Dropped
        );
        let s = d.state.lock();
        let b = &s.guilds[&1].authors[&2];
        assert_eq!(b.posts.len(), 1);
        assert_eq!(b.posts[0].id, 13);
        assert!(b.posts[0].valid);
        assert!(b.retired_before >= 12);
    }

    #[test]
    fn config_token_change_clears_incomplete_and_keeps_verified_windows() {
        let now = fixture_epoch();
        let p = policy();

        // Active and parked incomplete reservations are cleared on token change.
        for park in [false, true] {
            let d = fixture_detector(Limits::default());
            let pending = unhashed_job(&d, now);
            assert!(matches!(
                d.complete(pending, &p, true, transport_gate(), now),
                CompleteOutcome::Report(Report::Unverified(_))
            ));
            if park {
                d.invalidate_author(1, 2);
                assert!(watermark_is_incomplete(&d, 2));
            } else {
                assert!(bucket_is_incomplete(&d, 2));
            }
            assert!(matches!(
                admit_post(
                    &d,
                    TEST_SUBJECT,
                    post(20, 120, now, &[1, 2]),
                    (1, 0),
                    &p,
                    now,
                    false
                ),
                AdmitOutcome::Admitted
            ));
            assert!(!bucket_is_incomplete(&d, 2));
            assert!(bucket_reported_until(&d, 2) <= now);
            assert!(admit_channel_with_token(&d, 60, 160, now, (1, 0), &p).is_none());
            let mut retry = admit_channel_with_token(&d, 61, 161, now, (1, 0), &p)
                .expect("new token still starts incomplete jobs");
            clear_hashes(&mut retry.posts);
            clear_stored_hashes(&d);
            assert!(matches!(
                d.complete(retry, &p, true, transport_gate(), now),
                CompleteOutcome::Report(Report::Unverified(_))
            ));
        }

        // Verified window survives token change and still suppresses jobs.
        let d = fixture_detector(Limits::default());
        let window = complete_verified_window(&d, now);
        let reported_until = bucket_reported_until(&d, 2);
        for (id, channel) in [(20, 120), (21, 121), (22, 122)] {
            assert!(
                matches!(
                    admit_post(
                        &d,
                        TEST_SUBJECT,
                        post(id, channel, now, &[1, 2]),
                        (1, 0),
                        &p,
                        now,
                        false
                    ),
                    AdmitOutcome::Admitted
                ),
                "verified window suppresses new jobs after token change (id={id})"
            );
        }
        assert!(!bucket_is_incomplete(&d, 2));
        assert_eq!(bucket_reported_until(&d, 2), reported_until);
        assert!(now < reported_until);
        finish_verified_report_window(
            &d,
            1,
            2,
            window,
            crate::spam_actions::ReportDisposition::Consumed,
            now + Duration::from_secs(1),
        );
        assert_eq!(bucket_reported_until(&d, 2), reported_until);
    }

    #[test]
    fn rate_memory_and_metadata_caps_fail_closed() {
        let now = fixture_epoch();
        let d = fixture_detector(Limits {
            max_authors: 1,
            max_authors_per_guild: 1,
            requests_per_author_minute: 5,
            ..Limits::default()
        });
        let mut j = unhashed_job(&d, now);
        assert!(matches!(
            d.reserve(&mut j, &policy(), now),
            ReserveOutcome::Miss(_)
        ));
        assert!(matches!(
            d.admit(
                AdmitSubject {
                    guild: 2,
                    author: 2
                },
                post(13, 103, now, &[1, 2]),
                (0, 0),
                &policy(),
                now,
                false,
            ),
            AdmitOutcome::Rejected
        ));
        assert_eq!(d.state.lock().authors, 1);
        let mut b = Budget::new(now);
        assert!(b.fits(now, 3, 10, 3, 10));
        b.charge(3, 10);
        assert!(!b.fits(now, 1, 0, 3, 10));
        assert!(b.fits(now + Duration::from_secs(60), 3, 10, 3, 10));
        d.prune_at(now + KEEP);
        let s = d.state.lock();
        assert!(s.guilds.is_empty() && s.index.is_empty() && s.bytes == 0 && s.authors == 0);

        let meta = fixture_detector(Limits {
            metadata_bytes: 4096,
            metadata_bytes_per_guild: 4096,
            ..Limits::default()
        });
        for id in 1..100 {
            admit(&meta, id, id, now);
        }
        let s = meta.state.lock();
        assert!(s.bytes <= 4096);
        assert!(s.index.len() < 10);
    }

    #[test]
    fn exemptions_skip_moderators_and_include_channels_gate_admission() {
        let mut rule = crate::defaults::default_rules().remove(1);
        assert!(eligible(&rule, 1, 2, &[3], false));
        rule.whitelist_roles.push(3);
        assert!(!eligible(&rule, 1, 2, &[3], false));
        assert!(eligible(&rule, 1, 2, &[], false));
        rule.whitelist_channels.push(2);
        assert!(!eligible(&rule, 1, 2, &[], false));
        rule.whitelist_channels.clear();
        rule.whitelist_users.push(1);
        assert!(!eligible(&rule, 1, 2, &[], false));
        assert!(!may_admit(&rule, 1, 2, None, false));
        rule.whitelist_users.clear();
        rule.whitelist_roles.push(9);
        assert!(!may_admit(&rule, 1, 2, None, false));
        assert!(may_admit(&rule, 1, 2, Some(&[]), false));

        let mut scoped = crate::defaults::default_rules().remove(1);
        scoped.skip_moderators = true;
        scoped.include_channels = vec![10, 11];
        scoped.whitelist_channels = vec![10];
        assert!(!may_admit(&scoped, 1, 11, Some(&[]), true));
        assert!(may_admit(&scoped, 1, 11, Some(&[]), false));
        assert!(!may_admit(&scoped, 1, 10, Some(&[]), false));
        assert!(!may_admit(&scoped, 1, 12, Some(&[]), false));
    }

    #[tokio::test(start_paused = true)]
    async fn exact_image_match_passes_hashes_without_attachments_to_enforcement() {
        let now = tokio::time::Instant::now().into_std();
        let detector = Detector::new(Limits::default()).unwrap();
        let policy = policy();
        let Report::Verified(image_match) =
            complete_report(&detector, job(&detector, now), &policy, false, now).unwrap()
        else {
            panic!("expected a hash-proven image match");
        };
        let reason = match_reason(&image_match, &policy);
        let found = verified_spam_match(
            DownloadAccount {
                guild: 1,
                author: 2,
                token: (0, 0),
            },
            12,
            policy,
            reason,
            image_match,
            Vec::new(),
        );
        assert_eq!(found.proving_hashes, [[1; 32], [2; 32]]);
        assert!(found.attachments.is_empty());
    }

    #[test]
    fn incomplete_and_verified_reports_format_throttle_and_recover() {
        let now = fixture_epoch();
        let p = policy();

        // Proven hashes remain Verified even when download is marked failed.
        let proven = fixture_detector(Limits::default());
        let Report::Verified(image_match) =
            complete_report(&proven, job(&proven, now), &p, true, now)
                .expect("a hash-proven match is a hit")
        else {
            panic!("download failure must not replace a proven match");
        };
        let vars = report_vars(Report::Verified(image_match), 2, 100, &p);
        let notice = automod_notice(&vars);
        assert_verified_automod(&vars, &["**Evidence:**", "sha256"]);
        assert!(
            !notice.contains("no match established") && !notice.contains("budget"),
            "{notice}"
        );
        assert!(!notice.contains("http"), "{notice}");
        assert!(vars["action"].contains("log only"));

        // Blocked download emits an incomplete notice, throttles repeats, and allows later verified recovery.
        let blocked = fixture_detector(Limits::default());
        let Report::Unverified(gate) =
            complete_report(&blocked, unhashed_job(&blocked, now), &p, true, now)
                .expect("blocked analysis explains itself")
        else {
            panic!("expected incomplete notice");
        };
        let vars = report_vars(Report::Unverified(gate), 2, 100, &p);
        assert_incomplete_automod(&vars, "Stopped because the download failed");
        assert!(vars["action"].contains("no action"));
        assert!(vars["reason"].contains("No spam match was established"));
        assert!(!automod_notice(&vars).contains("http"));

        let mut followup = admit(&blocked, 13, 103, now).expect("incomplete window admits job");
        clear_stored_hashes(&blocked);
        clear_hashes(&mut followup.posts);
        assert_eq!(
            blocked.complete(followup, &p, true, transport_gate(), now),
            CompleteOutcome::Suppressed(transport_gate())
        );

        // Fresh detector (process restart) clears incomplete state while `blocked` still holds its reservation.
        let fresh = fixture_detector(Limits::default());
        assert!(fresh.state.lock().guilds.is_empty());
        assert!(complete_report(&fresh, job(&fresh, now), &p, false, now).is_some());

        let inflight = job_with_hashes(&blocked, |_| Some(vec![[1; 32], [2; 32]]));
        let Report::Verified(recovered) = complete_report(&blocked, inflight, &p, false, now)
            .expect("in-flight hashes prove the match")
        else {
            panic!("blocked window must not hide a later proven match");
        };
        let vars = report_vars(Report::Verified(recovered), 2, 100, &p);
        assert!(vars["reason"].contains("Verified identical image bytes"));
        assert!(vars["content"].contains("sha256"));
        assert!(!vars["reason"].contains("budget"));
        assert_eq!(
            blocked.complete(
                make_job(bucket_posts(&blocked)),
                &p,
                true,
                transport_gate(),
                now
            ),
            CompleteOutcome::Dropped
        );

        // ProcessBudget and ComparisonSteps gates render gate-specific incomplete notices.
        let proc_vars = report_vars(
            Report::Unverified(AnalysisGate::ProcessBudget {
                requests: 1,
                request_limit: 2,
                bytes: 3,
                byte_limit: 4,
            }),
            2,
            100,
            &p,
        );
        assert_incomplete_automod(&proc_vars, "Stopped at the process budget");
        assert!(!automod_notice(&proc_vars).contains("http"));

        for failed in [false, true] {
            let capped = fixture_detector(Limits {
                comparison_steps: 1,
                ..Limits::default()
            });
            assert!(matches!(
                capped.complete(job(&capped, now), &p, failed, transport_gate(), now),
                CompleteOutcome::Report(Report::Unverified(AnalysisGate::ComparisonSteps {
                    steps: 1
                }))
            ));
        }
        let cmp_vars = report_vars(
            Report::Unverified(AnalysisGate::ComparisonSteps { steps: 1 }),
            2,
            100,
            &p,
        );
        assert_incomplete_automod(&cmp_vars, "comparison step budget");
        assert!(cmp_vars["action"].contains("no action"));
        assert!(!automod_notice(&cmp_vars).contains("http"));
    }

    #[test]
    fn large_enforcement_notice_keeps_full_proving_hashes_within_budget() {
        let snowflake = |n: u64| 1_000_000_000_000_000_000u64 + n;
        let messages: Vec<_> = (0..16)
            .map(|i| (snowflake(i * 2), snowflake(i * 2 + 1)))
            .collect();
        let proving = vec![[0xab_u8; 32]];
        let hash_hex = "ab".repeat(32);
        let evidence = super::image_notice_evidence(&messages, &proving);
        let delete_notes = messages
            .iter()
            .map(|(channel, message)| format!("{channel}/{message} Succeeded"))
            .collect::<Vec<_>>()
            .join("; ");
        let policy = policy();
        let vars = BTreeMap::from([
            ("rule".into(), "Exact image spam".into()),
            ("mention".into(), format!("<@{}>", snowflake(99))),
            ("user_id".into(), snowflake(99).to_string()),
            ("source_channel_id".into(), snowflake(0).to_string()),
            ("channel".into(), format!("<#{}>", snowflake(0))),
            (
                "action".into(),
                "delete matched messages; ban Succeeded".into(),
            ),
            ("reason".into(), verified_reason(&policy)),
            ("content".into(), format!("{evidence}; {delete_notes}")),
            ("time".into(), "2026-10-09T00:00:00+00:00".into()),
        ]);
        let notice = automod_notice_bounded(&vars);
        assert!(
            notice.contains(&hash_hex),
            "expected full sha256 digest: {notice}"
        );
        assert!(notice.contains("sha256"), "expected hash marker: {notice}");
        assert!(
            notice.encode_utf16().count() <= 2000,
            "exceeded Discord budget"
        );
        assert!(
            !notice.ends_with('…') || notice.contains(&hash_hex),
            "{notice}"
        );
    }

    #[tokio::test]
    async fn managed_hash_survives_restart_and_proves_first_post_through_config_and_detector() {
        let core = crate::logging::CoreTemplate::new();
        let temp = TempDb::from_core(&core, "known_bad_detector");
        let db = temp.open();
        let enrollment = crate::db::enroll_guild(&db, 1, 1).await.unwrap().unwrap();
        let digest = "01".repeat(32);
        let reply = crate::db::apply_control(
            &db,
            None,
            crate::db::ControlOp::AddKnownBadImage {
                scope: crate::db::ScopeWire {
                    global: false,
                    guild_id: enrollment.guild_id,
                    enrollment_id: enrollment.id,
                    joined_at_ns: enrollment.joined_at_ns,
                },
                hash: digest.clone(),
                note: None,
            },
            None,
        )
        .await
        .unwrap();
        assert!(matches!(reply, crate::db::ControlReply::Saved { .. }));
        drop(db);

        let app =
            BotState::new(jmodguard::config::BotProcessConfig::default(), temp.open()).unwrap();
        let cfg = app.configs.get(&app.db, 1).await.unwrap();
        let policy = policy_for_config(&cfg, cfg.rules.get("attachment_flood").unwrap()).unwrap();
        assert!(Arc::ptr_eq(
            cfg.known_bad_hashes.as_ref().unwrap(),
            policy.known_bad_hashes.as_ref().unwrap(),
        ));
        assert_eq!(minimum_files(&policy), 1);

        let detector = Detector::new(Limits::default()).unwrap();
        let now = detector.freeze_clock();
        let token = (cfg.version, cfg.durable_version);
        let AdmitOutcome::Matched(job) = detector.admit(
            TEST_SUBJECT,
            post(1, 10, now, &[1]),
            token,
            &policy,
            now,
            false,
        ) else {
            panic!("managed list admits the first post")
        };
        let Report::Verified(found) = complete_report(&detector, job, &policy, false, now).unwrap()
        else {
            panic!("known digest is proof")
        };
        assert!(found.known_bad);
        assert_eq!(found.proving, vec![[1; 32]]);
        let ev = vec![TextEvidence {
            channel_id: 10,
            message_id: 1,
            author_id: 2,
            occurred_at_ms: 1,
            text: digest,
        }];
        assert!(detector.match_still_proving(
            1,
            2,
            proof(token, &found.messages, &ev, &policy, now)
        ));
        let cleared = super::tests::policy();
        assert!(!detector.match_still_proving(
            1,
            2,
            proof(token, &found.messages, &ev, &cleared, now)
        ));
        detector.invalidate(1, 10, 1);
        assert!(!detector.match_still_proving(
            1,
            2,
            proof(token, &found.messages, &ev, &policy, now)
        ));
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
        log_delay: Duration,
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
        if !log_delay.is_zero() || purge {
            crate::db::upsert_log_channel(&app.db, 1, "automod_delete", 998)
                .await
                .unwrap();
        }
        if purge {
            for event in ["message_delete", "message_bulk_delete"] {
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
                                if path.ends_with("/channels/998/messages") {
                                    if !log_delay.is_zero() {
                                        std::thread::sleep(log_delay);
                                    }
                                    if purge {
                                        server_cleanup.lock().push(
                                            serde_json::from_str::<serde_json::Value>(body)
                                                .unwrap(),
                                        );
                                    }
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
        if deletes > 0 && log_delay.is_zero() {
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
            image_dispatch_race_case(&core, row, Duration::ZERO).await;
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

    #[tokio::test]
    async fn repeated_image_enforcement_survives_slow_automod_log_post() {
        let core = crate::logging::CoreTemplate::new();
        image_dispatch_race_case(
            &core,
            (
                false,
                DispatchChange::OwnDeleteEcho,
                "GET",
                "/members/99",
                3,
                1,
            ),
            Duration::from_millis(1200),
        )
        .await;
    }

    fn known_bad_delete_fixture(limits: Limits) -> (Detector, Instant, Policy, OwnDelete) {
        let detector = fixture_detector(limits);
        let now = fixture_epoch();
        let policy = known_bad_policy();
        detector.admit(
            TEST_SUBJECT,
            post(10, 100, now, &[1]),
            (0, 0),
            &policy,
            now,
            false,
        );
        let deleted = detector.begin_delete(1, 2, (0, 0), 100, 10).unwrap();
        (detector, now, policy, deleted)
    }

    fn receipt_proving(d: &Detector, policy: &Policy, now: Instant, deleted: &OwnDelete) -> bool {
        let messages = [(100, 10)];
        let ev = evidence(&messages, 2, &[1]);
        d.enforcement_still_proving(
            1,
            2,
            proof((0, 0), &messages, &ev, policy, now),
            std::slice::from_ref(deleted),
        )
    }

    #[test]
    fn own_delete_receipt_revocation_config_change_and_eviction() {
        // Author and guild invalidation revoke receipts regardless of echo order or retained posts.
        for guild_wide in [false, true] {
            for echo_first in [false, true] {
                for retain_live_post in [false, true] {
                    let (d, now, policy, mut deleted) = known_bad_delete_fixture(Limits::default());
                    if retain_live_post {
                        d.admit(
                            TEST_SUBJECT,
                            post(11, 101, now, &[2]),
                            (0, 0),
                            &policy,
                            now,
                            false,
                        );
                    }
                    deleted.finish(true);
                    if echo_first {
                        d.deleted(1, 100, 10);
                    }
                    assert!(receipt_proving(&d, &policy, now, &deleted));
                    d.invalidate_author(1, 3);
                    d.invalidate_guild(2);
                    assert!(receipt_proving(&d, &policy, now, &deleted));
                    if guild_wide {
                        d.invalidate_guild(1);
                    } else {
                        d.invalidate_author(1, 2);
                    }
                    d.deleted(1, 100, 10);
                    assert!(!receipt_proving(&d, &policy, now, &deleted));
                    assert!(matches!(
                        admit_post(
                            &d,
                            TEST_SUBJECT,
                            post(12, 102, now, &[1]),
                            (0, 0),
                            &policy,
                            now,
                            false
                        ),
                        AdmitOutcome::Matched(_)
                    ));
                    assert!(!receipt_proving(&d, &policy, now, &deleted));
                    assert_eq!(d.author_of(1, 100, 10), None);
                }
            }
        }

        // Config token change permanently revokes old receipts even if the token reverts.
        let (d, now, policy, mut deleted) = known_bad_delete_fixture(Limits::default());
        deleted.finish(true);
        d.deleted(1, 100, 10);
        for (id, token) in [(11, (1, 1)), (12, (0, 0))] {
            assert!(matches!(
                admit_post(
                    &d,
                    TEST_SUBJECT,
                    post(id, 101, now, &[1]),
                    token,
                    &policy,
                    now,
                    false
                ),
                AdmitOutcome::Matched(_)
            ));
            d.deleted(1, 101, id);
            assert!(!receipt_proving(&d, &policy, now, &deleted));
        }

        // Tombstone eviction fails closed.
        let (d, now, policy, mut deleted) = known_bad_delete_fixture(Limits {
            max_authors_per_guild: 1,
            ..Limits::default()
        });
        deleted.finish(true);
        d.deleted(1, 100, 10);
        assert!(matches!(
            admit_post(
                &d,
                AdmitSubject {
                    guild: 1,
                    author: 3
                },
                post(11, 101, now, &[1]),
                (0, 0),
                &policy,
                now,
                false,
            ),
            AdmitOutcome::Matched(_)
        ));
        d.deleted(1, 101, 11);
        assert!(!receipt_proving(&d, &policy, now, &deleted));
        assert_eq!(d.author_of(1, 100, 10), None);
    }

    #[test]
    fn own_delete_proof_requires_success_window_and_unedited_observation() {
        let (d, now, policy, mut deleted) = known_bad_delete_fixture(Limits::default());
        d.deleted(1, 100, 10);
        assert!(!receipt_proving(&d, &policy, now, &deleted));
        deleted.finish(false);
        assert!(!receipt_proving(&d, &policy, now, &deleted));
        deleted.finish(true);
        assert!(receipt_proving(&d, &policy, now, &deleted));
        assert!(!receipt_proving(
            &d,
            &policy,
            now + Duration::from_secs(policy.window_secs),
            &deleted
        ));
        assert_eq!(d.author_of(1, 100, 10), None);
        let messages = [(100, 10)];
        let ev = evidence(&messages, 2, &[1]);
        assert!(!d.match_still_proving(1, 2, proof((0, 0), &messages, &ev, &policy, now)));

        // Attachment edit before echo revokes the original proof.
        let (d, now, policy, mut deleted) = known_bad_delete_fixture(Limits::default());
        assert!(matches!(
            d.admit(
                TEST_SUBJECT,
                post(10, 100, now, &[2, 3]),
                (0, 0),
                &policy,
                now,
                true
            ),
            AdmitOutcome::Matched(_)
        ));
        d.deleted(1, 100, 10);
        deleted.finish(true);
        assert!(!receipt_proving(&d, &policy, now, &deleted));
    }

    #[test]
    fn known_bad_hashes_never_match_missing_or_different_data() {
        let now = fixture_epoch();
        let p = known_bad_policy();
        let mut missing = post(1, 10, now, &[1]);
        missing.hashes = None;
        assert_eq!(common_images(&[&missing], &p, 100_000), Ok(None));
        let other = post(2, 11, now, &[2]);
        assert_eq!(common_images(&[&other], &p, 100_000), Ok(None));
        let extra = post(3, 12, now, &[2, 1]);
        let found = common_images(&[&extra], &p, 100_000).unwrap().unwrap();
        assert_eq!(found.proving, vec![[1; 32]]);
        assert!(match_reason(&found, &p).contains("known-bad"));
        assert!(common_images(&[&extra], &p, 0).is_err());
        assert_eq!(common_images(&[&extra], &policy(), 100_000), Ok(None));
        assert!(jmodguard::image_spam::parse_hash("").is_none());
        assert!(jmodguard::image_spam::parse_hash("unknown").is_none());
    }

    #[test]
    fn incomplete_analysis_warn_includes_gate_without_urls() {
        let log = CapturedLog::default();
        let cases = [
            (
                AnalysisGate::ProcessBudget {
                    requests: 119,
                    request_limit: 120,
                    bytes: 1,
                    byte_limit: 64,
                },
                "process_budget",
                "process",
                Some("119"),
            ),
            (
                AnalysisGate::GuildBudget {
                    requests: 7,
                    request_limit: 40,
                },
                "guild_budget",
                "guild",
                None,
            ),
            (
                AnalysisGate::AuthorBudget {
                    requests: 3,
                    request_limit: 20,
                },
                "author_budget",
                "author",
                None,
            ),
            (
                AnalysisGate::ComparisonSteps { steps: 99 },
                "comparison_steps",
                "job",
                Some("99"),
            ),
        ];
        tracing::dispatcher::with_default(&log.dispatch(), || {
            for (gate, _, _, _) in &cases {
                warn_incomplete_analysis(gate, 1, 2);
            }
        });
        let output = log.text();
        for (_, gate_name, expected_scope, extra) in cases {
            let line = output
                .lines()
                .find(|line| line.contains(gate_name))
                .unwrap_or_else(|| panic!("missing {gate_name} warning in {output}"));
            for scope in ["process", "guild", "author", "job"] {
                assert_eq!(
                    line.contains(&format!("scope=\"{scope}\"")),
                    scope == expected_scope,
                    "{line}"
                );
            }
            if let Some(needle) = extra {
                assert!(line.contains(needle), "{line}");
            }
        }
        assert!(!output.contains("cdn.discordapp.com"));
        assert!(!output.contains("http://"));
    }

    struct LoopbackState {
        hits: std::sync::atomic::AtomicUsize,
        retry0: std::sync::atomic::AtomicUsize,
        retry1: std::sync::atomic::AtomicUsize,
        concurrent: tokio::sync::Barrier,
        concurrent_retries: std::sync::atomic::AtomicUsize,
        first_response_gate: Mutex<Option<Arc<tokio::sync::Barrier>>>,
        body_read_hits: std::sync::atomic::AtomicUsize,
        body_read_retry_hits: std::sync::atomic::AtomicUsize,
    }

    struct LoopbackFixture {
        state: Arc<LoopbackState>,
        task: tokio::task::JoinHandle<()>,
        addr: std::net::SocketAddr,
        body_read_task: tokio::task::JoinHandle<()>,
        body_read_addr: std::net::SocketAddr,
    }

    impl LoopbackFixture {
        fn start() -> Self {
            use hyper::{
                Body, Response, Server,
                service::{make_service_fn, service_fn},
            };
            use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            use tokio::net::TcpListener;

            let state = Arc::new(LoopbackState {
                hits: AtomicUsize::new(0),
                retry0: AtomicUsize::new(0),
                retry1: AtomicUsize::new(0),
                concurrent: tokio::sync::Barrier::new(2),
                concurrent_retries: AtomicUsize::new(0),
                first_response_gate: Mutex::new(None),
                body_read_hits: AtomicUsize::new(0),
                body_read_retry_hits: AtomicUsize::new(0),
            });

            let body_read_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let body_read_addr = body_read_listener.local_addr().unwrap();
            body_read_listener.set_nonblocking(true).unwrap();
            let body_state = Arc::clone(&state);
            let body_read_task = tokio::spawn(async move {
                let listener = TcpListener::from_std(body_read_listener).unwrap();
                while let Ok((mut stream, _)) = listener.accept().await {
                    let s = Arc::clone(&body_state);
                    tokio::spawn(async move {
                        s.body_read_hits.fetch_add(1, SeqCst);
                        let mut buf = [0u8; 4096];
                        let _ = stream.read(&mut buf).await;
                        let request = String::from_utf8_lossy(&buf);
                        if request.contains("partial") || request.contains("pending") {
                            if request.contains("retry")
                                && s.body_read_retry_hits.fetch_add(1, SeqCst) == 0
                            {
                                let _ = stream
                                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nab")
                                    .await;
                                let _ = stream.shutdown().await;
                                return;
                            }
                            let _ = stream
                                .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n8\r\nabcdefgh\r\n")
                                .await;
                            tokio::time::sleep(if request.contains("pending") {
                                Duration::from_secs(2)
                            } else {
                                Duration::from_millis(50)
                            })
                            .await;
                            if request.contains("cap") {
                                let _ = stream.write_all(b"1\r\ni\r\n0\r\n\r\n").await;
                            }
                        } else {
                            let _ = stream
                                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\nab")
                                .await;
                        }
                        let _ = stream.shutdown().await;
                    });
                }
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
                                    let gate = s.first_response_gate.lock().take();
                                    if let Some(gate) = gate {
                                        gate.wait().await;
                                        gate.wait().await;
                                    }
                                    let response = match path.as_str() {
                                        "/too_many" => Response::builder()
                                            .status(429)
                                            .body(Body::empty())
                                            .unwrap(),
                                        "/redirect" => Response::builder()
                                            .status(302)
                                            .header("location", "/ok")
                                            .body(Body::empty())
                                            .unwrap(),
                                        "/encoding" => Response::builder()
                                            .header("content-encoding", "gzip")
                                            .body(Body::from("abc"))
                                            .unwrap(),
                                        "/slow" => {
                                            tokio::time::sleep(Duration::from_secs(2)).await;
                                            Response::new(Body::from("abc"))
                                        }
                                        "/concurrent_long" => {
                                            s.concurrent.wait().await;
                                            Response::new(Body::from("abcdefgh"))
                                        }
                                        "/concurrent_retry" => {
                                            let body =
                                                if s.concurrent_retries.fetch_add(1, SeqCst) < 2 {
                                                    "ab"
                                                } else {
                                                    "abcde"
                                                };
                                            s.concurrent.wait().await;
                                            Response::new(Body::from(body))
                                        }
                                        "/short" => Response::new(Body::from("ab")),
                                        "/long" => Response::new(Body::from("abcd")),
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
                                        "/hash2" => Response::new(Body::from("ccc")),
                                        "/hash3" => Response::new(Body::from("ddd")),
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
            Self {
                state,
                task,
                addr,
                body_read_task,
                body_read_addr,
            }
        }

        fn reset_counters(&self) {
            use std::sync::atomic::Ordering::SeqCst;
            self.state.hits.store(0, SeqCst);
            self.state.retry0.store(0, SeqCst);
            self.state.retry1.store(0, SeqCst);
            self.state.concurrent_retries.store(0, SeqCst);
            self.state.body_read_hits.store(0, SeqCst);
            self.state.body_read_retry_hits.store(0, SeqCst);
            *self.state.first_response_gate.lock() = None;
        }

        fn set_first_response_gate(&self, gate: Arc<tokio::sync::Barrier>) {
            *self.state.first_response_gate.lock() = Some(gate);
        }

        fn url(&self, path: &str) -> String {
            format!("http://{}{}", self.addr, path)
        }

        fn body_read_url(&self) -> String {
            format!("http://{}/", self.body_read_addr)
        }

        fn hit_count(&self) -> usize {
            self.state.hits.load(std::sync::atomic::Ordering::SeqCst)
        }

        fn body_read_hit_count(&self) -> usize {
            self.state
                .body_read_hits
                .load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    impl Drop for LoopbackFixture {
        fn drop(&mut self) {
            self.task.abort();
            self.body_read_task.abort();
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

    fn admit_unhashed_job(d: &Detector, token: (u64, u64), policy: &Policy, now: Instant) -> Job {
        let mut job = admit_three_channel_job(d, token, policy, now);
        clear_stored_hashes(d);
        clear_hashes(&mut job.posts);
        job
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

    fn rewrite_job_downloads_shared_pair(job: &mut Job, fixture: &LoopbackFixture) {
        rewrite_job_downloads_pair(job, fixture, 3, "/hash0", "/hash1");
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

    async fn run_incomplete_gate_case(
        tpl: &RunJobTemplate,
        ctx: &Context,
        limits: Limits,
        uri: &str,
        file_size: u64,
        evidence: &str,
    ) -> BTreeMap<String, String> {
        let (app, policy, token) = tpl.open_app(limits).await;
        let now = app.image_spam.freeze_clock();
        let mut job = admit_three_channel_job(&app.image_spam, token, &policy, now);
        clear_stored_hashes(&app.image_spam);
        rewrite_job_downloads(&mut job, uri, file_size);
        let vars = run_job_capture_automod(&app, ctx, job, policy, 102).await;
        assert_incomplete_automod(&vars, evidence);
        vars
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

    #[tokio::test]
    async fn run_job_notice_budget_gates() {
        let tpl = RunJobTemplate::new().await;
        let ctx = job_context().await;
        for (limits, hashed, evidence) in [
            (
                Limits {
                    requests_per_minute: 5,
                    requests_per_guild_minute: 100,
                    requests_per_author_minute: 100,
                    ..Limits::default()
                },
                false,
                "Stopped at the process budget",
            ),
            (
                Limits {
                    requests_per_minute: 100,
                    requests_per_guild_minute: 5,
                    requests_per_author_minute: 100,
                    ..Limits::default()
                },
                false,
                "Stopped at the guild request budget",
            ),
            (
                budget_miss_limits(),
                false,
                "Stopped at the author request budget",
            ),
            (
                Limits {
                    comparison_steps: 1,
                    ..Limits::default()
                },
                true,
                "Stopped at the comparison step budget",
            ),
        ] {
            let (app, policy, token) = tpl.open_app(limits).await;
            let now = app.image_spam.freeze_clock();
            let job = if hashed {
                let mut job = admit_three_channel_job(&app.image_spam, token, &policy, now);
                for post in &mut job.posts {
                    post.hashes = Some(vec![[1; 32], [2; 32]]);
                }
                job
            } else {
                admit_unhashed_job(&app.image_spam, token, &policy, now)
            };
            let vars = run_job_capture_automod(&app, &ctx, job, policy, 102).await;
            assert_incomplete_automod(&vars, evidence);
        }
    }

    #[test]
    fn run_job_notice_download_gates() {
        let body_read_evidence = "Stopped because the response body could not be read.";
        let logs = with_captured_logs(async {
            let tpl = RunJobTemplate::new().await;
            let ctx = job_context().await;
            let fixture = LoopbackFixture::start();
            for (limits, uri, expected_hits, evidence) in [
                (
                    Limits::default(),
                    fixture.url("/too_many"),
                    Some(1),
                    "Stopped at HTTP status 429.",
                ),
                (
                    Limits::default(),
                    fixture.url("/redirect"),
                    Some(1),
                    "Stopped at HTTP status 302.",
                ),
                (
                    Limits::default(),
                    fixture.url("/encoding"),
                    None,
                    "Stopped because the response was content-encoded.",
                ),
                (
                    Limits {
                        timeout_secs: 1,
                        ..Limits::default()
                    },
                    fixture.url("/slow"),
                    None,
                    "Stopped at the 1s download deadline",
                ),
                (
                    Limits::default(),
                    "http://127.0.0.1:1/unreachable".into(),
                    None,
                    "Stopped because the download failed before a response.",
                ),
                (
                    Limits {
                        max_file_bytes: 3,
                        ..Limits::default()
                    },
                    fixture.url("/long"),
                    Some(1),
                    "Stopped because the body length did not match the declared size",
                ),
            ] {
                let before = fixture.hit_count();
                run_incomplete_gate_case(&tpl, &ctx, limits, &uri, 3, evidence).await;
                if let Some(delta) = expected_hits {
                    assert_eq!(fixture.hit_count(), before + delta, "{uri}");
                }
            }

            let vars = run_incomplete_gate_case(
                &tpl,
                &ctx,
                Limits::default(),
                &fixture.body_read_url(),
                3,
                body_read_evidence,
            )
            .await;
            let notice = automod_notice(&vars);
            assert!(notice.contains(body_read_evidence), "{notice}");
            assert!(!notice.contains("before a response"), "{notice}");
            assert_eq!(fixture.body_read_hit_count(), 1);
        });

        assert!(logs.contains("declared_size=3"), "{logs}");
        assert!(logs.contains("received_size=4"), "{logs}");
        assert!(logs.contains("size_mismatch"), "{logs}");
        let warning = logs
            .lines()
            .find(|line| line.contains("body_read"))
            .unwrap_or_else(|| panic!("missing body_read warning in log output: {logs}"));
        assert!(warning.contains(body_read_evidence), "{warning}");
        assert!(!warning.contains("before a response"), "{warning}");
        assert!(!warning.contains("127.0.0.1"), "{warning}");
        assert!(!warning.contains("sha256"), "{warning}");
        assert!(!logs.contains("http://"), "{logs}");
    }

    #[test]
    fn concurrent_exact_streams_cannot_hash_against_the_same_spare_bytes() {
        for retry in [false, true] {
            let logs = with_captured_logs(async {
                let fixture = LoopbackFixture::start();
                let detector = fixture_detector(Limits {
                    bytes_per_minute: 41,
                    ..Limits::default()
                });
                let policy = policy();
                let now = detector.freeze_clock();
                let mut job = admit_three_channel_job(&detector, (0, 0), &policy, now);
                clear_stored_hashes(&detector);
                rewrite_job_downloads(
                    &mut job,
                    &fixture.url(if retry {
                        "/concurrent_retry"
                    } else {
                        "/concurrent_long"
                    }),
                    3,
                );
                // Two overlapping real reservations leave five spare process bytes.
                assert!(matches!(
                    detector.reserve(&mut job, &policy, now),
                    ReserveOutcome::Ok
                ));
                assert!(matches!(
                    detector.reserve(&mut job, &policy, now),
                    ReserveOutcome::Ok
                ));
                assert_eq!(detector.process_budget_bytes(), 36);
                let account = DownloadAccount {
                    guild: 1,
                    author: 2,
                    token: (0, 0),
                };
                let file = &job.posts[0].files[0];
                let (a, b) = tokio::time::timeout(Duration::from_secs(2), async {
                    tokio::join!(
                        hash_for_exact_check(&detector, account, file, Duration::from_secs(1)),
                        hash_for_exact_check(&detector, account, file, Duration::from_secs(1)),
                    )
                })
                .await
                .expect("both synchronized responses must finish");
                assert_eq!(usize::from(a.is_ok()) + usize::from(b.is_ok()), 1);
                assert_eq!(detector.process_budget_bytes(), 41);
                assert_eq!(fixture.hit_count(), if retry { 4 } else { 2 });
            });
            assert_eq!(
                logs.matches("hashed a completed body").count(),
                1,
                "only exclusively admitted bytes may reach hashing; retry={retry}: {logs}"
            );
        }
    }

    #[tokio::test]
    async fn partial_exact_streams_keep_bytes_charged_after_failure_or_drop() {
        let fixture = LoopbackFixture::start();
        let policy = policy();
        for retry in [false, true] {
            for ending in ["body_read", "cap", "timeout", "cancel"] {
                fixture.reset_counters();
                let detector = fixture_detector(Limits {
                    bytes_per_minute: 30,
                    max_file_bytes: 8,
                    ..Limits::default()
                });
                let now = detector.freeze_clock();
                let mut job = admit_three_channel_job(&detector, (0, 0), &policy, now);
                clear_stored_hashes(&detector);
                let path = match ending {
                    "body_read" => "partial",
                    "cap" => "partial-cap",
                    _ => "pending",
                };
                let uri = format!(
                    "http://{}/{}{}",
                    fixture.body_read_addr,
                    if retry { "retry-" } else { "" },
                    path
                );
                rewrite_job_downloads(&mut job, &uri, 3);
                assert!(matches!(
                    detector.reserve(&mut job, &policy, now),
                    ReserveOutcome::Ok
                ));
                let account = DownloadAccount {
                    guild: 1,
                    author: 2,
                    token: (0, 0),
                };
                let file = &job.posts[0].files[0];
                let timeout = if ending == "timeout" {
                    Duration::from_millis(100)
                } else {
                    Duration::from_secs(1)
                };
                let download = hash_for_exact_check(&detector, account, file, timeout);
                if ending == "cancel" {
                    assert!(
                        tokio::time::timeout(Duration::from_millis(100), download)
                            .await
                            .is_err()
                    );
                } else {
                    let expected = match ending {
                        "timeout" => DownloadError::Timeout,
                        "cap" => DownloadError::SizeMismatch {
                            declared: 3,
                            received: 9,
                            kind: jmodguard::image_spam::SizeMismatchKind::Rejected,
                        },
                        _ => DownloadError::BodyRead,
                    };
                    assert!(matches!(
                        download.await,
                        Err(ExactCheckFailure::Download(error)) if error == expected
                    ));
                }
                assert_eq!(fixture.body_read_hit_count(), if retry { 2 } else { 1 });
                assert_eq!(
                    detector.process_budget_requests(),
                    if retry { 7 } else { 6 }
                );
                assert_eq!(
                    detector.process_budget_bytes(),
                    if retry { 26 } else { 23 },
                    "admitted eight-byte chunk must stay charged: retry={retry}, ending={ending}"
                );
            }
        }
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

    async fn run_job_current_budget_window_case(
        tpl: &RunJobTemplate,
        ctx: &Context,
        fixture: &LoopbackFixture,
        scope: &str,
    ) {
        fixture.reset_counters();
        let gate = Arc::new(tokio::sync::Barrier::new(2));
        fixture.set_first_response_gate(Arc::clone(&gate));
        let (app, policy, token) = tpl
            .open_app(Limits {
                requests_per_minute: if scope == "process" { 6 } else { 100 },
                requests_per_guild_minute: if scope == "guild" { 6 } else { 100 },
                requests_per_author_minute: if scope == "author" { 6 } else { 100 },
                bytes_per_minute: if scope == "bytes" { 18 } else { 1000 },
                ..Limits::default()
            })
            .await;
        let now = Instant::now();
        let mut job = admit_three_channel_job(&app.image_spam, token, &policy, now);
        clear_stored_hashes(&app.image_spam);
        match scope {
            "bytes" | "extra-retention" => {
                rewrite_job_downloads_pair(&mut job, fixture, 3, "/long0", "/long1");
            }
            "retry-retention" => {
                rewrite_job_downloads_pair(&mut job, fixture, 3, "/retry0", "/retry1");
            }
            _ => rewrite_job_downloads(&mut job, &fixture.url("/short"), 3),
        }
        app.image_spam.state.lock().budget.start = now - Duration::from_secs(60);
        let expire_after_reservation = async {
            gate.wait().await;
            {
                let mut state = app.image_spam.state.lock();
                assert_eq!((state.budget.requests, state.budget.bytes), (6, 18));
                let reserved_at = state.budget.start;
                assert!(reserved_at >= now);
                // Model expiry during the real HTTP await.
                let start = reserved_at - Duration::from_secs(60) + Duration::from_nanos(1);
                assert!(Instant::now() > reserved_at + Duration::from_nanos(1));
                state.budget.start = start;
                let guild = state.guilds.get_mut(&1).unwrap();
                guild.budget.start = start;
                guild.authors.get_mut(&2).unwrap().budget.start = start;
            }
            gate.wait().await;
        };
        let (vars, ()) = tokio::time::timeout(Duration::from_secs(15), async {
            tokio::join!(
                run_job_capture_automod(&app, ctx, job, policy, 102),
                expire_after_reservation
            )
        })
        .await
        .expect("the first HTTP response must be released and the job must finish");
        let (gets, expected_requests, expected_bytes) = match scope {
            "bytes" | "extra-retention" => (6, 0, 6),
            "retry-retention" => (8, 2, 6),
            _ => (2, 1, 2),
        };
        assert_eq!(fixture.hit_count(), gets, "{scope}: actual HTTP requests");
        if gets == 2 {
            assert_incomplete_automod(
                &vars,
                "Stopped because the body length did not match the declared size",
            );
        } else {
            let digest = if scope == "retry-retention" {
                "9834876dcfb05cb167a5c24953eba58c4ac89b1adf57f28f2f9d09af107ee8f0"
            } else {
                "61be55a8e2f6b4e172338bddf184d6dbee29c98853e0a0485ecee7f27b9af0b4"
            };
            assert_verified_automod(&vars, &[digest]);
        }
        let budget_gate = {
            let mut state = app.image_spam.state.lock();
            state.budget.reset(Instant::now());
            Detector::process_budget_gate_locked(&state.budget, &app.image_spam.limits)
        };
        let AnalysisGate::ProcessBudget {
            requests, bytes, ..
        } = budget_gate
        else {
            unreachable!()
        };
        assert_eq!(
            (requests, bytes),
            (expected_requests, expected_bytes),
            "{scope}: newly admitted charges must survive current-window read"
        );
        assert_eq!(app.image_spam.guild_budget_requests(1), expected_requests);
        assert_eq!(
            app.image_spam.author_budget_requests(1, 2),
            expected_requests
        );
    }

    #[tokio::test]
    async fn run_job_current_budget_window_cases() {
        let tpl = RunJobTemplate::new().await;
        let ctx = job_context().await;
        let fixture = LoopbackFixture::start();
        for scope in [
            "process",
            "guild",
            "author",
            "bytes",
            "retry-retention",
            "extra-retention",
        ] {
            run_job_current_budget_window_case(&tpl, &ctx, &fixture, scope).await;
        }
    }

    #[test]
    fn run_job_download_stops_at_budget_caps() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (tpl, ctx, fixture) = rt.block_on(async {
            (
                RunJobTemplate::new().await,
                job_context().await,
                LoopbackFixture::start(),
            )
        });
        for (limits, paths, evidence, must_log, forbid_logs) in [
            (
                Limits {
                    requests_per_minute: 6,
                    requests_per_guild_minute: 6,
                    requests_per_author_minute: 6,
                    ..Limits::default()
                },
                ("/short", "/short"),
                "Stopped at the process budget",
                "process_budget",
                &["http://"][..],
            ),
            (
                Limits {
                    requests_per_minute: 100,
                    requests_per_guild_minute: 6,
                    requests_per_author_minute: 100,
                    ..Limits::default()
                },
                ("/short", "/short"),
                "Stopped at the guild request budget",
                "guild_budget",
                &["http://"],
            ),
            (
                Limits {
                    requests_per_minute: 100,
                    requests_per_guild_minute: 100,
                    requests_per_author_minute: 6,
                    ..Limits::default()
                },
                ("/short", "/short"),
                "Stopped at the author request budget",
                "author_budget",
                &["http://"],
            ),
            (
                Limits {
                    bytes_per_minute: 18,
                    ..Limits::default()
                },
                ("/long0", "/long1"),
                "Stopped at the process budget (6/120 requests, 18/18 bytes).",
                "process_budget",
                &["received_size=4", "process request budget", "http://"],
            ),
        ] {
            let log = CapturedLog::default();
            tracing::dispatcher::with_default(&log.dispatch(), || {
                rt.block_on(async {
                    fixture.reset_counters();
                    let (app, policy, token) = tpl.open_app(limits).await;
                    let now = app.image_spam.freeze_clock();
                    let mut job = admit_three_channel_job(&app.image_spam, token, &policy, now);
                    clear_stored_hashes(&app.image_spam);
                    rewrite_job_downloads_pair(&mut job, &fixture, 3, paths.0, paths.1);
                    let vars = run_job_capture_automod(&app, &ctx, job, policy, 102).await;
                    assert_eq!(fixture.hit_count(), 1);
                    assert_eq!(app.image_spam.process_budget_requests(), 6);
                    assert_eq!(app.image_spam.guild_budget_requests(1), 6);
                    assert_eq!(app.image_spam.author_budget_requests(1, 2), 6);
                    assert_eq!(app.image_spam.process_budget_bytes(), 18);
                    assert_incomplete_automod(&vars, evidence);
                    assert!(!automod_notice(&vars).contains(
                        "61be55a8e2f6b4e172338bddf184d6dbee29c98853e0a0485ecee7f27b9af0b4"
                    ));
                });
            });
            let logs = log.text();
            assert!(logs.contains(must_log), "{logs}");
            for needle in forbid_logs {
                assert!(!logs.contains(needle), "unexpected {needle}: {logs}");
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

    #[test]
    fn suppressed_repeat_logs_without_a_second_automod_notice() {
        let capture = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let output = with_captured_logs(async {
            let tpl = RunJobTemplate::new().await;
            let (app, policy, token) = tpl.open_app(budget_miss_limits()).await;
            let now = app.image_spam.freeze_clock();
            let first = admit_unhashed_job(&app.image_spam, token, &policy, now);
            let ctx = job_context().await;
            crate::logging::with_automod_vars_capture(Arc::clone(&capture), async {
                let permit = app.image_spam.try_acquire_job_slot();
                run_job(&app, &ctx, first, policy.clone(), 102, permit).await;
                let mut second =
                    admit_channel_with_token(&app.image_spam, 13, 103, now, token, &policy)
                        .expect("incomplete window still starts a job");
                clear_hashes(&mut second.posts);
                let permit = app.image_spam.try_acquire_job_slot();
                run_job(&app, &ctx, second, policy, 103, permit).await;
            })
            .await;
        });
        let notices = capture.lock().clone();
        assert_eq!(notices.len(), 1, "a suppressed repeat must not emit again");
        assert_incomplete_automod(&notices[0], "Stopped at the author request budget");
        assert_eq!(output.matches("author_budget").count(), 2, "{output}");
        assert!(
            !output.contains("cdn.discordapp.com")
                && !output.contains("http://")
                && !output.contains("sha256"),
            "{output}"
        );
    }

    #[test]
    fn complete_hash_writeback_preserves_stored_hashes_and_respects_windows() {
        let now = fixture_epoch();
        let p = policy();
        let finish = |d: &Detector, j, failed| d.complete(j, &p, failed, transport_gate(), now);

        // Non-match complete stores Some; failed jobs with None preserve stored Some and update Some.
        for second_hash in [None, Some(vec![[9; 32]])] {
            let d = fixture_detector(Limits::default());
            assert!(admit(&d, 10, 100, now).is_none());
            assert!(matches!(
                admit_post(
                    &d,
                    TEST_SUBJECT,
                    post(11, 101, now, &[1, 2]),
                    (0, 0),
                    &p,
                    now,
                    false
                ),
                AdmitOutcome::Admitted
            ));
            let stored = bucket_posts(&d)[0].hashes.clone().expect("stored hashes");
            assert_eq!(
                finish(&d, job_with_hashes(&d, |_| Some(stored.clone())), false),
                CompleteOutcome::Dropped
            );
            assert!(!bucket_is_incomplete(&d, 2));
            let failed = job_with_hashes(&d, |i| if i == 0 { None } else { second_hash.clone() });
            assert_eq!(finish(&d, failed, true), CompleteOutcome::NoMatch);
            let posts = bucket_posts(&d);
            assert_eq!(posts[0].hashes.as_ref(), Some(&stored));
            assert_eq!(
                posts[1].hashes,
                second_hash.or_else(|| Some(stored.clone()))
            );
            assert!(!bucket_is_incomplete(&d, 2));
        }

        // Partial job writes only posts with Some hashes.
        let partial = fixture_detector(Limits::default());
        job(&partial, now);
        clear_stored_hashes(&partial);
        let _ = finish(
            &partial,
            job_with_hashes(&partial, |i| (i == 0).then(|| vec![[7; 32], [8; 32]])),
            true,
        );
        let posts = bucket_posts(&partial);
        assert!(
            posts[0].hashes.is_some() && posts[1].hashes.is_none() && posts[2].hashes.is_none()
        );

        // Stored Some survives unverified None when another post is unhashed; repeat is suppressed.
        let unverified = fixture_detector(Limits::default());
        assert!(admit(&unverified, 10, 100, now).is_none());
        assert!(matches!(
            admit_post(
                &unverified,
                TEST_SUBJECT,
                post(11, 101, now, &[1, 2]),
                (0, 0),
                &p,
                now,
                false
            ),
            AdmitOutcome::Admitted
        ));
        assert_eq!(
            finish(
                &unverified,
                job_with_hashes(&unverified, |_| Some(vec![[4; 32], [5; 32]])),
                false
            ),
            CompleteOutcome::Dropped
        );
        let mut pending = job(&unverified, now);
        mutate_author_bucket(&unverified, 2, |b| {
            b.posts.last_mut().unwrap().hashes = None
        });
        clear_hashes(&mut pending.posts);
        assert!(matches!(
            finish(&unverified, pending, true),
            CompleteOutcome::Report(Report::Unverified(_))
        ));
        assert!(bucket_posts(&unverified)[0].hashes.is_some());
        let mut again = admit(&unverified, 13, 103, now).expect("still in incomplete window");
        clear_hashes(&mut again.posts);
        assert!(matches!(
            finish(&unverified, again, true),
            CompleteOutcome::Suppressed(_)
        ));

        // Verified window blocks late None and different Some writebacks.
        let verified = fixture_detector(Limits::default());
        complete_report(&verified, job(&verified, now), &p, false, now).unwrap();
        let stored = bucket_posts(&verified)[0].hashes.clone().unwrap();
        assert_eq!(
            finish(&verified, job_with_hashes(&verified, |_| None), true),
            CompleteOutcome::Dropped
        );
        assert_eq!(
            finish(
                &verified,
                job_with_hashes(&verified, |_| Some(vec![[9; 32]])),
                false
            ),
            CompleteOutcome::Dropped
        );
        assert_eq!(bucket_posts(&verified)[0].hashes, Some(stored));

        // Budget miss does not notify when live hashes cover all posts, but notifies when one is missing.
        for drop_last_hash in [false, true] {
            let d = fixture_detector(Limits::default());
            for (id, channel, values) in [(10, 100, [1, 2]), (11, 101, [3, 4]), (12, 102, [5, 6])] {
                let _ = admit_post(
                    &d,
                    TEST_SUBJECT,
                    post(id, channel, now, &values),
                    (0, 0),
                    &p,
                    now,
                    false,
                );
            }
            let kept: Vec<_> = bucket_posts(&d)
                .into_iter()
                .map(|post| post.hashes)
                .collect();
            if drop_last_hash {
                mutate_author_bucket(&d, 2, |b| b.posts[2].hashes = None);
            }
            let outcome = finish(&d, job_with_hashes(&d, |_| None), true);
            if drop_last_hash {
                assert!(matches!(
                    outcome,
                    CompleteOutcome::Report(Report::Unverified(_))
                ));
                assert!(bucket_is_incomplete(&d, 2));
                assert_eq!(bucket_posts(&d)[0].hashes, kept[0]);
                assert!(bucket_posts(&d)[2].hashes.is_none());
            } else {
                assert_eq!(outcome, CompleteOutcome::NoMatch);
                assert!(!bucket_is_incomplete(&d, 2));
                assert_eq!(
                    bucket_posts(&d)
                        .into_iter()
                        .map(|post| post.hashes)
                        .collect::<Vec<_>>(),
                    kept
                );
                assert_eq!(
                    finish(&d, job_with_hashes(&d, |_| None), true),
                    CompleteOutcome::NoMatch
                );
            }
        }
    }

    #[test]
    fn parked_watermark_and_incomplete_notice_release() {
        let now = fixture_epoch();
        let p = policy();

        // Incomplete watermark restores blocked flag, reported_until, and suppresses second failure.
        let d = fixture_detector(Limits::default());
        assert!(matches!(
            d.complete(unhashed_job(&d, now), &p, true, transport_gate(), now),
            CompleteOutcome::Report(Report::Unverified(_))
        ));
        let until = bucket_reported_until(&d, 2);
        d.invalidate_author(1, 2);
        assert!(watermark_is_incomplete(&d, 2));
        assert_eq!(
            d.state.lock().guilds[&1].watermarks[&2].reported_until,
            until
        );
        assert!(matches!(
            admit_post(
                &d,
                TEST_SUBJECT,
                post(20, 120, now, &[1, 2]),
                (0, 0),
                &p,
                now,
                false
            ),
            AdmitOutcome::Admitted | AdmitOutcome::Matched(_)
        ));
        assert!(bucket_is_incomplete(&d, 2));
        assert!(admit(&d, 21, 121, now).is_none());
        let mut second = admit(&d, 22, 122, now).expect("job after restore");
        clear_hashes(&mut second.posts);
        clear_stored_hashes(&d);
        assert_eq!(
            d.complete(second, &p, true, transport_gate(), now),
            CompleteOutcome::Suppressed(transport_gate())
        );

        // Pruning past KEEP drops parked watermark and guild.
        d.invalidate_author(1, 2);
        assert!(d.state.lock().guilds[&1].watermarks.contains_key(&2));
        d.prune_at(now + KEEP + Duration::from_secs(1));
        assert!(!d.state.lock().guilds.contains_key(&1));
        assert!(admit(&d, 30, 130, now + KEEP + Duration::from_secs(2)).is_none());

        // Verified watermark stays non-incomplete and blocks admission until retryable release.
        let verified = fixture_detector(Limits::default());
        let window = complete_verified_window(&verified, now);
        let until = bucket_reported_until(&verified, 2);
        verified.release_incomplete_notice(1, 2, window, now + Duration::from_secs(1));
        assert_eq!(bucket_reported_until(&verified, 2), until);
        assert!(!bucket_is_incomplete(&verified, 2));
        verified.invalidate_author(1, 2);
        assert!(!watermark_is_incomplete(&verified, 2));
        assert!(matches!(
            admit_post(
                &verified,
                TEST_SUBJECT,
                post(20, 120, now, &[1, 2]),
                (0, 0),
                &p,
                now,
                false
            ),
            AdmitOutcome::Admitted
        ));
        assert!(!bucket_is_incomplete(&verified, 2));
        assert!(admit(&verified, 21, 121, now).is_none());
        let retry_at = now + Duration::from_secs(1);
        finish_verified_report_window(
            &verified,
            1,
            2,
            window,
            crate::spam_actions::ReportDisposition::Retryable,
            retry_at,
        );
        assert!(admit(&verified, 22, 122, retry_at).is_some());

        // release_incomplete_notice ignores mismatched reservations and clears parked watermarks.
        let release = fixture_detector(Limits::default());
        assert!(matches!(
            release.complete(unhashed_job(&release, now), &p, true, transport_gate(), now),
            CompleteOutcome::Report(Report::Unverified(_))
        ));
        let until = bucket_reported_until(&release, 2);
        release.release_incomplete_notice(
            1,
            2,
            ReportWindow {
                token: (0, 0),
                until: until + Duration::from_secs(1),
            },
            now,
        );
        assert!(bucket_is_incomplete(&release, 2));
        release.invalidate_author(1, 2);
        assert!(watermark_is_incomplete(&release, 2));
        release.release_incomplete_notice(
            1,
            2,
            ReportWindow {
                token: (0, 0),
                until,
            },
            now + Duration::from_secs(1),
        );
        assert!(!watermark_is_incomplete(&release, 2));
        let _ = admit_post(
            &release,
            TEST_SUBJECT,
            post(20, 120, now, &[1, 2]),
            (0, 0),
            &p,
            now + Duration::from_secs(1),
            false,
        );
        assert!(!bucket_is_incomplete(&release, 2));
    }

    #[test]
    fn reserve_budget_accounting_and_stored_hash_reuse() {
        let now = fixture_epoch();
        let p = policy();
        let expired = now - Duration::from_secs(60);

        // Miss does not charge author budget; success followed by failed complete keeps charge.
        let miss = fixture_detector(Limits {
            requests_per_author_minute: 5,
            ..Limits::default()
        });
        let mut j = unhashed_job(&miss, now);
        assert!(matches!(
            miss.reserve(&mut j, &p, now),
            ReserveOutcome::Miss(AnalysisGate::AuthorBudget { .. })
        ));
        assert_eq!(miss.author_budget_requests(1, 2), 0);

        let keep = fixture_detector(Limits {
            requests_per_author_minute: 20,
            ..Limits::default()
        });
        let mut j = unhashed_job(&keep, now);
        assert!(matches!(keep.reserve(&mut j, &p, now), ReserveOutcome::Ok));
        let charged = keep.author_budget_requests(1, 2);
        assert!(charged > 0);
        clear_hashes(&mut j.posts);
        assert!(matches!(
            keep.complete(j, &p, true, transport_gate(), now),
            CompleteOutcome::Report(Report::Unverified(_))
        ));
        assert_eq!(keep.author_budget_requests(1, 2), charged);

        // Reserve miss after expired window reports reset zero counters.
        for process_cap in [false, true] {
            let d = fixture_detector(Limits {
                requests_per_minute: if process_cap { 1 } else { 100 },
                requests_per_guild_minute: 100,
                requests_per_author_minute: if process_cap { 100 } else { 1 },
                ..Limits::default()
            });
            let mut j = unhashed_job(&d, now);
            {
                let mut state = d.state.lock();
                state.budget.requests = 90;
                state.budget.bytes = 12;
                state.budget.start = expired;
                let guild = state.guilds.get_mut(&1).unwrap();
                guild.budget.requests = 70;
                guild.budget.start = expired;
                let author = guild.authors.get_mut(&2).unwrap();
                author.budget.requests = 40;
                author.budget.start = expired;
            }
            let outcome = d.reserve(&mut j, &p, now);
            if process_cap {
                assert!(matches!(
                    outcome,
                    ReserveOutcome::Miss(AnalysisGate::ProcessBudget {
                        requests: 0,
                        bytes: 0,
                        ..
                    })
                ));
            } else {
                assert!(matches!(
                    outcome,
                    ReserveOutcome::Miss(AnalysisGate::AuthorBudget {
                        requests: 0,
                        request_limit: 1
                    })
                ));
            }
        }

        // Reserve skips already-hashed posts in job and hydrates hashes stored since admission.
        let skip = fixture_detector(Limits::default());
        let mut j = job(&skip, now);
        clear_stored_hashes(&skip);
        for (i, post) in j.posts.iter_mut().enumerate() {
            post.hashes = (i == 0).then(|| vec![[1; 32], [2; 32]]);
        }
        assert!(matches!(skip.reserve(&mut j, &p, now), ReserveOutcome::Ok));
        assert_eq!(skip.process_budget_requests(), 4);

        let covered = fixture_detector(Limits {
            requests_per_minute: 2,
            requests_per_guild_minute: 100,
            requests_per_author_minute: 2,
            ..Limits::default()
        });
        let mut stale = job(&covered, now);
        clear_hashes(&mut stale.posts);
        assert!(matches!(
            covered.reserve(&mut stale, &p, now),
            ReserveOutcome::Ok
        ));
        assert!(stale.posts.iter().all(|post| post.hashes.is_some()));
        assert_eq!(covered.author_budget_requests(1, 2), 0);

        for (author_cap, expect_ok) in [(4, true), (3, false)] {
            let d = fixture_detector(Limits {
                requests_per_minute: if expect_ok { 4 } else { 100 },
                requests_per_guild_minute: 100,
                requests_per_author_minute: author_cap,
                ..Limits::default()
            });
            let mut j = job(&d, now);
            mutate_author_bucket(&d, 2, |b| {
                for (i, post) in b.posts.iter_mut().enumerate() {
                    post.hashes = (i == 0).then(|| vec![[1; 32], [2; 32]]);
                }
            });
            clear_hashes(&mut j.posts);
            let outcome = d.reserve(&mut j, &p, now);
            assert!(j.posts[0].hashes.is_some() && j.posts[1].hashes.is_none());
            if expect_ok {
                assert!(matches!(outcome, ReserveOutcome::Ok));
                assert!(j.posts[2].hashes.is_none());
                assert_eq!(d.author_budget_requests(1, 2), 4);
            } else {
                assert!(matches!(
                    outcome,
                    ReserveOutcome::Miss(AnalysisGate::AuthorBudget { .. })
                ));
                assert_eq!(d.author_budget_requests(1, 2), 0);
            }
        }
    }

    #[tokio::test]
    async fn undelivered_and_unconfigured_incomplete_notices_are_not_suppressed() {
        let tpl = RunJobTemplate::new().await;
        let ctx = job_context().await;

        // Undelivered incomplete notice can be retried; delivered notice suppresses repeat.
        let (app, policy, token) = tpl.open_app(budget_miss_limits()).await;
        let now = app.image_spam.freeze_clock();
        let first = admit_unhashed_job(&app.image_spam, token, &policy, now);
        let permit = app.image_spam.try_acquire_job_slot();
        run_job(&app, &ctx, first, policy.clone(), 102, permit).await;
        assert!(!bucket_is_incomplete(&app.image_spam, 2));

        let mut second = admit_channel_with_token(&app.image_spam, 13, 103, now, token, &policy)
            .expect("undelivered window still starts a job");
        clear_stored_hashes(&app.image_spam);
        clear_hashes(&mut second.posts);
        let notices = run_job_capture_all(&app, &ctx, second, policy.clone(), 103).await;
        assert_eq!(notices.len(), 1);
        assert_incomplete_automod(&notices[0], "Stopped at the author request budget");
        assert!(bucket_is_incomplete(&app.image_spam, 2));

        let mut third = admit_channel_with_token(&app.image_spam, 14, 104, now, token, &policy)
            .expect("delivered window still starts a job");
        clear_stored_hashes(&app.image_spam);
        clear_hashes(&mut third.posts);
        assert!(
            run_job_capture_all(&app, &ctx, third, policy, 104)
                .await
                .is_empty()
        );

        // Unconfigured automod channel does not suppress a later configured notice.
        let (app, _, _) = tpl.open_app(budget_miss_limits()).await;
        crate::db::delete_log_channel(&app.db, 1, "automod")
            .await
            .unwrap();
        app.invalidate_configs();
        app.poll_config_version().await.unwrap();
        let cfg = app.configs.get(&app.db, 1).await.unwrap();
        let policy = policy_for_config(&cfg, cfg.rules.get("attachment_flood").unwrap()).unwrap();
        let token = (cfg.version, cfg.durable_version);
        let now = app.image_spam.freeze_clock();
        let first = admit_unhashed_job(&app.image_spam, token, &policy, now);
        assert!(
            run_job_capture_all(&app, &ctx, first, policy, 102)
                .await
                .is_empty()
        );
        assert!(!bucket_is_incomplete(&app.image_spam, 2));

        crate::db::upsert_log_channel(&app.db, 1, "automod", 999)
            .await
            .unwrap();
        app.invalidate_configs();
        app.poll_config_version().await.unwrap();
        let cfg = app.configs.get(&app.db, 1).await.unwrap();
        let policy = policy_for_config(&cfg, cfg.rules.get("attachment_flood").unwrap()).unwrap();
        let token = (cfg.version, cfg.durable_version);
        assert!(admit_channel_with_token(&app.image_spam, 30, 300, now, token, &policy).is_none());
        assert!(admit_channel_with_token(&app.image_spam, 31, 301, now, token, &policy).is_none());
        let mut second = admit_channel_with_token(&app.image_spam, 32, 302, now, token, &policy)
            .expect("channel configured later can still notify");
        clear_stored_hashes(&app.image_spam);
        clear_hashes(&mut second.posts);
        let notices = run_job_capture_all(&app, &ctx, second, policy, 302).await;
        assert_eq!(notices.len(), 1);
        assert_incomplete_automod(&notices[0], "Stopped at the author request budget");
    }

    fn seed_incomplete_notice(d: &Detector, author: u64, token: (u64, u64), now: Instant) {
        let policy = policy();
        let mut pending = None;
        for (id, channel) in [(40, 400), (41, 401), (42, 402)] {
            if let AdmitOutcome::Matched(job) = admit_post(
                d,
                AdmitSubject { guild: 1, author },
                post(id, channel, now, &[1, 2]),
                token,
                &policy,
                now,
                false,
            ) {
                pending = Some(job);
            }
        }
        let mut pending = pending.expect("three channel job");
        clear_hashes(&mut pending.posts);
        clear_stored_hashes_for(d, author);
        assert!(matches!(
            d.complete(pending, &policy, true, transport_gate(), now),
            CompleteOutcome::Report(Report::Unverified(_))
        ));
    }

    #[tokio::test]
    async fn incomplete_window_followup_and_concurrent_verified_delivery() {
        let tpl = RunJobTemplate::new().await;
        let ctx = job_context().await;

        // Follow-up job in an incomplete window can still verify with full SHA-256 notice.
        let fixture = LoopbackFixture::start();
        let (app, policy, token) = tpl.open_app(Limits::default()).await;
        let now = app.image_spam.freeze_clock();
        let mut pending = admit_three_channel_job(&app.image_spam, token, &policy, now);
        clear_stored_hashes(&app.image_spam);
        rewrite_job_downloads(&mut pending, &fixture.url("/too_many"), 3);
        run_job_capture_automod(&app, &ctx, pending, policy.clone(), 102).await;
        let mut followup = admit_channel_with_token(&app.image_spam, 13, 103, now, token, &policy)
            .expect("follow-up job");
        clear_stored_hashes(&app.image_spam);
        rewrite_job_downloads_shared_pair(&mut followup, &fixture);
        let notices = run_job_capture_all(&app, &ctx, followup, policy.clone(), 103).await;
        assert_eq!(notices.len(), 1);
        assert_verified_automod(&notices[0], &["sha256"]);
        let posts = bucket_posts(&app.image_spam);
        assert!(posts.iter().all(|post| post.hashes.is_some()));
        let post_refs: Vec<_> = posts.iter().filter(|p| live(p, &policy, now)).collect();
        let image_match = common_images(&post_refs, &policy, 100_000)
            .expect("compare")
            .expect("proving match after follow-up download");
        assert!(!image_match.proving.is_empty());
        for hash in &image_match.proving {
            let hex: String = hash.iter().map(|byte| format!("{byte:02x}")).collect();
            assert!(notices[0]["content"].contains(&hex), "missing {hex}");
        }

        // Verified match during incomplete delivery cancels stale notice without affecting other authors.
        let (app, policy, token) = tpl.open_app(budget_miss_limits()).await;
        let now = app.image_spam.freeze_clock();
        seed_incomplete_notice(&app.image_spam, 3, token, now);
        let incomplete = admit_unhashed_job(&app.image_spam, token, &policy, now);
        let capture = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let pause = crate::logging::AutomodEmitPause::new();
        let incomplete_handle = {
            let (pause, capture, app, policy) = (
                Arc::clone(&pause),
                Arc::clone(&capture),
                Arc::clone(&app.app),
                policy.clone(),
            );
            tokio::spawn(async move {
                crate::logging::with_automod_vars_capture(capture, async {
                    crate::logging::with_automod_emit_pause(pause, async {
                        let permit = app.image_spam.try_acquire_job_slot();
                        let ctx = job_context().await;
                        run_job(&app, &ctx, incomplete, policy, 102, permit).await;
                    })
                    .await
                })
                .await
            })
        };
        pause.wait_entered().await;
        let verified = Job {
            guild: 1,
            author: 2,
            token,
            posts: bucket_posts(&app.image_spam)
                .into_iter()
                .filter(|post| live(post, &policy, now))
                .map(|mut post| {
                    post.hashes = Some(vec![[1u8; 32], [2u8; 32]]);
                    post
                })
                .collect(),
        };
        crate::logging::with_automod_vars_capture(Arc::clone(&capture), async {
            let permit = app.image_spam.try_acquire_job_slot();
            run_job(&app, &ctx, verified, policy, 102, permit).await;
        })
        .await;
        pause.release();
        incomplete_handle.await.unwrap();
        assert!(bucket_is_incomplete(&app.image_spam, 3));
        assert!(!bucket_is_incomplete(&app.image_spam, 2));
        assert!(now < bucket_reported_until(&app.image_spam, 2));
        let notices = capture.lock().clone();
        assert_eq!(notices.len(), 1, "only the verified notice may be sent");
        assert_verified_automod(&notices[0], &["sha256"]);
    }

    #[derive(Default)]
    struct NoticeSink {
        sent: std::sync::atomic::AtomicUsize,
    }

    #[serenity::async_trait]
    impl crate::logging::LogDelivery for NoticeSink {
        async fn send(
            &self,
            _channel: serenity::model::id::ChannelId,
            _message: serenity::builder::CreateMessage,
        ) -> anyhow::Result<()> {
            self.sent.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
    }

    async fn emit_incomplete_if_current(
        app: &Arc<BotState>,
        sink: &NoticeSink,
        reservation: ReportWindow,
    ) -> crate::logging::Delivery {
        crate::logging::emit_to_if_after_rate_limit(
            app,
            sink,
            GuildId::new(1),
            "automod",
            BTreeMap::new(),
            || app.image_spam.incomplete_notice_current(1, 2, reservation),
        )
        .await
    }

    #[tokio::test]
    async fn edit_and_parked_author_incomplete_notice_delivery() {
        let tpl = RunJobTemplate::new().await;
        let (app, _policy, token) = tpl.open_app(Limits::default()).await;
        app.activation.mark_lock_held(true);
        let now = app.image_spam.freeze_clock();
        seed_incomplete_notice(&app.image_spam, 2, token, now);
        let reservation = ReportWindow {
            token,
            until: bucket_reported_until(&app.image_spam, 2),
        };
        assert!(app.image_spam.incomplete_notice_current(1, 2, reservation));

        // Edit clears an incomplete reservation and drops pending delivery.
        let mut edited = post(40, 400, now, &[9]);
        edited.edited_ms = 1;
        assert!(matches!(
            admit_post(
                &app.image_spam,
                TEST_SUBJECT,
                edited,
                token,
                &policy(),
                now,
                true
            ),
            AdmitOutcome::Admitted | AdmitOutcome::Matched(_)
        ));
        assert!(!bucket_is_incomplete(&app.image_spam, 2));
        assert!(bucket_reported_until(&app.image_spam, 2) <= now);
        assert!(!app.image_spam.incomplete_notice_current(1, 2, reservation));
        let sink = NoticeSink::default();
        assert_eq!(
            emit_incomplete_if_current(&app, &sink, reservation).await,
            crate::logging::Delivery::Dropped
        );
        assert_eq!(sink.sent.load(std::sync::atomic::Ordering::SeqCst), 0);

        // Edit does not clear a verified window.
        let verified = Detector::new_at(Limits::default(), now).unwrap();
        let window = complete_verified_window(&verified, now);
        let until = bucket_reported_until(&verified, 2);
        assert_eq!(until, window.until);
        let mut replacement = post(10, 100, now, &[9]);
        replacement.edited_ms = 1;
        assert!(matches!(
            admit_post(
                &verified,
                TEST_SUBJECT,
                replacement,
                (0, 0),
                &policy(),
                now,
                true
            ),
            AdmitOutcome::Admitted
        ));
        assert!(!bucket_is_incomplete(&verified, 2));
        assert_eq!(bucket_reported_until(&verified, 2), until);

        // Parked author retains incomplete reservation and still delivers.
        let (parked, _, token) = tpl.open_app(Limits::default()).await;
        parked.activation.mark_lock_held(true);
        let now = parked.image_spam.freeze_clock();
        seed_incomplete_notice(&parked.image_spam, 2, token, now);
        let reservation = ReportWindow {
            token,
            until: bucket_reported_until(&parked.image_spam, 2),
        };
        parked.image_spam.invalidate_author(1, 2);
        {
            let state = parked.image_spam.state.lock();
            assert!(!state.guilds[&1].authors.contains_key(&2));
            let watermark = &state.guilds[&1].watermarks[&2];
            assert!(watermark.notice.is_incomplete());
            assert_eq!(
                (watermark.token, watermark.reported_until),
                (reservation.token, reservation.until)
            );
        }
        assert!(
            parked
                .image_spam
                .incomplete_notice_current(1, 2, reservation)
        );
        let sink = NoticeSink::default();
        assert_eq!(
            emit_incomplete_if_current(&parked, &sink, reservation).await,
            crate::logging::Delivery::Sent
        );
        assert_eq!(sink.sent.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(watermark_is_incomplete(&parked.image_spam, 2));
    }

    #[tokio::test]
    async fn late_create_after_delete_is_not_admitted() {
        let core = crate::logging::CoreTemplate::new();
        let temp = TempDb::from_core(&core, "image_late_create");
        let app =
            BotState::new(jmodguard::config::BotProcessConfig::default(), temp.open()).unwrap();
        crate::db::enroll_guild(&app.db, 1, 1)
            .await
            .unwrap()
            .unwrap();
        let cfg = app.configs.get(&app.db, 1).await.unwrap();
        let now = app.image_spam.freeze_clock();
        let received_at = chrono::DateTime::from_timestamp_millis(1_700_000_000_000).unwrap();
        let ctx = job_context().await;
        let author = ctx.cache.current_user().id.get().saturating_add(4).max(4);
        let msg = |channel: u64, message: u64, attachment: u64| {
            let mut m = Message::default();
            m.id = serenity::model::id::MessageId::new(message);
            m.channel_id = serenity::model::id::ChannelId::new(channel);
            m.guild_id = Some(GuildId::new(1));
            m.author.id = serenity::model::id::UserId::new(author);
            m.member = Some(Box::new(
                serde_json::from_value(
                    serde_json::json!({"roles": [], "deaf": false, "mute": false}),
                )
                .unwrap(),
            ));
            m.timestamp =
                serenity::model::timestamp::Timestamp::from_millis(received_at.timestamp_millis())
                    .unwrap();
            m.attachments = vec![serde_json::from_value(serde_json::json!({
                "id": attachment.to_string(),
                "filename": "spam.png",
                "size": 42,
                "url": format!("https://cdn.discordapp.com/attachments/{channel}/{attachment}/spam.png"),
                "proxy_url": "https://media.discordapp.net/attachments/1/2/spam.png",
                "width": 8,
                "height": 8,
                "content_type": "image/png"
            }))
            .unwrap()];
            m
        };
        let captured_revision = app.image_spam.revision();
        app.image_spam.deleted(1, 10, 100);
        observe(
            &app,
            &ctx,
            &cfg,
            &msg(10, 100, 1000),
            now,
            received_at,
            captured_revision,
        );
        assert_eq!(app.image_spam.author_of(1, 10, 100), None);
        observe(
            &app,
            &ctx,
            &cfg,
            &msg(11, 101, 1001),
            now,
            received_at,
            app.image_spam.revision(),
        );
        assert_eq!(app.image_spam.author_of(1, 11, 101), Some(author));
        assert!(
            app.image_spam
                .claim_metadata_match(
                    1,
                    author,
                    (11, 101),
                    (cfg.version, cfg.durable_version),
                    &policy_for_config(&cfg, &cfg.rules["attachment_flood"]).unwrap(),
                    now,
                )
                .is_none(),
            "deleted create must not prove a metadata match"
        );
    }
}
