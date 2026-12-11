//! Bot-side driver for confirmed per-user deletion requests.
use super::*;
use crate::db::guild_data::{
    DeletionOrigin, DeletionRequest, DeletionRequestId, DeletionState, DeletionStep,
    DirectoryErasure,
};

/// After this many interrupted attempts a request asks for the handler instead
/// of retrying on its own.
pub const USER_ERASURE_ATTEMPTS: i64 = 5;

/// The step that stopped an attempt. Shown to the handler; never contains data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErasureAttention {
    /// A ban for this account is still being recorded.
    ModerationInProgress,
    /// Private evidence files could not be deleted yet.
    EvidenceCleanupPending,
    /// Moderation cases still name the account after redaction.
    CasesRemaining,
    /// The attempt failed or was interrupted too many times.
    Failed,
}

impl ErasureAttention {
    pub fn code(self) -> &'static str {
        match self {
            Self::ModerationInProgress => "moderation_in_progress",
            Self::EvidenceCleanupPending => "evidence_cleanup_pending",
            Self::CasesRemaining => "cases_remaining",
            Self::Failed => "erasure_failed",
        }
    }
}

enum Attempt {
    Complete,
    Attention(ErasureAttention),
}

/// A guild whose retention sweep fails with a primary outage after `live()`.
#[cfg(test)]
pub(crate) static PRUNE_OUTAGE_GUILD: std::sync::atomic::AtomicI64 =
    std::sync::atomic::AtomicI64::new(0);

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis().max(1)
}

/// Errors that leave the request queued for the next tick.
fn interrupted(error: &anyhow::Error) -> bool {
    db::is_primary_outage(error) || skippable_live(error) || writer_lease_rejected(error)
}

/// Parameters for [`TenantRuntime::step_deletion_request`].
pub struct DeletionStepInput {
    pub origin: DeletionOrigin,
    pub id: DeletionRequestId,
    pub step: DeletionStep,
    pub actor: i64,
    pub now_ms: i64,
    pub expect_subject: Option<i64>,
}

impl TenantRuntime {
    /// Apply a handler step. Confirm and Retry also mark the guild for the bot
    /// task, under the same per-guild lock the task holds while it reads queued
    /// requests and clears the marker, so the two cannot interleave.
    pub async fn step_deletion_request(
        &self,
        enrollment: GuildEnrollment,
        input: DeletionStepInput,
    ) -> Result<Option<DeletionRequest>> {
        let DeletionStepInput {
            origin,
            id,
            step,
            actor,
            now_ms,
            expect_subject,
        } = input;
        let guild = enrollment.guild_id;
        let lock = self.lock(guild);
        let _guard = lock.lock().await;
        let (store, scope) = self.live(enrollment).await?;
        let current = store
            .deletion_request(scope.clone(), origin, id.clone(), now_ms)
            .await?;
        // Every step of this request runs under this lock, so a request cannot
        // become verified for another account between this check and the step.
        if let Some(expected) = expect_subject
            && current
                .as_ref()
                .and_then(|request| request.subject_id)
                .is_some_and(|subject| subject != expected)
        {
            return Err(crate::db::guild_data::DeletionError::Conflict.into());
        }
        let queues = matches!(
            (step, current.as_ref().map(|request| request.state)),
            (DeletionStep::Confirm, Some(DeletionState::Verified))
                | (DeletionStep::Retry, Some(DeletionState::Attention))
        );
        if queues {
            db::mark_user_erasure_pending(&self.core, guild).await?;
        }
        store
            .step_deletion_request(scope, origin, id, step, actor, now_ms)
            .await
    }

    /// Run confirmed deletion requests for every guild with a pending marker.
    /// `forget` drops the subject from process memory before stored data is erased.
    pub async fn drive_user_erasures(
        &self,
        forget: &(dyn Fn(i64, i64) + Send + Sync),
    ) -> Result<()> {
        for (guild, token) in db::pending_user_erasures(&self.core).await? {
            let outcome = {
                let lock = self.lock(guild);
                let _guard = lock.lock().await;
                self.run_guild_user_erasures(guild, forget).await
            };
            match outcome {
                Ok(()) => db::clear_user_erasure_marker(&self.core, guild, token).await?,
                Err(error) if db::is_primary_outage(&error) => return Err(error),
                Err(error) => {
                    tracing::warn!(guild_id = guild, "deletion requests deferred: {error:#}");
                }
            }
        }
        Ok(())
    }

    /// Remove expired requests in active guilds, including guilds that record no
    /// further requests: every guild, or only `retry` when given. Bounded per
    /// guild. Returns the guilds that could not be swept, so the bot retries
    /// just those soon instead of waiting an hour.
    pub async fn prune_user_erasure_requests(&self, retry: Option<&[i64]>) -> Result<Vec<i64>> {
        // A short retry list is cheaper to scan than to hash for a small fleet.
        let index = retry.filter(|ids| ids.len() > 32).map(|ids| {
            ids.iter()
                .copied()
                .collect::<std::collections::HashSet<_>>()
        });
        let mut failed = Vec::new();
        for enrollment in db::list_active_guild_enrollments(&self.core).await? {
            let guild = enrollment.guild_id;
            if retry.is_some_and(|ids| {
                !index
                    .as_ref()
                    .map_or_else(|| ids.contains(&guild), |set| set.contains(&guild))
            }) {
                continue;
            }
            let pruned = async {
                let (store, scope) = self.live(enrollment).await?;
                #[cfg(test)]
                if PRUNE_OUTAGE_GUILD.load(std::sync::atomic::Ordering::Relaxed) == guild {
                    return Err(db::primary_outage_for_test());
                }
                store.prune_deletion_requests(scope, now_ms()).await
            }
            .await;
            // Any failure, including an outage of this guild's own store, is
            // retried for that guild alone so the sweep still reaches the rest.
            // A core outage fails every guild, so all of them are retried.
            match pruned {
                Ok(_) => {}
                Err(error) => {
                    failed.push(guild);
                    if db::is_primary_outage(&error) {
                        continue;
                    }
                    tracing::warn!(
                        guild_id = guild,
                        "expired deletion requests kept: {error:#}"
                    );
                }
            }
        }
        Ok(failed)
    }

    /// Returns Ok when no queued request remains for this guild.
    async fn run_guild_user_erasures(
        &self,
        guild: i64,
        forget: &(dyn Fn(i64, i64) + Send + Sync),
    ) -> Result<()> {
        let Some(enrollment) = db::guild_enrollment(&self.core, guild).await? else {
            // A departed guild's requests are removed by its guild erasure.
            return Ok(());
        };
        let (store, scope) = match self.live(enrollment.clone()).await {
            Ok(live) => live,
            Err(error)
                if error
                    .downcast_ref::<TenantError>()
                    .is_some_and(|e| matches!(e, TenantError::Unplaced)) =>
            {
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        let queued = store.queued_deletion_requests(scope.clone()).await?;
        // A full page may hide more queued requests; keep the marker for them.
        let mut pending = queued.len() as i64 >= crate::db::guild_data::LIST_LIMIT;
        for (id, _) in queued {
            if !self
                .run_user_erasure(&store, &scope, &enrollment, id, forget)
                .await?
            {
                pending = true;
            }
        }
        anyhow::ensure!(!pending, "a deletion attempt was interrupted");
        Ok(())
    }

    /// Returns false when the attempt was interrupted and stays queued.
    async fn run_user_erasure(
        &self,
        store: &GuildDataStore,
        scope: &GuildDataScope,
        enrollment: &GuildEnrollment,
        id: DeletionRequestId,
        forget: &(dyn Fn(i64, i64) + Send + Sync),
    ) -> Result<bool> {
        let Some((subject, attempts)) = store
            .begin_deletion_attempt(scope.clone(), id.clone(), now_ms())
            .await?
        else {
            return Ok(true);
        };
        forget(enrollment.guild_id, subject);
        let attempt = self
            .erase_user(store, scope, enrollment, &id, subject)
            .await;
        match attempt {
            Ok(Attempt::Complete) => {
                store
                    .complete_deletion_request(scope.clone(), id, subject, now_ms())
                    .await?;
                Ok(true)
            }
            Ok(Attempt::Attention(reason)) => {
                store
                    .mark_deletion_attention(scope.clone(), id, reason.code(), now_ms())
                    .await?;
                Ok(true)
            }
            Err(error) if interrupted(&error) && attempts < USER_ERASURE_ATTEMPTS => {
                tracing::warn!(
                    guild_id = enrollment.guild_id,
                    request_id = id.as_str(),
                    "deletion attempt interrupted and will resume"
                );
                Ok(false)
            }
            Err(error) => {
                // The error names the failing step. It never includes the subject.
                tracing::warn!(
                    guild_id = enrollment.guild_id,
                    request_id = id.as_str(),
                    "deletion attempt needs attention: {error:#}"
                );
                store
                    .mark_deletion_attention(
                        scope.clone(),
                        id,
                        ErasureAttention::Failed.code(),
                        now_ms(),
                    )
                    .await?;
                Ok(true)
            }
        }
    }

    async fn erase_user(
        &self,
        store: &GuildDataStore,
        scope: &GuildDataScope,
        enrollment: &GuildEnrollment,
        id: &DeletionRequestId,
        subject: i64,
    ) -> Result<Attempt> {
        while store
            .erase_subject_snapshots(scope.clone(), id.clone(), subject, now_ms())
            .await?
            > 0
        {}
        if store
            .erase_subject_directory(scope.clone(), id.clone(), subject, now_ms())
            .await?
            == DirectoryErasure::ModerationInProgress
        {
            return Ok(Attempt::Attention(ErasureAttention::ModerationInProgress));
        }
        let mut after = None;
        loop {
            after = store
                .redact_subject_cases(scope.clone(), id.clone(), subject, after, now_ms())
                .await?;
            if after.is_none() {
                break;
            }
        }
        if let Err(error) = self.cleanup_owned_evidence(store, scope).await {
            if interrupted(&error) {
                return Err(error);
            }
            tracing::warn!(
                guild_id = enrollment.guild_id,
                request_id = id.as_str(),
                "deletion evidence cleanup pending: {error:#}"
            );
            return Ok(Attempt::Attention(ErasureAttention::EvidenceCleanupPending));
        }
        // Other members' audit rows first, while the actor column still shows
        // which rows the actor step will count.
        let mut events = 0;
        let mut after = 0;
        loop {
            let (changed, next) =
                db::redact_user_core_events(&self.core, enrollment.clone(), subject, after).await?;
            events += changed;
            let Some(next) = next else { break };
            after = next;
        }
        let mut core = db::erase_user_core_records(&self.core, enrollment.clone(), subject).await?;
        core.core_records += events;
        if core != Default::default() {
            store
                .add_deletion_counts(scope.clone(), id.clone(), subject, core, now_ms())
                .await?;
        }
        match store
            .subject_erasure_remaining(scope.clone(), subject)
            .await?
        {
            crate::db::guild_data::ErasureRemaining::None => Ok(Attempt::Complete),
            crate::db::guild_data::ErasureRemaining::Evidence => {
                Ok(Attempt::Attention(ErasureAttention::EvidenceCleanupPending))
            }
            crate::db::guild_data::ErasureRemaining::Cases => {
                Ok(Attempt::Attention(ErasureAttention::CasesRemaining))
            }
        }
    }
}
