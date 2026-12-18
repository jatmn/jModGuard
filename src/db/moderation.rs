const GUILD_STATS_SQL: &str = "SELECT
               (SELECT COUNT(*) FROM events WHERE guild_id = ?1 AND (
                   event_type IN ('mod_action','timeout_add','timeout_remove',
                                  'member_ban','member_unban','member_kick')
                   OR CASE WHEN json_valid(data) THEN
                     (event_type = 'automod'
                      AND json_extract(data, '$.action') IN ('warn','timeout','kick','ban')
                      AND COALESCE(json_extract(data, '$.dry_run'), 0) = 0)
                     OR (event_type = 'plan_executed' AND json_type(data, '$.moderation') = 'true')
                   ELSE 0 END
                 )),
               (SELECT COUNT(*) FROM warns WHERE guild_id = ?1),
               (SELECT COUNT(*) FROM bans WHERE guild_id = ?1)";
const BAN_PAGE_SQL: &str = "SELECT id, guild_id, user_id, moderator_id, reason, created_at, active, user_name, user_display_name, moderator_name
             FROM bans WHERE guild_id = ?1 ORDER BY id DESC LIMIT ?2";
use super::*;
use ring::digest::{SHA256, SHA256_OUTPUT_LEN, digest};

mod ban_list;
pub use ban_list::*;
mod event_list;
pub use event_list::*;

fn text_key_digest(key: &str) -> [u8; SHA256_OUTPUT_LEN] {
    let mut bytes = [0; SHA256_OUTPUT_LEN];
    bytes.copy_from_slice(digest(&SHA256, key.as_bytes()).as_ref());
    bytes
}

// ---------------------------------------------------------------------------
// events (audit log)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct EventRow {
    pub id: i64,
    #[serde(
        serialize_with = "crate::ids::ser_i64_str",
        deserialize_with = "crate::ids::de_i64"
    )]
    pub guild_id: i64,
    pub event_type: String,
    #[serde(
        default,
        serialize_with = "crate::ids::ser_opt_i64_str",
        deserialize_with = "crate::ids::de_opt_i64"
    )]
    pub user_id: Option<i64>,
    #[serde(
        default,
        serialize_with = "crate::ids::ser_opt_i64_str",
        deserialize_with = "crate::ids::de_opt_i64"
    )]
    pub actor_id: Option<i64>,
    pub data: Option<String>,
    pub created_at: String,
}

pub async fn insert_event(
    db: &Db,
    guild_id: i64,
    event_type: &str,
    user_id: Option<i64>,
    actor_id: Option<i64>,
    data: &serde_json::Value,
) -> Result<i64> {
    let (now, event_type) = (now_str(), event_type.to_owned());
    // Persist WebUI-safe JSON: snowflakes above JS MAX_SAFE_INTEGER as strings.
    let data = if data.is_null() {
        None
    } else {
        Some(crate::ids::stringify_js_unsafe_integers(data).to_string())
    };
    db.with_conn(move |conn| {
        let tx = conn.transaction_immediate()?;
        let id = insert_event_conn(&tx, guild_id, &event_type, user_id, actor_id, data, now)?;
        tx.commit()?;
        Ok(id)
    })
    .await
}

pub(super) fn insert_event_conn(
    conn: &impl SqlExecutor,
    guild_id: i64,
    event_type: &str,
    user_id: Option<i64>,
    actor_id: Option<i64>,
    data: Option<String>,
    created_at: String,
) -> Result<i64> {
    conn.query_row_write(
        "INSERT INTO events (guild_id, event_type, user_id, actor_id, data, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         RETURNING id",
        params![guild_id, event_type, user_id, actor_id, data, created_at],
        |row| Ok(row.get::<i64>(0)?),
    )
}

pub async fn query_events(
    db: &Db,
    guild_id: i64,
    event_type: Option<&str>,
    user_id: Option<i64>,
    limit: i64,
) -> Result<Vec<EventRow>> {
    let event_type = event_type.map(str::to_owned);
    db.with_conn(move |conn| {
        query_events_conn(conn, guild_id, event_type.as_deref(), user_id, limit)
    })
    .await
}

fn event_query(
    guild_id: i64,
    event_type: Option<&str>,
    user_id: Option<i64>,
    limit: i64,
) -> (String, Vec<Value>) {
    let mut sql = format!("SELECT {EVENT_COLUMNS}");
    let mut args = event_filters(&mut sql, guild_id, event_type, user_id);
    sql.push_str(" ORDER BY id DESC LIMIT ?");
    args.push(limit.clamp(1, 200).into());
    (sql, args)
}

const EVENT_COLUMNS: &str = "id, guild_id, event_type, user_id, actor_id, data, created_at";

fn event_filters(
    sql: &mut String,
    guild_id: i64,
    event_type: Option<&str>,
    user_id: Option<i64>,
) -> Vec<Value> {
    sql.push_str(" FROM events");
    // Keep sparse/absent-user lookups selective instead of walking the guild's
    // ordered history and applying user_id as a residual filter.
    if user_id.is_some() {
        sql.push_str(" INDEXED BY idx_events_user");
    }
    sql.push_str(" WHERE guild_id = ?1");
    let mut args: Vec<Value> = vec![guild_id.into()];
    if let Some(et) = event_type {
        sql.push_str(" AND event_type = ?");
        args.push(et.to_string().into());
    }
    if let Some(uid) = user_id {
        sql.push_str(" AND user_id = ?");
        args.push(uid.into());
    }
    args
}

fn query_events_conn(
    conn: &impl SqlExecutor,
    guild_id: i64,
    event_type: Option<&str>,
    user_id: Option<i64>,
    limit: i64,
) -> Result<Vec<EventRow>> {
    let (sql, args) = event_query(guild_id, event_type, user_id, limit);

    conn.prepare(&sql)?
        .query_map(params_from_iter(args), decode_event_row)?
        .collect()
}

fn decode_event_row(r: &Row) -> Result<EventRow> {
    let data: Option<String> = r.get(5)?;
    Ok(EventRow {
        id: r.get(0)?,
        guild_id: r.get(1)?,
        event_type: r.get(2)?,
        user_id: r.get(3)?,
        actor_id: r.get(4)?,
        // Heal legacy rows that stored snowflakes as JSON numbers.
        data: data.map(|raw| crate::ids::wire_safe_event_data_json(&raw)),
        created_at: r.get(6)?,
    })
}

// ---------------------------------------------------------------------------
// warns / bans
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct WarnRow {
    pub id: i64,
    #[serde(
        serialize_with = "crate::ids::ser_i64_str",
        deserialize_with = "crate::ids::de_i64"
    )]
    pub guild_id: i64,
    #[serde(
        serialize_with = "crate::ids::ser_i64_str",
        deserialize_with = "crate::ids::de_i64"
    )]
    pub user_id: i64,
    #[serde(
        serialize_with = "crate::ids::ser_i64_str",
        deserialize_with = "crate::ids::de_i64"
    )]
    pub moderator_id: i64,
    pub reason: Option<String>,
    pub created_at: String,
}

pub async fn add_warn(
    db: &Db,
    guild_id: i64,
    user_id: i64,
    moderator_id: i64,
    reason: &str,
) -> Result<i64> {
    let (now, reason) = (now_str(), reason.to_string());
    db.with_conn(move |conn| {
        let tx = conn.transaction_immediate()?;
        let id = tx.query_row_write(
            "INSERT INTO warns (guild_id, user_id, moderator_id, reason, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             RETURNING id",
            params![guild_id, user_id, moderator_id, reason, now],
            |row| Ok(row.get::<i64>(0)?),
        )?;
        tx.commit()?;
        Ok(id)
    })
    .await
}

pub async fn count_warns(db: &Db, guild_id: i64, user_id: i64) -> Result<usize> {
    db.with_conn(move |conn| {
        conn.query_row(
            "SELECT COUNT(*) FROM warns WHERE guild_id = ?1 AND user_id = ?2",
            params![guild_id, user_id],
            |row| Ok(row.get::<i64>(0)? as usize),
        )
    })
    .await
}

pub async fn list_warns(db: &Db, guild_id: i64, user_id: i64) -> Result<Vec<WarnRow>> {
    db.with_conn(move |conn| {
        let mut stmt = conn.prepare(
            "SELECT id, guild_id, user_id, moderator_id, reason, created_at
             FROM warns WHERE guild_id = ?1 AND user_id = ?2 ORDER BY id DESC",
        )?;
        let rows = stmt.query_map(params![guild_id, user_id], |r| {
            Ok(WarnRow {
                id: r.get(0)?,
                guild_id: r.get(1)?,
                user_id: r.get(2)?,
                moderator_id: r.get(3)?,
                reason: r.get(4)?,
                created_at: r.get(5)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    })
    .await
}

pub async fn clear_warns(db: &Db, guild_id: i64, user_id: i64) -> Result<usize> {
    db.with_conn(move |conn| {
        conn.execute_reclaim(
            "DELETE FROM warns WHERE guild_id = ?1 AND user_id = ?2",
            params![guild_id, user_id],
        )
    })
    .await
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct BanRow {
    pub id: i64,
    #[serde(
        serialize_with = "crate::ids::ser_i64_str",
        deserialize_with = "crate::ids::de_i64"
    )]
    pub guild_id: i64,
    #[serde(
        serialize_with = "crate::ids::ser_i64_str",
        deserialize_with = "crate::ids::de_i64"
    )]
    pub user_id: i64,
    pub user_name: Option<String>,
    pub user_display_name: Option<String>,
    #[serde(
        default,
        serialize_with = "crate::ids::ser_opt_i64_str",
        deserialize_with = "crate::ids::de_opt_i64"
    )]
    pub moderator_id: Option<i64>,
    pub moderator_name: Option<String>,
    /// The reason recorded with the ban (from Discord or the action). Edits
    /// never change it.
    pub reason: Option<String>,
    pub created_at: String,
    pub active: bool,
    /// The latest jModGuard reason edit, if any. Discord's ban is unchanged.
    #[serde(default)]
    pub edited_reason: Option<String>,
    #[serde(
        default,
        serialize_with = "crate::ids::ser_opt_i64_str",
        deserialize_with = "crate::ids::de_opt_i64"
    )]
    pub reason_edited_by: Option<i64>,
    #[serde(default)]
    pub reason_edited_at: Option<String>,
}

/// Audit event for one jModGuard reason edit on a ban row. Its data holds the
/// row ID and the previous and new reason; the ban row's own reason is kept.
pub const BAN_REASON_EDIT_EVENT: &str = "ban_reason_edit";
pub const COMMAND_ENABLED_EVENT: &str = "command_enabled";
pub const SERVER_ADMIN_REQUESTED_EVENT: &str = "server_admin_requested";
pub const SERVER_ADMIN_APPROVED_EVENT: &str = "server_admin_approved";
pub const SERVER_ADMIN_DENIED_EVENT: &str = "server_admin_denied";
pub const SERVER_ENROLLMENT_REQUESTED_EVENT: &str = "server_enrollment_requested";
pub const SERVER_ENROLLMENT_APPROVED_EVENT: &str = "server_enrollment_approved";
pub const SERVER_ENROLLMENT_DENIED_EVENT: &str = "server_enrollment_denied";
pub const SERVER_ENROLLMENT_REMOVED_EVENT: &str = "server_enrollment_removed";

/// Audit Log event types written outside `types::EVENT_TYPES` log-channel routes.
pub const AUDIT_EXTRA_EVENT_TYPES: [&str; 9] = [
    BAN_REASON_EDIT_EVENT,
    COMMAND_ENABLED_EVENT,
    SERVER_ADMIN_REQUESTED_EVENT,
    SERVER_ADMIN_APPROVED_EVENT,
    SERVER_ADMIN_DENIED_EVENT,
    SERVER_ENROLLMENT_REQUESTED_EVENT,
    SERVER_ENROLLMENT_APPROVED_EVENT,
    SERVER_ENROLLMENT_DENIED_EVENT,
    SERVER_ENROLLMENT_REMOVED_EVENT,
];

/// Latest reason edit per ban row in one page, from the guild's edit events: one
/// row per edited ban, however many times it was edited.
const BAN_REASON_EDITS_SQL: &str = "SELECT CAST(json_extract(data, '$.ban_id') AS INTEGER),
                    json_extract(data, '$.reason'), actor_id, created_at
             FROM events
             WHERE id IN (
                 SELECT max(id) FROM events
                 WHERE guild_id = ?1 AND event_type = 'ban_reason_edit' AND json_valid(data)
                   AND json_type(data, '$.reason') = 'text'
                   AND CAST(json_extract(data, '$.ban_id') AS INTEGER) BETWEEN ?2 AND ?3
                 GROUP BY CAST(json_extract(data, '$.ban_id') AS INTEGER))";

/// Result of [`edit_enrolled_ban_reason`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct BanReasonEdit {
    /// False when the reason already matched; nothing was written.
    pub changed: bool,
    pub reason: String,
}

/// Validated jModGuard reason text for an edit: trimmed, nonblank, at most 512
/// characters and free of control characters.
pub fn ban_reason_edit_text(reason: &str) -> Result<String> {
    let reason = reason.trim();
    anyhow::ensure!(!reason.is_empty(), "reason cannot be empty");
    anyhow::ensure!(
        crate::bot_actions::valid_audit_reason(reason),
        "reason must be at most 512 characters with no line breaks"
    );
    Ok(reason.to_owned())
}

/// The stored link from a ban row to its case: the operation ID saved on the
/// row (the case's application source), or the Discord audit entry its manual
/// ban event recorded (the case's audit source). No other link is inferred.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum BanCaseLink {
    Operation(String),
    AuditEntry(
        #[serde(
            serialize_with = "crate::ids::ser_i64_str",
            deserialize_with = "crate::ids::de_i64"
        )]
        i64,
    ),
}

/// One reason edit to add to the ban's case history, read from its audit event
/// so a retry carries the same facts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BanReasonHistory {
    pub case: BanCaseLink,
    /// The `ban_reason_edit` event; the stable identity of this history entry.
    pub event_id: i64,
    pub actor_id: Option<i64>,
    pub recorded_at_ms: i64,
    pub previous_reason: Option<String>,
    pub reason: String,
}

/// Durable append ownership kept with the edit, not with its latest-value overlay.
#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct PendingBanReasonHistory {
    pub enrollment: GuildEnrollment,
    pub case: BanCaseLink,
}

/// Replace the jModGuard reason shown for one ban row in the captured
/// membership. Only our record changes: the row keeps its original reason and
/// each edit is one audit event (who, when, previous and new reason), written
/// with its membership and fence checks in one primary transaction.
pub async fn edit_enrolled_ban_reason(
    db: &Db,
    enrollment: GuildEnrollment,
    ban_id: i64,
    actor_id: i64,
    reason: String,
) -> Result<BanReasonEdit> {
    edit_enrolled_ban_reason_with_history(db, enrollment, ban_id, actor_id, reason)
        .await
        .map(|(edit, _)| edit)
}

/// [`edit_enrolled_ban_reason`], also returning the edit to add to the ban's
/// case history when the row has a stored case link. An unchanged reason
/// returns the latest edit that set it, so a retry can still record it.
pub async fn edit_enrolled_ban_reason_with_history(
    db: &Db,
    enrollment: GuildEnrollment,
    ban_id: i64,
    actor_id: i64,
    reason: String,
) -> Result<(BanReasonEdit, Option<BanReasonHistory>)> {
    let reason = ban_reason_edit_text(&reason)?;
    anyhow::ensure!(ban_id > 0 && actor_id > 0, "invalid ban or actor");
    db.with_conn(move |conn| {
        let mut tx = conn.transaction_primary_write()?;
        super::enrollments::verify_enrollment_conn(&tx, &enrollment)?;
        super::guild_stores::refuse_fenced_write(&tx, enrollment.guild_id)?;
        let row: Option<(i64, Option<String>, Option<String>)> = tx
            .query_row(
                "SELECT user_id, reason, operation_id FROM bans WHERE id = ?1 AND guild_id = ?2",
                params![ban_id, enrollment.guild_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let (user_id, original, operation_id) = row.context("ban not found")?;
        let case = ban_case_link_conn(&tx, enrollment.guild_id, user_id, ban_id, operation_id)?;
        let mut edits = ban_reason_edits_conn(&tx, enrollment.guild_id, ban_id, ban_id)?;
        let latest_edit = edits.remove(&ban_id);
        let edited = latest_edit.is_some();
        let previous = match latest_edit {
            Some(edit) => Some(edit.reason),
            None => original,
        };
        if previous.as_deref() == Some(reason.as_str()) {
            let history = match case {
                Some(case) if edited => {
                    latest_ban_reason_history_conn(&tx, enrollment.guild_id, ban_id, case)?
                }
                _ => None,
            };
            tx.finish_read()?;
            return Ok((
                BanReasonEdit {
                    changed: false,
                    reason,
                },
                history,
            ));
        }
        tx.ensure_mutation_receipt()?;
        let data = serde_json::json!({
            "ban_id": ban_id,
            "previous_reason": previous,
            "reason": reason,
            "case_history": case.as_ref().map(|case| PendingBanReasonHistory {
                enrollment: enrollment.clone(), case: case.clone(),
            }),
        })
        .to_string();
        let at = now_str();
        tx.execute_rows(
            "INSERT INTO events (guild_id, event_type, user_id, actor_id, data, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                enrollment.guild_id,
                BAN_REASON_EDIT_EVENT,
                user_id,
                actor_id,
                data,
                at.clone()
            ],
            1,
        )?;
        let event_id = tx.last_insert_rowid();
        tx.execute_rows(
            "UPDATE bans SET list_edited_reason=?1, list_reason_edited_by=?2, list_reason_edited_at=?3
             WHERE guild_id=?4 AND id=?5",
            params![reason.clone(), actor_id, at.clone(), enrollment.guild_id, ban_id],
            1,
        )?;
        tx.commit()?;
        let history = case
            .map(|case| -> Result<BanReasonHistory> {
                Ok(BanReasonHistory {
                    case,
                    event_id,
                    actor_id: Some(actor_id),
                    recorded_at_ms: event_time_ms(&at)?,
                    previous_reason: previous,
                    reason: reason.clone(),
                })
            })
            .transpose()?;
        Ok((
            BanReasonEdit {
                changed: true,
                reason,
            },
            history,
        ))
    })
    .await
}

fn event_time_ms(created_at: &str) -> Result<i64> {
    Ok(chrono::DateTime::parse_from_rfc3339(created_at)?
        .timestamp_millis()
        .max(1))
}

/// The stored case link of one ban row, see [`BanCaseLink`].
fn ban_case_link_conn(
    conn: &impl SqlExecutor,
    guild_id: i64,
    user_id: i64,
    ban_id: i64,
    operation_id: Option<String>,
) -> Result<Option<BanCaseLink>> {
    if let Some(operation_id) = operation_id.filter(|id| !id.is_empty()) {
        return Ok(Some(BanCaseLink::Operation(operation_id)));
    }
    let entry: Option<Option<String>> = conn
        .query_row(
            "SELECT CAST(json_extract(data, '$.audit_entry_id') AS TEXT) FROM events
             WHERE guild_id=?1 AND user_id=?2 AND event_type='member_ban' AND json_valid(data)
               AND CAST(json_extract(data, '$.ban_id') AS INTEGER)=?3
               AND json_extract(data, '$.audit_entry_id') IS NOT NULL
             ORDER BY id DESC LIMIT 1",
            params![guild_id, user_id, ban_id],
            |row| Ok(row.get(0)?),
        )
        .optional()?;
    Ok(parse_gateway_audit_entry_id_text(entry.flatten())?
        .filter(|id| *id > 0)
        .map(BanCaseLink::AuditEntry))
}

/// (event id, actor, created_at, previous reason, reason) of one reason edit.
type BanReasonEditRow = (i64, Option<i64>, String, Option<String>, String);

/// The latest edit of one ban row as a history entry.
fn latest_ban_reason_history_conn(
    conn: &impl SqlExecutor,
    guild_id: i64,
    ban_id: i64,
    case: BanCaseLink,
) -> Result<Option<BanReasonHistory>> {
    let row: Option<BanReasonEditRow> = conn
        .query_row(
            "SELECT id, actor_id, created_at, json_extract(data, '$.previous_reason'),
                    json_extract(data, '$.reason')
             FROM events
             WHERE id = (SELECT max(id) FROM events
                 WHERE guild_id = ?1 AND event_type = 'ban_reason_edit' AND json_valid(data)
                   AND json_type(data, '$.reason') = 'text'
                   AND CAST(json_extract(data, '$.ban_id') AS INTEGER) = ?2)",
            params![guild_id, ban_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?;
    row.map(|(event_id, actor_id, at, previous_reason, reason)| {
        Ok(BanReasonHistory {
            case,
            event_id,
            actor_id,
            recorded_at_ms: event_time_ms(&at)?,
            previous_reason,
            reason,
        })
    })
    .transpose()
}

/// One bounded round-robin page of exact, still-owned linked-history work.
/// Old memberships stay dormant and can never be rebound to a later join.
pub(super) async fn pending_ban_reason_history(
    db: &Db,
    after: i64,
) -> Result<Vec<(PendingBanReasonHistory, BanReasonHistory)>> {
    db.with_conn(move |conn| {
        let tx = conn.transaction_primary_snapshot()?;
        let rows = tx.prepare(
            "SELECT v.id,v.actor_id,v.created_at,v.data FROM events v
             JOIN guild_enrollments e ON e.guild_id=v.guild_id AND e.active=1
               AND e.id=json_extract(v.data,'$.case_history.enrollment.id')
               AND CAST(e.joined_at_ns AS TEXT)=json_extract(v.data,'$.case_history.enrollment.joined_at_ns')
             WHERE v.id>?1 AND v.event_type='ban_reason_edit' AND json_valid(v.data)
               AND json_type(v.data,'$.case_history')='object'
               AND NOT EXISTS(SELECT 1 FROM guild_write_fences f WHERE f.guild_id=v.guild_id)
             ORDER BY v.id LIMIT 32",
        )?.query_map(params![after], |row| Ok((row.get::<i64>(0)?,row.get::<Option<i64>>(1)?,row.get::<String>(2)?,row.get::<String>(3)?)))?
            .collect::<Result<Vec<_>>>()?;
        tx.finish_read()?;
        rows.into_iter().map(|(event_id,actor_id,at,data)| {
            let mut data: serde_json::Value = serde_json::from_str(&data)?;
            let pending: PendingBanReasonHistory = serde_json::from_value(data["case_history"].take())?;
            let history = BanReasonHistory {
                case: pending.case.clone(), event_id, actor_id,
                recorded_at_ms: event_time_ms(&at)?,
                previous_reason: serde_json::from_value(data["previous_reason"].take())?,
                reason: serde_json::from_value(data["reason"].take())?,
            };
            Ok((pending,history))
        }).collect()
    }).await
}

/// Clear only the exact edit's ownership after its idempotent append settles.
pub(super) async fn acknowledge_ban_reason_history(
    db: &Db,
    enrollment: GuildEnrollment,
    event_id: i64,
) -> Result<()> {
    db.with_conn(move |conn| {
        let mut tx = conn.transaction_primary_write()?;
        super::enrollments::verify_enrollment_conn(&tx, &enrollment)?;
        super::guild_stores::refuse_fenced_write(&tx, enrollment.guild_id)?;
        let pending: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM events WHERE id=?1 AND guild_id=?2 AND event_type='ban_reason_edit'
               AND json_extract(data,'$.case_history.enrollment.id')=?3)",
            params![event_id,enrollment.guild_id,enrollment.id.as_str()], |r| Ok(r.get(0)?),
        )?;
        if !pending { tx.finish_read()?; return Ok(()); }
        tx.ensure_mutation_receipt()?;
        tx.execute_rows("UPDATE events SET data=json_remove(data,'$.case_history') WHERE id=?1", params![event_id], 1)?;
        tx.commit()?;
        Ok(())
    }).await
}

/// The latest reason edit of one ban row.
struct LatestBanReasonEdit {
    reason: String,
    actor_id: Option<i64>,
    at: String,
}

/// Latest edit per ban ID within `[first, last]`.
fn ban_reason_edits_conn(
    conn: &impl SqlExecutor,
    guild_id: i64,
    first: i64,
    last: i64,
) -> Result<std::collections::HashMap<i64, LatestBanReasonEdit>> {
    let mut stmt = conn.prepare(BAN_REASON_EDITS_SQL)?;
    let rows = stmt.query_map(params![guild_id, first, last], |r| {
        Ok((
            r.get::<Option<i64>>(0)?,
            r.get::<Option<String>>(1)?,
            r.get::<Option<i64>>(2)?,
            r.get::<String>(3)?,
        ))
    })?;
    let mut latest = std::collections::HashMap::new();
    for row in rows {
        if let (Some(ban_id), Some(reason), actor_id, at) = row? {
            latest.insert(
                ban_id,
                LatestBanReasonEdit {
                    reason,
                    actor_id,
                    at,
                },
            );
        }
    }
    Ok(latest)
}

pub async fn record_ban(
    db: &Db,
    guild_id: i64,
    user_id: i64,
    moderator_id: Option<i64>,
    reason: &str,
) -> Result<()> {
    let (now, reason) = (now_str(), reason.to_string());
    db.with_conn(move |conn| {
        conn.execute_rows(
            "INSERT INTO bans (guild_id, user_id, moderator_id, reason, created_at, active)
             VALUES (?1, ?2, ?3, ?4, ?5, 1)",
            params![guild_id, user_id, moderator_id, reason, now],
            1,
        )?;
        Ok(())
    })
    .await
}

pub async fn mark_unbanned(db: &Db, guild_id: i64, user_id: i64) -> Result<()> {
    // Mirror of Discord ban state. Callers that already succeeded at Discord
    // `remove_ban` should treat errors here as non-fatal (log + continue);
    // `GUILD_BAN_REMOVE` on the bot also calls this to heal drift.
    db.with_conn(move |conn| {
        let tx = conn.transaction_immediate()?;
        tx.execute_matching(
            "UPDATE bans SET active = 0 WHERE guild_id = ?1 AND user_id = ?2 AND active = 1",
            params![guild_id, user_id],
        )?;
        tx.commit()
    })
    .await
}

pub async fn list_bans(db: &Db, guild_id: i64, limit: i64) -> Result<Vec<BanRow>> {
    db.with_conn(move |conn| list_bans_conn(conn, guild_id, limit))
        .await
}

fn list_bans_conn(conn: &impl SqlExecutor, guild_id: i64, limit: i64) -> Result<Vec<BanRow>> {
    let limit = limit.clamp(1, 200);
    let mut stmt = conn.prepare(BAN_PAGE_SQL)?;
    let rows = stmt.query_map(params![guild_id, limit], decode_ban_row)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    if let (Some(first), Some(last)) = (
        out.iter().map(|row| row.id).min(),
        out.iter().map(|row| row.id).max(),
    ) {
        let mut edits = ban_reason_edits_conn(conn, guild_id, first, last)?;
        for row in &mut out {
            if let Some(edit) = edits.remove(&row.id) {
                row.edited_reason = Some(edit.reason);
                row.reason_edited_by = edit.actor_id;
                row.reason_edited_at = Some(edit.at);
            }
        }
    }
    Ok(out)
}

fn decode_ban_row(r: &crate::db_compat::Row) -> Result<BanRow> {
    Ok(BanRow {
        id: r.get(0)?,
        guild_id: r.get(1)?,
        user_id: r.get(2)?,
        moderator_id: r.get(3)?,
        reason: r.get(4)?,
        created_at: r.get(5)?,
        active: r.get::<i64>(6)? != 0,
        user_name: r.get(7)?,
        user_display_name: r.get(8)?,
        moderator_name: r.get(9)?,
        edited_reason: None,
        reason_edited_by: None,
        reason_edited_at: None,
    })
}

// ---------------------------------------------------------------------------
// stats
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Stats {
    pub events: i64,
    pub warns: i64,
    pub bans: i64,
}

/// Per-guild identified moderation aggregates. Legacy unclassified plan summaries
/// remain available through query_events, but cannot truthfully count as moderation.
/// Autocommit existence check used before a ban handoff. No transaction.
pub async fn active_ban_recorded(db: &Db, guild_id: i64, user_id: i64) -> Result<bool> {
    db.with_conn(move |conn| {
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM bans WHERE guild_id=?1 AND user_id=?2 AND active=1)",
            params![guild_id, user_id],
            |row| Ok(row.get::<i64>(0)? != 0),
        )
    })
    .await
}

pub async fn guild_stats(db: &Db, guild_id: i64) -> Result<Stats> {
    db.with_conn(move |conn| guild_stats_conn(conn, guild_id))
        .await
}

fn guild_stats_conn(conn: &impl SqlExecutor, guild_id: i64) -> Result<Stats> {
    conn.query_row(GUILD_STATS_SQL, params![guild_id], |r| {
        Ok(Stats {
            events: r.get(0)?,
            warns: r.get(1)?,
            bans: r.get(2)?,
        })
    })
}

/// Parses an RFC3339 timestamp into a friendly relative duration string.
pub fn time_ago(ts: &Option<String>) -> String {
    let Some(ts) = ts else { return "never".into() };
    let Ok(dt) = DateTime::parse_from_rfc3339(ts) else {
        return ts.clone();
    };
    let diff = Utc::now() - dt.with_timezone(&Utc);
    let secs = diff.num_seconds();
    if secs < 60 {
        format!("{secs}s ago")
    } else if secs < 3600 {
        format!("{}m ago", secs / 60)
    } else if secs < 86400 {
        format!("{}h ago", secs / 3600)
    } else {
        format!("{}d ago", secs / 86400)
    }
}

/// Membership and moderation data share one primary read transaction. Captured
/// identity is not user authorization; HTTP callers must still check permissions.
async fn enrolled_moderation_read<T: Send + 'static>(
    db: &Db,
    enrollment: GuildEnrollment,
    read: impl FnOnce(&crate::db_compat::Transaction, i64) -> Result<T> + Send + 'static,
) -> Result<T> {
    db.with_conn(move |conn| {
        let tx = conn.transaction_primary_snapshot()?;
        super::enrollments::verify_enrollment_conn(&tx, &enrollment)?;
        let result = read(&tx, enrollment.guild_id)?;
        tx.finish_read()?;
        Ok(result)
    })
    .await
}

/// Read audit rows in the captured active membership, retaining filters/order/limits.
pub async fn query_enrolled_events(
    db: &Db,
    enrollment: GuildEnrollment,
    event_type: Option<&str>,
    user_id: Option<i64>,
    limit: i64,
) -> Result<Vec<EventRow>> {
    let event_type = event_type.map(str::to_owned);
    enrolled_moderation_read(db, enrollment, move |tx, guild| {
        query_events_conn(tx, guild, event_type.as_deref(), user_id, limit)
    })
    .await
}

/// Read ban history in the captured active membership.
pub async fn list_enrolled_bans(
    db: &Db,
    enrollment: GuildEnrollment,
    limit: i64,
) -> Result<Vec<BanRow>> {
    enrolled_moderation_read(db, enrollment, move |tx, guild| {
        list_bans_conn(tx, guild, limit)
    })
    .await
}

/// Read all moderation counters in the same captured primary snapshot.
pub async fn enrolled_guild_stats(db: &Db, enrollment: GuildEnrollment) -> Result<Stats> {
    enrolled_moderation_read(db, enrollment, guild_stats_conn).await
}

// Runtime producers retain their admission identity through asynchronous effects.
pub async fn insert_enrolled_event(
    db: &Db,
    enrollment: Option<GuildEnrollment>,
    event_type: &str,
    user_id: Option<i64>,
    actor_id: Option<i64>,
    data: &serde_json::Value,
) -> Result<i64> {
    let (now, event_type) = (now_str(), event_type.to_string());
    // Persist WebUI-safe JSON: snowflakes above JS MAX_SAFE_INTEGER as strings.
    let data = if data.is_null() {
        None
    } else {
        Some(crate::ids::stringify_js_unsafe_integers(data).to_string())
    };
    let enrollment = enrollment.ok_or(EnrollmentChanged)?;
    let guild_id = enrollment.guild_id;
    db.with_conn(move |conn| {
        let mut tx = conn.transaction_primary_write()?;
        super::enrollments::verify_enrollment_conn(&tx, &enrollment)?;
        super::guild_stores::refuse_fenced_write(&tx, enrollment.guild_id)?;
        tx.ensure_mutation_receipt()?;
        let id = tx.query_row_write(
            "INSERT INTO events (guild_id, event_type, user_id, actor_id, data, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             RETURNING id",
            params![guild_id, event_type, user_id, actor_id, data, now],
            |row| Ok(row.get::<i64>(0)?),
        )?;
        tx.commit()?;
        Ok(id)
    })
    .await
}

pub async fn add_enrolled_warn(
    db: &Db,
    enrollment: Option<GuildEnrollment>,
    user_id: i64,
    moderator_id: i64,
    reason: &str,
) -> Result<i64> {
    let (now, reason) = (now_str(), reason.to_string());
    let enrollment = enrollment.ok_or(EnrollmentChanged)?;
    let guild_id = enrollment.guild_id;
    db.with_conn(move |conn| {
        let mut tx = conn.transaction_primary_write()?;
        super::enrollments::verify_enrollment_conn(&tx, &enrollment)?;
        super::guild_stores::refuse_fenced_write(&tx, enrollment.guild_id)?;
        tx.ensure_mutation_receipt()?;
        let id = tx.query_row_write(
            "INSERT INTO warns (guild_id, user_id, moderator_id, reason, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             RETURNING id",
            params![guild_id, user_id, moderator_id, reason, now],
            |row| Ok(row.get::<i64>(0)?),
        )?;
        tx.commit()?;
        Ok(id)
    })
    .await
}

/// How a ban row relates to a previous active mirror.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BanRecord {
    /// Discord already shows this ban. A matching active row is the same dispatch.
    Retry,
    /// Discord showed the user was not banned. Replace a stale active mirror.
    Fresh,
}

/// Reason stored on a gateway ban until an audit entry attributes it.
/// Migration 0018 uses this same text when choosing which duplicate active row to keep.
pub const GATEWAY_BAN_REASON: &str = "Reason unavailable";

/// How a gateway ban delivery relates to the active mirror.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum GatewayBanWrite {
    /// The bot's echo stored the missing active row. No `member_ban` event.
    OwnedByBot { row_id: i64 },
    /// An active row provisionally covers this delivery. Id-less observations
    /// remain available for late audit reconciliation; attribution is unchanged.
    Existing { row_id: i64 },
    /// This delivery inserted the only active row and one `member_ban` event.
    Recorded { row_id: i64 },
}

/// Subject, moderator, and reason metadata for enrolled ban recording.
pub struct EnrolledBanInput<'a> {
    pub user_id: i64,
    pub user_name: Option<&'a str>,
    pub user_display_name: Option<&'a str>,
    pub moderator_id: Option<i64>,
    pub moderator_name: Option<&'a str>,
    pub reason: &'a str,
    pub occurred_at: Option<&'a str>,
}

/// Subject and ownership metadata for gateway ban recording.
pub struct GatewayBanInput<'a> {
    pub user_id: i64,
    pub user_name: Option<&'a str>,
    pub user_display_name: Option<&'a str>,
    pub occurred_at: Option<&'a str>,
    pub owned_by_bot: bool,
    pub operation_id: Option<&'a str>,
    pub member_was_banned: bool,
}

pub(super) struct GatewayBanConnInput<'a> {
    pub(super) guild_id: i64,
    pub(super) user_id: i64,
    pub(super) user_name: Option<String>,
    pub(super) user_display_name: Option<String>,
    pub(super) reason: String,
    pub(super) now: String,
    pub(super) owned_by_bot: bool,
    pub(super) operation_id: Option<String>,
    pub(super) member_was_banned: bool,
    pub(super) gateway_audit_entry_id: Option<i64>,
    pub(super) pending_audit_entries: Vec<i64>,
    pub(super) audit_after_ms: i64,
    pub(super) delivery_id: Option<&'a str>,
}

/// Insert an active ban row for this dispatch.
///
/// [`BanRecord::Retry`] returns `None` and writes nothing when an active row already has
/// the same guild, user, reason, and moderator, even when `occurred_at` is `None`.
/// [`BanRecord::Fresh`] replaces that stale active mirror and inserts a new row.
/// `created_at` stays the timestamp of the insert and is not the dispatch identity. A
/// different reason replaces the stale active row. An ended row does not block the
/// insert. An active row whose `operation_id` is this attempt is the gateway echo of
/// this same ban; the command fills that row instead of inserting another. An older
/// active row with any other id, including none, is ended and kept as history. `Some`
/// means a row was inserted or filled and the caller may publish. `None` means do not
/// publish.
pub async fn record_enrolled_ban_if_absent(
    db: &Db,
    enrollment: Option<GuildEnrollment>,
    ban: EnrolledBanInput<'_>,
    kind: BanRecord,
    operation_id: Option<&str>,
) -> Result<Option<i64>> {
    record_ban_if_absent_binding(db, enrollment, ban, kind, operation_id, None)
        .await
        .map(|recorded| recorded.published)
}

/// What [`record_ban_if_absent_binding`] wrote, and which row a timed ban may bind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandBanRecord {
    /// The row inserted or filled; `Some` means the caller may publish.
    pub published: Option<i64>,
    /// The row a timed ban's deadline may bind to. Decided in the recording
    /// transaction: `Some` only while the user's active row is still the one
    /// captured before the command read Discord.
    pub expiry_ban: Option<i64>,
}

/// Whether the primary row still authorizes the previously captured deadline binding.
#[derive(Clone, Copy)]
enum BanCaptureMatch {
    Unknown,
    Current(Option<i64>),
    Changed,
}

impl BanCaptureMatch {
    fn bind(self, published: Option<i64>) -> CommandBanRecord {
        CommandBanRecord {
            published,
            expiry_ban: match self {
                Self::Current(captured) => published.or(captured),
                Self::Unknown | Self::Changed => None,
            },
        }
    }
}

/// [`record_enrolled_ban_if_absent`] that also decides, in the same
/// transaction, whether the command's deadline may bind to the result.
/// `captured` is the active ban row (`Some(None)`: none) read before the
/// command observed Discord, or `None` when it is unknown. While the active
/// row still matches the capture, the recorded row (or the captured row, when
/// nothing is written) may take the deadline. A lift, replacement or newly
/// recorded ban since the capture leaves `expiry_ban` empty: a check made
/// before this transaction cannot authorize that rebinding.
pub async fn record_ban_if_absent_binding(
    db: &Db,
    enrollment: Option<GuildEnrollment>,
    ban: EnrolledBanInput<'_>,
    kind: BanRecord,
    operation_id: Option<&str>,
    captured: Option<Option<i64>>,
) -> Result<CommandBanRecord> {
    let EnrolledBanInput {
        user_id,
        user_name,
        user_display_name,
        moderator_id,
        moderator_name,
        reason,
        occurred_at,
    } = ban;
    let (now, reason) = (
        occurred_at.map(str::to_owned).unwrap_or_else(now_str),
        reason.to_string(),
    );
    let user_name = user_name.map(str::to_owned);
    let user_display_name = user_display_name.map(str::to_owned);
    let moderator_name = moderator_name.map(str::to_owned);
    let operation_id = operation_id.filter(|id| !id.is_empty()).map(str::to_owned);
    let enrollment = enrollment.ok_or(EnrollmentChanged)?;
    let guild_id = enrollment.guild_id;
    db.with_conn(move |conn| {
        let mut tx = conn.transaction_primary_write()?;
        super::enrollments::verify_enrollment_conn(&tx, &enrollment)?;
        super::guild_stores::refuse_fenced_write(&tx, enrollment.guild_id)?;
        let capture = match captured {
            Some(captured) if active_ban_id(&tx, guild_id, user_id)? == captured => {
                BanCaptureMatch::Current(captured)
            }
            Some(_) => BanCaptureMatch::Changed,
            None => BanCaptureMatch::Unknown,
        };
        let same_dispatch: Option<i64> = tx
            .query_row(
                "SELECT id FROM bans
                 WHERE guild_id=?1 AND user_id=?2 AND active=1
                   AND reason IS ?3 AND moderator_id IS ?4
                 ORDER BY id DESC LIMIT 1",
                params![guild_id, user_id, reason.clone(), moderator_id],
                |row| Ok(row.get(0)?),
            )
            .optional()?;
        if kind == BanRecord::Retry && same_dispatch.is_some() {
            tx.finish_read()?;
            return Ok(capture.bind(None));
        }
        let same_attempt: Option<i64> = match operation_id.as_deref() {
            Some(operation_id) => tx
                .query_row(
                    "SELECT id FROM bans
                     WHERE guild_id=?1 AND user_id=?2 AND active=1
                       AND operation_id = ?3
                     ORDER BY id LIMIT 1",
                    params![guild_id, user_id, operation_id],
                    |row| Ok(row.get(0)?),
                )
                .optional()?,
            None => None,
        };
        tx.ensure_mutation_receipt()?;
        if let Some(row_id) = same_attempt {
            let updated = tx.execute_matching(
                "UPDATE bans SET moderator_id=?1, moderator_name=?2, reason=?3,
                    user_name=COALESCE(?4, user_name),
                    user_display_name=COALESCE(?5, user_display_name),
                    created_at=?6
                 WHERE id=?7 AND guild_id=?8 AND user_id=?9 AND active=1 AND operation_id = ?10",
                params![
                    moderator_id,
                    moderator_name,
                    reason,
                    user_name,
                    user_display_name,
                    now,
                    row_id,
                    guild_id,
                    user_id,
                    operation_id
                ],
            )?;
            anyhow::ensure!(updated == 1, "gateway ban echo was no longer this attempt");
            tx.commit()?;
            return Ok(capture.bind(Some(row_id)));
        }
        tx.execute_matching(
            "UPDATE bans SET active=0 WHERE guild_id=?1 AND user_id=?2 AND active=1",
            params![guild_id, user_id],
        )?;
        tx.execute_rows(
            "INSERT INTO bans (guild_id, user_id, moderator_id, reason, created_at, active, user_name, user_display_name, moderator_name, operation_id)
             VALUES (?1, ?2, ?3, ?4, ?5, 1, ?6, ?7, ?8, ?9)",
            params![guild_id, user_id, moderator_id, reason, now, user_name, user_display_name, moderator_name, operation_id],
            1,
        )?;
        let row_id = tx.last_insert_rowid();
        tx.commit()?;
        Ok(capture.bind(Some(row_id)))
    })
    .await
}

pub async fn record_enrolled_ban(
    db: &Db,
    enrollment: Option<GuildEnrollment>,
    user_id: i64,
    moderator_id: Option<i64>,
    reason: &str,
) -> Result<()> {
    record_enrolled_ban_with_identity(
        db,
        enrollment,
        EnrolledBanInput {
            user_id,
            user_name: None,
            user_display_name: None,
            moderator_id,
            moderator_name: None,
            reason,
            occurred_at: None,
        },
    )
    .await
    .map(|_| ())
}

pub async fn record_enrolled_ban_with_identity(
    db: &Db,
    enrollment: Option<GuildEnrollment>,
    ban: EnrolledBanInput<'_>,
) -> Result<i64> {
    let EnrolledBanInput {
        user_id,
        user_name,
        user_display_name,
        moderator_id,
        moderator_name,
        reason,
        occurred_at,
    } = ban;
    let (now, reason) = (
        occurred_at.map(str::to_owned).unwrap_or_else(now_str),
        reason.to_string(),
    );
    let user_name = user_name.map(str::to_owned);
    let user_display_name = user_display_name.map(str::to_owned);
    let moderator_name = moderator_name.map(str::to_owned);
    let enrollment = enrollment.ok_or(EnrollmentChanged)?;
    let guild_id = enrollment.guild_id;
    db.with_conn(move |conn| {
        let mut tx = conn.transaction_primary_write()?;
        super::enrollments::verify_enrollment_conn(&tx, &enrollment)?;
        super::guild_stores::refuse_fenced_write(&tx, enrollment.guild_id)?;
        tx.ensure_mutation_receipt()?;
        tx.execute_rows(
            "INSERT INTO bans (guild_id, user_id, moderator_id, reason, created_at, active, user_name, user_display_name, moderator_name)
             VALUES (?1, ?2, ?3, ?4, ?5, 1, ?6, ?7, ?8)",
            params![guild_id, user_id, moderator_id, reason, now, user_name, user_display_name, moderator_name], 1,
        )?;
        let row_id = tx.last_insert_rowid();
        tx.commit()?;
        Ok(row_id)
    })
    .await
}

/// Record a gateway ban without creating a second active row.
///
/// A bot echo inserts the one active row when none exists, and does not insert a
/// `member_ban` event. `operation_id` is saved on that row so only the same ban
/// attempt can fill it. A manual delivery inserts one active row and one
/// `member_ban` event in the same transaction, with no operation id. A repeat
/// delivery for the same ban returns the existing row. A stale active mirror from
/// an earlier ban cycle is ended and replaced when `member_was_banned` is false,
/// an intervening unban was observed, the row is already attributed to a prior
/// manual ban, or a bot echo belongs to a different attempt.
pub async fn record_gateway_ban(
    db: &Db,
    enrollment: Option<GuildEnrollment>,
    ban: GatewayBanInput<'_>,
) -> Result<GatewayBanWrite> {
    record_gateway_ban_with_audit(db, enrollment, ban, None).await
}

/// Known identities are supplied by callers that already own the action match.
/// Pending audit deliveries may distinguish a newer ban, but are attached only
/// by reconciliation against persisted observations.
pub enum GatewayBanAuditEntries {
    Known(Option<i64>),
    Pending(Vec<i64>),
    /// The bot sampled this fence while this callback was registered in flight.
    Observed {
        pending: Vec<i64>,
        audit_after_ms: i64,
    },
}

impl From<Option<i64>> for GatewayBanAuditEntries {
    fn from(entry: Option<i64>) -> Self {
        Self::Known(entry)
    }
}

/// Like [`record_gateway_ban`], but accepts the Discord audit-log entry id for this delivery when known.
pub async fn record_gateway_ban_with_audit(
    db: &Db,
    enrollment: Option<GuildEnrollment>,
    ban: GatewayBanInput<'_>,
    audit_entries: impl Into<GatewayBanAuditEntries>,
) -> Result<GatewayBanWrite> {
    let GatewayBanInput {
        user_id,
        user_name,
        user_display_name,
        occurred_at,
        owned_by_bot,
        operation_id,
        member_was_banned,
    } = ban;
    let (gateway_audit_entry_id, pending_audit_entries, audit_after_ms) = match audit_entries.into()
    {
        GatewayBanAuditEntries::Known(entry) => (entry, Vec::new(), 0),
        GatewayBanAuditEntries::Pending(entries) => (None, entries, 0),
        GatewayBanAuditEntries::Observed {
            pending,
            audit_after_ms,
        } => (None, pending, audit_after_ms),
    };
    let now = occurred_at.map(str::to_owned).unwrap_or_else(now_str);
    let reason = GATEWAY_BAN_REASON.to_owned();
    let user_name = user_name.map(str::to_owned);
    let user_display_name = user_display_name.map(str::to_owned);
    let operation_id = if owned_by_bot {
        operation_id.filter(|id| !id.is_empty()).map(str::to_owned)
    } else {
        None
    };
    let enrollment = enrollment.ok_or(EnrollmentChanged)?;
    let guild_id = enrollment.guild_id;
    db.with_conn(move |conn| {
        record_gateway_ban_conn(
            conn,
            &enrollment,
            GatewayBanConnInput {
                guild_id,
                user_id,
                user_name,
                user_display_name,
                reason,
                now,
                owned_by_bot,
                operation_id,
                member_was_banned,
                gateway_audit_entry_id,
                pending_audit_entries,
                audit_after_ms,
                delivery_id: None,
            },
        )
    })
    .await
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MirrorReasonState {
    GatewayPlaceholder,
    /// Includes absent text and literal placeholder text supplied by a moderator.
    Other,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MirrorDisposition {
    Keep,
    Replace,
}

impl MirrorDisposition {
    fn from_keep(keep: bool) -> Self {
        if keep { Self::Keep } else { Self::Replace }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BanObservationOrder {
    Current,
    Historical,
}

#[derive(Clone, Copy)]
enum GatewayObservationMatch {
    Original,
    Retained(usize),
}

impl GatewayObservationMatch {
    fn unique(original_matches: bool, retained: &[usize]) -> Option<Self> {
        match (original_matches, retained) {
            (true, []) => Some(Self::Original),
            (false, [index]) => Some(Self::Retained(*index)),
            _ => None,
        }
    }
}

/// An audit split becomes active only by replacing an older row of the same origin.
#[derive(Clone, Copy)]
enum SplitBanState {
    Historical,
    ReplacingActive(i64),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MirrorMutation {
    Unchanged,
    Changed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ActiveBanMirror {
    id: i64,
    reason: Option<String>,
    /// Gateway placeholder text in storage with no moderator yet; distinct from a
    /// moderator who literally chose the same display string.
    reason_state: MirrorReasonState,
    moderator_id: Option<i64>,
    operation_id: Option<String>,
    created_at: String,
}

fn load_active_ban_mirror(
    conn: &impl SqlExecutor,
    guild_id: i64,
    user_id: i64,
) -> Result<Option<ActiveBanMirror>> {
    conn.query_row(
        "SELECT id, reason, moderator_id, operation_id, created_at
         FROM bans WHERE guild_id=?1 AND user_id=?2 AND active=1 ORDER BY id LIMIT 1",
        params![guild_id, user_id],
        |row| {
            let reason: Option<String> = row.get(1)?;
            let moderator_id: Option<i64> = row.get(2)?;
            let operation_id: Option<String> = row.get(3)?;
            let reason_state =
                if reason.as_deref() == Some(GATEWAY_BAN_REASON) && moderator_id.is_none() {
                    MirrorReasonState::GatewayPlaceholder
                } else {
                    MirrorReasonState::Other
                };
            Ok(ActiveBanMirror {
                id: row.get(0)?,
                reason,
                reason_state,
                moderator_id,
                operation_id,
                created_at: row.get(4)?,
            })
        },
    )
    .optional()
}

fn unban_observed_after_mirror(
    conn: &impl SqlExecutor,
    guild_id: i64,
    user_id: i64,
    mirror_created_at: &str,
) -> Result<bool> {
    conn.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM events
            WHERE guild_id=?1 AND user_id=?2 AND event_type='member_unban'
              AND created_at > ?3
         )",
        params![guild_id, user_id, mirror_created_at],
        |row| Ok(row.get::<i64>(0)? != 0),
    )
}

fn manual_member_ban_event_exists_for_mirror(
    conn: &impl SqlExecutor,
    guild_id: i64,
    user_id: i64,
    row_id: i64,
) -> Result<bool> {
    conn.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM events
            WHERE guild_id=?1 AND user_id=?2 AND event_type='member_ban'
              AND json_valid(data) AND json_extract(data, '$.ban_id') = ?3
         )",
        params![guild_id, user_id, row_id],
        |row| Ok(row.get::<i64>(0)? != 0),
    )
}

fn gateway_placeholder_mirror(mirror: &ActiveBanMirror) -> bool {
    mirror.reason_state == MirrorReasonState::GatewayPlaceholder && mirror.operation_id.is_none()
}

fn bot_owned_mirror_without_manual_event(
    conn: &impl SqlExecutor,
    guild_id: i64,
    user_id: i64,
    mirror: &ActiveBanMirror,
) -> Result<bool> {
    if mirror.operation_id.is_none()
        || mirror.moderator_id.is_some()
        || mirror.reason_state != MirrorReasonState::GatewayPlaceholder
    {
        return Ok(false);
    }
    Ok(!manual_member_ban_event_exists_for_mirror(
        conn, guild_id, user_id, mirror.id,
    )?)
}

fn bot_echo_disposition(
    conn: &impl SqlExecutor,
    guild_id: i64,
    user_id: i64,
    mirror: &ActiveBanMirror,
    operation_id: &Option<String>,
    observed_at: &str,
) -> Result<MirrorDisposition> {
    match operation_id {
        Some(operation_id) if mirror.operation_id.as_deref() == Some(operation_id.as_str()) => {
            Ok(MirrorDisposition::Keep)
        }
        Some(_) => {
            if manual_member_ban_event_exists_for_mirror(conn, guild_id, user_id, mirror.id)? {
                return Ok(MirrorDisposition::Keep);
            }
            if completed_bot_gateway_mirror(mirror) {
                return Ok(MirrorDisposition::Keep);
            }
            if mirror.operation_id.is_some() && mirror.created_at.as_str() > observed_at {
                return Ok(MirrorDisposition::Keep);
            }
            if mirror.created_at.as_str() >= observed_at {
                return Ok(MirrorDisposition::Keep);
            }
            Ok(MirrorDisposition::from_keep(
                mirror.operation_id.is_none()
                    && mirror.moderator_id.is_some()
                    && mirror.reason_state != MirrorReasonState::GatewayPlaceholder,
            ))
        }
        None if gateway_placeholder_mirror(mirror) => Ok(MirrorDisposition::Keep),
        None => Ok(MirrorDisposition::from_keep(
            mirror.operation_id.is_some() && mirror.moderator_id.is_some(),
        )),
    }
}

fn parse_gateway_audit_entry_id_text(raw: Option<String>) -> Result<Option<i64>> {
    let Some(raw) = raw.filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    let digits = raw.trim().trim_matches('"');
    if digits.is_empty() {
        return Ok(None);
    }
    let parsed = digits
        .parse::<u64>()
        .map_err(|error| anyhow::anyhow!("audit_entry_id: {error}"))?;
    Ok(Some(i64::try_from(parsed).map_err(|_| {
        anyhow::anyhow!("audit_entry_id out of range")
    })?))
}

fn gateway_audit_entry_id_for_mirror(
    conn: &impl SqlExecutor,
    guild_id: i64,
    user_id: i64,
    row_id: i64,
) -> Result<Option<i64>> {
    let raw = conn
        .query_row(
            "SELECT CAST(json_extract(data, '$.audit_entry_id') AS TEXT)
         FROM events
         WHERE guild_id=?1 AND user_id=?2 AND event_type='member_ban'
           AND json_valid(data) AND json_extract(data, '$.ban_id') = ?3
         ORDER BY id DESC LIMIT 1",
            params![guild_id, user_id, row_id],
            |row| Ok(row.get::<Option<String>>(0)?),
        )
        .optional()?;
    parse_gateway_audit_entry_id_text(raw.flatten())
}

/// Gateway ban redeliveries for the same Discord ban usually arrive soon after the row.
const GATEWAY_MANUAL_REDELIVERY_WINDOW_SECS: i64 = 60;

fn gateway_manual_redelivery_within_window(
    mirror_created_at: &str,
    incoming_at: &str,
) -> Result<bool> {
    let mirror = chrono::DateTime::parse_from_rfc3339(mirror_created_at)
        .map_err(|error| anyhow::anyhow!("mirror created_at: {error}"))?;
    let incoming = chrono::DateTime::parse_from_rfc3339(incoming_at)
        .map_err(|error| anyhow::anyhow!("incoming gateway time: {error}"))?;
    Ok(incoming <= mirror + chrono::Duration::seconds(GATEWAY_MANUAL_REDELIVERY_WINDOW_SECS))
}

fn gateway_ban_row_for_audit_entry(
    conn: &impl SqlExecutor,
    guild_id: i64,
    user_id: i64,
    audit_entry_id: i64,
) -> Result<Option<i64>> {
    conn.query_row(
        "SELECT CAST(json_extract(data, '$.ban_id') AS INTEGER)
         FROM events
         WHERE guild_id=?1 AND user_id=?2 AND event_type='member_ban'
           AND json_valid(data)
           AND CAST(json_extract(data, '$.audit_entry_id') AS TEXT) = CAST(?3 AS TEXT)
         ORDER BY id DESC LIMIT 1",
        params![guild_id, user_id, audit_entry_id],
        |row| Ok(row.get(0)?),
    )
    .optional()
}

pub(super) fn gateway_audit_entry_id_known_for_user(
    conn: &impl SqlExecutor,
    guild_id: i64,
    user_id: i64,
    audit_entry_id: i64,
) -> Result<bool> {
    conn.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM events
            WHERE guild_id=?1 AND user_id=?2 AND event_type='member_ban'
              AND json_valid(data)
              AND CAST(json_extract(data, '$.audit_entry_id') AS TEXT) = CAST(?3 AS TEXT)
         )",
        params![guild_id, user_id, audit_entry_id],
        |row| Ok(row.get::<i64>(0)? != 0),
    )
}

/// Whether two manual gateway deliveries are the same Discord ban action.
///
/// Identity comes from the audit-log entry id persisted on the mirror's `member_ban` event.
/// When the incoming delivery lacks an id, a bounded delivery-time window is used
/// as a fallback even if the mirror has already received its audit identity.
/// A known audit id that already has a `member_ban` event is treated as a replay even when
/// the active mirror belongs to a later ban.
fn gateway_deliveries_are_same(
    conn: &impl SqlExecutor,
    guild_id: i64,
    user_id: i64,
    mirror: &ActiveBanMirror,
    incoming_at: &str,
    incoming_audit_entry_id: Option<i64>,
) -> Result<bool> {
    let mirror_audit_entry_id =
        gateway_audit_entry_id_for_mirror(conn, guild_id, user_id, mirror.id)?;
    match (incoming_audit_entry_id, mirror_audit_entry_id) {
        (Some(incoming), Some(stored)) if incoming == stored => Ok(true),
        (Some(incoming), Some(_stored)) => Ok(gateway_audit_entry_id_known_for_user(
            conn, guild_id, user_id, incoming,
        )?),
        (None, _) => gateway_manual_redelivery_within_window(&mirror.created_at, incoming_at),
        (Some(incoming), None) => {
            if gateway_audit_entry_id_known_for_user(conn, guild_id, user_id, incoming)? {
                Ok(true)
            } else {
                Ok(false)
            }
        }
    }
}

fn completed_bot_gateway_mirror(mirror: &ActiveBanMirror) -> bool {
    mirror.operation_id.is_some() && mirror.moderator_id.is_some()
}

fn same_gateway_delivery_as_mirror(
    conn: &impl SqlExecutor,
    mirror: &ActiveBanMirror,
    guild_id: i64,
    user_id: i64,
    incoming_at: &str,
    incoming_audit_entry_id: Option<i64>,
) -> Result<bool> {
    let manual = manual_member_ban_event_exists_for_mirror(conn, guild_id, user_id, mirror.id)?;
    let completed_bot = completed_bot_gateway_mirror(mirror);
    if !manual && !completed_bot {
        return Ok(false);
    }
    gateway_deliveries_are_same(
        conn,
        guild_id,
        user_id,
        mirror,
        incoming_at,
        incoming_audit_entry_id,
    )
}

fn manual_mirror_disposition(
    conn: &impl SqlExecutor,
    mirror: &ActiveBanMirror,
    guild_id: i64,
    user_id: i64,
    member_was_banned: bool,
    incoming_at: &str,
    incoming_audit_entry_id: Option<i64>,
) -> Result<MirrorDisposition> {
    if bot_owned_mirror_without_manual_event(conn, guild_id, user_id, mirror)? {
        if mirror.created_at.as_str() > incoming_at {
            return Ok(MirrorDisposition::Keep);
        }
        return Ok(MirrorDisposition::Replace);
    }
    if gateway_placeholder_mirror(mirror) {
        if unban_observed_after_mirror(conn, guild_id, user_id, &mirror.created_at)? {
            return Ok(MirrorDisposition::Replace);
        }
        if manual_member_ban_event_exists_for_mirror(conn, guild_id, user_id, mirror.id)? {
            if gateway_deliveries_are_same(
                conn,
                guild_id,
                user_id,
                mirror,
                incoming_at,
                incoming_audit_entry_id,
            )? {
                return Ok(MirrorDisposition::Keep);
            }
            return Ok(MirrorDisposition::Replace);
        }
        if !member_was_banned {
            return Ok(MirrorDisposition::Replace);
        }
        return Ok(MirrorDisposition::Keep);
    }
    if unban_observed_after_mirror(conn, guild_id, user_id, &mirror.created_at)? {
        return Ok(MirrorDisposition::Replace);
    }
    if same_gateway_delivery_as_mirror(
        conn,
        mirror,
        guild_id,
        user_id,
        incoming_at,
        incoming_audit_entry_id,
    )? {
        return Ok(MirrorDisposition::Keep);
    }
    let manual = manual_member_ban_event_exists_for_mirror(conn, guild_id, user_id, mirror.id)?;
    if manual
        && let (Some(incoming), Some(stored)) = (
            incoming_audit_entry_id,
            gateway_audit_entry_id_for_mirror(conn, guild_id, user_id, mirror.id)?,
        )
        && incoming != stored
    {
        return Ok(MirrorDisposition::Replace);
    }
    if manual && member_was_banned {
        return Ok(MirrorDisposition::Replace);
    }
    Ok(if member_was_banned {
        MirrorDisposition::Keep
    } else {
        MirrorDisposition::Replace
    })
}

fn member_ban_event_json_lacks_audit_entry_id(data: &str) -> bool {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(data) else {
        return false;
    };
    match value.get("audit_entry_id") {
        None | Some(serde_json::Value::Null) => true,
        Some(serde_json::Value::String(text)) => text.trim().is_empty(),
        Some(serde_json::Value::Number(number)) => number.as_i64().is_none_or(|id| id <= 0),
        _ => false,
    }
}

/// Context delivered with the exact manual-ban audit identity.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct GatewayBanAuditAttribution {
    pub moderator_id: i64,
    pub moderator_name: Option<String>,
    pub reason: String,
}

fn attribute_gateway_ban_audit_conn(
    tx: &mut crate::db_compat::Transaction,
    guild_id: i64,
    user_id: i64,
    audit_entry_id: i64,
    attribution: Option<&GatewayBanAuditAttribution>,
) -> Result<()> {
    let Some(attribution) = attribution else {
        return Ok(());
    };
    tx.ensure_mutation_receipt()?;
    tx.execute_matching(
        "UPDATE bans SET moderator_id=?1,
           moderator_name=CASE WHEN moderator_id=?1 THEN COALESCE(?2, moderator_name) ELSE ?2 END,
           reason=?3
         WHERE guild_id=?4 AND user_id=?5 AND operation_id IS NULL
           AND id IN (SELECT CAST(json_extract(data, '$.ban_id') AS INTEGER)
             FROM events WHERE guild_id=?4 AND user_id=?5 AND event_type='member_ban'
               AND actor_id IS NULL AND json_valid(data)
               AND json_extract(data, '$.source')='discord'
               AND CAST(json_extract(data, '$.audit_entry_id') AS TEXT)=CAST(?6 AS TEXT))",
        params![
            attribution.moderator_id,
            attribution.moderator_name.clone(),
            attribution.reason.clone(),
            guild_id,
            user_id,
            audit_entry_id
        ],
    )?;
    // HTTP lookups leave the event actor unresolved. Store the exact actor
    // atomically with the ban attribution so later replays cannot replace it.
    tx.execute_matching(
        "UPDATE events SET actor_id=?1
         WHERE guild_id=?2 AND user_id=?3 AND event_type='member_ban'
           AND actor_id IS NULL AND json_valid(data)
           AND json_extract(data, '$.source')='discord'
           AND CAST(json_extract(data, '$.audit_entry_id') AS TEXT)=CAST(?4 AS TEXT)
           AND CAST(json_extract(data, '$.ban_id') AS INTEGER) IN (
             SELECT id FROM bans WHERE guild_id=?2 AND user_id=?3
               AND operation_id IS NULL AND moderator_id=?1)",
        params![attribution.moderator_id, guild_id, user_id, audit_entry_id],
    )?;
    Ok(())
}

// The live matcher and recovery scan use the same window and peer proof.
// Supply a single-row audit(guild_id, user_id, enrollment_id, at_ms) CTE.
// Even an already attributed neighbor counts against uniqueness. A saved
// competing callback remains ambiguous until applied, or permanently if its
// timestamp coincides with the observation coalesced into the same mirror.
// Keep the original julianday neighbor window. For final eligibility SQLite
// must truncate submillisecond fractions like Chrono instead of rounding up.
pub(super) const GATEWAY_AUDIT_CANDIDATES: &str =
    "SELECT v.id, v.data, v.created_at, v.guild_id,
            CAST(ROUND((julianday(CASE WHEN v.created_at GLOB '*.[0-9][0-9][0-9][0-9]*'
              THEN substr(v.created_at,1,23)||ltrim(substr(v.created_at,24),'0123456789')
              ELSE v.created_at END)-2440587.5)*86400000) AS INTEGER)
                BETWEEN a.at_ms AND a.at_ms+5000 AS original,
            (SELECT count(*) FROM json_each(v.data,'$.gateway_observations') o
             WHERE json_extract(o.value,'$.at_ms') BETWEEN a.at_ms AND a.at_ms+5000) AS retained,
            json_extract(v.data,'$.observations_lost_through') >= a.at_ms AS lost
     FROM audit a JOIN events v INDEXED BY idx_events_user ON v.guild_id=a.guild_id AND v.user_id=a.user_id
     WHERE v.event_type='member_ban' AND json_valid(v.data)
       AND json_extract(v.data,'$.ban_id') IS NOT NULL
       AND (CAST(ROUND((julianday(v.created_at)-2440587.5)*86400000) AS INTEGER)
                BETWEEN a.at_ms AND a.at_ms+5000 OR retained OR lost)
       AND NOT EXISTS (
         SELECT 1 FROM gateway_ban_deliveries b,
              json_each(b.payload,'$.payload.Ban.overlapping_deliveries') peer
         WHERE b.guild_id=a.guild_id AND b.user_id=a.user_id AND b.enrollment_id=a.enrollment_id
           AND b.kind='ban' AND json_extract(peer.value,'$.observed_at_ms') BETWEEN a.at_ms AND a.at_ms+5000
           AND (json_extract(peer.value,'$.observed_at_ms')=b.observed_at_ms
             OR NOT EXISTS (SELECT 1 FROM gateway_ban_deliveries p
               WHERE p.id=json_extract(peer.value,'$.id') AND p.guild_id=b.guild_id AND p.user_id=b.user_id
                 AND p.enrollment_id=b.enrollment_id AND p.kind='ban' AND p.applied=1)))
     LIMIT 2";

enum GatewayAuditWork {
    Unmatched,
    Known,
    Attribute,
    Attach {
        event_id: i64,
        event: serde_json::Value,
        selected: GatewayObservationMatch,
    },
}

fn gateway_audit_work(
    tx: &crate::db_compat::Transaction,
    enrollment: &GuildEnrollment,
    user_id: i64,
    audit_entry_id: i64,
    attribution: Option<&GatewayBanAuditAttribution>,
) -> Result<GatewayAuditWork> {
    let guild_id = enrollment.guild_id;
    super::enrollments::verify_enrollment_conn(tx, enrollment)?;
    super::guild_stores::refuse_fenced_write(tx, guild_id)?;
    let pending: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM gateway_ban_deliveries WHERE guild_id=?1 AND user_id=?2 AND kind='ban' AND applied=0 AND enrollment_id=?3)",
        params![guild_id,user_id,enrollment.id.clone()], |row| Ok(row.get(0)?),
    )?;
    if pending {
        return Ok(GatewayAuditWork::Unmatched);
    }
    if gateway_audit_entry_id_known_for_user(tx, guild_id, user_id, audit_entry_id)? {
        // An exact ID can still need its actor, but a replay of a confirmed
        // attribution must not take a lock or create a mutation receipt.
        let needs_actor = attribution.is_some()
            && tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM events e JOIN bans b
               ON b.id=CAST(json_extract(e.data, '$.ban_id') AS INTEGER)
               AND b.guild_id=e.guild_id AND b.user_id=e.user_id AND b.operation_id IS NULL
             WHERE e.guild_id=?1 AND e.user_id=?2 AND e.event_type='member_ban'
               AND e.actor_id IS NULL AND json_valid(e.data)
               AND json_extract(e.data, '$.source')='discord'
               AND CAST(json_extract(e.data, '$.audit_entry_id') AS TEXT)=CAST(?3 AS TEXT))",
                params![guild_id, user_id, audit_entry_id],
                |row| Ok(row.get::<bool>(0)?),
            )?;
        return Ok(if needs_actor {
            GatewayAuditWork::Attribute
        } else {
            GatewayAuditWork::Known
        });
    }
    let audit_at_ms = (audit_entry_id >> 22) + 1_420_070_400_000;
    let pending = {
        let mut statement = tx.prepare(&format!(
            "WITH audit(guild_id,user_id,enrollment_id,at_ms) AS (VALUES(?1,?2,?3,?4))
             {GATEWAY_AUDIT_CANDIDATES}"
        ))?;
        statement
            .query_map(
                params![guild_id, user_id, enrollment.id.as_str(), audit_at_ms],
                |row| {
                    Ok((
                        row.get::<i64>(0)?,
                        row.get::<String>(1)?,
                        row.get::<String>(2)?,
                    ))
                },
            )?
            .collect::<Result<Vec<_>>>()?
    };
    let [(event_id, data, created_at)] = pending.as_slice() else {
        return Ok(GatewayAuditWork::Unmatched);
    };
    let event: serde_json::Value = serde_json::from_str(data)?;
    if event["observations_lost_through"]
        .as_i64()
        .is_some_and(|at| at >= audit_at_ms)
    {
        return Ok(GatewayAuditWork::Unmatched);
    }
    let original_at = chrono::DateTime::parse_from_rfc3339(created_at)?.timestamp_millis();
    let original_matches = (0..=5000).contains(&(original_at - audit_at_ms));
    let observations = event["gateway_observations"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let matching: Vec<_> = observations
        .iter()
        .enumerate()
        .filter(|(_, observation)| {
            observation["at_ms"]
                .as_i64()
                .is_some_and(|at| (0..=5000).contains(&(at - audit_at_ms)))
        })
        .map(|(index, _)| index)
        .collect();
    let Some(selected) = GatewayObservationMatch::unique(original_matches, &matching) else {
        return Ok(GatewayAuditWork::Unmatched);
    };
    let candidate = match selected {
        GatewayObservationMatch::Original => &event,
        GatewayObservationMatch::Retained(index) => &observations[index],
    };
    if candidate["audit_after_ms"]
        .as_i64()
        .is_some_and(|after| audit_at_ms <= after)
    {
        return Ok(GatewayAuditWork::Unmatched);
    }
    if matches!(selected, GatewayObservationMatch::Original)
        && !member_ban_event_json_lacks_audit_entry_id(data)
    {
        return Ok(GatewayAuditWork::Unmatched);
    }
    Ok(GatewayAuditWork::Attach {
        event_id: *event_id,
        event,
        selected,
    })
}

/// Reconcile inside an existing DB worker after the bot has closed the audit's
/// match window and checked its live observation fence.
pub fn reconcile_gateway_manual_ban_audit_entry_conn(
    conn: &mut Connection,
    enrollment: &GuildEnrollment,
    guild_id: i64,
    user_id: i64,
    audit_entry_id: i64,
    attribution: Option<&GatewayBanAuditAttribution>,
) -> Result<bool> {
    if enrollment.guild_id != guild_id {
        return Err(EnrollmentChanged.into());
    }
    if audit_entry_id <= 0 {
        return Ok(false);
    }
    // Use a fresh read without reserving the writer. Do not carry a decision
    // or a stale event payload across the gap between the two transactions.
    let inspect = |tx: &crate::db_compat::Transaction| {
        gateway_audit_work(tx, enrollment, user_id, audit_entry_id, attribution)
    };
    let snapshot = conn.transaction_primary_snapshot()?;
    let work = inspect(&snapshot)?;
    snapshot.finish_read()?;
    match work {
        GatewayAuditWork::Unmatched => return Ok(false),
        GatewayAuditWork::Known => return Ok(true),
        GatewayAuditWork::Attribute | GatewayAuditWork::Attach { .. } => {}
    }
    let mut tx = conn.transaction_primary_write()?;
    let (event_id, mut event, selected) = match inspect(&tx)? {
        GatewayAuditWork::Unmatched => {
            tx.finish_read()?;
            return Ok(false);
        }
        GatewayAuditWork::Known => {
            tx.finish_read()?;
            return Ok(true);
        }
        GatewayAuditWork::Attribute => {
            attribute_gateway_ban_audit_conn(
                &mut tx,
                guild_id,
                user_id,
                audit_entry_id,
                attribution,
            )?;
            tx.commit()?;
            return Ok(true);
        }
        GatewayAuditWork::Attach {
            event_id,
            event,
            selected,
        } => (event_id, event, selected),
    };
    if let GatewayObservationMatch::Retained(index) = selected {
        let observations = event["gateway_observations"]
            .as_array_mut()
            .ok_or_else(|| anyhow::anyhow!("invalid ban observations"))?;
        let at_ms = observations.remove(index)["at_ms"]
            .as_i64()
            .ok_or_else(|| anyhow::anyhow!("invalid ban observation"))?;
        let at = chrono::DateTime::from_timestamp_millis(at_ms)
            .ok_or_else(|| anyhow::anyhow!("invalid ban observation time"))?
            .to_rfc3339();
        let source_row = event["ban_id"]
            .as_i64()
            .ok_or_else(|| anyhow::anyhow!("invalid ban mirror"))?;
        // Split observations share their original mirror identity. Advance an
        // active split only in observation order, even if audits arrive out of
        // order. An unban or an independently newer ban must still win.
        let origin = event["gateway_observation_origin"]
            .as_i64()
            .unwrap_or(source_row);
        let active_row = tx
            .query_row(
                "SELECT bans.id, bans.created_at FROM bans JOIN events
               ON events.guild_id=bans.guild_id AND events.user_id=bans.user_id
               AND events.event_type='member_ban' AND json_valid(events.data)
               AND json_extract(events.data, '$.ban_id')=bans.id
             WHERE bans.guild_id=?1 AND bans.user_id=?2 AND bans.active=1
               AND COALESCE(json_extract(events.data, '$.gateway_observation_origin'), bans.id)=?3
             LIMIT 1",
                params![guild_id, user_id, origin],
                |row| Ok((row.get::<i64>(0)?, row.get::<String>(1)?)),
            )
            .optional()?;
        let split = match active_row {
            Some((id, created))
                if chrono::DateTime::parse_from_rfc3339(&created)?.timestamp_millis() < at_ms =>
            {
                SplitBanState::ReplacingActive(id)
            }
            _ => SplitBanState::Historical,
        };
        let active = matches!(split, SplitBanState::ReplacingActive(_));
        tx.ensure_mutation_receipt()?;
        if let SplitBanState::ReplacingActive(id) = split {
            tx.execute_matching("UPDATE bans SET active=0 WHERE id=?1", params![id])?;
        }
        tx.execute_rows(
            "INSERT INTO bans (guild_id, user_id, reason, created_at, active, user_name, user_display_name)
             SELECT guild_id, user_id, ?1, ?2, ?3, user_name, user_display_name FROM bans WHERE id=?4",
            params![GATEWAY_BAN_REASON, at.clone(), active, source_row], 1)?;
        let row_id = tx.last_insert_rowid();
        let new_event = crate::ids::stringify_js_unsafe_integers(&serde_json::json!({
            "reason": GATEWAY_BAN_REASON, "source": "discord", "ban_id": row_id, "audit_entry_id": audit_entry_id,
            "gateway_observation_origin": origin
        })).to_string();
        tx.query_row_write(
            "INSERT INTO events (guild_id, event_type, user_id, actor_id, data, created_at)
            VALUES (?1, 'member_ban', ?2, NULL, ?3, ?4) RETURNING id",
            params![guild_id, user_id, new_event, at],
            |row| Ok(row.get::<i64>(0)?),
        )?;
    } else {
        event["audit_entry_id"] = serde_json::json!(audit_entry_id);
        tx.ensure_mutation_receipt()?;
    }
    let data = crate::ids::stringify_js_unsafe_integers(&event).to_string();
    tx.execute_matching(
        "UPDATE events SET data=?1 WHERE id=?2",
        params![data, event_id],
    )?;
    // Attribute the exact identity in the same commit, including a split from
    // an earlier callback. No later lookup or still-running handler is needed.
    attribute_gateway_ban_audit_conn(&mut tx, guild_id, user_id, audit_entry_id, attribution)?;
    tx.commit()?;
    Ok(true)
}

/// Reconcile a manual-ban audit ID with a unique gateway ban for the same guild
/// and target in the five seconds following its snowflake timestamp. Ambiguous or old
/// observations stay unresolved. A retained Existing observation may become a
/// distinct ban. Returns true for an already known or reconciled ID.
pub async fn reconcile_gateway_manual_ban_audit_entry(
    db: &Db,
    enrollment: Option<GuildEnrollment>,
    guild_id: i64,
    user_id: i64,
    audit_entry_id: i64,
) -> Result<bool> {
    let enrollment = enrollment.ok_or(EnrollmentChanged)?;
    db.with_conn(move |conn| {
        reconcile_gateway_manual_ban_audit_entry_conn(
            conn,
            &enrollment,
            guild_id,
            user_id,
            audit_entry_id,
            None,
        )
    })
    .await
}

/// Find a ban split from this callback's original mirror and observation.
/// Ordinary redeliveries and unrelated newer bans are not attribution targets.
pub async fn gateway_ban_split_for_observation(
    db: &Db,
    enrollment: Option<GuildEnrollment>,
    user_id: i64,
    original_row_id: i64,
    observed_at_ms: i64,
) -> Result<Option<i64>> {
    let enrollment = enrollment.ok_or(EnrollmentChanged)?;
    db.with_conn(move |conn| {
        let tx = conn.transaction_primary_write()?;
        super::enrollments::verify_enrollment_conn(&tx, &enrollment)?;
        super::guild_stores::refuse_fenced_write(&tx, enrollment.guild_id)?;
        let matches = {
            let mut statement = tx.prepare(
                "SELECT CAST(json_extract(data, '$.ban_id') AS INTEGER) FROM events
                 WHERE guild_id=?1 AND user_id=?2 AND event_type='member_ban'
                   AND json_valid(data)
                   AND json_extract(data, '$.ban_id') != ?3
                   AND json_extract(data, '$.gateway_observation_origin') = (
                     SELECT COALESCE(json_extract(data, '$.gateway_observation_origin'), ?3)
                     FROM events WHERE guild_id=?1 AND user_id=?2 AND event_type='member_ban'
                       AND json_valid(data) AND json_extract(data, '$.ban_id')=?3
                     ORDER BY id DESC LIMIT 1)
                   AND CAST(ROUND((julianday(created_at) - 2440587.5) * 86400000) AS INTEGER)=?4
                 LIMIT 2",
            )?;
            statement
                .query_map(
                    params![
                        enrollment.guild_id,
                        user_id,
                        original_row_id,
                        observed_at_ms
                    ],
                    |row| Ok(row.get::<i64>(0)?),
                )?
                .collect::<Result<Vec<_>>>()?
        };
        tx.finish_read()?;
        Ok(match matches.as_slice() {
            [row_id] => Some(*row_id),
            _ => None,
        })
    })
    .await
}

/// Whether this audit entry id already belongs to a persisted gateway `member_ban` event.
pub async fn gateway_manual_ban_audit_entry_is_known(
    db: &Db,
    enrollment: Option<GuildEnrollment>,
    guild_id: i64,
    user_id: i64,
    audit_entry_id: i64,
) -> Result<bool> {
    let enrollment = enrollment.ok_or(EnrollmentChanged)?;
    if enrollment.guild_id != guild_id {
        return Err(EnrollmentChanged.into());
    }
    db.with_conn(move |conn| {
        let tx = conn.transaction_primary_write()?;
        super::enrollments::verify_enrollment_conn(&tx, &enrollment)?;
        super::guild_stores::refuse_fenced_write(&tx, enrollment.guild_id)?;
        let known = gateway_audit_entry_id_known_for_user(&tx, guild_id, user_id, audit_entry_id)?;
        tx.finish_read()?;
        Ok(known)
    })
    .await
}

pub(super) fn record_gateway_ban_conn(
    conn: &mut Connection,
    enrollment: &GuildEnrollment,
    input: GatewayBanConnInput<'_>,
) -> Result<GatewayBanWrite> {
    let GatewayBanConnInput {
        guild_id,
        user_id,
        user_name,
        user_display_name,
        reason,
        now,
        owned_by_bot,
        operation_id,
        member_was_banned,
        gateway_audit_entry_id,
        pending_audit_entries,
        audit_after_ms,
        delivery_id,
    } = input;
    let mut tx = conn.transaction_primary_write()?;
    super::enrollments::verify_enrollment_conn(&tx, enrollment)?;
    super::guild_stores::refuse_fenced_write(&tx, enrollment.guild_id)?;
    if let Some(id) = delivery_id
        && let Some(result) = tx
            .query_row(
                "SELECT ban_result FROM gateway_ban_deliveries WHERE id=?1 AND applied=1",
                params![id],
                |row| Ok(row.get::<Option<String>>(0)?),
            )
            .optional()?
            .flatten()
    {
        let result = serde_json::from_str(&result)?;
        tx.finish_read()?;
        return Ok(result);
    }
    if delivery_id.is_some()
        && owned_by_bot
        && let Some(operation) = operation_id.as_deref()
        && let Some(row_id) = tx.query_row(
            "SELECT id FROM bans WHERE guild_id=?1 AND user_id=?2 AND operation_id=?3 ORDER BY id LIMIT 1",
            params![guild_id, user_id, operation], |row| Ok(row.get::<i64>(0)?),
        ).optional()? {
        return finish_gateway_ban_write(tx, delivery_id, GatewayBanWrite::Existing { row_id }, MirrorMutation::Unchanged);
    }
    let observation_order = if delivery_id.is_some() {
        let at = chrono::DateTime::parse_from_rfc3339(&now)?.timestamp_millis();
        tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM gateway_ban_deliveries
                 WHERE guild_id=?1 AND user_id=?2 AND kind='unban' AND observed_at_ms>=?3 AND enrollment_id=?5)
              OR EXISTS(SELECT 1 FROM bans WHERE guild_id=?1 AND user_id=?2
                 AND julianday(created_at)>julianday(?4))
              OR EXISTS(SELECT 1 FROM events WHERE guild_id=?1 AND user_id=?2
                 AND event_type='member_unban' AND julianday(created_at)>=julianday(?4))",
            params![guild_id, user_id, at, now.clone(), enrollment.id.clone()],
            |row| Ok(if row.get::<bool>(0)? { BanObservationOrder::Historical } else { BanObservationOrder::Current }),
        )?
    } else {
        BanObservationOrder::Current
    };

    if !owned_by_bot
        && let Some(incoming) = gateway_audit_entry_id.filter(|id| *id > 0)
        && gateway_audit_entry_id_known_for_user(&tx, guild_id, user_id, incoming)?
        && load_active_ban_mirror(&tx, guild_id, user_id)?.is_none()
    {
        let row_id = gateway_ban_row_for_audit_entry(&tx, guild_id, user_id, incoming)?
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "known audit entry {incoming} has no ban row for guild {guild_id} user {user_id}"
                )
            })?;
        return finish_gateway_ban_write(
            tx,
            delivery_id,
            GatewayBanWrite::Existing { row_id },
            MirrorMutation::Unchanged,
        );
    }
    if observation_order == BanObservationOrder::Current
        && let Some(mirror) = load_active_ban_mirror(&tx, guild_id, user_id)?
    {
        let disposition = if owned_by_bot {
            bot_echo_disposition(&tx, guild_id, user_id, &mirror, &operation_id, &now)?
        } else {
            // A new audit action after the saved observation defeats the
            // id-less redelivery fallback, even if the older ban never got its
            // audit. Do not attach this pending ID until after the row exists.
            let mut disposition = MirrorDisposition::Keep;
            if !pending_audit_entries.is_empty() {
                let mirror_at =
                    chrono::DateTime::parse_from_rfc3339(&mirror.created_at)?.timestamp_millis();
                let observed_at = chrono::DateTime::parse_from_rfc3339(&now)?.timestamp_millis();
                for entry in &pending_audit_entries {
                    let audit_at = (*entry >> 22) + 1_420_070_400_000;
                    if *entry > 0
                        && audit_at > mirror_at
                        && (0..=5000).contains(&(observed_at - audit_at))
                        && !gateway_audit_entry_id_known_for_user(&tx, guild_id, user_id, *entry)?
                    {
                        disposition = MirrorDisposition::Replace;
                        break;
                    }
                }
            }
            if disposition == MirrorDisposition::Keep {
                manual_mirror_disposition(
                    &tx,
                    &mirror,
                    guild_id,
                    user_id,
                    member_was_banned,
                    &now,
                    gateway_audit_entry_id,
                )?
            } else {
                disposition
            }
        };
        if disposition == MirrorDisposition::Keep {
            // Existing is a redelivery guess, not an action identity. Retain a
            // bounded observation on the existing event for a later audit.
            if !owned_by_bot && gateway_audit_entry_id.is_none() {
                let saved = tx
                    .query_row(
                        "SELECT id, data FROM events WHERE guild_id=?1 AND user_id=?2
                     AND event_type='member_ban' AND json_valid(data)
                     AND json_extract(data, '$.ban_id')=?3 ORDER BY id DESC LIMIT 1",
                        params![guild_id, user_id, mirror.id],
                        |row| Ok((row.get::<i64>(0)?, row.get::<String>(1)?)),
                    )
                    .optional()?;
                if let Some((id, data)) = saved {
                    let mut event: serde_json::Value = serde_json::from_str(&data)?;
                    let at = chrono::DateTime::parse_from_rfc3339(&now)?.timestamp_millis();
                    let original = chrono::DateTime::parse_from_rfc3339(&mirror.created_at)?
                        .timestamp_millis();
                    let mut observations = event["gateway_observations"]
                        .as_array()
                        .cloned()
                        .unwrap_or_default();
                    let selected = if at == original {
                        Some(GatewayObservationMatch::Original)
                    } else {
                        observations
                            .iter()
                            .position(|o| o["at_ms"].as_i64() == Some(at))
                            .map(GatewayObservationMatch::Retained)
                    };
                    let Some(selected) = selected else {
                        observations.push(
                            serde_json::json!({"at_ms": at, "audit_after_ms": audit_after_ms}),
                        );
                        event["gateway_observations"] = serde_json::json!(observations);
                        tx.ensure_mutation_receipt()?;
                        tx.execute_matching(
                            "UPDATE events SET data=?1 WHERE id=?2",
                            params![
                                crate::ids::stringify_js_unsafe_integers(&event).to_string(),
                                id
                            ],
                        )?;
                        return finish_gateway_ban_write(
                            tx,
                            delivery_id,
                            GatewayBanWrite::Existing { row_id: mirror.id },
                            MirrorMutation::Changed,
                        );
                    };
                    let candidate = match selected {
                        GatewayObservationMatch::Original => &mut event,
                        GatewayObservationMatch::Retained(index) => {
                            &mut event["gateway_observations"][index]
                        }
                    };
                    if audit_after_ms > candidate["audit_after_ms"].as_i64().unwrap_or(0) {
                        candidate["audit_after_ms"] = serde_json::json!(audit_after_ms);
                        tx.ensure_mutation_receipt()?;
                        tx.execute_matching(
                            "UPDATE events SET data=?1 WHERE id=?2",
                            params![
                                crate::ids::stringify_js_unsafe_integers(&event).to_string(),
                                id
                            ],
                        )?;
                        return finish_gateway_ban_write(
                            tx,
                            delivery_id,
                            GatewayBanWrite::Existing { row_id: mirror.id },
                            MirrorMutation::Changed,
                        );
                    }
                }
            }
            return finish_gateway_ban_write(
                tx,
                delivery_id,
                GatewayBanWrite::Existing { row_id: mirror.id },
                MirrorMutation::Unchanged,
            );
        }
        tx.ensure_mutation_receipt()?;
        tx.execute_matching(
            "UPDATE bans SET active=0 WHERE guild_id=?1 AND user_id=?2 AND active=1",
            params![guild_id, user_id],
        )?;
    } else {
        tx.ensure_mutation_receipt()?;
    }
    match tx.execute_rows(
        "INSERT INTO bans (guild_id, user_id, moderator_id, reason, created_at, active, user_name, user_display_name, moderator_name, operation_id)
         VALUES (?1, ?2, NULL, ?3, ?4, ?8, ?5, ?6, NULL, ?7)",
        params![
            guild_id,
            user_id,
            reason.clone(),
            now.clone(),
            user_name,
            user_display_name,
            operation_id,
            observation_order == BanObservationOrder::Current
        ],
        1,
    ) {
        Ok(_) => {}
        Err(error) if delivery_id.is_none() && active_ban_conflict(&error) => {
            drop(tx);
            return existing_active_ban(conn, enrollment, guild_id, user_id);
        }
        Err(error) => return Err(error),
    }
    let row_id = tx.last_insert_rowid();
    if owned_by_bot {
        return finish_gateway_ban_write(
            tx,
            delivery_id,
            GatewayBanWrite::OwnedByBot { row_id },
            MirrorMutation::Changed,
        );
    }
    let mut event = serde_json::json!({
        "reason": reason,
        "source": "discord",
        "ban_id": row_id,
        "audit_after_ms": audit_after_ms,
    });
    if let Some(entry_id) = gateway_audit_entry_id.filter(|id| *id > 0) {
        event["audit_entry_id"] = serde_json::json!(entry_id);
    }
    let data = crate::ids::stringify_js_unsafe_integers(&event).to_string();
    tx.query_row_write(
        "INSERT INTO events (guild_id, event_type, user_id, actor_id, data, created_at)
         VALUES (?1, 'member_ban', ?2, NULL, ?3, ?4)
         RETURNING id",
        params![guild_id, user_id, data, now],
        |row| Ok(row.get::<i64>(0)?),
    )?;
    finish_gateway_ban_write(
        tx,
        delivery_id,
        GatewayBanWrite::Recorded { row_id },
        MirrorMutation::Changed,
    )
}

fn finish_gateway_ban_write(
    mut tx: crate::db_compat::Transaction,
    delivery: Option<&str>,
    result: GatewayBanWrite,
    mutation: MirrorMutation,
) -> Result<GatewayBanWrite> {
    if let Some(id) = delivery {
        tx.ensure_mutation_receipt()?;
        tx.execute_matching(
            "UPDATE gateway_ban_deliveries SET applied=1,ban_result=?1 WHERE id=?2",
            params![serde_json::to_string(&result)?, id],
        )?;
    }
    if mutation == MirrorMutation::Changed || delivery.is_some() {
        tx.commit()?;
    } else {
        tx.finish_read()?;
    }
    Ok(result)
}

fn active_ban_id(conn: &impl SqlExecutor, guild_id: i64, user_id: i64) -> Result<Option<i64>> {
    conn.query_row(
        "SELECT id FROM bans WHERE guild_id=?1 AND user_id=?2 AND active=1 ORDER BY id LIMIT 1",
        params![guild_id, user_id],
        |row| Ok(row.get(0)?),
    )
    .optional()
}

fn existing_active_ban(
    conn: &mut Connection,
    enrollment: &GuildEnrollment,
    guild_id: i64,
    user_id: i64,
) -> Result<GatewayBanWrite> {
    let tx = conn.transaction_primary_write()?;
    super::enrollments::verify_enrollment_conn(&tx, enrollment)?;
    super::guild_stores::refuse_fenced_write(&tx, enrollment.guild_id)?;
    let row_id = active_ban_id(&tx, guild_id, user_id)?.ok_or_else(|| {
        anyhow::anyhow!("active ban conflict left no row for guild {guild_id} user {user_id}")
    })?;
    tx.finish_read()?;
    Ok(GatewayBanWrite::Existing { row_id })
}

fn active_ban_conflict(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        if let Some(libsql::Error::SqliteFailure(code, message)) = cause.downcast_ref() {
            return *code == 2067
                || message.contains("idx_bans_one_active")
                || message.contains("UNIQUE constraint failed");
        }
        let text = cause.to_string();
        text.contains("idx_bans_one_active") || text.contains("UNIQUE constraint failed")
    })
}

pub async fn attribute_enrolled_ban(
    db: &Db,
    enrollment: Option<GuildEnrollment>,
    row_id: i64,
    user_id: i64,
    moderator_id: i64,
    moderator_name: Option<&str>,
    reason: &str,
) -> Result<()> {
    let enrollment = enrollment.ok_or(EnrollmentChanged)?;
    let moderator_name = moderator_name.map(str::to_owned);
    let reason = reason.to_owned();
    db.with_conn(move |conn| {
        let mut tx = conn.transaction_primary_write()?;
        super::enrollments::verify_enrollment_conn(&tx, &enrollment)?;
        super::guild_stores::refuse_fenced_write(&tx, enrollment.guild_id)?;
        tx.ensure_mutation_receipt()?;
        tx.execute_matching(
            "UPDATE bans SET
               moderator_name = CASE WHEN moderator_id IS NULL THEN ?2
                                     ELSE COALESCE(moderator_name, ?2) END,
               reason = CASE WHEN moderator_id IS NULL THEN ?3 ELSE reason END,
               moderator_id = ?1
             WHERE id = ?4 AND guild_id = ?5 AND user_id = ?6
               AND (moderator_id IS NULL OR (moderator_id = ?1 AND moderator_name IS NULL))",
            params![
                moderator_id,
                moderator_name,
                reason,
                row_id,
                enrollment.guild_id,
                user_id
            ],
        )?;
        tx.commit()?;
        Ok(())
    })
    .await
}

/// Records a gateway-observed unban in the moderation event log.
pub async fn record_gateway_unban_event(
    db: &Db,
    enrollment: Option<GuildEnrollment>,
    user_id: i64,
    occurred_at: Option<&str>,
) -> Result<()> {
    let now = occurred_at.map(str::to_owned).unwrap_or_else(now_str);
    let enrollment = enrollment.ok_or(EnrollmentChanged)?;
    let guild_id = enrollment.guild_id;
    let data = crate::ids::stringify_js_unsafe_integers(&serde_json::json!({
        "source": "discord",
    }))
    .to_string();
    db.with_conn(move |conn| {
        let mut tx = conn.transaction_primary_write()?;
        super::enrollments::verify_enrollment_conn(&tx, &enrollment)?;
        super::guild_stores::refuse_fenced_write(&tx, enrollment.guild_id)?;
        tx.ensure_mutation_receipt()?;
        tx.query_row_write(
            "INSERT INTO events (guild_id, event_type, user_id, actor_id, data, created_at)
             VALUES (?1, 'member_unban', ?2, NULL, ?3, ?4)
             RETURNING id",
            params![guild_id, user_id, data, now],
            |row| Ok(row.get::<i64>(0)?),
        )?;
        tx.commit()?;
        Ok(())
    })
    .await
}

pub async fn mark_enrolled_unbanned(
    db: &Db,
    enrollment: Option<GuildEnrollment>,
    user_id: i64,
) -> Result<()> {
    // Mirror of Discord ban state. Callers that already succeeded at Discord
    // `remove_ban` should treat errors here as non-fatal (log + continue);
    // `GUILD_BAN_REMOVE` on the bot also calls this to heal drift.
    let enrollment = enrollment.ok_or(EnrollmentChanged)?;
    let guild_id = enrollment.guild_id;
    let observed_at = now_str();
    db.with_conn(move |conn| {
        let mut tx = conn.transaction_primary_write()?;
        super::enrollments::verify_enrollment_conn(&tx, &enrollment)?;
        {
            let mut unfenced =
                super::guild_stores::authorize_guild_write_mut(&mut tx, enrollment.guild_id)?;
            unfenced.tx_mut().ensure_mutation_receipt()?;
            super::gateway_ban_deliveries::record_unban_boundary_conn(
                &unfenced.as_ref(),
                &enrollment,
                user_id,
                &observed_at,
            )?;
            unfenced.tx().execute_matching(
                "UPDATE bans SET active = 0 WHERE guild_id = ?1 AND user_id = ?2 AND active = 1 AND julianday(created_at) <= julianday(?3)",
                params![guild_id, user_id, observed_at],
            )?;
        }
        tx.commit()?;
        Ok(())
    })
    .await
}

/// Warning deletion uses the same captured runtime identity as other mirror mutations.
pub async fn clear_enrolled_warns(
    db: &Db,
    enrollment: Option<GuildEnrollment>,
    user_id: i64,
) -> Result<usize> {
    let enrollment = enrollment.ok_or(EnrollmentChanged)?;
    db.with_conn(move |conn| {
        let mut tx = conn.transaction_primary_write()?;
        super::enrollments::verify_enrollment_conn(&tx, &enrollment)?;
        super::guild_stores::refuse_fenced_write(&tx, enrollment.guild_id)?;
        tx.prepare_reclaim()?;
        let count = tx.execute_reclaim(
            "DELETE FROM warns WHERE guild_id=?1 AND user_id=?2",
            params![enrollment.guild_id, user_id],
        )?;
        tx.commit()?;
        Ok(count)
    })
    .await
}

/// Primary read of the user's active ban row, captured before a timed-ban
/// command observes Discord so [`set_ban_expiry`] can refuse a replacement.
pub async fn active_ban_row(db: &Db, guild_id: i64, user_id: i64) -> Result<Option<i64>> {
    db.with_conn(move |conn| {
        let tx = conn.transaction_primary_write()?;
        let row = active_ban_id(&tx, guild_id, user_id)?;
        tx.finish_read()?;
        Ok(row)
    })
    .await
}

/// Attach a deadline to the ban row the command observed or recorded, scoped
/// to the command's membership. A row that was lifted or replaced meanwhile is
/// refused, so a newer ban never inherits this command's deadline.
pub async fn set_ban_expiry(
    db: &Db,
    enrollment: GuildEnrollment,
    ban_id: i64,
    user: i64,
    expires_at: i64,
) -> Result<()> {
    db.with_conn(move |conn| {
        let tx = conn.transaction_immediate()?;
        super::enrollments::verify_enrollment_conn(&tx, &enrollment)?;
        super::guild_stores::refuse_fenced_write(&tx, enrollment.guild_id)?;
        let changed = tx.execute_matching(
            "UPDATE bans SET expires_at=?1,expiry_enrollment_id=?2
             WHERE id=?3 AND guild_id=?4 AND user_id=?5 AND active=1",
            params![expires_at, enrollment.id, ban_id, enrollment.guild_id, user],
        )?;
        anyhow::ensure!(changed == 1, "active ban unavailable; expiry was not saved");
        tx.commit()
    })
    .await
}

/// Identity and deadline of one due timed ban.
#[derive(Clone, Debug)]
pub struct ExpiredBan {
    pub id: i64,
    pub enrollment: GuildEnrollment,
    pub user: i64,
    pub expires_at: i64,
}

/// Oldest due expiry under an active, unfenced membership, outside deferred
/// bans (?2) and skipped guilds (?3). Walks `idx_bans_expiry` in deadline
/// order and stops at the first match; the skip lists are each built once.
pub(super) const DUE_EXPIRY_SQL: &str =
    "SELECT b.id,b.guild_id,b.user_id,e.id,e.joined_at_ns,b.expires_at
             FROM bans b JOIN guild_enrollments e
             ON e.guild_id=b.guild_id AND e.id=b.expiry_enrollment_id AND e.active=1
             WHERE b.active=1 AND b.expires_at<=?1
             AND b.id NOT IN (SELECT value FROM json_each(?2))
             AND b.guild_id NOT IN (SELECT value FROM json_each(?3))
             AND NOT EXISTS(SELECT 1 FROM guild_write_fences f WHERE f.guild_id=b.guild_id)
             ORDER BY b.expires_at,b.id LIMIT 1";

/// Same filters for the listed retry guilds (?4) only: the first listed guild
/// with a due expiry, then its oldest. The list drives the join (CROSS JOIN
/// keeps it outermost) and each guild's active bans are searched by guild, so
/// the work is one index search per listed guild plus their active bans, not
/// a pass over the list for every due ban.
const RETRY_EXPIRY_SQL: &str = "SELECT b.id,b.guild_id,b.user_id,e.id,e.joined_at_ns,b.expires_at
             FROM json_each(?4) l CROSS JOIN bans b INDEXED BY idx_bans_one_active
             JOIN guild_enrollments e
             ON e.guild_id=b.guild_id AND e.id=b.expiry_enrollment_id AND e.active=1
             WHERE b.guild_id=l.value AND b.active=1 AND b.expires_at<=?1
             AND b.id NOT IN (SELECT value FROM json_each(?2))
             AND b.guild_id NOT IN (SELECT value FROM json_each(?3))
             AND NOT EXISTS(SELECT 1 FROM guild_write_fences f WHERE f.guild_id=b.guild_id)
             ORDER BY l.key,b.expires_at,b.id LIMIT 1";

enum ExpiryRetrySelection {
    None,
    AfterPrimary { deferred: String, guilds: String },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ExpiryDeadlineMatch {
    Current,
    Stale,
}

impl From<bool> for ExpiryDeadlineMatch {
    fn from(current: bool) -> Self {
        if current { Self::Current } else { Self::Stale }
    }
}

/// Advisory read for an eligible expiry outside guilds waiting to retry. Use
/// the primary selection's filters so a fenced guild or stale enrollment
/// does not trigger an idle primary scan. Replica lag can defer a poll;
/// selection and claim still use the primary below.
pub async fn expired_ban_may_be_due(db: &Db, now: i64, waiting_guilds: &[i64]) -> Result<bool> {
    let waiting_guilds = serde_json::to_string(waiting_guilds)?;
    db.with_conn(move |conn| {
        conn.query_row_advisory(
            &format!("SELECT EXISTS({DUE_EXPIRY_SQL})"),
            params![now, "[]", waiting_guilds],
            |row| Ok(row.get::<bool>(0)?),
        )
    })
    .await
}

/// Find the oldest due expiry under an active, unfenced membership without
/// consuming it, so the caller can verify live membership first. `skip_bans`
/// and `skip_guilds` hold ban and guild IDs already deferred in this pass.
/// Expiries in `last_guilds` come after every other due expiry, guild by guild
/// in that order, so one read passes over listed guilds without one. Both
/// queries share one read transaction; the second runs only when the list is
/// not empty and the first found nothing.
pub async fn next_expired_ban(
    db: &Db,
    now: i64,
    skip_bans: Vec<i64>,
    mut skip_guilds: Vec<i64>,
    last_guilds: Vec<i64>,
) -> Result<Option<ExpiredBan>> {
    let skip_bans = serde_json::to_string(&skip_bans)?;
    let retries = if last_guilds.is_empty() {
        ExpiryRetrySelection::None
    } else {
        let deferred = serde_json::to_string(&skip_guilds)?;
        skip_guilds.extend_from_slice(&last_guilds);
        ExpiryRetrySelection::AfterPrimary {
            deferred,
            guilds: serde_json::to_string(&last_guilds)?,
        }
    };
    let skip_guilds = serde_json::to_string(&skip_guilds)?;
    db.with_conn(move |conn| {
        let tx = conn.transaction_primary_write()?;
        let mut due = tx
            .query_row(
                DUE_EXPIRY_SQL,
                params![now, skip_bans.clone(), skip_guilds],
                expired_ban_row,
            )
            .optional()?;
        if due.is_none()
            && let ExpiryRetrySelection::AfterPrimary {
                deferred,
                guilds: last_guilds,
            } = retries
        {
            due = tx
                .query_row(
                    RETRY_EXPIRY_SQL,
                    params![now, skip_bans, deferred, last_guilds],
                    expired_ban_row,
                )
                .optional()?;
        }
        tx.finish_read()?;
        Ok(due)
    })
    .await
}

fn expired_ban_row(r: &Row) -> Result<ExpiredBan> {
    Ok(ExpiredBan {
        id: r.get(0)?,
        enrollment: GuildEnrollment {
            guild_id: r.get(1)?,
            id: r.get(3)?,
            joined_at_ns: r.get(4)?,
        },
        user: r.get(2)?,
        expires_at: r.get(5)?,
    })
}

/// Consume one found deadline before a single dispatch attempt. Returns false,
/// leaving the row untouched, when the deadline, ban, membership or fence
/// state changed. Failed/uncertain requests are not retried.
pub async fn claim_expired_ban(db: &Db, due: &ExpiredBan) -> Result<bool> {
    let due = due.clone();
    db.with_conn(move |conn| {
        let mut tx = conn.transaction_primary_write()?;
        let current = tx.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM bans b JOIN guild_enrollments e
                ON e.guild_id=b.guild_id AND e.id=b.expiry_enrollment_id AND e.active=1
                WHERE b.id=?1 AND b.guild_id=?2 AND b.user_id=?3 AND b.active=1
                AND b.expires_at=?4 AND e.id=?5 AND e.joined_at_ns=?6
                AND NOT EXISTS(SELECT 1 FROM guild_write_fences f WHERE f.guild_id=b.guild_id)
            )",
            params![
                due.id,
                due.enrollment.guild_id,
                due.user,
                due.expires_at,
                due.enrollment.id,
                due.enrollment.joined_at_ns,
            ],
            |row| Ok(ExpiryDeadlineMatch::from(row.get::<bool>(0)?)),
        )?;
        if current == ExpiryDeadlineMatch::Stale {
            tx.finish_read()?;
            return Ok(false);
        }
        tx.ensure_mutation_receipt()?;
        tx.execute_matching(
            "UPDATE bans SET expires_at=NULL WHERE id=?1",
            params![due.id],
        )?;
        tx.commit()?;
        Ok(true)
    })
    .await
}

/// Whether a claimed expiry may still be dispatched.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExpiredBanState {
    /// The same ban remains active with its consumed deadline.
    Current,
    /// A new deadline, cancellation or replacement ban took over.
    Superseded,
    /// The ban remains, but its membership ended or the guild is fenced.
    /// The consumed deadline is not restored; a moderator must follow up.
    Blocked,
}

/// Re-read the claimed ban on the primary immediately before dispatch.
pub async fn expired_ban_state(db: &Db, claimed: &ExpiredBan) -> Result<ExpiredBanState> {
    let claimed = claimed.clone();
    db.with_conn(move |conn| {
        let tx = conn.transaction_primary_write()?;
        let (ban_current, membership_current) = tx.query_row(
            "SELECT
                EXISTS(SELECT 1 FROM bans b
                    WHERE b.id=?1 AND b.guild_id=?2 AND b.user_id=?3 AND b.active=1
                    AND b.expires_at IS NULL AND b.expiry_enrollment_id=?4),
                EXISTS(SELECT 1 FROM guild_enrollments e
                    WHERE e.guild_id=?2 AND e.id=?4 AND e.joined_at_ns=?5 AND e.active=1)
                AND NOT EXISTS(SELECT 1 FROM guild_write_fences f WHERE f.guild_id=?2)",
            params![
                claimed.id,
                claimed.enrollment.guild_id,
                claimed.user,
                claimed.enrollment.id,
                claimed.enrollment.joined_at_ns,
            ],
            |row| Ok((row.get::<bool>(0)?, row.get::<bool>(1)?)),
        )?;
        tx.finish_read()?;
        Ok(match (ban_current, membership_current) {
            (false, _) => ExpiredBanState::Superseded,
            (true, false) => ExpiredBanState::Blocked,
            (true, true) => ExpiredBanState::Current,
        })
    })
    .await
}

#[cfg(test)]
mod query_plan_tests {
    use super::*;

    #[test]
    fn status_dashboard_and_pages_use_bounded_index_searches() {
        let path =
            std::env::temp_dir().join(format!("hot_plans_{:032x}.db", rand::random::<u128>()));
        let db = Db::open(&path, 2).unwrap();
        db.with_conn_sync(|conn| {
            // Both !stats/!status and WebUI stats call guild_stats_conn.
            crate::db::tests::assert_index_plan(conn, GUILD_STATS_SQL, params![42], false);
            let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {GUILD_STATS_SQL}"))?;
            let plan = stmt
                .query_map(params![42], |r| Ok(r.get::<String>(3)?))?
                .collect::<Result<Vec<_>>>()?;
            for table in ["events", "warns", "bans"] {
                assert!(
                    plan.iter()
                        .any(|line| line.starts_with(&format!("SEARCH {table} "))
                            && line.contains("INDEX idx_")
                            && line.contains("(guild_id=?)")),
                    "each stats count must search a guild index: {plan:?}"
                );
            }
            for event_type in [None, Some("automod")] {
                for user_id in [None, Some(99)] {
                    let (sql, args) = event_query(42, event_type, user_id, 50);
                    crate::db::tests::assert_index_plan(
                        conn,
                        &sql,
                        params_from_iter(args),
                        user_id.is_none(),
                    );
                    if user_id.is_some() {
                        let (_, args) = event_query(42, event_type, user_id, 50);
                        let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
                        let plan = stmt
                            .query_map(params_from_iter(args), |r| Ok(r.get::<String>(3)?))?
                            .collect::<Result<Vec<_>>>()?;
                        assert!(
                            plan.iter()
                                .any(|line| line.contains("SEARCH events")
                                    && line.contains("user_id=?")),
                            "user filter must constrain the index search: {plan:?}"
                        );
                    }
                }
            }
            crate::db::tests::assert_index_plan(conn, BAN_PAGE_SQL, params![42, 50], true);
            crate::db::tests::assert_index_plan(
                conn,
                BAN_REASON_EDITS_SQL,
                params![42, 1, 50],
                false,
            );
            Ok(())
        })
        .unwrap();
        drop(db);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn ban_reason_edit_reads_return_one_latest_edit_per_ban() {
        let path =
            std::env::temp_dir().join(format!("reason_edits_{:032x}.db", rand::random::<u128>()));
        let db = Db::open(&path, 2).unwrap();
        db.with_conn_sync(|conn| {
            for (ban_id, reason) in (1..=40)
                .map(|n| (1, format!("first {n}")))
                .chain((1..=3).map(|n| (2, format!("second {n}"))))
            {
                let data = serde_json::json!({"ban_id": ban_id, "reason": reason}).to_string();
                conn.execute_bounded(
                    "INSERT INTO events (guild_id, event_type, user_id, actor_id, data, created_at)
                     VALUES (42, 'ban_reason_edit', 7, 8, ?1, 'now')",
                    params![data],
                    65_536,
                )?;
            }
            let rows = |first: i64, last: i64| {
                let mut stmt = conn.prepare(BAN_REASON_EDITS_SQL).unwrap();
                stmt.query_map(params![42, first, last], |r| {
                    Ok((r.get::<i64>(0)?, r.get::<String>(1)?))
                })
                .unwrap()
                .collect::<Result<Vec<_>>>()
                .unwrap()
            };
            let mut page = rows(1, 2);
            page.sort();
            assert_eq!(
                page,
                [(1, "first 40".to_owned()), (2, "second 3".to_owned())],
                "one latest edit per ban, not its history"
            );
            assert_eq!(
                rows(1, 1),
                [(1, "first 40".to_owned())],
                "a save reads one edit"
            );
            let kept: i64 = conn.query_row(
                "SELECT count(*) FROM events WHERE event_type='ban_reason_edit'",
                params![],
                |r| Ok(r.get(0)?),
            )?;
            assert_eq!(kept, 43, "the audit history is kept");
            Ok(())
        })
        .unwrap();
        drop(db);
        let _ = std::fs::remove_file(path);
    }

    /// (id, parent, detail) rows of the production query plan.
    fn query_plan(conn: &impl SqlExecutor, sql: &str) -> Vec<(i64, i64, String)> {
        let mut statement = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        statement
            .query_map(params![100, "[1]", "[2]", "[3,4]"], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(3)?))
            })
            .unwrap()
            .collect::<Result<Vec<_>>>()
            .unwrap()
    }

    /// Loops of the outer query, outermost first. A JSON skip or retry list
    /// that is not one of them is built once as a `LIST SUBQUERY`.
    fn outer_loops(plan: &[(i64, i64, String)]) -> Vec<&str> {
        plan.iter()
            .filter(|(_, parent, detail)| {
                *parent == 0 && (detail.starts_with("SCAN ") || detail.starts_with("SEARCH "))
            })
            .map(|(_, _, detail)| detail.as_str())
            .collect()
    }

    /// Any data-table scan, or a JSON list scanned outside a list subquery.
    fn unbounded_scans(plan: &[(i64, i64, String)]) -> Vec<&str> {
        plan.iter()
            .filter(|(_, parent, detail)| {
                detail.starts_with("SCAN ")
                    && !plan
                        .iter()
                        .any(|(id, _, list)| id == parent && list.starts_with("LIST SUBQUERY"))
            })
            .map(|(_, _, detail)| detail.as_str())
            .collect()
    }

    #[test]
    fn expiry_selection_plans_stay_indexed_without_per_ban_retry_scans() {
        let path =
            std::env::temp_dir().join(format!("expiry_plans_{:032x}.db", rand::random::<u128>()));
        let db = Db::open(&path, 2).unwrap();
        db.with_conn_sync(|conn| {
            // Every read starts here, and an empty retry list reads only this:
            // the deadline index in order, so LIMIT 1 stops at the first due
            // ban, with no sort and the skip lists built once.
            let plan = query_plan(conn, DUE_EXPIRY_SQL);
            assert_eq!(
                outer_loops(&plan),
                [
                    "SEARCH b USING INDEX idx_bans_expiry (expires_at<?)",
                    "SEARCH e USING INTEGER PRIMARY KEY (rowid=?)",
                ],
                "{plan:?}"
            );
            assert!(unbounded_scans(&plan).is_empty(), "{plan:?}");
            assert!(
                !plan
                    .iter()
                    .any(|(_, _, detail)| detail.contains("TEMP B-TREE")),
                "due expiry read must not sort: {plan:?}"
            );

            // Retry guilds: the list is the outer loop and each guild's active
            // bans are an index search, never the deadline index once per guild
            // or the list once per due ban. Only these candidates are sorted.
            let plan = query_plan(conn, RETRY_EXPIRY_SQL);
            let loops = outer_loops(&plan);
            assert_eq!(
                loops.first(),
                Some(&"SCAN l VIRTUAL TABLE INDEX 1:"),
                "{plan:?}"
            );
            assert!(
                loops.contains(&"SEARCH b USING INDEX idx_bans_one_active (guild_id=?)"),
                "{plan:?}"
            );
            assert_eq!(
                unbounded_scans(&plan),
                ["SCAN l VIRTUAL TABLE INDEX 1:"],
                "{plan:?}"
            );
            assert!(
                !plan
                    .iter()
                    .any(|(_, _, detail)| detail.contains("idx_bans_expiry")),
                "{plan:?}"
            );

            // The single query this replaced scanned the retry list inside the
            // deadline-index loop, once per due ban, then sorted every due ban.
            // The checks above reject both.
            let plan = query_plan(
                conn,
                "SELECT b.id,b.guild_id,b.user_id,e.id,e.joined_at_ns,b.expires_at
                 FROM bans b JOIN guild_enrollments e
                 ON e.guild_id=b.guild_id AND e.id=b.expiry_enrollment_id AND e.active=1
                 LEFT JOIN json_each(?4) l ON l.value=b.guild_id
                 WHERE b.active=1 AND b.expires_at<=?1
                 AND b.id NOT IN (SELECT value FROM json_each(?2))
                 AND b.guild_id NOT IN (SELECT value FROM json_each(?3))
                 AND NOT EXISTS(SELECT 1 FROM guild_write_fences f WHERE f.guild_id=b.guild_id)
                 ORDER BY l.key IS NOT NULL,l.key,b.expires_at,b.id LIMIT 1",
            );
            assert_eq!(
                outer_loops(&plan).first(),
                Some(&"SEARCH b USING INDEX idx_bans_expiry (expires_at<?)"),
                "{plan:?}"
            );
            assert_eq!(
                unbounded_scans(&plan),
                ["SCAN l VIRTUAL TABLE INDEX 1: LEFT-JOIN"],
                "{plan:?}"
            );
            assert!(
                plan.iter()
                    .any(|(_, _, detail)| detail == "USE TEMP B-TREE FOR ORDER BY"),
                "{plan:?}"
            );
            Ok(())
        })
        .unwrap();
        drop(db);
        let _ = std::fs::remove_file(path);
    }
}
