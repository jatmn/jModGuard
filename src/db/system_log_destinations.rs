//! System log destinations are platform configuration, independent of guild settings.

use super::*;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemLogDestination {
    pub guild_id: i64,
    pub channel_id: i64,
    pub enrollment_id: String,
}

#[derive(Debug, Serialize)]
pub struct SystemLogDestinationRow {
    #[serde(serialize_with = "crate::ids::ser_i64_str")]
    pub guild_id: i64,
    pub guild_name: Option<String>,
    pub enrollment: Option<GuildEnrollment>,
    pub channel_id: Option<String>,
    pub approved: bool,
}

pub async fn system_log_destinations(db: &Db) -> Result<Vec<SystemLogDestinationRow>> {
    db.with_conn(move |conn| {
        let tx = conn.transaction_primary_snapshot()?;
        let rows = tx
            .prepare(
                "SELECT ids.guild_id, j.name, e.id, e.joined_at_ns, d.channel_id,
                        COALESCE(d.enrollment_id=e.id, 0)
                 FROM (SELECT guild_id FROM guild_enrollments WHERE active=1
                       UNION SELECT guild_id FROM system_log_destinations) ids
                 LEFT JOIN guild_enrollments e ON e.guild_id=ids.guild_id AND e.active=1
                 LEFT JOIN guild_join_info j ON j.guild_id=ids.guild_id
                 LEFT JOIN system_log_destinations d ON d.guild_id=ids.guild_id
                 ORDER BY (e.id IS NULL), j.name COLLATE NOCASE, ids.guild_id",
            )?
            .query_map((), |row| {
                let guild_id = row.get(0)?;
                let enrollment_id: Option<String> = row.get(2)?;
                Ok(SystemLogDestinationRow {
                    guild_id,
                    guild_name: row.get(1)?,
                    enrollment: if let Some(id) = enrollment_id {
                        Some(GuildEnrollment {
                            guild_id,
                            id,
                            joined_at_ns: row.get(3)?,
                        })
                    } else {
                        None
                    },
                    channel_id: row.get::<Option<i64>>(4)?.map(|id| id.to_string()),
                    approved: row.get(5)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        tx.finish_read()?;
        Ok(rows)
    })
    .await
}

/// Only an approval for the current enrollment of an unfenced guild can deliver.
/// A primary snapshot observes both revocations and move fences before transport.
pub async fn approved_system_log_destination(
    db: &Db,
    guild_id: i64,
) -> Result<Option<SystemLogDestination>> {
    db.with_conn(move |conn| {
        let tx = conn.transaction_primary_snapshot()?;
        let destination = tx
            .query_row(
                "SELECT d.channel_id, e.id FROM system_log_destinations d
                 JOIN guild_enrollments e ON e.guild_id=d.guild_id
                    AND e.active=1 AND e.id=d.enrollment_id
                 WHERE d.guild_id=?1
                    AND NOT EXISTS (SELECT 1 FROM guild_write_fences f WHERE f.guild_id=d.guild_id)",
                params![guild_id],
                |row| {
                    Ok(SystemLogDestination {
                        guild_id,
                        channel_id: row.get(0)?,
                        enrollment_id: row.get(1)?,
                    })
                },
            )
            .optional()?;
        tx.finish_read()?;
        Ok(destination)
    })
    .await
}

pub(super) async fn set_system_log_destination(
    db: &Db,
    enrollment: GuildEnrollment,
    channel_id: Option<i64>,
) -> Result<()> {
    anyhow::ensure!(
        channel_id.is_none_or(|id| id > 0),
        "channel_id must be a positive Discord snowflake"
    );
    db.with_conn(move |conn| {
        let mut tx = conn.transaction_primary_write()?;
        super::enrollments::verify_enrollment_conn(&tx, &enrollment)?;
        super::guild_stores::refuse_fenced_write(&tx, enrollment.guild_id)?;
        tx.ensure_mutation_receipt()?;
        if let Some(channel_id) = channel_id {
            tx.execute_rows(
                "INSERT INTO system_log_destinations(guild_id,channel_id,enrollment_id)
                 VALUES (?1,?2,?3)
                 ON CONFLICT(guild_id) DO UPDATE SET
                     channel_id=excluded.channel_id,enrollment_id=excluded.enrollment_id",
                params![enrollment.guild_id, channel_id, enrollment.id.as_str()],
                1,
            )?;
        } else {
            tx.execute_reclaim(
                "DELETE FROM system_log_destinations WHERE guild_id=?1",
                params![enrollment.guild_id],
            )?;
        }
        tx.commit()?;
        Ok(())
    })
    .await
}
