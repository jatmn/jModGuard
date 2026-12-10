//! Owner-issued grants for dashboard enrollment of a limited set of guilds.
use super::*;
use libsql::params::IntoParams;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ServerAdminGrant {
    #[serde(serialize_with = "crate::ids::ser_i64_str")]
    pub user_id: i64,
    pub grant_id: String,
    pub server_limit: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ServerAdminError {
    #[error("A current server admin grant is required.")]
    GrantRequired,
    #[error("The grant or enrollment request changed. Reload and try again.")]
    Changed,
    #[error("This server already has dashboard access or has another enrollment request.")]
    GuildInUse,
    #[error("Your server enrollment limit has been reached.")]
    Limit,
    #[error("No active bot membership is available. Try again after the bot joins.")]
    AwaitingMembership,
    #[error("This request requires an approved server admin application.")]
    ApprovalRequired,
    #[error("Too many enrollment requests. Try again in a minute.")]
    RateLimited,
}

impl ServerAdminError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::GrantRequired => "server_admin_grant_required",
            Self::Changed => "server_admin_changed",
            Self::GuildInUse => "server_admin_guild_in_use",
            Self::Limit => "server_admin_limit",
            Self::AwaitingMembership => "server_admin_awaiting_membership",
            Self::ApprovalRequired => "server_admin_approval_required",
            Self::RateLimited => "server_enrollment_rate_limited",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        Some(match code {
            "server_admin_grant_required" => Self::GrantRequired,
            "server_admin_changed" => Self::Changed,
            "server_admin_guild_in_use" => Self::GuildInUse,
            "server_admin_limit" => Self::Limit,
            "server_admin_awaiting_membership" => Self::AwaitingMembership,
            "server_admin_approval_required" => Self::ApprovalRequired,
            "server_enrollment_rate_limited" => Self::RateLimited,
            _ => return None,
        })
    }
}

fn new_revision() -> String {
    format!("{:032x}", rand::random::<u128>())
}

#[derive(Debug, Serialize)]
pub struct ServerAdminRequest {
    #[serde(serialize_with = "crate::ids::ser_i64_str")]
    pub user_id: i64,
    pub request_id: String,
    #[serde(serialize_with = "crate::ids::ser_i64_str")]
    pub origin_guild_id: i64,
    pub denied: bool,
}

fn admin_request(row: &Row) -> Result<ServerAdminRequest> {
    Ok(ServerAdminRequest {
        user_id: row.get(0)?,
        request_id: row.get(1)?,
        origin_guild_id: row.get(2)?,
        denied: row.get(3)?,
    })
}

fn read_admin_request(conn: &impl SqlExecutor, user: i64) -> Result<Option<ServerAdminRequest>> {
    conn.query_row(
        "SELECT user_id, request_id, origin_guild_id, denied
         FROM server_admin_requests WHERE user_id=?1",
        params![user],
        admin_request,
    )
    .optional()
}

fn read_grant(conn: &impl SqlExecutor, user: i64) -> Result<Option<ServerAdminGrant>> {
    conn.query_row(
        "SELECT grant_id, server_limit FROM server_admins WHERE user_id=?1",
        params![user],
        |row| {
            Ok(ServerAdminGrant {
                user_id: user,
                grant_id: row.get(0)?,
                server_limit: row.get(1)?,
            })
        },
    )
    .optional()
}

fn audit_enrollment(
    conn: &impl SqlExecutor,
    guild: i64,
    user: i64,
    actor: Option<i64>,
    event: &str,
    at: DateTime<Utc>,
) -> Result<()> {
    super::guild_stores::refuse_fenced_write(conn, guild)?;
    insert_event_conn(
        conn,
        guild,
        event,
        Some(user),
        actor,
        None,
        at.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true),
    )?;
    Ok(())
}

pub async fn grant_server_admin(db: &Db, user: i64) -> Result<bool> {
    grant_server_admin_request(db, user, None, None).await
}

pub(super) async fn grant_server_admin_request(
    db: &Db,
    user: i64,
    expected_request: Option<String>,
    actor: Option<i64>,
) -> Result<bool> {
    anyhow::ensure!(user > 0, "invalid user ID");
    db.with_conn(move |conn| {
        let mut tx = conn.transaction_primary_write()?;
        if let Some(grant) = read_grant(&tx, user)? {
            anyhow::ensure!(
                expected_request.is_none_or(|request| request == grant.grant_id),
                ServerAdminError::Changed
            );
            tx.finish_read()?;
            return Ok(false);
        }
        let application = read_admin_request(&tx, user)?;
        let pending = application.as_ref().filter(|request| !request.denied);
        if let Some(expected) = expected_request {
            anyhow::ensure!(
                pending.is_some_and(|request| expected == request.request_id),
                ServerAdminError::Changed
            );
        }
        tx.ensure_mutation_receipt()?;
        let grant_id = pending.map_or_else(new_revision, |request| request.request_id.clone());
        tx.execute_rows(
            "INSERT INTO server_admins (user_id, grant_id) VALUES (?1, ?2)",
            params![user, grant_id],
            1,
        )?;
        if let Some(application) = application {
            tx.execute_rows(
                "DELETE FROM server_admin_requests WHERE user_id=?1",
                params![user],
                1,
            )?;
            audit_enrollment(
                &tx,
                application.origin_guild_id,
                user,
                actor,
                super::moderation::SERVER_ADMIN_APPROVED_EVENT,
                Utc::now(),
            )?;
        }
        tx.commit()?;
        Ok(true)
    })
    .await
}

pub async fn revoke_server_admin(db: &Db, user: i64, grant_id: String) -> Result<bool> {
    anyhow::ensure!(user > 0, "invalid user ID");
    db.with_conn(move |conn| {
        let mut tx = conn.transaction_primary_write()?;
        let current: Option<String> = tx
            .query_row(
                "SELECT grant_id FROM server_admins WHERE user_id=?1",
                params![user],
                |row| Ok(row.get(0)?),
            )
            .optional()?;
        let Some(current) = current else {
            tx.finish_read()?;
            return Ok(false);
        };
        anyhow::ensure!(current == grant_id, ServerAdminError::Changed);
        tx.ensure_mutation_receipt()?;
        tx.execute_rows(
            "DELETE FROM server_admins WHERE user_id=?1 AND grant_id=?2",
            params![user, grant_id],
            1,
        )?;
        tx.commit()?;
        Ok(true)
    })
    .await
}

#[derive(Debug, Serialize)]
pub struct ManagedServerAdmin {
    #[serde(flatten)]
    pub grant: ServerAdminGrant,
    pub guilds: Vec<ServerEnrollmentRequest>,
}

// Capture grants, requests, and their live memberships in one primary
// snapshot, including admins who have no current assignments.
pub async fn list_server_admins(db: &Db) -> Result<Vec<ManagedServerAdmin>> {
    db.with_conn(|conn| {
        let tx = conn.transaction_primary_snapshot()?;
        let mut stmt = tx.prepare(&format!(
            "SELECT a.user_id, a.grant_id, a.server_limit,
                        g.guild_id, g.user_id, g.request_id, COALESCE(j.name, g.guild_name),
                        {ENROLLMENT_STATUS_COLUMNS}
                 FROM server_admins a
                 LEFT JOIN server_admin_guilds g
                   ON a.user_id=g.user_id AND a.grant_id=g.grant_id AND g.disabled=0
                 LEFT JOIN guild_join_info j ON g.guild_id=j.guild_id
                 ORDER BY a.user_id, g.guild_id"
        ))?;
        let mut admins = std::collections::BTreeMap::new();
        for result in stmt.query_map((), |row| {
            let user_id = row.get(0)?;
            let grant = ServerAdminGrant {
                user_id,
                grant_id: row.get(1)?,
                server_limit: row.get(2)?,
            };
            let guild = match row.get::<Option<i64>>(3)? {
                Some(_) => Some(enrollment_request(row, 3)?),
                None => None,
            };
            Ok((grant, guild))
        })? {
            let (grant, guild) = result?;
            let admin = admins.entry(grant.user_id).or_insert(ManagedServerAdmin {
                grant,
                guilds: Vec::new(),
            });
            admin.guilds.extend(guild);
        }
        drop(stmt);
        tx.finish_read()?;
        Ok(admins.into_values().collect())
    })
    .await
}

pub(super) async fn set_server_admin_limit(
    db: &Db,
    user_id: i64,
    grant_id: String,
    server_limit: u32,
) -> Result<()> {
    db.with_conn(move |conn| {
        let mut tx = conn.transaction_primary_write()?;
        tx.ensure_mutation_receipt()?;
        let changed = tx.execute_rows(
            "UPDATE server_admins SET server_limit=?1 WHERE user_id=?2 AND grant_id=?3",
            params![i64::from(server_limit), user_id, grant_id],
            1,
        )?;
        anyhow::ensure!(changed == 1, ServerAdminError::Changed);
        tx.commit()
    })
    .await
}

pub(super) async fn revoke_server_admin_guild(
    db: &Db,
    user_id: i64,
    grant_id: String,
    guild_id: i64,
    request_id: String,
) -> Result<()> {
    db.with_conn(move |conn| {
        let mut tx = conn.transaction_primary_write()?;
        tx.ensure_mutation_receipt()?;
        // Retain the guild fence and match the exact request of the live grant.
        let changed = tx.execute_rows(
            "UPDATE server_admin_guilds SET disabled=1
             WHERE user_id=?1 AND grant_id=?2 AND guild_id=?3 AND request_id=?4 AND disabled=0
               AND EXISTS (SELECT 1 FROM server_admins WHERE user_id=?1 AND grant_id=?2)",
            params![user_id, grant_id, guild_id, request_id],
            1,
        )?;
        anyhow::ensure!(changed == 1, ServerAdminError::Changed);
        tx.commit()
    })
    .await
}

#[derive(Debug, Serialize)]
pub struct ServerEnrollmentRequest {
    #[serde(serialize_with = "crate::ids::ser_i64_str")]
    pub guild_id: i64,
    #[serde(serialize_with = "crate::ids::ser_i64_str")]
    pub user_id: i64,
    pub request_id: String,
    pub guild_name: String,
    pub status: ServerEnrollmentStatus,
    pub needs_install: bool,
    pub needs_admin_approval: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ServerEnrollmentStatus {
    Pending,
    Approved,
    Active,
    Ended,
    Denied,
}

const ENROLLMENT_STATUS_COLUMNS: &str = "
    g.approved_at_ns IS NOT NULL, g.enrollment_id IS NOT NULL,
           EXISTS(SELECT 1 FROM guild_enrollments e
                  WHERE e.guild_id=g.guild_id AND e.id=g.enrollment_id AND e.active=1),
           g.approved_enrollment_id IS NULL AND NOT EXISTS(
               SELECT 1 FROM guild_enrollments e
               WHERE e.guild_id=g.guild_id AND e.active=1),
           g.approved_enrollment_id IS NOT NULL AND NOT EXISTS(
               SELECT 1 FROM guild_enrollments e
               WHERE e.guild_id=g.guild_id AND e.id=g.approved_enrollment_id AND e.active=1),
           NOT EXISTS(SELECT 1 FROM server_admins c
                      WHERE c.user_id=g.user_id AND c.grant_id=g.grant_id)";

const LIVE_ENROLLMENT_REQUESTS: &str = "
    FROM server_admin_guilds g
    JOIN server_admins a ON a.user_id=g.user_id AND a.grant_id=g.grant_id
    WHERE g.disabled=0";

const REVIEWABLE_ENROLLMENT_REQUESTS: &str = "
    FROM server_admin_guilds g
    LEFT JOIN server_admins a ON a.user_id=g.user_id AND a.grant_id=g.grant_id
    LEFT JOIN server_admin_requests p ON p.user_id=g.user_id AND p.request_id=g.grant_id AND p.denied=0
    WHERE g.disabled=0 AND (a.user_id IS NOT NULL OR p.user_id IS NOT NULL)";

fn enrollment_request(row: &Row, start: i32) -> Result<ServerEnrollmentRequest> {
    let approved: bool = row.get(start + 4)?;
    let bound: bool = row.get(start + 5)?;
    let active: bool = row.get(start + 6)?;
    let approval_ended: bool = row.get(start + 8)?;
    let status = if active {
        ServerEnrollmentStatus::Active
    } else if bound || approval_ended {
        ServerEnrollmentStatus::Ended
    } else if approved {
        ServerEnrollmentStatus::Approved
    } else {
        ServerEnrollmentStatus::Pending
    };
    Ok(ServerEnrollmentRequest {
        guild_id: row.get(start)?,
        user_id: row.get(start + 1)?,
        request_id: row.get(start + 2)?,
        guild_name: row.get(start + 3)?,
        status,
        needs_install: row.get(start + 7)?,
        needs_admin_approval: row.get(start + 9)?,
    })
}

fn read_enrollment_requests(
    conn: &impl SqlExecutor,
    sql: &str,
    args: impl IntoParams + Send,
) -> Result<Vec<ServerEnrollmentRequest>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT g.guild_id, g.user_id, g.request_id, g.guild_name, {ENROLLMENT_STATUS_COLUMNS} {sql}"
    ))?;
    let rows = stmt
        .query_map(args, |row| enrollment_request(row, 0))?
        .collect::<std::result::Result<_, _>>()?;
    Ok(rows)
}

#[derive(Serialize)]
pub struct ServerEnrollmentReviewQueue {
    pub admin_requests: Vec<ServerAdminRequest>,
    pub requests: Vec<ServerEnrollmentRequest>,
}

pub async fn server_enrollment_review_queue(db: &Db) -> Result<ServerEnrollmentReviewQueue> {
    db.with_conn(|conn| {
        let tx = conn.transaction_primary_snapshot()?;
        let requests = pending_enrollments(&tx)?;
        let mut stmt = tx.prepare(
            "SELECT user_id, request_id, origin_guild_id, denied
             FROM server_admin_requests WHERE denied=0 ORDER BY user_id",
        )?;
        let admin_requests = stmt
            .query_map((), admin_request)?
            .collect::<std::result::Result<_, _>>()?;
        drop(stmt);
        tx.finish_read()?;
        Ok(ServerEnrollmentReviewQueue {
            admin_requests,
            requests,
        })
    })
    .await
}

fn pending_enrollments(conn: &impl SqlExecutor) -> Result<Vec<ServerEnrollmentRequest>> {
    read_enrollment_requests(
        conn,
        &format!(
            "{REVIEWABLE_ENROLLMENT_REQUESTS} AND g.approved_at_ns IS NULL ORDER BY g.guild_id"
        ),
        (),
    )
}

pub async fn pending_server_enrollments(db: &Db) -> Result<Vec<ServerEnrollmentRequest>> {
    db.with_conn(|conn| {
        let tx = conn.transaction_primary_snapshot()?;
        let rows = pending_enrollments(&tx)?;
        tx.finish_read()?;
        Ok(rows)
    })
    .await
}

pub async fn server_admin_enrollments(
    db: &Db,
    user: i64,
) -> Result<(ServerAdminGrant, Vec<ServerEnrollmentRequest>)> {
    db.with_conn(move |conn| {
        let tx = conn.transaction_primary_snapshot()?;
        let grant = read_grant(&tx, user)?.ok_or(ServerAdminError::GrantRequired)?;
        let requests = read_enrollment_requests(
            &tx,
            &format!("{LIVE_ENROLLMENT_REQUESTS} AND g.user_id=?1 ORDER BY g.guild_id"),
            params![user],
        )?;
        tx.finish_read()?;
        Ok((grant, requests))
    })
    .await
}

pub struct ServerEnrollmentProfile {
    pub grant: Option<ServerAdminGrant>,
    pub admin_request: Option<ServerAdminRequest>,
    pub requests: Vec<ServerEnrollmentRequest>,
    pub denied_requests: Vec<(i64, String)>,
}

pub async fn server_enrollment_profile(db: &Db, user: i64) -> Result<ServerEnrollmentProfile> {
    db.with_conn(move |conn| {
        let tx = conn.transaction_primary_snapshot()?;
        let grant = read_grant(&tx, user)?;
        let admin_request = read_admin_request(&tx, user)?;
        let requests = read_enrollment_requests(
            &tx,
            &format!("{REVIEWABLE_ENROLLMENT_REQUESTS} AND g.user_id=?1 ORDER BY g.guild_id"),
            params![user],
        )?;
        let mut stmt = tx.prepare(
            "SELECT guild_id, request_id FROM server_enrollment_denials
             WHERE user_id=?1 ORDER BY guild_id",
        )?;
        let denied_requests = stmt
            .query_map(params![user], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<std::result::Result<_, _>>()?;
        drop(stmt);
        tx.finish_read()?;
        Ok(ServerEnrollmentProfile {
            grant,
            admin_request,
            requests,
            denied_requests,
        })
    })
    .await
}

const ENROLLMENT_SUBMISSIONS_PER_MINUTE: usize = 5;

fn next_enrollment_rate_window(
    conn: &impl SqlExecutor,
    user: i64,
    now: DateTime<Utc>,
) -> Result<String> {
    let prior: Option<String> = conn
        .query_row(
            "SELECT submission_times FROM server_enrollment_rate_windows WHERE user_id=?1",
            params![user],
            |row| Ok(row.get(0)?),
        )
        .optional()?;
    let mut times: Vec<i64> = prior
        .as_deref()
        .map(serde_json::from_str)
        .transpose()?
        .unwrap_or_default();
    let now = now.timestamp_millis();
    times.retain(|submitted| *submitted > now.saturating_sub(60_000));
    anyhow::ensure!(
        times.len() < ENROLLMENT_SUBMISSIONS_PER_MINUTE,
        ServerAdminError::RateLimited
    );
    times.push(now);
    Ok(serde_json::to_string(&times)?)
}

pub async fn request_server_enrollment(
    db: &Db,
    user: i64,
    grant_id: String,
    guild: i64,
    guild_name: String,
) -> Result<bool> {
    submit_server_enrollment(db, user, Some(grant_id), guild, guild_name).await
}

pub(super) async fn submit_server_enrollment(
    db: &Db,
    user: i64,
    expected_grant: Option<String>,
    guild: i64,
    guild_name: String,
) -> Result<bool> {
    anyhow::ensure!(
        user > 0 && guild > 0 && (1..=100).contains(&guild_name.chars().count()),
        "invalid server enrollment request"
    );
    db.with_conn(move |conn| {
        let mut tx = conn.transaction_primary_write()?;
        let grant = read_grant(&tx, user)?;
        let (grant_id, limit, new_application) = match (grant, expected_grant) {
            (Some(grant), Some(expected)) if expected == grant.grant_id => {
                (grant.grant_id, i64::from(grant.server_limit), false)
            }
            (None, None) => match read_admin_request(&tx, user)? {
                Some(application) if !application.denied => (application.request_id, 1, false),
                _ => (new_revision(), 1, true),
            },
            (Some(_), None) => return Err(ServerAdminError::Changed.into()),
            _ => return Err(ServerAdminError::GrantRequired.into()),
        };
        let used: i64 = tx.query_row(
            "SELECT COUNT(*) FROM server_admin_guilds
             WHERE user_id=?1 AND grant_id=?2 AND disabled=0",
            params![user, grant_id.as_str()],
            |row| Ok(row.get(0)?),
        )?;
        let current = tx
            .query_row(
                "SELECT g.user_id, g.grant_id, g.disabled, COALESCE(g.enrollment_id,g.approved_enrollment_id),
                        EXISTS(SELECT 1 FROM server_admins a
                               WHERE a.user_id=g.user_id AND a.grant_id=g.grant_id)
                        OR EXISTS(SELECT 1 FROM server_admin_requests p
                                  WHERE p.user_id=g.user_id AND p.request_id=g.grant_id AND p.denied=0)
                 FROM server_admin_guilds g WHERE g.guild_id=?1",
                params![guild],
                |row| {
                    Ok((
                        row.get::<i64>(0)?,
                        row.get::<String>(1)?,
                        row.get::<bool>(2)?,
                        row.get::<Option<String>>(3)?,
                        row.get::<bool>(4)?,
                    ))
                },
            )
            .optional()?;
        let replacing_current = current
            .as_ref()
            .is_some_and(|(owner, revision, disabled, _, _)| {
                *owner == user && revision == &grant_id && !disabled
            });
        let active = active_enrollment_conn(&tx, guild)?;
        if replacing_current
            && current.as_ref().is_some_and(|(_, _, _, bound, _)| {
                bound.as_ref().is_none_or(|bound| {
                    active.as_ref().is_some_and(|current| &current.id == bound)
                })
            })
        {
            tx.finish_read()?;
            return Ok(false);
        }
        let grandfathered: bool = tx.query_row(
            &format!(
                "SELECT EXISTS(SELECT 1 FROM guild_enrollments e
                 WHERE e.guild_id=?1 AND e.active=1 AND {GRANDFATHERED_DASHBOARD})"
            ),
            params![guild],
            |row| Ok(row.get(0)?),
        )?;
        if grandfathered
            || current.is_some_and(|(owner, _, disabled, _, live)| owner != user && !disabled && live)
        {
            return Err(ServerAdminError::GuildInUse.into());
        }
        anyhow::ensure!(replacing_current || used < limit, ServerAdminError::Limit);
        let now = Utc::now();
        let rate_window = next_enrollment_rate_window(&tx, user, now)?;
        tx.ensure_mutation_receipt()?;
        if new_application {
            tx.execute_rows(
                "INSERT INTO server_admin_requests (user_id,request_id,origin_guild_id)
                 VALUES (?1,?2,?3) ON CONFLICT(user_id) DO UPDATE SET
                 request_id=excluded.request_id, origin_guild_id=excluded.origin_guild_id, denied=0",
                params![user, grant_id.as_str(), guild],
                1,
            )?;
            audit_enrollment(
                &tx,
                guild,
                user,
                Some(user),
                super::moderation::SERVER_ADMIN_REQUESTED_EVENT,
                now,
            )?;
        }
        tx.execute_rows(
            "INSERT INTO server_admin_guilds (guild_id,user_id,grant_id,request_id,guild_name)
             VALUES (?1,?2,?3,?4,?5) ON CONFLICT(guild_id) DO UPDATE SET
             user_id=excluded.user_id, grant_id=excluded.grant_id, request_id=excluded.request_id,
             guild_name=excluded.guild_name, approved_at_ns=NULL, approved_enrollment_id=NULL,
             enrollment_id=NULL, disabled=0",
            params![guild, user, grant_id, new_revision(), guild_name],
             1,
        )?;
        tx.execute_rows(
            "DELETE FROM server_enrollment_denials WHERE user_id=?1 AND guild_id=?2",
            params![user, guild],
            1,
        )?;
        audit_enrollment(
            &tx,
            guild,
            user,
            Some(user),
            super::moderation::SERVER_ENROLLMENT_REQUESTED_EVENT,
            now,
        )?;
        tx.execute_rows(
            "INSERT INTO server_enrollment_rate_windows (user_id,submission_times)
             VALUES (?1,?2) ON CONFLICT(user_id) DO UPDATE SET submission_times=excluded.submission_times",
            params![user, rate_window],
            1,
        )?;
        tx.commit()?;
        Ok(true)
    })
    .await
}

pub async fn approve_server_enrollment(
    db: &Db,
    guild: i64,
    request_id: String,
    approved_at_ns: i64,
) -> Result<bool> {
    approve_server_enrollment_as(db, guild, request_id, approved_at_ns, None).await
}

pub(super) async fn approve_server_enrollment_as(
    db: &Db,
    guild: i64,
    request_id: String,
    approved_at_ns: i64,
    actor: Option<i64>,
) -> Result<bool> {
    anyhow::ensure!(guild > 0 && approved_at_ns > 0, "invalid approval");
    db.with_conn(move |conn| {
        let mut tx = conn.transaction_primary_write()?;
        let (user, approved, needs_admin_approval): (i64, bool, bool) = tx
            .query_row(
                &format!(
                    "SELECT g.user_id, g.approved_at_ns IS NOT NULL, a.user_id IS NULL
                     {REVIEWABLE_ENROLLMENT_REQUESTS} AND g.guild_id=?1 AND g.request_id=?2"
                ),
                params![guild, request_id.as_str()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?
            .ok_or(ServerAdminError::Changed)?;
        anyhow::ensure!(!needs_admin_approval, ServerAdminError::ApprovalRequired);
        if approved {
            tx.finish_read()?;
            return Ok(false);
        }
        let active = active_enrollment_conn(&tx, guild)?.map(|enrollment| enrollment.id);
        tx.ensure_mutation_receipt()?;
        tx.execute_rows(
            "UPDATE server_admin_guilds SET approved_at_ns=?3, approved_enrollment_id=?4
             WHERE guild_id=?1 AND request_id=?2",
            params![guild, request_id, approved_at_ns, active],
            1,
        )?;
        audit_enrollment(
            &tx,
            guild,
            user,
            actor,
            super::moderation::SERVER_ENROLLMENT_APPROVED_EVENT,
            Utc::now(),
        )?;
        tx.commit()?;
        Ok(true)
    })
    .await
}

fn deny_enrollment_conn(
    tx: &crate::db_compat::Transaction,
    guild: i64,
    user: i64,
    request_id: &str,
    actor: Option<i64>,
) -> Result<()> {
    tx.execute_rows(
        "UPDATE server_admin_guilds SET disabled=1 WHERE guild_id=?1 AND request_id=?2",
        params![guild, request_id],
        1,
    )?;
    tx.execute_rows(
        "INSERT INTO server_enrollment_denials (user_id,guild_id,request_id)
         VALUES (?1,?2,?3) ON CONFLICT(user_id,guild_id) DO UPDATE SET
         request_id=excluded.request_id",
        params![user, guild, request_id],
        1,
    )?;
    audit_enrollment(
        tx,
        guild,
        user,
        actor,
        super::moderation::SERVER_ENROLLMENT_DENIED_EVENT,
        Utc::now(),
    )
}

pub(super) async fn deny_server_enrollment(
    db: &Db,
    guild: i64,
    request_id: String,
    actor: Option<i64>,
) -> Result<bool> {
    db.with_conn(move |conn| {
        let mut tx = conn.transaction_primary_write()?;
        let request: Option<i64> = tx
            .query_row(
                &format!(
                    "SELECT g.user_id {REVIEWABLE_ENROLLMENT_REQUESTS}
                     AND g.guild_id=?1 AND g.request_id=?2 AND g.approved_at_ns IS NULL"
                ),
                params![guild, request_id.as_str()],
                |row| Ok(row.get(0)?),
            )
            .optional()?;
        let Some(user) = request else {
            let denied = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM server_enrollment_denials
                 WHERE guild_id=?1 AND request_id=?2)",
                params![guild, request_id],
                |row| Ok(row.get::<bool>(0)?),
            )?;
            anyhow::ensure!(denied, ServerAdminError::Changed);
            tx.finish_read()?;
            return Ok(false);
        };
        tx.ensure_mutation_receipt()?;
        deny_enrollment_conn(&tx, guild, user, &request_id, actor)?;
        tx.commit()?;
        Ok(true)
    })
    .await
}

pub(super) async fn deny_server_admin_request(
    db: &Db,
    user: i64,
    request_id: String,
    actor: Option<i64>,
) -> Result<bool> {
    db.with_conn(move |conn| {
        let mut tx = conn.transaction_primary_write()?;
        let request = read_admin_request(&tx, user)?
            .filter(|request| request.request_id == request_id)
            .ok_or(ServerAdminError::Changed)?;
        if request.denied {
            tx.finish_read()?;
            return Ok(false);
        }
        // A pending application uses the default one-server limit. Release
        // its reservation while retaining the requester's refusal status.
        let pending = tx
            .query_row(
                "SELECT guild_id, request_id FROM server_admin_guilds
                 WHERE user_id=?1 AND grant_id=?2 AND disabled=0 AND approved_at_ns IS NULL",
                params![user, request_id.as_str()],
                |row| Ok((row.get(0)?, row.get::<String>(1)?)),
            )
            .optional()?;
        tx.ensure_mutation_receipt()?;
        tx.execute_rows(
            "UPDATE server_admin_requests SET denied=1 WHERE user_id=?1 AND request_id=?2",
            params![user, request_id],
            1,
        )?;
        if let Some((guild, enrollment_request)) = pending {
            deny_enrollment_conn(&tx, guild, user, &enrollment_request, actor)?;
        }
        audit_enrollment(
            &tx,
            request.origin_guild_id,
            user,
            actor,
            super::moderation::SERVER_ADMIN_DENIED_EVENT,
            Utc::now(),
        )?;
        tx.commit()?;
        Ok(true)
    })
    .await
}

struct ApprovedRequest {
    approved_enrollment_id: Option<String>,
    bound_enrollment_id: Option<String>,
}

fn approved_request(
    conn: &impl SqlExecutor,
    guild: i64,
    user: i64,
    request_id: &str,
) -> Result<ApprovedRequest> {
    conn.query_row(
        "SELECT g.approved_enrollment_id, g.enrollment_id FROM server_admin_guilds g
         JOIN server_admins a ON a.user_id=g.user_id AND a.grant_id=g.grant_id
         WHERE g.guild_id=?1 AND g.user_id=?2 AND g.request_id=?3 AND g.disabled=0
           AND g.approved_at_ns IS NOT NULL",
        params![guild, user, request_id],
        |row| {
            Ok(ApprovedRequest {
                approved_enrollment_id: row.get(0)?,
                bound_enrollment_id: row.get(1)?,
            })
        },
    )
    .optional()?
    .ok_or_else(|| ServerAdminError::Changed.into())
}

pub async fn verify_server_install_request(
    db: &Db,
    guild: i64,
    user: i64,
    request_id: String,
) -> Result<()> {
    db.with_conn(move |conn| {
        let tx = conn.transaction_primary_snapshot()?;
        let approved = approved_request(&tx, guild, user, &request_id)?;
        anyhow::ensure!(
            approved.bound_enrollment_id.is_none()
                && approved.approved_enrollment_id.is_none()
                && active_enrollment_conn(&tx, guild)?.is_none(),
            ServerAdminError::Changed
        );
        tx.finish_read()
    })
    .await
}

pub async fn finish_server_enrollment(
    db: &Db,
    guild: i64,
    user: i64,
    request_id: String,
) -> Result<bool> {
    db.with_conn(move |conn| {
        let mut tx = conn.transaction_primary_write()?;
        let approved = approved_request(&tx, guild, user, &request_id)?;
        let live =
            active_enrollment_conn(&tx, guild)?.ok_or(ServerAdminError::AwaitingMembership)?;
        // If approval saw an existing membership, keep its exact identity.
        // If none was active, the first completed request binds the membership
        // observed after approval, even if Discord delivered that join late.
        anyhow::ensure!(
            approved
                .approved_enrollment_id
                .is_none_or(|reviewed| reviewed == live.id),
            ServerAdminError::Changed
        );
        if let Some(bound) = approved.bound_enrollment_id {
            anyhow::ensure!(live.id == bound, ServerAdminError::Changed);
            tx.finish_read()?;
            return Ok(false);
        }
        tx.ensure_mutation_receipt()?;
        tx.execute_rows(
            "UPDATE server_admin_guilds SET enrollment_id=?3 WHERE guild_id=?1 AND request_id=?2",
            params![guild, request_id, live.id],
            1,
        )?;
        tx.commit()?;
        Ok(true)
    })
    .await
}

/// End dashboard enrollment without retiring the bot's observed membership.
pub(super) async fn remove_server_enrollment(
    db: &Db,
    guild: i64,
    user: i64,
    enrollment_id: String,
    request_id: Option<String>,
) -> Result<()> {
    db.with_conn(move |conn| {
        let mut tx = conn.transaction_primary_write()?;
        anyhow::ensure!(
            active_enrollment_conn(&tx, guild)?.is_some_and(|active| active.id == enrollment_id),
            ServerAdminError::Changed
        );
        tx.ensure_mutation_receipt()?;
        let changed = match request_id {
            Some(request_id) => tx.execute_rows(
                "UPDATE server_admin_guilds SET disabled=1
                 WHERE guild_id=?1 AND enrollment_id=?2 AND user_id=?3 AND request_id=?4
                   AND disabled=0 AND EXISTS (
                       SELECT 1 FROM server_admins a
                       WHERE a.user_id=?3 AND a.grant_id=server_admin_guilds.grant_id
                   )",
                params![guild, enrollment_id, user, request_id],
                1,
            )?,
            None => tx.execute_rows(
                "DELETE FROM dashboard_discord_enrollments WHERE guild_id=?1 AND enrollment_id=?2",
                params![guild, enrollment_id],
                1,
            )?,
        };
        anyhow::ensure!(changed == 1, ServerAdminError::Changed);
        audit_enrollment(
            &tx,
            guild,
            user,
            Some(user),
            super::moderation::SERVER_ENROLLMENT_REMOVED_EVENT,
            Utc::now(),
        )?;
        tx.commit()
    })
    .await
}

// Only this exact membership was enrolled when the instance upgraded.
pub(super) const GRANDFATHERED_DASHBOARD: &str =
    "EXISTS(SELECT 1 FROM dashboard_discord_enrollments d
            WHERE d.guild_id=e.guild_id AND d.enrollment_id=e.id)";

// A grant has no standing beyond the approved, currently bound membership.
pub(super) const LIVE_DELEGATE: &str = "
    SELECT g.user_id FROM server_admin_guilds g
    JOIN server_admins a ON a.user_id=g.user_id AND a.grant_id=g.grant_id
    WHERE g.guild_id=e.guild_id AND g.enrollment_id=e.id AND g.disabled=0 AND e.active=1";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuildDashboardAccess {
    DiscordOnly,
    Delegated(i64),
    Restricted,
}

impl GuildDashboardAccess {
    pub fn permits(self, user: u64) -> bool {
        match self {
            Self::DiscordOnly => true,
            Self::Delegated(delegate) => u64::try_from(delegate) == Ok(user),
            Self::Restricted => false,
        }
    }
}

pub async fn dashboard_guild_enrollment(
    db: &Db,
    guild: i64,
) -> Result<Option<(GuildEnrollment, GuildDashboardAccess)>> {
    db.with_conn(move |conn| {
        let tx = conn.transaction_primary_snapshot()?;
        let row = tx
            .query_row(
                &format!(
                    "SELECT e.id,e.joined_at_ns,
                            {GRANDFATHERED_DASHBOARD},
                            ({LIVE_DELEGATE})
                     FROM guild_enrollments e WHERE e.guild_id=?1 AND e.active=1"
                ),
                params![guild],
                |row| {
                    let grandfathered: bool = row.get(2)?;
                    let delegate: Option<i64> = row.get(3)?;
                    let access = match (grandfathered, delegate) {
                        (true, _) => GuildDashboardAccess::DiscordOnly,
                        (false, Some(user)) => GuildDashboardAccess::Delegated(user),
                        (false, None) => GuildDashboardAccess::Restricted,
                    };
                    Ok((
                        GuildEnrollment {
                            guild_id: guild,
                            id: row.get(0)?,
                            joined_at_ns: row.get(1)?,
                        },
                        access,
                    ))
                },
            )
            .optional()?;
        tx.finish_read()?;
        Ok(row)
    })
    .await
}

/// Discovery only. Every guild route rechecks the grant and live membership.
pub async fn dashboard_server_admin_access(
    db: &Db,
    user: i64,
    guilds: Vec<i64>,
) -> Result<(bool, std::collections::HashSet<i64>)> {
    let access = dashboard_access_snapshot(db, user, guilds, false).await?;
    Ok((access.can_enroll_server, access.blocked_guilds))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ManagedServerStatus {
    SetUp,
    Pending,
    BotNotInvited,
    NotEnrolled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ServerEnrollmentRemoval {
    pub enrollment_id: String,
    pub request_id: Option<String>,
}

pub struct ManagedServerEnrollment {
    pub status: ManagedServerStatus,
    pub is_candidate: bool,
    pub can_request: bool,
    pub removal: Option<ServerEnrollmentRemoval>,
    pub member_count: Option<i64>,
}

#[derive(serde::Deserialize)]
struct DashboardGuildObservation {
    guild_id: i64,
    enrollment_id: Option<String>,
    member_count: Option<i64>,
    grandfathered: u8,
    delegate: Option<i64>,
    reservation: Option<i64>,
    request_id: Option<String>,
    pending: u8,
}

pub struct DashboardProfileAccess {
    pub can_enroll_server: bool,
    pub is_system_admin: bool,
    pub blocked_guilds: std::collections::HashSet<i64>,
    pub enrolled_guilds: std::collections::HashSet<i64>,
    pub managed_enrollments: std::collections::HashMap<i64, ManagedServerEnrollment>,
}

/// Profile discovery only. Protected operations check live authorization separately.
pub async fn dashboard_profile_access(
    db: &Db,
    user: i64,
    guilds: Vec<i64>,
) -> Result<DashboardProfileAccess> {
    dashboard_access_snapshot(db, user, guilds, true).await
}

async fn dashboard_access_snapshot(
    db: &Db,
    user: i64,
    guilds: Vec<i64>,
    include_system_admin: bool,
) -> Result<DashboardProfileAccess> {
    let guilds = serde_json::to_string(&guilds)?;
    let system_admin = if include_system_admin {
        "EXISTS(SELECT 1 FROM system_admins WHERE user_id=?1)"
    } else {
        "0"
    };
    db.with_conn(move |conn| {
        let tx = conn.transaction_primary_snapshot()?;
        let (can_enroll_server, is_system_admin, guilds): (bool, bool, String) = tx.query_row(
            &format!(
                "SELECT EXISTS(SELECT 1 FROM server_admins WHERE user_id=?1), {system_admin},
                        (SELECT json_group_array(json_object(
                             'guild_id', candidate.value,
                             'enrollment_id', e.id,
                             'member_count', CASE WHEN e.id IS NOT NULL AND j.recorded_at_ns >= e.joined_at_ns THEN j.member_count END,
                             'grandfathered', {GRANDFATHERED_DASHBOARD},
                             'delegate', ({LIVE_DELEGATE}),
                             'reservation', CASE WHEN g.disabled=0 AND
                                 (a.user_id IS NOT NULL OR p.user_id IS NOT NULL) THEN g.user_id END,
                             'request_id', g.request_id,
                             'pending', CASE WHEN g.disabled=0 AND
                                 (a.user_id IS NOT NULL OR p.user_id IS NOT NULL) AND
                                 g.enrollment_id IS NULL AND
                                 (g.approved_enrollment_id IS NULL OR g.approved_enrollment_id=e.id)
                                 THEN 1 ELSE 0 END))
                         FROM json_each(?2) candidate
                         LEFT JOIN guild_enrollments e ON e.guild_id=candidate.value AND e.active=1
                         LEFT JOIN guild_join_info j ON j.guild_id=candidate.value
                         LEFT JOIN server_admin_guilds g ON g.guild_id=candidate.value
                         LEFT JOIN server_admins a ON a.user_id=g.user_id AND a.grant_id=g.grant_id
                         LEFT JOIN server_admin_requests p
                           ON p.user_id=g.user_id AND p.request_id=g.grant_id AND p.denied=0)",
            ),
            params![user, guilds],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        tx.finish_read()?;
        let guilds: Vec<DashboardGuildObservation> = serde_json::from_str(&guilds)?;
        let mut access = DashboardProfileAccess {
            can_enroll_server,
            is_system_admin,
            blocked_guilds: Default::default(),
            enrolled_guilds: Default::default(),
            managed_enrollments: Default::default(),
        };
        for guild in guilds {
            let bot_present = guild.enrollment_id.is_some();
            let grandfathered = guild.grandfathered != 0;
            let delegated = guild.delegate == Some(user);
            if bot_present {
                access.enrolled_guilds.insert(guild.guild_id);
                if !grandfathered && !delegated {
                    access.blocked_guilds.insert(guild.guild_id);
                }
            } else if can_enroll_server {
                access.blocked_guilds.insert(guild.guild_id);
            }
            let status = if grandfathered || guild.delegate.is_some() {
                ManagedServerStatus::SetUp
            } else if guild.pending != 0 {
                ManagedServerStatus::Pending
            } else if bot_present {
                ManagedServerStatus::NotEnrolled
            } else {
                ManagedServerStatus::BotNotInvited
            };
            let removal = guild.enrollment_id.and_then(|enrollment_id| {
                if grandfathered {
                    Some(ServerEnrollmentRemoval { enrollment_id, request_id: None })
                } else if delegated {
                    guild.request_id.map(|request_id| ServerEnrollmentRemoval {
                        enrollment_id, request_id: Some(request_id),
                    })
                } else {
                    None
                }
            });
            let is_candidate = !grandfathered
                && guild.reservation.is_none_or(|reserving_user| reserving_user == user);
            access.managed_enrollments.insert(guild.guild_id, ManagedServerEnrollment {
                status,
                is_candidate,
                can_request: is_candidate
                    && matches!(status, ManagedServerStatus::NotEnrolled | ManagedServerStatus::BotNotInvited),
                removal,
                member_count: guild.member_count,
            });
        }
        Ok(access)
    })
    .await
}

/// Fixture for an active enrollment whose Discord-based dashboard access was
/// preserved at upgrade. Tests for new joins call `enroll_guild` directly.
#[cfg(feature = "test-support")]
pub async fn enroll_test_dashboard_guild(
    db: &Db,
    guild_id: i64,
    joined_at_ns: i64,
) -> Result<GuildEnrollment> {
    let enrollment = enroll_guild(db, guild_id, joined_at_ns)
        .await?
        .context("fixture guild membership was not observed")?;
    let enrollment_id = enrollment.id.clone();
    db.with_conn(move |conn| {
        let mut tx = conn.transaction_primary_write()?;
        tx.ensure_mutation_receipt()?;
        tx.execute_rows(
            "INSERT INTO dashboard_discord_enrollments (guild_id, enrollment_id) VALUES (?1, ?2)
             ON CONFLICT(guild_id) DO UPDATE SET enrollment_id=excluded.enrollment_id",
            params![guild_id, enrollment_id],
            1,
        )?;
        tx.commit()
    })
    .await?;
    Ok(enrollment)
}
