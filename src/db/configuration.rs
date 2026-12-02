use super::*;
use serde::Deserialize;
use std::borrow::Cow;

/// Guild-local exclusions for one log event. Both lists contain canonical
/// decimal Discord snowflake IDs, serialized as strings for the WebUI.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogFilter {
    pub users: Vec<String>,
    pub channels: Vec<String>,
}

impl LogFilter {
    pub fn normalized(mut self) -> Result<Self> {
        anyhow::ensure!(
            self.users.len() <= 64 && self.channels.len() <= 64,
            "too many log exclusions"
        );
        self.users = self
            .users
            .into_iter()
            .map(|id| canonical_log_filter_id(&id, "user"))
            .collect::<Result<Vec<_>>>()?;
        self.users.sort();
        self.users.dedup();
        self.channels = self
            .channels
            .into_iter()
            .map(|id| canonical_log_filter_id(&id, "source channel"))
            .collect::<Result<Vec<_>>>()?;
        self.channels.sort();
        self.channels.dedup();
        Ok(self)
    }
}

fn canonical_log_filter_id(raw: &str, kind: &str) -> Result<String> {
    let id = raw
        .trim()
        .parse::<u64>()
        .with_context(|| format!("invalid ignored {kind} ID"))?;
    anyhow::ensure!(id > 0, "ignored {kind} ID must be positive");
    Ok(id.to_string())
}

pub async fn put_enrolled_log_filter(
    db: &Db,
    scope: ConfigurationWriteScope,
    event: &str,
    filter: LogFilter,
) -> Result<LogFilter> {
    anyhow::ensure!(crate::types::is_log_event(event), "unknown log event type");
    anyhow::ensure!(
        event != crate::types::SYSTEM_LOG_EVENT,
        "system log channels are platform configuration"
    );
    anyhow::ensure!(scope.guild_id() > 0, "log filters are guild-only");
    let filter = filter.normalized()?;
    let keys = vec![scope.guild_id().into(), event.to_owned().into()];
    if filter.users.is_empty() && filter.channels.is_empty() {
        delete_row(
            db,
            "log_filters",
            "guild_id, event_type",
            keys,
            false,
            Some(scope),
        )
        .await?;
    } else {
        upsert_row(
            db,
            "log_filters",
            "guild_id, event_type",
            keys,
            filter.clone(),
            false,
            Some(scope),
        )
        .await?;
    }
    Ok(filter)
}

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

pub(super) fn now_str() -> String {
    Utc::now().to_rfc3339()
}

fn read_json<T: DeserializeOwned>(data: &str, what: &str) -> Result<T> {
    serde_json::from_str(data).with_context(|| format!("corrupt JSON in {what}"))
}

/// Resolves a per-guild row against the global row, falling back to `default`.
pub fn resolve<T: Clone>(guild_row: &Option<T>, global_row: &Option<T>, default: &T) -> T {
    guild_row
        .clone()
        .or_else(|| global_row.clone())
        .unwrap_or_else(|| default.clone())
}

// ---------------------------------------------------------------------------
// generic scope row helpers
// ---------------------------------------------------------------------------

fn load_rows_conn<T: DeserializeOwned>(
    conn: &impl SqlExecutor,
    guild_id: i64,
    table: &'static str,
    key_col: &'static str,
    key_value: Option<&str>,
) -> Result<Vec<(String, T)>> {
    load_rows_conn_with(conn, guild_id, table, key_col, key_value, |_, raw| {
        read_json(raw, table)
    })
}

fn load_rows_conn_with<T>(
    conn: &impl SqlExecutor,
    guild_id: i64,
    table: &'static str,
    key_col: &'static str,
    key_value: Option<&str>,
    parse: impl Fn(&str, &str) -> Result<T>,
) -> Result<Vec<(String, T)>> {
    let sql = if key_value.is_some() {
        format!("SELECT {key_col}, data FROM {table} WHERE guild_id = ?1 AND {key_col} = ?2")
    } else {
        format!("SELECT {key_col}, data FROM {table} WHERE guild_id = ?1")
    };
    let mut stmt = conn.prepare(&sql)?;
    let mut args: Vec<Value> = vec![guild_id.into()];
    if let Some(kv) = key_value {
        args.push(kv.to_string().into());
    }
    let rows = stmt.query_map(params_from_iter(args), |r| {
        Ok((r.get::<String>(0)?, r.get::<String>(1)?))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (k, v) = row?;
        let value = parse(&k, &v)?;
        out.push((k, value));
    }
    Ok(out)
}

// Legacy custom commands can contain the privileged status behavior.
const EDITABLE_COMMAND_ROW: &str = "CASE WHEN json_valid(data)
    THEN json_extract(data, '$.behavior.kind') IS NOT 'stats'
    ELSE 1 END";

async fn upsert_row<T: Serialize + Send + 'static>(
    db: &Db,
    table: &'static str,
    key_cols: &'static str,
    key_params: Vec<Value>,
    data: T,
    bump_slash_registry: bool,
    expected: Option<ConfigurationWriteScope>,
) -> Result<()> {
    let json = serde_json::to_string(&data)?;
    let guild_id = match key_params.first() {
        Some(Value::Integer(guild_id)) => *guild_id,
        _ => GLOBAL_SCOPE,
    };
    db.with_conn(move |conn| {
        let keys = key_params
            .iter()
            .enumerate()
            .map(|(i, _)| format!("?{}", i + 1))
            .collect::<Vec<_>>()
            .join(", ");
        let n = key_params.len() + 1;
        let tx = conn.transaction_immediate()?;
        verify_configuration_write(&tx, expected.as_ref(), guild_id)?;
        // Compare under the write lock so concurrent identical command saves
        // cannot publish redundant configuration/registry revisions.
        if bump_slash_registry {
            let stored = tx
                .query_row(
                    &format!(
                        "SELECT {EDITABLE_COMMAND_ROW}, data = ?{n} FROM {table}
                         WHERE ({key_cols}) = ({keys})"
                    ),
                    params_from_iter(
                        key_params
                            .iter()
                            .cloned()
                            .chain(std::iter::once(json.clone().into())),
                    ),
                    |r| Ok((r.get::<bool>(0)?, r.get::<bool>(1)?)),
                )
                .optional()?;
            if let Some((editable, unchanged)) = stored {
                anyhow::ensure!(editable, "system admin commands cannot be configured here");
                if unchanged {
                    tx.commit()?;
                    return Ok(());
                }
            }
        }
        tx.execute_rows(
            &format!(
                "INSERT INTO {table} ({key_cols}, data) VALUES ({keys}, ?{n})
                 ON CONFLICT({key_cols}) DO UPDATE SET data = excluded.data"
            ),
            params_from_iter(key_params.into_iter().chain(std::iter::once(json.into()))),
            1,
        )?;
        bump_config_version_conn(&tx)?;
        if bump_slash_registry {
            bump_slash_registry_version_conn(&tx)?;
        }
        tx.commit()?;
        Ok(())
    })
    .await
}

async fn delete_row(
    db: &Db,
    table: &'static str,
    key_cols: &'static str,
    key_params: Vec<Value>,
    bump_slash_registry: bool,
    expected: Option<ConfigurationWriteScope>,
) -> Result<()> {
    let guild_id = match key_params.first() {
        Some(Value::Integer(guild_id)) => *guild_id,
        _ => GLOBAL_SCOPE,
    };
    db.with_conn(move |conn| {
        let keys = key_params
            .iter()
            .enumerate()
            .map(|(i, _)| format!("?{}", i + 1))
            .collect::<Vec<_>>()
            .join(", ");
        let mut tx = conn.transaction_primary_write()?;
        verify_configuration_write(&tx, expected.as_ref(), guild_id)?;
        let editable = if bump_slash_registry {
            EDITABLE_COMMAND_ROW
        } else {
            "1"
        };
        let all_rows_editable: Option<bool> = tx.query_row(
            &format!("SELECT MIN({editable}) FROM {table} WHERE ({key_cols}) = ({keys})"),
            params_from_iter(key_params.clone()),
            |r| Ok(r.get(0)?),
        )?;
        match all_rows_editable {
            None => {
                tx.finish_read()?;
                return Ok(());
            }
            Some(false) => anyhow::bail!("system admin commands cannot be configured here"),
            Some(true) => {}
        }
        tx.prepare_reclaim()?;
        let n = tx.execute_reclaim(
            &format!("DELETE FROM {table} WHERE ({key_cols}) = ({keys})"),
            params_from_iter(key_params),
        )?;
        // No-op deletes must not bump versions — that forced cross-process
        // cache invalidation and slash re-sync sweeps for already-gone rows.
        if n > 0 {
            bump_config_version_reclaim_conn(&tx)?;
            if bump_slash_registry {
                bump_slash_version_reclaim_conn(&tx)?;
            }
        }
        tx.commit()?;
        Ok(())
    })
    .await
}

fn verify_configuration_write(
    conn: &impl SqlExecutor,
    expected: Option<&ConfigurationWriteScope>,
    guild_id: i64,
) -> Result<()> {
    if let Some(scope) = expected {
        scope.verify_conn(conn)
    } else if guild_id > 0 {
        super::guild_stores::refuse_fenced_write(conn, guild_id)
    } else {
        Ok(())
    }
}
// rules
// ---------------------------------------------------------------------------

/// Old writers cannot run the new save guard. Until the next bot bootstrap
/// repairs storage, readers expose the same replacement as that repair.
/// This does not write, inherit global guidance, or change pre-marker reads.
fn normalize_invite_description_for_read(id: &str, rule: &mut RuleDef, upgraded: bool) {
    if upgraded && id == "invite" && rule.description == crate::defaults::OLD_INVITE_DESCRIPTION {
        rule.description = crate::defaults::INVITE_DESCRIPTION.into();
    }
}

fn load_rule_rows_conn(
    conn: &impl SqlExecutor,
    guild_id: i64,
    id: Option<&str>,
) -> Result<Vec<(String, RuleDef)>> {
    // Read the marker and rows in one statement, also on remote connections.
    let mut sql = String::from(
        "SELECT rule_id, data, EXISTS(SELECT 1 FROM meta WHERE key = 'invite_description_v1')
         FROM rules WHERE guild_id = ?1",
    );
    let mut args: Vec<Value> = vec![guild_id.into()];
    if let Some(id) = id {
        sql.push_str(" AND rule_id = ?2");
        args.push(id.to_owned().into());
    }
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(args), |row| {
        Ok((
            row.get::<String>(0)?,
            row.get::<String>(1)?,
            row.get::<bool>(2)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (id, json, upgraded) = row?;
        let mut rule = read_json(&json, "rules")?;
        normalize_invite_description_for_read(&id, &mut rule, upgraded);
        if id == crate::onboarding_trap::RULE_ID {
            crate::onboarding_trap::normalize_role_id(&mut rule);
        }
        out.push((id, rule));
    }
    Ok(out)
}

pub async fn list_rules(db: &Db, guild_id: i64) -> Result<Vec<(String, RuleDef)>> {
    db.with_conn(move |conn| load_rule_rows_conn(conn, guild_id, None))
        .await
}

pub async fn get_rule(db: &Db, guild_id: i64, rule_id: &str) -> Result<Option<RuleDef>> {
    let id = rule_id.to_owned();
    db.with_conn(move |conn| {
        Ok(load_rule_rows_conn(conn, guild_id, Some(&id))?
            .into_iter()
            .next()
            .map(|(_, rule)| rule))
    })
    .await
}

pub async fn upsert_rule(db: &Db, guild_id: i64, rule_id: &str, rule: &RuleDef) -> Result<()> {
    crate::image_spam::validate_rule(rule_id, rule)?;
    upsert_rule_row(db, guild_id, rule_id, rule, None, false)
        .await
        .map(|_| ())
}

/// Check special built-in constraints and normalize obsolete shipped text.
fn rule_json_for_save_conn(
    conn: &impl SqlExecutor,
    guild_id: i64,
    id: &str,
    rule: &RuleDef,
) -> Result<String> {
    if id == crate::onboarding_trap::RULE_ID {
        crate::onboarding_trap::validate(guild_id, rule)?;
        let mut rule = rule.clone();
        crate::onboarding_trap::normalize_role_id(&mut rule);
        return Ok(serde_json::to_string(&rule)?);
    }
    if id == "invite"
        && rule.description == crate::defaults::OLD_INVITE_DESCRIPTION
        && (meta_string_conn(conn, "invite_description_v1")?.is_some()
            || conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM rules WHERE guild_id = ?1 AND rule_id = 'invite'
                 AND CASE WHEN json_valid(data) THEN json_extract(data, '$.description') END = ?2)",
                params![guild_id, crate::defaults::INVITE_DESCRIPTION],
                |r| Ok(r.get::<bool>(0)?),
            )?)
    {
        let mut stored: Option<String> = conn
            .query_row(
                "SELECT data FROM rules WHERE guild_id = ?1 AND rule_id = 'invite'",
                params![guild_id],
                |r| Ok(r.get(0)?),
            )
            .optional()?;
        if stored.is_none() && guild_id != GLOBAL_SCOPE {
            // A first guild override inherits its parent's description.
            stored = conn
                .query_row(
                    "SELECT data FROM rules WHERE guild_id = ?1 AND rule_id = 'invite'",
                    params![GLOBAL_SCOPE],
                    |r| Ok(r.get(0)?),
                )
                .optional()?;
        }
        let stored = stored
            .and_then(|json| serde_json::from_str::<RuleDef>(&json).ok())
            .filter(|saved| saved.description != crate::defaults::OLD_INVITE_DESCRIPTION);
        let mut rule = rule.clone();
        rule.description = stored
            .map(|saved| saved.description)
            .unwrap_or_else(|| crate::defaults::INVITE_DESCRIPTION.into());
        return Ok(serde_json::to_string(&rule)?);
    }
    Ok(serde_json::to_string(rule)?)
}

/// Compare an unchanged velocity limit with the effective source rule under
/// the writer lock. A server override takes precedence over the global row,
/// even when the override omits the limit and uses the built-in fallback.
fn validate_velocity_limit_conn(
    conn: &impl SqlExecutor,
    source_guild: i64,
    id: &str,
    rule: &mut RuleDef,
    replace_velocity_limit: bool,
) -> Result<()> {
    if id != "velocity" {
        return Ok(());
    }
    if replace_velocity_limit {
        anyhow::ensure!(
            rule.params.get("max_messages").is_some(),
            "max_messages is required when replacing the velocity limit"
        );
        return crate::image_spam::validate_velocity_limit(rule, None);
    }
    let stored: Option<String> = conn
        .query_row(
            "SELECT data FROM rules WHERE rule_id = 'velocity' AND guild_id IN (?1, ?2)
             ORDER BY guild_id = ?1 DESC LIMIT 1",
            params![source_guild, GLOBAL_SCOPE],
            |r| Ok(r.get(0)?),
        )
        .optional()?;
    let stored_limit = stored
        .and_then(|json| serde_json::from_str::<serde_json::Value>(&json).ok())
        .and_then(|row| row.get("params")?.get("max_messages").cloned());
    crate::image_spam::validate_velocity_limit(rule, stored_limit)
}

async fn upsert_rule_row(
    db: &Db,
    guild_id: i64,
    id: &str,
    rule: &RuleDef,
    expected: Option<ConfigurationWriteScope>,
    replace_velocity_limit: bool,
) -> Result<RuleDef> {
    let id = id.to_owned();
    let rule = rule.clone();
    db.with_conn(move |conn| {
        let tx = conn.transaction_immediate()?;
        verify_configuration_write(&tx, expected.as_ref(), guild_id)?;
        let mut rule = rule.clone();
        validate_velocity_limit_conn(&tx, guild_id, &id, &mut rule, replace_velocity_limit)?;
        let json = rule_json_for_save_conn(&tx, guild_id, &id, &rule)?;
        let saved = serde_json::from_str(&json)?;
        store_rule_conn(&tx, guild_id, &id, &json)?;
        tx.commit()?;
        Ok(saved)
    })
    .await
}

fn store_rule_conn(tx: &impl SqlExecutor, guild_id: i64, id: &str, json: &str) -> Result<()> {
    tx.execute_rows(
        "INSERT INTO rules (guild_id, rule_id, data) VALUES (?1, ?2, ?3)
         ON CONFLICT(guild_id, rule_id) DO UPDATE SET data = excluded.data",
        params![guild_id, id, json],
        1,
    )?;
    bump_config_version_conn(tx)?;
    Ok(())
}

fn effective_onboarding_trap_conn(tx: &impl SqlExecutor, guild_id: i64) -> Result<RuleDef> {
    use crate::onboarding_trap::RULE_ID;
    let stored: Option<String> = tx
        .query_row(
            "SELECT data FROM rules WHERE rule_id=?1 AND guild_id IN (?2, 0)
             ORDER BY guild_id DESC LIMIT 1",
            params![RULE_ID, guild_id],
            |row| Ok(row.get(0)?),
        )
        .optional()?;
    let mut rule = match stored {
        Some(json) => serde_json::from_str(&json)?,
        None => crate::defaults::rule(RULE_ID),
    };
    crate::onboarding_trap::normalize_role_id(&mut rule);
    Ok(rule)
}

/// Save the draft only if its effective rule still matches inside the writer
/// transaction. Dashboard and slash/prefix commands share this guard.
pub async fn compare_and_set_onboarding_trap(
    db: &Db,
    guild_id: i64,
    scope: Option<ConfigurationWriteScope>,
    expected: &RuleDef,
    replacement: &RuleDef,
) -> Result<RuleDef> {
    use crate::onboarding_trap::RULE_ID;
    anyhow::ensure!(guild_id > 0, "The onboarding trap is server-specific");
    let mut expected = expected.clone();
    crate::onboarding_trap::normalize_role_id(&mut expected);
    let replacement = replacement.clone();
    db.with_conn(move |conn| {
        let tx = conn.transaction_immediate()?;
        verify_configuration_write(&tx, scope.as_ref(), guild_id)?;
        let current = effective_onboarding_trap_conn(&tx, guild_id)?;
        anyhow::ensure!(
            serde_json::to_value(current)? == serde_json::to_value(expected)?,
            "The onboarding trap changed. Reload the rule and try again."
        );
        let json = rule_json_for_save_conn(&tx, guild_id, RULE_ID, &replacement)?;
        let saved = serde_json::from_str(&json)?;
        store_rule_conn(&tx, guild_id, RULE_ID, &json)?;
        tx.commit()?;
        Ok(saved)
    })
    .await
}

pub async fn delete_rule(db: &Db, guild_id: i64, rule_id: &str) -> Result<()> {
    delete_row(
        db,
        "rules",
        "guild_id, rule_id",
        vec![guild_id.into(), rule_id.to_string().into()],
        false,
        None,
    )
    .await
}

// ---------------------------------------------------------------------------
// commands
// ---------------------------------------------------------------------------

fn command_storage_key(name: &str) -> String {
    if crate::defaults::is_builtin_primary_command_name(name) {
        name.to_ascii_lowercase()
    } else {
        name.to_owned()
    }
}

// Reset also clears case variants accepted by older built-in writers. Custom
// command keys retain their exact-match semantics.
fn command_delete_keys(name: &str) -> &'static str {
    if crate::defaults::is_builtin_primary_command_name(name) {
        "guild_id, lower(name)"
    } else {
        "guild_id, name"
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BuiltinEnabledOverride {
    enabled: bool,
}

fn read_command_json(name: &str, raw: &str) -> Result<CommandDef> {
    let full = read_json(raw, "commands");
    if full.is_ok() {
        return full;
    }
    // Earlier toggle builds wrote compact overrides. Keep those rows readable.
    if let Ok(patch) = serde_json::from_str::<BuiltinEnabledOverride>(raw)
        && let Some(mut command) = crate::defaults::effective_builtin_command(name, None)
    {
        command.enabled = patch.enabled;
        command.builtin_override = true;
        return Ok(command);
    }
    full
}

fn command_query_key(name: &str) -> &'static str {
    if crate::defaults::is_builtin_primary_command_name(name) {
        "name COLLATE NOCASE"
    } else {
        "name"
    }
}

fn load_command_rows_conn(
    conn: &impl SqlExecutor,
    guild_id: i64,
    name: Option<&str>,
) -> Result<Vec<(String, CommandDef)>> {
    load_rows_conn_with(
        conn,
        guild_id,
        "commands",
        name.map_or("name", command_query_key),
        name,
        read_command_json,
    )
}

fn load_command_row_conn(
    conn: &impl SqlExecutor,
    guild_id: i64,
    name: &str,
) -> Result<Option<CommandDef>> {
    let rows = load_command_rows_conn(conn, guild_id, Some(name))?;
    let canonical = command_storage_key(name);
    // Raw reads preserve an explicitly requested old key. Otherwise use the
    // canonical writer key, with a stable fallback for earlier case variants.
    Ok(rows
        .iter()
        .find(|(key, _)| key == name)
        .or_else(|| rows.iter().find(|(key, _)| key == &canonical))
        .or_else(|| rows.iter().min_by_key(|(key, _)| key))
        .map(|(_, row)| row.clone()))
}

pub async fn list_commands(db: &Db, guild_id: i64) -> Result<Vec<(String, CommandDef)>> {
    db.with_conn(move |conn| load_command_rows_conn(conn, guild_id, None))
        .await
}

pub async fn get_command_row(db: &Db, guild_id: i64, name: &str) -> Result<Option<CommandDef>> {
    let name = name.to_owned();
    db.with_conn(move |conn| load_command_row_conn(conn, guild_id, &name))
        .await
}

pub async fn upsert_command(db: &Db, guild_id: i64, name: &str, cmd: &CommandDef) -> Result<()> {
    if let Some(error) = crate::defaults::command_persist_error(name, cmd, guild_id) {
        anyhow::bail!(error);
    }
    upsert_row(
        db,
        "commands",
        "guild_id, name",
        vec![guild_id.into(), command_storage_key(name).into()],
        crate::defaults::command_row_for_storage(name, cmd),
        true,
        None,
    )
    .await
}

pub async fn delete_command(db: &Db, guild_id: i64, name: &str) -> Result<()> {
    delete_row(
        db,
        "commands",
        command_delete_keys(name),
        vec![guild_id.into(), command_storage_key(name).into()],
        true,
        None,
    )
    .await
}

// ---------------------------------------------------------------------------
// templates
// ---------------------------------------------------------------------------

pub async fn list_templates(db: &Db, guild_id: i64) -> Result<Vec<(String, String)>> {
    db.with_conn(move |conn| list_templates_conn(conn, guild_id))
        .await
}

fn list_templates_conn(conn: &impl SqlExecutor, guild_id: i64) -> Result<Vec<(String, String)>> {
    let mut stmt =
        conn.prepare("SELECT event_type, template FROM templates WHERE guild_id = ?1")?;
    let rows = stmt.query_map(params![guild_id], |r| {
        Ok((r.get::<String>(0)?, r.get::<String>(1)?))
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

pub async fn upsert_template(db: &Db, guild_id: i64, event: &str, template: &str) -> Result<()> {
    upsert_template_inner(db, guild_id, event, template, None).await
}

async fn upsert_template_inner(
    db: &Db,
    guild_id: i64,
    event: &str,
    template: &str,
    expected: Option<ConfigurationWriteScope>,
) -> Result<()> {
    let (event, template) = (event.to_string(), template.to_string());
    db.with_conn(move |conn| {
        let tx = conn.transaction_immediate()?;
        verify_configuration_write(&tx, expected.as_ref(), guild_id)?;
        tx.execute_rows(
            "INSERT INTO templates (guild_id, event_type, template) VALUES (?1, ?2, ?3)
             ON CONFLICT(guild_id, event_type) DO UPDATE SET template = excluded.template",
            params![guild_id, event, template],
            1,
        )?;
        bump_config_version_conn(&tx)?;
        tx.commit()?;
        Ok(())
    })
    .await
}

pub async fn delete_template(db: &Db, guild_id: i64, event: &str) -> Result<()> {
    delete_row(
        db,
        "templates",
        "guild_id, event_type",
        vec![guild_id.into(), event.to_string().into()],
        false,
        None,
    )
    .await
}

pub async fn get_template_row(db: &Db, guild_id: i64, event: &str) -> Result<Option<String>> {
    let event = event.to_owned();
    db.with_conn(move |conn| get_template_row_conn(conn, guild_id, &event))
        .await
}

fn get_template_row_conn(
    conn: &impl SqlExecutor,
    guild_id: i64,
    event: &str,
) -> Result<Option<String>> {
    conn.query_row(
        "SELECT template FROM templates WHERE guild_id = ?1 AND event_type = ?2",
        params![guild_id, event],
        |r| Ok(r.get(0)?),
    )
    .optional()
}

// ---------------------------------------------------------------------------
// log channels
// ---------------------------------------------------------------------------

pub async fn list_log_channels(db: &Db, guild_id: i64) -> Result<Vec<(String, i64)>> {
    db.with_conn(move |conn| list_log_channels_conn(conn, guild_id))
        .await
}

fn list_log_channels_conn(conn: &impl SqlExecutor, guild_id: i64) -> Result<Vec<(String, i64)>> {
    let mut stmt = conn.prepare(
        "SELECT event_type, channel_id FROM log_channels
             WHERE guild_id = ?1 AND event_type != 'system'",
    )?;
    let rows = stmt.query_map(params![guild_id], |r| {
        Ok((r.get::<String>(0)?, r.get::<i64>(1)?))
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// Shared mapping/version semantics for direct writes and queued completion.
/// The caller owns the transaction and any queue state or supersession update.
pub(super) fn write_log_channel_conn(
    conn: &impl SqlExecutor,
    guild_id: i64,
    event: &str,
    channel_id: Option<i64>,
) -> Result<()> {
    anyhow::ensure!(
        event != crate::types::SYSTEM_LOG_EVENT,
        "system log channels require approval in System log channels"
    );
    let changed = if let Some(channel_id) = channel_id {
        conn.execute_rows(
            "INSERT INTO log_channels (guild_id, event_type, channel_id) VALUES (?1, ?2, ?3)
             ON CONFLICT(guild_id, event_type) DO UPDATE SET channel_id = excluded.channel_id",
            params![guild_id, event, channel_id],
            1,
        )?
    } else {
        conn.execute_reclaim(
            "DELETE FROM log_channels WHERE guild_id=?1 AND event_type=?2",
            params![guild_id, event],
        )?
    };
    if changed > 0 {
        bump_config_version_conn(conn)?;
    }
    Ok(())
}

pub async fn upsert_log_channel(
    db: &Db,
    guild_id: i64,
    event: &str,
    channel_id: i64,
) -> Result<()> {
    if channel_id <= 0 {
        anyhow::bail!("channel_id must be a positive Discord snowflake");
    }
    let event = event.to_string();
    db.with_conn(move |conn| {
        let tx = conn.transaction_immediate()?;
        super::guild_stores::refuse_fenced_write(&tx, guild_id)?;
        write_log_channel_conn(&tx, guild_id, &event, Some(channel_id))?;
        supersede_log_action(&tx, guild_id, &event)?;
        tx.commit()?;
        Ok(())
    })
    .await
}

pub async fn delete_log_channel(db: &Db, guild_id: i64, event: &str) -> Result<()> {
    let event = event.to_owned();
    db.with_conn(move |conn| {
        let tx = conn.transaction_immediate()?;
        super::guild_stores::refuse_fenced_write(&tx, guild_id)?;
        write_log_channel_conn(&tx, guild_id, &event, None)?;
        // A clear supersedes queued intent even when the mapping is absent.
        supersede_log_action(&tx, guild_id, &event)?;
        tx.commit()?;
        Ok(())
    })
    .await
}

// ---------------------------------------------------------------------------
// badwords
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Badword {
    pub id: i64,
    pub guild_id: i64,
    pub pattern: String,
    pub note: Option<String>,
}

/// API/UI view of a badword with compile status (legacy rows may be invalid).
#[derive(Debug, Clone, serde::Serialize)]
pub struct BadwordView {
    pub id: i64,
    #[serde(serialize_with = "crate::ids::ser_i64_str")]
    pub guild_id: i64,
    pub pattern: String,
    pub note: Option<String>,
    pub word: Option<String>,
    /// False when the pattern fails `compile_user_regex` — not enforced by the bot.
    pub valid: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Badword {
    /// Annotates compile status so the WebUI can flag legacy/invalid rows.
    pub fn with_status(&self) -> BadwordView {
        match crate::normalize::compile_user_regex(&self.pattern) {
            Ok(_) => BadwordView {
                id: self.id,
                guild_id: self.guild_id,
                pattern: self.pattern.clone(),
                note: self.note.clone(),
                word: crate::normalize::badword_literal(&self.pattern),
                valid: true,
                error: None,
            },
            Err(e) => BadwordView {
                id: self.id,
                guild_id: self.guild_id,
                pattern: self.pattern.clone(),
                note: self.note.clone(),
                word: crate::normalize::badword_literal(&self.pattern),
                valid: false,
                error: Some(e),
            },
        }
    }
}

pub async fn list_badwords(db: &Db, guild_id: i64) -> Result<Vec<Badword>> {
    db.with_conn(move |conn| list_badwords_conn(conn, guild_id))
        .await
}

fn list_badwords_conn(conn: &impl SqlExecutor, guild_id: i64) -> Result<Vec<Badword>> {
    let mut stmt = conn.prepare(
        "SELECT id, guild_id, pattern, note FROM badwords
         WHERE guild_id = ?1 OR guild_id = ?2 ORDER BY id",
    )?;
    let rows = stmt.query_map(params![guild_id, GLOBAL_SCOPE], |r| {
        Ok(Badword {
            id: r.get(0)?,
            guild_id: r.get(1)?,
            pattern: r.get(2)?,
            note: r.get(3)?,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

pub async fn add_badword(db: &Db, guild_id: i64, pattern: &str, note: Option<&str>) -> Result<i64> {
    add_badword_inner(db, guild_id, pattern, note, None).await
}

async fn add_badword_inner(
    db: &Db,
    guild_id: i64,
    pattern: &str,
    note: Option<&str>,
    expected: Option<ConfigurationWriteScope>,
) -> Result<i64> {
    // Single gate for every writer (API, future commands) — reject before INSERT.
    crate::normalize::compile_user_regex(pattern).map_err(|e| anyhow::anyhow!(e))?;
    let (pattern, note) = (pattern.to_string(), note.map(|s| s.to_string()));
    db.with_conn(move |conn| {
        let tx = conn.transaction_immediate()?;
        verify_configuration_write(&tx, expected.as_ref(), guild_id)?;
        tx.execute_rows(
            "INSERT INTO badwords (guild_id, pattern, note) VALUES (?1, ?2, ?3)",
            params![guild_id, pattern, note],
            1,
        )?;
        let id = tx.last_insert_rowid();
        bump_config_version_conn(&tx)?;
        tx.commit()?;
        Ok(id)
    })
    .await
}

/// Ordinary entry batches share one captured write and revision bump. Repeated
/// pastes reuse exact-scope canonical rows, including concurrent requests.
pub async fn add_enrolled_badwords(
    db: &Db,
    scope: ConfigurationWriteScope,
    words: &str,
    note: Option<&str>,
) -> Result<Vec<Badword>> {
    let patterns = crate::normalize::badword_patterns(words).map_err(|e| anyhow::anyhow!(e))?;
    let guild_id = scope.guild_id();
    let note = note.map(str::to_owned);
    db.with_conn(move |conn| {
        let tx = conn.transaction_immediate()?;
        verify_configuration_write(&tx, Some(&scope), guild_id)?;
        // Remote interactive transactions have a short lifetime, so the whole
        // batch uses set-based lookup and insertion instead of per-entry requests.
        let mut saved = canonical_badwords_conn(&tx, guild_id, &patterns)?;
        let missing = patterns
            .iter()
            .filter(|pattern| !saved.contains_key(*pattern))
            .collect::<Vec<_>>();
        if !missing.is_empty() {
            let values = (0..missing.len())
                .map(|i| {
                    let n = i * 3 + 1;
                    format!("(?{n}, ?{}, ?{})", n + 1, n + 2)
                })
                .collect::<Vec<_>>()
                .join(", ");
            let mut args = Vec::with_capacity(missing.len() * 3);
            for pattern in &missing {
                args.push(Value::Integer(guild_id));
                args.push(Value::Text((*pattern).clone()));
                args.push(note.clone().map(Value::Text).unwrap_or(Value::Null));
            }
            tx.execute_insert_batch(
                &format!("INSERT INTO badwords (guild_id, pattern, note) VALUES {values}"),
                params_from_iter(args),
                missing.len() as u64,
            )?;
            let inserted = missing.into_iter().cloned().collect::<Vec<_>>();
            saved.extend(canonical_badwords_conn(&tx, guild_id, &inserted)?);
            bump_config_version_conn(&tx)?;
        }
        let rows = patterns
            .into_iter()
            .map(|pattern| {
                let (id, note) = saved
                    .remove(&pattern)
                    .ok_or_else(|| anyhow::anyhow!("badword batch row missing after insert"))?;
                Ok(Badword {
                    id,
                    guild_id,
                    pattern,
                    note,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        tx.commit()?;
        Ok(rows)
    })
    .await
}

/// Lowest-id exact-scope row for each pattern, read in one statement.
fn canonical_badwords_conn(
    conn: &impl SqlExecutor,
    guild_id: i64,
    patterns: &[String],
) -> Result<std::collections::HashMap<String, (i64, Option<String>)>> {
    let placeholders = (0..patterns.len())
        .map(|i| format!("?{}", i + 2))
        .collect::<Vec<_>>()
        .join(", ");
    let mut stmt = conn.prepare(&format!(
        "SELECT b.pattern, b.id, b.note FROM badwords b
         WHERE b.guild_id = ?1 AND b.pattern IN ({placeholders})
           AND b.id = (SELECT MIN(id) FROM badwords
                       WHERE guild_id = ?1 AND pattern = b.pattern)"
    ))?;
    let mut args = Vec::with_capacity(patterns.len() + 1);
    args.push(Value::Integer(guild_id));
    args.extend(patterns.iter().cloned().map(Value::Text));
    let rows = stmt.query_map(params_from_iter(args), |row| {
        Ok((
            row.get::<String>(0)?,
            (row.get::<i64>(1)?, row.get::<Option<String>>(2)?),
        ))
    })?;
    rows.collect()
}

/// Authoritative lookup used to authorize a following mutation. Ordinary
/// replica reads can legitimately lag a just-committed add.
pub async fn get_badword_primary(db: &Db, id: i64) -> Result<Option<Badword>> {
    db.with_conn(move |conn| {
        let tx = conn.transaction_primary_snapshot()?;
        let word = tx
            .query_row(
                "SELECT id, guild_id, pattern, note FROM badwords WHERE id = ?1",
                params![id],
                |r| {
                    Ok(Badword {
                        id: r.get(0)?,
                        guild_id: r.get(1)?,
                        pattern: r.get(2)?,
                        note: r.get(3)?,
                    })
                },
            )
            .optional()?;
        tx.finish_read()?;
        Ok(word)
    })
    .await
}

/// Deletes a badword only when `id` belongs to the exact `guild_id` scope.
/// Callers that want to delete a global row must pass `GLOBAL_SCOPE` and
/// enforce owner auth at the API layer.
pub async fn delete_badword(db: &Db, id: i64, guild_id: i64) -> Result<()> {
    delete_badword_inner(db, id, guild_id, None).await
}

async fn delete_badword_inner(
    db: &Db,
    id: i64,
    guild_id: i64,
    expected: Option<ConfigurationWriteScope>,
) -> Result<()> {
    db.with_conn(move |conn| {
        let mut tx = conn.transaction_primary_write()?;
        verify_configuration_write(&tx, expected.as_ref(), guild_id)?;
        let exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM badwords WHERE id=?1 AND guild_id=?2)",
            params![id, guild_id],
            |r| Ok(r.get(0)?),
        )?;
        if !exists {
            tx.finish_read()?;
            anyhow::bail!("badword not found");
        }
        tx.prepare_reclaim()?;
        let n = tx.execute_reclaim(
            "DELETE FROM badwords WHERE id = ?1 AND guild_id = ?2",
            params![id, guild_id],
        )?;
        if n == 0 {
            // Same public wording as API denials — never leak guild/scope detail.
            anyhow::bail!("badword not found");
        }
        bump_config_version_reclaim_conn(&tx)?;
        tx.commit()?;
        Ok(())
    })
    .await
}

/// Result of `copy_guild_config` — sections applied plus patterns skipped.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct CopyResult {
    pub copied: Vec<&'static str>,
    /// Invalid/legacy badword patterns omitted from the destination replacement set.
    /// Only set when the badwords section succeeded (validated replace committed).
    pub skipped_badwords: usize,
    /// True when logchannels were requested but skipped because Discord channel
    /// IDs are not portable across guilds (or to/from global scope).
    pub skipped_logchannels: bool,
}

/// One validated badword row ready to insert (pattern + optional note).
type BadwordReplacement = (String, Option<String>);

/// Builds the enforceable replacement set for a badwords copy.
///
/// Contract (validate-then-replace — never DELETE-then-filter):
/// - Empty source → empty replacement (intentional clear of destination).
/// - Source has rows but none compile → `Err` (caller must leave destination untouched).
/// - Otherwise → only patterns that pass `compile_user_regex`.
fn prepare_badword_replacement(
    rows: Vec<BadwordReplacement>,
) -> Result<(Vec<BadwordReplacement>, usize)> {
    let source_count = rows.len();
    let mut valid = Vec::with_capacity(source_count);
    let mut skipped = 0usize;
    for (pattern, note) in rows {
        if let Err(e) = crate::normalize::compile_user_regex(&pattern) {
            tracing::warn!("copy_guild_config: rejecting badword `{pattern}`: {e}");
            skipped += 1;
            continue;
        }
        valid.push((pattern, note));
    }
    if source_count > 0 && valid.is_empty() {
        anyhow::bail!(
            "badwords copy refused: {skipped} source pattern(s) failed validation and none \
             were enforceable; destination left unchanged. Fix or delete invalid patterns \
             on the source server first."
        );
    }
    Ok((valid, skipped))
}

/// Validates a rules copy before the destination is cleared.
///
/// Custom rows use the same create admission as an upsert: global scope is
/// rejected, the per-guild cap applies to the replacement set, and each new
/// custom rule is stored dry-run.
fn prepare_copied_rules(dst: i64, rows: Vec<(String, RuleDef)>) -> Result<Vec<(String, RuleDef)>> {
    let mut replacement = Vec::with_capacity(rows.len());
    let mut custom = 0usize;
    for (id, mut rule) in rows {
        crate::image_spam::validate_rule(&id, &rule)?;
        if id == crate::onboarding_trap::RULE_ID {
            // These roles belong to the source server and must be picked again.
            rule.enabled = false;
            if let Some(role) = rule.params.get_mut("role_id") {
                *role = serde_json::Value::Null;
            }
            if let Some(params) = rule.params.as_object_mut() {
                params.remove("remove_role_ids");
            }
            crate::onboarding_trap::validate(dst, &rule)?;
        }
        if crate::custom_rules::is_custom_id(&id) {
            custom += 1;
            if crate::custom_rules::requires_include_channels(&rule) {
                rule.enabled = false;
                rule.include_channels.clear();
            }
            replacement.push((
                id.clone(),
                crate::custom_rules::custom_rule_for_create(dst, &id, rule)?,
            ));
        } else {
            replacement.push((id, rule));
        }
    }
    crate::custom_rules::ensure_room_for_new_custom_rules(0, custom)?;
    Ok(replacement)
}

// The caller keeps validation, deletion and these budgeted inserts in one transaction.
pub(super) fn insert_copied_rules(
    dst: i64,
    replacement: &[(String, RuleDef)],
    mut execute: impl FnMut(&str, Vec<Value>, u64) -> Result<usize>,
) -> Result<()> {
    // Match the badword-copy batch size to bound parameters and remote requests.
    for chunk in replacement.chunks(100) {
        let values = (0..chunk.len())
            .map(|i| {
                let n = i * 3 + 1;
                format!("(?{n}, ?{}, ?{})", n + 1, n + 2)
            })
            .collect::<Vec<_>>()
            .join(", ");
        let mut args = Vec::with_capacity(chunk.len() * 3);
        for (id, rule) in chunk {
            args.push(Value::Integer(dst));
            args.push(Value::Text(id.clone()));
            args.push(Value::Text(serde_json::to_string(rule)?));
        }
        execute(
            &format!("INSERT INTO rules (guild_id, rule_id, data) VALUES {values}"),
            args,
            chunk.len() as u64,
        )?;
    }
    Ok(())
}

fn section_wanted(sections: &[String], name: &str) -> bool {
    sections.iter().any(|s| s == name || s == "all")
}

/// Validate structural copy refusal conditions before changing rows. Any
/// data-dependent validation stays inside the same primary write snapshot.
fn validate_copy_sections(src: i64, dst: i64, sections: &[String]) -> Result<()> {
    if section_wanted(sections, "logchannels") && src != dst {
        let only_logchannels = sections.iter().all(|s| s == "logchannels");
        if only_logchannels {
            anyhow::bail!(
                "log channel IDs are server-specific and cannot be copied \
                 between servers; set them on the destination after copying \
                 other sections"
            );
        }
    }
    Ok(())
}

/// Copies selected config sections from `src` to `dst` in one transaction
/// with a single `config_version` bump (avoids mid-copy cache snapshots).
///
/// Validates refusal conditions inside the primary write snapshot so replica
/// lag cannot falsely reject a copy and a concurrent source change cannot skip
/// validation.
///
/// Badwords use validate-then-atomic-replace: the destination is only cleared
/// after a usable replacement set is prepared. If every source pattern fails
/// validation, the whole transaction fails and destination badwords are preserved.
pub async fn copy_guild_config(
    db: &Db,
    src: i64,
    dst: i64,
    sections: Vec<String>,
) -> Result<CopyResult> {
    copy_guild_config_inner(db, src, dst, sections, None).await
}

/// Both scopes are checked inside the same primary write transaction as the copy.
pub async fn copy_enrolled_guild_config(
    db: &Db,
    source: ConfigurationScope,
    destination: ConfigurationScope,
    sections: Vec<String>,
) -> Result<CopyResult> {
    copy_guild_config_inner(
        db,
        source.guild_id(),
        destination.guild_id(),
        sections,
        Some((source, destination)),
    )
    .await
}

async fn copy_guild_config_inner(
    db: &Db,
    src: i64,
    dst: i64,
    sections: Vec<String>,
    expected: Option<(ConfigurationScope, ConfigurationScope)>,
) -> Result<CopyResult> {
    let write_guard = Arc::clone(&db.settings_write_lock).lock_owned().await;
    db.with_conn(move |conn| {
        let _write_guard = write_guard;
        let tx = conn.transaction_immediate()?;
        if let Some((source, destination)) = &expected {
            source.verify_conn(&tx)?;
            destination.verify_conn(&tx)?;
        }
        verify_configuration_write(&tx, None, dst)?;

        let defaults = terminal_defaults_conn(&tx)?;
        // Always re-validate in the same primary snapshot as the write.
        validate_copy_sections(src, dst, &sections)?;
        let mut result = CopyResult::default();
        let wants = |name: &str| section_wanted(&sections, name);
        let copied_settings = wants("settings");

        if copied_settings {
            // Copy the source's explicit override, then normalize against the
            // *destination* parent so inherited fields are not re-pinned.
            // Do not use heal_settings_override: that ensure_guild-blob clear
            // is migrate-only. Writers (patch / copy) preserve intentional
            // hardcoded-default pins when they differ from the parent.
            let src_ov = read_settings_override_conn(&tx, src)?;
            let dst_parent = parent_settings_conn(&tx, dst, &defaults)?;
            let to_write = match src_ov {
                Some(ov) if !ov.is_empty() => {
                    normalize_settings_override_against_parent(&ov, &dst_parent)
                }
                _ => GuildSettingsOverride::default(),
            };
            let to_write = normalize_settings_override_for_scope(dst, to_write);
            let effective_nickname = to_write.bot_name.as_deref().unwrap_or(&dst_parent.bot_name);
            validate_discord_nickname(effective_nickname)?;
            write_settings_override_conn(&tx, dst, &to_write)?;
            if dst != GLOBAL_SCOPE {
                enqueue_nickname_reconcile_conn(&tx, dst)?;
            }
            result.copied.push("settings");
        }

        if wants("rules") {
            // Copy stored source text so OLD still reaches the destination save
            // guard, which may need to preserve the destination's custom guidance.
            let rows = load_rows_conn::<RuleDef>(&tx, src, "rules", "rule_id", None)?;
            if src != dst {
                let mut replacement = prepare_copied_rules(dst, rows)?;
                // Normalize before deletion so the save guard can retain the
                // target's stored description, under this same writer lock.
                for (id, rule) in &mut replacement {
                    if id == "invite" {
                        *rule =
                            serde_json::from_str(&rule_json_for_save_conn(&tx, dst, id, rule)?)?;
                    }
                }
                tx.execute_reclaim("DELETE FROM rules WHERE guild_id = ?1", params![dst])?;
                insert_copied_rules(dst, &replacement, |sql, args, rows| {
                    tx.execute_insert_batch(sql, params_from_iter(args), rows)
                })?;
            } else {
                for (id, rule) in &rows {
                    crate::image_spam::validate_rule(id, rule)?;
                }
            }
            result.copied.push("rules");
        }

        if wants("badwords") {
            const MAX_COPY_BADWORDS: usize = 1_000;
            let mut stmt =
                tx.prepare("SELECT pattern, note FROM badwords WHERE guild_id = ?1 LIMIT 1001")?;
            let rows: Vec<(String, Option<String>)> = stmt
                .query_map(params![src], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<std::result::Result<_, _>>()?;
            drop(stmt);
            if rows.len() > MAX_COPY_BADWORDS {
                anyhow::bail!("badword copy is limited to {MAX_COPY_BADWORDS} rows per operation");
            }

            // Validate BEFORE touching destination — DELETE-then-filter wiped
            // dest when every source pattern was invalid (recurring review bug).
            let (replacement, skipped) = prepare_badword_replacement(rows)?;
            result.skipped_badwords = skipped;

            if src != dst {
                tx.execute_reclaim("DELETE FROM badwords WHERE guild_id = ?1", params![dst])?;
                // Keep remote round trips bounded: validated rows are inserted
                // in parameterized batches rather than one request per row.
                for chunk in replacement.chunks(100) {
                    let values = (0..chunk.len())
                        .map(|i| {
                            let n = i * 3 + 1;
                            format!("(?{n}, ?{}, ?{})", n + 1, n + 2)
                        })
                        .collect::<Vec<_>>()
                        .join(", ");
                    let mut args = Vec::with_capacity(chunk.len() * 3);
                    for (pattern, note) in chunk {
                        args.push(Value::Integer(dst));
                        args.push(Value::Text(pattern.clone()));
                        args.push(note.clone().map(Value::Text).unwrap_or(Value::Null));
                    }
                    tx.execute_rows(
                        &format!("INSERT INTO badwords (guild_id, pattern, note) VALUES {values}"),
                        params_from_iter(args),
                        chunk.len() as u64,
                    )?;
                }
            }
            tracing::debug!(
                "copy_guild_config badwords src={src} dst={dst}: inserted={} skipped={skipped}",
                replacement.len()
            );
            result.copied.push("badwords");
        }

        if wants("commands") {
            if src != dst {
                // Existing stats behavior may be present under a legacy custom name.
                // Leave such a destination row in place and do not copy it elsewhere.
                tx.execute_reclaim(
                    &format!("DELETE FROM commands WHERE guild_id = ?1 AND {EDITABLE_COMMAND_ROW}"),
                    params![dst],
                )?;
                // Built-in overrides are per server (#623): a global built-in row is a
                // shipped seed, never a server override, and the global scope takes none.
                let builtin_filter = if src == GLOBAL_SCOPE || dst == GLOBAL_SCOPE {
                    let names: Vec<String> = crate::defaults::default_commands()
                        .iter()
                        .filter(|cmd| {
                            cmd.name
                                .bytes()
                                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
                        })
                        .map(|cmd| format!("'{}'", cmd.name))
                        .collect();
                    format!(" AND lower(name) NOT IN ({})", names.join(", "))
                } else {
                    String::new()
                };
                // Granted roles belong to one server; the global scope takes none.
                let data = if dst == GLOBAL_SCOPE {
                    "CASE WHEN json_valid(data) THEN json_remove(data, '$.grant_roles') ELSE data END"
                } else {
                    "data"
                };
                tx.execute_copy(
                    &format!(
                        "INSERT INTO commands (guild_id, name, data)
                     SELECT ?1, name, {data} FROM commands AS source
                     WHERE guild_id = ?2{builtin_filter} AND {EDITABLE_COMMAND_ROW}
                       AND NOT EXISTS(SELECT 1 FROM commands AS kept
                                      WHERE kept.guild_id = ?1 AND kept.name = source.name)"
                    ),
                    dst,
                    src,
                    "commands",
                    "name",
                    "data",
                )?;
            }
            result.copied.push("commands");
        }

        if wants("templates") {
            if src != dst {
                tx.execute_reclaim("DELETE FROM templates WHERE guild_id = ?1", params![dst])?;
                tx.execute_copy(
                    "INSERT INTO templates (guild_id, event_type, template)
                     SELECT ?1, event_type, template FROM templates WHERE guild_id = ?2",
                    dst,
                    src,
                    "templates",
                    "event_type",
                    "template",
                )?;
            }
            result.copied.push("templates");
        }

        if wants("logchannels") {
            // Discord channel snowflakes are guild-scoped. Copying them to
            // another guild (or into/out of global) routes events to invalid
            // or foreign channels. Skip rather than silently misconfigure.
            if src == dst {
                tracing::debug!(
                    "copy_guild_config: no-op logchannels src=dst={src} \
                     (channels already belong to this server)"
                );
                // Do not report as copied — nothing changed.
            } else {
                tracing::warn!(
                    "copy_guild_config: skipping logchannels src={src} dst={dst} \
                     (channel IDs are not portable across Discord servers)"
                );
                result.skipped_logchannels = true;
                // Hard refuse already handled in preflight for logchannels-only.
            }
        }

        if !result.copied.is_empty() {
            bump_config_version_conn(&tx)?;
            if result.copied.contains(&"commands") {
                bump_slash_registry_version_conn(&tx)?;
            }
        }
        if copied_settings {
            invalidate_settings_heal_checksum_conn(&tx)?;
        }
        tx.commit()?;
        Ok(result)
    })
    .await
}

// ---------------------------------------------------------------------------
// full guild config (all scopes resolved) — used by the in-memory config cache
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct ConfigParts {
    pub settings: GuildSettings,
    pub rules: std::collections::HashMap<String, RuleDef>,
    /// Matchers produced when validating the custom rows in `rules`.
    pub custom_patterns: std::collections::HashMap<String, regex::Regex>,
    pub commands: std::collections::HashMap<String, CommandDef>,
    pub templates: std::collections::HashMap<String, String>,
    pub log_channels: std::collections::HashMap<String, i64>,
    pub log_filters: std::collections::HashMap<String, LogFilter>,
    pub badwords: Vec<String>,
    pub known_bad_images: Vec<KnownBadImage>,
    pub known_spam: Vec<crate::known_spam::Entry>,
}

/// Raw and effective data needed by one WebUI config response. Every field is
/// read in the same versioned transaction so the UI cannot combine replica
/// snapshots from different points in time.
pub struct WebConfigSnapshot {
    pub version: u64,
    pub revision: String,
    pub settings: SettingsWebBundle,
    pub nickname_reconcile: Option<NicknameReconcileStatus>,
    pub guild_rules: std::collections::HashMap<String, RuleDef>,
    pub global_rules: std::collections::HashMap<String, RuleDef>,
    pub badwords: Vec<Badword>,
    pub known_bad_images: Vec<KnownBadImage>,
    pub known_spam: Vec<crate::known_spam::Entry>,
    pub guild_commands: std::collections::HashMap<String, CommandDef>,
    pub global_commands: std::collections::HashMap<String, CommandDef>,
    pub guild_templates: std::collections::HashMap<String, String>,
    pub global_templates: std::collections::HashMap<String, String>,
    pub guild_log_channels: std::collections::HashMap<String, i64>,
    pub guild_log_filters: std::collections::HashMap<String, LogFilter>,
    /// Missing global velocity rows resolve to dry-run after the upgrade.
    pub velocity_default_dry_run: bool,
}

/// One Hrana statement for every configuration collection in a snapshot.
/// Bunny Database / Turso closes interactive transactions after a few seconds;
/// the previous per-table prepare+query loop exceeded that on Magic Containers.
const CONFIGURATION_SNAPSHOT_SQL: &str = r#"
SELECT
  (SELECT value FROM meta WHERE key = 'config_version'),
  (SELECT value FROM meta WHERE key = 'slash_registry_version'),
  (SELECT value FROM meta WHERE key = 'config_revision'),
  (SELECT value FROM meta WHERE key = 'slash_registry_revision'),
  (SELECT value FROM meta WHERE key = 'settings_terminal_defaults'),
  (SELECT settings FROM guild_settings WHERE guild_id = ?2),
  (SELECT settings FROM guild_settings WHERE guild_id = ?1),
  (SELECT json_group_object(rule_id, data) FROM rules WHERE guild_id = ?1),
  (SELECT json_group_object(rule_id, data) FROM rules WHERE guild_id = ?2),
  (SELECT json_group_object(name, data) FROM commands WHERE guild_id = ?1),
  (SELECT json_group_object(name, data) FROM commands WHERE guild_id = ?2),
  (SELECT json_group_object(event_type, template) FROM templates WHERE guild_id = ?1),
  (SELECT json_group_object(event_type, template) FROM templates WHERE guild_id = ?2),
  (SELECT json_group_object(event_type, channel_id) FROM log_channels WHERE guild_id = ?1 AND event_type != 'system'),
  (SELECT json_group_array(json_object(
        'id', id,
        'guild_id', guild_id,
        'pattern', pattern,
        'note', note
     ))
     FROM (SELECT id, guild_id, pattern, note FROM badwords
           WHERE guild_id = ?1 OR guild_id = ?2 ORDER BY id)),
  (SELECT state FROM nickname_reconcile WHERE guild_id = ?1),
  (SELECT attempt_count FROM nickname_reconcile WHERE guild_id = ?1),
  (SELECT next_attempt_at FROM nickname_reconcile WHERE guild_id = ?1),
  (SELECT last_error_code FROM nickname_reconcile WHERE guild_id = ?1),
  (SELECT last_error FROM nickname_reconcile WHERE guild_id = ?1),
  (SELECT last_error_at FROM nickname_reconcile WHERE guild_id = ?1)
  ,(SELECT json_group_object(event_type, data) FROM log_filters WHERE guild_id = ?1)
  ,(SELECT json_group_array(json_object('hash', hash, 'added_at', added_at,
        'added_via', added_via, 'actor', actor, 'note', note))
     FROM (SELECT hash, added_at, added_via, actor, note FROM known_bad_images
           WHERE guild_id = ?1 ORDER BY hash LIMIT 1024))
  ,(SELECT json_group_array(json_object('id',id,'guild_id',guild_id,'kind',kind,'value',value,'note',note))
     FROM (SELECT id,guild_id,kind,value,note FROM known_spam
           WHERE guild_id = ?1 OR guild_id = ?2 ORDER BY id LIMIT 2048))
  ,EXISTS(SELECT 1 FROM meta WHERE key = 'invite_description_v1')
  ,EXISTS(SELECT 1 FROM meta WHERE key = 'velocity_default_dry_run')
WHERE ?3 IS NULL
   OR (SELECT value FROM meta WHERE key = 'config_version') IS NOT ?3
   OR (SELECT value FROM meta WHERE key = 'config_revision') IS NOT ?4
   OR EXISTS(SELECT 1 FROM meta WHERE key = 'invite_description_v1') IS NOT ?5
   OR EXISTS(SELECT 1 FROM meta WHERE key = 'velocity_default_dry_run') IS NOT ?6
"#;

struct ConfigurationSnapshotRows {
    versions: VersionState,
    stored_config_version: Option<String>,
    invite_description_upgraded: bool,
    defaults: GuildSettings,
    guild_settings_raw: Option<String>,
    global_settings_raw: Option<String>,
    guild_rules: std::collections::HashMap<String, RuleDef>,
    global_rules: std::collections::HashMap<String, RuleDef>,
    guild_commands: std::collections::HashMap<String, CommandDef>,
    global_commands: std::collections::HashMap<String, CommandDef>,
    guild_templates: std::collections::HashMap<String, String>,
    global_templates: std::collections::HashMap<String, String>,
    guild_log_channels: std::collections::HashMap<String, i64>,
    guild_log_filters: std::collections::HashMap<String, LogFilter>,
    badwords: Vec<Badword>,
    known_bad_images: Vec<KnownBadImage>,
    known_spam: Vec<crate::known_spam::Entry>,
    nickname_reconcile: Option<NicknameReconcileStatus>,
    velocity_default_dry_run: bool,
}

fn parse_meta_version(raw: Option<&str>) -> u64 {
    raw.unwrap_or("0").parse().unwrap_or(0)
}

fn json_agg_text(raw: Option<String>, empty: &str) -> String {
    match raw {
        Some(value) if !value.is_empty() && value != "null" => value,
        _ => empty.to_owned(),
    }
}

fn parse_json_encoded_map<T: DeserializeOwned>(
    raw: Option<String>,
    what: &str,
) -> Result<std::collections::HashMap<String, T>> {
    parse_json_encoded_map_with(raw, what, |_, value| read_json(value, what))
}

fn parse_json_encoded_map_with<T>(
    raw: Option<String>,
    what: &str,
    parse: impl Fn(&str, &str) -> Result<T>,
) -> Result<std::collections::HashMap<String, T>> {
    let encoded: std::collections::HashMap<String, String> =
        serde_json::from_str(&json_agg_text(raw, "{}"))
            .with_context(|| format!("corrupt JSON object in {what}"))?;
    let mut out = std::collections::HashMap::new();
    for (key, value) in encoded {
        let parsed = parse(&key, &value)?;
        out.insert(key, parsed);
    }
    Ok(out)
}

fn parse_json_map<T: DeserializeOwned>(
    raw: Option<String>,
    what: &str,
) -> Result<std::collections::HashMap<String, T>> {
    serde_json::from_str(&json_agg_text(raw, "{}"))
        .with_context(|| format!("corrupt JSON object in {what}"))
}

fn parse_json_vec<T: DeserializeOwned>(raw: Option<String>, what: &str) -> Result<Vec<T>> {
    serde_json::from_str(&json_agg_text(raw, "[]"))
        .with_context(|| format!("corrupt JSON array in {what}"))
}

fn settings_override_from_raw(guild_id: i64, raw: Option<String>) -> Option<GuildSettingsOverride> {
    raw.as_deref()
        .and_then(|json| parse_settings_override_json(guild_id, json))
}

fn load_configuration_snapshot_conn(
    conn: &impl SqlExecutor,
    guild_id: i64,
) -> Result<ConfigurationSnapshotRows> {
    query_configuration_snapshot_conn(conn, guild_id, None)?
        .context("configuration snapshot returned no rows")
}

fn query_configuration_snapshot_conn(
    conn: &impl SqlExecutor,
    guild_id: i64,
    previous: Option<&BotConfigProof>,
) -> Result<Option<ConfigurationSnapshotRows>> {
    // With a matching proof the WHERE clause filters the only row before
    // SQLite evaluates any result columns, including collection subqueries.
    conn.query_row(
        CONFIGURATION_SNAPSHOT_SQL,
        params![
            guild_id,
            GLOBAL_SCOPE,
            previous.map(|proof| proof.stored_version.as_str()),
            previous.map(|proof| proof.revision.as_str()),
            previous.map(|proof| proof.invite_description_upgraded),
            previous.map(|proof| proof.velocity_default_dry_run),
        ],
        |row| {
            let stored_config_version: Option<String> = row.get(0)?;
            let config = parse_meta_version(stored_config_version.as_deref());
            let slash = parse_meta_version(row.get::<Option<String>>(1)?.as_deref());
            let config_revision = row
                .get::<Option<String>>(2)?
                .unwrap_or_else(|| format!("legacy:{config}"));
            let slash_revision = row
                .get::<Option<String>>(3)?
                .unwrap_or_else(|| format!("legacy:{slash}"));
            let defaults_raw: Option<String> = row.get(4)?;
            let defaults =
                terminal_defaults_from_json(defaults_raw.as_deref().ok_or_else(|| {
                    anyhow::anyhow!(
                        "meta.settings_terminal_defaults is missing; start jmodguard-bot first"
                    )
                })?)?;
            let global_settings_raw: Option<String> = row.get(5)?;
            let guild_settings_raw: Option<String> = row.get(6)?;
            let nick_state: Option<String> = row.get(15)?;
            let nickname_reconcile = match nick_state {
                Some(state) if guild_id != GLOBAL_SCOPE => Some(NicknameReconcileStatus {
                    state: NicknameReconcileState::from_storage(state),
                    attempt_count: row.get::<Option<i64>>(16)?.unwrap_or(0) as u32,
                    next_attempt_at: row.get::<Option<i64>>(17)?.unwrap_or(0),
                    last_error_code: row.get(18)?,
                    last_error: row.get(19)?,
                    last_error_at: row.get(20)?,
                }),
                _ => None,
            };
            let upgraded = row.get::<bool>(24)?;
            let mut guild_rules = parse_json_encoded_map(row.get(7)?, "rules")?;
            let mut global_rules = parse_json_encoded_map(row.get(8)?, "rules")?;
            for rules in [&mut guild_rules, &mut global_rules] {
                if let Some(invite) = rules.get_mut("invite") {
                    normalize_invite_description_for_read("invite", invite, upgraded);
                }
                if let Some(trap) = rules.get_mut(crate::onboarding_trap::RULE_ID) {
                    crate::onboarding_trap::normalize_role_id(trap);
                }
            }
            Ok(ConfigurationSnapshotRows {
                versions: VersionState {
                    config,
                    slash,
                    config_revision,
                    slash_revision,
                },
                stored_config_version,
                invite_description_upgraded: upgraded,
                defaults,
                guild_settings_raw,
                global_settings_raw,
                guild_rules,
                global_rules,
                guild_commands: parse_json_encoded_map_with(
                    row.get(9)?,
                    "commands",
                    read_command_json,
                )?,
                global_commands: parse_json_encoded_map_with(
                    row.get(10)?,
                    "commands",
                    read_command_json,
                )?,
                guild_templates: parse_json_map(row.get(11)?, "templates")?,
                global_templates: parse_json_map(row.get(12)?, "templates")?,
                guild_log_channels: parse_json_map(row.get(13)?, "log_channels")?,
                guild_log_filters: parse_json_encoded_map(row.get(21)?, "log_filters")?,
                badwords: parse_json_vec(row.get(14)?, "badwords")?,
                known_bad_images: safe_known_bad_rows(parse_json_vec(
                    row.get(22)?,
                    "known_bad_images",
                )?),
                known_spam: parse_json_vec(row.get(23)?, "known_spam")?,
                nickname_reconcile,
                velocity_default_dry_run: row.get::<bool>(25)?,
            })
        },
    )
    .optional()
}

impl ConfigurationSnapshotRows {
    fn settings_bundle(&self, guild_id: i64) -> SettingsWebBundle {
        let global_override =
            settings_override_from_raw(GLOBAL_SCOPE, self.global_settings_raw.clone());
        let global_settings = resolve_settings(&None, &global_override, &self.defaults);
        let (settings_override, settings) = if guild_id == GLOBAL_SCOPE {
            (global_override.clone(), global_settings.clone())
        } else {
            let guild_override =
                settings_override_from_raw(guild_id, self.guild_settings_raw.clone());
            let settings = resolve_settings(&guild_override, &global_override, &self.defaults);
            (guild_override, settings)
        };
        SettingsWebBundle {
            settings,
            settings_override,
            global_settings,
            global_settings_override: global_override,
        }
    }

    fn into_web_snapshot(self, guild_id: i64) -> WebConfigSnapshot {
        let settings = self.settings_bundle(guild_id);
        WebConfigSnapshot {
            version: self.versions.config,
            revision: self.versions.config_revision,
            settings,
            nickname_reconcile: self.nickname_reconcile,
            guild_rules: self.guild_rules,
            global_rules: self.global_rules,
            badwords: self.badwords,
            known_bad_images: self.known_bad_images,
            known_spam: self.known_spam,
            guild_commands: self.guild_commands,
            global_commands: self.global_commands,
            guild_templates: self.guild_templates,
            global_templates: self.global_templates,
            guild_log_channels: self.guild_log_channels,
            guild_log_filters: self.guild_log_filters,
            velocity_default_dry_run: self.velocity_default_dry_run,
        }
    }

    fn into_config_parts(self, guild_id: i64) -> (u64, String, ConfigParts) {
        let g_settings = if guild_id == GLOBAL_SCOPE {
            None
        } else {
            settings_override_from_raw(guild_id, self.guild_settings_raw.clone())
        };
        let gl_settings =
            settings_override_from_raw(GLOBAL_SCOPE, self.global_settings_raw.clone());
        let settings = resolve_settings(&g_settings, &gl_settings, &self.defaults);
        let default_rules = crate::defaults::install_default_rules(self.velocity_default_dry_run);
        let mut rules = std::collections::HashMap::new();
        for (i, id) in crate::types::RULE_IDS.iter().enumerate() {
            let def = default_rules[i].clone();
            rules.insert(
                id.to_string(),
                resolve(
                    &self.guild_rules.get(*id).cloned(),
                    &self.global_rules.get(*id).cloned(),
                    &def,
                ),
            );
        }
        let mut custom_patterns = std::collections::HashMap::new();
        if guild_id != GLOBAL_SCOPE {
            for (id, row) in self.guild_rules {
                if !crate::custom_rules::is_custom_id(&id) {
                    continue;
                }
                if let Ok(pattern) =
                    crate::custom_rules::validate_custom_rule_with_pattern(guild_id, &id, &row)
                {
                    if let Some(pattern) = pattern {
                        custom_patterns.insert(id.clone(), pattern);
                    }
                    rules.insert(id, row);
                }
            }
        }
        // Built-in overrides are per server; the global scope has none.
        let overrides = if guild_id == GLOBAL_SCOPE {
            std::collections::HashMap::new()
        } else {
            self.guild_commands
        };
        let commands =
            crate::defaults::effective_command_registry(&self.global_commands, &overrides);
        let mut templates = std::collections::HashMap::new();
        for (event, def) in crate::defaults::default_templates() {
            let resolved = resolve(
                &self.guild_templates.get(event).cloned(),
                &self.global_templates.get(event).cloned(),
                &def.to_string(),
            );
            templates.insert(event.to_string(), resolved);
        }
        for (event, t) in &self.guild_templates {
            templates.insert(event.clone(), t.clone());
        }
        for (event, t) in &self.global_templates {
            templates.entry(event.clone()).or_insert_with(|| t.clone());
        }
        let mut log_channels = std::collections::HashMap::new();
        // Discord channel IDs belong to exactly one guild. Deliberately ignore
        // legacy global rows: falling back to one would post another guild's
        // moderation events into a foreign channel.
        for (event, c) in &self.guild_log_channels {
            log_channels.insert(event.clone(), *c);
        }
        let mut badwords = Vec::new();
        for word in &self.badwords {
            if word.guild_id == GLOBAL_SCOPE {
                badwords.push(word.pattern.clone());
            }
        }
        for word in &self.badwords {
            if word.guild_id == guild_id && guild_id != GLOBAL_SCOPE {
                badwords.push(word.pattern.clone());
            }
        }
        (
            self.versions.config,
            self.versions.config_revision,
            ConfigParts {
                settings,
                rules,
                custom_patterns,
                commands,
                templates,
                log_channels,
                log_filters: self.guild_log_filters,
                badwords,
                known_bad_images: self.known_bad_images,
                known_spam: self.known_spam,
            },
        )
    }
}

pub async fn load_config_parts(db: &Db, guild_id: i64) -> Result<ConfigParts> {
    Ok(load_config_parts_with_version(db, guild_id).await?.2)
}

async fn load_web_config_snapshot_primary(
    db: &Db,
    guild_id: i64,
    expected: Option<ConfigurationScope>,
) -> Result<WebConfigSnapshot> {
    retry_remote_interactive_read(|| {
        let db = db.clone();
        let expected = expected.clone();
        async move {
            db.with_conn(move |conn| {
                let tx = conn.transaction_primary_snapshot()?;
                if let Some(scope) = &expected {
                    scope.verify_conn(&tx)?;
                }
                let snapshot = load_configuration_snapshot_conn(&tx, guild_id)?;
                tx.finish_read()?;
                Ok(snapshot.into_web_snapshot(guild_id))
            })
            .await
        }
    })
    .await
}

/// Loads one coherent, primary-authoritative WebUI bundle. Nickname job state
/// has its own lifecycle rather than `config_version`, so a replica snapshot
/// cannot establish freshness for every operator-visible field.
pub async fn load_web_config_snapshot(db: &Db, guild_id: i64) -> Result<WebConfigSnapshot> {
    let snapshot = load_web_config_snapshot_primary(db, guild_id, None).await?;
    anyhow::ensure!(
        snapshot.version >= db.required_config_version(),
        "primary WebUI config snapshot is below the process's committed-version floor"
    );
    Ok(snapshot)
}

async fn read_routed_config<T: Send + 'static>(
    db: &Db,
    primary: bool,
    read: impl FnOnce(crate::db_compat::Transaction) -> Result<T> + Clone + Send + 'static,
) -> Result<T> {
    retry_remote_interactive_read(|| {
        let db = db.clone();
        let read = read.clone();
        async move {
            db.with_conn(move |conn| {
                let tx = if primary {
                    conn.transaction_primary_snapshot()?
                } else {
                    conn.transaction_consistent_read()?
                };
                read(tx)
            })
            .await
        }
    })
    .await
}

async fn load_config_parts_with_version_routed(
    db: &Db,
    guild_id: i64,
    primary: bool,
) -> Result<(u64, String, ConfigParts)> {
    read_routed_config(db, primary, move |tx| {
        let snapshot = load_configuration_snapshot_conn(&tx, guild_id)?;
        tx.finish_read()?;
        Ok(snapshot.into_config_parts(guild_id))
    })
    .await
}

/// Compiled bot configuration inputs that may be compared cheaply in a later
/// snapshot. The rule markers may change without a version bump.
#[derive(Clone)]
pub struct BotConfigProof {
    version: u64,
    // Compare the stored text without narrowing the counter to a SQLite integer.
    stored_version: String,
    revision: String,
    invite_description_upgraded: bool,
    velocity_default_dry_run: bool,
}

impl BotConfigProof {
    fn new(
        stored_version: Option<String>,
        revision: String,
        invite_description_upgraded: bool,
        velocity_default_dry_run: bool,
    ) -> Option<Self> {
        let stored_version = stored_version?;
        let version = stored_version.parse().ok()?;
        // This is the durable token format used by config writers. A missing
        // revision may synthesize the same legacy value after a restore.
        if revision.len() != 32 || !revision.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        Some(Self {
            version,
            stored_version,
            revision,
            invite_description_upgraded,
            velocity_default_dry_run,
        })
    }
}

pub struct BotConfigRead {
    pub version: u64,
    pub revision: String,
    pub proof: Option<BotConfigProof>,
    /// Absent only when the supplied proof matched the entire metadata read.
    pub parts: Option<ConfigParts>,
}

/// Revalidate an expired bot entry or resolve a full configuration within
/// the same routed snapshot. Cold and legacy entries go directly to the full
/// read, and nickname job status never participates in the compiled proof.
pub async fn read_bot_config(
    db: &Db,
    guild_id: i64,
    primary: bool,
    previous: Option<BotConfigProof>,
) -> Result<BotConfigRead> {
    #[cfg(debug_assertions)]
    if !primary && let Some((version, revision, parts)) = db.take_test_config_snapshot() {
        return Ok(BotConfigRead {
            version,
            revision,
            proof: None,
            parts: Some(parts),
        });
    }

    read_routed_config(db, primary, move |tx| {
        let snapshot = query_configuration_snapshot_conn(&tx, guild_id, previous.as_ref())?;
        tx.finish_read()?;
        let Some(mut snapshot) = snapshot else {
            let previous = previous.context("configuration snapshot returned no rows")?;
            return Ok(BotConfigRead {
                version: previous.version,
                revision: previous.revision,
                proof: None,
                parts: None,
            });
        };
        let proof = BotConfigProof::new(
            snapshot.stored_config_version.take(),
            snapshot.versions.config_revision.clone(),
            snapshot.invite_description_upgraded,
            snapshot.velocity_default_dry_run,
        );
        let (version, revision, parts) = snapshot.into_config_parts(guild_id);
        Ok(BotConfigRead {
            version,
            revision,
            proof,
            parts: Some(parts),
        })
    })
    .await
}

pub async fn load_config_parts_with_version(
    db: &Db,
    guild_id: i64,
) -> Result<(u64, String, ConfigParts)> {
    #[cfg(debug_assertions)]
    if let Some(snapshot) = db.take_test_config_snapshot() {
        return Ok(snapshot);
    }
    load_config_parts_with_version_routed(db, guild_id, false).await
}

/// Loads one internally consistent snapshot from the primary. Config-cache
/// callers use this only after an ordinary replica snapshot is below their
/// committed-version floor, so normal reads retain replica scalability.
pub async fn load_config_parts_with_version_primary(
    db: &Db,
    guild_id: i64,
) -> Result<(u64, String, ConfigParts)> {
    load_config_parts_with_version_routed(db, guild_id, true).await
}

/// Loads the effective command registry and its durable version from one
/// read transaction. This prevents a remote replica from supplying version N
/// on one pooled connection and stale N-1 command rows on another.
pub async fn load_slash_commands_with_version(
    db: &Db,
    guild_id: i64,
) -> Result<(u64, String, std::collections::HashMap<String, CommandDef>)> {
    db.with_conn(move |conn| {
        let tx = conn.transaction_consistent_read()?;
        let versions = get_version_state_conn(&tx)?;
        let guild: std::collections::HashMap<String, CommandDef> = if guild_id == GLOBAL_SCOPE {
            std::collections::HashMap::new()
        } else {
            load_command_rows_conn(&tx, guild_id, None)?
                .into_iter()
                .collect()
        };
        let global: std::collections::HashMap<String, CommandDef> =
            load_command_rows_conn(&tx, GLOBAL_SCOPE, None)?
                .into_iter()
                .collect();
        let commands = crate::defaults::effective_command_registry(&global, &guild);
        tx.finish_read()?;
        Ok((versions.slash, versions.slash_revision, commands))
    })
    .await
}

pub async fn load_slash_commands_with_version_primary(
    db: &Db,
    guild_id: i64,
) -> Result<(u64, String, std::collections::HashMap<String, CommandDef>)> {
    db.with_conn(move |conn| {
        let tx = conn.transaction_primary_snapshot()?;
        let versions = get_version_state_conn(&tx)?;
        let guild: std::collections::HashMap<String, CommandDef> = if guild_id == GLOBAL_SCOPE {
            std::collections::HashMap::new()
        } else {
            load_command_rows_conn(&tx, guild_id, None)?
                .into_iter()
                .collect()
        };
        let global: std::collections::HashMap<String, CommandDef> =
            load_command_rows_conn(&tx, GLOBAL_SCOPE, None)?
                .into_iter()
                .collect();
        let commands = crate::defaults::effective_command_registry(&global, &guild);
        tx.finish_read()?;
        Ok((versions.slash, versions.slash_revision, commands))
    })
    .await
}

// Captured-scope entry points for future dashboard integration. Check inside each mutation.
pub async fn upsert_enrolled_rule(
    db: &Db,
    scope: ConfigurationWriteScope,
    id: &str,
    rule: &RuleDef,
) -> Result<RuleDef> {
    upsert_enrolled_rule_with_velocity_edit(db, scope, id, rule, false).await
}

pub(super) async fn upsert_enrolled_rule_with_velocity_edit(
    db: &Db,
    scope: ConfigurationWriteScope,
    id: &str,
    rule: &RuleDef,
    replace_velocity_limit: bool,
) -> Result<RuleDef> {
    crate::image_spam::validate_rule(id, rule)?;
    if crate::custom_rules::is_custom_id(id) {
        return upsert_enrolled_custom_rule(db, scope, id, rule).await;
    }
    upsert_rule_row(
        db,
        scope.guild_id(),
        id,
        rule,
        Some(scope),
        replace_velocity_limit,
    )
    .await
}

/// The global rule editor's save and override clear are one captured mutation.
pub async fn upsert_global_rule_and_clear_enrolled_override(
    db: &Db,
    request: ConfigurationScope,
    id: &str,
    rule: &RuleDef,
) -> Result<RuleDef> {
    promote_enrolled_rule(db, request, id, rule, false).await
}

pub(super) async fn promote_enrolled_rule(
    db: &Db,
    request: ConfigurationScope,
    id: &str,
    rule: &RuleDef,
    replace_velocity_limit: bool,
) -> Result<RuleDef> {
    anyhow::ensure!(
        request.guild_id() > 0,
        "override clearing requires a server"
    );
    anyhow::ensure!(
        crate::custom_rules::known_rule_id(id) && !crate::custom_rules::is_custom_id(id),
        "global rule must be built-in"
    );
    crate::image_spam::validate_rule(id, rule)?;
    let global = ConfigurationWriteScope::new(request.clone(), ConfigurationScope::Global)?;
    let guild = ConfigurationWriteScope::new(request.clone(), request)?;
    let id = id.to_owned();
    let rule = rule.clone();
    db.with_conn(move |conn| {
        let tx = conn.transaction_immediate()?;
        global.verify_conn(&tx)?;
        // The global target's check alone does not cover the guild write fence.
        guild.verify_conn(&tx)?;
        let mut rule = rule.clone();
        // The editor showed the server's rule that this save clears.
        validate_velocity_limit_conn(
            &tx,
            guild.guild_id(),
            &id,
            &mut rule,
            replace_velocity_limit,
        )?;
        let json = rule_json_for_save_conn(&tx, GLOBAL_SCOPE, &id, &rule)?;
        let saved = serde_json::from_str(&json)?;
        tx.execute_rows(
            "INSERT INTO rules (guild_id, rule_id, data) VALUES (0, ?1, ?2)
             ON CONFLICT(guild_id, rule_id) DO UPDATE SET data = excluded.data",
            params![id.as_str(), json],
            1,
        )?;
        tx.execute_reclaim(
            "DELETE FROM rules WHERE guild_id = ?1 AND rule_id = ?2",
            params![guild.guild_id(), id.as_str()],
        )?;
        bump_config_version_conn(&tx)?;
        tx.commit()?;
        Ok(saved)
    })
    .await
}

async fn upsert_enrolled_custom_rule(
    db: &Db,
    scope: ConfigurationWriteScope,
    id: &str,
    rule: &RuleDef,
) -> Result<RuleDef> {
    let guild_id = scope.guild_id();
    let json = serde_json::to_string(rule)?;
    let id_owned = id.to_owned();
    let rule = rule.clone();
    db.with_conn(move |conn| {
        let tx = conn.transaction_immediate()?;
        verify_configuration_write(&tx, Some(&scope), guild_id)?;
        let exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM rules WHERE guild_id = ?1 AND rule_id = ?2)",
            params![guild_id, id_owned.as_str()],
            |r| Ok(r.get(0)?),
        )?;
        crate::custom_rules::validate_custom_rule_for_write(guild_id, &id_owned, &rule, !exists)?;
        if !exists {
            let count: i64 = tx.query_row(
                "SELECT COUNT(*) FROM rules WHERE guild_id = ?1 AND rule_id LIKE 'custom:%'",
                params![guild_id],
                |r| Ok(r.get(0)?),
            )?;
            crate::custom_rules::ensure_room_for_new_custom_rules(count as usize, 1)?;
        }
        tx.execute_rows(
            "INSERT INTO rules (guild_id, rule_id, data) VALUES (?1, ?2, ?3)
             ON CONFLICT(guild_id, rule_id) DO UPDATE SET data = excluded.data",
            params![guild_id, id_owned.as_str(), json],
            1,
        )?;
        bump_config_version_conn(&tx)?;
        tx.commit()?;
        Ok(rule)
    })
    .await
}
pub async fn delete_enrolled_rule(db: &Db, scope: ConfigurationWriteScope, id: &str) -> Result<()> {
    delete_row(
        db,
        "rules",
        "guild_id, rule_id",
        vec![scope.guild_id().into(), id.to_owned().into()],
        false,
        Some(scope),
    )
    .await
}
pub async fn upsert_enrolled_command(
    db: &Db,
    scope: ConfigurationWriteScope,
    name: &str,
    command: &CommandDef,
) -> Result<()> {
    if let Some(error) = crate::defaults::command_persist_error(name, command, scope.guild_id()) {
        anyhow::bail!(error);
    }
    upsert_row(
        db,
        "commands",
        "guild_id, name",
        vec![scope.guild_id().into(), command_storage_key(name).into()],
        crate::defaults::command_row_for_storage(name, command),
        true,
        Some(scope),
    )
    .await
}
pub async fn delete_enrolled_command(
    db: &Db,
    scope: ConfigurationWriteScope,
    name: &str,
) -> Result<()> {
    anyhow::ensure!(
        !crate::defaults::is_system_admin_command_label(name),
        "system admin commands cannot be configured here"
    );
    delete_row(
        db,
        "commands",
        command_delete_keys(name),
        vec![scope.guild_id().into(), command_storage_key(name).into()],
        true,
        Some(scope),
    )
    .await
}

pub(super) async fn set_enrolled_command_enabled(
    db: &Db,
    scope: ConfigurationWriteScope,
    name: String,
    enabled: bool,
    actor_id: i64,
) -> Result<()> {
    anyhow::ensure!(
        !crate::defaults::is_system_admin_command_label(&name),
        "system admin commands cannot be configured here"
    );
    let guild_id = scope.guild_id();
    let shipped = crate::defaults::effective_builtin_command(&name, None);
    if guild_id == GLOBAL_SCOPE && shipped.is_some() {
        anyhow::bail!("built-in command `{name}` can only be changed for one server");
    }
    db.with_conn(move |conn| {
        let tx = conn.transaction_immediate()?;
        scope.verify_conn(&tx)?;
        let request_guild = scope.request_guild_id();
        if guild_id == GLOBAL_SCOPE && request_guild != GLOBAL_SCOPE {
            // The Audit log entry is recorded in the server that made the edit.
            super::guild_stores::refuse_fenced_write(&tx, request_guild)?;
            let has_override = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM commands WHERE guild_id = ?1 AND name = ?2)",
                params![request_guild, name.as_str()],
                |row| Ok(row.get::<bool>(0)?),
            )?;
            anyhow::ensure!(!has_override, "command scope changed; refresh the page");
        }
        let rows = load_rows_conn_with(
            &tx,
            guild_id,
            "commands",
            command_query_key(&name),
            Some(&name),
            |key, raw| Ok((read_command_json(key, raw)?, raw.to_owned())),
        )?;
        let stored = rows
            .iter()
            .filter(|(_, (command, _))| shipped.is_none() || command.builtin_override)
            .min_by_key(|(key, _)| (key != &name, key));
        let (key, raw, previous) = match (stored, shipped) {
            (Some((key, (command, raw))), _) => {
                anyhow::ensure!(
                    !command.behavior.is_system_admin_only(),
                    "system admin commands cannot be configured here"
                );
                (key.as_str(), Cow::Borrowed(raw.as_str()), command.enabled)
            }
            (None, Some(command)) => {
                // Schema-compatible fallback binaries decode full CommandDef rows.
                let row = crate::defaults::command_row_for_storage(&name, &command);
                let raw = serde_json::to_string(&row)?;
                (name.as_str(), Cow::Owned(raw), command.enabled)
            }
            (None, None) => anyhow::bail!("command not found in the requested scope"),
        };
        if previous != enabled {
            tx.execute_rows(
                "INSERT INTO commands (guild_id, name, data)
                 VALUES (?1, ?2, json_set(?3, '$.enabled', json(?4)))
                 ON CONFLICT(guild_id, name) DO UPDATE SET data = excluded.data",
                params![
                    guild_id,
                    key,
                    raw.as_ref(),
                    if enabled { "true" } else { "false" }
                ],
                1,
            )?;
            let audit = serde_json::json!({
                "command": name,
                "scope": if guild_id == GLOBAL_SCOPE { "global" } else { "guild" },
                "previous_enabled": previous,
                "enabled": enabled,
            });
            super::moderation::insert_event_conn(
                &tx,
                request_guild,
                "command_enabled",
                None,
                Some(actor_id),
                Some(audit.to_string()),
                now_str(),
            )?;
            bump_config_version_conn(&tx)?;
            bump_slash_registry_version_conn(&tx)?;
        }
        tx.commit()?;
        Ok(())
    })
    .await
}

pub async fn upsert_enrolled_template(
    db: &Db,
    scope: ConfigurationWriteScope,
    event: &str,
    template: &str,
) -> Result<()> {
    upsert_template_inner(db, scope.guild_id(), event, template, Some(scope)).await
}
pub async fn delete_enrolled_template(
    db: &Db,
    scope: ConfigurationWriteScope,
    event: &str,
) -> Result<()> {
    delete_row(
        db,
        "templates",
        "guild_id, event_type",
        vec![scope.guild_id().into(), event.to_owned().into()],
        false,
        Some(scope),
    )
    .await
}
pub async fn add_enrolled_badword(
    db: &Db,
    scope: ConfigurationWriteScope,
    pattern: &str,
    note: Option<&str>,
) -> Result<i64> {
    add_badword_inner(db, scope.guild_id(), pattern, note, Some(scope)).await
}
pub async fn delete_enrolled_badword(
    db: &Db,
    scope: ConfigurationWriteScope,
    id: i64,
) -> Result<()> {
    delete_badword_inner(db, id, scope.guild_id(), Some(scope)).await
}

/// Read the configuration and verify the captured membership in one primary snapshot.
pub async fn load_enrolled_web_config_snapshot(
    db: &Db,
    scope: ConfigurationScope,
) -> Result<WebConfigSnapshot> {
    let snapshot = load_web_config_snapshot_primary(db, scope.guild_id(), Some(scope)).await?;
    anyhow::ensure!(
        snapshot.version >= db.required_config_version(),
        "primary WebUI config snapshot is below the process's committed-version floor"
    );
    Ok(snapshot)
}

/// Guild and global layers from one captured primary snapshot. For Global scope
/// both fields contain the global rows, preserving the dashboard's existing shape.
#[derive(Debug)]
pub struct ConfigurationLayers<T> {
    pub guild: T,
    pub global: T,
}

async fn configuration_read<T: Send + 'static>(
    db: &Db,
    scope: ConfigurationScope,
    read: impl FnOnce(&crate::db_compat::Transaction, i64) -> Result<T> + Send + 'static,
) -> Result<T> {
    let (version, result) = db
        .with_conn(move |conn| {
            let tx = conn.transaction_primary_snapshot()?;
            scope.verify_conn(&tx)?;
            let version = get_config_version_conn(&tx)?;
            let result = read(&tx, scope.guild_id())?;
            tx.finish_read()?;
            Ok((version, result))
        })
        .await?;
    anyhow::ensure!(
        version >= db.required_config_version(),
        "primary configuration read is below the process's committed-version floor"
    );
    Ok(result)
}

/// Read the current trap and write fence in the same enrollment-verified
/// primary snapshot before authorizing a kick.
pub async fn get_onboarding_trap_for_dispatch(
    db: &Db,
    enrollment: GuildEnrollment,
) -> Result<(RuleDef, bool)> {
    configuration_read(db, ConfigurationScope::Guild(enrollment), |tx, guild| {
        Ok((
            effective_onboarding_trap_conn(tx, guild)?,
            super::guild_stores::guild_write_fenced(tx, guild)?,
        ))
    })
    .await
}

fn read_layers<T: Clone>(
    guild: i64,
    read: impl Fn(i64) -> Result<T>,
) -> Result<ConfigurationLayers<T>> {
    let guild_rows = read(guild)?;
    let global = if guild == GLOBAL_SCOPE {
        guild_rows.clone()
    } else {
        read(GLOBAL_SCOPE)?
    };
    Ok(ConfigurationLayers {
        guild: guild_rows,
        global,
    })
}

/// Read only the requested rule's two layers, verifying membership even if absent.
pub async fn get_enrolled_rule(
    db: &Db,
    scope: ConfigurationScope,
    id: &str,
) -> Result<ConfigurationLayers<Option<RuleDef>>> {
    let id = id.to_owned();
    configuration_read(db, scope, move |tx, guild| {
        read_layers(guild, |g| {
            Ok(load_rule_rows_conn(tx, g, Some(&id))?
                .into_iter()
                .next()
                .map(|(_, row)| row))
        })
    })
    .await
}

/// A built-in rule's layers plus the default a missing global row resolves to
/// on this install, read in one snapshot.
pub async fn get_enrolled_builtin_rule(
    db: &Db,
    scope: ConfigurationScope,
    id: &str,
) -> Result<(ConfigurationLayers<Option<RuleDef>>, RuleDef)> {
    let id = id.to_owned();
    configuration_read(db, scope, move |tx, guild| {
        let layers = read_layers(guild, |g| {
            Ok(load_rule_rows_conn(tx, g, Some(&id))?
                .into_iter()
                .next()
                .map(|(_, row)| row))
        })?;
        let velocity_dry_run =
            meta_string_conn(tx, super::bootstrap::META_VELOCITY_DEFAULT_DRY_RUN)?.is_some();
        let index = crate::types::RULE_IDS
            .iter()
            .position(|rule| *rule == id)
            .context("unknown built-in rule")?;
        let default = crate::defaults::install_default_rules(velocity_dry_run).swap_remove(index);
        Ok((layers, default))
    })
    .await
}

pub async fn list_enrolled_commands(
    db: &Db,
    scope: ConfigurationScope,
) -> Result<ConfigurationLayers<Vec<(String, CommandDef)>>> {
    configuration_read(db, scope, |tx, guild| {
        read_layers(guild, |g| load_command_rows_conn(tx, g, None))
    })
    .await
}

pub async fn get_enrolled_command(
    db: &Db,
    scope: ConfigurationScope,
    name: &str,
) -> Result<ConfigurationLayers<Option<CommandDef>>> {
    let name = name.to_owned();
    configuration_read(db, scope, move |tx, guild| {
        read_layers(guild, |g| load_command_row_conn(tx, g, &name))
    })
    .await
}

pub async fn list_enrolled_templates(
    db: &Db,
    scope: ConfigurationScope,
) -> Result<ConfigurationLayers<Vec<(String, String)>>> {
    configuration_read(db, scope, |tx, guild| {
        read_layers(guild, |g| list_templates_conn(tx, g))
    })
    .await
}

pub async fn get_enrolled_template(
    db: &Db,
    scope: ConfigurationScope,
    event: &str,
) -> Result<ConfigurationLayers<Option<String>>> {
    let event = event.to_owned();
    configuration_read(db, scope, move |tx, guild| {
        read_layers(guild, |g| get_template_row_conn(tx, g, &event))
    })
    .await
}

/// Badwords include global rows; log-channel mappings below never inherit them.
pub async fn list_enrolled_badwords(db: &Db, scope: ConfigurationScope) -> Result<Vec<Badword>> {
    configuration_read(db, scope, list_badwords_conn).await
}

pub async fn list_enrolled_log_channels(
    db: &Db,
    scope: ConfigurationScope,
) -> Result<Vec<(String, i64)>> {
    configuration_read(db, scope, list_log_channels_conn).await
}
