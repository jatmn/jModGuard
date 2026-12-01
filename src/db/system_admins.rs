//! Owner-issued grants for approving server administrators and enrollments.
use super::server_admins::{GRANDFATHERED_DASHBOARD, LIVE_DELEGATE};
use super::*;

#[derive(Debug, Serialize)]
pub struct SystemAdminGrant {
    #[serde(serialize_with = "crate::ids::ser_i64_str")]
    pub user_id: i64,
    pub grant_id: String,
}

pub async fn has_system_admin_grant(db: &Db, user_id: i64) -> Result<bool> {
    db.with_conn(move |conn| {
        let tx = conn.transaction_primary_snapshot()?;
        let granted = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM system_admins WHERE user_id=?1)",
            params![user_id],
            |row| Ok(row.get(0)?),
        )?;
        tx.finish_read()?;
        Ok(granted)
    })
    .await
}

/// Authorize instance-wide command data in a currently approved server. A bot
/// membership observation alone does not establish approval.
pub async fn system_admin_command_enrollment(
    db: &Db,
    guild: i64,
    actor: i64,
    is_owner: bool,
) -> Result<Option<GuildEnrollment>> {
    db.with_conn(move |conn| {
        let tx = conn.transaction_primary_snapshot()?;
        let enrollment = tx
            .query_row(
                &format!(
                    "SELECT e.id,e.joined_at_ns FROM guild_enrollments e
                 WHERE e.guild_id=?1 AND e.active=1
                   AND (?3 OR EXISTS(SELECT 1 FROM system_admins WHERE user_id=?2))
                   AND ({GRANDFATHERED_DASHBOARD} OR ({LIVE_DELEGATE}) IS NOT NULL)"
                ),
                params![guild, actor, i64::from(is_owner)],
                |row| {
                    Ok(GuildEnrollment {
                        guild_id: guild,
                        id: row.get(0)?,
                        joined_at_ns: row.get(1)?,
                    })
                },
            )
            .optional()?;
        tx.finish_read()?;
        Ok(enrollment)
    })
    .await
}

pub async fn list_system_admins(db: &Db) -> Result<Vec<SystemAdminGrant>> {
    db.with_conn(|conn| {
        let tx = conn.transaction_primary_snapshot()?;
        let mut stmt =
            tx.prepare("SELECT user_id, grant_id FROM system_admins ORDER BY user_id")?;
        let grants = stmt
            .query_map((), |row| {
                Ok(SystemAdminGrant {
                    user_id: row.get(0)?,
                    grant_id: row.get(1)?,
                })
            })?
            .collect::<std::result::Result<_, _>>()?;
        drop(stmt);
        tx.finish_read()?;
        Ok(grants)
    })
    .await
}

pub(super) async fn grant_system_admin(db: &Db, user_id: i64) -> Result<bool> {
    anyhow::ensure!(user_id > 0, "invalid user ID");
    db.with_conn(move |conn| {
        let mut tx = conn.transaction_primary_write()?;
        let exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM system_admins WHERE user_id=?1)",
            params![user_id],
            |row| Ok(row.get(0)?),
        )?;
        if exists {
            tx.finish_read()?;
            return Ok(false);
        }
        tx.ensure_mutation_receipt()?;
        let grant_id = format!("{:032x}", rand::random::<u128>());
        tx.execute_rows(
            "INSERT INTO system_admins (user_id, grant_id) VALUES (?1, ?2)",
            params![user_id, grant_id],
            1,
        )?;
        tx.commit()?;
        Ok(true)
    })
    .await
}

pub(super) async fn revoke_system_admin(db: &Db, user_id: i64, grant_id: String) -> Result<bool> {
    anyhow::ensure!(user_id > 0, "invalid user ID");
    db.with_conn(move |conn| {
        let mut tx = conn.transaction_primary_write()?;
        let matches: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM system_admins WHERE user_id=?1 AND grant_id=?2)",
            params![user_id, grant_id.as_str()],
            |row| Ok(row.get(0)?),
        )?;
        if !matches {
            tx.finish_read()?;
            return Ok(false);
        }
        tx.ensure_mutation_receipt()?;
        tx.execute_rows(
            "DELETE FROM system_admins WHERE user_id=?1 AND grant_id=?2",
            params![user_id, grant_id],
            1,
        )?;
        tx.commit()?;
        Ok(true)
    })
    .await
}
