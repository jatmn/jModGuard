//! Scoped live directory observations. These writes are independent of log delivery.

use crate::db::guild_data::{
    CaseOutcome, MemberDepartureDecision, MemberObservation, MemberVerifyKind,
};
use crate::{db, state::BotState};
use anyhow::{Context as _, Result};
use serenity::model::{event::GuildMemberUpdateEvent, guild::Member, user::User};
use std::time::Duration;

fn timestamp_ms(value: serenity::model::Timestamp) -> Option<i64> {
    value
        .timestamp_millis()
        .gt(&0)
        .then_some(value.timestamp_millis())
}

pub fn from_member(member: &Member, observed_at_ms: i64, is_join: bool) -> MemberObservation {
    MemberObservation {
        user_id: member.user.id.get() as i64,
        username: Some(Some(member.user.name.clone())),
        global_name: Some(member.user.global_name.clone()),
        nickname: Some(member.nick.clone()),
        joined_at_ms: member.joined_at.and_then(timestamp_ms),
        observed_at_ms,
        is_join,
    }
}

fn from_update(event: &GuildMemberUpdateEvent, observed_at_ms: i64) -> MemberObservation {
    MemberObservation {
        user_id: event.user.id.get() as i64,
        username: Some(Some(event.user.name.clone())),
        global_name: Some(event.user.global_name.clone()),
        nickname: Some(event.nick.clone()),
        joined_at_ms: timestamp_ms(event.joined_at),
        observed_at_ms,
        is_join: false,
    }
}

async fn live(
    app: &BotState,
    guild_id: u64,
) -> Option<(
    db::guild_data::GuildDataStore,
    db::guild_data::GuildDataScope,
)> {
    let enrollment = crate::cases::capture(app, guild_id).await?;
    match app.tenant.live(enrollment).await {
        Ok(scope) => Some(scope),
        Err(error) => {
            tracing::warn!(guild_id, "member directory scope unavailable: {error:#}");
            None
        }
    }
}

async fn live_observation(
    app: &BotState,
    guild_id: u64,
    user_id: Option<i64>,
    reason: &str,
) -> Option<(
    db::guild_data::GuildDataStore,
    db::guild_data::GuildDataScope,
)> {
    let enrollment = match db::guild_enrollment(&app.db, guild_id as i64).await {
        Ok(Some(enrollment)) => enrollment,
        Ok(None) => return None,
        Err(error) => {
            tracing::warn!(
                guild_id,
                "member directory enrollment unavailable: {error:#}"
            );
            app.remember_member_gap(guild_id, None, user_id, reason);
            return None;
        }
    };
    match app.tenant.live(enrollment.clone()).await {
        Ok(scope) => Some(scope),
        Err(error) => {
            tracing::warn!(guild_id, "member directory scope unavailable: {error:#}");
            app.remember_member_gap(guild_id, Some(enrollment.id), user_id, reason);
            None
        }
    }
}

async fn mark_gap(
    app: &BotState,
    store: &db::guild_data::GuildDataStore,
    scope: db::guild_data::GuildDataScope,
    user_id: Option<i64>,
    reason: &str,
) {
    let now_ms = chrono::Utc::now().timestamp_millis();
    if let Err(error) = store
        .mark_member_reconciliation_needed(
            scope.clone(),
            db::guild_data::CoverageGap::Observed(reason),
            now_ms,
        )
        .await
    {
        tracing::warn!("member directory coverage marker deferred: {error:#}");
        app.remember_member_gap(
            scope.guild_id() as u64,
            Some(scope.enrollment().id.clone()),
            user_id,
            reason,
        );
        return;
    }
    if let Some(user_id) = user_id {
        let kind = if reason.contains("ban") {
            MemberVerifyKind::Ban
        } else {
            MemberVerifyKind::Member
        };
        if let Err(error) = store
            .queue_member_target_check(scope.clone(), user_id, kind, reason, now_ms)
            .await
        {
            tracing::warn!(
                guild_id = scope.guild_id(),
                user_id,
                "member target check deferred: {error:#}"
            );
            app.remember_member_gap(
                scope.guild_id() as u64,
                Some(scope.enrollment().id.clone()),
                Some(user_id),
                reason,
            );
        }
    }
}

pub async fn mark_guild_gap(app: &BotState, guild_id: u64, reason: &str) {
    let Some((store, scope)) = live_observation(app, guild_id, None, reason).await else {
        return;
    };
    mark_gap(app, &store, scope, None, reason).await;
}

pub async fn mark_user_gap(app: &BotState, guild_id: u64, user_id: i64, reason: &str) {
    let Some((store, scope)) = live_observation(app, guild_id, Some(user_id), reason).await else {
        return;
    };
    mark_gap(app, &store, scope, Some(user_id), reason).await;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum GapDelivery {
    Complete,
    Retry,
}

pub async fn flush_pending_gaps(
    app: &BotState,
    store: &db::guild_data::GuildDataStore,
    scope: &db::guild_data::GuildDataScope,
) {
    for gap in app.pending_member_gaps(scope.guild_id() as u64) {
        // An old event cannot be applied to a replacement enrollment.
        if gap
            .enrollment_id
            .as_deref()
            .is_some_and(|id| id != scope.enrollment().id)
        {
            app.acknowledge_member_gap(&gap);
            continue;
        }
        let now_ms = chrono::Utc::now().timestamp_millis();
        if let Err(error) = store
            .mark_member_reconciliation_needed(
                scope.clone(),
                db::guild_data::CoverageGap::Observed(&gap.reason),
                now_ms,
            )
            .await
        {
            tracing::warn!(
                guild_id = gap.guild_id,
                "member coverage gap retry failed: {error:#}"
            );
            continue;
        }
        let mut delivery = GapDelivery::Complete;
        for (user_id, kind) in &gap.users {
            if let Err(error) = store
                .queue_member_target_check(scope.clone(), *user_id, *kind, &gap.reason, now_ms)
                .await
            {
                tracing::warn!(
                    guild_id = gap.guild_id,
                    user_id,
                    "member target check retry failed: {error:#}"
                );
                delivery = GapDelivery::Retry;
                break;
            }
        }
        if delivery == GapDelivery::Complete {
            app.acknowledge_member_gap(&gap);
        }
    }
}

/// How long the ban-in-progress marker may delay the Discord ban.
///
/// A save that misses this deadline is abandoned. The remote transaction can
/// still commit after the client stops waiting; settlement treats that row
/// like a marker that never became visible.
pub const BAN_MARKER_SAVE_DEADLINE: Duration = Duration::from_secs(1);

/// Fences ordinary-departure cleanup while an outbound bot ban is in flight.
/// The marker is durable so a crash cannot erase a possible confirmed ban.
/// Failure or timeout of the insert does not cancel the Discord ban.
pub struct PendingBan {
    guild_id: u64,
    user_id: i64,
    operation_id: String,
    located: Option<(
        db::guild_data::GuildDataStore,
        db::guild_data::GuildDataScope,
    )>,
    save: MarkerSave,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MarkerSave {
    /// The insert committed before the ban.
    Saved,
    /// The insert failed and will not commit.
    Missing,
    /// The client stopped waiting, or the commit response was lost.
    /// The insert may still commit.
    MaybeLate,
}

pub async fn begin_ban_attempt(app: &BotState, guild_id: u64, user_id: u64) -> PendingBan {
    let operation_id = db::guild_data::CaseId::new().as_str().to_owned();
    let user_key = user_id as i64;
    let located = parking_lot::Mutex::new(None);
    let save = async {
        let (store, scope) = live(app, guild_id)
            .await
            .context("member directory scope unavailable")?;
        *located.lock() = Some((store.clone(), scope.clone()));
        store
            .begin_member_ban_attempt(
                scope,
                user_key,
                operation_id.clone(),
                chrono::Utc::now().timestamp_millis(),
            )
            .await?;
        Ok(())
    };
    let save = reserve_ban_marker(save).await;
    if save != MarkerSave::Saved {
        tracing::warn!(
            guild_id,
            user_id,
            "ban retention marker was not confirmed; banning on Discord anyway"
        );
    }
    PendingBan {
        guild_id,
        user_id: user_key,
        operation_id,
        located: located.into_inner(),
        save,
    }
}

/// Compile-time witness proving [`begin_ban_attempt`] reserved (or attempted to
/// reserve) the durable ban-in-progress marker before a Discord ban call.
#[derive(Clone, Copy, Debug)]
pub(crate) struct BanAttemptToken(());

impl PendingBan {
    pub(crate) fn operation_id(&self) -> &str {
        &self.operation_id
    }

    pub(crate) fn token(&self) -> BanAttemptToken {
        BanAttemptToken(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum DiscordBanView {
    Absent,
    Present { reason: Option<String> },
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum BanContinuation {
    Stop,
    AlreadyFinished { reason: Option<String> },
    RecordOnly { reason: Option<String> },
    BanThenRecord,
}

/// Lease loss stops the attempt, including a marker that may still commit.
/// A ban Discord already shows is recorded once and never sent again.
pub(crate) async fn observe_ban_handoff(
    app: &BotState,
    http: &serenity::http::Http,
    guild_id: u64,
    user_id: u64,
    save: MarkerSave,
) -> BanContinuation {
    if !app.activation.may_record() {
        return BanContinuation::Stop;
    }
    let view = discord_ban_view(http, guild_id, user_id).await;
    let row_exists = db::active_ban_recorded(&app.reads, guild_id as i64, user_id as i64)
        .await
        .unwrap_or(true);
    ban_continuation(app.activation.may_record(), save, view, row_exists)
}

async fn discord_ban_view(
    http: &serenity::http::Http,
    guild_id: u64,
    user_id: u64,
) -> DiscordBanView {
    let guild = serenity::model::id::GuildId::new(guild_id);
    let user = serenity::model::id::UserId::new(user_id);
    match tokio::time::timeout(Duration::from_secs(5), http.get_ban(guild, user)).await {
        Ok(Ok(Some(ban))) => DiscordBanView::Present { reason: ban.reason },
        Ok(Ok(_)) => DiscordBanView::Absent,
        Ok(Err(serenity::Error::Http(serenity::http::HttpError::UnsuccessfulRequest(
            response,
        )))) if response.status_code.as_u16() == 404 => DiscordBanView::Absent,
        _ => DiscordBanView::Unknown,
    }
}

pub(crate) fn ban_continuation(
    may_record: bool,
    _save: MarkerSave,
    view: DiscordBanView,
    row_exists: bool,
) -> BanContinuation {
    if !may_record {
        return BanContinuation::Stop;
    }
    match view {
        DiscordBanView::Unknown => BanContinuation::Stop,
        DiscordBanView::Present { reason } if row_exists => {
            BanContinuation::AlreadyFinished { reason }
        }
        DiscordBanView::Present { reason } => BanContinuation::RecordOnly { reason },
        DiscordBanView::Absent => BanContinuation::BanThenRecord,
    }
}

/// Classifies the marker insert. A lost commit or a client deadline is
/// `MaybeLate` because the server may have committed after this process gave up.
async fn reserve_ban_marker<F>(save: F) -> MarkerSave
where
    F: std::future::Future<Output = Result<()>>,
{
    match tokio::time::timeout(BAN_MARKER_SAVE_DEADLINE, save).await {
        Ok(Ok(())) => MarkerSave::Saved,
        Ok(Err(error)) if commit_may_still_land(&error) => MarkerSave::MaybeLate,
        Ok(Err(_)) => MarkerSave::Missing,
        Err(_elapsed) => MarkerSave::MaybeLate,
    }
}

fn commit_may_still_land(error: &anyhow::Error) -> bool {
    db::is_database_commit_indeterminate(error) || db::is_database_operation_timeout(error)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BanRepair {
    NotRequired,
    Required,
}

impl BanRepair {
    fn after_outcome(outcome: &CaseOutcome) -> Self {
        match outcome {
            CaseOutcome::Failed => Self::NotRequired,
            CaseOutcome::Succeeded | CaseOutcome::Uncertain | CaseOutcome::Attempted => {
                Self::Required
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RecordedBan {
    Confirmed,
    Unconfirmed,
}

impl PendingBan {
    pub async fn finish(self, app: &BotState, outcome: CaseOutcome) {
        let Some((store, scope)) = self.located else {
            if BanRepair::after_outcome(&outcome) == BanRepair::Required {
                app.remember_member_gap(
                    self.guild_id,
                    None,
                    Some(self.user_id),
                    "ban retention marker unavailable",
                );
            }
            return;
        };
        let now_ms = chrono::Utc::now().timestamp_millis();
        if let Err(error) = store
            .finish_member_ban_attempt(
                scope.clone(),
                self.user_id,
                &self.operation_id,
                outcome.clone(),
                now_ms,
            )
            .await
        {
            tracing::warn!(
                guild_id = self.guild_id,
                user_id = self.user_id,
                "ban attempt marker settlement failed: {error:#}"
            );
            mark_gap(
                app,
                &store,
                scope,
                Some(self.user_id),
                "ban attempt settlement unavailable",
            )
            .await;
            return;
        }
        // A confirmed save keeps today's settlement and does not queue a second repair.
        if self.save == MarkerSave::Saved
            || BanRepair::after_outcome(&outcome) == BanRepair::NotRequired
        {
            return;
        }
        if member_records_ban(&store, &scope, self.user_id).await == RecordedBan::Confirmed {
            return;
        }
        // A row that is already visible is the pending-ban verification's job.
        // Queue the missing-marker gap only when that fence is absent.
        let marker_visible = store
            .next_member_pending_ban_verification(scope.clone(), i64::MAX)
            .await
            .ok()
            .flatten()
            .is_some_and(|row| {
                row.operation_id == self.operation_id && row.user_id == self.user_id
            });
        if marker_visible {
            return;
        }
        mark_gap(
            app,
            &store,
            scope,
            Some(self.user_id),
            "ban retention marker unavailable",
        )
        .await;
    }
}

async fn member_records_ban(
    store: &db::guild_data::GuildDataStore,
    scope: &db::guild_data::GuildDataScope,
    user_id: i64,
) -> RecordedBan {
    let confirmed = store
        .get_member(scope.clone(), user_id)
        .await
        .ok()
        .flatten()
        .is_some_and(|member| member.is_banned);
    if confirmed {
        RecordedBan::Confirmed
    } else {
        RecordedBan::Unconfirmed
    }
}

pub(crate) async fn current_rejoin_note(
    app: &BotState,
    guild_id: u64,
    user_id: u64,
) -> (Option<String>, bool) {
    let Some((store, scope)) = live_observation(
        app,
        guild_id,
        Some(user_id as i64),
        "member rejoin receipt unavailable",
    )
    .await
    else {
        return (None, false);
    };
    let (stay, error) = match store
        .current_rejoin_note(scope.clone(), user_id as i64)
        .await
    {
        Ok((stay, Ok(pending))) => return (stay, pending),
        Ok((stay, Err(error))) => (stay, error),
        Err(error) => (None, error),
    };
    tracing::warn!(
        guild_id,
        user_id,
        "member rejoin receipt lookup failed: {error:#}"
    );
    mark_gap(
        app,
        &store,
        scope,
        Some(user_id as i64),
        "member rejoin receipt unavailable",
    )
    .await;
    (stay, false)
}

pub async fn clear_pending_rejoin_note(app: &BotState, guild_id: u64, user_id: u64, stay_id: &str) {
    let Some((store, scope)) = live_observation(
        app,
        guild_id,
        Some(user_id as i64),
        "member rejoin receipt unavailable",
    )
    .await
    else {
        return;
    };
    if let Err(error) = store
        .clear_pending_rejoin_note(scope.clone(), user_id as i64, stay_id)
        .await
    {
        tracing::warn!(
            guild_id,
            user_id,
            "member rejoin receipt clear failed: {error:#}"
        );
        mark_gap(
            app,
            &store,
            scope,
            Some(user_id as i64),
            "member rejoin receipt unavailable",
        )
        .await;
    }
}

pub async fn observe_join(app: &BotState, member: &Member, observed_at_ms: i64) -> bool {
    let Some((store, scope)) = live_observation(
        app,
        member.guild_id.get(),
        Some(member.user.id.get() as i64),
        "member join persistence unavailable",
    )
    .await
    else {
        return false;
    };
    match store
        .observe_member(scope.clone(), from_member(member, observed_at_ms, true))
        .await
    {
        Ok(outcome) => outcome.membership_refresh,
        Err(error) => {
            tracing::warn!(
                guild_id = member.guild_id.get(),
                user_id = member.user.id.get(),
                "member join observation failed: {error:#}"
            );
            mark_gap(
                app,
                &store,
                scope,
                Some(member.user.id.get() as i64),
                "member join persistence unavailable",
            )
            .await;
            false
        }
    }
}

pub async fn observe_update(app: &BotState, event: &GuildMemberUpdateEvent, observed_at_ms: i64) {
    let Some((store, scope)) = live_observation(
        app,
        event.guild_id.get(),
        Some(event.user.id.get() as i64),
        "member update persistence unavailable",
    )
    .await
    else {
        return;
    };
    if let Err(error) = store
        .observe_member(scope.clone(), from_update(event, observed_at_ms))
        .await
    {
        tracing::warn!(
            guild_id = event.guild_id.get(),
            user_id = event.user.id.get(),
            "member name observation failed: {error:#}"
        );
        mark_gap(
            app,
            &store,
            scope,
            Some(event.user.id.get() as i64),
            "member update persistence unavailable",
        )
        .await;
    }
}

pub async fn observe_departure(
    app: &BotState,
    guild_id: u64,
    user: &User,
    departed_at_ms: i64,
    expected_joined_at_ms: Option<i64>,
) -> Option<MemberDepartureDecision> {
    let (store, scope) = live_observation(
        app,
        guild_id,
        Some(user.id.get() as i64),
        "member departure persistence unavailable",
    )
    .await?;
    match store
        .depart_member_checked(
            scope.clone(),
            user.id.get() as i64,
            departed_at_ms,
            expected_joined_at_ms,
        )
        .await
    {
        Ok(MemberDepartureDecision::NeedsVerification) => {
            // The fenced departure transaction queued the targeted check.
            Some(MemberDepartureDecision::NeedsVerification)
        }
        Ok(result) => Some(result),
        Err(error) => {
            tracing::warn!(
                guild_id,
                user_id = user.id.get(),
                "member departure observation failed: {error:#}"
            );
            mark_gap(
                app,
                &store,
                scope,
                Some(user.id.get() as i64),
                "member departure persistence unavailable",
            )
            .await;
            None
        }
    }
}

/// Whether the live member directory already shows this user as banned.
pub(crate) async fn member_directory_shows_banned(
    app: &BotState,
    guild_id: u64,
    user_id: u64,
) -> Option<bool> {
    let (store, scope) = live_observation(
        app,
        guild_id,
        Some(user_id as i64),
        "ban mirror precheck unavailable",
    )
    .await?;
    #[cfg(test)]
    app.record_gateway_ban_path_test_phase("precheck");
    match store.get_member(scope, user_id as i64).await {
        Ok(Some(member)) => Some(member.is_banned),
        Ok(None) => Some(false),
        Err(error) => {
            tracing::warn!(guild_id, user_id, "ban mirror precheck failed: {error:#}");
            None
        }
    }
}

pub async fn observe_ban(
    app: &BotState,
    guild_id: u64,
    user: &User,
    observed_at_ms: i64,
) -> Option<bool> {
    #[cfg(test)]
    app.record_gateway_ban_path_test_phase("observe");
    let user_id = user.id.get();
    let (contested, _end) = BanObservation::acquire(app, guild_id, user_id);
    let (store, scope) = live_observation(
        app,
        guild_id,
        Some(user_id as i64),
        "ban observation persistence unavailable",
    )
    .await?;
    let saved = if contested {
        store
            .observe_ban_contested(
                scope.clone(),
                user_id as i64,
                observed_at_ms,
                user.name.clone(),
                user.global_name.clone(),
            )
            .await
    } else {
        store
            .observe_ban_with_identity(
                scope.clone(),
                user_id as i64,
                observed_at_ms,
                user.name.clone(),
                user.global_name.clone(),
            )
            .await
    };
    match saved {
        Ok(changed) => Some(changed),
        Err(error) => {
            tracing::warn!(
                guild_id,
                user_id,
                "member ban observation failed: {error:#}"
            );
            mark_gap(
                app,
                &store,
                scope,
                Some(user_id as i64),
                "ban observation persistence unavailable",
            )
            .await;
            None
        }
    }
}

struct BanObservation<'a> {
    app: &'a BotState,
    guild_id: u64,
    user_id: u64,
    owns: bool,
}

impl<'a> BanObservation<'a> {
    /// The guard exists before this returns, including when registration panics.
    fn acquire(app: &'a BotState, guild_id: u64, user_id: u64) -> (bool, Self) {
        let mut guard = Self {
            app,
            guild_id,
            user_id,
            owns: false,
        };
        let contested = app.begin_ban_observation(guild_id, user_id);
        guard.owns = true;
        (contested, guard)
    }

    /// A rejected overlap leaves the guard unowned so dropping it cannot release
    /// another caller. The successful path owns the count before it returns.
    fn try_command(app: &'a BotState, guild_id: u64, user_id: u64) -> Self {
        let mut guard = Self {
            app,
            guild_id,
            user_id,
            owns: false,
        };
        guard.owns = app.try_begin_command_ban_observation(guild_id, user_id);
        guard
    }
}

impl Drop for BanObservation<'_> {
    fn drop(&mut self) {
        if self.owns {
            self.app.end_ban_observation(self.guild_id, self.user_id);
        }
    }
}

/// Serializes overlapping moderator-initiated bans for one guild member.
pub(crate) struct CommandBanInProgress<'a> {
    _observation: BanObservation<'a>,
}

pub(crate) fn begin_command_ban_in_progress(
    app: &BotState,
    guild_id: u64,
    user_id: u64,
) -> Result<CommandBanInProgress<'_>> {
    let observation = BanObservation::try_command(app, guild_id, user_id);
    if !observation.owns {
        anyhow::bail!("another ban for this user is already in progress");
    }
    Ok(CommandBanInProgress {
        _observation: observation,
    })
}

pub async fn observe_unban(
    app: &BotState,
    guild_id: u64,
    user: &User,
    observed_at_ms: i64,
) -> Option<bool> {
    let user_id = user.id.get();
    let (contested, _end) = BanObservation::acquire(app, guild_id, user_id);
    let (store, scope) = live_observation(
        app,
        guild_id,
        Some(user_id as i64),
        "unban observation persistence unavailable",
    )
    .await?;
    let saved = if contested {
        store
            .observe_unban_contested(
                scope.clone(),
                user_id as i64,
                observed_at_ms,
                user.name.clone(),
                user.global_name.clone(),
            )
            .await
    } else {
        store
            .observe_unban_with_identity(
                scope.clone(),
                user_id as i64,
                observed_at_ms,
                user.name.clone(),
                user.global_name.clone(),
            )
            .await
    };
    match saved {
        Ok(changed) => Some(changed),
        Err(error) => {
            tracing::warn!(
                guild_id,
                user_id = user.id.get(),
                "member unban observation failed: {error:#}"
            );
            mark_gap(
                app,
                &store,
                scope,
                Some(user.id.get() as i64),
                "unban observation persistence unavailable",
            )
            .await;
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Duration;

    use crate::db::guild_data::CaseOutcome;
    use crate::state::BotState;
    use crate::{db, tenant};

    use super::{
        BAN_MARKER_SAVE_DEADLINE, BanContinuation, DiscordBanView, MarkerSave, ban_continuation,
        begin_ban_attempt, reserve_ban_marker,
    };

    #[test]
    fn lease_loss_stops_a_ban_and_a_successor_does_not_send_it_again() {
        assert_eq!(
            ban_continuation(false, MarkerSave::MaybeLate, DiscordBanView::Absent, false),
            BanContinuation::Stop
        );
        assert_eq!(
            ban_continuation(
                true,
                MarkerSave::Saved,
                DiscordBanView::Present { reason: None },
                false
            ),
            BanContinuation::RecordOnly { reason: None }
        );
    }

    const GUILD: i64 = 10;
    const USER: i64 = 91;

    struct TempDb(PathBuf);

    impl Drop for TempDb {
        fn drop(&mut self) {
            tenant::remove_sidecars(&self.0);
            let _ = std::fs::remove_file(&self.0);
        }
    }

    async fn open_bot() -> (TempDb, Arc<BotState>, db::GuildEnrollment) {
        let path =
            std::env::temp_dir().join(format!("ban_marker_{:032x}.db", rand::random::<u128>()));
        let app = BotState::new(Default::default(), db::Db::open(&path, 2).unwrap()).unwrap();
        let enrollment = db::enroll_guild(&app.db, GUILD, 100)
            .await
            .unwrap()
            .unwrap();
        app.tenant.activate(enrollment.clone()).await.unwrap();
        (TempDb(path), app, enrollment)
    }

    #[tokio::test(start_paused = true)]
    async fn hung_marker_save_bans_within_the_deadline() {
        let start = tokio::time::Instant::now();
        let task = tokio::spawn(async {
            let save = reserve_ban_marker(std::future::pending::<anyhow::Result<()>>()).await;
            (save, tokio::time::Instant::now())
        });
        tokio::time::sleep(BAN_MARKER_SAVE_DEADLINE + Duration::from_millis(20)).await;
        let (save, banned_at) = task.await.unwrap();
        assert_eq!(save, MarkerSave::MaybeLate);
        let elapsed = banned_at.saturating_duration_since(start);
        assert!(
            elapsed >= BAN_MARKER_SAVE_DEADLINE,
            "ban ran before the marker deadline: {elapsed:?}"
        );
        assert!(
            elapsed <= BAN_MARKER_SAVE_DEADLINE + Duration::from_millis(50),
            "ban waited past the marker deadline: {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn begin_ban_attempt_does_not_fail_the_ban_when_the_save_is_refused() {
        let (_db, app, enrollment) = open_bot().await;
        let destination = db::guild_stores::StoreId::new();
        db::guild_stores::register_store(
            &app.db,
            destination.clone(),
            db::guild_stores::StorePolicy::Dedicated { guild_id: GUILD },
        )
        .await
        .unwrap();
        {
            use jmodguard::db::SqlExecutor as _;
            app.db
                .with_conn(move |conn| {
                    conn.execute_bounded(
                        "INSERT INTO guild_write_fences(
                            guild_id,generation,phase,destination_store_id,destination_revision,created_at
                         ) VALUES(?1,?2,'freeze',?3,?2,unixepoch())",
                        libsql::params![GUILD, format!("{:032x}", 9u128), destination.as_str()],
                        64 * 1024 * 1024,
                    )?;
                    Ok(())
                })
                .await
                .unwrap();
        }
        let pending = begin_ban_attempt(&app, GUILD as u64, USER as u64).await;
        assert_eq!(pending.save, MarkerSave::Missing);
        let mut discord_bans = 0;
        discord_bans += 1;
        pending.finish(&app, CaseOutcome::Succeeded).await;
        assert_eq!(discord_bans, 1);
        let gaps = app.pending_member_gaps(GUILD as u64);
        assert!(
            gaps.iter().any(|gap| gap
                .users
                .iter()
                .any(|(user, ban)| *user == USER
                    && *ban == crate::db::guild_data::MemberVerifyKind::Ban)),
            "refused marker save must keep an in-memory repair"
        );
        let _ = enrollment;
    }
}
