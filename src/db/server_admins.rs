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
}

impl ServerAdminError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::GrantRequired => "server_admin_grant_required",
            Self::Changed => "server_admin_changed",
            Self::GuildInUse => "server_admin_guild_in_use",
            Self::Limit => "server_admin_limit",
            Self::AwaitingMembership => "server_admin_awaiting_membership",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        Some(match code {
            "server_admin_grant_required" => Self::GrantRequired,
            "server_admin_changed" => Self::Changed,
            "server_admin_guild_in_use" => Self::GuildInUse,
            "server_admin_limit" => Self::Limit,
            "server_admin_awaiting_membership" => Self::AwaitingMembership,
            _ => return None,
        })
    }
}

fn new_revision() -> String {
    format!("{:032x}", rand::random::<u128>())
}

pub async fn grant_server_admin(db: &Db, user: i64) -> Result<bool> {
    anyhow::ensure!(user > 0, "invalid user ID");
    db.with_conn(move |conn| {
        let mut tx = conn.transaction_primary_write()?;
        let exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM server_admins WHERE user_id=?1)",
            params![user],
            |row| Ok(row.get(0)?),
        )?;
        if exists {
            tx.finish_read()?;
            return Ok(false);
        }
        tx.ensure_mutation_receipt()?;
        tx.execute_rows(
            "INSERT INTO server_admins (user_id, grant_id) VALUES (?1, ?2)",
            params![user, new_revision()],
            1,
        )?;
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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ServerEnrollmentStatus {
    Pending,
    Approved,
    Active,
    Ended,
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
               WHERE e.guild_id=g.guild_id AND e.id=g.approved_enrollment_id AND e.active=1)";

const LIVE_ENROLLMENT_REQUESTS: &str = "
    FROM server_admin_guilds g
    JOIN server_admins a ON a.user_id=g.user_id AND a.grant_id=g.grant_id
    WHERE g.disabled=0";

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

pub async fn pending_server_enrollments(db: &Db) -> Result<Vec<ServerEnrollmentRequest>> {
    db.with_conn(|conn| {
        let tx = conn.transaction_primary_snapshot()?;
        let rows = read_enrollment_requests(
            &tx,
            &format!("{LIVE_ENROLLMENT_REQUESTS} AND g.approved_at_ns IS NULL ORDER BY g.guild_id"),
            (),
        )?;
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
        let grant = tx
            .query_row(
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
            .optional()?
            .ok_or(ServerAdminError::GrantRequired)?;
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

/// Guilds eligible to appear in the request picker. OAuth permission and
/// final grant admission are checked again when a request is submitted.
pub async fn server_enrollment_candidates(
    db: &Db,
    user: i64,
    guilds: Vec<i64>,
) -> Result<std::collections::HashSet<i64>> {
    if guilds.is_empty() {
        return Ok(Default::default());
    }
    let guilds = serde_json::to_string(&guilds)?;
    db.with_conn(move |conn| {
        let tx = conn.transaction_primary_snapshot()?;
        let mut stmt = tx.prepare(&format!(
            "SELECT candidate.value FROM json_each(?2) candidate
             LEFT JOIN server_admin_guilds g ON g.guild_id=candidate.value
             LEFT JOIN guild_enrollments e ON e.guild_id=candidate.value AND e.active=1
             LEFT JOIN server_admins a ON a.user_id=g.user_id AND a.grant_id=g.grant_id
             WHERE NOT ({GRANDFATHERED_DASHBOARD})
               AND (g.user_id=?1 OR g.disabled=1 OR a.user_id IS NULL)",
        ))?;
        let rows = stmt
            .query_map(params![user, guilds], |row| Ok(row.get(0)?))?
            .collect::<std::result::Result<_, _>>()?;
        drop(stmt);
        tx.finish_read()?;
        Ok(rows)
    })
    .await
}

pub async fn request_server_enrollment(
    db: &Db,
    user: i64,
    grant_id: String,
    guild: i64,
    guild_name: String,
) -> Result<bool> {
    anyhow::ensure!(
        user > 0 && guild > 0 && (1..=100).contains(&guild_name.chars().count()),
        "invalid server enrollment request"
    );
    db.with_conn(move |conn| {
        let mut tx = conn.transaction_primary_write()?;
        let (limit, used): (i64, i64) = tx
            .query_row(
                "SELECT a.server_limit, (SELECT count(*) FROM server_admin_guilds g
                  WHERE g.user_id=a.user_id AND g.grant_id=a.grant_id AND g.disabled=0)
                 FROM server_admins a WHERE a.user_id=?1 AND a.grant_id=?2",
                params![user, grant_id.as_str()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?
            .ok_or(ServerAdminError::GrantRequired)?;
        let current = tx
            .query_row(
                "SELECT g.user_id, g.grant_id, g.disabled, COALESCE(g.enrollment_id,g.approved_enrollment_id),
                        EXISTS(SELECT 1 FROM server_admins a
                               WHERE a.user_id=g.user_id AND a.grant_id=g.grant_id)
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
        tx.ensure_mutation_receipt()?;
        tx.execute_rows(
            "INSERT INTO server_admin_guilds (guild_id,user_id,grant_id,request_id,guild_name)
             VALUES (?1,?2,?3,?4,?5) ON CONFLICT(guild_id) DO UPDATE SET
             user_id=excluded.user_id, grant_id=excluded.grant_id, request_id=excluded.request_id,
             guild_name=excluded.guild_name, approved_at_ns=NULL, approved_enrollment_id=NULL,
             enrollment_id=NULL, disabled=0",
            params![guild, user, grant_id, new_revision(), guild_name],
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
    anyhow::ensure!(guild > 0 && approved_at_ns > 0, "invalid approval");
    db.with_conn(move |conn| {
        let mut tx = conn.transaction_primary_write()?;
        let approved: bool = tx
            .query_row(
                "SELECT g.approved_at_ns IS NOT NULL FROM server_admin_guilds g
                 JOIN server_admins a ON a.user_id=g.user_id AND a.grant_id=g.grant_id
                 WHERE g.guild_id=?1 AND g.request_id=?2 AND g.disabled=0",
                params![guild, request_id.as_str()],
                |row| Ok(row.get(0)?),
            )
            .optional()?
            .ok_or(ServerAdminError::Changed)?;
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

// Only this exact membership was enrolled when the instance upgraded.
const GRANDFATHERED_DASHBOARD: &str = "EXISTS(SELECT 1 FROM dashboard_discord_enrollments d
            WHERE d.guild_id=e.guild_id AND d.enrollment_id=e.id)";

// A grant has no standing beyond the approved, currently bound membership.
const LIVE_DELEGATE: &str = "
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

pub struct DashboardProfileAccess {
    pub can_enroll_server: bool,
    pub is_system_admin: bool,
    pub blocked_guilds: std::collections::HashSet<i64>,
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
        let (can_enroll_server, is_system_admin, blocked): (bool, bool, String) = tx.query_row(
            &format!(
                "WITH has_grant AS (SELECT EXISTS(SELECT 1 FROM server_admins WHERE user_id=?1) AS granted)
                 SELECT granted, {system_admin},
                        (SELECT json_group_array(candidate.value) FROM json_each(?2) candidate
                         LEFT JOIN guild_enrollments e ON e.guild_id=candidate.value AND e.active=1
                         WHERE (e.guild_id IS NOT NULL AND NOT ({GRANDFATHERED_DASHBOARD})
                                AND ({LIVE_DELEGATE}) IS NOT ?1)
                            OR (granted=1 AND e.guild_id IS NULL))
                 FROM has_grant"
            ),
            params![user, guilds],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        tx.finish_read()?;
        Ok(DashboardProfileAccess {
            can_enroll_server,
            is_system_admin,
            blocked_guilds: serde_json::from_str(&blocked)?,
        })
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
