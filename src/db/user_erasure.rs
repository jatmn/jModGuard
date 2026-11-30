//! Core-database side of a per-user deletion request: the moderation mirrors
//! (warnings, ban list and audit log) for one guild, and the bot's work markers.
use super::guild_data::ErasureCounts;
use super::guild_stores::refuse_fenced_write;
use super::write_budget::BoundedWrites;
use super::*;

const MARKER_PREFIX: &str = "user_erasure:";
const MARKER_LIMIT: i64 = 1000;

/// Core rows that would change for `subject` in this guild.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct CoreErasurePreview {
    pub warnings: u64,
    pub bans: u64,
    pub audit_log_entries: u64,
    /// Active bans keep the Discord ID so an unban, including a scheduled
    /// one already being dispatched, still works.
    pub active_bans: u64,
}

/// Audit log rows about other members handled per transaction.
pub const EVENT_REDACTION_BATCH: i64 = 200;

/// Replace the subject's ID in stored audit data: JSON strings by digit
/// boundary, and a JSON number equal to the ID. Other fields are unchanged.
fn redact_event_data(data: &str, subject: i64) -> Option<String> {
    fn walk(value: &mut serde_json::Value, subject: i64) -> bool {
        match value {
            serde_json::Value::String(text) => {
                match super::guild_data::redact_mentions(text, subject) {
                    Some(redacted) => {
                        *text = redacted;
                        true
                    }
                    None => false,
                }
            }
            serde_json::Value::Number(number) if number.as_i64() == Some(subject) => {
                *value = serde_json::Value::String("[removed]".into());
                true
            }
            // Visit every field; a short-circuiting `any` would skip some.
            serde_json::Value::Array(items) => {
                let mut changed = false;
                for item in items {
                    changed |= walk(item, subject);
                }
                changed
            }
            serde_json::Value::Object(fields) => {
                let mut changed = false;
                for item in fields.values_mut() {
                    changed |= walk(item, subject);
                }
                changed
            }
            _ => false,
        }
    }
    match serde_json::from_str::<serde_json::Value>(data) {
        Ok(mut value) => walk(&mut value, subject).then(|| value.to_string()),
        Err(_) => super::guild_data::redact_mentions(data, subject),
    }
}

/// An audit row ID, its actor and its redacted data.
type EventRedaction = (i64, i64, String);

/// Audit log rows about other members, after `after`, whose stored data names
/// the subject, with their redacted data. Returns the page and the cursor of
/// its last scanned row. A longer ID that merely contains the digits does not match.
fn event_mentions(
    conn: &impl SqlExecutor,
    guild: i64,
    subject: i64,
    after: i64,
    limit: i64,
) -> Result<(Vec<EventRedaction>, Option<i64>)> {
    let mut stmt = conn.prepare(
        "SELECT id,actor_id,data FROM events WHERE guild_id=?1 AND user_id IS NOT ?2 AND id>?4
           AND instr(COALESCE(data,''),?3)>0 ORDER BY id LIMIT ?5",
    )?;
    let rows = stmt.query_map(
        params![guild, subject, subject.to_string(), after, limit],
        |r| {
            Ok((
                r.get::<i64>(0)?,
                r.get::<Option<i64>>(1)?,
                r.get::<Option<String>>(2)?,
            ))
        },
    )?;
    let mut matches = Vec::new();
    let mut scanned = 0;
    let mut last = None;
    for row in rows {
        let (id, actor, data) = row?;
        scanned += 1;
        last = Some(id);
        if let Some(redacted) = data
            .as_deref()
            .and_then(|data| redact_event_data(data, subject))
        {
            matches.push((id, actor.unwrap_or(0), redacted));
        }
    }
    Ok((matches, last.filter(|_| scanned == limit)))
}

/// Reasons on other members' warnings and bans that mention the subject, with
/// their redacted text. Matching is by Discord ID, as for case text.
type ReasonEdit = (&'static str, i64, Option<String>, Option<String>);

fn reason_mentions(conn: &impl SqlExecutor, guild: i64, subject: i64) -> Result<Vec<ReasonEdit>> {
    let mut edits = Vec::new();
    for (table, sql) in [
        (
            "warns",
            "SELECT id,reason,NULL FROM warns WHERE guild_id=?1 AND user_id!=?2 AND instr(COALESCE(reason,''),?3)>0",
        ),
        (
            "bans",
            "SELECT id,reason,list_edited_reason FROM bans WHERE guild_id=?1 AND user_id!=?2
               AND (instr(COALESCE(reason,''),?3)>0 OR instr(COALESCE(list_edited_reason,''),?3)>0)",
        ),
    ] {
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt.query_map(params![guild, subject, subject.to_string()], |r| {
            Ok((r.get::<i64>(0)?, r.get::<Option<String>>(1)?, r.get::<Option<String>>(2)?))
        })?;
        for row in rows {
            let (id, reason, edited) = row?;
            let redact = |text: &Option<String>| {
                text.as_deref()
                    .and_then(|text| super::guild_data::redact_mentions(text, subject))
            };
            let (new_reason, new_edited) = (redact(&reason), redact(&edited));
            if new_reason.is_some() || new_edited.is_some() {
                edits.push((
                    table,
                    id,
                    new_reason.or(reason),
                    new_edited.or(edited),
                ));
            }
        }
    }
    Ok(edits)
}

fn core_counts(conn: &impl SqlExecutor, guild: i64, subject: i64) -> Result<CoreErasurePreview> {
    let count = |sql: &str| -> Result<u64> {
        let value: i64 = conn.query_row(sql, params![guild, subject], |r| Ok(r.get(0)?))?;
        Ok(value.max(0) as u64)
    };
    let mentions = reason_mentions(conn, guild, subject)?;
    let mentioned = |table: &str| mentions.iter().filter(|edit| edit.0 == table).count() as u64;
    Ok(CoreErasurePreview {
        warnings: count(
            "SELECT COUNT(*) FROM warns WHERE guild_id=?1 AND (user_id=?2 OR moderator_id=?2)",
        )? + mentioned("warns"),
        bans: count(
            "SELECT COUNT(*) FROM bans WHERE guild_id=?1 AND (user_id=?2 OR moderator_id=?2 OR list_reason_edited_by=?2)",
        )? + mentioned("bans"),
        audit_log_entries: count(
            "SELECT COUNT(*) FROM events WHERE guild_id=?1 AND (user_id=?2 OR actor_id=?2)",
        )? + event_mentions(conn, guild, subject, 0, i64::MAX)?
            .0
            .iter()
            // A row the actor count already includes is one row, not two.
            .filter(|(_, actor, _)| *actor != subject)
            .count() as u64,
        active_bans: count(
            "SELECT COUNT(*) FROM bans WHERE guild_id=?1 AND user_id=?2 AND active=1",
        )?,
    })
}

/// What the core erasure would change. Reads only; the caller has authorized the guild.
pub async fn user_erasure_core_preview(
    db: &Db,
    enrollment: GuildEnrollment,
    subject: i64,
) -> Result<CoreErasurePreview> {
    anyhow::ensure!(subject > 0, "invalid deletion subject");
    db.with_conn(move |conn| {
        let tx = conn.transaction_primary_snapshot()?;
        super::enrollments::verify_enrollment_conn(&tx, &enrollment)?;
        let preview = core_counts(&tx, enrollment.guild_id, subject)?;
        tx.finish_read()?;
        Ok(preview)
    })
    .await
}

/// Remove `subject` from this guild's warnings, ban list and audit log, and
/// replace mentions of their ID in other members' reasons. An active ban keeps
/// the Discord ID (without names or reason) so an unban still works, including a
/// scheduled unban already being dispatched; every call reports those bans.
/// Discord itself is not changed.
pub async fn erase_user_core_records(
    db: &Db,
    enrollment: GuildEnrollment,
    subject: i64,
) -> Result<ErasureCounts> {
    anyhow::ensure!(subject > 0, "invalid deletion subject");
    db.with_conn(move |conn| {
        let mut tx = conn.transaction_primary_write()?;
        refuse_fenced_write(&tx, enrollment.guild_id)?;
        super::enrollments::verify_enrollment_conn(&tx, &enrollment)?;
        let guild = enrollment.guild_id;
        let before = core_counts(&tx, guild, subject)?;
        let named: i64 = tx.query_row(
            "SELECT COUNT(*) FROM bans WHERE guild_id=?1 AND user_id=?2 AND active=1
             AND (user_name IS NOT NULL OR user_display_name IS NOT NULL OR reason IS NOT NULL OR list_edited_reason IS NOT NULL)",
            params![guild, subject],
            |r| Ok(r.get(0)?),
        )?;
        let retained = ErasureCounts {
            retained_active_bans: before.active_bans,
            ..ErasureCounts::default()
        };
        let changed = before.warnings + before.bans + before.audit_log_entries;
        if changed == 0 || (changed == before.active_bans && named == 0) {
            tx.finish_read()?;
            return Ok(retained);
        }
        let mentions = reason_mentions(&tx, guild, subject)?;
        tx.ensure_mutation_receipt()?;
        let delete = |table: &str, predicate: &str| -> Result<usize> {
            let rows: i64 = tx.query_row(
                &format!("SELECT COUNT(*) FROM {table} WHERE {predicate}"),
                params![guild, subject],
                |r| Ok(r.get(0)?),
            )?;
            if rows == 0 {
                return Ok(0);
            }
            tx.execute_rows(
                &format!("DELETE FROM {table} WHERE {predicate}"),
                params![guild, subject],
                u64::try_from(rows)?,
            )
        };
        let mut records = delete("warns", "guild_id=?1 AND user_id=?2")?;
        records += delete("bans", "guild_id=?1 AND user_id=?2 AND active=0")?;
        records += delete("events", "guild_id=?1 AND user_id=?2")?;
        records += tx.execute_matching(
            "UPDATE warns SET moderator_id=0 WHERE guild_id=?1 AND moderator_id=?2",
            params![guild, subject],
        )?;
        records += tx.execute_matching(
            "UPDATE bans SET user_name=NULL,user_display_name=NULL,reason=NULL,list_edited_reason=NULL
             WHERE guild_id=?1 AND user_id=?2 AND active=1
               AND (user_name IS NOT NULL OR user_display_name IS NOT NULL OR reason IS NOT NULL OR list_edited_reason IS NOT NULL)",
            params![guild, subject],
        )?;
        records += tx.execute_matching(
            "UPDATE bans SET moderator_id=NULL,moderator_name=NULL WHERE guild_id=?1 AND moderator_id=?2",
            params![guild, subject],
        )?;
        records += tx.execute_matching(
            "UPDATE bans SET list_reason_edited_by=NULL WHERE guild_id=?1 AND list_reason_edited_by=?2",
            params![guild, subject],
        )?;
        records += tx.execute_matching(
            "UPDATE events SET actor_id=NULL WHERE guild_id=?1 AND actor_id=?2",
            params![guild, subject],
        )?;
        for (table, id, reason, edited) in mentions {
            records += match table {
                "warns" => tx.execute_rows(
                    "UPDATE warns SET reason=?3 WHERE guild_id=?1 AND id=?2",
                    params![guild, id, reason],
                    1,
                )?,
                _ => tx.execute_rows(
                    "UPDATE bans SET reason=?3,list_edited_reason=?4 WHERE guild_id=?1 AND id=?2",
                    params![guild, id, reason, edited],
                    1,
                )?,
            };
        }
        tx.commit()?;
        Ok(ErasureCounts {
            core_records: records as u64,
            ..retained
        })
    })
    .await
}

/// Replace the subject's ID in one page of other members' audit log rows after
/// `after`, keeping each row so their history stays consistent. Run before
/// [`erase_user_core_records`], which clears the subject as actor and counts
/// those rows. Returns the number counted and the cursor for the next page.
pub async fn redact_user_core_events(
    db: &Db,
    enrollment: GuildEnrollment,
    subject: i64,
    after: i64,
) -> Result<(u64, Option<i64>)> {
    anyhow::ensure!(subject > 0, "invalid deletion subject");
    db.with_conn(move |conn| {
        let mut tx = conn.transaction_primary_write()?;
        refuse_fenced_write(&tx, enrollment.guild_id)?;
        super::enrollments::verify_enrollment_conn(&tx, &enrollment)?;
        let guild = enrollment.guild_id;
        let (rows, next) = event_mentions(&tx, guild, subject, after, EVENT_REDACTION_BATCH)?;
        if rows.is_empty() {
            tx.finish_read()?;
            return Ok((0, next));
        }
        tx.ensure_mutation_receipt()?;
        let mut changed = 0;
        for (id, actor, data) in rows {
            let updated = tx.execute_rows(
                "UPDATE events SET data=?3 WHERE guild_id=?1 AND id=?2",
                params![guild, id, data],
                1,
            )? as u64;
            // A row where they were also the actor is counted once, when the
            // actor is cleared; this runs before that step.
            if actor != subject {
                changed += updated;
            }
        }
        tx.commit()?;
        Ok((changed, next))
    })
    .await
}

/// Record that this guild has confirmed deletion work. The bot clears the marker
/// only after it finds no queued request, so a later confirmation is never lost.
pub async fn mark_user_erasure_pending(db: &Db, guild: i64) -> Result<()> {
    anyhow::ensure!(guild > 0, "invalid guild id");
    db.with_conn(move |conn| {
        let mut tx = conn.transaction_primary_write()?;
        tx.ensure_mutation_receipt()?;
        tx.execute_rows(
            "INSERT INTO meta(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![format!("{MARKER_PREFIX}{guild}"), format!("{:032x}", rand::random::<u128>())],
            1,
        )?;
        tx.commit()
    })
    .await
}

/// Guilds with possible deletion work, with the marker token observed before the work.
pub async fn pending_user_erasures(db: &Db) -> Result<Vec<(i64, String)>> {
    db.with_conn(move |conn| {
        let tx = conn.transaction_primary_snapshot()?;
        let mut stmt = tx
            .prepare("SELECT key,value FROM meta WHERE key>=?1 AND key<?2 ORDER BY key LIMIT ?3")?;
        let rows = stmt.query_map(params![MARKER_PREFIX, "user_erasure;", MARKER_LIMIT], |r| {
            Ok((r.get::<String>(0)?, r.get::<String>(1)?))
        })?;
        let mut markers = Vec::new();
        for row in rows {
            let (key, token) = row?;
            if let Some(guild) = key
                .strip_prefix(MARKER_PREFIX)
                .and_then(|id| id.parse::<i64>().ok())
                .filter(|id| *id > 0)
            {
                markers.push((guild, token));
            }
        }
        drop(stmt);
        tx.finish_read()?;
        Ok(markers)
    })
    .await
}

/// Remove a marker unless a newer confirmation replaced its token.
pub async fn clear_user_erasure_marker(db: &Db, guild: i64, token: String) -> Result<()> {
    db.with_conn(move |conn| {
        let mut tx = conn.transaction_primary_write()?;
        let key = format!("{MARKER_PREFIX}{guild}");
        let current: Option<String> = tx
            .query_row(
                "SELECT value FROM meta WHERE key=?1",
                params![key.as_str()],
                |r| Ok(r.get(0)?),
            )
            .optional()?;
        if current.as_deref() != Some(token.as_str()) {
            tx.finish_read()?;
            return Ok(());
        }
        tx.prepare_reclaim()?;
        tx.execute_reclaim(
            "DELETE FROM meta WHERE key=?1 AND value=?2",
            params![key.as_str(), token.as_str()],
        )?;
        tx.commit()
    })
    .await
}
