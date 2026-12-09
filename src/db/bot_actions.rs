//! Durable action storage with current and captured membership checks.
use super::*;
use crate::bot_actions::{Action, Limits};
use crate::db_compat::Transaction;
use serde::Deserialize;

// Stored and wire strings remain adapters; unknown values remain readable.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ActionState<'a> {
    Pending,
    Claimed,
    Running,
    Succeeded,
    Failed,
    Uncertain,
    Cancelled,
    Expired,
    Other(&'a str),
}

impl<'a> ActionState<'a> {
    fn from_saved(value: &'a str) -> Self {
        match value {
            "pending" => Self::Pending,
            "claimed" => Self::Claimed,
            "running" => Self::Running,
            "succeeded" => Self::Succeeded,
            "failed" => Self::Failed,
            "uncertain" => Self::Uncertain,
            "cancelled" => Self::Cancelled,
            "expired" => Self::Expired,
            value => Self::Other(value),
        }
    }

    const fn as_str(self) -> &'a str {
        match self {
            Self::Pending => "pending",
            Self::Claimed => "claimed",
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Uncertain => "uncertain",
            Self::Cancelled => "cancelled",
            Self::Expired => "expired",
            Self::Other(value) => value,
        }
    }

    const fn next_known(self) -> Option<Self> {
        match self {
            Self::Pending => Some(Self::Claimed),
            Self::Claimed => Some(Self::Running),
            Self::Running => Some(Self::Succeeded),
            Self::Succeeded => Some(Self::Failed),
            Self::Failed => Some(Self::Uncertain),
            Self::Uncertain => Some(Self::Cancelled),
            Self::Cancelled => Some(Self::Expired),
            Self::Expired | Self::Other(_) => None,
        }
    }

    fn is_completion(self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed | Self::Uncertain)
    }
}

const fn collect_bot_action_states<const N: usize>() -> [&'static str; N] {
    let mut out = [""; N];
    let mut current = Some(ActionState::Pending);
    let mut idx = 0;
    while let Some(state) = current {
        assert!(
            idx < N,
            "BOT_ACTION_STATES length too small for ActionState"
        );
        out[idx] = state.as_str();
        idx += 1;
        current = state.next_known();
    }
    assert!(
        idx == N,
        "BOT_ACTION_STATES length does not match ActionState"
    );
    out
}

/// Known durable bot-action wire states exposed over the dashboard API.
/// Generated directly from an exhaustive traversal of [`ActionState`].
pub const BOT_ACTION_STATES: [&str; 8] = collect_bot_action_states::<8>();

#[derive(Clone, Copy, PartialEq, Eq)]
enum CompletionPolicy {
    Trusted,
    Dispatched,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BotAction {
    pub id: String,
    #[serde(
        serialize_with = "crate::ids::ser_i64_str",
        deserialize_with = "crate::ids::de_i64"
    )]
    pub guild_id: i64,
    #[serde(
        serialize_with = "crate::ids::ser_i64_str",
        deserialize_with = "crate::ids::de_i64"
    )]
    pub actor_id: i64,
    pub action: Action,
    pub state: String,
    pub outcome: Option<String>,
    pub enrollment_id: Option<String>,
    #[serde(
        serialize_with = "crate::ids::ser_opt_i64_str",
        deserialize_with = "crate::ids::de_opt_i64"
    )]
    pub joined_at_ns: Option<i64>,
    pub created_at: i64,
    pub expires_at: i64,
    #[serde(default, skip)]
    pub(crate) claim: Option<String>,
    #[serde(skip)]
    server_admin_request_id: Option<String>,
}
impl BotAction {
    /// Claim identity stays private to the data layer and is never serialized.
    pub fn is_claimed(&self) -> bool {
        ActionState::from_saved(&self.state) == ActionState::Claimed && self.claim.is_some()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BotActionDispatch {
    Ready,
    EnrollmentEnded,
    GuildMoveFenced,
    PermissionRevoked,
}

const ACTIVE: &str =
    "EXISTS(SELECT 1 FROM guild_enrollments e WHERE e.guild_id=bot_actions.guild_id
    AND e.id=bot_actions.enrollment_id AND e.joined_at_ns=bot_actions.joined_at_ns AND e.active=1)";
const UNFENCED: &str =
    "NOT EXISTS(SELECT 1 FROM guild_write_fences f WHERE f.guild_id=bot_actions.guild_id)";
const COLS: &str = "id,guild_id,actor_id,payload,state,outcome,created_at,expires_at,claim,enrollment_id,joined_at_ns,server_admin_request_id";
const LIVE_SERVER_ADMIN_REQUEST: &str = "SELECT g.request_id FROM server_admin_guilds g
    JOIN server_admins a ON a.user_id=g.user_id AND a.grant_id=g.grant_id
    WHERE g.disabled=0";

fn row_action(r: &Row) -> Result<BotAction> {
    Ok(BotAction {
        id: r.get(0)?,
        guild_id: r.get(1)?,
        actor_id: r.get(2)?,
        action: serde_json::from_str(&r.get::<String>(3)?)?,
        state: r.get(4)?,
        outcome: r.get(5)?,
        created_at: r.get(6)?,
        expires_at: r.get(7)?,
        claim: r.get(8)?,
        enrollment_id: r.get(9)?,
        joined_at_ns: r.get(10)?,
        server_admin_request_id: r.get(11)?,
    })
}
fn key() -> String {
    format!("{:032x}", rand::random::<u128>())
}

// Internal callers can resolve current membership at the transaction. Dashboard
// callers must preserve the identity already authorized for the request.
struct ActionScope {
    guild: i64,
    expected: Option<GuildEnrollment>,
}
impl From<i64> for ActionScope {
    fn from(guild: i64) -> Self {
        Self {
            guild,
            expected: None,
        }
    }
}
impl From<&GuildEnrollment> for ActionScope {
    fn from(enrollment: &GuildEnrollment) -> Self {
        Self {
            guild: enrollment.guild_id,
            expected: Some(enrollment.clone()),
        }
    }
}
impl ActionScope {
    fn verify_conn(&self, conn: &impl SqlExecutor) -> Result<()> {
        if let Some(enrollment) = &self.expected {
            super::enrollments::verify_enrollment_conn(conn, enrollment)?;
        }
        super::guild_stores::refuse_fenced_write(conn, self.guild)?;
        Ok(())
    }
}

/// Unknown remote commit outcomes must be retried with the same request key.
pub async fn enqueue_bot_action(
    db: &Db,
    guild: i64,
    actor: i64,
    request: &str,
    action: Action,
    now: i64,
    limits: Limits,
) -> Result<BotAction> {
    enqueue_bot_action_inner(db, guild.into(), actor, request, action, now, limits).await
}

/// Queue admission cannot bind a previously authorized intent to a later membership.
pub async fn enqueue_enrolled_bot_action(
    db: &Db,
    enrollment: &GuildEnrollment,
    actor: i64,
    request: &str,
    action: Action,
    now: i64,
    limits: Limits,
) -> Result<BotAction> {
    enqueue_bot_action_inner(db, enrollment.into(), actor, request, action, now, limits).await
}

async fn enqueue_bot_action_inner(
    db: &Db,
    scope: ActionScope,
    actor: i64,
    request: &str,
    action: Action,
    now: i64,
    limits: Limits,
) -> Result<BotAction> {
    let guild = scope.guild;
    limits.validate()?;
    action.validate()?;
    // Existing jobs must still decode and be claimable so the worker can retire them.
    anyhow::ensure!(
        !action.changes_system_log_channel(),
        "system log channels require approval in System log channels"
    );
    anyhow::ensure!(guild > 0 && actor > 0, "invalid guild or actor");
    anyhow::ensure!(
        !request.is_empty()
            && request.len() <= 64
            && request
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
        crate::bot_actions::RequestKeyError::Invalid
    );
    let (request, payload, resource, id) = (
        request.to_owned(),
        serde_json::to_string(&action)?,
        action.resource(),
        key(),
    );
    db.with_conn(move |conn| {
        let tx = conn.transaction_immediate()?;
        scope.verify_conn(&tx)?;
        let enrollment = match scope.expected {
            Some(enrollment) => enrollment,
            None => super::enrollments::active_enrollment_conn(&tx, guild)?
                .context("bot membership is not enrolled")?,
        };
        let existing = tx
            .query_row(
                &format!("SELECT {COLS} FROM bot_actions WHERE guild_id=?1 AND request_key=?2"),
                params![guild, request.as_str()],
                row_action,
            )
            .optional()?;
        if let Some(existing) = existing {
            anyhow::ensure!(
                existing.actor_id == actor && existing.action == action,
                "request key conflicts with another action"
            );
            if existing.enrollment_id.as_deref() != Some(enrollment.id.as_str())
                || existing.joined_at_ns != Some(enrollment.joined_at_ns)
            {
                return Err(crate::bot_actions::RequestKeyError::EnrollmentChanged.into());
            }
            tx.finish_read()?;
            return Ok(existing);
        }
        let request_time = crate::bot_actions::request_key_time(&request, now)?;
        let floor = action_request_floor(&tx)?
            .max(now.saturating_sub(i64::from(limits.history_retention_secs)));
        if request_time <= floor {
            return Err(crate::bot_actions::RequestKeyError::Expired.into());
        }
        if let Some(event) = resource.strip_prefix("log:") {
            // A newer queued log-channel intent is the same class as a direct
            // mapping write: occupying work for that event cannot block recovery.
            // Supersede shares this transaction with the capacity and insert below;
            // a failed admission rolls back the supersede as well.
            supersede_resource_action_with(
                &tx,
                guild,
                &format!("log:{event}"),
                "superseded_by_newer_request",
            )?;
        } else if resource == "leave" {
            // Re-departing is idempotent in Discord (an already-left guild
            // returns unknown-guild), so a newer owner request must replace an
            // older leave that is still queued or whose Discord outcome was
            // lost. Otherwise one uncertain row would block removal forever.
            // The guild's actual state stays observable in the owner directory.
            supersede_resource_action_with(&tx, guild, &resource, "superseded_by_newer_request")?;
        }
        let count: i64 = tx.query_row(
            "SELECT count(*) FROM bot_actions WHERE guild_id=?1 AND enrollment_id=?2
             AND state IN ('pending','claimed','running','uncertain')",
            params![guild, enrollment.id.as_str()],
            |r| Ok(r.get(0)?),
        )?;
        anyhow::ensure!(
            count < i64::from(limits.pending_per_guild),
            "guild action queue is full"
        );
        let active: i64 = tx.query_row(
            "SELECT count(*) FROM bot_actions WHERE guild_id=?1 AND resource=?2 AND enrollment_id=?3
             AND state IN ('pending','claimed','running','uncertain')",
            params![guild, resource.as_str(), enrollment.id.as_str()],
            |r| Ok(r.get(0)?),
        )?;
        anyhow::ensure!(
            active == 0,
            "an action for this target is still pending or uncertain"
        );
        let expires = now
            .checked_add(i64::from(limits.max_age_secs))
            .context("action expiry overflow")?;
        // Capture delegated approval under the same lock as admission. The
        // request ID changes even when the same person regains the same guild.
        tx.execute_rows(
            &format!(
                "INSERT INTO bot_actions
                 (id,guild_id,actor_id,request_key,resource,payload,state,created_at,expires_at,
                  request_created_at,enrollment_id,joined_at_ns,server_admin_request_id)
                 VALUES(?1,?2,?3,?4,?5,?6,'pending',?7,?8,?9,?10,?11,
                        ({LIVE_SERVER_ADMIN_REQUEST}
                         AND g.guild_id=?2 AND g.user_id=?3 AND g.enrollment_id=?10))"
            ),
            params![
                id.as_str(),
                guild,
                actor,
                request,
                resource,
                payload,
                now,
                expires,
                request_time,
                enrollment.id,
                enrollment.joined_at_ns
            ],
            1,
        )?;
        let result = tx.query_row(
            &format!("SELECT {COLS} FROM bot_actions WHERE id=?1"),
            params![id],
            row_action,
        )?;
        tx.commit()?;
        Ok(result)
    })
    .await
}

pub async fn bot_action(db: &Db, guild: i64, id: &str) -> Result<Option<BotAction>> {
    bot_action_inner(db, guild.into(), id).await
}

pub async fn enrolled_bot_action(
    db: &Db,
    enrollment: &GuildEnrollment,
    id: &str,
) -> Result<Option<BotAction>> {
    bot_action_inner(db, enrollment.into(), id).await
}

async fn bot_action_inner(db: &Db, scope: ActionScope, id: &str) -> Result<Option<BotAction>> {
    let guild = scope.guild;
    let id = id.to_owned();
    db.with_conn(move |conn| {
        let tx = conn.transaction_primary_snapshot()?;
        scope.verify_conn(&tx)?;
        let job = tx
            .query_row(
                &format!("SELECT {COLS} FROM bot_actions WHERE guild_id=?1 AND id=?2 AND {ACTIVE}"),
                params![guild, id],
                row_action,
            )
            .optional()?;
        tx.finish_read()?;
        Ok(job)
    })
    .await
}

pub async fn recent_bot_actions(db: &Db, guild: i64) -> Result<Vec<BotAction>> {
    recent_bot_actions_inner(db, guild.into()).await
}

pub async fn recent_enrolled_bot_actions(
    db: &Db,
    enrollment: &GuildEnrollment,
) -> Result<Vec<BotAction>> {
    recent_bot_actions_inner(db, enrollment.into()).await
}

async fn recent_bot_actions_inner(db: &Db, scope: ActionScope) -> Result<Vec<BotAction>> {
    let guild = scope.guild;
    db.with_conn(move |conn| {
        let tx = conn.transaction_primary_snapshot()?;
        scope.verify_conn(&tx)?;
        let mut stmt = tx.prepare(&format!(
            "SELECT {COLS} FROM bot_actions WHERE guild_id=?1
             AND enrollment_id=(SELECT id FROM guild_enrollments WHERE guild_id=?1 AND active=1)
             AND {ACTIVE}
             ORDER BY created_at DESC,id DESC LIMIT 50"
        ))?;
        let rows = stmt.query_map(params![guild], row_action)?;
        let result = rows.collect::<Result<Vec<_>>>()?;
        drop(stmt);
        tx.finish_read()?;
        Ok(result)
    })
    .await
}

fn claim_next_sql() -> String {
    // Expiry searches use bot_actions_expiry; selecting one oldest job must
    // walk pending order so LIMIT can stop without sorting all live jobs.
    format!("SELECT {COLS} FROM bot_actions INDEXED BY bot_actions_pending WHERE state='pending' AND expires_at>?1 AND {ACTIVE} AND {UNFENCED}
                      ORDER BY created_at,id LIMIT 1")
}

fn action_due_expression() -> String {
    // Separate the two searches so expiry uses (state,expires_at) and pending
    // admission keeps its own indexed branch. Both require active membership
    // in an unfenced guild.
    format!(
        "EXISTS(SELECT 1 FROM bot_actions WHERE {ACTIVE}
                AND state IN ('pending','claimed','running') AND expires_at<=?1 AND {UNFENCED})
            OR EXISTS(SELECT 1 FROM bot_actions WHERE {ACTIVE} AND state='pending' AND {UNFENCED})"
    )
}

fn poll_due_sql() -> String {
    format!("SELECT {}", action_due_expression())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BotWorkDue {
    Idle,
    Action,
    BanExpiry,
}

/// The first eligible scheduler branch. Action work takes precedence, and the
/// scheduler checks expiry again after draining it. A hint never authorizes dispatch.
pub async fn bot_work_due(db: &Db, now: i64, waiting_guilds: &[i64]) -> Result<BotWorkDue> {
    let waiting_guilds = serde_json::to_string(waiting_guilds)?;
    db.with_conn(move |conn| {
        conn.query_row_advisory(
            &format!(
                "SELECT CASE WHEN {} THEN 1 WHEN EXISTS({}) THEN 2 ELSE 0 END",
                action_due_expression(),
                super::moderation::DUE_EXPIRY_SQL
            ),
            params![now, "[]", waiting_guilds],
            |row| match row.get::<i64>(0)? {
                0 => Ok(BotWorkDue::Idle),
                1 => Ok(BotWorkDue::Action),
                2 => Ok(BotWorkDue::BanExpiry),
                value => anyhow::bail!("invalid bot work advisory result: {value}"),
            },
        )
    })
    .await
}

/// Claim one job. Expired running work is never claimed again, even after restart.
pub async fn claim_bot_action(db: &Db, now: i64) -> Result<Option<BotAction>> {
    db.with_conn(move |conn| {
        // An advisory read avoids idle write transactions/receipts. Replica lag
        // can defer a poll but never authorizes dispatch: claim below is primary.
        // Only unfenced rows can trigger a poll. Once opened, the primary
        // transaction can process overdue receipts across guilds.
        let due: bool =
            conn.query_row_advisory(&poll_due_sql(), params![now], |r| Ok(r.get(0)?))?;
        if !due {
            return Ok(None);
        }
        claim_bot_action_tx(conn.transaction_immediate()?, now)
    })
    .await
}

/// Revalidate a positive scheduler advisory on the primary.
pub async fn claim_advised_bot_action(db: &Db, now: i64) -> Result<Option<BotAction>> {
    if db.is_remote() && !db.is_read_only() {
        let write_deadline = db.capture_write_deadline();
        #[cfg(test)]
        let after_due_read = db.after_advised_due_read.lock().unwrap().take();
        let result = db
            .with_conn_before(write_deadline, move |conn| {
                claim_advised_bot_action_bounded(
                    conn,
                    now,
                    true,
                    #[cfg(test)]
                    after_due_read,
                )
            })
            .await;
        match result {
            // A concurrent commit can invalidate a deferred transaction's
            // promotion. Recheck due work on a fresh primary snapshot under
            // the original captured write deadline.
            Err(ref error) if crate::db_compat::is_database_busy(error) => {
                #[cfg(test)]
                if let Some(hook) = db.after_advised_busy.lock().unwrap().take() {
                    hook();
                }
                return db
                    .with_conn_before(write_deadline, move |conn| {
                        claim_advised_bot_action_bounded(
                            conn,
                            now,
                            false,
                            #[cfg(test)]
                            None,
                        )
                    })
                    .await;
            }
            result => return result,
        }
    }
    db.with_conn(move |conn| {
        let tx = conn.transaction_primary_snapshot()?;
        let due: bool = tx.query_row(&poll_due_sql(), params![now], |r| Ok(r.get(0)?))?;
        tx.finish_read()?;
        if !due {
            return Ok(None);
        }
        claim_bot_action_tx(conn.transaction_immediate()?, now)
    })
    .await
}

fn claim_advised_bot_action_bounded(
    conn: super::BoundedConnection<'_>,
    now: i64,
    promote: bool,
    #[cfg(test)] after_due_read: Option<super::AdvisedClaimHook>,
) -> Result<Option<BotAction>> {
    let mut tx = if promote {
        conn.transaction_capture(false)?
    } else {
        conn.transaction_primary_snapshot()?
    };
    let due: bool = tx.query_row(&poll_due_sql(), params![now], |r| Ok(r.get(0)?))?;
    if !due {
        tx.finish_read()?;
        return Ok(None);
    }
    let tx = if promote {
        // The positive check and the write share one primary transaction.
        #[cfg(test)]
        if let Some(hook) = after_due_read {
            hook();
        }
        tx.prepare_capture_write()?;
        tx
    } else {
        tx.finish_read()?;
        conn.transaction_immediate()?
    };
    claim_bot_action_tx(tx, now)
}

const EXPIRE_UNSTARTED_SQL: &str =
    "UPDATE bot_actions SET state='expired',outcome='expired_before_execution',finished_at=?1
         WHERE id IN (SELECT id FROM bot_actions
         WHERE state IN ('pending','claimed') AND expires_at<=?1 LIMIT 64)";
const MARK_EXPIRED_RUNNING_UNCERTAIN_SQL: &str =
    "UPDATE bot_actions SET state='uncertain',outcome='worker_outcome_unknown'
         WHERE id IN (SELECT id FROM bot_actions
         WHERE state='running' AND expires_at<=?1 LIMIT 64)";

fn claim_bot_action_tx(tx: Transaction, now: i64) -> Result<Option<BotAction>> {
    tx.execute_matching(EXPIRE_UNSTARTED_SQL, params![now])?;
    tx.execute_matching(MARK_EXPIRED_RUNNING_UNCERTAIN_SQL, params![now])?;
    let job = tx
        .query_row(&claim_next_sql(), params![now], row_action)
        .optional()?;
    let Some(mut job) = job else {
        tx.commit()?;
        return Ok(None);
    };
    job.action.validate()?;
    let claim = key();
    tx.execute_matching(
        "UPDATE bot_actions SET state='claimed',claim=?1,claimed_at=?2
         WHERE id=?3 AND state='pending'",
        params![claim.as_str(), now, job.id.as_str()],
    )?;
    job.claim = Some(claim);
    job.state = ActionState::Claimed.as_str().into();
    tx.commit()?;
    Ok(Some(job))
}

/// Consume an authorized claim before dispatch, or close it if approval ended.
pub async fn begin_bot_action(db: &Db, job: &BotAction, now: i64) -> Result<bool> {
    let job = job.clone();
    db.with_conn(move |conn| {
        let tx = conn.transaction_immediate()?;
        if !claimed_identity_matches(&tx, &job, Some(ActionState::Claimed))? {
            tx.finish_read()?;
            return Ok(false);
        }
        let approved = server_admin_request_is_live(&tx, &job)?;
        let transition = if approved {
            "state='running'"
        } else {
            "state='failed',outcome='permission_revoked',finished_at=?3"
        };
        let n = tx.execute_matching(
            &format!(
                "UPDATE bot_actions SET {transition}
             WHERE id=?1 AND claim=?2 AND state='claimed' AND expires_at>?3 AND {ACTIVE}"
            ),
            params![job.id, job.claim, now],
        )?;
        tx.commit()?;
        Ok(approved && n == 1)
    })
    .await
}

/// Completion is claim-bound and atomic with the local effect/audit. A failed
/// receipt must never cause another Discord mutation; running becomes uncertain.
pub async fn finish_bot_action(
    db: &Db,
    job: &BotAction,
    state: &str,
    outcome: &str,
) -> Result<bool> {
    finish_bot_action_inner(db, job, state, outcome, CompletionPolicy::Trusted, None).await
}

/// Worker completion: a local log-setting effect must still be within its deadline
/// when the primary writer lock is acquired. Remote unban results may arrive late.
/// `requested_at` is when the Discord request was sent, if one was: a confirmed
/// ban is ordered against ban and unban records saved after it.
pub async fn finish_dispatched_bot_action(
    db: &Db,
    job: &BotAction,
    state: &str,
    outcome: &str,
    requested_at: Option<chrono::DateTime<chrono::Utc>>,
) -> Result<bool> {
    finish_bot_action_inner(
        db,
        job,
        state,
        outcome,
        CompletionPolicy::Dispatched,
        requested_at,
    )
    .await
}

async fn finish_bot_action_inner(
    db: &Db,
    job: &BotAction,
    state: &str,
    outcome: &str,
    policy: CompletionPolicy,
    requested_at: Option<chrono::DateTime<chrono::Utc>>,
) -> Result<bool> {
    anyhow::ensure!(
        ActionState::from_saved(state).is_completion(),
        "invalid action outcome"
    );
    let (job, state, outcome) = (job.clone(), state.to_owned(), outcome.to_owned());
    db.with_conn(move |conn| {
        let state = ActionState::from_saved(&state);
        let tx = conn.transaction_immediate()?;
        if !claimed_identity_matches(&tx, &job, None)? {
            tx.finish_read()?;
            return Ok(false);
        }
        let (state, outcome) = if policy == CompletionPolicy::Dispatched
            && state == ActionState::Succeeded
            && matches!(job.action, Action::SetLogChannel { .. })
            && chrono::Utc::now().timestamp() >= job.expires_at
        {
            (ActionState::Failed, "expired_before_execution".to_owned())
        } else {
            (state, outcome)
        };
        let (state, outcome) =
            if state == ActionState::Succeeded && job.action.changes_system_log_channel() {
                (
                    ActionState::Failed,
                    "system_log_requires_approval".to_owned(),
                )
            } else {
                (state, outcome)
            };
        let check_fence = state == ActionState::Succeeded
            && (policy == CompletionPolicy::Dispatched
                || matches!(job.action, Action::SetLogChannel { .. }));
        let unfenced_guild = if check_fence {
            super::guild_stores::try_authorize_guild_write(&tx, job.guild_id)?
        } else {
            None
        };
        let write_fenced = check_fence && unfenced_guild.is_none();
        let (state, outcome) = if write_fenced && matches!(job.action, Action::SetLogChannel { .. })
        {
            (ActionState::Failed, "guild_move_fenced".to_owned())
        } else {
            (state, outcome)
        };
        let changed = tx.execute_matching(
            &format!(
                "UPDATE bot_actions SET state=?1,outcome=?2,finished_at=unixepoch()
             WHERE id=?3 AND claim=?4 AND state IN ('running','uncertain') AND {ACTIVE}"
            ),
            params![
                state.as_str(),
                outcome.as_str(),
                job.id.as_str(),
                job.claim.as_deref()
            ],
        )?;
        if changed == 0 {
            tx.finish_read()?;
            return Ok(false);
        }
        if state == ActionState::Succeeded {
            match &job.action {
                Action::Ban {
                    user_id,
                    reason,
                    duration_minutes,
                    ..
                } if !write_fenced => {
                    let pending_gateway_echo = record_confirmed_ban_conn(
                        &tx,
                        &job,
                        *user_id,
                        reason,
                        *duration_minutes,
                        requested_at,
                    )?;
                    let data = serde_json::json!({
                        "reason":reason, "source":"webui", "action_id":job.id, "outcome":outcome,
                        "pending_gateway_echo":pending_gateway_echo,
                    })
                    .to_string();
                    tx.execute_rows(
                        "INSERT INTO events(guild_id,event_type,user_id,actor_id,data,created_at)
                         VALUES(?1,'member_ban',?2,?3,?4,?5)",
                        params![job.guild_id, user_id, job.actor_id, data, now_str()],
                        1,
                    )?;
                }
                Action::Ban { .. } => {}
                Action::Unban { user_id, reason } if !write_fenced => {
                    tx.execute_matching(
                        "UPDATE bans SET active=0 WHERE guild_id=?1 AND user_id=?2",
                        params![job.guild_id, user_id],
                    )?;
                    let data = serde_json::json!({
                        "reason":reason, "source":"webui", "action_id":job.id, "outcome":outcome,
                    })
                    .to_string();
                    tx.execute_rows(
                        "INSERT INTO events(guild_id,event_type,user_id,actor_id,data,created_at)
                         VALUES(?1,'member_unban',?2,?3,?4,?5)",
                        params![job.guild_id, user_id, job.actor_id, data, now_str()],
                        1,
                    )?;
                }
                Action::Unban { .. } => {}
                Action::SetLogChannel { event, channel_id } => {
                    if let Some(unfenced) = unfenced_guild {
                        write_log_channel_conn(&unfenced, event, *channel_id)?;
                    }
                }
                Action::MemberSync { .. } => {}
                Action::LeaveGuild {} => {}
            }
        }
        tx.commit()?;
        Ok(true)
    })
    .await
}

/// Discord confirmed this queued ban, requested at `requested_at`. A later
/// unban or ban keeps the current ban, as for gateway deliveries:
/// - The bot's gateway echo of this request (saved with the action ID) is this
///   ban's row: fill it, keeping its observation time so a later unban, even
///   one applied after this completion, still ends it. If a later unban or ban
///   already ended it, it stays ended history. Check later boundaries from the
///   echo's observation, so an earlier unban does not discard its deadline.
///   A saved owned delivery supplies that observation even before projection;
///   date an inserted row at that observation so older unbans cannot end it.
/// - Without a known echo, a ban or unban saved after the request was sent, applied
///   or still pending, means this ban is history: record it ended and leave the
///   current row untouched. Otherwise end any older active row, kept as
///   history, and insert this ban. Either row is dated when the request was
///   sent, so a later observation, even one saved after this completion,
///   still orders after it. Retain provisional recovery in the audit event:
///   the first exact owned echo can reconcile this fallback if saved later.
///
/// A requested duration binds its deadline to this row and membership only
/// while this row is the active ban and nothing later is saved, never to a
/// later ban.
fn record_confirmed_ban_conn(
    conn: &impl SqlExecutor,
    job: &BotAction,
    user_id: i64,
    reason: &str,
    duration_minutes: Option<u32>,
    requested_at: Option<chrono::DateTime<chrono::Utc>>,
) -> Result<Option<serde_json::Value>> {
    let echo: Option<(i64, bool, String)> = conn
        .query_row(
            "SELECT id, active, created_at FROM bans WHERE guild_id=?1 AND user_id=?2 AND operation_id=?3
             ORDER BY id LIMIT 1",
            params![job.guild_id, user_id, job.id.as_str()],
            |row| Ok((row.get(0)?, row.get::<i64>(1)? != 0, row.get(2)?)),
        )
        .optional()?;
    // Projection order must not hide a durable owned observation. Use the first
    // matching delivery, so a redelivery cannot move this ban past an unban.
    let echo_at = match &echo {
        Some((_, _, at)) => Some(at.clone()),
        None => conn
            .query_row(
                "SELECT json_extract(payload, '$.observed_at') FROM gateway_ban_deliveries
                 WHERE guild_id=?1 AND user_id=?2 AND kind='ban' AND enrollment_id=?3
                   AND json_extract(payload, '$.payload.Ban.owned_by_bot')=1
                   AND json_extract(payload, '$.payload.Ban.operation_id')=?4
                 ORDER BY observed_at_ms, rowid LIMIT 1",
                params![
                    job.guild_id,
                    user_id,
                    job.enrollment_id.as_deref(),
                    job.id.as_str()
                ],
                |row| Ok(row.get::<String>(0)?),
            )
            .optional()?,
    };
    // Keep the request-time fallback when no valid observation is available.
    let observed_at = echo_at
        .as_deref()
        .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
        .map(|at| at.with_timezone(&chrono::Utc))
        .or(requested_at);
    let pending_echo = echo.is_none() && echo_at.is_none();
    let current = match observed_at {
        Some(at) => !ban_or_unban_saved_since(
            conn,
            job.guild_id,
            user_id,
            job.enrollment_id.as_deref(),
            &job.id,
            at,
        )?,
        None => true,
    };
    let (row_id, deadline_row) = match echo {
        Some((row_id, active, _)) => {
            conn.execute_rows(
                "UPDATE bans SET moderator_id=?1, reason=?2 WHERE id=?3",
                params![job.actor_id, reason, row_id],
                1,
            )?;
            (row_id, (active && current).then_some(row_id))
        }
        None => {
            if current {
                conn.execute_matching(
                    "UPDATE bans SET active=0 WHERE guild_id=?1 AND user_id=?2 AND active=1",
                    params![job.guild_id, user_id],
                )?;
            }
            // Use the known echo observation, otherwise request start. The
            // same anchor must govern later gateway projection as completion.
            let created_at = observed_at.map_or_else(now_str, |at| at.to_rfc3339());
            let row_id = conn.query_row_write(
                "INSERT INTO bans (guild_id, user_id, moderator_id, reason, created_at, active, operation_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) RETURNING id",
                params![
                    job.guild_id,
                    user_id,
                    job.actor_id,
                    reason,
                    created_at,
                    current,
                    job.id.as_str()
                ],
                |row| Ok(row.get::<i64>(0)?),
            )?;
            (row_id, current.then_some(row_id))
        }
    };
    let expires_at = duration_minutes
        .map(|minutes| {
            chrono::Utc::now()
                .timestamp()
                .checked_add(i64::from(minutes) * 60)
                .context("ban expiry overflow")
        })
        .transpose()?;
    if let (Some(expires_at), Some(row_id)) = (expires_at, deadline_row) {
        conn.execute_rows(
            "UPDATE bans SET expires_at=?1, expiry_enrollment_id=?2 WHERE id=?3",
            params![expires_at, job.enrollment_id.as_deref(), row_id],
            1,
        )?;
    }
    // Keep provisional recovery with the retained moderation event, not the
    // prunable action receipt. A late first echo must use the original deadline.
    Ok(pending_echo.then(|| {
        serde_json::json!({
            "ban_id": row_id,
            "enrollment_id": job.enrollment_id,
            // Once armed, only the row owns the deadline: claiming consumes
            // it there. Keep recovery intent only for a never-armed deadline.
            "expires_at": expires_at.filter(|_| deadline_row.is_none()),
        })
    }))
}

/// Whether another request's ban row, a `member_unban` event, a gateway unban
/// delivery or another request's gateway ban delivery of this membership was
/// saved for the user at or after `at`, applied or not. These are the boundaries a gateway ban
/// observation is ordered against, plus the bans still waiting to be applied.
fn ban_or_unban_saved_since(
    conn: &impl SqlExecutor,
    guild_id: i64,
    user_id: i64,
    enrollment_id: Option<&str>,
    operation_id: &str,
    at: chrono::DateTime<chrono::Utc>,
) -> Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM gateway_ban_deliveries
             WHERE guild_id=?1 AND user_id=?2 AND observed_at_ms>=?3 AND enrollment_id=?5
               AND (kind='unban' OR (kind='ban'
                 AND json_extract(payload, '$.payload.Ban.operation_id') IS NOT ?6)))
          OR EXISTS(SELECT 1 FROM bans WHERE guild_id=?1 AND user_id=?2
             AND julianday(created_at)>julianday(?4) AND operation_id IS NOT ?6)
          OR EXISTS(SELECT 1 FROM events WHERE guild_id=?1 AND user_id=?2
             AND event_type='member_unban' AND julianday(created_at)>=julianday(?4))",
        params![
            guild_id,
            user_id,
            at.timestamp_millis(),
            at.to_rfc3339(),
            enrollment_id,
            operation_id
        ],
        |row| Ok(row.get::<bool>(0)?),
    )
}

/// The first exact owned echo can arrive after completion used request time.
/// Reconcile that provisional row once, in the same transaction as its inbox save.
/// Completion with an already saved/projected echo has no pending marker, and
/// consuming the marker prevents redeliveries from re-dating or resurrecting it.
pub(super) fn reconcile_queued_ban_echo_conn<E: SqlExecutor>(
    unfenced: &super::guild_stores::UnfencedGuild<'_, E>,
    delivery: &GatewayBanDelivery,
) -> Result<()> {
    anyhow::ensure!(
        unfenced.guild_id() == delivery.enrollment.guild_id,
        "unfenced guild capability does not match target guild"
    );
    let conn = unfenced.conn();
    let GatewayBanPayload::Ban {
        owned_by_bot: true,
        operation_id: Some(operation),
        ..
    } = &delivery.payload
    else {
        return Ok(());
    };
    let pending = conn
        .query_row(
            "SELECT e.id, b.id, COALESCE(b.expires_at, json_extract(e.data, '$.pending_gateway_echo.expires_at')),
           b.expiry_enrollment_id
         FROM events e JOIN bans b ON b.guild_id=e.guild_id AND b.user_id=e.user_id
           AND b.operation_id=?3 AND b.id=json_extract(e.data, '$.pending_gateway_echo.ban_id')
         WHERE e.guild_id=?1 AND e.user_id=?2 AND e.event_type='member_ban'
           AND json_valid(e.data) AND json_extract(e.data, '$.source')='webui'
           AND json_extract(e.data, '$.action_id')=?3
           AND json_extract(e.data, '$.pending_gateway_echo.enrollment_id')=?4
         ORDER BY e.id LIMIT 1",
            params![
                delivery.enrollment.guild_id,
                delivery.user_id,
                operation.as_str(),
                delivery.enrollment.id.as_str()
            ],
            |row| {
                Ok((
                    row.get::<i64>(0)?,
                    row.get::<i64>(1)?,
                    row.get::<Option<i64>>(2)?,
                    row.get::<Option<String>>(3)?,
                ))
            },
        )
        .optional()?;
    let Some((event_id, row_id, expires_at, expiry_enrollment_id)) = pending else {
        return Ok(());
    };
    let at =
        chrono::DateTime::parse_from_rfc3339(&delivery.observed_at)?.with_timezone(&chrono::Utc);
    let current = !ban_or_unban_saved_since(
        conn,
        delivery.enrollment.guild_id,
        delivery.user_id,
        Some(&delivery.enrollment.id),
        operation,
        at,
    )?;
    if current {
        conn.execute_matching(
            "UPDATE bans SET active=0 WHERE guild_id=?1 AND user_id=?2 AND active=1 AND id!=?3",
            params![delivery.enrollment.guild_id, delivery.user_id, row_id],
        )?;
    }
    conn.execute_rows(
        "UPDATE bans SET created_at=?1, active=?2, expires_at=?3, expiry_enrollment_id=?4 WHERE id=?5",
        params![delivery.observed_at.as_str(), current, expires_at.filter(|_| current),
            expiry_enrollment_id.as_deref().or_else(|| expires_at.map(|_| delivery.enrollment.id.as_str())).filter(|_| current), row_id],
        1,
    )?;
    conn.execute_rows(
        "UPDATE events SET data=json_set(json_remove(data, '$.pending_gateway_echo'), '$.gateway_echo_observed_at', ?1) WHERE id=?2",
        params![delivery.observed_at.as_str(), event_id],
        1,
    )?;
    Ok(())
}

pub async fn cancel_bot_action(db: &Db, guild: i64, id: &str) -> Result<bool> {
    cancel_bot_action_inner(db, guild.into(), id).await
}

pub async fn cancel_enrolled_bot_action(
    db: &Db,
    enrollment: &GuildEnrollment,
    id: &str,
) -> Result<bool> {
    cancel_bot_action_inner(db, enrollment.into(), id).await
}

async fn cancel_bot_action_inner(db: &Db, scope: ActionScope, id: &str) -> Result<bool> {
    let guild = scope.guild;
    let id = id.to_owned();
    db.with_conn(move |conn| {
        let tx = conn.transaction_immediate()?;
        scope.verify_conn(&tx)?;
        let n = tx.execute_matching(
            &format!(
                "UPDATE bot_actions SET state='cancelled',outcome='cancelled_before_execution',
             finished_at=unixepoch() WHERE guild_id=?1 AND id=?2 AND {ACTIVE} AND (
               state IN ('pending','claimed')
               OR (state IN ('running','uncertain') AND resource LIKE 'log:%')
             )"
            ),
            params![guild, id],
        )?;
        tx.commit()?;
        Ok(n == 1)
    })
    .await
}

/// Direct bot/config writers supersede queued log changes in the same transaction.
pub(super) fn supersede_log_action<E: SqlExecutor>(
    unfenced: &super::guild_stores::UnfencedGuild<'_, E>,
    event: &str,
) -> Result<()> {
    supersede_resource_action_with(
        unfenced.conn(),
        unfenced.guild_id(),
        &format!("log:{event}"),
        "superseded_by_config_write",
    )
}

fn supersede_resource_action_with(
    conn: &impl SqlExecutor,
    guild: i64,
    resource: &str,
    outcome: &str,
) -> Result<()> {
    conn.execute_matching(
        &format!(
            "UPDATE bot_actions SET state='cancelled',outcome=?3,
         finished_at=unixepoch() WHERE guild_id=?1 AND resource=?2
         AND state IN ('pending','claimed','running','uncertain') AND {ACTIVE}"
        ),
        params![guild, resource, outcome],
    )?;
    Ok(())
}

fn action_request_floor(conn: &impl SqlExecutor) -> Result<i64> {
    let value: String = conn.query_row(
        "SELECT value FROM meta WHERE key='action_request_floor'",
        (),
        |r| Ok(r.get(0)?),
    )?;
    let floor = value
        .parse::<i64>()
        .context("invalid action request floor")?;
    anyhow::ensure!(floor >= 0, "invalid action request floor");
    Ok(floor)
}

/// Remove one bounded batch of resolved operational history. The rejection floor
/// and deletions commit together, so an old request cannot become new work after
/// cleanup, a restart, or a later increase in retention. Moderation audits are separate.
pub async fn prune_bot_action_history(db: &Db, now: i64, limits: Limits) -> Result<usize> {
    limits.validate()?;
    let cutoff = now
        .saturating_sub(i64::from(limits.history_retention_secs))
        .max(0);
    db.with_conn(move |conn| {
        const DUE: &str = "SELECT id FROM bot_actions INDEXED BY bot_actions_finished
            WHERE state IN ('succeeded','failed','cancelled','expired') AND request_created_at>0
            AND max(finished_at,request_created_at)<=?1
            ORDER BY max(finished_at,request_created_at),id LIMIT ?2";
        // A replica can delay housekeeping, never authorize its primary deletion.
        let due: i64 =
            conn.query_row(&format!("SELECT EXISTS({DUE})"), params![cutoff, 1], |r| {
                Ok(r.get(0)?)
            })?;
        if due == 0 {
            return Ok(0);
        }
        let mut tx = conn.transaction_primary_write()?;
        let primary_due: i64 =
            tx.query_row(&format!("SELECT EXISTS({DUE})"), params![cutoff, 1], |r| {
                Ok(r.get(0)?)
            })?;
        if primary_due == 0 {
            tx.finish_read()?;
            return Ok(0);
        }
        let floor = action_request_floor(&tx)?.max(cutoff);
        tx.prepare_reclaim()?;
        let deleted = tx.execute_reclaim(
            &format!("DELETE FROM bot_actions WHERE id IN ({DUE})"),
            params![cutoff, limits.cleanup_batch_size],
        )?;
        if deleted == 0 {
            tx.finish_read()?;
            return Ok(0);
        }
        tx.execute_reclaim_metadata_bounded(
            "UPDATE meta SET value=?1 WHERE key='action_request_floor'",
            params![floor.to_string()],
            tx.capacity_page_size()?.saturating_mul(1024),
        )?;
        tx.commit()?;
        Ok(deleted)
    })
    .await
}

fn claimed_identity_matches(
    conn: &impl SqlExecutor,
    job: &BotAction,
    expected_state: Option<ActionState<'_>>,
) -> Result<bool> {
    let stored = conn
        .query_row(
            &format!("SELECT {COLS} FROM bot_actions WHERE id=?1 AND claim=?2 AND {ACTIVE}"),
            params![job.id.as_str(), job.claim.as_deref()],
            row_action,
        )
        .optional()?;
    Ok(stored.is_some_and(|stored| {
        expected_state.is_none_or(|state| ActionState::from_saved(&stored.state) == state)
            && stored.guild_id == job.guild_id
            && stored.actor_id == job.actor_id
            && stored.server_admin_request_id == job.server_admin_request_id
            && stored.enrollment_id == job.enrollment_id
            && stored.joined_at_ns == job.joined_at_ns
            && stored.action == job.action
            && stored.expires_at == job.expires_at
    }))
}

fn server_admin_request_is_live(conn: &impl SqlExecutor, job: &BotAction) -> Result<bool> {
    let Some(request_id) = &job.server_admin_request_id else {
        return Ok(true);
    };
    conn.query_row(
        &format!(
            "SELECT EXISTS({LIVE_SERVER_ADMIN_REQUEST}
             AND g.guild_id=?1 AND g.user_id=?2 AND g.enrollment_id=?3 AND g.request_id=?4)"
        ),
        params![
            job.guild_id,
            job.actor_id,
            job.enrollment_id.as_deref(),
            request_id.as_str()
        ],
        |row| Ok(row.get::<bool>(0)?),
    )
}

/// Recheck membership, move fencing, and captured delegated approval.
pub async fn bot_action_dispatch(db: &Db, job: &BotAction) -> Result<BotActionDispatch> {
    check_bot_action_dispatch(db, job, false).await
}

/// The production worker also checks the exact grandfathered dashboard
/// authority of non-owner jobs without a captured delegated request.
pub async fn dashboard_bot_action_dispatch(
    db: &Db,
    job: &BotAction,
    instance_owner_id: u64,
) -> Result<BotActionDispatch> {
    let check_grandfathered = job.server_admin_request_id.is_none()
        && u64::try_from(job.actor_id) != Ok(instance_owner_id);
    check_bot_action_dispatch(db, job, check_grandfathered).await
}

async fn check_bot_action_dispatch(
    db: &Db,
    job: &BotAction,
    check_grandfathered: bool,
) -> Result<BotActionDispatch> {
    let job = job.clone();
    db.with_conn(move |conn| {
        let tx = conn.transaction_primary_write()?;
        let status = if !claimed_identity_matches(&tx, &job, Some(ActionState::Running))? {
            BotActionDispatch::EnrollmentEnded
        } else if super::guild_stores::guild_write_fenced(&tx, job.guild_id)? {
            BotActionDispatch::GuildMoveFenced
        } else {
            let approved = if check_grandfathered {
                tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM dashboard_discord_enrollments
                     WHERE guild_id=?1 AND enrollment_id=?2)",
                    params![job.guild_id, job.enrollment_id.as_deref()],
                    |row| Ok(row.get::<bool>(0)?),
                )?
            } else {
                server_admin_request_is_live(&tx, &job)?
            };
            if approved {
                BotActionDispatch::Ready
            } else {
                BotActionDispatch::PermissionRevoked
            }
        };
        tx.finish_read()?;
        Ok(status)
    })
    .await
}

/// Compatibility boolean for callers that do not need the refusal reason.
pub async fn bot_action_can_dispatch(db: &Db, job: &BotAction) -> Result<bool> {
    Ok(bot_action_dispatch(db, job).await? == BotActionDispatch::Ready)
}

#[cfg(test)]
mod query_plan_tests {
    use super::*;
    #[test]
    fn action_poll_claim_and_expiry_use_index_searches() {
        let path =
            std::env::temp_dir().join(format!("action_plans_{:032x}.db", rand::random::<u128>()));
        let db = Db::open(&path, 2).unwrap();
        db.with_conn_sync(|conn| {
            crate::db::tests::assert_index_plan(conn, &poll_due_sql(), params![123], false);
            crate::db::tests::assert_index_plan(conn, &claim_next_sql(), params![123], true);
            for sql in [EXPIRE_UNSTARTED_SQL, MARK_EXPIRED_RUNNING_UNCERTAIN_SQL] {
                let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
                let plan = stmt
                    .query_map(params![123], |r| Ok(r.get::<String>(3)?))?
                    .collect::<Result<Vec<_>>>()?;
                assert!(
                    plan.iter()
                        .any(|line| line.contains("bot_actions_expiry (state=? AND expires_at<?)")),
                    "expiry must use a range search for {sql}: {plan:?}"
                );
            }
            Ok(())
        })
        .unwrap();
        drop(db);
        let _ = std::fs::remove_file(path);
    }
}
