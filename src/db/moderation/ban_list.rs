use super::{decode_ban_row, enrolled_moderation_read, text_key_digest};
use crate::db::{
    BanRow, DASHBOARD_LIST_PAGE_LIMIT, Db, GuildEnrollment, OptionalExtension, SqlExecutor, Value,
    params, params_from_iter,
};
use anyhow::{Context as _, Result};
use ring::digest::SHA256_OUTPUT_LEN;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BanListSort {
    Subject,
    Id,
    Reason,
    Actor,
    Date,
    Status,
}

impl BanListSort {
    fn order(self) -> (&'static str, &'static str) {
        match self {
            Self::Subject => ("list_subject", "idx_bans_list_subject"),
            Self::Id => ("user_id", "idx_bans_guild"),
            Self::Reason => ("list_reason", "idx_bans_list_reason"),
            Self::Actor => ("list_moderator", "idx_bans_list_moderator"),
            Self::Date => ("list_date", "idx_bans_list_date"),
            Self::Status => ("active", "idx_bans_list_status"),
        }
    }

    fn is_text(self) -> bool {
        matches!(self, Self::Subject | Self::Reason | Self::Actor)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BanListStatus {
    Active,
    Unbanned,
}

pub enum BanListSubject {
    Id(i64),
    Name(String),
}

#[derive(Default)]
pub struct BanListFilters {
    pub subject: Option<BanListSubject>,
    pub actor: Option<i64>,
    pub status: Option<BanListStatus>,
    pub reason: Option<String>,
    pub q: Option<String>,
    pub from_ms: Option<i64>,
    pub until_ms: Option<i64>,
}

#[derive(Deserialize, Serialize)]
#[serde(untagged)]
enum BanListValue {
    TextDigest([u8; SHA256_OUTPUT_LEN]),
    Number(i64),
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BanListAnchor {
    value: BanListValue,
    id: i64,
}

impl BanListAnchor {
    fn seek_value(
        &self,
        conn: &impl SqlExecutor,
        guild: i64,
        sort: BanListSort,
    ) -> Result<(Value, i64)> {
        anyhow::ensure!(
            self.id > 0 && matches!(self.value, BanListValue::TextDigest(_)) == sort.is_text(),
            "invalid list cursor"
        );
        let value = match self.value {
            BanListValue::TextDigest(expected) => {
                // Resolve the full indexed key in the same snapshot as the page.
                // A changed boundary would otherwise move the seek between requests.
                let (column, _) = sort.order();
                let key: String = conn
                    .query_row(
                        &format!("SELECT {column} FROM bans WHERE guild_id = ?1 AND id = ?2"),
                        params![guild, self.id],
                        |r| Ok(r.get(0)?),
                    )
                    .optional()?
                    .context("invalid list cursor")?;
                anyhow::ensure!(text_key_digest(&key) == expected, "invalid list cursor");
                Value::Text(key)
            }
            BanListValue::Number(key) => Value::Integer(key),
        };
        Ok((value, self.id))
    }
}

pub struct BanListRequest {
    pub filters: BanListFilters,
    pub sort: BanListSort,
    pub descending: bool,
    pub after: Option<BanListAnchor>,
    pub limit: i64,
    pub skip_metadata: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct BanListModerator {
    #[serde(serialize_with = "crate::ids::ser_i64_str")]
    pub id: i64,
    pub name: Option<String>,
}

pub struct BanListPage {
    pub rows: Vec<BanRow>,
    pub next: Option<BanListAnchor>,
    pub total: Option<i64>,
    pub moderators: Vec<BanListModerator>,
}

pub async fn page_enrolled_bans(
    db: &Db,
    enrollment: GuildEnrollment,
    request: BanListRequest,
) -> Result<BanListPage> {
    let remote = db.is_remote();
    enrolled_moderation_read(db, enrollment, move |tx, guild| {
        list_page(tx, guild, &request, remote)
    })
    .await
}

fn list_moderators(
    conn: &crate::db_compat::Transaction,
    guild: i64,
) -> Result<Vec<BanListModerator>> {
    // Seek across repeated actors in a small moderation team. Once the prefix is
    // full, group the remaining index range in one pass for large teams.
    const SEEK_LIMIT: usize = 64;
    let decode = |row: &crate::db_compat::Row| {
        Ok(BanListModerator {
            id: row.get(0)?,
            name: row.get(1)?,
        })
    };
    // The first index entry for each ID has its greatest name. With BINARY
    // collation every nonempty name precedes empty and NULL in descending order.
    let first_actors = "
        WITH RECURSIVE actors(id, name) AS (
            VALUES (0, NULL)
            UNION ALL
            SELECT b.moderator_id, b.moderator_name FROM actors JOIN bans b ON b.id = (
                SELECT id FROM bans WHERE guild_id = ?1 AND moderator_id > actors.id
                ORDER BY moderator_id, moderator_name DESC LIMIT 1
            )
            LIMIT ?2
        )
        SELECT id, NULLIF(name, '') FROM actors WHERE id > 0";
    let mut actors = conn
        .prepare_read_template(first_actors)?
        .query_map(params![guild, (SEEK_LIMIT + 1) as i64], decode)?
        .collect::<Result<Vec<_>>>()?;
    // The limit includes the initial zero sentinel. Sort this bounded prefix
    // explicitly before using its last ID as the boundary on the next read.
    actors.sort_unstable_by_key(|actor| actor.id);
    if actors.len() == SEEK_LIMIT {
        let last_id = actors[SEEK_LIMIT - 1].id;
        let tail = conn
            .prepare_read_template(
                "SELECT moderator_id, NULLIF(MAX(moderator_name), '') FROM bans
                 WHERE guild_id = ?1 AND moderator_id > ?2 GROUP BY moderator_id ORDER BY moderator_id",
            )?
            .query_map(params![guild, last_id], decode)?;
        for actor in tail {
            actors.push(actor?);
        }
    }
    Ok(actors)
}

fn list_page(
    conn: &crate::db_compat::Transaction,
    guild: i64,
    request: &BanListRequest,
    remote: bool,
) -> Result<BanListPage> {
    let after = request
        .after
        .as_ref()
        .map(|anchor| anchor.seek_value(conn, guild, request.sort))
        .transpose()?;
    let (predicate, values) = filters_sql(guild, &request.filters);
    let limit = request.limit.clamp(1, i64::from(DASHBOARD_LIST_PAGE_LIMIT)) as usize;
    let fetch = |plan, cursor| -> Result<_> {
        let (sql, params) = page_sql(conn, request, &predicate, values.clone(), cursor, plan)?;
        let mut seen = 0;
        let mut boundary = None;
        let mut rows = conn
            .prepare_read_template(&sql)?
            .query_map(params_from_iter(params), |r| {
                let mut ban = decode_ban_row(r)?;
                ban.edited_reason = r.get(10)?;
                ban.reason_edited_by = r.get(11)?;
                ban.reason_edited_at = r.get(12)?;
                seen += 1;
                if seen == limit {
                    let value = if request.sort.is_text() {
                        let key: String = r.get(13)?;
                        BanListValue::TextDigest(text_key_digest(&key))
                    } else {
                        BanListValue::Number(r.get(13)?)
                    };
                    boundary = Some(BanListAnchor { value, id: ban.id });
                }
                Ok(ban)
            })?
            .collect::<Result<Vec<_>>>()?;

        let next = if rows.len() > limit { boundary } else { None };
        rows.truncate(limit);
        Ok((rows, next))
    };
    let dated_id = matches!(request.filters.subject, Some(BanListSubject::Id(_)))
        && request.sort == BanListSort::Id
        && (request.filters.from_ms.is_some() || request.filters.until_ms.is_some());
    let (rows, next) = if dated_id && remote {
        fetch(PagePlan::RemoteDatedId, after)?
    } else if dated_id {
        // A local sample that exhausts the date range contains every remaining match.
        let (mut rows, next) = fetch(PagePlan::DateSample, after.clone())?;
        if next.is_some() {
            fetch(PagePlan::Ordered, after)?
        } else {
            rows.sort_unstable_by_key(|r| r.id);
            if request.descending {
                rows.reverse();
            }
            (rows, None)
        }
    } else {
        fetch(PagePlan::Ordered, after)?
    };
    let total = if request.skip_metadata {
        None
    } else if request.after.is_none() && next.is_none() {
        Some(rows.len() as i64)
    } else {
        Some(conn.query_row(
            &format!("SELECT COUNT(*) FROM bans WHERE {predicate}"),
            params_from_iter(values),
            |r| Ok(r.get::<i64>(0)?),
        )?)
    };
    let moderators = if request.skip_metadata {
        Vec::new()
    } else {
        list_moderators(conn, guild)?
    };
    Ok(BanListPage {
        rows,
        next,
        total,
        moderators,
    })
}

fn filters_sql(guild: i64, filters: &BanListFilters) -> (String, Vec<Value>) {
    let mut values = vec![Value::Integer(guild)];
    let mut predicate = String::from("guild_id = ?1");
    let mut bind = |value, condition: &str| {
        values.push(value);
        let param = format!("?{}", values.len());
        predicate.push_str(" AND ");
        predicate.push_str(&condition.replace("$", &param));
    };
    match &filters.subject {
        Some(BanListSubject::Id(id)) => bind(Value::Integer(*id), "user_id = $"),
        Some(BanListSubject::Name(name)) => bind(
            Value::Text(name.clone()),
            "(instr(lower(user_name), lower($)) > 0 OR instr(lower(user_display_name), lower($)) > 0)",
        ),
        None => {}
    }
    if let Some(actor) = filters.actor {
        bind(Value::Integer(actor), "moderator_id = $");
    }
    if let Some(status) = filters.status {
        bind(
            Value::Integer(i64::from(matches!(status, BanListStatus::Active))),
            "active = $",
        );
    }
    if let Some(reason) = &filters.reason {
        bind(
            Value::Text(reason.clone()),
            "instr(list_reason, lower($)) > 0",
        );
    }
    if let Some(q) = &filters.q {
        bind(
            Value::Text(q.clone()),
            "(instr(lower(user_name), lower($)) > 0 OR instr(lower(user_display_name), lower($)) > 0
              OR instr(CAST(user_id AS TEXT), $) > 0 OR instr(list_reason, lower($)) > 0
              OR instr(lower(reason), lower($)) > 0 OR instr(list_moderator, lower($)) > 0
              OR instr(CAST(moderator_id AS TEXT), $) > 0)",
        );
    }
    append_date_bounds(&mut predicate, &mut values, filters);
    (predicate, values)
}

fn append_date_bounds(sql: &mut String, values: &mut Vec<Value>, filters: &BanListFilters) {
    for (operator, bound) in [(">=", filters.from_ms), ("<", filters.until_ms)] {
        if let Some(bound) = bound {
            values.push(Value::Integer(bound));
            sql.push_str(&format!(" AND list_date {operator} ?{}", values.len()));
        }
    }
}

// Use ID order if the next page and its lookahead are already inside the
// filtered result. One excluded row ends the check. It never scans beyond
// that page, including when the date window is empty or far from the cursor.
fn dated_id_index(
    conn: &impl SqlExecutor,
    request: &BanListRequest,
    predicate: &str,
    values: &[Value],
    cursor: &str,
    dir: &str,
) -> Result<&'static str> {
    let limit = request.limit.clamp(1, i64::from(DASHBOARD_LIST_PAGE_LIMIT)) + 1;
    let sql = format!(
        "SELECT NOT EXISTS (
             SELECT 1 FROM (
                 SELECT ({predicate}) AS eligible FROM bans INDEXED BY idx_bans_guild
                 WHERE guild_id=?1 AND user_id=?2{cursor} ORDER BY id {dir} LIMIT {limit}
             ) WHERE eligible IS NOT TRUE
         )"
    );
    let ordered = conn.query_row(&sql, params_from_iter(values.iter().cloned()), |r| {
        Ok(r.get::<i64>(0)?)
    })?;
    Ok(if ordered != 0 {
        "idx_bans_guild"
    } else {
        "idx_bans_subject_date"
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PagePlan {
    Ordered,
    DateSample,
    RemoteDatedId,
}

fn page_sql(
    conn: &impl SqlExecutor,
    request: &BanListRequest,
    predicate: &str,
    mut values: Vec<Value>,
    after: Option<(Value, i64)>,
    plan: PagePlan,
) -> Result<(String, Vec<Value>)> {
    let (key, sort_index) = request.sort.order();
    let (dir, seek) = if request.descending {
        ("DESC", "<")
    } else {
        ("ASC", ">")
    };
    let mut cursor = String::new();
    if let Some((value, id)) = after {
        let key_arg = values.len() + 1;
        if let (BanListSort::Id, Some(BanListSubject::Id(subject)), Value::Integer(anchor)) =
            (request.sort, &request.filters.subject, &value)
            && subject == anchor
        {
            // user_id is constant. Seek directly to the row ID on continuation.
            cursor = format!(" AND id {seek} ?{key_arg}");
        } else {
            cursor = format!(" AND ({key}, id) {seek} (?{key_arg}, ?{})", key_arg + 1);
            values.push(value);
        }
        values.push(Value::Integer(id));
    }
    let date_range = request.filters.from_ms.is_some() || request.filters.until_ms.is_some();
    let index = match request.filters.subject {
        Some(BanListSubject::Id(_))
            if date_range && request.sort == BanListSort::Id && plan == PagePlan::Ordered =>
        {
            dated_id_index(conn, request, predicate, &values, &cursor, dir)?
        }
        Some(BanListSubject::Id(_)) if date_range || request.sort == BanListSort::Date => {
            "idx_bans_subject_date"
        }
        Some(BanListSubject::Id(_)) => "idx_bans_guild",
        _ => sort_index,
    };
    values.push(Value::Integer(
        request.limit.clamp(1, i64::from(DASHBOARD_LIST_PAGE_LIMIT)) + 1,
    ));
    let n = values.len();
    let source = format!("bans INDEXED BY {index} WHERE {predicate}{cursor}");
    let (source, order) = if plan == PagePlan::RemoteDatedId {
        // Hrana describes and executes each statement over HTTP. Keep the
        // bounded ID probe and any date-index fallback on the server.
        // Matches in this prefix are exactly the first matches in ID order.
        // Count at most one page plus one entry in the covering date index.
        // Residual filters and the cursor must not turn this probe into a scan.
        let mut window = String::from("guild_id=?1 AND user_id=?2");
        append_date_bounds(&mut window, &mut values, &request.filters);
        let source = format!(
            "bans WHERE id IN (
                WITH prefix AS MATERIALIZED (
                    SELECT CASE WHEN {predicate} THEN id END AS matched_id
                    FROM bans INDEXED BY idx_bans_guild
                    WHERE guild_id=?1 AND user_id=?2{cursor} ORDER BY id {dir}
                    LIMIT CASE WHEN EXISTS (
                        SELECT 1 FROM bans INDEXED BY idx_bans_subject_date
                        WHERE {window} LIMIT 1 OFFSET ?{n}
                    ) THEN ?{n} ELSE 0 END
                ), tail AS (
                    SELECT id FROM {source} ORDER BY id {dir}
                    LIMIT (?{n} - (SELECT count(matched_id) FROM prefix))
                    OFFSET (SELECT count(matched_id) FROM prefix)
                )
                SELECT matched_id FROM prefix WHERE matched_id IS NOT NULL
                UNION ALL SELECT id FROM tail
            )"
        );
        (source, format!(" ORDER BY id {dir}"))
    } else if plan == PagePlan::DateSample {
        (source, String::new())
    } else if request.sort == BanListSort::Id && index == "idx_bans_subject_date" {
        // Sort only row IDs from the range. Load wide ban records after LIMIT.
        (
            format!("bans WHERE id IN (SELECT id FROM {source} ORDER BY id {dir} LIMIT ?{n})"),
            format!(" ORDER BY id {dir}"),
        )
    } else {
        (source, format!(" ORDER BY {key} {dir}, id {dir}"))
    };
    let sql = format!(
        "SELECT id, guild_id, user_id, moderator_id, reason, created_at, active, user_name,
                user_display_name, moderator_name, list_edited_reason, list_reason_edited_by,
                list_reason_edited_at, {key}
         FROM {source}{order} LIMIT ?{n}"
    );
    Ok((sql, values))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_ban_subject_pages_seek_the_requested_date_range() -> Result<()> {
        let mut conn = crate::db::Connection::open(":memory:")?;
        crate::db::migrate_conn(&mut conn)?;
        for sort in [BanListSort::Date, BanListSort::Reason] {
            for (from_ms, until_ms) in [
                (None, None),
                (Some(100), None),
                (None, Some(900)),
                (Some(100), Some(900)),
            ] {
                for descending in [false, true] {
                    let request = BanListRequest {
                        filters: BanListFilters {
                            subject: Some(BanListSubject::Id(55)),
                            from_ms,
                            until_ms,
                            ..Default::default()
                        },
                        sort,
                        descending,
                        after: None,
                        limit: 25,
                        skip_metadata: true,
                    };
                    let (predicate, values) = filters_sql(10, &request.filters);
                    let key = if sort == BanListSort::Date {
                        Value::Integer(500)
                    } else {
                        Value::Text("reason".into())
                    };
                    for after in [None, Some((key, 5))] {
                        let (sql, args) = page_sql(
                            &conn,
                            &request,
                            &predicate,
                            values.clone(),
                            after,
                            PagePlan::Ordered,
                        )?;
                        let plan = conn
                            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?
                            .query_map(params_from_iter(args), |row| Ok(row.get::<String>(3)?))?
                            .collect::<Result<Vec<_>>>()?;
                        assert!(
                            plan.iter().any(|step| {
                                step.contains("guild_id=? AND user_id=?")
                                    && (from_ms.is_none() || step.contains("list_date>?"))
                                    && (until_ms.is_none() || step.contains("list_date<?"))
                            }),
                            "{plan:?}"
                        );
                        if sort == BanListSort::Date {
                            assert!(
                                !plan.iter().any(|step| step.contains("TEMP B-TREE")),
                                "{plan:?}"
                            );
                        }
                    }
                }
            }
        }
        Ok(())
    }
}
