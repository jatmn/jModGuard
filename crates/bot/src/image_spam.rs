//! Bounded exact-image observations. Punishment uses `spam_actions`, not automod.
use crate::state::{BotState, CachedGuildConfig};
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

const KEEP: Duration = Duration::from_secs(660);
type Key = (u64, u64, u64); // guild/channel/message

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
        index.remove(&(guild, p.channel, p.id));
        *bytes -= p.cost;
        *guild_bytes -= p.cost;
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
#[derive(Clone, Copy)]
struct AdmitSubject {
    guild: u64,
    author: u64,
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
#[derive(Clone, Copy, Debug)]
struct ReportWindow {
    token: (u64, u64),
    until: Instant,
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
                        index.remove(&(*guild, p.channel, p.id));
                        *bytes -= p.cost;
                        g.bytes -= p.cost;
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
            && bucket.token == reservation.token
            && bucket.reported_until == reservation.until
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
        let same = |token: (u64, u64), blocked: bool, until: Instant| {
            token == reservation.token && blocked && until == reservation.until
        };
        if let Some(bucket) = guild_state.authors.get(&author) {
            return same(
                bucket.token,
                bucket.notice.is_incomplete(),
                bucket.reported_until,
            );
        }
        guild_state
            .watermarks
            .get(&author)
            .is_some_and(|watermark| {
                same(
                    watermark.token,
                    watermark.notice.is_incomplete(),
                    watermark.reported_until,
                )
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
        let same_reservation = |token: (u64, u64), blocked: bool, until: Instant| {
            token == reservation.token && blocked && until == reservation.until
        };
        if let Some(bucket) = guild_state.authors.get_mut(&author) {
            if same_reservation(
                bucket.token,
                bucket.notice.is_incomplete(),
                bucket.reported_until,
            ) {
                bucket.notice = WindowOwner::Match;
                bucket.reported_until = now;
            }
            return;
        }
        if let Some(watermark) = guild_state.watermarks.get_mut(&author)
            && same_reservation(
                watermark.token,
                watermark.notice.is_incomplete(),
                watermark.reported_until,
            )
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

fn may_admit(
    rule: &crate::types::RuleDef,
    author: u64,
    channel: u64,
    roles: Option<&[u64]>,
    is_moderator: bool,
) -> bool {
    jmodguard::custom_rules::spam_scope_admits(rule, author, channel, roles, is_moderator)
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
    use std::sync::OnceLock;

    fn fixture_epoch() -> Instant {
        // Instant is opaque. Every fixture timestamp is an explicit offset from this origin.
        static EPOCH: OnceLock<Instant> = OnceLock::new();
        *EPOCH.get_or_init(Instant::now)
    }

    fn fixture_detector(limits: Limits) -> Detector {
        Detector::new_at(limits, fixture_epoch()).unwrap()
    }

    #[test]
    fn images_without_media_type_are_admitted_by_dimensions_and_filename() {
        assert!(is_image_attachment(true, true, None, "image.jpg"));
        assert!(is_image_attachment(true, true, None, "IMAGE.PNG"));
        assert!(is_image_attachment(
            true,
            true,
            Some("image/jpeg"),
            "upload.bin"
        ));
        assert!(is_image_attachment(
            false,
            false,
            Some("image/jpeg"),
            "upload.bin"
        ));
        assert!(!is_image_attachment(
            true,
            true,
            Some("video/mp4"),
            "image.jpg"
        ));
        assert!(!is_image_attachment(true, true, None, "movie.mp4"));
        assert!(!is_image_attachment(false, true, None, "image.jpg"));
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

    fn transport_gate() -> AnalysisGate {
        AnalysisGate::Transport
    }

    fn clear_stored_hashes_for(d: &Detector, author: u64) {
        let mut s = d.state.lock();
        if let Some(bucket) = s
            .guilds
            .get_mut(&1)
            .and_then(|g| g.authors.get_mut(&author))
        {
            for p in &mut bucket.posts {
                p.hashes = None;
            }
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
            files: values
                .iter()
                .enumerate()
                .map(|(i, _)| {
                    Attachment::new(
                        channel,
                        i as u64 + 1,
                        3,
                        &format!(
                            "https://cdn.discordapp.com/attachments/{channel}/{}/a.png",
                            i + 1
                        ),
                        10,
                    )
                    .unwrap()
                })
                .collect(),
            hashes: Some(hashes.into_iter().collect()),
            edited_ms: 0,
        }
    }
    fn admit(d: &Detector, id: u64, channel: u64, at: Instant) -> Option<Job> {
        let mut p = post(id, channel, at, &[1, 2]);
        p.revision = d.revision();
        match d.admit(
            AdmitSubject {
                guild: 1,
                author: 2,
            },
            p,
            (0, 0),
            &policy(),
            at,
            false,
        ) {
            AdmitOutcome::Matched(job) => Some(job),
            _ => None,
        }
    }
    fn job(d: &Detector, at: Instant) -> Job {
        assert!(admit(d, 10, 100, at).is_none());
        assert!(admit(d, 11, 101, at).is_none());
        admit(d, 12, 102, at).unwrap()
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
                    detector.admit(
                        AdmitSubject {
                            guild: 1,
                            author: 2
                        },
                        message,
                        (0, 0),
                        &policy,
                        admitted_at,
                        false
                    ),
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
    #[test]
    fn invalidation_during_config_load_prevents_late_admission() {
        let now = fixture_epoch();
        let d = fixture_detector(Limits::default());
        let mut p = post(1, 1, now, &[1, 2]);
        p.revision = d.revision();
        d.invalidate(1, 1, 1); // The create callback has not reached admission yet.
        assert!(matches!(
            d.admit(
                AdmitSubject {
                    guild: 1,
                    author: 2
                },
                p,
                (0, 0),
                &policy(),
                now,
                false
            ),
            AdmitOutcome::Rejected
        ));
        assert!(d.state.lock().index.is_empty());
    }

    #[test]
    fn unchanged_files_do_not_refresh_and_changed_files_replace() {
        let now = fixture_epoch();
        let d = fixture_detector(Limits::default());
        let mut first = post(1, 10, now, &[1, 2]);
        first.revision = d.revision();
        first.edited_ms = 1;
        first.metadata = vec![ImageMetadata {
            size: 10,
            filename: "first.png".into(),
            media_type: "image/png".into(),
        }];
        assert!(matches!(
            d.admit(
                AdmitSubject {
                    guild: 1,
                    author: 2
                },
                first.clone(),
                (0, 0),
                &policy(),
                now,
                false
            ),
            AdmitOutcome::Admitted
        ));
        let mut same = first.clone();
        same.edited_ms = 5;
        same.at = now + Duration::from_secs(1);
        same.revision = d.revision();
        assert!(matches!(
            d.admit(
                AdmitSubject {
                    guild: 1,
                    author: 2
                },
                same,
                (0, 0),
                &policy(),
                now,
                true
            ),
            AdmitOutcome::Unchanged
        ));
        assert_eq!(d.state.lock().guilds[&1].authors[&2].posts[0].at, now);
        assert!(d.state.lock().index.contains_key(&(1, 10, 1)));
        let mut changed = first;
        changed.at = now + Duration::from_secs(2);
        changed.edited_ms = 9;
        changed.revision = d.revision();
        changed.hashes = None;
        changed.metadata = vec![ImageMetadata {
            size: 3,
            filename: "changed.png".into(),
            media_type: "image/png".into(),
        }];
        changed.files = vec![
            Attachment::new(
                10,
                50,
                3,
                "https://cdn.discordapp.com/attachments/10/50/a.png",
                10,
            )
            .unwrap(),
            Attachment::new(
                10,
                51,
                3,
                "https://cdn.discordapp.com/attachments/10/51/a.png",
                10,
            )
            .unwrap(),
        ];
        assert!(matches!(
            d.admit(
                AdmitSubject {
                    guild: 1,
                    author: 2
                },
                changed,
                (0, 0),
                &policy(),
                now,
                true
            ),
            AdmitOutcome::Admitted
        ));
        let stored = &d.state.lock().guilds[&1].authors[&2].posts[0];
        assert_eq!(file_key(stored), vec![(50, 3), (51, 3)]);
        assert_eq!(stored.metadata[0].filename, "changed.png");
        assert!(stored.hashes.is_none());
        assert_eq!(stored.at, now + Duration::from_secs(2));
    }

    #[test]
    fn apply_admit_outcome_preserves_unchanged_and_rejects_stale() {
        let d = fixture_detector(Limits::default());
        let now = fixture_epoch();
        let mut first = post(1, 10, now, &[1, 2]);
        first.revision = d.revision();
        assert!(matches!(
            d.admit(
                AdmitSubject {
                    guild: 1,
                    author: 2
                },
                first,
                (0, 0),
                &policy(),
                now,
                false
            ),
            AdmitOutcome::Admitted
        ));
        assert!(apply_admit_outcome(&d, AdmitOutcome::Unchanged, 1, 10, 1, true).is_none());
        assert!(d.state.lock().index.contains_key(&(1, 10, 1)));
        assert!(apply_admit_outcome(&d, AdmitOutcome::Rejected, 1, 10, 1, true).is_none());
        assert!(!d.state.lock().index.contains_key(&(1, 10, 1)));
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

    #[test]
    fn only_retryable_verified_reports_release_the_exact_image_window() {
        let now = fixture_epoch();

        let consumed = fixture_detector(Limits::default());
        let consumed_window = complete_verified_window(&consumed, now);
        finish_verified_report_window(
            &consumed,
            1,
            2,
            consumed_window,
            crate::spam_actions::ReportDisposition::Consumed,
            now + Duration::from_secs(1),
        );
        assert_eq!(
            consumed.state.lock().guilds[&1].authors[&2].reported_until,
            consumed_window.until
        );

        let retryable = fixture_detector(Limits::default());
        let retryable_window = complete_verified_window(&retryable, now);
        finish_verified_report_window(
            &retryable,
            1,
            2,
            retryable_window,
            crate::spam_actions::ReportDisposition::Retryable,
            now + Duration::from_secs(1),
        );
        assert_eq!(
            retryable.state.lock().guilds[&1].authors[&2].reported_until,
            now + Duration::from_secs(1)
        );

        let stale = fixture_detector(Limits::default());
        let stale_window = complete_verified_window(&stale, now);
        let newer_until = now + Duration::from_secs(120);
        stale
            .state
            .lock()
            .guilds
            .get_mut(&1)
            .unwrap()
            .authors
            .get_mut(&2)
            .unwrap()
            .reported_until = newer_until;
        finish_verified_report_window(
            &stale,
            1,
            2,
            stale_window,
            crate::spam_actions::ReportDisposition::Retryable,
            now + Duration::from_secs(1),
        );
        assert_eq!(
            stale.state.lock().guilds[&1].authors[&2].reported_until,
            newer_until
        );
    }

    #[test]
    fn match_still_proving_rejects_invalidated_messages() {
        let d = fixture_detector(Limits::default());
        let now = fixture_epoch();
        let p = policy();
        let token = (0, 0);
        let job = job(&d, now);
        let matched = complete_report(&d, job, &p, false, now)
            .and_then(|report| match report {
                Report::Verified(image_match) => Some(image_match.messages),
                _ => None,
            })
            .unwrap();
        let evidence = evidence(&matched, 2, &[1, 2]);
        assert!(d.match_still_proving(
            1,
            2,
            MatchProof {
                token,
                messages: &matched,
                evidence: &evidence,
                policy: &p,
                now,
            }
        ));
        d.invalidate(1, 101, 11);
        assert!(!d.match_still_proving(
            1,
            2,
            MatchProof {
                token,
                messages: &matched,
                evidence: &evidence,
                policy: &p,
                now,
            }
        ));
    }

    #[test]
    fn match_still_proving_rejects_replaced_attachments() {
        let d = fixture_detector(Limits::default());
        let now = fixture_epoch();
        let p = policy();
        let token = (0, 0);
        let job = job(&d, now);
        let matched = complete_report(&d, job, &p, false, now)
            .and_then(|report| match report {
                Report::Verified(image_match) => Some(image_match.messages),
                _ => None,
            })
            .unwrap();
        let evidence = evidence(&matched, 2, &[1, 2]);
        assert!(d.match_still_proving(
            1,
            2,
            MatchProof {
                token,
                messages: &matched,
                evidence: &evidence,
                policy: &p,
                now,
            }
        ));

        let mut replacement = post(11, 101, now + Duration::from_secs(1), &[3, 4]);
        replacement.revision = d.revision();
        replacement.edited_ms = 1;
        replacement.files = vec![
            Attachment::new(
                101,
                50,
                3,
                "https://cdn.discordapp.com/attachments/101/50/a.png",
                10,
            )
            .unwrap(),
            Attachment::new(
                101,
                51,
                3,
                "https://cdn.discordapp.com/attachments/101/51/b.png",
                10,
            )
            .unwrap(),
        ];
        assert!(matches!(
            d.admit(
                AdmitSubject {
                    guild: 1,
                    author: 2,
                },
                replacement,
                token,
                &p,
                now + Duration::from_secs(1),
                true
            ),
            AdmitOutcome::Admitted
        ));
        assert!(!d.match_still_proving(
            1,
            2,
            MatchProof {
                token,
                messages: &matched,
                evidence: &evidence,
                policy: &p,
                now: now + Duration::from_secs(1),
            }
        ));
    }

    #[test]
    fn attachment_replacement_cancels_an_inflight_hash_job() {
        let d = fixture_detector(Limits::default());
        let now = fixture_epoch();
        let p = policy();
        let token = (0, 0);
        let old_job = job(&d, now);

        let mut replacement = post(11, 101, now + Duration::from_secs(1), &[3, 4]);
        replacement.revision = d.revision();
        replacement.edited_ms = 1;
        replacement.files = vec![
            Attachment::new(
                101,
                50,
                3,
                "https://cdn.discordapp.com/attachments/101/50/a.png",
                10,
            )
            .unwrap(),
            Attachment::new(
                101,
                51,
                3,
                "https://cdn.discordapp.com/attachments/101/51/b.png",
                10,
            )
            .unwrap(),
        ];
        assert!(matches!(
            d.admit(
                AdmitSubject {
                    guild: 1,
                    author: 2,
                },
                replacement,
                token,
                &p,
                now + Duration::from_secs(1),
                true
            ),
            AdmitOutcome::Admitted | AdmitOutcome::Matched(_)
        ));
        assert_eq!(
            d.complete(
                old_job,
                &p,
                false,
                transport_gate(),
                now + Duration::from_secs(1)
            ),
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
        let c = post(3, 3, now, &[2, 3]);
        assert_eq!(common_images(&[&a, &b, &c], &policy(), 100_000), Ok(None));
        let c = post(3, 3, now, &[1, 1]);
        assert_eq!(common_images(&[&a, &b, &c], &policy(), 100_000), Ok(None));
        let c = post(3, 2, now, &[1, 2]);
        assert_eq!(common_images(&[&a, &b, &c], &policy(), 100_000), Ok(None));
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
                    let expected = (a & b & c).count_ones() >= 2;
                    assert_eq!(
                        common_images(&refs, &policy(), 100_000).unwrap().is_some(),
                        expected,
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
        assert!(matches!(
            d.admit(
                AdmitSubject {
                    guild: 2,
                    author: 2,
                },
                post(3, 11, now, &[1, 2]),
                (0, 0),
                &policy(),
                now,
                false
            ),
            AdmitOutcome::Admitted
        ));
        assert!(matches!(
            d.admit(
                AdmitSubject {
                    guild: 1,
                    author: 3,
                },
                post(4, 12, now, &[1, 2]),
                (0, 0),
                &policy(),
                now,
                false
            ),
            AdmitOutcome::Admitted
        ));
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
    fn invalidation_reclaims_slots_and_bytes_without_resurrecting_ids() {
        let now = fixture_epoch();
        let d = fixture_detector(Limits {
            max_posts_per_author: 2,
            metadata_bytes: 4096,
            metadata_bytes_per_guild: 4096,
            ..Limits::default()
        });
        assert!(admit(&d, 1, 10, now).is_none());
        assert!(admit(&d, 2, 11, now).is_none());
        assert!(admit(&d, 3, 12, now).is_none());
        let before = d.state.lock();
        assert_eq!(before.guilds[&1].authors[&2].posts.len(), 2);
        let occupied = before.bytes;
        drop(before);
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
        {
            let s = d.state.lock();
            let ids: Vec<_> = s.guilds[&1].authors[&2]
                .posts
                .iter()
                .map(|p| p.id)
                .collect();
            assert_eq!(ids, vec![2, 3]);
        }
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
        {
            let s = d.state.lock();
            let ids: Vec<_> = s.guilds[&1].authors[&2]
                .posts
                .iter()
                .map(|p| p.id)
                .collect();
            assert_eq!(ids, vec![4]);
        }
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
                AdmitSubject {
                    guild: 1,
                    author: 2,
                },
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
    fn config_token_change_clears_an_incomplete_notice_reservation() {
        let now = fixture_epoch();
        let p = policy();
        let d = fixture_detector(Limits::default());
        let mut pending = job(&d, now);
        for post in &mut pending.posts {
            post.hashes = None;
        }
        clear_stored_hashes(&d);
        assert!(matches!(
            d.complete(pending, &p, true, transport_gate(), now),
            CompleteOutcome::Report(Report::Unverified(_))
        ));
        assert!(d.state.lock().guilds[&1].authors[&2].notice.is_incomplete());
        let mut next = post(20, 120, now, &[1, 2]);
        next.revision = d.revision();
        assert!(matches!(
            d.admit(
                AdmitSubject {
                    guild: 1,
                    author: 2
                },
                next,
                (1, 0),
                &p,
                now,
                false
            ),
            AdmitOutcome::Admitted
        ));
        {
            let state = d.state.lock();
            let bucket = &state.guilds[&1].authors[&2];
            assert!(!bucket.notice.is_incomplete());
            assert!(bucket.reported_until <= now);
        }

        let parked = fixture_detector(Limits::default());
        let mut parked_pending = job(&parked, now);
        for post in &mut parked_pending.posts {
            post.hashes = None;
        }
        clear_stored_hashes(&parked);
        assert!(matches!(
            parked.complete(parked_pending, &p, true, transport_gate(), now),
            CompleteOutcome::Report(Report::Unverified(_))
        ));
        parked.invalidate_author(1, 2);
        assert!(
            parked.state.lock().guilds[&1].watermarks[&2]
                .notice
                .is_incomplete()
        );
        let mut restore = post(21, 121, now, &[1, 2]);
        restore.revision = parked.revision();
        assert!(matches!(
            parked.admit(
                AdmitSubject {
                    guild: 1,
                    author: 2
                },
                restore,
                (1, 0),
                &p,
                now,
                false
            ),
            AdmitOutcome::Admitted
        ));
        {
            let state = parked.state.lock();
            let parked_bucket = &state.guilds[&1].authors[&2];
            assert!(!parked_bucket.notice.is_incomplete());
            assert!(parked_bucket.reported_until <= now);
        }

        let retry_d = fixture_detector(Limits::default());
        let mut retry_pending = job(&retry_d, now);
        for post in &mut retry_pending.posts {
            post.hashes = None;
        }
        clear_stored_hashes(&retry_d);
        assert!(matches!(
            retry_d.complete(retry_pending, &p, true, transport_gate(), now),
            CompleteOutcome::Report(Report::Unverified(_))
        ));
        let mut token_change = post(50, 150, now, &[1, 2]);
        token_change.revision = retry_d.revision();
        assert!(matches!(
            retry_d.admit(
                AdmitSubject {
                    guild: 1,
                    author: 2
                },
                token_change,
                (1, 0),
                &p,
                now,
                false
            ),
            AdmitOutcome::Admitted
        ));
        assert!(admit_channel_with_token(&retry_d, 60, 160, now, (1, 0), &p).is_none());
        let mut retry_job = admit_channel_with_token(&retry_d, 61, 161, now, (1, 0), &p)
            .expect("new token still starts incomplete jobs");
        for post in &mut retry_job.posts {
            post.hashes = None;
        }
        clear_stored_hashes(&retry_d);
        assert!(matches!(
            retry_d.complete(retry_job, &p, true, transport_gate(), now),
            CompleteOutcome::Report(Report::Unverified(_))
        ));
    }

    #[test]
    fn config_token_change_keeps_a_verified_window() {
        let now = fixture_epoch();
        let p = policy();
        let d = fixture_detector(Limits::default());
        let window = complete_verified_window(&d, now);
        let reported_until = d.state.lock().guilds[&1].authors[&2].reported_until;
        let mut next = post(20, 120, now, &[1, 2]);
        next.revision = d.revision();
        assert!(matches!(
            d.admit(
                AdmitSubject {
                    guild: 1,
                    author: 2
                },
                next,
                (1, 0),
                &p,
                now,
                false
            ),
            AdmitOutcome::Admitted
        ));
        {
            let state = d.state.lock();
            let bucket = &state.guilds[&1].authors[&2];
            assert!(!bucket.notice.is_incomplete());
            assert_eq!(bucket.reported_until, reported_until);
            assert!(now < reported_until);
        }
        // Two posts cannot match. The third channel would, unless the verified
        // window still suppresses jobs after the token change.
        let mut second = post(21, 121, now, &[1, 2]);
        second.revision = d.revision();
        assert!(matches!(
            d.admit(
                AdmitSubject {
                    guild: 1,
                    author: 2
                },
                second,
                (1, 0),
                &p,
                now,
                false
            ),
            AdmitOutcome::Admitted
        ));
        let mut third = post(22, 122, now, &[1, 2]);
        third.revision = d.revision();
        assert!(
            matches!(
                d.admit(
                    AdmitSubject {
                        guild: 1,
                        author: 2
                    },
                    third,
                    (1, 0),
                    &p,
                    now,
                    false
                ),
                AdmitOutcome::Admitted
            ),
            "a verified window still suppresses a new job after the token change"
        );
        assert_eq!(
            d.state.lock().guilds[&1].authors[&2].reported_until,
            reported_until
        );
        finish_verified_report_window(
            &d,
            1,
            2,
            window,
            crate::spam_actions::ReportDisposition::Consumed,
            now + Duration::from_secs(1),
        );
        assert_eq!(
            d.state.lock().guilds[&1].authors[&2].reported_until,
            reported_until,
            "consuming the report must preserve the throttle"
        );
    }

    #[test]
    fn reports_are_throttled_and_failures_never_claim_a_match() {
        let now = fixture_epoch();
        let d = fixture_detector(Limits::default());
        let mut pending = job(&d, now);
        for post in &mut pending.posts {
            post.hashes = None;
        }
        clear_stored_hashes(&d);
        assert!(matches!(
            d.complete(pending, &policy(), true, transport_gate(), now),
            CompleteOutcome::Report(Report::Unverified(_))
        ));
        let mut followup = admit(&d, 13, 103, now).expect("incomplete window admits another job");
        let gate = transport_gate();
        let vars = report_vars(Report::Unverified(gate), 2, 100, &policy());
        assert!(vars["rule"].contains("Exact image check incomplete"));
        assert!(vars["action"].contains("no action"));
        assert!(!vars["action"].contains("log only"));
        assert!(vars["content"].contains("Stopped because the download failed"));
        assert!(vars["reason"].contains("No spam match was established"));
        clear_stored_hashes(&d);
        for post in &mut followup.posts {
            post.hashes = None;
        }
        assert_eq!(
            d.complete(followup, &policy(), true, transport_gate(), now),
            CompleteOutcome::Suppressed(transport_gate())
        );
    }
    #[test]
    fn rate_and_memory_caps_fail_closed_without_reset_on_settings_change() {
        let now = fixture_epoch();
        let d = fixture_detector(Limits {
            max_authors: 1,
            max_authors_per_guild: 1,
            requests_per_author_minute: 5,
            ..Limits::default()
        });
        let mut j = job(&d, now);
        clear_stored_hashes(&d);
        for p in &mut j.posts {
            p.hashes = None;
        }
        assert!(matches!(
            d.reserve(&mut j, &policy(), now),
            ReserveOutcome::Miss(_)
        )); // six files, five request budget
        assert!(matches!(
            d.admit(
                AdmitSubject {
                    guild: 2,
                    author: 2,
                },
                post(13, 103, now, &[1, 2]),
                (0, 0),
                &policy(),
                now,
                false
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
        assert!(s.guilds.is_empty());
        assert!(s.index.is_empty());
        assert_eq!(s.bytes, 0);
        assert_eq!(s.authors, 0);
    }
    #[test]
    fn invalidation_parks_replay_watermark_without_holding_author_slots() {
        let now = fixture_epoch();
        let d = fixture_detector(Limits {
            max_authors: 1,
            max_authors_per_guild: 1,
            ..Limits::default()
        });
        assert!(admit(&d, 1, 10, now).is_none());
        assert!(matches!(
            d.admit(
                AdmitSubject {
                    guild: 1,
                    author: 3,
                },
                post(2, 11, now, &[1, 2]),
                (0, 0),
                &policy(),
                now,
                false
            ),
            AdmitOutcome::Rejected
        ));
        d.invalidate_author(1, 2);
        assert_eq!(d.state.lock().authors, 0);
        let mut p = post(3, 12, now, &[1, 2]);
        p.revision = d.revision();
        assert!(matches!(
            d.admit(
                AdmitSubject {
                    guild: 1,
                    author: 3
                },
                p,
                (0, 0),
                &policy(),
                now,
                false
            ),
            AdmitOutcome::Admitted
        ));
        {
            let s = d.state.lock();
            assert!(s.guilds[&1].authors.contains_key(&3));
            assert!(!s.guilds[&1].authors.contains_key(&2));
            assert!(s.guilds[&1].watermarks[&2].retired_before >= 1);
            assert_eq!(s.authors, 1);
        }
        assert!(admit(&d, 1, 10, now).is_none());
    }
    #[test]
    fn metadata_budget_and_author_post_limit_do_not_grow() {
        let now = fixture_epoch();
        let d = fixture_detector(Limits {
            metadata_bytes: 4096,
            metadata_bytes_per_guild: 4096,
            ..Limits::default()
        });
        for id in 1..100 {
            admit(&d, id, id, now);
        }
        let s = d.state.lock();
        assert!(s.bytes <= 4096);
        assert!(s.index.len() < 10);
    }
    #[test]
    fn explicit_exemptions_apply_without_implicit_bot_or_moderator_bypass() {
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
    }

    #[test]
    fn skip_moderators_and_include_channels_gate_image_admission() {
        let mut rule = crate::defaults::default_rules().remove(1);
        rule.skip_moderators = true;
        rule.include_channels = vec![10, 11];
        rule.whitelist_channels = vec![10];
        assert!(!may_admit(&rule, 1, 11, Some(&[]), true));
        assert!(may_admit(&rule, 1, 11, Some(&[]), false));
        assert!(!may_admit(&rule, 1, 10, Some(&[]), false));
        assert!(!may_admit(&rule, 1, 12, Some(&[]), false));
    }

    fn automod_notice(vars: &BTreeMap<String, String>) -> String {
        let template = crate::defaults::default_templates()
            .into_iter()
            .find(|(event, _)| *event == "automod")
            .map(|(_, template)| template)
            .expect("automod template");
        crate::templates::render(template, vars)
    }

    fn automod_notice_bounded(vars: &BTreeMap<String, String>) -> String {
        let template = crate::defaults::default_templates()
            .into_iter()
            .find(|(event, _)| *event == "automod")
            .map(|(_, template)| template)
            .expect("automod template");
        let mut vars = vars.clone();
        crate::logging::render_log_template("automod", template, &mut vars)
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
    fn proven_hashes_keep_a_match_reason_and_evidence_when_download_is_marked_failed() {
        let now = fixture_epoch();
        let d = fixture_detector(Limits::default());
        let Report::Verified(image_match) = complete_report(&d, job(&d, now), &policy(), true, now)
            .expect("a hash-proven match is a hit")
        else {
            panic!("download failure must not replace a proven match with an unverified notice");
        };
        let vars = report_vars(Report::Verified(image_match), 2, 100, &policy());
        let notice = automod_notice(&vars);
        assert!(
            notice.contains("Verified identical image bytes"),
            "{notice}"
        );
        assert!(!notice.contains("no match established"), "{notice}");
        assert!(!notice.contains("budget"), "{notice}");
        assert!(
            notice.contains("**Evidence:**") && notice.contains("sha256"),
            "{notice}"
        );
        assert!(!notice.contains("http"), "{notice}");
        assert!(vars["action"].contains("log only"));
    }

    #[test]
    fn blocked_download_is_not_a_successful_spam_hit() {
        let now = fixture_epoch();
        let d = fixture_detector(Limits::default());
        let mut pending = job(&d, now);
        for post in &mut pending.posts {
            post.hashes = None;
        }
        clear_stored_hashes(&d);
        let Report::Unverified(gate) = complete_report(&d, pending, &policy(), true, now)
            .expect("a blocked analysis still explains itself")
        else {
            panic!("expected incomplete notice");
        };
        let vars = report_vars(Report::Unverified(gate), 2, 100, &policy());
        let notice = automod_notice(&vars);
        assert!(
            vars["rule"].contains("Exact image check incomplete"),
            "{notice}"
        );
        assert!(vars["action"].contains("no action"), "{notice}");
        assert!(!vars["action"].contains("log only"), "{notice}");
        assert!(
            vars["reason"].contains("No spam match was established"),
            "{notice}"
        );
        assert!(
            !notice.contains("Verified identical image bytes"),
            "{notice}"
        );
        assert!(
            vars["content"].contains("Stopped because the download failed"),
            "{notice}"
        );
        assert!(!notice.contains("http"), "{notice}");
        assert!(admit(&d, 13, 103, now).is_some());
    }

    #[test]
    fn comparison_budget_block_is_not_a_spam_hit() {
        let now = fixture_epoch();
        let detector = fixture_detector(Limits {
            comparison_steps: 1,
            ..Limits::default()
        });
        assert!(matches!(
            detector.complete(job(&detector, now), &policy(), false, transport_gate(), now),
            CompleteOutcome::Report(Report::Unverified(AnalysisGate::ComparisonSteps { .. }))
        ));
        let gate = AnalysisGate::ComparisonSteps { steps: 1 };
        let vars = report_vars(Report::Unverified(gate), 2, 100, &policy());
        let notice = automod_notice(&vars);
        assert!(
            vars["rule"].contains("Exact image check incomplete"),
            "{notice}"
        );
        assert!(vars["action"].contains("no action"), "{notice}");
        assert!(
            vars["content"].contains("comparison step budget"),
            "{notice}"
        );
        assert!(
            !notice.contains("Verified identical image bytes"),
            "{notice}"
        );
        assert!(!notice.contains("http"), "{notice}");
        let failed_download = fixture_detector(Limits {
            comparison_steps: 1,
            ..Limits::default()
        });
        assert!(matches!(
            failed_download.complete(
                job(&failed_download, now),
                &policy(),
                true,
                transport_gate(),
                now
            ),
            CompleteOutcome::Report(Report::Unverified(AnalysisGate::ComparisonSteps {
                steps: 1
            }))
        ));
    }

    #[test]
    fn large_enforcement_notice_keeps_full_proving_hashes_within_budget() {
        let snowflake = |n: u64| 1_000_000_000_000_000_000u64 + n;
        let messages: Vec<_> = (0..16)
            .map(|i| (snowflake(i * 2), snowflake(i * 2 + 1)))
            .collect();
        let proving = vec![[0xab_u8; 32]];
        let hash_hex = proving[0]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        let evidence = super::image_notice_evidence(&messages, &proving);
        let delete_notes = messages
            .iter()
            .map(|(channel, message)| format!("{channel}/{message} Succeeded"))
            .collect::<Vec<_>>()
            .join("; ");
        let content = format!("{evidence}; {delete_notes}");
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
            ("content".into(), content),
            ("time".into(), "2026-10-09T00:00:00+00:00".into()),
        ]);
        let notice = automod_notice_bounded(&vars);
        assert!(
            notice.contains(&hash_hex),
            "expected full sha256 digest in notice: {notice}"
        );
        assert!(
            notice.contains("sha256"),
            "expected hash marker in notice: {notice}"
        );
        assert!(
            notice.encode_utf16().count() <= 2000,
            "notice exceeded Discord budget: {}",
            notice.encode_utf16().count()
        );
        assert!(
            !notice.ends_with('…') || notice.contains(&hash_hex),
            "truncation must not drop proving hashes: {notice}"
        );
    }

    #[test]
    fn in_flight_proven_match_replaces_a_blocked_notice_window() {
        let now = fixture_epoch();
        let detector = fixture_detector(Limits::default());
        let mut pending = job(&detector, now);
        for post in &mut pending.posts {
            post.hashes = None;
        }
        clear_stored_hashes(&detector);
        assert!(matches!(
            detector.complete(pending, &policy(), true, transport_gate(), now),
            CompleteOutcome::Report(Report::Unverified(_))
        ));
        let mut posts = detector.state.lock().guilds[&1].authors[&2].posts.clone();
        for post in &mut posts {
            post.hashes = Some(vec![[1; 32], [2; 32]]);
        }
        let Report::Verified(image_match) = complete_report(
            &detector,
            Job {
                guild: 1,
                author: 2,
                token: (0, 0),
                posts,
            },
            &policy(),
            false,
            now,
        )
        .expect("in-flight hashes prove the match") else {
            panic!("a blocked window must not hide a later proven match");
        };
        let vars = report_vars(Report::Verified(image_match), 2, 100, &policy());
        assert!(vars["reason"].contains("Verified identical image bytes"));
        assert!(vars["content"].contains("sha256"));
        assert!(!vars["reason"].contains("budget"));
        let posts = detector.state.lock().guilds[&1].authors[&2].posts.clone();
        assert_eq!(
            detector.complete(
                Job {
                    guild: 1,
                    author: 2,
                    token: (0, 0),
                    posts,
                },
                &policy(),
                true,
                transport_gate(),
                now,
            ),
            CompleteOutcome::Dropped
        );
    }
    #[tokio::test]
    async fn managed_hash_survives_restart_and_proves_first_post_through_config_and_detector() {
        let path = std::env::temp_dir().join(format!(
            "known_bad_detector_{}.db",
            jmodguard::control::random_request_id().unwrap()
        ));
        let db = crate::db::Db::open(&path, 2).unwrap();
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
        let db = crate::db::Db::open(&path, 2).unwrap();
        let app = BotState::new(jmodguard::config::BotProcessConfig::default(), db).unwrap();
        let cfg = app.configs.get(&app.db, 1).await.unwrap();
        let rule = cfg.rules.get("attachment_flood").unwrap();
        let policy = policy_for_config(&cfg, rule).unwrap();
        assert!(Arc::ptr_eq(
            cfg.known_bad_hashes.as_ref().unwrap(),
            policy.known_bad_hashes.as_ref().unwrap(),
        ));
        assert_eq!(minimum_files(&policy), 1);
        let detector = Detector::new(Limits::default()).unwrap();
        let now = detector.freeze_clock();
        let token = (cfg.version, cfg.durable_version);
        let AdmitOutcome::Matched(job) = detector.admit(
            AdmitSubject {
                guild: 1,
                author: 2,
            },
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
        let evidence = vec![TextEvidence {
            channel_id: 10,
            message_id: 1,
            author_id: 2,
            occurred_at_ms: 1,
            text: digest,
        }];
        assert!(detector.match_still_proving(
            1,
            2,
            MatchProof {
                token,
                messages: &found.messages,
                evidence: &evidence,
                policy: &policy,
                now
            }
        ));
        let cleared = super::tests::policy();
        assert!(!detector.match_still_proving(
            1,
            2,
            MatchProof {
                token,
                messages: &found.messages,
                evidence: &evidence,
                policy: &cleared,
                now
            }
        ));
        detector.invalidate(1, 10, 1);
        assert!(!detector.match_still_proving(
            1,
            2,
            MatchProof {
                token,
                messages: &found.messages,
                evidence: &evidence,
                policy: &policy,
                now
            }
        ));
        drop(app);
        jmodguard::tenant::remove_sidecars(&path);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    #[derive(Clone, Copy)]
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

    // Serenity exposes Context construction through a shard runner. Connect only
    // a local handshake fixture; no Gateway runner or Discord connection is started.
    async fn delete_context(http: Arc<serenity::http::Http>) -> Context {
        use serenity::gateway::{
            Shard, ShardManager, ShardManagerOptions, ShardMessenger, ShardRunner,
            ShardRunnerOptions,
        };
        use serenity::model::gateway::{GatewayIntents, ShardInfo};
        use serenity::model::id::ShardId;
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        // Test-only loopback connection with a synthetic token, never a production gateway.
        let url = Arc::new(tokio::sync::Mutex::new(format!(
            "ws://{}", // nosemgrep: javascript.lang.security.detect-insecure-websocket
            listener.local_addr().unwrap()
        )));
        let accept = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            tokio_tungstenite::accept_async(stream).await.unwrap()
        });
        let intents = GatewayIntents::empty();
        let shard = Shard::new(
            Arc::clone(&url),
            "fixture",
            ShardInfo {
                id: ShardId(0),
                total: 1,
            },
            intents,
            None,
        )
        .await
        .unwrap();
        let socket = accept.await.unwrap();
        let data = Arc::default();
        let cache = Arc::new(serenity::cache::Cache::new());
        let (manager, _) = ShardManager::new(ShardManagerOptions {
            data: Arc::clone(&data),
            event_handlers: vec![],
            raw_event_handlers: vec![],
            voice_manager: None,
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
            voice_manager: None,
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
        manager.shutdown_all().await;
        drop(runner);
        drop(socket);
        ctx
    }

    mod gateway_tests;

    async fn image_dispatch_race(
        known_bad: bool,
        change: DispatchChange,
        trigger_method: &str,
        trigger_path: &str,
        expected_deletes: usize,
        expected_bans: usize,
    ) {
        image_dispatch_race_with_log_delay(
            known_bad,
            change,
            trigger_method,
            trigger_path,
            expected_deletes,
            expected_bans,
            Duration::ZERO,
        )
        .await;
    }

    async fn image_dispatch_race_with_log_delay(
        known_bad: bool,
        change: DispatchChange,
        trigger_method: &str,
        trigger_path: &str,
        expected_deletes: usize,
        expected_bans: usize,
        log_post_delay: Duration,
    ) {
        use crate::spam_actions::{Kind, Match, MatchPolicy, ReportDisposition};
        let _serial = crate::spam_actions::tests::IMAGE_ENFORCEMENT_TEST_LOCK
            .lock()
            .await;
        use std::sync::atomic::{AtomicBool, Ordering};

        let path =
            std::env::temp_dir().join(format!("image_dispatch_{:032x}.db", rand::random::<u128>()));
        let app =
            BotState::new(Default::default(), crate::db::Db::open(&path, 2).unwrap()).unwrap();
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
        let mut rule = crate::defaults::default_rules().remove(1);
        rule.enabled = true;
        rule.skip_moderators = false;
        rule.whitelist_roles = vec![7];
        rule.dry_run = false;
        rule.params["mode"] = "exact_image".into();
        rule.actions = serde_json::from_value(serde_json::json!([
            {"action": "delete"}, {"action": "ban"}
        ]))
        .unwrap();
        if matches!(
            change,
            DispatchChange::PurgeLastHour
                | DispatchChange::UnrelatedRuleDuringBan
                | DispatchChange::AddHashDuringSweep
                | DispatchChange::DryRunPurge
        ) {
            rule.actions[1].purge_last_hour = true;
        }
        if matches!(change, DispatchChange::DryRunPurge) {
            rule.dry_run = true;
            rule.actions = vec![
                serde_json::from_value(serde_json::json!({"action":"log", "purge_last_hour":true}))
                    .unwrap(),
            ];
        }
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
        let purge = matches!(
            change,
            DispatchChange::PurgeLastHour
                | DispatchChange::UnrelatedRuleDuringBan
                | DispatchChange::AddHashDuringSweep
        );
        let add_hash_during_sweep = matches!(change, DispatchChange::AddHashDuringSweep);
        // A separate writer does not update the bot's in-process configuration floor.
        let sweep_writer = add_hash_during_sweep.then(|| crate::db::Db::open(&path, 2).unwrap());
        if !log_post_delay.is_zero() || purge {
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
        let now = Instant::now();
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
        let lines = Arc::new(Mutex::new(Vec::new()));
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
            use serenity::client::EventHandler;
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
            crate::handlers::Handler {
                app: Arc::clone(&app),
            }
            .message(ctx.clone(), message.clone())
            .await;
            if add_hash_during_sweep {
                app.recent_messages
                    .remember(1, 99, 198, 989, message.timestamp.timestamp_millis());
            }
            message.id = 991.into();
            crate::handlers::Handler {
                app: Arc::clone(&app),
            }
            .message(ctx.clone(), message)
            .await;
        }
        let stop = Arc::new(AtomicBool::new(false));
        struct Server(Arc<AtomicBool>, Option<std::thread::JoinHandle<()>>);
        impl Drop for Server {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Relaxed);
                self.1.take().unwrap().join().unwrap();
            }
        }
        let changed = Arc::new(AtomicBool::new(false));
        let server_app = Arc::clone(&app);
        let server_changed = Arc::clone(&changed);
        let server_lines = Arc::clone(&lines);
        let reports = Arc::new(Mutex::new(Vec::new()));
        let server_reports = Arc::clone(&reports);
        let cleanup_reports = Arc::new(Mutex::new(Vec::new()));
        let server_cleanup_reports = Arc::clone(&cleanup_reports);
        let server_stop = Arc::clone(&stop);
        let trigger = (trigger_method.to_owned(), trigger_path.to_owned());
        let runtime = tokio::runtime::Handle::current();
        let scope = scope.clone();
        let server_ctx = ctx.clone();
        let server = Server(
            stop,
            Some(std::thread::spawn(move || {
                crate::spam_actions::tests::serve_discord_stub(
                    listener,
                    server_lines,
                    server_stop,
                    move |method, path, body| {
                        if method == "POST" && path.ends_with("/messages") {
                            if path.ends_with("/channels/998/messages") && !log_post_delay.is_zero()
                            {
                                std::thread::sleep(log_post_delay);
                            }
                            if purge && path.ends_with("/channels/998/messages") {
                                server_cleanup_reports
                                    .lock()
                                    .push(serde_json::from_str::<serde_json::Value>(body).unwrap());
                            }
                            if path.ends_with("/channels/999/messages") {
                                server_reports
                                    .lock()
                                    .push(serde_json::from_str::<serde_json::Value>(body).unwrap());
                            }
                        }
                        let status = match change {
                            DispatchChange::ExternalDeleteDuringRequest if method == "DELETE" => {
                                Some(("404 Not Found", ""))
                            }
                            DispatchChange::UnknownMessageWithoutEcho
                                if method == trigger.0 && path.ends_with(&trigger.1) =>
                            {
                                Some((
                                    "404 Not Found",
                                    r#"{"code":10008,"message":"Unknown Message"}"#,
                                ))
                            }
                            _ => None,
                        };
                        use serenity::client::EventHandler;
                        use serenity::model::id::{ChannelId, MessageId};
                        let handler = crate::handlers::Handler {
                            app: Arc::clone(&server_app),
                        };
                        if method == "DELETE"
                            && matches!(
                                change,
                                DispatchChange::OwnDeleteEcho
                                    | DispatchChange::OwnBulkDeleteEcho
                                    | DispatchChange::ExternalDeleteDuringRequest
                                    | DispatchChange::OwnEchoAndExternalDelete
                                    | DispatchChange::OwnEchoAndExternalBulkDelete
                                    | DispatchChange::OwnEchoAndRemoveHash
                                    | DispatchChange::OwnEchoAndWhitelistRole
                                    | DispatchChange::OwnEchoAndMemberRemoval
                            )
                        {
                            let parts: Vec<_> = path.split('/').collect();
                            let message = parts.last().unwrap().parse::<u64>().unwrap();
                            let channel = parts[parts.len() - 3].parse::<u64>().unwrap();
                            if matches!(change, DispatchChange::OwnBulkDeleteEcho) {
                                runtime.block_on(handler.message_delete_bulk(
                                    server_ctx.clone(),
                                    ChannelId::new(channel),
                                    vec![MessageId::new(message), MessageId::new(80)],
                                    Some(GuildId::new(1)),
                                ));
                            } else {
                                runtime.block_on(handler.message_delete(
                                    server_ctx.clone(),
                                    ChannelId::new(channel),
                                    MessageId::new(message),
                                    Some(GuildId::new(1)),
                                ));
                            }
                            assert_eq!(
                                server_app.image_spam.author_of(1, channel, message),
                                None,
                                "own echoes must remove the live observation"
                            );
                        }
                        if purge && method == "PUT" && path.ends_with("/bans/99") {
                            runtime.block_on(handler.message_delete_bulk(
                                server_ctx.clone(),
                                ChannelId::new(199),
                                vec![MessageId::new(991)],
                                Some(GuildId::new(1)),
                            ));
                        }
                        if method != trigger.0
                            || !path.ends_with(&trigger.1)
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
                                })).unwrap();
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
                                })).unwrap();
                                runtime.block_on(handler.guild_member_removal(
                                    server_ctx.clone(),
                                    GuildId::new(1),
                                    user,
                                    None,
                                ));
                            }
                            DispatchChange::OwnEchoAndExternalDelete => {
                                runtime.block_on(handler.message_delete(
                                    server_ctx.clone(),
                                    ChannelId::new(102),
                                    MessageId::new(12),
                                    Some(GuildId::new(1)),
                                ));
                            }
                            DispatchChange::OwnEchoAndExternalBulkDelete => {
                                runtime.block_on(handler.message_delete_bulk(
                                    server_ctx.clone(),
                                    ChannelId::new(102),
                                    vec![MessageId::new(12)],
                                    Some(GuildId::new(1)),
                                ));
                            }
                            DispatchChange::LateOwnDeleteEcho => {
                                for i in 0..if known_bad { 1 } else { 3 } {
                                    runtime.block_on(handler.message_delete(
                                        server_ctx.clone(),
                                        ChannelId::new(100 + i),
                                        MessageId::new(10 + i),
                                        Some(GuildId::new(1)),
                                    ));
                                    assert_eq!(
                                        server_app.image_spam.author_of(1, 100 + i, 10 + i),
                                        None
                                    );
                                }
                            }
                            DispatchChange::RemoveHash | DispatchChange::OwnEchoAndRemoveHash => {
                                runtime.block_on(async {
                                    let reply = crate::db::apply_control(
                                        &server_app.db,
                                        None,
                                        crate::db::ControlOp::RemoveKnownBadImage {
                                            scope: scope.clone(),
                                            hash: "01".repeat(32),
                                        },
                                        None,
                                    )
                                    .await
                                    .unwrap();
                                    assert!(matches!(reply, crate::db::ControlReply::Saved { .. }));
                                    // Do not refresh the cache: dispatch must observe the durable write.
                                });
                            }
                            DispatchChange::Invalidate => {
                                server_app.image_spam.invalidate(1, 102, 12)
                            }
                            DispatchChange::Expire => {
                                server_app
                                    .image_spam
                                    .state
                                    .lock()
                                    .guilds
                                    .get_mut(&1)
                                    .unwrap()
                                    .authors
                                    .get_mut(&99)
                                    .unwrap()
                                    .posts[0]
                                    .at = Instant::now() - Duration::from_secs(policy.window_secs);
                            }
                        }
                        status
                    },
                );
            })),
        );
        let disposition = crate::spam_actions::enforce(
            &app,
            std::sync::Arc::clone(&http),
            &serenity::cache::Cache::new(),
            found,
            "attachment_flood",
            "Exact image spam",
        )
        .await;
        if purge {
            use serenity::client::EventHandler;
            let handler = crate::handlers::Handler {
                app: Arc::clone(&app),
            };
            handler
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
            let missing = expected_deletes as u64 - 1;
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
                "the next sweep delete must stop after the hash list changes: {seen:?}"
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
            expected_deletes + usize::from(purge),
            "unexpected message deletes: {seen:?}"
        );
        assert_eq!(
            seen.iter()
                .filter(|line| line.starts_with("PUT ") && line.contains("/bans/"))
                .count(),
            expected_bans,
            "unexpected bans: {seen:?}"
        );
        for i in 0..expected_deletes as u64 {
            assert!(
                seen.iter().any(|line| line
                    == &format!("DELETE /api/v10/channels/{}/messages/{}", 100 + i, 10 + i)),
                "every expected matched message must be deleted: {seen:?}"
            );
            if matches!(
                change,
                DispatchChange::OwnDeleteEcho
                    | DispatchChange::OwnBulkDeleteEcho
                    | DispatchChange::ExternalDeleteDuringRequest
                    | DispatchChange::OwnEchoAndExternalDelete
                    | DispatchChange::OwnEchoAndExternalBulkDelete
                    | DispatchChange::OwnEchoAndRemoveHash
                    | DispatchChange::OwnEchoAndWhitelistRole
                    | DispatchChange::OwnEchoAndMemberRemoval
                    | DispatchChange::LateOwnDeleteEcho
            ) {
                assert_eq!(
                    app.image_spam.author_of(1, 100 + i, 10 + i),
                    None,
                    "enforcement must not resurrect deleted observations"
                );
            }
        }
        let reports = reports.lock().clone();
        if expected_deletes > 0 && log_post_delay.is_zero() {
            assert_eq!(
                reports.len(),
                1,
                "partial and completed enforcement must report its outcome"
            );
            let report = crate::logging::tests::log_text(&reports[0]);
            if expected_bans == 0 {
                assert!(report.contains("remaining actions skipped"), "{report}");
                assert!(
                    report.contains("100/10 Succeeded"),
                    "completed deletions must be reported: {report}"
                );
            }
        }
        let (store, scope) = app.tenant.live(enrollment).await.unwrap();
        let mut already_gone_cases = 0;
        for id in store
            .case_ids(scope.clone(), None, 20, crate::tenant::case_limits())
            .await
            .unwrap()
        {
            let case = store
                .case(scope.clone(), id, crate::tenant::case_limits())
                .await
                .unwrap()
                .unwrap();
            if matches!(change, DispatchChange::ExternalDeleteDuringRequest)
                && case.action == crate::db::guild_data::CaseAction::Delete
            {
                already_gone_cases += 1;
                assert_eq!(
                    case.outcome,
                    crate::db::guild_data::CaseOutcome::Succeeded,
                    "already-gone deletions must retain idempotent case reporting"
                );
            }
            assert_ne!(
                case.outcome,
                crate::db::guild_data::CaseOutcome::Attempted,
                "a skipped ban must settle its prepared case"
            );
        }
        if matches!(change, DispatchChange::ExternalDeleteDuringRequest) {
            assert_eq!(already_gone_cases, 1, "the 404 must produce a delete case");
        }
        drop(app);
        let _ = std::fs::remove_file(&path);
        crate::tenant::remove_sidecars(&path);
    }

    #[tokio::test]
    async fn ban_purge_exact_image_sends_previous_hour_and_dry_run_sends_nothing() {
        image_dispatch_race(false, DispatchChange::None, "GET", "/members/99", 3, 1).await;
        image_dispatch_race(
            false,
            DispatchChange::PurgeLastHour,
            "GET",
            "/members/99",
            3,
            1,
        )
        .await;
        image_dispatch_race(
            false,
            DispatchChange::DryRunPurge,
            "GET",
            "/members/99",
            0,
            0,
        )
        .await;
    }

    #[tokio::test]
    async fn image_rule_changes_after_proof_stop_pending_punishment() {
        for change in [DispatchChange::EditRule, DispatchChange::RemoveRule] {
            image_dispatch_race(false, change, "GET", "/members/99", 0, 0).await;
            image_dispatch_race(false, change, "GET", "/bans/99", 3, 0).await;
        }
    }

    #[tokio::test]
    async fn image_ban_purge_rechecks_unchanged_rule_after_unrelated_save() {
        image_dispatch_race(
            false,
            DispatchChange::UnrelatedRuleDuringBan,
            "PUT",
            "/bans/99",
            3,
            1,
        )
        .await;
    }

    #[tokio::test]
    async fn image_ban_purge_stops_after_another_writer_edits_hashes() {
        image_dispatch_race(
            false,
            DispatchChange::AddHashDuringSweep,
            "DELETE",
            "/messages/990",
            3,
            1,
        )
        .await;
    }

    #[tokio::test]
    async fn known_bad_removal_during_member_lookup_skips_delete_and_ban() {
        image_dispatch_race(true, DispatchChange::RemoveHash, "GET", "/members/99", 0, 0).await;
    }

    #[tokio::test]
    async fn known_bad_removal_after_delete_skips_ban() {
        image_dispatch_race(
            true,
            DispatchChange::RemoveHash,
            "DELETE",
            "/messages/10",
            1,
            0,
        )
        .await;
    }

    #[tokio::test]
    async fn known_bad_removal_during_ban_lookup_skips_ban() {
        image_dispatch_race(true, DispatchChange::RemoveHash, "GET", "/bans/99", 1, 0).await;
    }

    #[tokio::test]
    async fn known_bad_still_listed_dispatches_delete_and_ban() {
        image_dispatch_race(true, DispatchChange::None, "GET", "/members/99", 1, 1).await;
    }

    #[tokio::test]
    async fn repeated_image_invalidation_after_delete_skips_remaining_actions() {
        image_dispatch_race(
            false,
            DispatchChange::Invalidate,
            "DELETE",
            "/messages/10",
            1,
            0,
        )
        .await;
    }

    #[tokio::test]
    async fn repeated_image_expiry_after_delete_skips_remaining_actions() {
        image_dispatch_race(
            false,
            DispatchChange::Expire,
            "DELETE",
            "/messages/10",
            1,
            0,
        )
        .await;
    }

    #[tokio::test]
    async fn repeated_image_invalidation_during_ban_lookup_skips_ban() {
        image_dispatch_race(false, DispatchChange::Invalidate, "GET", "/bans/99", 3, 0).await;
    }

    #[tokio::test]
    async fn repeated_image_expiry_during_ban_lookup_skips_ban() {
        image_dispatch_race(false, DispatchChange::Expire, "GET", "/bans/99", 3, 0).await;
    }

    #[tokio::test]
    async fn repeated_image_still_present_dispatches_deletes_and_ban() {
        image_dispatch_race(false, DispatchChange::None, "GET", "/members/99", 3, 1).await;
    }

    #[tokio::test]
    async fn repeated_image_enforcement_survives_slow_automod_log_post() {
        image_dispatch_race_with_log_delay(
            false,
            DispatchChange::OwnDeleteEcho,
            "GET",
            "/members/99",
            3,
            1,
            Duration::from_millis(1200),
        )
        .await;
    }

    #[tokio::test]
    async fn known_bad_external_delete_during_request_skips_ban() {
        image_dispatch_race(
            true,
            DispatchChange::ExternalDeleteDuringRequest,
            "DELETE",
            "/messages/10",
            1,
            0,
        )
        .await;
    }

    #[tokio::test]
    async fn repeated_image_external_delete_during_request_skips_remaining_actions() {
        image_dispatch_race(
            false,
            DispatchChange::ExternalDeleteDuringRequest,
            "DELETE",
            "/messages/10",
            1,
            0,
        )
        .await;
    }

    #[tokio::test]
    async fn image_unknown_message_without_echo_invalidates_proof_and_stops() {
        for (known_bad, route, attempted_deletes) in [
            (false, "/messages/10", 1),
            (true, "/messages/10", 1),
            (false, "/messages/11", 2),
        ] {
            image_dispatch_race(
                known_bad,
                DispatchChange::UnknownMessageWithoutEcho,
                "DELETE",
                route,
                attempted_deletes,
                0,
            )
            .await;
        }
    }

    #[tokio::test]
    async fn repeated_image_own_delete_echoes_preserve_remaining_deletes_and_ban() {
        image_dispatch_race(
            false,
            DispatchChange::OwnDeleteEcho,
            "DELETE",
            "/messages/10",
            3,
            1,
        )
        .await;
    }

    #[tokio::test]
    async fn repeated_image_own_bulk_delete_echoes_preserve_remaining_deletes_and_ban() {
        image_dispatch_race(
            false,
            DispatchChange::OwnBulkDeleteEcho,
            "DELETE",
            "/messages/10",
            3,
            1,
        )
        .await;
    }

    #[tokio::test]
    async fn known_bad_own_delete_echo_preserves_ban() {
        image_dispatch_race(
            true,
            DispatchChange::OwnDeleteEcho,
            "DELETE",
            "/messages/10",
            1,
            1,
        )
        .await;
    }

    #[tokio::test]
    async fn repeated_image_own_echo_then_external_delete_cancels_remaining_actions() {
        image_dispatch_race(
            false,
            DispatchChange::OwnEchoAndExternalDelete,
            "DELETE",
            "/messages/10",
            1,
            0,
        )
        .await;
    }

    #[tokio::test]
    async fn repeated_image_external_delete_during_later_dispatch_cancels_ban() {
        image_dispatch_race(
            false,
            DispatchChange::OwnEchoAndExternalDelete,
            "DELETE",
            "/messages/11",
            2,
            0,
        )
        .await;
    }

    #[tokio::test]
    async fn known_bad_removal_after_own_echo_still_skips_ban() {
        image_dispatch_race(
            true,
            DispatchChange::OwnEchoAndRemoveHash,
            "GET",
            "/bans/99",
            1,
            0,
        )
        .await;
    }

    #[tokio::test]
    async fn known_bad_own_echo_after_rest_success_preserves_ban() {
        image_dispatch_race(
            true,
            DispatchChange::LateOwnDeleteEcho,
            "GET",
            "/bans/99",
            1,
            1,
        )
        .await;
    }

    #[tokio::test]
    async fn repeated_image_own_echoes_after_rest_success_preserve_ban() {
        image_dispatch_race(
            false,
            DispatchChange::LateOwnDeleteEcho,
            "GET",
            "/bans/99",
            3,
            1,
        )
        .await;
    }

    #[tokio::test]
    async fn repeated_image_own_echo_then_external_bulk_delete_cancels_remaining_actions() {
        image_dispatch_race(
            false,
            DispatchChange::OwnEchoAndExternalBulkDelete,
            "DELETE",
            "/messages/10",
            1,
            0,
        )
        .await;
    }

    #[tokio::test]
    async fn known_bad_whitelist_role_granted_after_own_echo_skips_ban() {
        image_dispatch_race(
            true,
            DispatchChange::OwnEchoAndWhitelistRole,
            "GET",
            "/bans/99",
            1,
            0,
        )
        .await;
    }

    #[tokio::test]
    async fn known_bad_member_removed_after_own_echo_skips_ban() {
        image_dispatch_race(
            true,
            DispatchChange::OwnEchoAndMemberRemoval,
            "GET",
            "/bans/99",
            1,
            0,
        )
        .await;
    }

    #[tokio::test]
    async fn repeated_image_whitelist_role_granted_after_own_echo_skips_ban() {
        image_dispatch_race(
            false,
            DispatchChange::OwnEchoAndWhitelistRole,
            "GET",
            "/bans/99",
            3,
            0,
        )
        .await;
    }

    #[tokio::test]
    async fn repeated_image_member_removed_after_own_echo_skips_ban() {
        image_dispatch_race(
            false,
            DispatchChange::OwnEchoAndMemberRemoval,
            "GET",
            "/bans/99",
            3,
            0,
        )
        .await;
    }

    #[test]
    fn own_delete_receipts_are_revoked_by_author_and_guild_invalidation() {
        for guild_wide in [false, true] {
            for echo_first in [false, true] {
                for retain_live_post in [false, true] {
                    let detector = fixture_detector(Limits::default());
                    let now = fixture_epoch();
                    let policy = known_bad_policy();
                    detector.admit(
                        AdmitSubject {
                            guild: 1,
                            author: 2,
                        },
                        post(10, 100, now, &[1]),
                        (0, 0),
                        &policy,
                        now,
                        false,
                    );
                    if retain_live_post {
                        detector.admit(
                            AdmitSubject {
                                guild: 1,
                                author: 2,
                            },
                            post(11, 101, now, &[2]),
                            (0, 0),
                            &policy,
                            now,
                            false,
                        );
                    }
                    let mut deleted = detector.begin_delete(1, 2, (0, 0), 100, 10).unwrap();
                    deleted.finish(true);
                    let messages = [(100, 10)];
                    let evidence = evidence(&messages, 2, &[1]);
                    let proving = || {
                        detector.enforcement_still_proving(
                            1,
                            2,
                            MatchProof {
                                token: (0, 0),
                                messages: &messages,
                                evidence: &evidence,
                                policy: &policy,
                                now,
                            },
                            std::slice::from_ref(&deleted),
                        )
                    };
                    if echo_first {
                        detector.deleted(1, 100, 10);
                    }
                    assert!(proving());
                    detector.invalidate_author(1, 3);
                    detector.invalidate_guild(2);
                    assert!(
                        proving(),
                        "unrelated invalidation must not cancel this author"
                    );
                    if guild_wide {
                        detector.invalidate_guild(1);
                    } else {
                        detector.invalidate_author(1, 2);
                    }
                    detector.deleted(1, 100, 10);
                    assert!(
                        !proving(),
                        "revocation must survive early or late own echoes, with live posts or only receipts"
                    );
                    let mut next = post(12, 102, now, &[1]);
                    next.revision = detector.revision();
                    assert!(matches!(
                        detector.admit(
                            AdmitSubject {
                                guild: 1,
                                author: 2
                            },
                            next,
                            (0, 0),
                            &policy,
                            now,
                            false
                        ),
                        AdmitOutcome::Matched(_)
                    ));
                    assert!(!proving(), "new observations must not revive old receipts");
                    assert_eq!(detector.author_of(1, 100, 10), None);
                }
            }
        }
    }

    #[test]
    fn own_delete_receipts_cannot_outlive_config_change() {
        let detector = fixture_detector(Limits::default());
        let now = fixture_epoch();
        let policy = known_bad_policy();
        detector.admit(
            AdmitSubject {
                guild: 1,
                author: 2,
            },
            post(10, 100, now, &[1]),
            (0, 0),
            &policy,
            now,
            false,
        );
        let mut deleted = detector.begin_delete(1, 2, (0, 0), 100, 10).unwrap();
        deleted.finish(true);
        detector.deleted(1, 100, 10);
        for (id, token) in [(11, (1, 1)), (12, (0, 0))] {
            let mut next = post(id, 101, now, &[1]);
            next.revision = detector.revision();
            assert!(matches!(
                detector.admit(
                    AdmitSubject {
                        guild: 1,
                        author: 2
                    },
                    next,
                    token,
                    &policy,
                    now,
                    false
                ),
                AdmitOutcome::Matched(_)
            ));
            detector.deleted(1, 101, id);
            assert!(
                !detector.enforcement_still_proving(
                    1,
                    2,
                    MatchProof {
                        token: (0, 0),
                        messages: &[(100, 10)],
                        evidence: &evidence(&[(100, 10)], 2, &[1]),
                        policy: &policy,
                        now
                    },
                    std::slice::from_ref(&deleted),
                ),
                "a token change must permanently revoke old receipts even after parking again"
            );
        }
    }

    #[test]
    fn own_delete_receipts_fail_closed_when_tombstone_is_evicted() {
        let detector = fixture_detector(Limits {
            max_authors_per_guild: 1,
            ..Limits::default()
        });
        let now = fixture_epoch();
        let policy = known_bad_policy();
        detector.admit(
            AdmitSubject {
                guild: 1,
                author: 2,
            },
            post(10, 100, now, &[1]),
            (0, 0),
            &policy,
            now,
            false,
        );
        let mut deleted = detector.begin_delete(1, 2, (0, 0), 100, 10).unwrap();
        deleted.finish(true);
        detector.deleted(1, 100, 10);
        let mut next = post(11, 101, now, &[1]);
        next.revision = detector.revision();
        assert!(matches!(
            detector.admit(
                AdmitSubject {
                    guild: 1,
                    author: 3
                },
                next,
                (0, 0),
                &policy,
                now,
                false
            ),
            AdmitOutcome::Matched(_)
        ));
        detector.deleted(1, 101, 11);
        assert!(
            !detector.enforcement_still_proving(
                1,
                2,
                MatchProof {
                    token: (0, 0),
                    messages: &[(100, 10)],
                    evidence: &evidence(&[(100, 10)], 2, &[1]),
                    policy: &policy,
                    now
                },
                &[deleted],
            ),
            "bounded tombstone eviction must discard the receipt's authority"
        );
        assert_eq!(detector.author_of(1, 100, 10), None);
    }

    #[test]
    fn own_delete_proof_requires_success_and_expires_at_original_time() {
        let detector = fixture_detector(Limits::default());
        let now = fixture_epoch();
        let policy = known_bad_policy();
        detector.admit(
            AdmitSubject {
                guild: 1,
                author: 2,
            },
            post(10, 100, now, &[1]),
            (0, 0),
            &policy,
            now,
            false,
        );
        let mut deleted = detector.begin_delete(1, 2, (0, 0), 100, 10).unwrap();
        detector.deleted(1, 100, 10);
        let messages = [(100, 10)];
        let evidence = evidence(&messages, 2, &[1]);
        let proof = |at| MatchProof {
            token: (0, 0),
            messages: &messages,
            evidence: &evidence,
            policy: &policy,
            now: at,
        };
        assert!(
            !detector.enforcement_still_proving(1, 2, proof(now), std::slice::from_ref(&deleted)),
            "a Gateway echo alone cannot establish our delete succeeded"
        );
        deleted.finish(false);
        assert!(!detector.enforcement_still_proving(
            1,
            2,
            proof(now),
            std::slice::from_ref(&deleted)
        ));
        deleted.finish(true);
        assert!(detector.enforcement_still_proving(
            1,
            2,
            proof(now),
            std::slice::from_ref(&deleted)
        ));
        assert!(
            !detector.enforcement_still_proving(
                1,
                2,
                proof(now + Duration::from_secs(policy.window_secs)),
                std::slice::from_ref(&deleted)
            ),
            "own deletion must not extend the original observation window"
        );
        assert_eq!(detector.author_of(1, 100, 10), None);
        assert!(
            !detector.match_still_proving(1, 2, proof(now)),
            "the live detector must stay empty"
        );
    }

    #[test]
    fn own_delete_echo_cannot_revive_an_edited_observation() {
        let detector = fixture_detector(Limits::default());
        let now = fixture_epoch();
        let policy = known_bad_policy();
        detector.admit(
            AdmitSubject {
                guild: 1,
                author: 2,
            },
            post(10, 100, now, &[1]),
            (0, 0),
            &policy,
            now,
            false,
        );
        let mut deleted = detector.begin_delete(1, 2, (0, 0), 100, 10).unwrap();
        assert!(matches!(
            detector.admit(
                AdmitSubject {
                    guild: 1,
                    author: 2,
                },
                post(10, 100, now, &[2, 3]),
                (0, 0),
                &policy,
                now,
                true
            ),
            AdmitOutcome::Matched(_)
        ));
        detector.deleted(1, 100, 10);
        deleted.finish(true);
        assert!(
            !detector.enforcement_still_proving(
                1,
                2,
                MatchProof {
                    token: (0, 0),
                    messages: &[(100, 10)],
                    evidence: &evidence(&[(100, 10)], 2, &[1]),
                    policy: &policy,
                    now,
                },
                &[deleted]
            ),
            "an attachment edit before the echo must revoke the original proof"
        );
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
    fn failed_job_with_none_hashes_does_not_clear_stored_some() {
        let now = fixture_epoch();
        let d = fixture_detector(Limits::default());
        // Two channels do not open a verified window, so complete reaches the merge.
        assert!(admit(&d, 10, 100, now).is_none());
        assert!(matches!(
            d.admit(
                AdmitSubject {
                    guild: 1,
                    author: 2,
                },
                post(11, 101, now, &[1, 2]),
                (0, 0),
                &policy(),
                now,
                false
            ),
            AdmitOutcome::Admitted
        ));
        let posts = d.state.lock().guilds[&1].authors[&2].posts.clone();
        let stored = posts[0].hashes.clone().expect("admission stored hashes");
        let store = Job {
            guild: 1,
            author: 2,
            token: (0, 0),
            posts: posts
                .iter()
                .cloned()
                .map(|mut post| {
                    post.hashes = Some(stored.clone());
                    post
                })
                .collect(),
        };
        assert_eq!(
            d.complete(store, &policy(), false, transport_gate(), now),
            CompleteOutcome::Dropped
        );
        assert!(!d.state.lock().guilds[&1].authors[&2].notice.is_incomplete());
        let failed_job = Job {
            guild: 1,
            author: 2,
            token: (0, 0),
            posts: posts
                .into_iter()
                .enumerate()
                .map(|(index, mut post)| {
                    post.hashes = if index == 0 {
                        None
                    } else {
                        Some(vec![[9; 32]])
                    };
                    post
                })
                .collect(),
        };
        assert_eq!(
            d.complete(failed_job, &policy(), true, transport_gate(), now),
            CompleteOutcome::NoMatch
        );
        let (first_hashes, second_hashes, blocked) = {
            let state = d.state.lock();
            let bucket = &state.guilds[&1].authors[&2];
            (
                bucket.posts[0].hashes.clone(),
                bucket.posts[1].hashes.clone(),
                bucket.notice.is_incomplete(),
            )
        };
        assert_eq!(first_hashes.as_ref(), Some(&stored));
        assert_eq!(second_hashes, Some(vec![[9; 32]]));
        assert!(!blocked);
    }

    #[test]
    fn process_restart_clears_incomplete_window() {
        let now = fixture_epoch();
        let a = fixture_detector(Limits::default());
        let mut pending = job(&a, now);
        for post in &mut pending.posts {
            post.hashes = None;
        }
        clear_stored_hashes(&a);
        assert!(matches!(
            a.complete(pending, &policy(), true, transport_gate(), now),
            CompleteOutcome::Report(Report::Unverified(_))
        ));
        let b = fixture_detector(Limits::default());
        assert!(b.state.lock().guilds.is_empty());
        assert!(admit(&b, 10, 100, now).is_none());
        assert!(admit(&b, 11, 101, now).is_none());
        assert!(
            complete_report(&b, admit(&b, 12, 102, now).unwrap(), &policy(), false, now).is_some()
        );
    }

    #[test]
    fn incomplete_notice_evidence_uses_gate_sentences() {
        let gate = AnalysisGate::ProcessBudget {
            requests: 1,
            request_limit: 2,
            bytes: 3,
            byte_limit: 4,
        };
        let vars = report_vars(Report::Unverified(gate), 2, 100, &policy());
        let notice = automod_notice(&vars);
        assert!(notice.contains("Exact image check incomplete"));
        assert!(notice.contains("Stopped at the process budget"));
        assert!(!notice.contains("Verified identical image bytes"));
        assert!(!notice.contains("log only"));
        assert!(!notice.contains("http"));
    }

    #[test]
    fn reserve_miss_does_not_charge_author_budget() {
        let now = fixture_epoch();
        let d = fixture_detector(Limits {
            requests_per_author_minute: 5,
            ..Limits::default()
        });
        let mut j = job(&d, now);
        clear_stored_hashes(&d);
        for p in &mut j.posts {
            p.hashes = None;
        }
        let before = d.state.lock().guilds[&1].authors[&2].budget.requests;
        assert!(matches!(
            d.reserve(&mut j, &policy(), now),
            ReserveOutcome::Miss(AnalysisGate::AuthorBudget { .. })
        ));
        assert_eq!(
            d.state.lock().guilds[&1].authors[&2].budget.requests,
            before
        );
    }

    #[test]
    fn reserve_miss_after_window_reset_reports_current_counters() {
        let now = fixture_epoch();
        let expired = now - Duration::from_secs(60);
        let d = fixture_detector(Limits {
            requests_per_minute: 100,
            requests_per_guild_minute: 100,
            requests_per_author_minute: 1,
            ..Limits::default()
        });
        let mut author_job = job(&d, now);
        clear_stored_hashes(&d);
        for post in &mut author_job.posts {
            post.hashes = None;
        }
        {
            let mut state = d.state.lock();
            state.budget.requests = 80;
            state.budget.bytes = 10;
            state.budget.start = expired;
            let guild = state.guilds.get_mut(&1).unwrap();
            guild.budget.requests = 70;
            guild.budget.start = expired;
            let author = guild.authors.get_mut(&2).unwrap();
            author.budget.requests = 40;
            author.budget.start = expired;
        }
        assert!(matches!(
            d.reserve(&mut author_job, &policy(), now),
            ReserveOutcome::Miss(AnalysisGate::AuthorBudget {
                requests: 0,
                request_limit: 1
            })
        ));

        let process = fixture_detector(Limits {
            requests_per_minute: 1,
            requests_per_guild_minute: 100,
            requests_per_author_minute: 100,
            ..Limits::default()
        });
        let mut process_job = job(&process, now);
        clear_stored_hashes(&process);
        for post in &mut process_job.posts {
            post.hashes = None;
        }
        {
            let mut state = process.state.lock();
            state.budget.requests = 90;
            state.budget.bytes = 12;
            state.budget.start = expired;
        }
        assert!(matches!(
            process.reserve(&mut process_job, &policy(), now),
            ReserveOutcome::Miss(AnalysisGate::ProcessBudget {
                requests: 0,
                bytes: 0,
                ..
            })
        ));
    }

    #[test]
    fn incomplete_analysis_warn_includes_gate_without_urls() {
        struct CapturedLog(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for CapturedLog {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl Clone for CapturedLog {
            fn clone(&self) -> Self {
                Self(Arc::clone(&self.0))
            }
        }
        let buffer = Arc::new(Mutex::new(Vec::new()));
        let writer = CapturedLog(Arc::clone(&buffer));
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            warn_incomplete_analysis(
                &AnalysisGate::ProcessBudget {
                    requests: 119,
                    request_limit: 120,
                    bytes: 1,
                    byte_limit: 64,
                },
                1,
                2,
            );
            warn_incomplete_analysis(
                &AnalysisGate::GuildBudget {
                    requests: 7,
                    request_limit: 40,
                },
                1,
                2,
            );
            warn_incomplete_analysis(
                &AnalysisGate::AuthorBudget {
                    requests: 3,
                    request_limit: 20,
                },
                1,
                2,
            );
            warn_incomplete_analysis(&AnalysisGate::ComparisonSteps { steps: 99 }, 1, 2);
        });
        let output = String::from_utf8(buffer.lock().clone()).unwrap();
        let line_for = |gate: &str| {
            output
                .lines()
                .find(|line| line.contains(gate))
                .unwrap_or_else(|| panic!("missing {gate} warning in {output}"))
                .to_string()
        };
        let process_line = line_for("process_budget");
        let guild_line = line_for("guild_budget");
        let author_line = line_for("author_budget");
        let job_line = line_for("comparison_steps");
        let scope_is = |line: &str, scope: &str| line.contains(&format!("scope=\"{scope}\""));
        assert!(scope_is(&process_line, "process"), "{process_line}");
        assert!(!scope_is(&process_line, "job"), "{process_line}");
        assert!(!scope_is(&process_line, "guild"), "{process_line}");
        assert!(!scope_is(&process_line, "author"), "{process_line}");
        assert!(scope_is(&guild_line, "guild"), "{guild_line}");
        assert!(!scope_is(&guild_line, "process"), "{guild_line}");
        assert!(scope_is(&author_line, "author"), "{author_line}");
        assert!(!scope_is(&author_line, "job"), "{author_line}");
        assert!(scope_is(&job_line, "job"), "{job_line}");
        assert!(!scope_is(&job_line, "process"), "{job_line}");
        assert!(process_line.contains("119"), "{process_line}");
        assert!(job_line.contains("99"), "{job_line}");
        assert!(!output.contains("cdn.discordapp.com"));
        assert!(!output.contains("http://"));
    }

    #[test]
    fn parked_watermark_restores_blocked_notice_for_incomplete_window() {
        let now = fixture_epoch();
        let d = fixture_detector(Limits::default());
        let mut pending = job(&d, now);
        for post in &mut pending.posts {
            post.hashes = None;
        }
        clear_stored_hashes(&d);
        assert!(matches!(
            d.complete(pending, &policy(), true, transport_gate(), now),
            CompleteOutcome::Report(Report::Unverified(_))
        ));
        d.invalidate_author(1, 2);
        assert!(
            d.state.lock().guilds[&1].watermarks[&2]
                .notice
                .is_incomplete()
        );
        let mut p = post(20, 120, now, &[1, 2]);
        p.revision = d.revision();
        assert!(matches!(
            d.admit(
                AdmitSubject {
                    guild: 1,
                    author: 2
                },
                p,
                (0, 0),
                &policy(),
                now,
                false
            ),
            AdmitOutcome::Admitted | AdmitOutcome::Matched(_)
        ));
        assert!(d.state.lock().guilds[&1].authors[&2].notice.is_incomplete());
    }

    struct LoopbackFixture {
        hits: Arc<std::sync::atomic::AtomicUsize>,
        first_response_gate: Arc<Mutex<Option<Arc<tokio::sync::Barrier>>>>,
        task: tokio::task::JoinHandle<()>,
        addr: std::net::SocketAddr,
        body_read_hits: Arc<std::sync::atomic::AtomicUsize>,
        body_read_task: tokio::task::JoinHandle<()>,
        body_read_addr: std::net::SocketAddr,
    }

    impl LoopbackFixture {
        fn start() -> Self {
            use hyper::{
                Body, Response, Server,
                service::{make_service_fn, service_fn},
            };
            use std::sync::atomic::{AtomicUsize, Ordering};
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            use tokio::net::TcpListener;
            let body_read_hits = Arc::new(AtomicUsize::new(0));
            let body_read_seen = Arc::clone(&body_read_hits);
            let body_read_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let body_read_addr = body_read_listener.local_addr().unwrap();
            body_read_listener.set_nonblocking(true).unwrap();
            let body_read_task = tokio::spawn(async move {
                let mut retry_hits = 0;
                let listener = TcpListener::from_std(body_read_listener).unwrap();
                loop {
                    let Ok((mut stream, _)) = listener.accept().await else {
                        break;
                    };
                    body_read_seen.fetch_add(1, Ordering::SeqCst);
                    let mut buf = [0u8; 4096];
                    let _ = stream.read(&mut buf).await;
                    let request = String::from_utf8_lossy(&buf);
                    if request.contains("partial") || request.contains("pending") {
                        if request.contains("retry") {
                            retry_hits += 1;
                            if retry_hits == 1 {
                                let _ = stream.write_all(
                                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nab",
                                ).await;
                                continue;
                            }
                        }
                        let _ = stream.write_all(
                            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n8\r\nabcdefgh\r\n",
                        ).await;
                        // Deliver a valid chunk before failing or holding the body open.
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
                        let _ = stream.write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\nab",
                        ).await;
                    }
                    let _ = stream.shutdown().await;
                }
            });
            let hits = Arc::new(AtomicUsize::new(0));
            let seen = Arc::clone(&hits);
            let retry0 = Arc::new(AtomicUsize::new(0));
            let retry1 = Arc::new(AtomicUsize::new(0));
            let concurrent = Arc::new(tokio::sync::Barrier::new(2));
            let concurrent_retries = Arc::new(AtomicUsize::new(0));
            let first_response_gate = Arc::new(Mutex::new(None::<Arc<tokio::sync::Barrier>>));
            let response_gate = Arc::clone(&first_response_gate);
            let server =
                Server::bind(&"127.0.0.1:0".parse().unwrap()).serve(make_service_fn(move |_| {
                    let hits = Arc::clone(&seen);
                    let retry0 = Arc::clone(&retry0);
                    let retry1 = Arc::clone(&retry1);
                    let concurrent = Arc::clone(&concurrent);
                    let concurrent_retries = Arc::clone(&concurrent_retries);
                    let response_gate = Arc::clone(&response_gate);
                    async move {
                        Ok::<_, std::convert::Infallible>(service_fn(
                            move |request: hyper::Request<Body>| {
                                hits.fetch_add(1, Ordering::SeqCst);
                                let path = request.uri().path().to_string();
                                let retry0 = Arc::clone(&retry0);
                                let retry1 = Arc::clone(&retry1);
                                let concurrent = Arc::clone(&concurrent);
                                let concurrent_retries = Arc::clone(&concurrent_retries);
                                let response_gate = Arc::clone(&response_gate);
                                async move {
                                    let gate = response_gate.lock().take();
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
                                            concurrent.wait().await;
                                            Response::new(Body::from("abcdefgh"))
                                        }
                                        "/concurrent_retry" => {
                                            if concurrent_retries.fetch_add(1, Ordering::SeqCst) < 2
                                            {
                                                concurrent.wait().await;
                                                Response::new(Body::from("ab"))
                                            } else {
                                                concurrent.wait().await;
                                                Response::new(Body::from("abcde"))
                                            }
                                        }
                                        "/short" => Response::new(Body::from("ab")),
                                        "/long" => Response::new(Body::from("abcd")),
                                        "/long0" => Response::new(Body::from("aaaa")),
                                        "/long1" => Response::new(Body::from("bbbb")),
                                        "/retry0" => {
                                            if retry0.fetch_add(1, Ordering::SeqCst) == 0 {
                                                Response::new(Body::from("aa"))
                                            } else {
                                                Response::new(Body::from("aaa"))
                                            }
                                        }
                                        "/retry1" => {
                                            if retry1.fetch_add(1, Ordering::SeqCst) == 0 {
                                                Response::new(Body::from("bb"))
                                            } else {
                                                Response::new(Body::from("bbb"))
                                            }
                                        }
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
            std::thread::sleep(Duration::from_millis(20));
            Self {
                hits,
                first_response_gate,
                task,
                addr,
                body_read_hits,
                body_read_task,
                body_read_addr,
            }
        }

        fn url(&self, path: &str) -> String {
            format!("http://{}{}", self.addr, path)
        }

        fn body_read_url(&self) -> String {
            format!("http://{}/", self.body_read_addr)
        }

        fn hit_count(&self) -> usize {
            self.hits.load(std::sync::atomic::Ordering::SeqCst)
        }

        fn body_read_hit_count(&self) -> usize {
            self.body_read_hits
                .load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    impl Drop for LoopbackFixture {
        fn drop(&mut self) {
            self.task.abort();
            self.body_read_task.abort();
        }
    }

    async fn image_run_job_test_app(limits: Limits) -> (Arc<BotState>, Policy, (u64, u64)) {
        let path = std::env::temp_dir().join(format!(
            "image_run_job_{}.db",
            jmodguard::control::random_request_id().unwrap()
        ));
        let process = jmodguard::config::BotProcessConfig {
            image_spam: limits.clone(),
            ..Default::default()
        };
        let app = BotState::new(process, crate::db::Db::open(&path, 2).unwrap()).unwrap();
        crate::db::enroll_guild(&app.db, 1, 1)
            .await
            .unwrap()
            .unwrap();
        let mut rule = crate::defaults::default_rules().remove(1);
        rule.enabled = true;
        rule.dry_run = true;
        rule.params["mode"] = "exact_image_test".into();
        crate::db::upsert_rule(&app.db, 1, "attachment_flood", &rule)
            .await
            .unwrap();
        crate::db::upsert_log_channel(&app.db, 1, "automod", 999)
            .await
            .unwrap();
        app.poll_config_version().await.unwrap();
        let cfg = app.configs.get(&app.db, 1).await.unwrap();
        let policy = policy_for_config(&cfg, cfg.rules.get("attachment_flood").unwrap()).unwrap();
        let token = (cfg.version, cfg.durable_version);
        (app, policy, token)
    }

    fn admit_channel_with_token(
        d: &Detector,
        id: u64,
        channel: u64,
        at: Instant,
        token: (u64, u64),
        policy: &Policy,
    ) -> Option<Job> {
        let mut post = post(id, channel, at, &[1, 2]);
        post.revision = d.revision();
        match d.admit(
            AdmitSubject {
                guild: 1,
                author: 2,
            },
            post,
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

    fn rewrite_job_downloads_shared_pair(job: &mut Job, fixture: &LoopbackFixture) {
        for post in &mut job.posts {
            post.hashes = None;
            for (index, file) in post.files.iter_mut().enumerate() {
                file.size = 3;
                let path = if index % 2 == 0 { "/hash0" } else { "/hash1" };
                file.set_request_uri_str_for_test(&fixture.url(path));
            }
        }
    }

    async fn run_job_capture_automod(
        app: &Arc<BotState>,
        job: Job,
        policy: Policy,
        channel: u64,
    ) -> BTreeMap<String, String> {
        let capture = Arc::new(parking_lot::Mutex::new(Vec::new()));
        crate::logging::with_automod_vars_capture(Arc::clone(&capture), async {
            let permit = app.image_spam.try_acquire_job_slot();
            let ctx = delete_context(Arc::new(
                serenity::http::HttpBuilder::new("token")
                    .ratelimiter_disabled(true)
                    .build(),
            ))
            .await;
            run_job(app, &ctx, job, policy, channel, permit).await;
        })
        .await;
        let notices = capture.lock().clone();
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

    async fn run_incomplete_gate_case(limits: Limits, uri: &str, file_size: u64, evidence: &str) {
        let (app, policy, token) = image_run_job_test_app(limits).await;
        let now = Instant::now();
        let mut job = admit_three_channel_job(&app.image_spam, token, &policy, now);
        clear_stored_hashes(&app.image_spam);
        rewrite_job_downloads(&mut job, uri, file_size);
        let vars = run_job_capture_automod(&app, job, policy, 102).await;
        assert_incomplete_automod(&vars, evidence);
    }

    #[tokio::test]
    async fn run_job_notice_process_budget_gate() {
        let (app, policy, token) = image_run_job_test_app(Limits {
            requests_per_minute: 5,
            requests_per_guild_minute: 100,
            requests_per_author_minute: 100,
            ..Limits::default()
        })
        .await;
        let now = app.image_spam.freeze_clock();
        let mut job = admit_three_channel_job(&app.image_spam, token, &policy, now);
        clear_stored_hashes(&app.image_spam);
        for post in &mut job.posts {
            post.hashes = None;
        }
        let vars = run_job_capture_automod(&app, job, policy, 102).await;
        assert_incomplete_automod(&vars, "Stopped at the process budget");
    }

    #[tokio::test]
    async fn run_job_notice_guild_budget_gate() {
        let (app, policy, token) = image_run_job_test_app(Limits {
            requests_per_minute: 100,
            requests_per_guild_minute: 5,
            requests_per_author_minute: 100,
            ..Limits::default()
        })
        .await;
        let now = app.image_spam.freeze_clock();
        let mut job = admit_three_channel_job(&app.image_spam, token, &policy, now);
        clear_stored_hashes(&app.image_spam);
        for post in &mut job.posts {
            post.hashes = None;
        }
        let vars = run_job_capture_automod(&app, job, policy, 102).await;
        assert_incomplete_automod(&vars, "Stopped at the guild request budget");
    }

    #[tokio::test]
    async fn run_job_notice_author_budget_gate() {
        let (app, policy, token) = image_run_job_test_app(Limits {
            requests_per_minute: 100,
            requests_per_guild_minute: 100,
            requests_per_author_minute: 5,
            ..Limits::default()
        })
        .await;
        let now = app.image_spam.freeze_clock();
        let mut job = admit_three_channel_job(&app.image_spam, token, &policy, now);
        clear_stored_hashes(&app.image_spam);
        for post in &mut job.posts {
            post.hashes = None;
        }
        let vars = run_job_capture_automod(&app, job, policy, 102).await;
        assert_incomplete_automod(&vars, "Stopped at the author request budget");
    }

    #[tokio::test]
    async fn run_job_notice_http_429_gate() {
        let fixture = LoopbackFixture::start();
        run_incomplete_gate_case(
            Limits::default(),
            &fixture.url("/too_many"),
            3,
            "Stopped at HTTP status 429.",
        )
        .await;
        assert_eq!(fixture.hit_count(), 1);
    }

    #[tokio::test]
    async fn run_job_notice_http_302_gate_does_not_follow_location() {
        let fixture = LoopbackFixture::start();
        let before = fixture.hit_count();
        run_incomplete_gate_case(
            Limits::default(),
            &fixture.url("/redirect"),
            3,
            "Stopped at HTTP status 302.",
        )
        .await;
        assert_eq!(fixture.hit_count(), before + 1);
    }

    #[tokio::test]
    async fn run_job_notice_content_encoding_gate() {
        let fixture = LoopbackFixture::start();
        run_incomplete_gate_case(
            Limits::default(),
            &fixture.url("/encoding"),
            3,
            "Stopped because the response was content-encoded.",
        )
        .await;
    }

    fn with_captured_logs<F>(future: F) -> String
    where
        F: std::future::Future<Output = ()>,
    {
        struct CapturedLog(Arc<parking_lot::Mutex<Vec<u8>>>);
        impl std::io::Write for CapturedLog {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl Clone for CapturedLog {
            fn clone(&self) -> Self {
                Self(Arc::clone(&self.0))
            }
        }
        let buffer = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let writer = CapturedLog(Arc::clone(&buffer));
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        tracing::subscriber::with_default(subscriber, || {
            runtime.block_on(future);
        });
        String::from_utf8(buffer.lock().clone()).unwrap()
    }

    #[test]
    fn concurrent_exact_streams_cannot_hash_against_the_same_spare_bytes() {
        for retry in [false, true] {
            let logs = with_captured_logs(async {
                let fixture = LoopbackFixture::start();
                let (app, policy, token) = image_run_job_test_app(Limits {
                    bytes_per_minute: 41,
                    ..Limits::default()
                })
                .await;
                let now = app.image_spam.freeze_clock();
                let mut job = admit_three_channel_job(&app.image_spam, token, &policy, now);
                clear_stored_hashes(&app.image_spam);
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
                    app.image_spam.reserve(&mut job, &policy, now),
                    ReserveOutcome::Ok
                ));
                assert!(matches!(
                    app.image_spam.reserve(&mut job, &policy, now),
                    ReserveOutcome::Ok
                ));
                assert_eq!(app.image_spam.process_budget_bytes(), 36);
                let account = DownloadAccount {
                    guild: 1,
                    author: 2,
                    token,
                };
                let file = &job.posts[0].files[0];
                let (a, b) = tokio::time::timeout(Duration::from_secs(2), async {
                    tokio::join!(
                        hash_for_exact_check(
                            &app.image_spam,
                            account,
                            file,
                            Duration::from_secs(1)
                        ),
                        hash_for_exact_check(
                            &app.image_spam,
                            account,
                            file,
                            Duration::from_secs(1)
                        ),
                    )
                })
                .await
                .expect("both synchronized responses must finish");
                assert_eq!(usize::from(a.is_ok()) + usize::from(b.is_ok()), 1);
                assert_eq!(app.image_spam.process_budget_bytes(), 41);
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
        for retry in [false, true] {
            for ending in ["body_read", "cap", "timeout", "cancel"] {
                let fixture = LoopbackFixture::start();
                let (app, policy, token) = image_run_job_test_app(Limits {
                    bytes_per_minute: 30,
                    max_file_bytes: 8,
                    ..Limits::default()
                })
                .await;
                let now = app.image_spam.freeze_clock();
                let mut job = admit_three_channel_job(&app.image_spam, token, &policy, now);
                clear_stored_hashes(&app.image_spam);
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
                    app.image_spam.reserve(&mut job, &policy, now),
                    ReserveOutcome::Ok
                ));
                let account = DownloadAccount {
                    guild: 1,
                    author: 2,
                    token,
                };
                let file = &job.posts[0].files[0];
                let timeout = if ending == "timeout" {
                    Duration::from_millis(100)
                } else {
                    Duration::from_secs(1)
                };
                let download = hash_for_exact_check(&app.image_spam, account, file, timeout);
                if ending == "cancel" {
                    // The whole-job deadline drops a live body future.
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
                    assert!(
                        matches!(download.await, Err(ExactCheckFailure::Download(error)) if error == expected)
                    );
                }
                assert_eq!(fixture.body_read_hit_count(), if retry { 2 } else { 1 });
                assert_eq!(
                    app.image_spam.process_budget_requests(),
                    if retry { 7 } else { 6 }
                );
                assert_eq!(
                    app.image_spam.process_budget_bytes(),
                    if retry { 26 } else { 23 },
                    "the admitted eight-byte chunk must stay charged: retry={retry}, ending={ending}"
                );
            }
        }
    }

    #[test]
    fn run_job_notice_short_body_gate() {
        let logs = with_captured_logs(async {
            let fixture = LoopbackFixture::start();
            let (app, policy, token) = image_run_job_test_app(Limits::default()).await;
            let now = app.image_spam.freeze_clock();
            let mut job = admit_three_channel_job(&app.image_spam, token, &policy, now);
            clear_stored_hashes(&app.image_spam);
            rewrite_job_downloads(&mut job, &fixture.url("/short"), 3);
            let before = fixture.hit_count();
            let vars = run_job_capture_automod(&app, job, policy, 102).await;
            assert_eq!(
                fixture.hit_count(),
                before + 2,
                "a truncated body is fetched once more and then left unverified"
            );
            assert_incomplete_automod(
                &vars,
                "Stopped because the body length did not match the declared size",
            );
            assert!(
                vars["content"].contains("declared 3") && vars["content"].contains("received 2"),
                "{}",
                vars["content"]
            );
            assert_eq!(app.image_spam.process_budget_requests(), 7);
            assert_eq!(app.image_spam.process_budget_bytes(), 20);
        });
        assert!(logs.contains("declared_size=3"), "{logs}");
        assert!(logs.contains("received_size=2"), "{logs}");
        assert!(logs.contains("size_mismatch"), "{logs}");
        assert!(!logs.contains("http://"), "{logs}");
        assert!(!logs.contains("cdn.discordapp.com"), "{logs}");
    }

    #[test]
    fn run_job_matching_declared_size_verifies() {
        let logs = with_captured_logs(async {
            let fixture = LoopbackFixture::start();
            let (app, policy, token) = image_run_job_test_app(Limits::default()).await;
            let now = app.image_spam.freeze_clock();
            let mut job = admit_three_channel_job(&app.image_spam, token, &policy, now);
            clear_stored_hashes(&app.image_spam);
            rewrite_job_downloads_shared_pair(&mut job, &fixture);
            let before = fixture.hit_count();
            let vars = run_job_capture_automod(&app, job, policy, 102).await;
            assert_eq!(fixture.hit_count(), before + 6);
            let notice = automod_notice(&vars);
            assert!(
                notice.contains("Verified identical image bytes"),
                "{notice}"
            );
            assert!(!notice.contains("Exact image check incomplete"), "{notice}");
            assert!(
                notice.contains("9834876dcfb05cb167a5c24953eba58c4ac89b1adf57f28f2f9d09af107ee8f0"),
                "{notice}"
            );
            assert!(
                notice.contains("3e744b9dc39389baf0c5a0660589b8402f3dbb49b89b3e75f2c9355852a3c677"),
                "{notice}"
            );
            assert_eq!(app.image_spam.process_budget_requests(), 6);
            assert_eq!(app.image_spam.process_budget_bytes(), 18);
        });
        assert!(!logs.contains("declared_size"), "{logs}");
        assert!(!logs.contains("size_mismatch"), "{logs}");
    }

    #[test]
    fn run_job_declared_smaller_completed_body_is_hashed() {
        let logs = with_captured_logs(async {
            let fixture = LoopbackFixture::start();
            let (app, policy, token) = image_run_job_test_app(Limits::default()).await;
            let now = app.image_spam.freeze_clock();
            let mut job = admit_three_channel_job(&app.image_spam, token, &policy, now);
            clear_stored_hashes(&app.image_spam);
            rewrite_job_downloads_pair(&mut job, &fixture, 3, "/long0", "/long1");
            let before = fixture.hit_count();
            let vars = run_job_capture_automod(&app, job, policy, 102).await;
            assert_eq!(
                fixture.hit_count(),
                before + 6,
                "a completed body within the cap is hashed without a retry"
            );
            let notice = automod_notice(&vars);
            assert!(
                notice.contains("Verified identical image bytes"),
                "{notice}"
            );
            assert!(!notice.contains("Exact image check incomplete"), "{notice}");
            assert!(
                notice.contains("61be55a8e2f6b4e172338bddf184d6dbee29c98853e0a0485ecee7f27b9af0b4"),
                "{notice}"
            );
            assert!(
                notice.contains("81cc5b17018674b401b42f35ba07bb79e211239c23bffe658da1577e3e646877"),
                "{notice}"
            );
            assert!(!notice.contains("http://"), "{notice}");
            assert_eq!(app.image_spam.process_budget_requests(), 6);
            assert_eq!(app.image_spam.process_budget_bytes(), 24);
        });
        assert!(logs.contains("declared_size=3"), "{logs}");
        assert!(logs.contains("received_size=4"), "{logs}");
        assert!(!logs.contains("http://"), "{logs}");
        assert!(!logs.contains("cdn.discordapp.com"), "{logs}");
    }

    #[test]
    fn run_job_short_body_retry_uses_the_second_fetch() {
        let logs = with_captured_logs(async {
            let fixture = LoopbackFixture::start();
            let (app, policy, token) = image_run_job_test_app(Limits::default()).await;
            let now = app.image_spam.freeze_clock();
            let mut job = admit_three_channel_job(&app.image_spam, token, &policy, now);
            clear_stored_hashes(&app.image_spam);
            rewrite_job_downloads_pair(&mut job, &fixture, 3, "/retry0", "/retry1");
            let before = fixture.hit_count();
            let vars = run_job_capture_automod(&app, job, policy, 102).await;
            assert_eq!(
                fixture.hit_count(),
                before + 8,
                "each short body is fetched once more and the second body is hashed"
            );
            let notice = automod_notice(&vars);
            assert!(
                notice.contains("Verified identical image bytes"),
                "{notice}"
            );
            assert!(!notice.contains("Exact image check incomplete"), "{notice}");
            assert!(
                notice.contains("9834876dcfb05cb167a5c24953eba58c4ac89b1adf57f28f2f9d09af107ee8f0"),
                "{notice}"
            );
            assert!(
                notice.contains("3e744b9dc39389baf0c5a0660589b8402f3dbb49b89b3e75f2c9355852a3c677"),
                "{notice}"
            );
            assert!(
                !notice
                    .contains("961b6dd3ede3cb8ecbaacbd68de040cd78eb2ed5889130cceb4c49268ea4d506"),
                "{notice}"
            );
            assert_eq!(fixture.hit_count(), before + 8);
            assert_eq!(app.image_spam.process_budget_requests(), 8);
            assert_eq!(app.image_spam.process_budget_bytes(), 24);
            assert_eq!(app.image_spam.guild_budget_requests(1), 8);
            assert_eq!(app.image_spam.author_budget_requests(1, 2), 8);
        });
        assert!(!logs.contains("size_mismatch"), "{logs}");
    }

    async fn run_job_current_budget_window_case(scope: &str) {
        let fixture = LoopbackFixture::start();
        let gate = Arc::new(tokio::sync::Barrier::new(2));
        *fixture.first_response_gate.lock() = Some(Arc::clone(&gate));
        let (app, policy, token) = image_run_job_test_app(Limits {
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
                rewrite_job_downloads_pair(&mut job, &fixture, 3, "/long0", "/long1");
            }
            "retry-retention" => {
                rewrite_job_downloads_pair(&mut job, &fixture, 3, "/retry0", "/retry1");
            }
            _ => rewrite_job_downloads(&mut job, &fixture.url("/short"), 3),
        }
        {
            let mut state = app.image_spam.state.lock();
            state.budget.start = now - Duration::from_secs(60);
        }
        let expire_after_reservation = async {
            gate.wait().await;
            {
                let mut state = app.image_spam.state.lock();
                assert_eq!((state.budget.requests, state.budget.bytes), (6, 18));
                let reserved_at = state.budget.start;
                assert!(reserved_at >= now);
                // Model expiry during the real HTTP await. The captured job-start
                // clock precedes expiry; the next actual admission follows it.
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
                run_job_capture_automod(&app, job, policy, 102),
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
            let notice = automod_notice(&vars);
            assert!(
                notice.contains("Verified identical image bytes"),
                "{notice}"
            );
            let digest = if scope == "retry-retention" {
                "9834876dcfb05cb167a5c24953eba58c4ac89b1adf57f28f2f9d09af107ee8f0"
            } else {
                "61be55a8e2f6b4e172338bddf184d6dbee29c98853e0a0485ecee7f27b9af0b4"
            };
            assert!(notice.contains(digest), "{notice}");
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
            "{scope}: newly admitted charges must survive the next current-window read"
        );
        assert_eq!(app.image_spam.guild_budget_requests(1), expected_requests);
        assert_eq!(
            app.image_spam.author_budget_requests(1, 2),
            expected_requests
        );
    }

    #[tokio::test]
    async fn run_job_current_budget_window_process_retry() {
        run_job_current_budget_window_case("process").await;
    }

    #[tokio::test]
    async fn run_job_current_budget_window_guild_retry() {
        run_job_current_budget_window_case("guild").await;
    }

    #[tokio::test]
    async fn run_job_current_budget_window_author_retry() {
        run_job_current_budget_window_case("author").await;
    }

    #[tokio::test]
    async fn run_job_current_budget_window_extra_byte_admission() {
        run_job_current_budget_window_case("bytes").await;
    }

    #[tokio::test]
    async fn run_job_current_budget_window_retry_charge_retention() {
        run_job_current_budget_window_case("retry-retention").await;
    }

    #[tokio::test]
    async fn run_job_current_budget_window_extra_charge_retention() {
        run_job_current_budget_window_case("extra-retention").await;
    }

    #[test]
    fn run_job_oversized_body_is_rejected_without_retry() {
        let logs = with_captured_logs(async {
            let fixture = LoopbackFixture::start();
            let before = fixture.hit_count();
            run_incomplete_gate_case(
                Limits {
                    max_file_bytes: 3,
                    ..Limits::default()
                },
                &fixture.url("/long"),
                3,
                "Stopped because the body length did not match the declared size",
            )
            .await;
            assert_eq!(
                fixture.hit_count(),
                before + 1,
                "a body over the file cap is not retried"
            );
        });
        assert!(logs.contains("declared_size=3"), "{logs}");
        assert!(logs.contains("received_size=4"), "{logs}");
        assert!(logs.contains("size_mismatch"), "{logs}");
        assert!(!logs.contains("http://"), "{logs}");
    }

    #[test]
    fn run_job_short_body_retry_stops_when_request_budget_is_full() {
        let logs = with_captured_logs(async {
            let fixture = LoopbackFixture::start();
            let (app, policy, token) = image_run_job_test_app(Limits {
                requests_per_minute: 6,
                requests_per_guild_minute: 6,
                requests_per_author_minute: 6,
                ..Limits::default()
            })
            .await;
            let now = app.image_spam.freeze_clock();
            let mut job = admit_three_channel_job(&app.image_spam, token, &policy, now);
            clear_stored_hashes(&app.image_spam);
            rewrite_job_downloads(&mut job, &fixture.url("/short"), 3);
            let before = fixture.hit_count();
            let vars = run_job_capture_automod(&app, job, policy, 102).await;
            assert_eq!(
                fixture.hit_count(),
                before + 1,
                "a retry GET is not sent when the request budget is already full"
            );
            assert_eq!(app.image_spam.process_budget_requests(), 6);
            assert_eq!(app.image_spam.guild_budget_requests(1), 6);
            assert_eq!(app.image_spam.author_budget_requests(1, 2), 6);
            assert_incomplete_automod(&vars, "Stopped at the process budget");
        });
        assert!(logs.contains("process_budget"), "{logs}");
        assert!(!logs.contains("http://"), "{logs}");
    }

    #[test]
    fn run_job_short_body_retry_stops_at_guild_request_budget() {
        let logs = with_captured_logs(async {
            let fixture = LoopbackFixture::start();
            let (app, policy, token) = image_run_job_test_app(Limits {
                requests_per_minute: 100,
                requests_per_guild_minute: 6,
                requests_per_author_minute: 100,
                ..Limits::default()
            })
            .await;
            let now = app.image_spam.freeze_clock();
            let mut job = admit_three_channel_job(&app.image_spam, token, &policy, now);
            clear_stored_hashes(&app.image_spam);
            rewrite_job_downloads(&mut job, &fixture.url("/short"), 3);
            let before = fixture.hit_count();
            let vars = run_job_capture_automod(&app, job, policy, 102).await;
            assert_eq!(fixture.hit_count(), before + 1);
            assert_eq!(app.image_spam.process_budget_requests(), 6);
            assert_eq!(app.image_spam.guild_budget_requests(1), 6);
            assert_eq!(app.image_spam.author_budget_requests(1, 2), 6);
            assert_incomplete_automod(&vars, "Stopped at the guild request budget");
        });
        assert!(logs.contains("guild_budget"), "{logs}");
        assert!(!logs.contains("http://"), "{logs}");
    }

    #[test]
    fn run_job_short_body_retry_stops_at_author_request_budget() {
        let logs = with_captured_logs(async {
            let fixture = LoopbackFixture::start();
            let (app, policy, token) = image_run_job_test_app(Limits {
                requests_per_minute: 100,
                requests_per_guild_minute: 100,
                requests_per_author_minute: 6,
                ..Limits::default()
            })
            .await;
            let now = app.image_spam.freeze_clock();
            let mut job = admit_three_channel_job(&app.image_spam, token, &policy, now);
            clear_stored_hashes(&app.image_spam);
            rewrite_job_downloads(&mut job, &fixture.url("/short"), 3);
            let before = fixture.hit_count();
            let vars = run_job_capture_automod(&app, job, policy, 102).await;
            assert_eq!(fixture.hit_count(), before + 1);
            assert_eq!(app.image_spam.process_budget_requests(), 6);
            assert_eq!(app.image_spam.guild_budget_requests(1), 6);
            assert_eq!(app.image_spam.author_budget_requests(1, 2), 6);
            assert_incomplete_automod(&vars, "Stopped at the author request budget");
        });
        assert!(logs.contains("author_budget"), "{logs}");
        assert!(!logs.contains("http://"), "{logs}");
    }

    #[test]
    fn run_job_longer_body_stops_when_byte_budget_covers_only_the_declared_size() {
        let logs = with_captured_logs(async {
            let fixture = LoopbackFixture::start();
            let (app, policy, token) = image_run_job_test_app(Limits {
                bytes_per_minute: 18,
                ..Limits::default()
            })
            .await;
            let now = app.image_spam.freeze_clock();
            let mut job = admit_three_channel_job(&app.image_spam, token, &policy, now);
            clear_stored_hashes(&app.image_spam);
            rewrite_job_downloads_pair(&mut job, &fixture, 3, "/long0", "/long1");
            let before = fixture.hit_count();
            let vars = run_job_capture_automod(&app, job, policy, 102).await;
            assert_eq!(
                fixture.hit_count(),
                before + 1,
                "a longer body is not hashed when the byte budget only covers the declared size"
            );
            assert_eq!(app.image_spam.process_budget_requests(), 6);
            assert_eq!(app.image_spam.process_budget_bytes(), 18);
            assert_incomplete_automod(
                &vars,
                "Stopped at the process budget (6/120 requests, 18/18 bytes).",
            );
            let notice = automod_notice(&vars);
            assert!(
                !notice
                    .contains("61be55a8e2f6b4e172338bddf184d6dbee29c98853e0a0485ecee7f27b9af0b4"),
                "{notice}"
            );
        });
        assert!(logs.contains("process_budget"), "{logs}");
        assert!(!logs.contains("received_size=4"), "{logs}");
        assert!(!logs.contains("process request budget"), "{logs}");
        assert!(!logs.contains("http://"), "{logs}");
    }

    fn byte_denial_keeps_its_budget_window(retry: bool) {
        let logs = with_captured_logs(async {
            let fixture = LoopbackFixture::start();
            let byte_limit = if retry { 20 } else { 18 };
            let (app, policy, token) = image_run_job_test_app(Limits {
                bytes_per_minute: byte_limit,
                ..Limits::default()
            })
            .await;
            let detector = &app.image_spam;
            let started = Instant::now();
            let mut job = admit_three_channel_job(detector, token, &policy, started);
            clear_stored_hashes(detector);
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
                token,
            };
            let failure = hash_for_exact_check(
                detector,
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

            // Model another job renewing and charging the process window before
            // run_job renders this download failure. No clock sleeps or HTTP mocks.
            detector.state.lock().budget.start = Instant::now() - Duration::from_secs(60);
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

    #[test]
    fn initial_byte_denial_keeps_its_budget_window() {
        byte_denial_keeps_its_budget_window(false);
    }

    #[test]
    fn retry_byte_denial_keeps_its_budget_window() {
        byte_denial_keeps_its_budget_window(true);
    }

    #[tokio::test]
    async fn run_job_notice_timeout_gate() {
        let fixture = LoopbackFixture::start();
        run_incomplete_gate_case(
            Limits {
                timeout_secs: 1,
                ..Limits::default()
            },
            &fixture.url("/slow"),
            3,
            "Stopped at the 1s download deadline",
        )
        .await;
    }

    #[tokio::test]
    async fn run_job_notice_transport_gate() {
        run_incomplete_gate_case(
            Limits::default(),
            "http://127.0.0.1:1/unreachable",
            3,
            "Stopped because the download failed before a response.",
        )
        .await;
    }

    #[test]
    fn run_job_notice_body_read_gate() {
        struct CapturedLog(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for CapturedLog {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl Clone for CapturedLog {
            fn clone(&self) -> Self {
                Self(Arc::clone(&self.0))
            }
        }
        let evidence = "Stopped because the response body could not be read.";
        let buffer = Arc::new(Mutex::new(Vec::new()));
        let writer = CapturedLog(Arc::clone(&buffer));
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        tracing::subscriber::with_default(subscriber, || {
            runtime.block_on(async {
                let fixture = LoopbackFixture::start();
                let (app, policy, token) = image_run_job_test_app(Limits::default()).await;
                let now = app.image_spam.freeze_clock();
                let mut job = admit_three_channel_job(&app.image_spam, token, &policy, now);
                clear_stored_hashes(&app.image_spam);
                rewrite_job_downloads(&mut job, &fixture.body_read_url(), 3);
                let vars = run_job_capture_automod(&app, job, policy, 102).await;
                assert_incomplete_automod(&vars, evidence);
                let notice = automod_notice(&vars);
                assert!(notice.contains(evidence), "{notice}");
                assert!(!notice.contains("before a response"), "{notice}");
                assert!(
                    vars["content"].contains(evidence),
                    "content={} expected={evidence}",
                    vars["content"]
                );
                let output = String::from_utf8(buffer.lock().clone()).unwrap();
                let warning = output
                    .lines()
                    .find(|line| line.contains("body_read"))
                    .unwrap_or_else(|| panic!("missing body_read warning in log output: {output}"));
                assert!(warning.contains(evidence), "{warning}");
                assert!(!warning.contains("before a response"), "{warning}");
                assert!(!warning.contains("http://"), "{warning}");
                assert!(!warning.contains("127.0.0.1"), "{warning}");
                assert!(!warning.contains("sha256"), "{warning}");
                assert_eq!(fixture.body_read_hit_count(), 1);
            });
        });
    }

    #[tokio::test]
    async fn run_job_notice_comparison_budget_gate() {
        let (app, policy, token) = image_run_job_test_app(Limits {
            comparison_steps: 1,
            ..Limits::default()
        })
        .await;
        let now = app.image_spam.freeze_clock();
        let mut job = admit_three_channel_job(&app.image_spam, token, &policy, now);
        for post in &mut job.posts {
            post.hashes = Some(vec![[1; 32], [2; 32]]);
        }
        let vars = run_job_capture_automod(&app, job, policy, 102).await;
        assert_incomplete_automod(&vars, "Stopped at the comparison step budget");
    }

    #[test]
    fn suppressed_repeat_logs_without_a_second_automod_notice() {
        struct CapturedLog(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for CapturedLog {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl Clone for CapturedLog {
            fn clone(&self) -> Self {
                Self(Arc::clone(&self.0))
            }
        }
        let buffer = Arc::new(Mutex::new(Vec::new()));
        let writer = CapturedLog(Arc::clone(&buffer));
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let capture = Arc::new(parking_lot::Mutex::new(Vec::new()));
        tracing::subscriber::with_default(subscriber, || {
            runtime.block_on(async {
                let (app, policy, token) = image_run_job_test_app(Limits {
                    requests_per_minute: 100,
                    requests_per_guild_minute: 100,
                    requests_per_author_minute: 5,
                    ..Limits::default()
                })
                .await;
                let now = app.image_spam.freeze_clock();
                let mut first = admit_three_channel_job(&app.image_spam, token, &policy, now);
                clear_stored_hashes(&app.image_spam);
                for post in &mut first.posts {
                    post.hashes = None;
                }
                let ctx = delete_context(Arc::new(
                    serenity::http::HttpBuilder::new("token")
                        .ratelimiter_disabled(true)
                        .build(),
                ))
                .await;
                crate::logging::with_automod_vars_capture(Arc::clone(&capture), async {
                    let permit = app.image_spam.try_acquire_job_slot();
                    run_job(&app, &ctx, first, policy.clone(), 102, permit).await;
                    let mut second =
                        admit_channel_with_token(&app.image_spam, 13, 103, now, token, &policy)
                            .expect("incomplete window still starts a job");
                    for post in &mut second.posts {
                        post.hashes = None;
                    }
                    let permit = app.image_spam.try_acquire_job_slot();
                    run_job(&app, &ctx, second, policy, 103, permit).await;
                })
                .await;
            });
        });
        let notices = capture.lock().clone();
        assert_eq!(notices.len(), 1, "a suppressed repeat must not emit again");
        assert_incomplete_automod(&notices[0], "Stopped at the author request budget");
        let output = String::from_utf8(buffer.lock().clone()).unwrap();
        assert_eq!(
            output.matches("author_budget").count(),
            2,
            "the first notice and the suppressed repeat each log the gate: {output}"
        );
        assert!(!output.contains("cdn.discordapp.com"), "{output}");
        assert!(!output.contains("http://"), "{output}");
        assert!(!output.contains("sha256"), "{output}");
    }

    #[test]
    fn non_match_complete_stores_some_then_failed_job_preserves_hashes() {
        let now = fixture_epoch();
        let d = fixture_detector(Limits::default());
        assert!(admit(&d, 10, 100, now).is_none());
        assert!(matches!(
            d.admit(
                AdmitSubject {
                    guild: 1,
                    author: 2,
                },
                post(11, 101, now, &[1, 2]),
                (0, 0),
                &policy(),
                now,
                false
            ),
            AdmitOutcome::Admitted
        ));
        let posts = d.state.lock().guilds[&1].authors[&2].posts.clone();
        let job = Job {
            guild: 1,
            author: 2,
            token: (0, 0),
            posts: posts
                .into_iter()
                .map(|mut post| {
                    post.hashes = Some(vec![[1; 32], [2; 32]]);
                    post
                })
                .collect(),
        };
        assert_eq!(
            d.complete(job, &policy(), false, transport_gate(), now),
            CompleteOutcome::Dropped
        );
        let stored = d.state.lock().guilds[&1].authors[&2].posts[0]
            .hashes
            .clone()
            .expect("first job stores hashes");
        let posts = d.state.lock().guilds[&1].authors[&2].posts.clone();
        let failed = Job {
            guild: 1,
            author: 2,
            token: (0, 0),
            posts: posts
                .into_iter()
                .map(|mut post| {
                    post.hashes = None;
                    post
                })
                .collect(),
        };
        assert!(matches!(
            d.complete(failed, &policy(), true, transport_gate(), now),
            CompleteOutcome::NoMatch
        ));
        assert_eq!(
            d.state.lock().guilds[&1].authors[&2].posts[0].hashes,
            Some(stored)
        );
    }

    #[test]
    fn verified_window_blocks_late_none_or_different_some_hash_writebacks() {
        let now = fixture_epoch();
        let d = fixture_detector(Limits::default());
        complete_report(&d, job(&d, now), &policy(), false, now).unwrap();
        let stored = d.state.lock().guilds[&1].authors[&2].posts[0]
            .hashes
            .clone()
            .unwrap();
        let posts = d.state.lock().guilds[&1].authors[&2].posts.clone();
        let none_job = Job {
            guild: 1,
            author: 2,
            token: (0, 0),
            posts: posts
                .into_iter()
                .map(|mut post| {
                    post.hashes = None;
                    post
                })
                .collect(),
        };
        assert_eq!(
            d.complete(none_job, &policy(), true, transport_gate(), now),
            CompleteOutcome::Dropped
        );
        let different = Job {
            guild: 1,
            author: 2,
            token: (0, 0),
            posts: d.state.lock().guilds[&1].authors[&2]
                .posts
                .clone()
                .into_iter()
                .map(|mut post| {
                    post.hashes = Some(vec![[9; 32]]);
                    post
                })
                .collect(),
        };
        assert_eq!(
            d.complete(different, &policy(), false, transport_gate(), now),
            CompleteOutcome::Dropped
        );
        assert_eq!(
            d.state.lock().guilds[&1].authors[&2].posts[0].hashes,
            Some(stored)
        );
    }

    #[test]
    fn stored_some_survives_unverified_none_and_second_unverified_is_suppressed() {
        let now = fixture_epoch();
        let d = fixture_detector(Limits::default());
        assert!(admit(&d, 10, 100, now).is_none());
        assert!(matches!(
            d.admit(
                AdmitSubject {
                    guild: 1,
                    author: 2,
                },
                post(11, 101, now, &[1, 2]),
                (0, 0),
                &policy(),
                now,
                false
            ),
            AdmitOutcome::Admitted
        ));
        let posts = d.state.lock().guilds[&1].authors[&2].posts.clone();
        let store = Job {
            guild: 1,
            author: 2,
            token: (0, 0),
            posts: posts
                .into_iter()
                .map(|mut post| {
                    post.hashes = Some(vec![[4; 32], [5; 32]]);
                    post
                })
                .collect(),
        };
        assert_eq!(
            d.complete(store, &policy(), false, transport_gate(), now),
            CompleteOutcome::Dropped
        );
        assert!(
            d.state.lock().guilds[&1].authors[&2].posts[0]
                .hashes
                .is_some()
        );
        let mut pending = job(&d, now);
        {
            let mut state = d.state.lock();
            let newest = state
                .guilds
                .get_mut(&1)
                .unwrap()
                .authors
                .get_mut(&2)
                .unwrap();
            newest.posts.last_mut().unwrap().hashes = None;
        }
        for post in &mut pending.posts {
            post.hashes = None;
        }
        assert!(matches!(
            d.complete(pending, &policy(), true, transport_gate(), now),
            CompleteOutcome::Report(Report::Unverified(_))
        ));
        assert!(
            d.state.lock().guilds[&1].authors[&2].posts[0]
                .hashes
                .is_some()
        );
        let mut again = admit(&d, 13, 103, now).expect("still in incomplete window");
        for post in &mut again.posts {
            post.hashes = None;
        }
        assert!(matches!(
            d.complete(again, &policy(), true, transport_gate(), now),
            CompleteOutcome::Suppressed(_)
        ));
    }

    #[test]
    fn incomplete_parked_author_restores_and_suppresses_second_failure() {
        let now = fixture_epoch();
        let d = fixture_detector(Limits::default());
        let mut pending = job(&d, now);
        for post in &mut pending.posts {
            post.hashes = None;
        }
        clear_stored_hashes(&d);
        assert!(matches!(
            d.complete(pending, &policy(), true, transport_gate(), now),
            CompleteOutcome::Report(Report::Unverified(_))
        ));
        let until = d.state.lock().guilds[&1].authors[&2].reported_until;
        d.invalidate_author(1, 2);
        assert!(
            d.state.lock().guilds[&1].watermarks[&2]
                .notice
                .is_incomplete()
        );
        assert_eq!(
            d.state.lock().guilds[&1].watermarks[&2].reported_until,
            until
        );
        let mut p = post(20, 120, now, &[1, 2]);
        p.revision = d.revision();
        assert!(matches!(
            d.admit(
                AdmitSubject {
                    guild: 1,
                    author: 2
                },
                p,
                (0, 0),
                &policy(),
                now,
                false
            ),
            AdmitOutcome::Admitted | AdmitOutcome::Matched(_)
        ));
        assert!(admit(&d, 21, 121, now).is_none());
        let mut second = admit(&d, 22, 122, now).expect("job after restore");
        for post in &mut second.posts {
            post.hashes = None;
        }
        clear_stored_hashes(&d);
        assert_eq!(
            d.complete(second, &policy(), true, transport_gate(), now),
            CompleteOutcome::Suppressed(transport_gate())
        );
    }

    #[test]
    fn partial_job_writes_only_posts_with_some_hashes() {
        let now = fixture_epoch();
        let d = fixture_detector(Limits::default());
        job(&d, now);
        clear_stored_hashes(&d);
        let posts = d.state.lock().guilds[&1].authors[&2].posts.clone();
        let job = Job {
            guild: 1,
            author: 2,
            token: (0, 0),
            posts: posts
                .into_iter()
                .enumerate()
                .map(|(index, mut post)| {
                    if index == 0 {
                        post.hashes = Some(vec![[7; 32], [8; 32]]);
                    } else {
                        post.hashes = None;
                    }
                    post
                })
                .collect(),
        };
        let _ = d.complete(job, &policy(), true, transport_gate(), now);
        let bucket = &d.state.lock().guilds[&1].authors[&2].posts;
        assert!(bucket[0].hashes.is_some());
        assert!(bucket[1].hashes.is_none());
        assert!(bucket[2].hashes.is_none());
    }

    #[test]
    fn verified_parked_watermark_clears_blocked_flag_and_blocks_admit_until_retryable() {
        let now = fixture_epoch();
        let d = fixture_detector(Limits::default());
        let window = complete_verified_window(&d, now);
        d.invalidate_author(1, 2);
        assert!(
            !d.state.lock().guilds[&1].watermarks[&2]
                .notice
                .is_incomplete()
        );
        let mut p = post(20, 120, now, &[1, 2]);
        p.revision = d.revision();
        assert!(matches!(
            d.admit(
                AdmitSubject {
                    guild: 1,
                    author: 2
                },
                p,
                (0, 0),
                &policy(),
                now,
                false
            ),
            AdmitOutcome::Admitted
        ));
        assert!(!d.state.lock().guilds[&1].authors[&2].notice.is_incomplete());
        assert!(admit(&d, 21, 121, now).is_none());
        let retry_at = now + Duration::from_secs(1);
        finish_verified_report_window(
            &d,
            1,
            2,
            window,
            crate::spam_actions::ReportDisposition::Retryable,
            retry_at,
        );
        assert!(admit(&d, 22, 122, retry_at).is_some());
    }

    #[test]
    fn reserve_success_then_failed_complete_keeps_budget_charged() {
        let now = fixture_epoch();
        let d = fixture_detector(Limits {
            requests_per_author_minute: 20,
            ..Limits::default()
        });
        let mut job = job(&d, now);
        for post in &mut job.posts {
            post.hashes = None;
        }
        clear_stored_hashes(&d);
        assert!(matches!(
            d.reserve(&mut job, &policy(), now),
            ReserveOutcome::Ok
        ));
        let charged = d.author_budget_requests(1, 2);
        assert!(charged > 0);
        let mut pending = job;
        for post in &mut pending.posts {
            post.hashes = None;
        }
        assert!(matches!(
            d.complete(pending, &policy(), true, transport_gate(), now),
            CompleteOutcome::Report(Report::Unverified(_))
        ));
        assert_eq!(d.author_budget_requests(1, 2), charged);
    }

    #[test]
    fn reserve_skips_posts_that_already_have_hashes() {
        let now = fixture_epoch();
        let d = fixture_detector(Limits::default());
        let mut job = job(&d, now);
        clear_stored_hashes(&d);
        for (index, post) in job.posts.iter_mut().enumerate() {
            if index == 0 {
                post.hashes = Some(vec![[1; 32], [2; 32]]);
            } else {
                post.hashes = None;
            }
        }
        let before = d.process_budget_requests();
        assert!(matches!(
            d.reserve(&mut job, &policy(), now),
            ReserveOutcome::Ok
        ));
        let files_without_hashes = job
            .posts
            .iter()
            .filter(|p| p.hashes.is_none())
            .map(|p| p.files.len())
            .sum::<usize>();
        assert_eq!(
            d.process_budget_requests(),
            before + files_without_hashes as u64
        );
    }

    #[test]
    fn prune_past_keep_drops_watermark_and_guild() {
        let now = fixture_epoch();
        let d = fixture_detector(Limits::default());
        let mut pending = job(&d, now);
        for post in &mut pending.posts {
            post.hashes = None;
        }
        clear_stored_hashes(&d);
        assert!(matches!(
            d.complete(pending, &policy(), true, transport_gate(), now),
            CompleteOutcome::Report(Report::Unverified(_))
        ));
        d.invalidate_author(1, 2);
        assert!(d.state.lock().guilds[&1].watermarks.contains_key(&2));
        d.prune_at(now + KEEP + Duration::from_secs(1));
        assert!(!d.state.lock().guilds.contains_key(&1));
        assert!(admit(&d, 30, 130, now + KEEP + Duration::from_secs(2)).is_none());
    }

    #[test]
    fn reserve_counts_hashes_stored_since_admission() {
        let now = fixture_epoch();
        let covered = fixture_detector(Limits {
            requests_per_minute: 2,
            requests_per_guild_minute: 100,
            requests_per_author_minute: 2,
            ..Limits::default()
        });
        let mut stale = job(&covered, now);
        for post in &mut stale.posts {
            post.hashes = None;
        }
        let before = covered.author_budget_requests(1, 2);
        assert!(matches!(
            covered.reserve(&mut stale, &policy(), now),
            ReserveOutcome::Ok
        ));
        assert!(stale.posts.iter().all(|post| post.hashes.is_some()));
        assert_eq!(covered.author_budget_requests(1, 2), before);

        let partial = fixture_detector(Limits {
            requests_per_minute: 4,
            requests_per_guild_minute: 100,
            requests_per_author_minute: 4,
            ..Limits::default()
        });
        let mut partial_job = job(&partial, now);
        {
            let mut state = partial.state.lock();
            let posts = &mut state
                .guilds
                .get_mut(&1)
                .unwrap()
                .authors
                .get_mut(&2)
                .unwrap()
                .posts;
            for (index, post) in posts.iter_mut().enumerate() {
                if index == 0 {
                    post.hashes = Some(vec![[1; 32], [2; 32]]);
                } else {
                    post.hashes = None;
                }
            }
        }
        for post in &mut partial_job.posts {
            post.hashes = None;
        }
        assert!(matches!(
            partial.reserve(&mut partial_job, &policy(), now),
            ReserveOutcome::Ok
        ));
        assert!(partial_job.posts[0].hashes.is_some());
        assert!(partial_job.posts[1].hashes.is_none());
        assert!(partial_job.posts[2].hashes.is_none());
        assert_eq!(partial.author_budget_requests(1, 2), 4);

        let tight = fixture_detector(Limits {
            requests_per_minute: 100,
            requests_per_guild_minute: 100,
            requests_per_author_minute: 3,
            ..Limits::default()
        });
        let mut tight_job = job(&tight, now);
        {
            let mut state = tight.state.lock();
            let posts = &mut state
                .guilds
                .get_mut(&1)
                .unwrap()
                .authors
                .get_mut(&2)
                .unwrap()
                .posts;
            for (index, post) in posts.iter_mut().enumerate() {
                if index == 0 {
                    post.hashes = Some(vec![[1; 32], [2; 32]]);
                } else {
                    post.hashes = None;
                }
            }
        }
        for post in &mut tight_job.posts {
            post.hashes = None;
        }
        assert!(matches!(
            tight.reserve(&mut tight_job, &policy(), now),
            ReserveOutcome::Miss(AnalysisGate::AuthorBudget { .. })
        ));
        assert_eq!(tight.author_budget_requests(1, 2), 0);
        assert!(tight_job.posts[0].hashes.is_some());
        assert!(tight_job.posts[1].hashes.is_none());
    }

    #[test]
    fn budget_miss_does_not_notify_when_live_hashes_cover_posts() {
        let now = fixture_epoch();
        let d = fixture_detector(Limits::default());
        let policy = policy();
        for (id, channel, values) in [(10, 100, [1, 2]), (11, 101, [3, 4]), (12, 102, [5, 6])] {
            let mut observed = post(id, channel, now, &values);
            observed.revision = d.revision();
            let _ = d.admit(
                AdmitSubject {
                    guild: 1,
                    author: 2,
                },
                observed,
                (0, 0),
                &policy,
                now,
                false,
            );
        }
        let stored: Vec<_> = d.state.lock().guilds[&1].authors[&2]
            .posts
            .iter()
            .map(|post| post.hashes.clone())
            .collect();
        assert!(stored.iter().all(|hashes| hashes.is_some()));
        let mut stale = Job {
            guild: 1,
            author: 2,
            token: (0, 0),
            posts: d.state.lock().guilds[&1].authors[&2].posts.clone(),
        };
        for post in &mut stale.posts {
            post.hashes = None;
        }
        assert_eq!(
            d.complete(stale, &policy, true, transport_gate(), now),
            CompleteOutcome::NoMatch
        );
        assert!(!d.state.lock().guilds[&1].authors[&2].notice.is_incomplete());
        assert_eq!(
            d.state.lock().guilds[&1].authors[&2]
                .posts
                .iter()
                .map(|post| post.hashes.clone())
                .collect::<Vec<_>>(),
            stored
        );
        let mut again = d.state.lock().guilds[&1].authors[&2].posts.clone();
        for post in &mut again {
            post.hashes = None;
        }
        assert_eq!(
            d.complete(
                Job {
                    guild: 1,
                    author: 2,
                    token: (0, 0),
                    posts: again,
                },
                &policy,
                true,
                transport_gate(),
                now,
            ),
            CompleteOutcome::NoMatch
        );
    }

    #[test]
    fn budget_miss_still_notifies_when_a_live_hash_is_missing() {
        let now = fixture_epoch();
        let d = fixture_detector(Limits::default());
        let policy = policy();
        for (id, channel, values) in [(10, 100, [1, 2]), (11, 101, [3, 4]), (12, 102, [5, 6])] {
            let mut observed = post(id, channel, now, &values);
            observed.revision = d.revision();
            let _ = d.admit(
                AdmitSubject {
                    guild: 1,
                    author: 2,
                },
                observed,
                (0, 0),
                &policy,
                now,
                false,
            );
        }
        let kept = d.state.lock().guilds[&1].authors[&2].posts[0]
            .hashes
            .clone();
        {
            let mut state = d.state.lock();
            state
                .guilds
                .get_mut(&1)
                .unwrap()
                .authors
                .get_mut(&2)
                .unwrap()
                .posts[2]
                .hashes = None;
        }
        let mut stale = Job {
            guild: 1,
            author: 2,
            token: (0, 0),
            posts: d.state.lock().guilds[&1].authors[&2].posts.clone(),
        };
        for post in &mut stale.posts {
            post.hashes = None;
        }
        assert!(matches!(
            d.complete(stale, &policy, true, transport_gate(), now),
            CompleteOutcome::Report(Report::Unverified(_))
        ));
        let bucket = &d.state.lock().guilds[&1].authors[&2];
        assert!(bucket.notice.is_incomplete());
        assert_eq!(bucket.posts[0].hashes, kept);
        assert!(bucket.posts[2].hashes.is_none());
    }

    #[test]
    fn release_incomplete_notice_does_not_clear_verified_window() {
        let now = fixture_epoch();
        let d = fixture_detector(Limits::default());
        let window = complete_verified_window(&d, now);
        let until = d.state.lock().guilds[&1].authors[&2].reported_until;
        d.release_incomplete_notice(1, 2, window, now + Duration::from_secs(1));
        assert_eq!(d.state.lock().guilds[&1].authors[&2].reported_until, until);
        assert!(!d.state.lock().guilds[&1].authors[&2].notice.is_incomplete());
    }

    #[test]
    fn release_incomplete_notice_clears_parked_watermark() {
        let now = fixture_epoch();
        let d = fixture_detector(Limits::default());
        let mut pending = job(&d, now);
        for post in &mut pending.posts {
            post.hashes = None;
        }
        clear_stored_hashes(&d);
        assert!(matches!(
            d.complete(pending, &policy(), true, transport_gate(), now),
            CompleteOutcome::Report(Report::Unverified(_))
        ));
        let until = d.state.lock().guilds[&1].authors[&2].reported_until;
        let reservation = ReportWindow {
            token: (0, 0),
            until,
        };
        let wrong = ReportWindow {
            token: (0, 0),
            until: until + Duration::from_secs(1),
        };
        d.release_incomplete_notice(1, 2, wrong, now);
        assert!(d.state.lock().guilds[&1].authors[&2].notice.is_incomplete());
        d.invalidate_author(1, 2);
        assert!(
            d.state.lock().guilds[&1].watermarks[&2]
                .notice
                .is_incomplete()
        );
        d.release_incomplete_notice(1, 2, reservation, now + Duration::from_secs(1));
        assert!(
            !d.state.lock().guilds[&1].watermarks[&2]
                .notice
                .is_incomplete()
        );
        let mut restored = post(20, 120, now, &[1, 2]);
        restored.revision = d.revision();
        let _ = d.admit(
            AdmitSubject {
                guild: 1,
                author: 2,
            },
            restored,
            (0, 0),
            &policy(),
            now + Duration::from_secs(1),
            false,
        );
        assert!(!d.state.lock().guilds[&1].authors[&2].notice.is_incomplete());
    }

    fn budget_miss_limits() -> Limits {
        Limits {
            requests_per_minute: 100,
            requests_per_guild_minute: 100,
            requests_per_author_minute: 5,
            ..Limits::default()
        }
    }

    #[tokio::test]
    async fn undelivered_incomplete_notice_can_be_retried() {
        let (app, policy, token) = image_run_job_test_app(budget_miss_limits()).await;
        let now = app.image_spam.freeze_clock();
        let mut first = admit_three_channel_job(&app.image_spam, token, &policy, now);
        clear_stored_hashes(&app.image_spam);
        for post in &mut first.posts {
            post.hashes = None;
        }
        let ctx = delete_context(Arc::new(
            serenity::http::HttpBuilder::new("token")
                .ratelimiter_disabled(true)
                .build(),
        ))
        .await;
        let permit = app.image_spam.try_acquire_job_slot();
        run_job(&app, &ctx, first, policy.clone(), 102, permit).await;
        assert!(
            !app.image_spam.state.lock().guilds[&1].authors[&2]
                .notice
                .is_incomplete(),
            "a notice that was not sent must not suppress the window"
        );
        let mut second = admit_channel_with_token(&app.image_spam, 13, 103, now, token, &policy)
            .expect("undelivered window still starts a job");
        clear_stored_hashes(&app.image_spam);
        for post in &mut second.posts {
            post.hashes = None;
        }
        let capture = Arc::new(parking_lot::Mutex::new(Vec::new()));
        crate::logging::with_automod_vars_capture(Arc::clone(&capture), async {
            let permit = app.image_spam.try_acquire_job_slot();
            run_job(&app, &ctx, second, policy.clone(), 103, permit).await;
        })
        .await;
        let notices = capture.lock().clone();
        assert_eq!(notices.len(), 1, "the later incomplete check must emit");
        assert_incomplete_automod(&notices[0], "Stopped at the author request budget");
        assert!(
            app.image_spam.state.lock().guilds[&1].authors[&2]
                .notice
                .is_incomplete()
        );
        let mut third = admit_channel_with_token(&app.image_spam, 14, 104, now, token, &policy)
            .expect("delivered window still starts a job");
        clear_stored_hashes(&app.image_spam);
        for post in &mut third.posts {
            post.hashes = None;
        }
        let repeat = Arc::new(parking_lot::Mutex::new(Vec::new()));
        crate::logging::with_automod_vars_capture(Arc::clone(&repeat), async {
            let permit = app.image_spam.try_acquire_job_slot();
            run_job(&app, &ctx, third, policy, 104, permit).await;
        })
        .await;
        assert!(
            repeat.lock().is_empty(),
            "a delivered incomplete notice still suppresses the next one"
        );
    }

    #[tokio::test]
    async fn unconfigured_incomplete_notice_is_not_remembered() {
        let (app, _, _) = image_run_job_test_app(budget_miss_limits()).await;
        crate::db::delete_log_channel(&app.db, 1, "automod")
            .await
            .unwrap();
        app.invalidate_configs();
        app.poll_config_version().await.unwrap();
        let cfg = app.configs.get(&app.db, 1).await.unwrap();
        let policy = policy_for_config(&cfg, cfg.rules.get("attachment_flood").unwrap()).unwrap();
        let token = (cfg.version, cfg.durable_version);
        let now = app.image_spam.freeze_clock();
        let mut first = admit_three_channel_job(&app.image_spam, token, &policy, now);
        clear_stored_hashes(&app.image_spam);
        for post in &mut first.posts {
            post.hashes = None;
        }
        let ctx = delete_context(Arc::new(
            serenity::http::HttpBuilder::new("token")
                .ratelimiter_disabled(true)
                .build(),
        ))
        .await;
        let missed = Arc::new(parking_lot::Mutex::new(Vec::new()));
        crate::logging::with_automod_vars_capture(Arc::clone(&missed), async {
            let permit = app.image_spam.try_acquire_job_slot();
            run_job(&app, &ctx, first, policy.clone(), 102, permit).await;
        })
        .await;
        assert!(
            missed.lock().is_empty(),
            "an unconfigured automod channel must not count as sent"
        );
        assert!(
            !app.image_spam.state.lock().guilds[&1].authors[&2]
                .notice
                .is_incomplete()
        );
        crate::db::upsert_log_channel(&app.db, 1, "automod", 999)
            .await
            .unwrap();
        app.invalidate_configs();
        app.poll_config_version().await.unwrap();
        let cfg = app.configs.get(&app.db, 1).await.unwrap();
        let policy = policy_for_config(&cfg, cfg.rules.get("attachment_flood").unwrap()).unwrap();
        let token = (cfg.version, cfg.durable_version);
        // A new configuration token retires the previous posts, so this is a new window.
        assert!(admit_channel_with_token(&app.image_spam, 30, 300, now, token, &policy).is_none());
        assert!(admit_channel_with_token(&app.image_spam, 31, 301, now, token, &policy).is_none());
        let mut second = admit_channel_with_token(&app.image_spam, 32, 302, now, token, &policy)
            .expect("channel configured later can still notify");
        clear_stored_hashes(&app.image_spam);
        for post in &mut second.posts {
            post.hashes = None;
        }
        let sent = Arc::new(parking_lot::Mutex::new(Vec::new()));
        crate::logging::with_automod_vars_capture(Arc::clone(&sent), async {
            let permit = app.image_spam.try_acquire_job_slot();
            run_job(&app, &ctx, second, policy, 302, permit).await;
        })
        .await;
        let notices = sent.lock().clone();
        assert_eq!(notices.len(), 1);
        assert_incomplete_automod(&notices[0], "Stopped at the author request budget");
    }

    #[tokio::test]
    async fn incomplete_window_followup_can_still_verify_with_sha256_notice() {
        let fixture = LoopbackFixture::start();
        let (app, policy, token) = image_run_job_test_app(Limits::default()).await;
        let now = app.image_spam.freeze_clock();
        let mut pending = admit_three_channel_job(&app.image_spam, token, &policy, now);
        clear_stored_hashes(&app.image_spam);
        rewrite_job_downloads(&mut pending, &fixture.url("/too_many"), 3);
        run_job_capture_automod(&app, pending, policy.clone(), 102).await;
        let mut followup = admit_channel_with_token(&app.image_spam, 13, 103, now, token, &policy)
            .expect("follow-up job");
        clear_stored_hashes(&app.image_spam);
        rewrite_job_downloads_shared_pair(&mut followup, &fixture);
        let capture = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let ctx = delete_context(Arc::new(
            serenity::http::HttpBuilder::new("token")
                .ratelimiter_disabled(true)
                .build(),
        ))
        .await;
        crate::logging::with_automod_vars_capture(Arc::clone(&capture), async {
            let permit = app.image_spam.try_acquire_job_slot();
            run_job(&app, &ctx, followup, policy.clone(), 103, permit).await;
        })
        .await;
        for post in &app.image_spam.state.lock().guilds[&1].authors[&2].posts {
            assert!(post.hashes.is_some(), "downloads must store hashes");
        }
        let notices = capture.lock().clone();
        assert_eq!(
            notices.len(),
            1,
            "the follow-up run_job must emit the verified notice"
        );
        let notice = automod_notice(&notices[0]);
        assert!(
            notice.contains("Verified identical image bytes"),
            "{notice}"
        );
        assert!(notice.contains("sha256"), "{notice}");
        assert!(!notice.contains("Exact image check incomplete"), "{notice}");
        assert!(!notice.contains("http://"), "{notice}");
        assert!(!notice.contains("cdn.discordapp.com"), "{notice}");
        let bucket_posts = app.image_spam.state.lock().guilds[&1].authors[&2]
            .posts
            .clone();
        let post_refs: Vec<_> = bucket_posts
            .iter()
            .filter(|p| live(p, &policy, now))
            .collect();
        let image_match = common_images(&post_refs, &policy, 100_000)
            .expect("compare")
            .expect("proving match after follow-up download");
        assert!(!image_match.proving.is_empty());
        for hash in &image_match.proving {
            let hex: String = hash.iter().map(|byte| format!("{byte:02x}")).collect();
            assert!(
                notices[0]["content"].contains(&hex),
                "emitted evidence missing {hex}: {}",
                notices[0]["content"]
            );
        }
    }

    fn seed_incomplete_notice(d: &Detector, author: u64, token: (u64, u64), now: Instant) {
        let policy = policy();
        let mut pending = None;
        for (id, channel) in [(40, 400), (41, 401), (42, 402)] {
            let mut post = post(id, channel, now, &[1, 2]);
            post.revision = d.revision();
            if let AdmitOutcome::Matched(job) = d.admit(
                AdmitSubject { guild: 1, author },
                post,
                token,
                &policy,
                now,
                false,
            ) {
                pending = Some(job);
            }
        }
        let mut pending = pending.expect("three channel job");
        for post in &mut pending.posts {
            post.hashes = None;
        }
        clear_stored_hashes_for(d, author);
        assert!(matches!(
            d.complete(pending, &policy, true, transport_gate(), now),
            CompleteOutcome::Report(Report::Unverified(_))
        ));
    }

    fn verified_job_for_live_posts(
        d: &Detector,
        author: u64,
        token: (u64, u64),
        policy: &Policy,
        now: Instant,
    ) -> Job {
        let proving = vec![[1u8; 32], [2u8; 32]];
        let posts = d.state.lock().guilds[&1]
            .authors
            .get(&author)
            .expect("author bucket")
            .posts
            .iter()
            .filter(|post| live(post, policy, now))
            .cloned()
            .map(|mut post| {
                post.hashes = Some(proving.clone());
                post
            })
            .collect();
        Job {
            guild: 1,
            author,
            token,
            posts,
        }
    }

    #[tokio::test]
    async fn verified_match_during_incomplete_delivery_does_not_send_the_stale_notice() {
        let (app, policy, token) = image_run_job_test_app(budget_miss_limits()).await;
        let now = app.image_spam.freeze_clock();
        seed_incomplete_notice(&app.image_spam, 3, token, now);
        let mut incomplete = admit_three_channel_job(&app.image_spam, token, &policy, now);
        clear_stored_hashes(&app.image_spam);
        for post in &mut incomplete.posts {
            post.hashes = None;
        }
        let ctx = delete_context(Arc::new(
            serenity::http::HttpBuilder::new("token")
                .ratelimiter_disabled(true)
                .build(),
        ))
        .await;
        let capture = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let pause = crate::logging::AutomodEmitPause::new();
        let pause_for_spawn = Arc::clone(&pause);
        let capture_for_spawn = Arc::clone(&capture);
        let app_for_spawn = Arc::clone(&app);
        let policy_for_spawn = policy.clone();
        let incomplete_handle = tokio::spawn(async move {
            crate::logging::with_automod_vars_capture(capture_for_spawn, async {
                crate::logging::with_automod_emit_pause(pause_for_spawn, async {
                    let permit = app_for_spawn.image_spam.try_acquire_job_slot();
                    let ctx = delete_context(Arc::new(
                        serenity::http::HttpBuilder::new("token")
                            .ratelimiter_disabled(true)
                            .build(),
                    ))
                    .await;
                    run_job(
                        &app_for_spawn,
                        &ctx,
                        incomplete,
                        policy_for_spawn,
                        102,
                        permit,
                    )
                    .await;
                })
                .await
            })
            .await
        });
        pause.wait_entered().await;
        let verified = verified_job_for_live_posts(&app.image_spam, 2, token, &policy, now);
        crate::logging::with_automod_vars_capture(Arc::clone(&capture), async {
            let permit = app.image_spam.try_acquire_job_slot();
            run_job(&app, &ctx, verified, policy.clone(), 102, permit).await;
        })
        .await;
        pause.release();
        incomplete_handle.await.unwrap();
        assert!(
            app.image_spam.state.lock().guilds[&1].authors[&3]
                .notice
                .is_incomplete(),
            "another author's incomplete reservation must stay reserved"
        );
        {
            let state = app.image_spam.state.lock();
            let bucket = &state.guilds[&1].authors[&2];
            assert!(!bucket.notice.is_incomplete());
            assert!(now < bucket.reported_until);
        }
        let notices = capture.lock().clone();
        assert_eq!(notices.len(), 1, "only the verified notice may be sent");
        let notice = automod_notice(&notices[0]);
        assert!(
            notice.contains("Verified identical image bytes"),
            "{notice}"
        );
        assert!(notice.contains("sha256"), "{notice}");
        assert!(!notice.contains("Exact image check incomplete"), "{notice}");
        assert!(!notice.contains("http://"), "{notice}");
        assert!(!notice.contains("cdn.discordapp.com"), "{notice}");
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

    #[tokio::test]
    async fn edit_clears_only_an_incomplete_notice_reservation() {
        let (app, _policy, token) = image_run_job_test_app(Limits::default()).await;
        app.activation.mark_lock_held(true);
        let now = app.image_spam.freeze_clock();
        seed_incomplete_notice(&app.image_spam, 2, token, now);
        let reservation = {
            let bucket = &app.image_spam.state.lock().guilds[&1].authors[&2];
            assert!(bucket.notice.is_incomplete());
            ReportWindow {
                token: bucket.token,
                until: bucket.reported_until,
            }
        };
        assert!(app.image_spam.incomplete_notice_current(1, 2, reservation));
        let mut edited = post(40, 400, now, &[9]);
        edited.revision = app.image_spam.revision();
        edited.edited_ms = 1;
        assert!(matches!(
            app.image_spam.admit(
                AdmitSubject {
                    guild: 1,
                    author: 2
                },
                edited,
                token,
                &policy(),
                now,
                true
            ),
            AdmitOutcome::Admitted | AdmitOutcome::Matched(_)
        ));
        {
            let bucket = &app.image_spam.state.lock().guilds[&1].authors[&2];
            assert!(!bucket.notice.is_incomplete());
            assert!(bucket.reported_until <= now);
        }
        assert!(!app.image_spam.incomplete_notice_current(1, 2, reservation));
        let sink = NoticeSink::default();
        assert_eq!(
            crate::logging::emit_to_if_after_rate_limit(
                &app,
                &sink,
                GuildId::new(1),
                "automod",
                BTreeMap::new(),
                || app.image_spam.incomplete_notice_current(1, 2, reservation),
            )
            .await,
            crate::logging::Delivery::Dropped
        );
        assert_eq!(sink.sent.load(std::sync::atomic::Ordering::SeqCst), 0);

        let verified = Detector::new_at(Limits::default(), now).unwrap();
        let window = complete_verified_window(&verified, now);
        let until = verified.state.lock().guilds[&1].authors[&2].reported_until;
        assert!(
            !verified.state.lock().guilds[&1].authors[&2]
                .notice
                .is_incomplete()
        );
        assert_eq!(until, window.until);
        let mut replacement = post(10, 100, now, &[9]);
        replacement.revision = verified.revision();
        replacement.edited_ms = 1;
        assert!(matches!(
            verified.admit(
                AdmitSubject {
                    guild: 1,
                    author: 2
                },
                replacement,
                (0, 0),
                &policy(),
                now,
                true
            ),
            AdmitOutcome::Admitted
        ));
        let bucket = &verified.state.lock().guilds[&1].authors[&2];
        assert!(!bucket.notice.is_incomplete());
        assert_eq!(bucket.reported_until, until);
    }

    #[tokio::test]
    async fn parked_author_keeps_incomplete_notice_and_still_sends() {
        let (app, _policy, token) = image_run_job_test_app(Limits::default()).await;
        app.activation.mark_lock_held(true);
        let now = app.image_spam.freeze_clock();
        seed_incomplete_notice(&app.image_spam, 2, token, now);
        let reservation = {
            let bucket = &app.image_spam.state.lock().guilds[&1].authors[&2];
            ReportWindow {
                token: bucket.token,
                until: bucket.reported_until,
            }
        };
        app.image_spam.invalidate_author(1, 2);
        {
            let state = app.image_spam.state.lock();
            assert!(!state.guilds[&1].authors.contains_key(&2));
            let watermark = &state.guilds[&1].watermarks[&2];
            assert!(watermark.notice.is_incomplete());
            assert_eq!(watermark.token, reservation.token);
            assert_eq!(watermark.reported_until, reservation.until);
        }
        assert!(app.image_spam.incomplete_notice_current(1, 2, reservation));
        let sink = NoticeSink::default();
        assert_eq!(
            crate::logging::emit_to_if_after_rate_limit(
                &app,
                &sink,
                GuildId::new(1),
                "automod",
                BTreeMap::new(),
                || app.image_spam.incomplete_notice_current(1, 2, reservation),
            )
            .await,
            crate::logging::Delivery::Sent
        );
        assert_eq!(sink.sent.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(
            app.image_spam.state.lock().guilds[&1].watermarks[&2]
                .notice
                .is_incomplete()
        );
    }
    #[tokio::test]
    async fn late_create_after_delete_is_not_admitted() {
        let path = std::env::temp_dir().join(format!(
            "image_late_create_{:032x}.db",
            rand::random::<u128>()
        ));
        let app = crate::state::BotState::new(
            jmodguard::config::BotProcessConfig::default(),
            crate::db::Db::open(&path, 2).unwrap(),
        )
        .unwrap();
        let now = app.image_spam.freeze_clock();
        // Discord create time and handler receipt time are the same fixture instant.
        let received_at = chrono::DateTime::from_timestamp_millis(1_700_000_000_000).unwrap();
        let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let http = Arc::new(
            serenity::http::HttpBuilder::new("token")
                .proxy(format!("http://{addr}"))
                .ratelimiter_disabled(true)
                .build(),
        );
        let ctx = delete_context(Arc::clone(&http)).await;
        let cfg = crate::state::CachedGuildConfig {
            version: 0,
            durable_version: 0,
            loaded_at: now,
            settings: crate::types::GuildSettings::default(),
            rules: HashMap::from([(
                "attachment_flood".into(),
                crate::defaults::default_rules().remove(1),
            )]),
            commands: HashMap::new(),
            templates: HashMap::new(),
            log_channels: HashMap::new(),
            log_filters: HashMap::new(),
            known_bad_hashes: None,
            known_spam: Default::default(),
            regexes: crate::state::BadwordMatcher::default(),
            custom_words: Default::default(),
            custom_patterns: HashMap::new(),
        };
        let author = ctx.cache.current_user().id.get().saturating_add(4).max(4);
        let post = |channel: u64, message: u64, attachment: u64| {
            let mut msg = serenity::model::channel::Message::default();
            msg.id = serenity::model::id::MessageId::new(message);
            msg.channel_id = serenity::model::id::ChannelId::new(channel);
            msg.guild_id = Some(serenity::model::id::GuildId::new(1));
            msg.author.id = serenity::model::id::UserId::new(author);
            msg.member = Some(Box::new(
                serde_json::from_value(
                    serde_json::json!({"roles": [], "deaf": false, "mute": false}),
                )
                .unwrap(),
            ));
            msg.timestamp =
                serenity::model::timestamp::Timestamp::from_millis(received_at.timestamp_millis())
                    .unwrap();
            msg.attachments = vec![
                serde_json::from_value(serde_json::json!({
                    "id": attachment.to_string(),
                    "filename": "spam.png",
                    "size": 42,
                    "url": format!("https://cdn.discordapp.com/attachments/{channel}/{attachment}/spam.png"),
                    "proxy_url": "https://media.discordapp.net/attachments/1/2/spam.png",
                    "width": 8,
                    "height": 8,
                    "content_type": "image/png"
                }))
                .unwrap(),
            ];
            msg
        };
        let captured_revision = app.image_spam.revision();
        // The create handler is waiting on its configuration read; delete arrives first.
        app.image_spam.deleted(1, 10, 100);
        observe(
            &app,
            &ctx,
            &cfg,
            &post(10, 100, 1000),
            now,
            received_at,
            captured_revision,
        );
        assert_eq!(app.image_spam.author_of(1, 10, 100), None);
        observe(
            &app,
            &ctx,
            &cfg,
            &post(11, 101, 1001),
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
        drop(app);
        jmodguard::tenant::remove_sidecars(&path);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }
}
