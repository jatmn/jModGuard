//! REST API handlers for the WebUI. Every guild-scoped endpoint verifies the
//! session can manage that guild, or holds a role mapped to the access level
//! that endpoint names. Writes bump durable `config_version` in the
//! DB and invalidate this process's cache; the bot (and API) poll
//! `config_version` to pick up cross-process changes within `config_poll_secs`.

use anyhow::Context as _;
use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tower_sessions::Session;

use super::cases::DirectoryNameEntry;
use super::state::ApiState;
use super::{
    ApiError, ApiResult, AuthCtx, GuildAccess, guild_scope_at, is_bot_owner, require_bot_owner,
};
use crate::bot_actions::Action;
use crate::db;
use crate::types::{CommandDef, GLOBAL_SCOPE, GuildSettings, GuildSettingsOverride, RuleDef};
use std::collections::{BTreeMap, BTreeSet};

fn dashboard_actor(auth: &AuthCtx) -> i64 {
    i64::try_from(auth.discord_user_id()).unwrap_or(0)
}

/// Authorizes an endpoint that operates on a real Discord guild. Global
/// configuration (`guild_id = 0`) is intentionally handled by configuration
/// routes, but it must never reach Discord REST or guild-local audit tables.
async fn real_guild_scope(
    app: &Arc<ApiState>,
    session: &Session,
    guild_id: u64,
    need: GuildAccess,
) -> ApiResult<AuthCtx> {
    if guild_id == 0 {
        return Err(ApiError(anyhow::anyhow!(
            "this operation requires a Discord server"
        )));
    }
    guild_scope_at(app, session, guild_id, need).await
}

// ---------------------------------------------------------------------------
// config bundle
// ---------------------------------------------------------------------------

// The old internal schema still has `retention_days` during the staged overhaul.
// It is not a supported chat-history control or part of the API contract.
#[derive(Debug, Clone, Serialize)]
pub struct SettingsWire {
    pub prefix: String,
    pub bot_name: String,
}

impl From<&GuildSettings> for SettingsWire {
    fn from(settings: &GuildSettings) -> Self {
        Self {
            prefix: settings.prefix.clone(),
            bot_name: settings.bot_name.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct SettingsOverrideWire {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prefix: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bot_name: Option<String>,
}

impl From<&GuildSettingsOverride> for SettingsOverrideWire {
    fn from(settings: &GuildSettingsOverride) -> Self {
        Self {
            prefix: settings.prefix.clone(),
            bot_name: settings.bot_name.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct OkResponse {
    pub ok: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct RuleConfigRow {
    pub rule_id: String,
    pub name: String,
    pub description: String,
    pub effective: RuleDef,
    pub guild_override: Option<RuleDef>,
    pub global: Option<RuleDef>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CommandConfigRow {
    pub name: String,
    pub scope: &'static str,
    pub effective: CommandDef,
    pub guild_override: Option<CommandDef>,
    pub global: Option<CommandDef>,
    pub default: Option<CommandDef>,
    pub builtin: bool,
    pub system_admin_only: bool,
    pub min_permission: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TemplateConfigRow {
    pub event: String,
    pub shipped: String,
    pub embed_style: jmodguard::log_embeds::Style,
    pub effective: String,
    pub guild_override: Option<String>,
    pub global: String,
    pub preview_emoji: jmodguard::emoji::PreviewEmoji,
    pub cleanup_variables: &'static [&'static str],
}

#[derive(Debug, Clone, Serialize)]
pub struct LogChannelConfigRow {
    pub event: &'static str,
    pub effective: String,
    pub guild_override: Option<String>,
    pub global: Option<String>,
    pub ignore: db::LogFilter,
}

#[derive(Debug, Clone, Serialize)]
pub struct GuildConfigResponse {
    pub enrollment_id: Option<String>,
    pub config_revision: String,
    pub settings: SettingsWire,
    pub settings_override: Option<SettingsOverrideWire>,
    pub global_settings: SettingsWire,
    pub global_settings_override: Option<SettingsOverrideWire>,
    pub nickname_reconcile: Option<db::NicknameReconcileStatus>,
    pub rules: Vec<RuleConfigRow>,
    pub badwords: Vec<db::BadwordView>,
    pub known_bad_images: Vec<db::KnownBadImage>,
    pub known_spam: Vec<jmodguard::known_spam::Entry>,
    pub commands: Vec<CommandConfigRow>,
    pub templates: Vec<TemplateConfigRow>,
    pub log_channels: Vec<LogChannelConfigRow>,
    pub event_types: &'static [&'static str],
    pub rule_ids: &'static [&'static str],
}

/// One Templates-page row. Editor text and labels stay emoji-free; `preview_emoji`
/// carries the shared map entries the Discord preview applies like the bot does.
pub(super) fn template_wire(
    event: &str,
    def: &str,
    guild_row: Option<String>,
    global_row: Option<String>,
) -> TemplateConfigRow {
    let shipped = def.to_string();
    TemplateConfigRow {
        event: event.to_owned(),
        effective: db::resolve(&guild_row, &global_row, &shipped),
        embed_style: jmodguard::log_embeds::style(event),
        guild_override: guild_row,
        global: global_row.unwrap_or_else(|| shipped.clone()),
        preview_emoji: jmodguard::emoji::preview(event, def),
        cleanup_variables: if event == "automod_delete" {
            jmodguard::templates::AUTOMOD_CLEANUP_VARIABLES
        } else {
            &[]
        },
        shipped,
    }
}

pub async fn guild_config(
    State(app): State<Arc<ApiState>>,
    session: Session,
    Path(guild_id): Path<u64>,
) -> ApiResult<Json<GuildConfigResponse>> {
    let auth = guild_scope_at(&app, &session, guild_id, GuildAccess::Dashboard).await?;
    let snapshot = db::load_enrolled_web_config_snapshot(
        &app.db,
        super::configuration_scope(&app, &auth, guild_id)?,
    )
    .await?;

    // rules: effective + scope info
    let default_rules = crate::defaults::install_default_rules(snapshot.velocity_default_dry_run);
    let mut rules = Vec::new();
    for (i, rid) in crate::types::RULE_IDS.iter().enumerate() {
        let def = default_rules[i].clone();
        let guild_row = snapshot.guild_rules.get(*rid).cloned();
        let global_row = snapshot.global_rules.get(*rid).cloned();
        let effective = db::resolve(&guild_row, &global_row, &def);
        rules.push(RuleConfigRow {
            rule_id: (*rid).to_owned(),
            name: def.name.clone(),
            description: def.description.clone(),
            effective,
            guild_override: guild_row,
            global: Some(global_row.unwrap_or(def)),
        });
    }
    for (id, row) in &snapshot.guild_rules {
        if !jmodguard::custom_rules::is_custom_id(id) {
            continue;
        }
        if jmodguard::custom_rules::validate_custom_rule_shape(guild_id as i64, id, row).is_err() {
            continue;
        }
        rules.push(RuleConfigRow {
            rule_id: id.clone(),
            name: row.name.clone(),
            description: row.description.clone(),
            effective: row.clone(),
            guild_override: Some(row.clone()),
            global: None,
        });
    }

    // Runtime enforcement combines global and guild badwords. Return that
    // same set so global rows created in this UI remain inspectable and
    // removable through it.
    let badwords: Vec<_> = snapshot.badwords.iter().map(|w| w.with_status()).collect();

    // commands: raw scope rows stay on guild_override/global. `effective` matches
    // runtime (shipped built-ins with this server's overrides, reserved-label collisions).
    let commands = command_config_rows(
        guild_id,
        &snapshot.global_commands,
        &snapshot.guild_commands,
    );

    let mut templates = Vec::new();
    for (event, def) in crate::defaults::rendered_log_templates() {
        let guild_row = snapshot.guild_templates.get(event).cloned();
        let global_row = snapshot.global_templates.get(event).cloned();
        templates.push(template_wire(event, def, guild_row, global_row));
    }

    let mut log_channels = Vec::new();
    for event in crate::types::EVENT_TYPES
        .into_iter()
        .chain(crate::types::ACTIVITY_LOG_EVENTS)
        .filter(|event| *event != crate::types::SYSTEM_LOG_EVENT)
    {
        let guild_row = snapshot.guild_log_channels.get(event).copied();
        let effective = guild_row.unwrap_or(0);
        // Strings so JS never coerces snowflakes through IEEE-754 Number.
        log_channels.push(LogChannelConfigRow {
            event,
            effective: effective.to_string(),
            guild_override: guild_row.map(|c| c.to_string()),
            global: None,
            ignore: snapshot
                .guild_log_filters
                .get(event)
                .cloned()
                .unwrap_or_default(),
        });
    }

    Ok(Json(GuildConfigResponse {
        enrollment_id: auth.enrollment.as_ref().map(|e| e.id.clone()),
        config_revision: snapshot.revision,
        settings: SettingsWire::from(&snapshot.settings.settings),
        settings_override: snapshot
            .settings
            .settings_override
            .as_ref()
            .map(SettingsOverrideWire::from),
        global_settings: SettingsWire::from(&snapshot.settings.global_settings),
        global_settings_override: snapshot
            .settings
            .global_settings_override
            .as_ref()
            .map(SettingsOverrideWire::from),
        nickname_reconcile: snapshot.nickname_reconcile,
        rules,
        badwords,
        known_bad_images: snapshot.known_bad_images,
        known_spam: snapshot.known_spam,
        commands,
        templates,
        log_channels,
        event_types: &crate::types::EVENT_TYPES,
        rule_ids: &crate::types::RULE_IDS,
    }))
}

// ---------------------------------------------------------------------------
// settings
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct NicknameReconcilePatch {
    pub state: &'static str,
    pub attempt_count: u32,
    pub next_attempt_at: i64,
    pub last_error_code: Option<String>,
    pub last_error: Option<String>,
    pub last_error_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SettingsConfigPatch {
    pub kind: &'static str,
    pub scope: &'static str,
    pub settings: SettingsWire,
    pub prefix_present: bool,
    pub prefix: crate::types::SettingsPatchField<String>,
    pub bot_name_present: bool,
    pub bot_name: crate::types::SettingsPatchField<String>,
    pub sync_nickname: bool,
    pub nickname_reconcile: Option<NicknameReconcilePatch>,
}

#[derive(Debug, Clone, Serialize)]
pub struct UpdateSettingsResponse {
    pub ok: bool,
    pub unchanged: bool,
    pub settings: SettingsWire,
    pub nickname_applied: Option<bool>,
    pub nickname_queued: bool,
    pub nickname_error: Option<String>,
    pub config_patch: SettingsConfigPatch,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct SettingsBody {
    #[serde(default, deserialize_with = "crate::types::de_settings_patch_field")]
    prefix: crate::types::SettingsPatchField<String>,
    #[serde(default, deserialize_with = "crate::types::de_settings_patch_field")]
    bot_name: crate::types::SettingsPatchField<String>,
    /// Explicit repair action for Discord↔SQLite nickname drift. Kept separate
    /// from ordinary saves so a stale form never re-applies a nickname.
    #[serde(default)]
    sync_nickname: bool,
}

#[tracing::instrument(name = "api.update_settings", skip_all, fields(guild_id = guild_id))]
pub async fn update_settings(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: axum::http::HeaderMap,
    Path(guild_id): Path<u64>,
    Json(body): Json<SettingsBody>,
) -> ApiResult<Json<UpdateSettingsResponse>> {
    let auth = guild_scope_at(&app, &session, guild_id, GuildAccess::Settings).await?;
    super::check_page_enrollment(&auth, guild_id, &headers)?;
    if guild_id == 0 && body.bot_name.is_some() {
        return Err(ApiError(anyhow::anyhow!(
            "global bot_name is not supported; set the Discord nickname per server"
        )));
    }

    // Persist only the fields present in the body as a parent-relative
    // override. Values equal to the parent layer are stripped so global
    // inheritance keeps working.
    let nickname_queued = (body.bot_name.is_some() || body.sync_nickname) && guild_id != 0;
    let nickname_reconcile_patch = nickname_queued.then_some(NicknameReconcilePatch {
        state: "pending",
        attempt_count: 0,
        next_attempt_at: 0,
        last_error_code: None,
        last_error: None,
        last_error_at: None,
    });
    let prefix_present = body.prefix.is_some();
    let bot_name_present = body.bot_name.is_some();
    let prefix_patch = body.prefix.clone();
    let bot_name_patch = body.bot_name.clone();
    let (unchanged, settings_body) = app
        .commit_json_actor(
            dashboard_actor(&auth),
            db::ControlOp::PatchSettings {
                scope: super::configuration_scope(&app, &auth, guild_id)?.to_wire(),
                prefix: db::FieldPatch::from_settings(body.prefix),
                bot_name: db::FieldPatch::from_settings(body.bot_name),
                reconcile: body.sync_nickname,
            },
        )
        .await?;
    let settings: GuildSettings = serde_json::from_value(settings_body)?;
    let settings_wire = SettingsWire::from(&settings);

    Ok(Json(UpdateSettingsResponse {
        ok: true,
        unchanged,
        settings: settings_wire.clone(),
        nickname_applied: None,
        nickname_queued,
        nickname_error: None,
        config_patch: SettingsConfigPatch {
            kind: "settings",
            scope: if guild_id == 0 { "global" } else { "guild" },
            settings: settings_wire,
            prefix_present,
            prefix: prefix_patch,
            bot_name_present,
            bot_name: bot_name_patch,
            sync_nickname: body.sync_nickname,
            nickname_reconcile: nickname_reconcile_patch,
        },
    }))
}

// ---------------------------------------------------------------------------
// rules
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct RuleDetailResponse {
    pub effective: RuleDef,
    pub guild_override: Option<RuleDef>,
    pub global: Option<RuleDef>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RuleConfigPatch {
    pub kind: &'static str,
    pub id: String,
    pub scope: &'static str,
    pub value: Option<RuleDef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cleared_guild_override: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RuleMutationResponse {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config_patch: Option<RuleConfigPatch>,
}

#[derive(Deserialize)]
pub struct RuleBody {
    scope: Option<String>,
    data: RuleDef,
    expected: Option<RuleDef>,
    #[serde(default)]
    clear_guild_override: bool,
    #[serde(default)]
    replace_velocity_limit: bool,
}

pub async fn get_rule(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: axum::http::HeaderMap,
    Path((guild_id, rule_id)): Path<(u64, String)>,
) -> ApiResult<Json<RuleDetailResponse>> {
    let auth = guild_scope_at(&app, &session, guild_id, GuildAccess::Dashboard).await?;
    super::check_page_enrollment(&auth, guild_id, &headers)?;
    let scope = super::configuration_scope(&app, &auth, guild_id)?;
    if !jmodguard::custom_rules::known_rule_id(&rule_id) {
        return Err(ApiError(anyhow::anyhow!("unknown rule `{rule_id}`")));
    }
    if jmodguard::custom_rules::is_custom_id(&rule_id) {
        let layers = db::get_enrolled_rule(&app.db, scope, &rule_id).await?;
        let Some(effective) = layers.guild else {
            return Err(ApiError(anyhow::anyhow!("unknown rule `{rule_id}`")));
        };
        return Ok(Json(RuleDetailResponse {
            guild_override: Some(effective.clone()),
            effective,
            global: None,
        }));
    }
    // Validated above as a built-in; a missing global row resolves to this
    // install's default.
    let (layers, def) = db::get_enrolled_builtin_rule(&app.db, scope, &rule_id).await?;
    let (guild_override, global) = (layers.guild, layers.global);
    let effective = db::resolve(&guild_override, &global, &def);
    Ok(Json(RuleDetailResponse {
        effective,
        guild_override,
        global,
    }))
}

/// The bot skips a channel that is in both lists, so such a rule never checks
/// a channel it says it checks. The dashboard shows this message as it is when
/// Dry or Live is refused, so it says where to fix the rule.
fn refuse_channel_conflicts(rule: &RuleDef) -> anyhow::Result<()> {
    let [skipped, checked] =
        [&rule.whitelist_channels, &rule.include_channels].map(BTreeSet::from_iter);
    let both: Vec<String> = skipped
        .intersection(&checked)
        .map(|id| id.to_string())
        .collect();
    anyhow::ensure!(
        both.is_empty(),
        "These channels are in both Skip channels (under Exceptions) and Only check these \
         channels (under Scope): {}. Open the rule's editor and remove each from one list.",
        both.join(", ")
    );
    Ok(())
}

/// Whether a save only stops the stored rule and leaves its channel lists alone.
/// A rule stored with a channel in both lists still acts in its other channels,
/// so Off must work before the lists are fixed.
async fn switches_off_stored_channels(
    app: &ApiState,
    auth: &AuthCtx,
    guild_id: u64,
    rule_id: &str,
    rule: &RuleDef,
    global: bool,
) -> ApiResult<bool> {
    if rule.enabled {
        return Ok(false);
    }
    let scope = super::configuration_scope(app, auth, guild_id)?;
    let stored = if jmodguard::custom_rules::is_custom_id(rule_id) {
        db::get_enrolled_rule(&app.db, scope, rule_id).await?.guild
    } else {
        let (layers, default) = db::get_enrolled_builtin_rule(&app.db, scope, rule_id).await?;
        // A global save replaces the global rule, not this server's own one.
        let own = layers.guild.filter(|_| !global);
        Some(db::resolve(&own, &layers.global, &default))
    };
    Ok(stored.is_some_and(|stored| {
        stored.whitelist_channels == rule.whitelist_channels
            && stored.include_channels == rule.include_channels
    }))
}

#[tracing::instrument(name = "api.put_rule", skip_all, fields(guild_id = guild_id))]
pub async fn put_rule(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: axum::http::HeaderMap,
    Path((guild_id, rule_id)): Path<(u64, String)>,
    Json(body): Json<RuleBody>,
) -> ApiResult<Json<RuleMutationResponse>> {
    let auth = guild_scope_at(&app, &session, guild_id, GuildAccess::Settings).await?;
    super::check_page_enrollment(&auth, guild_id, &headers)?;
    if !jmodguard::custom_rules::known_rule_id(&rule_id) {
        return Err(ApiError(anyhow::anyhow!("unknown rule `{rule_id}`")));
    }
    let scope = scope_from(&app, &auth, &body.scope, guild_id)?;
    if jmodguard::custom_rules::is_custom_id(&rule_id) {
        if scope == GLOBAL_SCOPE {
            return Err(ApiError(anyhow::anyhow!(
                "custom rules cannot use global scope"
            )));
        }
        jmodguard::custom_rules::validate_custom_rule_shape(scope, &rule_id, &body.data)
            .map_err(ApiError)?;
    }
    // The onboarding trap acts on joins, not in channels, and its editor shows neither list to fix.
    if rule_id != jmodguard::onboarding_trap::RULE_ID
        && let Err(conflict) = refuse_channel_conflicts(&body.data)
        && !switches_off_stored_channels(
            &app,
            &auth,
            guild_id,
            &rule_id,
            &body.data,
            scope == GLOBAL_SCOPE,
        )
        .await?
    {
        return Err(ApiError(conflict));
    }
    if body.clear_guild_override && (scope != GLOBAL_SCOPE || guild_id == 0) {
        return Err(ApiError(anyhow::anyhow!(
            "override clearing requires a global rule save from a server"
        )));
    }
    let write = super::configuration_write_scope(&app, &auth, guild_id, scope)?;
    let (request, target) = write.to_wires();
    let op = if rule_id == jmodguard::onboarding_trap::RULE_ID {
        if guild_id != 0 && !auth.can_manage(guild_id) {
            // Read the current policy with the captured enrollment. A
            // client-provided expected rule cannot decide permissions.
            let scope = super::configuration_scope(&app, &auth, guild_id)?;
            let (layers, default) = db::get_enrolled_builtin_rule(&app.db, scope, &rule_id).await?;
            let current = db::resolve(&layers.guild, &layers.global, &default);
            if jmodguard::onboarding_trap::role_removal_requires_manage(
                guild_id, &current, &body.data,
            ) {
                return Err(super::GuildAccessDenied {
                    have: db::guild_data::AccessLevel::Settings,
                    need: GuildAccess::Manage,
                }
                .into());
            }
        }
        db::ControlOp::SaveOnboardingTrap {
            scope: target,
            expected: body.expected.ok_or_else(|| {
                ApiError(anyhow::anyhow!(
                    "Reload the dashboard to save the onboarding trap"
                ))
            })?,
            rule: body.data,
        }
    } else {
        db::ControlOp::UpsertRule {
            request,
            target,
            id: rule_id.clone(),
            rule: body.data,
            clear_guild_override: body.clear_guild_override,
            replace_velocity_limit: body.replace_velocity_limit,
        }
    };
    let (_, saved) = app.commit_json_actor(dashboard_actor(&auth), op).await?;
    // Legacy bots acknowledge saves without a rule body. Let the dashboard
    // reload authoritative configuration instead of applying a reset/delete.
    if saved.is_null() {
        return Ok(Json(RuleMutationResponse {
            ok: true,
            config_patch: None,
        }));
    }
    let saved: RuleDef = serde_json::from_value(saved)?;
    Ok(Json(RuleMutationResponse {
        ok: true,
        config_patch: Some(RuleConfigPatch {
            kind: "rule",
            id: rule_id,
            scope: if scope == GLOBAL_SCOPE {
                "global"
            } else {
                "guild"
            },
            value: Some(saved),
            cleared_guild_override: Some(body.clear_guild_override),
        }),
    }))
}

#[derive(Deserialize)]
pub struct ScopeBody {
    scope: Option<String>,
}

#[tracing::instrument(name = "api.delete_rule", skip_all, fields(guild_id = guild_id))]
pub async fn delete_rule(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: axum::http::HeaderMap,
    Path((guild_id, rule_id)): Path<(u64, String)>,
    Json(body): Json<ScopeBody>,
) -> ApiResult<Json<RuleMutationResponse>> {
    let need = if rule_id == jmodguard::onboarding_trap::RULE_ID {
        GuildAccess::Manage
    } else {
        GuildAccess::Settings
    };
    let auth = guild_scope_at(&app, &session, guild_id, need).await?;
    super::check_page_enrollment(&auth, guild_id, &headers)?;
    if !jmodguard::custom_rules::known_rule_id(&rule_id) {
        return Err(ApiError(anyhow::anyhow!("unknown rule `{rule_id}`")));
    }
    let scope = scope_from(&app, &auth, &body.scope, guild_id)?;
    if jmodguard::custom_rules::is_custom_id(&rule_id) && scope == GLOBAL_SCOPE {
        return Err(ApiError(anyhow::anyhow!(
            "custom rules cannot use global scope"
        )));
    }
    let write = super::configuration_write_scope(&app, &auth, guild_id, scope)?;
    let (request, target) = write.to_wires();
    app.commit_json_actor(
        dashboard_actor(&auth),
        db::ControlOp::DeleteRule {
            request,
            target,
            id: rule_id.clone(),
        },
    )
    .await?;
    Ok(Json(RuleMutationResponse {
        ok: true,
        config_patch: Some(RuleConfigPatch {
            kind: "rule",
            id: rule_id,
            scope: if scope == GLOBAL_SCOPE {
                "global"
            } else {
                "guild"
            },
            value: None,
            cleared_guild_override: None,
        }),
    }))
}

pub(crate) fn scope_from(
    app: &ApiState,
    auth: &AuthCtx,
    scope: &Option<String>,
    guild_id: u64,
) -> ApiResult<i64> {
    match scope.as_deref() {
        Some("global") => {
            // Same gate as path guild_id=0 — body scope must not bypass owner.
            require_bot_owner(app, auth)?;
            Ok(GLOBAL_SCOPE)
        }
        _ => Ok(guild_id as i64),
    }
}

// ---------------------------------------------------------------------------
// badwords
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct BadwordAddConfigPatch {
    pub kind: &'static str,
    pub operation: &'static str,
    pub value: db::BadwordView,
}

#[derive(Debug, Clone, Serialize)]
pub struct BadwordAddManyConfigPatch {
    pub kind: &'static str,
    pub operation: &'static str,
    pub ids: Vec<i64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum AddBadwordResponse {
    Single {
        ok: bool,
        id: i64,
        config_patch: BadwordAddConfigPatch,
    },
    Many {
        ok: bool,
        config_patch: BadwordAddManyConfigPatch,
    },
}

#[derive(Debug, Clone, Serialize)]
pub struct BadwordDeleteConfigPatch {
    pub kind: &'static str,
    pub operation: &'static str,
    pub id: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct DeleteBadwordResponse {
    pub ok: bool,
    pub config_patch: BadwordDeleteConfigPatch,
}

#[derive(Deserialize)]
pub struct BadwordBody {
    scope: Option<String>,
    pattern: Option<String>,
    words: Option<String>,
    note: Option<String>,
}

pub async fn list_badwords(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: axum::http::HeaderMap,
    Path(guild_id): Path<u64>,
) -> ApiResult<Json<Vec<db::BadwordView>>> {
    let auth = guild_scope_at(&app, &session, guild_id, GuildAccess::Dashboard).await?;
    super::check_page_enrollment(&auth, guild_id, &headers)?;
    let scope = super::configuration_scope(&app, &auth, guild_id)?;
    let words = db::list_enrolled_badwords(&app.db, scope).await?;
    let words: Vec<_> = words.iter().map(|w| w.with_status()).collect();
    Ok(Json(words))
}

pub async fn add_badword(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: axum::http::HeaderMap,
    Path(guild_id): Path<u64>,
    Json(body): Json<BadwordBody>,
) -> ApiResult<Json<AddBadwordResponse>> {
    let auth = guild_scope_at(&app, &session, guild_id, GuildAccess::Settings).await?;
    super::check_page_enrollment(&auth, guild_id, &headers)?;
    let scope = scope_from(&app, &auth, &body.scope, guild_id)?;
    let write = super::configuration_write_scope(&app, &auth, guild_id, scope)?;
    let (request, target) = write.to_wires();
    match (body.pattern, body.words) {
        (Some(pattern), None) => {
            let (_, id_body) = app
                .commit_json_actor(
                    dashboard_actor(&auth),
                    db::ControlOp::AddBadword {
                        request,
                        target,
                        pattern: pattern.clone(),
                        note: body.note.clone(),
                    },
                )
                .await?;
            let id: i64 = serde_json::from_value(id_body)?;
            let word = db::Badword {
                id,
                guild_id: scope,
                pattern,
                note: body.note,
            };
            Ok(Json(AddBadwordResponse::Single {
                ok: true,
                id,
                config_patch: BadwordAddConfigPatch {
                    kind: "badword",
                    operation: "add",
                    value: word.with_status(),
                },
            }))
        }
        (None, Some(words)) => {
            crate::normalize::badword_patterns(&words).map_err(|e| ApiError(anyhow::anyhow!(e)))?;
            let (_, ids) = app
                .commit_json_actor(
                    dashboard_actor(&auth),
                    db::ControlOp::AddBadwords {
                        request,
                        target,
                        words,
                        note: body.note,
                    },
                )
                .await?;
            let ids: Vec<i64> = serde_json::from_value(ids)?;
            Ok(Json(AddBadwordResponse::Many {
                ok: true,
                config_patch: BadwordAddManyConfigPatch {
                    kind: "badword",
                    operation: "add_many",
                    ids,
                },
            }))
        }
        _ => Err(ApiError(anyhow::anyhow!(
            "provide either words or one advanced regex pattern"
        ))),
    }
}

pub async fn delete_badword(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: axum::http::HeaderMap,
    Path((guild_id, word_id)): Path<(u64, i64)>,
) -> ApiResult<Json<DeleteBadwordResponse>> {
    let auth = guild_scope_at(&app, &session, guild_id, GuildAccess::Settings).await?;
    super::check_page_enrollment(&auth, guild_id, &headers)?;
    // Uniform "not found" for missing / wrong-guild / non-owner global — never
    // distinguish existence across scopes (error-oracle / IDOR probe).
    let not_found = || ApiError(anyhow::anyhow!("badword not found"));
    let Some(word) = db::get_badword_primary(&app.db, word_id).await? else {
        return Err(not_found());
    };
    let allowed = if word.guild_id == GLOBAL_SCOPE {
        is_bot_owner(&app, &auth)
    } else {
        word.guild_id == guild_id as i64
    };
    if !allowed {
        return Err(not_found());
    }
    // Post-auth miss (TOCTOU race / already deleted) must stay uniform — do not
    // surface guild-scoped DB wording if the layer ever diverges again.
    let write = super::configuration_write_scope(&app, &auth, guild_id, word.guild_id)?;
    let (request, target) = write.to_wires();
    match app
        .commit_json_actor(
            dashboard_actor(&auth),
            db::ControlOp::DeleteBadword {
                request,
                target,
                id: word_id,
            },
        )
        .await
    {
        Ok((_, _)) => Ok(Json(DeleteBadwordResponse {
            ok: true,
            config_patch: BadwordDeleteConfigPatch {
                kind: "badword",
                operation: "delete",
                id: word_id,
            },
        })),
        Err(e) if e.to_string().contains("badword not found") => Err(not_found()),
        Err(e) => Err(ApiError(e)),
    }
}

// ---------------------------------------------------------------------------
// commands
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct CommandListResponse {
    pub guild: Vec<(String, CommandDef)>,
    pub global: Vec<(String, CommandDef)>,
    pub commands: Vec<CommandConfigRow>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CommandDetailResponse {
    pub effective: Option<CommandDef>,
    pub guild_override: Option<CommandDef>,
    pub global: Option<CommandDef>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CreateCommandResponse {
    pub ok: bool,
    pub name: String,
}

#[derive(Deserialize)]
pub struct CommandBody {
    scope: Option<String>,
    data: CommandDef,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandEnabledBody {
    scope: Option<String>,
    enabled: bool,
}

#[derive(Deserialize)]
#[serde(untagged)]
pub enum CommandUpdate {
    Full(Box<CommandBody>),
    Enabled(CommandEnabledBody),
}

pub async fn list_commands(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: axum::http::HeaderMap,
    Path(guild_id): Path<u64>,
) -> ApiResult<Json<CommandListResponse>> {
    let auth = guild_scope_at(&app, &session, guild_id, GuildAccess::Dashboard).await?;
    super::check_page_enrollment(&auth, guild_id, &headers)?;
    let scope = super::configuration_scope(&app, &auth, guild_id)?;
    let layers = db::list_enrolled_commands(&app.db, scope).await?;
    let (g, gl) = (layers.guild, layers.global);
    let commands = command_config_rows(guild_id, &pairs_to_map(&gl), &pairs_to_map(&g));
    Ok(Json(CommandListResponse {
        guild: g,
        global: gl,
        commands,
    }))
}

fn pairs_to_map(rows: &[(String, CommandDef)]) -> std::collections::HashMap<String, CommandDef> {
    rows.iter().cloned().collect()
}

fn command_row_by_name<'a>(
    rows: &'a std::collections::HashMap<String, CommandDef>,
    name: &str,
) -> Option<&'a CommandDef> {
    rows.iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, command)| command)
}

fn guild_command_override<'a>(
    guild_id: u64,
    rows: &'a std::collections::HashMap<String, CommandDef>,
    name: &str,
) -> Option<&'a CommandDef> {
    if crate::defaults::is_builtin_primary_command_name(name) {
        (guild_id != 0)
            .then(|| crate::defaults::builtin_command_override(rows, name))
            .flatten()
    } else {
        command_row_by_name(rows, name)
    }
}

/// Config-bundle command entries. Raw stored rows stay on `guild_override` and
/// `global`. `effective` is the runtime registry for that name.
fn command_config_rows(
    guild_id: u64,
    global_commands: &std::collections::HashMap<String, CommandDef>,
    guild_commands: &std::collections::HashMap<String, CommandDef>,
) -> Vec<CommandConfigRow> {
    // Built-in overrides are per server; in the global scope the "guild" rows are global.
    let none = std::collections::HashMap::new();
    let overrides = if guild_id == 0 { &none } else { guild_commands };
    let baseline = crate::defaults::effective_command_registry(global_commands, &none);
    let effective = crate::defaults::effective_command_registry(global_commands, overrides);
    let mut names: Vec<String> = effective.keys().cloned().collect();
    names.sort();
    names
        .into_iter()
        .map(|name| {
            let def = &effective[&name];
            // Display only: built-ins take per-server overrides that keep their
            // shipped permission as a floor (#623).
            let shipped = crate::defaults::effective_builtin_command(&name, None);
            // In the global scope the "guild" rows are the global seeds, not overrides.
            // A built-in's server row counts only when it is a flagged override.
            let guild_row = guild_command_override(guild_id, guild_commands, &name).cloned();
            let global_row = command_row_by_name(global_commands, &name).cloned();
            let scope = if global_row.is_some() {
                "global"
            } else if guild_row.is_some() {
                "guild"
            } else {
                "default"
            };
            CommandConfigRow {
                default: baseline.get(&name).cloned(),
                name,
                scope,
                effective: def.clone(),
                guild_override: guild_row,
                global: global_row,
                builtin: shipped.is_some(),
                system_admin_only: def.behavior.is_system_admin_only(),
                min_permission: shipped.map(|cmd| cmd.permission),
            }
        })
        .collect()
}

pub async fn get_command(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: axum::http::HeaderMap,
    Path((guild_id, name)): Path<(u64, String)>,
) -> ApiResult<Json<CommandDetailResponse>> {
    let auth = guild_scope_at(&app, &session, guild_id, GuildAccess::Dashboard).await?;
    super::check_page_enrollment(&auth, guild_id, &headers)?;
    let scope = super::configuration_scope(&app, &auth, guild_id)?;
    let name = name.to_lowercase();
    let canonical = crate::defaults::builtin_command_for_label(&name).unwrap_or(name.as_str());
    // Effective aliases depend on peers. Read only the command section, with
    // both layers and membership verified in the existing primary snapshot.
    let layers = db::list_enrolled_commands(&app.db, scope).await?;
    let guild_map = pairs_to_map(&layers.guild);
    let global_map = pairs_to_map(&layers.global);
    let global = command_row_by_name(&global_map, canonical).cloned();
    let guild_override = if guild_id == 0 {
        // Preserve the raw global-context layer shape.
        global.clone()
    } else {
        guild_command_override(guild_id, &guild_map, canonical).cloned()
    };
    let none = std::collections::HashMap::new();
    let overrides = if guild_id == 0 { &none } else { &guild_map };
    let registry = crate::defaults::effective_command_registry(&global_map, overrides);
    let effective = registry.get(canonical).cloned();
    Ok(Json(CommandDetailResponse {
        effective,
        guild_override,
        global,
    }))
}

fn validate_command_descriptor(storage_name: &str, cmd: &CommandDef, scope: i64) -> ApiResult<()> {
    let valid_name = !cmd.name.is_empty()
        && cmd.name.len() <= 32
        && cmd
            .name
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-' || c == b'_');
    if !valid_name {
        return Err(ApiError(anyhow::anyhow!(
            "command name must be 1-32 lowercase ASCII letters, digits, hyphens, or underscores"
        )));
    }
    let description_len = cmd.description.chars().count();
    if !(1..=100).contains(&description_len) {
        return Err(ApiError(anyhow::anyhow!(
            "command description must be 1-100 characters"
        )));
    }
    if let Some(error) = crate::defaults::command_persist_error(storage_name, cmd, scope) {
        return Err(ApiError(anyhow::anyhow!(error)));
    }
    Ok(())
}

pub async fn put_command(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: axum::http::HeaderMap,
    Path((guild_id, name)): Path<(u64, String)>,
    Json(body): Json<CommandUpdate>,
) -> ApiResult<Json<OkResponse>> {
    let auth = guild_scope_at(&app, &session, guild_id, GuildAccess::Manage).await?;
    super::check_page_enrollment(&auth, guild_id, &headers)?;
    let name = name.to_lowercase();
    let requested_scope = match &body {
        CommandUpdate::Full(body) => &body.scope,
        CommandUpdate::Enabled(body) => &body.scope,
    };
    let scope = scope_from(&app, &auth, requested_scope, guild_id)?;
    let write = super::configuration_write_scope(&app, &auth, guild_id, scope)?;
    let (request, target) = write.to_wires();
    let actor_id = dashboard_actor(&auth);
    let op = match body {
        CommandUpdate::Full(body) => {
            let mut data = body.data;
            data.name = name.clone();
            validate_command_descriptor(&name, &data, scope)?;
            let command = crate::defaults::command_row_for_storage(&name, &data);
            db::ControlOp::UpsertCommand {
                request,
                target,
                name,
                command,
            }
        }
        CommandUpdate::Enabled(body) => db::ControlOp::SetCommandEnabled {
            request,
            target,
            name,
            enabled: body.enabled,
            actor_id,
        },
    };
    app.commit_json_actor(actor_id, op).await?;
    // No config_patch: the stored row is not the effective command. Overrides
    // are normalized and aliases resolve across commands (#623), so one save
    // can change other commands too. The dashboard reloads the configuration.
    Ok(Json(OkResponse { ok: true }))
}

pub async fn create_command(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: axum::http::HeaderMap,
    Path(guild_id): Path<u64>,
    Json(body): Json<CommandBody>,
) -> ApiResult<Json<CreateCommandResponse>> {
    let auth = guild_scope_at(&app, &session, guild_id, GuildAccess::Manage).await?;
    super::check_page_enrollment(&auth, guild_id, &headers)?;
    let scope = scope_from(&app, &auth, &body.scope, guild_id)?;
    let name = body.data.name.to_lowercase();
    let mut data = body.data;
    data.name = name.clone();
    validate_command_descriptor(&name, &data, scope)?;
    let data = crate::defaults::command_row_for_storage(&name, &data);
    let write = super::configuration_write_scope(&app, &auth, guild_id, scope)?;
    let (request, target) = write.to_wires();
    app.commit_json_actor(
        dashboard_actor(&auth),
        db::ControlOp::UpsertCommand {
            request,
            target,
            name: name.clone(),
            command: data,
        },
    )
    .await?;
    // No config_patch, as in `put_command`.
    Ok(Json(CreateCommandResponse { ok: true, name }))
}

pub async fn delete_command(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: axum::http::HeaderMap,
    Path((guild_id, name)): Path<(u64, String)>,
    Json(body): Json<ScopeBody>,
) -> ApiResult<Json<OkResponse>> {
    let auth = guild_scope_at(&app, &session, guild_id, GuildAccess::Manage).await?;
    super::check_page_enrollment(&auth, guild_id, &headers)?;
    let scope = scope_from(&app, &auth, &body.scope, guild_id)?;
    let write = super::configuration_write_scope(&app, &auth, guild_id, scope)?;
    let (request, target) = write.to_wires();
    app.commit_json_actor(
        dashboard_actor(&auth),
        db::ControlOp::DeleteCommand {
            request,
            target,
            name: name.to_lowercase(),
        },
    )
    .await?;
    Ok(Json(OkResponse { ok: true }))
}

// ---------------------------------------------------------------------------
// templates
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct TemplateListResponse {
    pub guild: Vec<(String, String)>,
    pub global: Vec<(String, String)>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TemplateDetailResponse {
    pub effective: Option<String>,
    pub guild_override: Option<String>,
    pub global: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TemplateConfigPatch {
    pub kind: &'static str,
    pub event: String,
    pub scope: &'static str,
    pub value: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TemplateMutationResponse {
    pub ok: bool,
    pub config_patch: TemplateConfigPatch,
}

#[derive(Deserialize)]
pub struct TemplateBody {
    scope: Option<String>,
    template: String,
}

pub async fn list_templates(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: axum::http::HeaderMap,
    Path(guild_id): Path<u64>,
) -> ApiResult<Json<TemplateListResponse>> {
    let auth = guild_scope_at(&app, &session, guild_id, GuildAccess::Dashboard).await?;
    super::check_page_enrollment(&auth, guild_id, &headers)?;
    let scope = super::configuration_scope(&app, &auth, guild_id)?;
    let layers = db::list_enrolled_templates(&app.db, scope).await?;
    Ok(Json(TemplateListResponse {
        guild: layers.guild,
        global: layers.global,
    }))
}

pub async fn get_template(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: axum::http::HeaderMap,
    Path((guild_id, event)): Path<(u64, String)>,
) -> ApiResult<Json<TemplateDetailResponse>> {
    let auth = guild_scope_at(&app, &session, guild_id, GuildAccess::Dashboard).await?;
    super::check_page_enrollment(&auth, guild_id, &headers)?;
    let scope = super::configuration_scope(&app, &auth, guild_id)?;
    let layers = db::get_enrolled_template(&app.db, scope, &event).await?;
    let (guild_override, global) = (layers.guild, layers.global);
    let def = crate::defaults::rendered_log_template(&event).map(str::to_string);
    let effective = guild_override.clone().or_else(|| global.clone()).or(def);
    Ok(Json(TemplateDetailResponse {
        effective,
        guild_override,
        global,
    }))
}

pub async fn put_template(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: axum::http::HeaderMap,
    Path((guild_id, event)): Path<(u64, String)>,
    Json(body): Json<TemplateBody>,
) -> ApiResult<Json<TemplateMutationResponse>> {
    let auth = guild_scope_at(&app, &session, guild_id, GuildAccess::Settings).await?;
    super::check_page_enrollment(&auth, guild_id, &headers)?;
    let scope = scope_from(&app, &auth, &body.scope, guild_id)?;
    if !crate::types::is_log_event(&event) {
        return Err(ApiError(anyhow::anyhow!("unknown event type `{event}`")));
    }
    // A supported cleanup variable is enough to opt in, so the same save
    // accepts custom Automod Delete templates with or without cleanup_total.
    let write = super::configuration_write_scope(&app, &auth, guild_id, scope)?;
    let (request, target) = write.to_wires();
    app.commit_json_actor(
        dashboard_actor(&auth),
        db::ControlOp::UpsertTemplate {
            request,
            target,
            event: event.clone(),
            template: body.template.clone(),
        },
    )
    .await?;
    Ok(Json(TemplateMutationResponse {
        ok: true,
        config_patch: TemplateConfigPatch {
            kind: "template",
            event,
            scope: if scope == GLOBAL_SCOPE {
                "global"
            } else {
                "guild"
            },
            value: Some(body.template),
        },
    }))
}

pub async fn delete_template(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: axum::http::HeaderMap,
    Path((guild_id, event)): Path<(u64, String)>,
    Json(body): Json<ScopeBody>,
) -> ApiResult<Json<TemplateMutationResponse>> {
    let auth = guild_scope_at(&app, &session, guild_id, GuildAccess::Settings).await?;
    super::check_page_enrollment(&auth, guild_id, &headers)?;
    let scope = scope_from(&app, &auth, &body.scope, guild_id)?;
    let write = super::configuration_write_scope(&app, &auth, guild_id, scope)?;
    let (request, target) = write.to_wires();
    app.commit_json_actor(
        dashboard_actor(&auth),
        db::ControlOp::DeleteTemplate {
            request,
            target,
            event: event.clone(),
        },
    )
    .await?;
    Ok(Json(TemplateMutationResponse {
        ok: true,
        config_patch: TemplateConfigPatch {
            kind: "template",
            event,
            scope: if scope == GLOBAL_SCOPE {
                "global"
            } else {
                "guild"
            },
            value: None,
        },
    }))
}

// ---------------------------------------------------------------------------
// log channels
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct LogFilterResponse {
    pub ignore: db::LogFilter,
}

#[derive(Debug, Clone, Serialize)]
pub struct LogChannelEntry {
    pub event: String,
    pub channel_id: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct LogChannelListResponse {
    pub guild: Vec<LogChannelEntry>,
    pub global: Vec<LogChannelEntry>,
}

#[derive(Debug, Clone, Serialize)]
pub struct LogChannelDetailResponse {
    pub effective: Option<String>,
    pub guild_override: Option<String>,
    pub global: Option<String>,
}

fn require_guild_log_channel(event: &str) -> ApiResult<()> {
    if event == crate::types::SYSTEM_LOG_EVENT {
        return Err(anyhow::anyhow!(
            "Use the System log channels page to manage this destination."
        )
        .into());
    }
    Ok(())
}

pub async fn put_log_filter(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: axum::http::HeaderMap,
    Path((guild_id, event)): Path<(u64, String)>,
    Json(filter): Json<db::LogFilter>,
) -> ApiResult<Json<LogFilterResponse>> {
    let auth = real_guild_scope(&app, &session, guild_id, GuildAccess::Settings).await?;
    super::check_page_enrollment(&auth, guild_id, &headers)?;
    require_guild_log_channel(&event)?;
    let scope = super::configuration_write_scope(&app, &auth, guild_id, guild_id as i64)?;
    let (request, target) = scope.to_wires();
    let (_, body) = app
        .commit_json_actor(
            dashboard_actor(&auth),
            db::ControlOp::PutLogFilter {
                request,
                target,
                event: event.clone(),
                filter,
            },
        )
        .await?;
    let filter: db::LogFilter = serde_json::from_value(body)?;
    Ok(Json(LogFilterResponse { ignore: filter }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LogChannelBody {
    request_id: String,
    scope: Option<String>,
    #[serde(deserialize_with = "crate::ids::de_i64")]
    channel_id: i64,
}

/// Wire-format log channel map: channel snowflakes as decimal strings.
fn log_channels_wire(rows: Vec<(String, i64)>) -> Vec<LogChannelEntry> {
    rows.into_iter()
        .map(|(event, channel_id)| LogChannelEntry {
            event,
            channel_id: channel_id.to_string(),
        })
        .collect()
}

pub async fn list_logchannels(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: axum::http::HeaderMap,
    Path(guild_id): Path<u64>,
) -> ApiResult<Json<LogChannelListResponse>> {
    let auth = guild_scope_at(&app, &session, guild_id, GuildAccess::Dashboard).await?;
    super::check_page_enrollment(&auth, guild_id, &headers)?;
    let scope = super::configuration_scope(&app, &auth, guild_id)?;
    let g = db::list_enrolled_log_channels(&app.db, scope).await?;
    Ok(Json(LogChannelListResponse {
        guild: log_channels_wire(g),
        global: Vec::new(),
    }))
}

pub async fn get_logchannel(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: axum::http::HeaderMap,
    Path((guild_id, event)): Path<(u64, String)>,
) -> ApiResult<Json<LogChannelDetailResponse>> {
    let auth = guild_scope_at(&app, &session, guild_id, GuildAccess::Dashboard).await?;
    super::check_page_enrollment(&auth, guild_id, &headers)?;
    require_guild_log_channel(&event)?;
    let scope = super::configuration_scope(&app, &auth, guild_id)?;
    let guild_override = db::list_enrolled_log_channels(&app.db, scope)
        .await?
        .into_iter()
        .find(|(e, _)| e == &event)
        .map(|(_, c)| c);
    let effective = guild_override;
    // Match guild_config: snowflakes as strings (never JS Number).
    Ok(Json(LogChannelDetailResponse {
        effective: effective.map(|c| c.to_string()),
        guild_override: guild_override.map(|c| c.to_string()),
        global: None,
    }))
}

pub async fn put_logchannel(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: axum::http::HeaderMap,
    Path((guild_id, event)): Path<(u64, String)>,
    Json(body): Json<LogChannelBody>,
) -> ApiResult<(StatusCode, Json<db::BotAction>)> {
    let auth = guild_scope_at(&app, &session, guild_id, GuildAccess::Settings).await?;
    super::check_page_enrollment(&auth, guild_id, &headers)?;
    require_guild_log_channel(&event)?;
    let scope = scope_from(&app, &auth, &body.scope, guild_id)?;
    if scope == GLOBAL_SCOPE {
        return Err(ApiError(anyhow::anyhow!(
            "log channels must be configured per guild"
        )));
    }
    if !crate::types::is_log_event(&event) {
        return Err(ApiError(anyhow::anyhow!("unknown event type `{event}`")));
    }
    enqueue_action(
        &app,
        guild_id,
        &auth,
        &body.request_id,
        Action::SetLogChannel {
            event,
            channel_id: Some(body.channel_id),
        },
    )
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClearLogChannelBody {
    scope: Option<String>,
    request_id: String,
}

pub async fn delete_logchannel(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: axum::http::HeaderMap,
    Path((guild_id, event)): Path<(u64, String)>,
    Json(body): Json<ClearLogChannelBody>,
) -> ApiResult<(StatusCode, Json<db::BotAction>)> {
    let auth = guild_scope_at(&app, &session, guild_id, GuildAccess::Settings).await?;
    super::check_page_enrollment(&auth, guild_id, &headers)?;
    require_guild_log_channel(&event)?;
    let scope = scope_from(&app, &auth, &body.scope, guild_id)?;
    if scope == GLOBAL_SCOPE {
        return Err(ApiError(anyhow::anyhow!(
            "log channels must be configured per guild"
        )));
    }
    enqueue_action(
        &app,
        guild_id,
        &auth,
        &body.request_id,
        Action::SetLogChannel {
            event,
            channel_id: None,
        },
    )
    .await
}

// ---------------------------------------------------------------------------
// copy from another server
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct CopyConfigResponse {
    pub ok: bool,
    pub copied: Vec<String>,
    pub skipped_badwords: usize,
    pub skipped_logchannels: bool,
    pub nickname_applied: Option<bool>,
    pub nickname_queued: bool,
    pub nickname_error: Option<String>,
}

#[derive(Deserialize)]
pub struct CopyBody {
    #[serde(deserialize_with = "crate::ids::de_u64")]
    from_guild_id: u64,
    from_enrollment_id: Option<String>,
    sections: Vec<String>,
}

#[tracing::instrument(
    name = "api.copy_config",
    skip_all,
    fields(guild_id = guild_id, from_guild_id = body.from_guild_id)
)]
pub async fn copy_config(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: axum::http::HeaderMap,
    Path(guild_id): Path<u64>,
    Json(body): Json<CopyBody>,
) -> ApiResult<Json<CopyConfigResponse>> {
    // One permission snapshot checks both servers; global destinations still
    // require the independent session-owner gate.
    let auth =
        super::require_auth_for_guilds(&app, &session, &[guild_id, body.from_guild_id]).await?;
    let dest = if guild_id == 0 {
        super::session_owner(&app, &session).await?
    } else {
        super::manage_guild_from_auth(&app, auth.clone(), guild_id).await?
    };
    super::check_page_enrollment(&dest, guild_id, &headers)?;
    let source = super::manage_guild_from_auth(&app, auth, body.from_guild_id)
        .await
        .map_err(|error| {
            if error.0.is::<super::GuildAccessError>() {
                error
            } else {
                ApiError(anyhow::anyhow!("you cannot manage the source server"))
            }
        })?;

    super::check_enrollment_token(
        &source,
        body.from_guild_id,
        body.from_enrollment_id.as_deref(),
    )?;
    let wants_settings = body.sections.iter().any(|s| s == "settings" || s == "all");

    // Settings copy atomically commits the desired nickname and outbox row;
    // the bot applies Discord from that durable state.
    let nickname_queued = wants_settings && guild_id != 0;
    let (_, copied) = app
        .commit_json_actor(
            dashboard_actor(&dest),
            db::ControlOp::CopyGuildConfig {
                source: super::configuration_scope(&app, &source, body.from_guild_id)?.to_wire(),
                destination: super::configuration_scope(&app, &dest, guild_id)?.to_wire(),
                sections: body.sections,
            },
        )
        .await?;
    let result: db::CopyAck = serde_json::from_value(copied)?;

    Ok(Json(CopyConfigResponse {
        ok: true,
        copied: result.copied,
        skipped_badwords: result.skipped_badwords,
        skipped_logchannels: result.skipped_logchannels,
        nickname_applied: None,
        nickname_queued,
        nickname_error: None,
    }))
}

// ---------------------------------------------------------------------------
// tools / lookups
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct BadwordMatchItem {
    pub label: String,
    pub source: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub struct TestBadwordsResponse {
    pub matched: bool,
    pub matches: Vec<BadwordMatchItem>,
    pub invalid_patterns: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct TestRegexResponse {
    pub raw_match: bool,
    pub normalized_match: bool,
    pub normalized_sample: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum EventsResponse {
    Legacy(Vec<db::EventRow>),
    Paged {
        events: Vec<db::EventRow>,
        names: BTreeMap<String, DirectoryNameEntry>,
        next_cursor: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize)]
pub struct BansResponse {
    pub bans: Vec<db::BanRow>,
    pub names: BTreeMap<String, DirectoryNameEntry>,
    pub total: Option<i64>,
    pub next_cursor: Option<String>,
    pub moderators: Vec<db::BanListModerator>,
}

#[derive(Debug, Clone, Serialize)]
pub struct GuildStatsResponse {
    #[serde(flatten)]
    pub stats: db::Stats,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cases: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct GuildAnalyticsModerator {
    #[serde(serialize_with = "crate::ids::ser_i64_str")]
    pub(super) moderator_id: i64,
    pub(super) count: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) name: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct GuildAnalyticsResponse {
    pub(super) window_days: i64,
    pub(super) series: Vec<db::AnalyticsPoint>,
    pub(super) previous: db::PreviousTotals,
    pub(super) top_rules: Vec<db::RankedCount>,
    pub(super) mod_action_kinds: Vec<db::RankedCount>,
    pub(super) moderators: Vec<GuildAnalyticsModerator>,
    pub(super) heatmap: Vec<[i64; 3]>,
    pub(super) members: Option<db::guild_data::DirectoryTotals>,
}

#[derive(Deserialize)]
pub struct TestBadwordsBody {
    sample: String,
    words: Option<String>,
    pattern: Option<String>,
}

/// Detection preview uses the same saved patterns and raw/normalized/compact
/// predicate as automod. Rule actions and exemptions are configured separately.
pub async fn test_badwords(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: axum::http::HeaderMap,
    Path(guild_id): Path<u64>,
    Json(body): Json<TestBadwordsBody>,
) -> ApiResult<Json<TestBadwordsResponse>> {
    let auth = guild_scope_at(&app, &session, guild_id, GuildAccess::Settings).await?;
    super::check_page_enrollment(&auth, guild_id, &headers)?;
    let scope = super::configuration_scope(&app, &auth, guild_id)?;
    if body.sample.len() > crate::normalize::USER_REGEX_MAX_SAMPLE_BYTES {
        return Err(ApiError(anyhow::anyhow!(
            "sample too long (max 4096 bytes)"
        )));
    }
    let draft = match (body.words, body.pattern) {
        (Some(words), None) => {
            crate::normalize::badword_patterns(&words).map_err(|e| ApiError(anyhow::anyhow!(e)))?
        }
        (None, Some(pattern)) => {
            crate::normalize::compile_user_regex(&pattern)
                .map_err(|e| ApiError(anyhow::anyhow!(e)))?;
            vec![pattern]
        }
        (None, None) => Vec::new(),
        _ => {
            return Err(ApiError(anyhow::anyhow!(
                "provide either words or one advanced regex pattern"
            )));
        }
    };
    let saved = db::list_enrolled_badwords(&app.db, scope).await?;
    let normalized = crate::normalize::normalize_lenient(&body.sample);
    let mut matches = Vec::new();
    let mut invalid_patterns = 0;
    for (pattern, source) in saved
        .iter()
        .map(|row| (&row.pattern, "saved"))
        .chain(draft.iter().map(|pattern| (pattern, "draft")))
    {
        match crate::normalize::compile_user_regex(pattern) {
            Ok(re) => {
                if crate::normalize::matches_badword(&body.sample, &normalized, &re) {
                    matches.push(BadwordMatchItem {
                        label: crate::normalize::badword_literal(pattern)
                            .unwrap_or_else(|| format!("Regex · {pattern}")),
                        source,
                    });
                }
            }
            Err(_) => invalid_patterns += 1,
        }
    }
    Ok(Json(TestBadwordsResponse {
        matched: !matches.is_empty(),
        matches,
        invalid_patterns,
    }))
}

#[derive(Deserialize)]
pub struct TestRegexBody {
    pattern: String,
    sample: String,
}

pub async fn test_regex(
    State(app): State<Arc<ApiState>>,
    session: Session,
    Path(guild_id): Path<u64>,
    Json(body): Json<TestRegexBody>,
) -> ApiResult<Json<TestRegexResponse>> {
    let _auth = real_guild_scope(&app, &session, guild_id, GuildAccess::Settings).await?;
    if body.sample.len() > crate::normalize::USER_REGEX_MAX_SAMPLE_BYTES {
        return Err(ApiError(anyhow::anyhow!(
            "sample too long (max {} bytes)",
            crate::normalize::USER_REGEX_MAX_SAMPLE_BYTES
        )));
    }
    let re = crate::normalize::compile_user_regex(&body.pattern)
        .map_err(|e| ApiError(anyhow::anyhow!(e)))?;
    let normalized = crate::normalize::normalize_lenient(&body.sample);
    Ok(Json(TestRegexResponse {
        raw_match: re.is_match(&body.sample),
        normalized_match: re.is_match(&normalized),
        normalized_sample: normalized,
    }))
}

#[derive(Deserialize)]
pub struct BansQuery {
    pub(super) limit: Option<i64>,
    pub(super) reason: Option<String>,
    #[serde(default)]
    pub(super) skip_metadata: bool,
    #[serde(flatten)]
    pub(super) list: super::list_controls::ListQuery<db::BanListSort, db::BanListStatus>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct BanCursor {
    context: String,
    anchor: db::BanListAnchor,
}

fn ban_list_subject(raw: Option<&str>) -> ApiResult<Option<db::BanListSubject>> {
    use super::list_controls::{bounded_list_text, parse_user_id};
    let Some(subject) = bounded_list_text(raw)? else {
        return Ok(None);
    };
    if subject.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(parse_user_id(Some(&subject))?.map(db::BanListSubject::Id));
    }
    Ok(Some(db::BanListSubject::Name(subject)))
}

#[derive(Deserialize)]
pub struct EventsQuery {
    pub(super) event: Option<String>,
    #[serde(default, deserialize_with = "crate::ids::de_opt_u64")]
    pub(super) user: Option<u64>,
    pub(super) limit: Option<i64>,
    // The Audit Log has no outcome filter; the shared parameter is ignored.
    #[serde(flatten)]
    pub(super) list: super::list_controls::ListQuery<db::EventListSort, serde::de::IgnoredAny>,
}

/// Directory members whose names or IDs match `text`, for the Audit Log's
/// name search. Events store only IDs, so names resolve here first.
async fn directory_user_ids(
    app: &ApiState,
    enrollment: db::GuildEnrollment,
    text: &str,
) -> anyhow::Result<Vec<i64>> {
    use crate::db::guild_data::{MemberQuery, MemberSort, MemberStatusFilter};
    let (store, scope) = app.tenant.live(enrollment).await?;
    let page = store
        .list_members(
            scope,
            MemberQuery {
                q: Some(text.to_owned()),
                status: MemberStatusFilter::All,
                joined_from_ms: None,
                joined_to_ms: None,
                sort: MemberSort::UserId,
                descending: false,
                after: None,
                limit: db::DASHBOARD_LIST_PAGE_LIMIT,
                include_total: false,
            },
        )
        .await?;
    Ok(page
        .members
        .iter()
        .filter_map(|member| member.user_id.parse().ok())
        .collect())
}

/// An Audit Log person filter: the typed ID, or every directory member the
/// name matches.
async fn event_person_ids(
    app: &ApiState,
    enrollment: &db::GuildEnrollment,
    person: Option<db::BanListSubject>,
    label: &str,
) -> ApiResult<Option<Vec<i64>>> {
    match person {
        None => Ok(None),
        Some(db::BanListSubject::Id(id)) => Ok(Some(vec![id])),
        Some(db::BanListSubject::Name(name)) => directory_user_ids(app, enrollment.clone(), &name)
            .await
            .map(Some)
            .map_err(|_| {
                ApiError(anyhow::anyhow!(
                    "{label} names need the member directory, which is unavailable. Filter by user ID instead."
                ))
            }),
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct EventCursor {
    context: String,
    anchor: db::EventListAnchor,
}

pub async fn events(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: axum::http::HeaderMap,
    Path(guild_id): Path<u64>,
    Query(query): Query<EventsQuery>,
) -> ApiResult<Json<EventsResponse>> {
    super::list_controls::within_list_deadline(
        "Audit Log",
        events_inner(&app, &session, &headers, guild_id, query),
    )
    .await
}

async fn events_inner(
    app: &Arc<ApiState>,
    session: &Session,
    headers: &axum::http::HeaderMap,
    guild_id: u64,
    query: EventsQuery,
) -> ApiResult<Json<EventsResponse>> {
    use super::list_controls::{
        SortDirection, check_cursor_context, cursor_context, decode_cursor, encode_cursor,
    };
    let auth = real_guild_scope(app, session, guild_id, GuildAccess::Dashboard).await?;
    super::check_page_enrollment(&auth, guild_id, headers)?;
    let enrollment = super::authorized_enrollment(&auth, guild_id)?;
    let user_id = query
        .user
        .map(i64::try_from)
        .transpose()
        .map_err(|_| ApiError(anyhow::anyhow!("invalid user id")))?;
    let limit = query.limit.unwrap_or(50);
    let EventsQuery {
        event,
        list: mut raw,
        ..
    } = query;
    // Older dashboards request only `event`, `user` and a limit and expect an array.
    let shared = [
        &raw.after,
        &raw.subject,
        &raw.actor,
        &raw.q,
        &raw.from,
        &raw.to,
    ];
    if raw.sort.is_none() && raw.dir.is_none() && shared.iter().all(|value| value.is_none()) {
        let rows = db::query_enrolled_events(&app.db, enrollment, event.as_deref(), user_id, limit)
            .await?;
        return Ok(Json(EventsResponse::Legacy(rows)));
    }
    // Both people accept a user ID or a directory name.
    let actor = ban_list_subject(raw.actor.take().as_deref())?;
    let list = raw.validate_with_subject(
        db::EventListSort::Date,
        SortDirection::Desc,
        ban_list_subject,
    )?;
    if user_id.is_some() && list.subject.is_some() {
        return Err(ApiError(anyhow::anyhow!(
            "use either user or subject, not both"
        )));
    }
    let subject = list.subject.or(user_id.map(db::BanListSubject::Id));
    // Fold names as the directory does. `q` also matches event text with
    // SQLite's ASCII-only folding, so it keeps every non-ASCII case difference.
    let person_key = |person: &Option<db::BanListSubject>| match person {
        Some(db::BanListSubject::Id(id)) => (Some(*id), None),
        Some(db::BanListSubject::Name(name)) => (None, Some(name.to_lowercase())),
        None => (None, None),
    };
    let context = cursor_context((
        &enrollment,
        &event,
        person_key(&subject),
        person_key(&actor),
        list.q.as_deref().map(str::to_ascii_lowercase),
        list.from_ms,
        list.until_ms,
    ))?;
    let after = list
        .after
        .as_deref()
        .map(|token| {
            let cursor: EventCursor = decode_cursor(token, "events", list.sort, list.dir)?;
            check_cursor_context(&cursor.context, &context)?;
            Ok::<_, ApiError>(cursor.anchor)
        })
        .transpose()?;
    let subject = event_person_ids(app, &enrollment, subject, "User").await?;
    let actor = event_person_ids(app, &enrollment, actor, "Actor").await?;
    // An unavailable directory still searches IDs, event names and reasons.
    let q_people = match &list.q {
        Some(q) => directory_user_ids(app, enrollment.clone(), q)
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(
                    guild_id,
                    "Audit Log search left out directory names: {error:#}"
                );
                Vec::new()
            }),
        None => Vec::new(),
    };
    let page = db::page_enrolled_events(
        &app.db,
        enrollment.clone(),
        db::EventListRequest {
            filters: db::EventListFilters {
                event_type: event,
                subject,
                actor,
                q: list.q,
                q_people,
                from_ms: list.from_ms,
                until_ms: list.until_ms,
            },
            sort: list.sort,
            descending: list.dir == SortDirection::Desc,
            after,
            limit,
        },
    )
    .await?;
    let next = page
        .next
        .map(|anchor| {
            encode_cursor(
                "events",
                list.sort,
                list.dir,
                EventCursor { context, anchor },
            )
        })
        .transpose()?;
    // Presentation only, as on Bans: directory names for the people on these
    // rows. An unavailable directory leaves them out instead of failing the read.
    let people = page
        .rows
        .iter()
        .flat_map(|row| [row.user_id, row.actor_id])
        .flatten()
        .collect::<Vec<_>>();
    let names = super::cases::live_directory_names(app, enrollment, people).await;
    Ok(Json(EventsResponse::Paged {
        events: page.rows,
        names,
        next_cursor: next,
    }))
}

pub async fn bans(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: axum::http::HeaderMap,
    Path(guild_id): Path<u64>,
    Query(query): Query<BansQuery>,
) -> ApiResult<Json<BansResponse>> {
    super::list_controls::within_list_deadline(
        "Bans",
        bans_inner(&app, &session, &headers, guild_id, query),
    )
    .await
}

async fn bans_inner(
    app: &Arc<ApiState>,
    session: &Session,
    headers: &axum::http::HeaderMap,
    guild_id: u64,
    query: BansQuery,
) -> ApiResult<Json<BansResponse>> {
    let auth = real_guild_scope(app, session, guild_id, GuildAccess::Dashboard).await?;
    super::check_page_enrollment(&auth, guild_id, headers)?;
    let enrollment = super::authorized_enrollment(&auth, guild_id)?;
    use super::list_controls::{
        SortDirection, bounded_list_text, check_cursor_context, cursor_context, decode_cursor,
        encode_cursor,
    };
    let list = query.list.validate_with_subject(
        db::BanListSort::Date,
        SortDirection::Desc,
        ban_list_subject,
    )?;
    let filters = db::BanListFilters {
        subject: list.subject,
        actor: list.actor,
        status: list.outcome,
        reason: bounded_list_text(query.reason.as_deref())?,
        q: list.q,
        from_ms: list.from_ms,
        until_ms: list.until_ms,
    };
    // Match SQLite's ASCII case folding for the text filters.
    let subject = match &filters.subject {
        Some(db::BanListSubject::Id(id)) => (Some(*id), None),
        Some(db::BanListSubject::Name(name)) => (None, Some(name.to_ascii_lowercase())),
        None => (None, None),
    };
    let context = cursor_context((
        guild_id,
        subject,
        filters.actor,
        filters.status,
        filters.reason.as_deref().map(str::to_ascii_lowercase),
        filters.q.as_deref().map(str::to_ascii_lowercase),
        filters.from_ms,
        filters.until_ms,
    ))?;
    let after = list
        .after
        .as_deref()
        .map(|token| {
            let cursor: BanCursor = decode_cursor(token, "bans", list.sort, list.dir)?;
            check_cursor_context(&cursor.context, &context)?;
            Ok::<_, ApiError>(cursor.anchor)
        })
        .transpose()?;
    let page = db::page_enrolled_bans(
        &app.db,
        enrollment.clone(),
        db::BanListRequest {
            filters,
            sort: list.sort,
            descending: list.dir == SortDirection::Desc,
            after,
            limit: query.limit.unwrap_or(100),
            skip_metadata: query.skip_metadata,
        },
    )
    .await?;
    let next = page
        .next
        .map(|anchor| encode_cursor("bans", list.sort, list.dir, BanCursor { context, anchor }))
        .transpose()?;
    // Presentation only, as on the Cases list: names the member directory
    // recorded for the people on these rows. An unavailable directory leaves
    // them out instead of failing the read.
    let people = page
        .rows
        .iter()
        .flat_map(|row| [Some(row.user_id), row.moderator_id, row.reason_edited_by])
        .flatten()
        .collect::<Vec<_>>();
    let names = super::cases::live_directory_names(app, enrollment, people).await;
    Ok(Json(BansResponse {
        bans: page.rows,
        names,
        total: page.total,
        next_cursor: next,
        moderators: page.moderators,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnbanBody {
    request_id: String,
    #[serde(deserialize_with = "crate::ids::de_u64")]
    user_id: u64,
    reason: Option<String>,
}

#[tracing::instrument(
    name = "api.unban",
    skip_all,
    fields(guild_id = guild_id, target_user_id = body.user_id)
)]
pub async fn unban(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: axum::http::HeaderMap,
    Path(guild_id): Path<u64>,
    Json(body): Json<UnbanBody>,
) -> ApiResult<(StatusCode, Json<db::BotAction>)> {
    let auth = super::authorize_ban_members(&app, &session, guild_id).await?;
    super::check_page_enrollment(&auth, guild_id, &headers)?;
    let reason = body.reason.unwrap_or_else(|| "unbanned via WebUI".into());

    let user_id =
        i64::try_from(body.user_id).map_err(|_| ApiError(anyhow::anyhow!("invalid user id")))?;
    enqueue_action(
        &app,
        guild_id,
        &auth,
        &body.request_id,
        Action::Unban { user_id, reason },
    )
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BanBody {
    pub(super) request_id: String,
    #[serde(deserialize_with = "crate::ids::de_u64")]
    pub(super) user_id: u64,
    pub(super) reason: Option<String>,
    #[serde(default)]
    pub(super) delete_message_days: u8,
    #[serde(default)]
    pub(super) duration_minutes: Option<u32>,
}

/// Queue a real Discord ban. The bot rechecks the requester and the target,
/// and records the ban and its case only after Discord confirms it.
#[tracing::instrument(
    name = "api.ban",
    skip_all,
    fields(guild_id = guild_id, target_user_id = body.user_id)
)]
pub async fn ban(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: axum::http::HeaderMap,
    Path(guild_id): Path<u64>,
    Json(body): Json<BanBody>,
) -> ApiResult<(StatusCode, Json<db::BotAction>)> {
    let auth = super::authorize_ban_members(&app, &session, guild_id).await?;
    super::check_page_enrollment(&auth, guild_id, &headers)?;
    let reason = body
        .reason
        .map(|reason| reason.trim().to_owned())
        .filter(|reason| !reason.is_empty())
        .unwrap_or_else(|| "banned via WebUI".into());
    let user_id =
        i64::try_from(body.user_id).map_err(|_| ApiError(anyhow::anyhow!("invalid user id")))?;
    enqueue_action(
        &app,
        guild_id,
        &auth,
        &body.request_id,
        Action::Ban {
            user_id,
            reason,
            delete_message_days: body.delete_message_days,
            duration_minutes: body.duration_minutes,
        },
    )
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BanReasonBody {
    pub(super) reason: String,
}

/// Replace the jModGuard reason shown for one ban. Only our record changes:
/// Discord keeps the reason it was given and the original stays on the row.
#[tracing::instrument(
    name = "api.edit_ban_reason",
    skip_all,
    fields(guild_id = guild_id, ban_id = ban_id)
)]
pub async fn edit_ban_reason(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: axum::http::HeaderMap,
    Path((guild_id, ban_id)): Path<(u64, i64)>,
    Json(body): Json<BanReasonBody>,
) -> ApiResult<Json<db::BanReasonEdit>> {
    let auth = super::authorize_ban_members(&app, &session, guild_id).await?;
    super::check_page_enrollment(&auth, guild_id, &headers)?;
    let enrollment = super::authorized_enrollment(&auth, guild_id)?;
    let reason = db::ban_reason_edit_text(&body.reason)?;
    let actor = i64::try_from(auth.discord_user_id())
        .map_err(|_| ApiError(anyhow::anyhow!("invalid actor id")))?;
    let (_, edit) = app
        .commit_json_actor(
            actor,
            db::ControlOp::EditBanReason {
                scope: db::ConfigurationScope::Guild(enrollment).to_wire(),
                ban_id,
                actor_id: actor,
                reason,
            },
        )
        .await?;
    let edit: db::BanReasonEdit = serde_json::from_value(edit)?;
    Ok(Json(edit))
}

pub async fn stats(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: axum::http::HeaderMap,
    Path(guild_id): Path<u64>,
) -> ApiResult<Json<GuildStatsResponse>> {
    let auth = real_guild_scope(&app, &session, guild_id, GuildAccess::Dashboard).await?;
    super::check_page_enrollment(&auth, guild_id, &headers)?;
    let enrollment = super::authorized_enrollment(&auth, guild_id)?;
    // Guild-scoped only — never expose cross-guild aggregates to a guild admin.
    let stats = db::enrolled_guild_stats(&app.db, enrollment.clone()).await?;
    let cases = super::cases::case_count(&app, enrollment).await?;
    Ok(Json(GuildStatsResponse { stats, cases }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AnalyticsQuery {
    days: Option<i64>,
}

/// Every analytics panel for this guild and one range (7, 30 or 90 days), in
/// the captured active membership. All data comes from stored records: one
/// core aggregate statement plus one guild-store statement for the member
/// directory size and stored moderator names. When the directory is
/// unavailable (for example during a bot outage) `members` is null, names are
/// absent and the rest still answers. Complete answers are cached briefly per
/// membership and range after authorization.
pub async fn analytics(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: axum::http::HeaderMap,
    Path(guild_id): Path<u64>,
    Query(query): Query<AnalyticsQuery>,
) -> ApiResult<Response> {
    let auth = real_guild_scope(&app, &session, guild_id, GuildAccess::Dashboard).await?;
    super::check_page_enrollment(&auth, guild_id, &headers)?;
    let enrollment = super::authorized_enrollment(&auth, guild_id)?;
    let days = query.days.unwrap_or(db::ANALYTICS_DEFAULT_WINDOW_DAYS);
    if !db::ANALYTICS_RANGES.contains(&days) {
        return Err(ApiError(anyhow::anyhow!(
            "analytics range must be 7, 30 or 90 days"
        )));
    }
    let key = (enrollment.guild_id, enrollment.id.clone(), days);
    let json_response = |body: Bytes| {
        (
            [(CONTENT_TYPE, HeaderValue::from_static("application/json"))],
            body,
        )
            .into_response()
    };
    #[cfg(test)]
    let load_probe = super::enrollment_tests::analytics_request_started(&key);
    use super::state::{AnalyticsLoad, AnalyticsLoadResult};
    let leader = loop {
        if let Some(cached) = app.analytics_cache.get(&key, std::time::Instant::now()) {
            return Ok(json_response(cached));
        }
        match app.analytics_cache.join_load(&key) {
            AnalyticsLoad::Leader(guard) => break Some(guard),
            AnalyticsLoad::Follower(mut result) => {
                let outcome = result
                    .wait_for(Option::is_some)
                    .await
                    .ok()
                    .and_then(|value| value.clone());
                match outcome {
                    Some(AnalyticsLoadResult::Response(body)) => return Ok(json_response(body)),
                    // A failed core read leaves no usable response to share.
                    Some(AnalyticsLoadResult::Unavailable) => break None,
                    // An abandoned request lets waiting readers elect one replacement.
                    None => continue,
                }
            }
            AnalyticsLoad::Independent => break None,
        }
    };
    // A complete response can arrive between the original miss and joining.
    if let Some(cached) = app.analytics_cache.get(&key, std::time::Instant::now()) {
        if let Some(leader) = leader {
            leader.publish_response(&cached);
        }
        return Ok(json_response(cached));
    }
    #[cfg(test)]
    if let Some(probe) = load_probe {
        probe.before_aggregate().await;
    }
    let result = match db::enrolled_guild_analytics(&app.db, enrollment.clone(), days).await {
        Ok(result) => result,
        Err(error) => {
            if let Some(leader) = leader {
                leader.unavailable();
            }
            return Err(error.into());
        }
    };
    let moderator_ids = result.moderators.iter().map(|m| m.moderator_id).collect();
    let directory = match app.tenant.live(enrollment).await {
        Ok((store, scope)) => store
            .directory_totals_with_names(scope, moderator_ids)
            .await
            .ok(),
        Err(_) => None,
    };
    let complete = directory.is_some();
    let (members, names) = match directory {
        Some((totals, names)) => (
            Some(totals),
            names
                .into_iter()
                .collect::<std::collections::HashMap<i64, String>>(),
        ),
        None => (None, std::collections::HashMap::new()),
    };
    let moderators = result
        .moderators
        .into_iter()
        .map(|row| GuildAnalyticsModerator {
            name: names.get(&row.moderator_id).cloned(),
            moderator_id: row.moderator_id,
            count: row.count,
        })
        .collect();
    let payload = GuildAnalyticsResponse {
        window_days: result.window_days,
        series: result.series,
        previous: result.previous,
        top_rules: result.top_rules,
        mod_action_kinds: result.mod_action_kinds,
        moderators,
        heatmap: result.heatmap,
        members,
    };
    let body = match serde_json::to_vec(&payload) {
        Ok(encoded) => Bytes::from(encoded.into_boxed_slice()),
        Err(error) => {
            if let Some(leader) = leader {
                leader.unavailable();
            }
            return Ok((StatusCode::INTERNAL_SERVER_ERROR, error.to_string()).into_response());
        }
    };
    if complete {
        app.analytics_cache
            .put(key.clone(), body.clone(), std::time::Instant::now());
    }
    if let Some(leader) = leader {
        // Joined readers can use a partial result while later reads retry it.
        leader.publish_response(&body);
    }
    Ok(json_response(body))
}

pub(super) async fn enqueue_action(
    app: &Arc<ApiState>,
    guild: u64,
    auth: &AuthCtx,
    request: &str,
    action: Action,
) -> ApiResult<(StatusCode, Json<db::BotAction>)> {
    action.validate()?;
    let enrollment = super::authorized_enrollment(auth, guild)?;
    let actor = i64::try_from(auth.discord_user_id())
        .map_err(|_| ApiError(anyhow::anyhow!("invalid actor id")))?;
    let (_, job_body) = app
        .commit_json_actor(
            actor,
            db::ControlOp::EnqueueBotAction {
                enrollment,
                actor,
                request: request.to_owned(),
                action,
                now: chrono::Utc::now().timestamp(),
                limits: app.cfg.actions.clone(),
            },
        )
        .await
        .map_err(|error| {
            if error.is::<db::EnrollmentChanged>() {
                return ApiError(crate::bot_actions::RequestKeyError::EnrollmentChanged.into());
            }
            if error.is::<db::EnrollmentUnverified>()
                || error.is::<crate::bot_actions::RequestKeyError>()
            {
                return ApiError(error);
            }
            tracing::warn!("bot action admission failed: {error:#}");
            ApiError(anyhow::anyhow!(
                "Could not queue action. Check pending actions and retry using the same request ID."
            ))
        })?;
    let job: db::BotAction = serde_json::from_value(job_body)?;
    Ok((StatusCode::ACCEPTED, Json(job)))
}

/// Log-channel work follows the guild's settings: a role-mapped dashboard
/// level may see it and a settings level may also cancel it.
fn can_access_action(auth: &AuthCtx, guild: u64, action: &Action, need: GuildAccess) -> bool {
    match action {
        Action::Ban { .. } | Action::Unban { .. } => auth.can_ban_members(guild),
        Action::SetLogChannel { .. } => {
            !action.changes_system_log_channel()
                && auth
                    .guild_access(guild)
                    .is_some_and(|access| access >= need)
        }
        Action::MemberSync { .. } => auth.can_manage(guild),
        // Owner-only platform action; never exposed through guild dashboards.
        Action::LeaveGuild {} => false,
    }
}

pub async fn actions(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: axum::http::HeaderMap,
    Path(guild): Path<u64>,
) -> ApiResult<Json<Vec<db::BotAction>>> {
    let auth = super::authorize_actions(&app, &session, guild, "actions not available").await?;
    let enrollment = super::authorized_enrollment(&auth, guild)?;
    super::check_page_enrollment(&auth, guild, &headers)?;
    let mut jobs = db::recent_enrolled_bot_actions(&app.db, &enrollment).await?;
    jobs.retain(|j| can_access_action(&auth, guild, &j.action, GuildAccess::Dashboard));
    Ok(Json(jobs))
}

#[tracing::instrument(name = "api.cancel_action", skip_all, fields(guild_id = guild))]
pub async fn cancel_action(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: axum::http::HeaderMap,
    Path((guild, id)): Path<(u64, String)>,
) -> ApiResult<Json<OkResponse>> {
    let auth = super::authorize_actions(&app, &session, guild, "action not available").await?;
    let enrollment = super::authorized_enrollment(&auth, guild)?;
    super::check_page_enrollment(&auth, guild, &headers)?;
    let job = db::enrolled_bot_action(&app.db, &enrollment, &id)
        .await?
        .ok_or_else(|| ApiError(anyhow::anyhow!("action not available")))?;
    if !can_access_action(&auth, guild, &job.action, GuildAccess::Settings) {
        return Err(ApiError(anyhow::anyhow!("action not available")));
    }
    let actor = i64::try_from(auth.discord_user_id())
        .map_err(|_| ApiError(anyhow::anyhow!("invalid actor id")))?;
    let (_, cancelled) = app
        .commit_json_actor(
            actor,
            db::ControlOp::CancelBotAction {
                enrollment,
                id: id.clone(),
            },
        )
        .await?;
    if !serde_json::from_value::<bool>(cancelled)? {
        return Err(ApiError(anyhow::anyhow!(
            "only unstarted work can be cancelled; log-channel work can also be cleared while running or unknown"
        )));
    }
    Ok(Json(OkResponse { ok: true }))
}

#[cfg(test)]
mod tests {
    use super::{SettingsBody, SettingsOverrideWire, SettingsWire, log_channels_wire};

    #[test]
    fn log_channels_wire_stringifies_snowflake_channel_ids() {
        let snow = 9_007_199_254_740_993i64;
        let out = log_channels_wire(vec![("message_delete".into(), snow)]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].event, "message_delete");
        assert_eq!(out[0].channel_id, "9007199254740993");
        let wire = serde_json::to_value(&out[0]).unwrap();
        assert!(wire["channel_id"].is_string());
    }

    #[test]
    fn chat_history_retention_is_not_an_api_setting() {
        for value in [
            serde_json::json!(0),
            serde_json::json!(7),
            serde_json::Value::Null,
        ] {
            assert!(
                serde_json::from_value::<SettingsBody>(serde_json::json!({"retention_days":value}))
                    .is_err()
            );
        }
        let value =
            serde_json::to_value(SettingsWire::from(&crate::types::GuildSettings::default()))
                .unwrap();
        assert!(value.get("retention_days").is_none());
        assert!(value.get("prefix").is_some());
        assert!(
            serde_json::to_value(None::<SettingsOverrideWire>)
                .unwrap()
                .is_null()
        );
    }

    #[test]
    fn settings_body_null_means_clear_override() {
        let body: SettingsBody =
            serde_json::from_str(r#"{"prefix":null,"bot_name":null}"#).unwrap();
        assert_eq!(body.prefix, Some(None));
        assert_eq!(body.bot_name, Some(None));

        let omit: SettingsBody = serde_json::from_str(r#"{}"#).unwrap();
        assert_eq!(omit.prefix, None);
        assert_eq!(omit.bot_name, None);

        let set: SettingsBody =
            serde_json::from_str(r#"{"prefix":"!x","bot_name":"Bot"}"#).unwrap();
        assert_eq!(set.prefix, Some(Some("!x".into())));
        assert_eq!(set.bot_name, Some(Some("Bot".into())));
    }

    /// WebUI chrome (sources, template names, editor text) never contains the
    /// Discord emoji map; only the preview data does, and that is checked positively.
    #[test]
    fn webui_template_rows_and_sources_have_no_discord_emoji() {
        let find = |text: &str| jmodguard::emoji::all().find(|emoji| text.contains(emoji));
        let mut events = 0;
        for (event, def) in crate::defaults::rendered_log_templates() {
            let mut row =
                serde_json::to_value(super::template_wire(event, def, None, None)).unwrap();
            let preview = row
                .as_object_mut()
                .unwrap()
                .remove("preview_emoji")
                .unwrap();
            // JSON text keeps non-ASCII unescaped: event, shipped, effective, global, embed_style.
            let chrome = row.to_string();
            assert!(chrome.contains(def.lines().next().unwrap()), "{chrome}");
            assert_eq!(find(&chrome), None, "{event}: {chrome}");
            let title = jmodguard::emoji::title(event, &Default::default()).unwrap();
            assert_eq!(preview["title"], title, "{event}");
            for line in def.lines().skip(1).filter(|line| line.starts_with("**")) {
                let name = jmodguard::emoji::line_label(line).unwrap();
                assert_eq!(
                    preview["labels"][name],
                    jmodguard::emoji::label(name).unwrap()
                );
            }
            events += 1;
        }
        assert_eq!(
            events,
            crate::types::EVENT_TYPES.len() + crate::types::ACTIVITY_LOG_EVENTS.len()
        );
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut pending = vec![root.join("frontend"), root.join("tools/webui")];
        let mut scanned = 0;
        while let Some(path) = pending.pop() {
            if path.is_dir() {
                if path.file_name().is_some_and(|name| name == "node_modules") {
                    continue;
                }
                for entry in std::fs::read_dir(&path).unwrap() {
                    pending.push(entry.unwrap().path());
                }
            } else if let Ok(text) = std::fs::read_to_string(&path) {
                assert_eq!(find(&text), None, "{}", path.display());
                scanned += 1;
            }
        }
        assert!(scanned >= 10, "scanned {scanned} WebUI sources");
    }

    /// Golden cases the Node preview test replays: the expected embed is the
    /// bot's own Discord render. Regenerate with JMODGUARD_BLESS_TEMPLATE_PREVIEW=1.
    #[test]
    fn template_preview_cases_match_the_bot_renderer() {
        let base: std::collections::BTreeMap<String, String> = [
            "user",
            "user_id",
            "mention",
            "channel",
            "actor",
            "reason",
            "rule",
            "rule_id",
            "content",
            "count",
            "removed",
            "added",
            "before",
            "after",
            "attachments",
            "coverage",
            "message_url",
            "time",
            "account_created",
            "account_age",
            "duration",
            "joined",
            "cases",
            "notice",
            "retained",
            "unavailable",
            "unknown",
            "filtered",
            "omitted",
            "details",
            "command",
            "role",
            "role_id",
            "role_name",
            "detail",
            "before_global",
            "after_global",
            "thread",
            "thread_id",
            "thread_name",
            "archived",
            "locked",
            "auto_archive",
            "invitable",
        ]
        .into_iter()
        .map(|key| (key.to_string(), format!("v-{key} {{emoji}}")))
        .collect();
        let templates = crate::defaults::rendered_log_templates().collect::<Vec<_>>();
        let shipped = |event: &str| templates.iter().find(|(e, _)| *e == event).unwrap().1;
        let mut cases: Vec<(String, &str, String, &str)> = templates
            .iter()
            .map(|(event, def)| (format!("{event} default"), *event, def.to_string(), "ban"))
            .collect();
        for action in ["warn", "kick", "custom"] {
            let name = format!("mod_action default ({action})");
            cases.push((name, "mod_action", shipped("mod_action").into(), action));
        }
        for (event, action) in [
            ("member_ban", "ban"),
            ("mod_action", "kick"),
            ("system", "ban"),
        ] {
            let name = format!("{event} custom with emoji");
            cases.push((name, event, "{emoji} {user}: {reason}".into(), action));
        }
        let plain = "Plain {user} 🔨 own wording".to_string();
        cases.push((
            "member_ban custom without emoji".into(),
            "member_ban",
            plain,
            "ban",
        ));
        let mut lines = Vec::new();
        for (name, event, template, action) in cases {
            let mut vars = base.clone();
            vars.insert("action".into(), action.into());
            let embed = jmodguard::log_embeds::render(event, &template, &vars);
            // Only the served row fields the preview reads.
            let row = super::template_wire(event, shipped(event), None, None);
            let case = serde_json::json!({
                "name": name,
                "record": {
                    "shipped": row.shipped,
                    "embed_style": row.embed_style,
                    "preview_emoji": row.preview_emoji,
                },
                "template": template,
                "action": action,
                "discord": {
                    "title": embed.title,
                    "color": embed.color,
                    "description": embed.description,
                    "fields": embed.fields.iter().map(|f| serde_json::json!({
                        "name": f.name,
                        "value": f.value,
                    })).collect::<Vec<_>>(),
                },
            });
            lines.push(format!("  {case}"));
        }
        let text = format!(
            "{{\"vars\": {},\n\"cases\": [\n{}\n]}}\n",
            serde_json::to_string(&base).unwrap(),
            lines.join(",\n")
        );
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src/web/template_preview_cases.json");
        if std::env::var_os("JMODGUARD_BLESS_TEMPLATE_PREVIEW").is_some() {
            std::fs::write(&path, &text).unwrap();
        }
        assert_eq!(
            std::fs::read_to_string(&path).unwrap_or_default(),
            text,
            "regenerate {} with JMODGUARD_BLESS_TEMPLATE_PREVIEW=1",
            path.display()
        );
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpamListConfigPatch<T> {
    pub kind: String,
    pub operation: String,
    pub value: T,
    pub previous_revision: String,
    pub revision: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct KnownBadImageAckResponse<T> {
    pub ok: bool,
    pub changed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config_patch: Option<SpamListConfigPatch<T>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AddKnownSpamResponse {
    pub ok: bool,
    pub id: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config_patch: Option<SpamListConfigPatch<jmodguard::known_spam::Entry>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DeleteKnownSpamResponse {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config_patch: Option<SpamListConfigPatch<String>>,
}

fn take_config_patch<T: serde::de::DeserializeOwned>(
    result: &mut serde_json::Value,
) -> ApiResult<Option<SpamListConfigPatch<T>>> {
    match result
        .get_mut("config_patch")
        .filter(|patch| !patch.is_null())
        .map(serde_json::Value::take)
    {
        Some(patch) => Ok(Some(serde_json::from_value(patch)?)),
        None => Ok(None),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KnownBadImageBody {
    hash: String,
    note: Option<String>,
}

pub async fn add_known_bad_image(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: axum::http::HeaderMap,
    Path(guild_id): Path<u64>,
    Json(body): Json<KnownBadImageBody>,
) -> ApiResult<Json<KnownBadImageAckResponse<db::KnownBadImage>>> {
    let auth = guild_scope_at(&app, &session, guild_id, GuildAccess::Settings).await?;
    super::check_page_enrollment(&auth, guild_id, &headers)?;
    let scope = super::configuration_scope(&app, &auth, guild_id)?;
    let hash = db::canonical_image_hash(&body.hash)?;
    let note = db::safe_image_note(body.note)?;
    let (_, mut result) = app
        .commit_json_actor(
            dashboard_actor(&auth),
            db::ControlOp::AddKnownBadImage {
                scope: scope.to_wire(),
                hash,
                note,
            },
        )
        .await?;
    let changed = result["changed"]
        .as_bool()
        .context("known bad image acknowledgement is missing changed flag")?;
    let config_patch = take_config_patch(&mut result)?;
    Ok(Json(KnownBadImageAckResponse {
        ok: true,
        changed,
        config_patch,
    }))
}

pub async fn remove_known_bad_image(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: axum::http::HeaderMap,
    Path((guild_id, hash)): Path<(u64, String)>,
) -> ApiResult<Json<KnownBadImageAckResponse<String>>> {
    let auth = guild_scope_at(&app, &session, guild_id, GuildAccess::Settings).await?;
    super::check_page_enrollment(&auth, guild_id, &headers)?;
    let scope = super::configuration_scope(&app, &auth, guild_id)?;
    let hash = db::canonical_image_hash(&hash)?;
    let (_, mut result) = app
        .commit_json_actor(
            dashboard_actor(&auth),
            db::ControlOp::RemoveKnownBadImage {
                scope: scope.to_wire(),
                hash,
            },
        )
        .await?;
    let changed = result["changed"]
        .as_bool()
        .context("known bad image acknowledgement is missing changed flag")?;
    let config_patch = take_config_patch(&mut result)?;
    Ok(Json(KnownBadImageAckResponse {
        ok: true,
        changed,
        config_patch,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KnownSpamBody {
    scope: Option<String>,
    kind: String,
    value: String,
    note: Option<String>,
}

pub async fn add_known_spam(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: axum::http::HeaderMap,
    Path(guild_id): Path<u64>,
    Json(body): Json<KnownSpamBody>,
) -> ApiResult<Json<AddKnownSpamResponse>> {
    let auth = guild_scope_at(&app, &session, guild_id, GuildAccess::Settings).await?;
    super::check_page_enrollment(&auth, guild_id, &headers)?;
    let target = scope_from(&app, &auth, &body.scope, guild_id)?;
    let write = super::configuration_write_scope(&app, &auth, guild_id, target)?;
    let entry = jmodguard::known_spam::Entry::new(&body.kind, &body.value, body.note.as_deref())?;
    let (request, target) = write.to_wires();
    let (_, mut result) = app
        .commit_json_actor(
            dashboard_actor(&auth),
            db::ControlOp::AddKnownSpam {
                request,
                target,
                kind: entry.kind,
                value: entry.value,
                note: entry.note,
                include_patch: true,
            },
        )
        .await?;
    // Older writers and already captured receipts can still return a bare ID.
    let id = result
        .as_i64()
        .or_else(|| result["id"].as_i64())
        .context("known spam acknowledgement is missing the saved ID")?;
    let config_patch = take_config_patch(&mut result)?;
    Ok(Json(AddKnownSpamResponse {
        ok: true,
        id,
        config_patch,
    }))
}

pub async fn delete_known_spam(
    State(app): State<Arc<ApiState>>,
    session: Session,
    headers: axum::http::HeaderMap,
    Path((guild_id, id)): Path<(u64, i64)>,
) -> ApiResult<Json<DeleteKnownSpamResponse>> {
    let auth = guild_scope_at(&app, &session, guild_id, GuildAccess::Settings).await?;
    super::check_page_enrollment(&auth, guild_id, &headers)?;
    let not_found = || ApiError(anyhow::anyhow!("known spam entry not found"));
    let Some(entry) = db::get_known_spam_primary(&app.db, id).await? else {
        return Err(not_found());
    };
    if !(entry.guild_id == GLOBAL_SCOPE && is_bot_owner(&app, &auth)
        || entry.guild_id != GLOBAL_SCOPE && entry.guild_id == guild_id as i64)
    {
        return Err(not_found());
    }
    let write = super::configuration_write_scope(&app, &auth, guild_id, entry.guild_id)?;
    let (request, target) = write.to_wires();
    let (_, mut result) = app
        .commit_json_actor(
            dashboard_actor(&auth),
            db::ControlOp::DeleteKnownSpam {
                request,
                target,
                id,
            },
        )
        .await?;
    let config_patch = take_config_patch(&mut result)?;
    Ok(Json(DeleteKnownSpamResponse {
        ok: true,
        config_patch,
    }))
}
