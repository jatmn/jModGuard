//! Built-in command behavior executors, plus the slash-option spec used to
//! mirror commands to Discord.

use anyhow::{Context as _, Result, anyhow};
use serenity::builder::EditChannel;
use serenity::model::application::CommandOptionType;
use serenity::model::prelude::{ChannelId, Timestamp};

use super::usage::{ArgumentError, BAN_MINUTES_FLAG, DRYRUN, GET, LIST, RESET, SET, TOGGLE, UNSET};
use super::{Args, BehaviorOutcome, CmdEnv, mod_reason_dm, refuse_fenced_discord_mutation};

#[derive(Clone, Copy)]
enum SoftbanStep {
    Ban,
    Unban,
}

impl SoftbanStep {
    fn actions(
        self,
    ) -> (
        crate::db::guild_data::CaseAction,
        crate::state::GatewayCaseAction,
    ) {
        match self {
            Self::Ban => (
                crate::db::guild_data::CaseAction::Ban,
                crate::state::GatewayCaseAction::Ban,
            ),
            Self::Unban => (
                crate::db::guild_data::CaseAction::Unban,
                crate::state::GatewayCaseAction::Unban,
            ),
        }
    }
}

fn lease_held(env: &CmdEnv<'_>) -> Result<()> {
    if env.app.activation.may_record() {
        Ok(())
    } else {
        Err(anyhow!("writer lease is not held"))
    }
}

pub(crate) fn refuse_bot_target(
    env: &CmdEnv<'_>,
    target: serenity::model::id::UserId,
) -> Result<()> {
    if target == env.ctx.cache.current_user().id {
        let message = jmodguard::templates::render_bounded(
            jmodguard::defaults::CANNOT_MODERATE_BOT_TEMPLATE,
            &std::collections::BTreeMap::from([("command".into(), env.cmd.name.clone())]),
            2000,
        );
        return Err(anyhow!(message));
    }
    Ok(())
}

/// A ban, kick or timeout refused by the role hierarchy; the message is the
/// rendered user-facing refusal.
#[derive(Debug)]
pub(crate) struct HierarchyRefusal(String);

impl std::fmt::Display for HierarchyRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for HierarchyRefusal {}

fn hierarchy_refusal(env: &CmdEnv<'_>, template: &str) -> anyhow::Error {
    HierarchyRefusal(jmodguard::templates::render_bounded(
        template,
        &std::collections::BTreeMap::from([("command".into(), env.cmd.name.clone())]),
        2000,
    ))
    .into()
}

/// Discord's role hierarchy for ban, kick and timeout, as for queued bans:
/// never the server owner, and a member's top role must be below the
/// caller's unless the caller owns the server. The guild and both members are
/// read from Discord at check time, so cached or invocation roles never
/// decide. Someone who is not in the server has no rank. Any other failed
/// read, or a role the guild read does not list, refuses the command.
pub(crate) async fn refuse_outranked_target(
    env: &CmdEnv<'_>,
    target: serenity::model::id::UserId,
) -> Result<()> {
    let unavailable = |read: &str, error: serenity::Error| {
        tracing::warn!(
            guild_id = env.guild_id.get(),
            user_id = target.get(),
            "role hierarchy check could not read the {read}: {error}"
        );
        hierarchy_refusal(
            env,
            jmodguard::defaults::ROLE_HIERARCHY_UNAVAILABLE_TEMPLATE,
        )
    };
    let http = &env.ctx.http;
    let guild = http
        .get_guild(env.guild_id)
        .await
        .map_err(|error| unavailable("guild", error))?;
    if guild.owner_id == target {
        return Err(hierarchy_refusal(
            env,
            jmodguard::defaults::CANNOT_MODERATE_OWNER_TEMPLATE,
        ));
    }
    let member = match http.get_member(env.guild_id, target).await {
        Ok(member) => member,
        Err(serenity::Error::Http(serenity::http::HttpError::UnsuccessfulRequest(r)))
            if r.status_code.as_u16() == 404 && matches!(r.error.code, 10007 | 10013) =>
        {
            return Ok(());
        }
        Err(error) => return Err(unavailable("target", error)),
    };
    let actor = http
        .get_member(env.guild_id, env.actor)
        .await
        .map_err(|error| unavailable("caller", error))?;
    if [&actor, &member]
        .iter()
        .any(|m| m.roles.iter().any(|role| !guild.roles.contains_key(role)))
    {
        return Err(hierarchy_refusal(
            env,
            jmodguard::defaults::ROLE_HIERARCHY_UNAVAILABLE_TEMPLATE,
        ));
    }
    if !crate::action_worker::actor_outranks(&guild.roles, guild.owner_id, &actor, &member) {
        return Err(hierarchy_refusal(
            env,
            jmodguard::defaults::TARGET_ROLE_NOT_BELOW_MODERATOR_TEMPLATE,
        ));
    }
    Ok(())
}

/// Sends the optional reason DM while the target can still receive guild DMs.
async fn mod_reason_dm_if_requested(
    env: &CmdEnv<'_>,
    target: serenity::model::id::UserId,
    action: &str,
    reason: &str,
) -> Option<mod_reason_dm::ModReasonDmOutcome> {
    if !env.dm {
        return None;
    }
    if !env.app.activation.may_record() {
        return Some(mod_reason_dm::ModReasonDmOutcome::Cancelled);
    }
    Some(mod_reason_dm::send_mod_reason_dm(env, target, action, reason).await)
}

async fn mod_reason_dm_if_requested_already_removed(
    env: &CmdEnv<'_>,
    target: serenity::model::id::UserId,
    action: &str,
    reason: &str,
) -> Option<mod_reason_dm::ModReasonDmOutcome> {
    if !env.dm {
        return None;
    }
    if !env.app.activation.may_record() {
        return Some(mod_reason_dm::ModReasonDmOutcome::Cancelled);
    }
    Some(mod_reason_dm::send_mod_reason_dm_already_removed(env, target, action, reason).await)
}

fn abort_if_mod_reason_dm_cancelled(dm: Option<mod_reason_dm::ModReasonDmOutcome>) -> Result<()> {
    if dm == Some(mod_reason_dm::ModReasonDmOutcome::Cancelled) {
        Err(anyhow!("writer lease is not held"))
    } else {
        Ok(())
    }
}

fn apply_mod_reason_dm_clause(
    vars: &mut std::collections::BTreeMap<String, String>,
    dm: Option<mod_reason_dm::ModReasonDmOutcome>,
) {
    if let Some(outcome) = dm {
        vars.insert(
            "mod_reason_dm_clause".into(),
            mod_reason_dm::render_mod_reason_dm_clause(outcome),
        );
    }
}
use crate::types::Behavior;
use crate::{db, logging};

fn skips_case_enrollment(behavior: &Behavior) -> bool {
    matches!(behavior, Behavior::Voice | Behavior::Stats)
}

/// Runs a command behavior. Returns an optional extra response plus vars
/// used to render the command's response template.
pub async fn run(env: &CmdEnv<'_>) -> Result<BehaviorOutcome> {
    run_with_userinfo_identity(env, None, None).await
}

pub(super) async fn run_with_userinfo_identity(
    env: &CmdEnv<'_>,
    userinfo_identity: Option<super::userinfo::InvocationIdentity>,
    status_enrollment: Option<&db::GuildEnrollment>,
) -> Result<BehaviorOutcome> {
    run_with_clock(env, userinfo_identity, status_enrollment, chrono::Utc::now).await
}

async fn run_with_clock(
    env: &CmdEnv<'_>,
    userinfo_identity: Option<super::userinfo::InvocationIdentity>,
    status_enrollment: Option<&db::GuildEnrollment>,
    now: fn() -> chrono::DateTime<chrono::Utc>,
) -> Result<BehaviorOutcome> {
    let mut vars = behaviors_base_vars(env);
    let enrollment = if skips_case_enrollment(&env.cmd.behavior) {
        None
    } else {
        crate::cases::capture(env.app, env.guild_id.get()).await
    };

    match &env.cmd.behavior {
        Behavior::Ban {
            default_reason,
            delete_days,
        } => {
            let (target, reason, minutes) = ban_args(&env.args, default_reason)?;
            let target = resolve_target(env, target).await?;
            let reason = jmodguard::ban_reason::without_tag(&reason).to_owned();
            let target_user = user_lookup(env, target).await?;
            refuse_bot_target(env, target)?;
            // Refuse before taking the shared ban slot, so a refused command
            // never blocks an authorized ban of the same member meanwhile.
            refuse_outranked_target(env, target).await?;
            refuse_fenced_discord_mutation(env).await?;
            let _ban_in_progress = crate::member_directory::begin_command_ban_in_progress(
                env.app,
                env.guild_id.get(),
                target.get(),
            )?;
            #[expect(
                unused_assignments,
                reason = "dm_outcome is initialized before conditional branch updates"
            )]
            let mut dm_outcome = None;
            // The deadline is saved before log delivery, which may not finish.
            let mut log_ban = false;
            // A deadline binds to the ban row this command observed or
            // recorded. Capturing it before the Discord read means a
            // replacement ban that lands meanwhile is refused, not re-armed.
            // An unavailable read never blocks the ban: the capture is then
            // unknown and only a ban this command sends can take the deadline.
            let captured = match minutes {
                Some(_) => match db::active_ban_row(
                    &env.app.db,
                    env.guild_id.get() as i64,
                    target.get() as i64,
                )
                .await
                {
                    Ok(row) => Some(row),
                    Err(error) => {
                        tracing::warn!(
                            guild_id = env.guild_id.get(),
                            user_id = target.get(),
                            "timed ban continues without its active ban row: {error:#}"
                        );
                        None
                    }
                },
                None => None,
            };
            let mut expiry_ban = captured.flatten();
            let decision = crate::member_directory::observe_ban_handoff(
                env.app,
                env.ctx.http.as_ref(),
                env.guild_id.get(),
                target.get(),
                crate::member_directory::MarkerSave::Missing,
            )
            .await;
            match decision {
                crate::member_directory::BanContinuation::Stop => {
                    return Err(anyhow!("writer lease is not held"));
                }
                crate::member_directory::BanContinuation::AlreadyFinished {
                    reason: _finished_reason,
                } => {
                    crate::cases::settle_present_application_ban(
                        env.app,
                        enrollment.clone(),
                        target.get(),
                        _finished_reason.as_deref(),
                    )
                    .await;
                    let dm_reason = _finished_reason.as_deref().unwrap_or(reason.as_str());
                    dm_outcome = mod_reason_dm_if_requested_already_removed(
                        env, target, "banned", dm_reason,
                    )
                    .await;
                    abort_if_mod_reason_dm_cancelled(dm_outcome)?;
                }
                crate::member_directory::BanContinuation::RecordOnly {
                    reason: discord_reason,
                } => {
                    let dm_reason = discord_reason.as_deref().unwrap_or(reason.as_str());
                    dm_outcome = mod_reason_dm_if_requested_already_removed(
                        env, target, "banned", dm_reason,
                    )
                    .await;
                    abort_if_mod_reason_dm_cancelled(dm_outcome)?;
                    // The recording transaction decides whether the deadline
                    // may follow the recorded row: only while the active row is
                    // still the captured one. A lift, replacement or newly
                    // recorded ban since the capture keeps no deadline.
                    let recorded = continue_present_command_ban(
                        env.app,
                        enrollment.clone(),
                        PresentCommandBan {
                            target: target.get() as i64,
                            known_name: target_user.known_name.as_deref(),
                            global_name: target_user.global_name.as_deref(),
                            actor: env.actor.get() as i64,
                            actor_name: &env.actor_member.user.name,
                            reason: &reason,
                            discord_reason: discord_reason.as_deref(),
                            captured,
                        },
                    )
                    .await?;
                    expiry_ban = recorded.expiry_ban;
                    log_ban = recorded.published.is_some();
                }
                crate::member_directory::BanContinuation::BanThenRecord => {
                    // The ban lookup may wait on Discord; check rank again
                    // before any attempt is recorded or reason DM sent.
                    refuse_outranked_target(env, target).await?;
                    // Discord had no ban; only the row recorded below is this ban.
                    expiry_ban = None;
                    if !env.app.activation.may_record() {
                        return Err(anyhow!("writer lease is not held"));
                    }
                    let pending_ban = crate::member_directory::begin_ban_attempt(
                        env.app,
                        env.guild_id.get(),
                        target.get(),
                    )
                    .await;
                    if !env.app.activation.may_record() {
                        return Err(anyhow!("writer lease is not held"));
                    }
                    let attempted = match crate::db::guild_data::CaseId::try_from(
                        pending_ban.operation_id().to_owned(),
                    ) {
                        Ok(operation_id) => {
                            crate::cases::begin_application_attempt(
                                env.app,
                                enrollment.clone(),
                                crate::cases::AttemptCaseEntry {
                                    action: crate::db::guild_data::CaseAction::Ban,
                                    subject: target.get(),
                                    actor: Some(env.actor.get()),
                                    reason: Some(reason.clone()),
                                    evidence: crate::db::guild_data::CaseEvidence::Unavailable,
                                    operation_id,
                                },
                            )
                            .await
                        }
                        Err(_) => None,
                    };
                    let discord_reason =
                        crate::cases::ban_dispatch_reason(&reason, attempted.as_ref());
                    let operation_id = pending_ban.operation_id().to_owned();
                    dm_outcome = mod_reason_dm_if_requested(env, target, "banned", &reason).await;
                    if abort_if_mod_reason_dm_cancelled(dm_outcome).is_err() {
                        if let Some(attempt) = attempted {
                            attempt
                                .finish(env.app, crate::db::guild_data::CaseOutcome::Failed)
                                .await;
                        }
                        pending_ban
                            .finish(env.app, crate::db::guild_data::CaseOutcome::Failed)
                            .await;
                        return Err(anyhow!("writer lease is not held"));
                    }
                    let suppression = env.app.suppress_next_gateway_case(
                        crate::state::GatewayCaseAction::Ban,
                        env.guild_id.get(),
                        target.get(),
                        Some(&operation_id),
                    );
                    let raced = crate::discord::race_discord_call(
                        &env.app.activation,
                        crate::discord::ban_with_reason(
                            &env.ctx.http,
                            env.guild_id,
                            target,
                            *delete_days,
                            &discord_reason,
                            pending_ban.token(),
                        ),
                    )
                    .await;
                    let crate::discord::DiscordCall::Finished(discord) = raced else {
                        pending_ban
                            .finish(env.app, crate::db::guild_data::CaseOutcome::Uncertain)
                            .await;
                        return Err(anyhow!("ban outcome is uncertain; verify it in Discord"));
                    };
                    let outcome =
                        crate::cases::classify_discord(discord.as_ref().err().map(Box::as_ref));
                    if matches!(outcome, crate::db::guild_data::CaseOutcome::Failed) {
                        env.app.release_gateway_case_suppression(suppression);
                    }
                    if !env.app.activation.may_record() {
                        return Err(anyhow!("writer lease is not held"));
                    }
                    if let Some(attempt) = attempted {
                        attempt.finish(env.app, outcome.clone()).await;
                    }
                    pending_ban.finish(env.app, outcome.clone()).await;
                    match outcome {
                        crate::db::guild_data::CaseOutcome::Succeeded => {
                            if env.app.activation.may_record()
                                && let Some(row) = record_ban_once(
                                    env,
                                    enrollment.clone(),
                                    target,
                                    &target_user,
                                    &reason,
                                    db::BanRecord::Fresh,
                                    Some(&operation_id),
                                )
                                .await?
                            {
                                expiry_ban = Some(row);
                                log_ban = true;
                            }
                        }
                        crate::db::guild_data::CaseOutcome::Failed => {
                            mod_reason_dm::send_mod_reason_dm_moderation_failed_followup(
                                env, target, dm_outcome,
                            )
                            .await;
                            let message = discord
                                .err()
                                .map(|error| error.to_string())
                                .unwrap_or_else(|| "ban failed".to_string());
                            return Err(mod_reason_dm::moderation_failure_error(
                                message, dm_outcome,
                            ));
                        }
                        _ => {
                            return Err(anyhow!("ban outcome is uncertain; verify it in Discord"));
                        }
                    }
                }
            }
            let expiry = match minutes {
                Some(minutes) => match (enrollment.clone(), expiry_ban) {
                    (Some(enrollment), Some(ban)) => {
                        db::set_ban_expiry(
                            &env.app.db,
                            enrollment,
                            ban,
                            target.get() as i64,
                            now().timestamp() + i64::from(minutes) * 60,
                        )
                        .await
                    }
                    (None, _) => Err(db::EnrollmentChanged.into()),
                    (Some(_), None) => Err(anyhow!("active ban unavailable; expiry was not saved")),
                },
                None => Ok(()),
            };
            vars.insert("target".into(), target_user.name.clone());
            vars.insert("target_id".into(), target.to_string());
            vars.insert("reason".into(), reason.clone());
            apply_mod_reason_dm_clause(&mut vars, dm_outcome);
            if log_ban {
                log_mod(
                    env,
                    enrollment.clone(),
                    &vars,
                    ModLogEntry {
                        action: "ban",
                        target,
                        target_name: &target_user.name,
                        reason: &reason,
                        dm: dm_outcome,
                    },
                )
                .await;
            }
            expiry?;
            Ok(BehaviorOutcome {
                response: None,
                vars,
                emitted_log_events: if log_ban {
                    vec!["mod_action".into()]
                } else {
                    Vec::new()
                },
                suppress_response: false,
                embed: None,
            })
        }
        Behavior::Softban { default_reason } => {
            let (target, reason) = target_and_reason(env, default_reason).await?;
            let target_user = user_lookup(env, target).await?;
            refuse_bot_target(env, target)?;
            refuse_outranked_target(env, target).await?;
            for step in [SoftbanStep::Ban, SoftbanStep::Unban] {
                let (action, gateway_action) = step.actions();
                refuse_fenced_discord_mutation(env).await?;
                lease_held(env)?;
                let suppression = env.app.suppress_next_gateway_case(
                    gateway_action,
                    env.guild_id.get(),
                    target.get(),
                    None,
                );
                let discord = async {
                    if matches!(step, SoftbanStep::Ban) {
                        // Discord deletes recent messages as part of the ban.
                        env.guild_id
                            .ban_with_reason(&env.ctx.http, target, 1, &reason)
                            .await
                    } else {
                        env.ctx
                            .http
                            .remove_ban(env.guild_id, target, Some(&reason))
                            .await
                    }
                };
                let result =
                    match crate::discord::race_discord_call(&env.app.activation, discord).await {
                        crate::discord::DiscordCall::Cancelled => {
                            Err(crate::discord::cutoff_discord_error())
                        }
                        crate::discord::DiscordCall::Finished(result) => result,
                    };
                let outcome = crate::cases::classify_discord(result.as_ref().err());
                if matches!(outcome, crate::db::guild_data::CaseOutcome::Failed) {
                    env.app.release_gateway_case_suppression(suppression);
                }
                crate::cases::record_application(
                    env.app,
                    enrollment.clone(),
                    crate::cases::CaseEntry {
                        action,
                        outcome,
                        subject: target.get(),
                        actor: Some(env.actor.get()),
                        reason: Some(reason.clone()),
                        evidence: crate::db::guild_data::CaseEvidence::Unavailable,
                    },
                )
                .await;
                result?;
            }
            vars.insert("target".into(), target_user.name.clone());
            vars.insert("target_id".into(), target.to_string());
            vars.insert("reason".into(), reason.clone());
            log_mod(
                env,
                enrollment,
                &vars,
                ModLogEntry {
                    action: "softban",
                    target,
                    target_name: &target_user.name,
                    reason: &reason,
                    dm: None,
                },
            )
            .await;
            Ok(BehaviorOutcome {
                response: None,
                vars,
                emitted_log_events: vec!["mod_action".into()],
                suppress_response: false,
                embed: None,
            })
        }
        Behavior::Unban { default_reason } => {
            let (target, reason) = target_and_reason(env, default_reason).await?;
            let target_user = user_lookup(env, target).await?;
            // Discord is authoritative; local bans table is a mirror healed by
            // GUILD_BAN_REMOVE. Do not fail the command after Discord succeeds.
            refuse_fenced_discord_mutation(env).await?;
            lease_held(env)?;
            let suppression = env.app.suppress_next_gateway_case(
                crate::state::GatewayCaseAction::Unban,
                env.guild_id.get(),
                target.get(),
                None,
            );
            let discord = match crate::discord::race_discord_call(
                &env.app.activation,
                env.ctx.http.remove_ban(env.guild_id, target, Some(&reason)),
            )
            .await
            {
                crate::discord::DiscordCall::Cancelled => {
                    crate::cases::record_application(
                        env.app,
                        enrollment.clone(),
                        crate::cases::CaseEntry {
                            action: crate::db::guild_data::CaseAction::Unban,
                            outcome: crate::db::guild_data::CaseOutcome::Uncertain,
                            subject: target.get(),
                            actor: Some(env.actor.get()),
                            reason: Some(reason.clone()),
                            evidence: crate::db::guild_data::CaseEvidence::Unavailable,
                        },
                    )
                    .await;
                    return Err(anyhow!("ban outcome is uncertain; verify it in Discord"));
                }
                crate::discord::DiscordCall::Finished(result) => result,
            };
            let outcome = crate::cases::classify_discord(discord.as_ref().err());
            if matches!(outcome, crate::db::guild_data::CaseOutcome::Failed) {
                env.app.release_gateway_case_suppression(suppression);
            }
            lease_held(env)?;
            let mirror = discord.as_ref().ok().map(|_| {
                crate::gateway_ban_persistence::receive_unban(
                    std::sync::Arc::clone(env.app),
                    env.guild_id.get(),
                    target.get(),
                    chrono::Utc::now(),
                    enrollment.as_ref().map(|e| e.joined_at_ns),
                    true,
                    enrollment.clone(),
                )
            });
            crate::cases::record_application(
                env.app,
                enrollment.clone(),
                crate::cases::CaseEntry {
                    action: crate::db::guild_data::CaseAction::Unban,
                    outcome,
                    subject: target.get(),
                    actor: Some(env.actor.get()),
                    reason: Some(reason.clone()),
                    evidence: crate::db::guild_data::CaseEvidence::Unavailable,
                },
            )
            .await;
            discord?;
            if let Some(mirror) = mirror {
                match mirror.await {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => tracing::warn!("confirmed unban mirror deferred: {error:#}"),
                    Err(error) => {
                        tracing::error!("confirmed unban persistence owner failed: {error:#}")
                    }
                }
            }
            vars.insert("target".into(), target_user.name.clone());
            vars.insert("target_id".into(), target.to_string());
            vars.insert("reason".into(), reason.clone());
            log_mod(
                env,
                enrollment.clone(),
                &vars,
                ModLogEntry {
                    action: "unban",
                    target,
                    target_name: &target_user.name,
                    reason: &reason,
                    dm: None,
                },
            )
            .await;
            Ok(BehaviorOutcome {
                response: None,
                vars,
                emitted_log_events: vec!["mod_action".into()],
                suppress_response: false,
                embed: None,
            })
        }
        Behavior::Kick { default_reason } => {
            let (target, reason) = target_and_reason(env, default_reason).await?;
            let target_user = user_lookup(env, target).await?;
            let member = env
                .ctx
                .cache
                .guild(env.guild_id)
                .and_then(|g| g.members.get(&target).cloned())
                .ok_or_else(|| anyhow!("target is not in this server"))?;
            refuse_bot_target(env, target)?;
            refuse_outranked_target(env, target).await?;
            refuse_fenced_discord_mutation(env).await?;
            lease_held(env)?;
            let dm_outcome = mod_reason_dm_if_requested(env, target, "kicked", &reason).await;
            if dm_outcome == Some(mod_reason_dm::ModReasonDmOutcome::Cancelled) {
                return Err(anyhow!("writer lease is not held"));
            }
            let discord = match crate::discord::race_discord_call(
                &env.app.activation,
                member.kick_with_reason(&env.ctx.http, &reason),
            )
            .await
            {
                crate::discord::DiscordCall::Cancelled => {
                    Err(crate::discord::cutoff_discord_error())
                }
                crate::discord::DiscordCall::Finished(result) => result,
            };
            let outcome = crate::cases::classify_discord(discord.as_ref().err());
            crate::cases::record_application(
                env.app,
                enrollment.clone(),
                crate::cases::CaseEntry {
                    action: crate::db::guild_data::CaseAction::Kick,
                    outcome: outcome.clone(),
                    subject: target.get(),
                    actor: Some(env.actor.get()),
                    reason: Some(reason.clone()),
                    evidence: crate::db::guild_data::CaseEvidence::Unavailable,
                },
            )
            .await;
            lease_held(env)?;
            if let Err(error) = discord {
                if matches!(outcome, crate::db::guild_data::CaseOutcome::Failed) {
                    mod_reason_dm::send_mod_reason_dm_moderation_failed_followup(
                        env, target, dm_outcome,
                    )
                    .await;
                }
                return Err(mod_reason_dm::moderation_failure_error(error, dm_outcome));
            }
            vars.insert("target".into(), target_user.name.clone());
            vars.insert("target_id".into(), target.to_string());
            vars.insert("reason".into(), reason.clone());
            apply_mod_reason_dm_clause(&mut vars, dm_outcome);
            log_mod(
                env,
                enrollment.clone(),
                &vars,
                ModLogEntry {
                    action: "kick",
                    target,
                    target_name: &target_user.name,
                    reason: &reason,
                    dm: dm_outcome,
                },
            )
            .await;
            Ok(BehaviorOutcome {
                response: None,
                vars,
                emitted_log_events: vec!["mod_action".into()],
                suppress_response: false,
                embed: None,
            })
        }
        Behavior::Timeout { default_minutes } => {
            let mut args = env.args.clone();
            let target = args.required("user")?;
            const TIMEOUT_RANGE: &str = "Enter a whole number from 0 to 40320 minutes.";
            let minutes = args
                .number::<u64>("minutes", TIMEOUT_RANGE)?
                .unwrap_or(u64::from(*default_minutes));
            if minutes > 40320 {
                return Err(ArgumentError::invalid("minutes", TIMEOUT_RANGE).into());
            }
            let target = resolve_target(env, target).await?;
            let reason = if args.is_empty() {
                "timed out".to_string()
            } else {
                args.rest()
            };
            let target_user = user_lookup(env, target).await?;
            let mut member = env
                .ctx
                .cache
                .guild(env.guild_id)
                .and_then(|g| g.members.get(&target).cloned())
                .ok_or_else(|| anyhow!("target is not in this server"))?;
            let until = if minutes == 0 {
                None
            } else {
                Some(
                    Timestamp::from_unix_timestamp(
                        chrono::Utc::now().timestamp() + (minutes as i64) * 60,
                    )
                    .map_err(|_| ArgumentError::invalid("minutes", TIMEOUT_RANGE))?,
                )
            };
            refuse_outranked_target(env, target).await?;
            refuse_fenced_discord_mutation(env).await?;
            lease_held(env)?;
            let raced = if let Some(until) = until {
                crate::discord::race_discord_call(
                    &env.app.activation,
                    member.disable_communication_until_datetime(&env.ctx.http, until),
                )
                .await
            } else {
                crate::discord::race_discord_call(
                    &env.app.activation,
                    member.enable_communication(&env.ctx.http),
                )
                .await
            };
            let discord = match raced {
                crate::discord::DiscordCall::Cancelled => {
                    Err(crate::discord::cutoff_discord_error())
                }
                crate::discord::DiscordCall::Finished(result) => result,
            };
            let outcome = crate::cases::classify_discord(discord.as_ref().err());
            crate::cases::record(
                env.app,
                enrollment.clone(),
                crate::cases::CaseEntry {
                    action: if minutes == 0 {
                        crate::db::guild_data::CaseAction::TimeoutRemoval
                    } else {
                        crate::db::guild_data::CaseAction::Timeout
                    },
                    outcome,
                    subject: target.get(),
                    actor: Some(env.actor.get()),
                    reason: Some(reason.clone()),
                    evidence: crate::db::guild_data::CaseEvidence::Unavailable,
                },
                crate::cases::application_source(),
            )
            .await;
            lease_held(env)?;
            discord?;
            vars.insert(
                "duration".into(),
                crate::templates::format_duration(minutes.saturating_mul(60)),
            );
            vars.insert("target".into(), target_user.name.clone());
            vars.insert("target_id".into(), target.to_string());
            vars.insert("minutes".into(), minutes.to_string());
            vars.insert("reason".into(), reason.clone());
            if minutes == 0 {
                let v = timeout_log_vars(&vars, target, &target_user.name, &reason);
                logging::emit(env.app, env.ctx, env.guild_id, "timeout_remove", v).await;
            } else {
                let v = timeout_log_vars(&vars, target, &target_user.name, &reason);
                logging::emit(env.app, env.ctx, env.guild_id, "timeout_add", v).await;
            }
            log_mod(
                env,
                enrollment.clone(),
                &vars,
                ModLogEntry {
                    action: "timeout",
                    target,
                    target_name: &target_user.name,
                    reason: &reason,
                    dm: None,
                },
            )
            .await;
            Ok(BehaviorOutcome {
                response: None,
                vars,
                emitted_log_events: vec![
                    "mod_action".into(),
                    if minutes == 0 {
                        "timeout_remove".into()
                    } else {
                        "timeout_add".into()
                    },
                ],
                suppress_response: false,
                embed: None,
            })
        }
        Behavior::Warn { default_reason } => {
            let mut args = env.args.clone();
            let target = resolve_target(env, args.required("user")?).await?;
            let reason = if args.is_empty() {
                default_reason.clone()
            } else {
                args.rest()
            };
            let target_user = user_lookup(env, target).await?;
            lease_held(env)?;
            let warn_result = db::add_enrolled_warn(
                &env.app.db,
                enrollment.clone(),
                target.get() as i64,
                env.actor.get() as i64,
                &reason,
            )
            .await;
            lease_held(env)?;
            let outcome = crate::cases::classify_db_commit(&warn_result);
            crate::cases::record(
                env.app,
                enrollment.clone(),
                crate::cases::CaseEntry {
                    action: crate::db::guild_data::CaseAction::Warning,
                    outcome: outcome.clone(),
                    subject: target.get(),
                    actor: Some(env.actor.get()),
                    reason: Some(reason.clone()),
                    evidence: crate::db::guild_data::CaseEvidence::Unavailable,
                },
                crate::cases::application_source(),
            )
            .await;
            match (outcome, warn_result) {
                (crate::db::guild_data::CaseOutcome::Succeeded, _) => {}
                (crate::db::guild_data::CaseOutcome::Failed, Err(err)) => {
                    return Err(err);
                }
                _ => {
                    return Err(anyhow!(
                        "warn outcome is uncertain; verify it in the database"
                    ));
                }
            }
            vars.insert("target".into(), target_user.name.clone());
            vars.insert("target_id".into(), target.to_string());
            vars.insert("reason".into(), reason.clone());
            log_mod(
                env,
                enrollment.clone(),
                &vars,
                ModLogEntry {
                    action: "warn",
                    target,
                    target_name: &target_user.name,
                    reason: &reason,
                    dm: None,
                },
            )
            .await;
            Ok(BehaviorOutcome {
                response: None,
                vars,
                emitted_log_events: vec!["mod_action".into()],
                suppress_response: false,
                embed: None,
            })
        }
        Behavior::Warns => {
            let mut args = env.args.clone();
            let target = resolve_target(env, args.required("user")?).await?;
            let target_user = user_lookup(env, target).await?;
            vars.insert("target".into(), target_user.name.clone());
            vars.insert("target_id".into(), target.to_string());
            let warns =
                db::list_warns(&env.app.db, env.guild_id.get() as i64, target.get() as i64).await?;
            if warns.is_empty() {
                return Ok(BehaviorOutcome {
                    response: Some(format!("**{}** has no warnings.", target_user.name)),
                    vars,
                    emitted_log_events: Vec::new(),
                    suppress_response: false,
                    embed: None,
                });
            }
            let lines: Vec<String> = warns
                .iter()
                .map(|w| {
                    let reason = w.reason.clone().unwrap_or_default();
                    let ts = db::time_ago(&Some(w.created_at.clone()));
                    format!("`#{}` {reason} — {ts}", w.id)
                })
                .collect();
            let response = format!(
                "**{} warnings for {}:**\n{}",
                warns.len(),
                target_user.name,
                lines.join("\n")
            );
            Ok(BehaviorOutcome {
                response: Some(response),
                vars,
                emitted_log_events: Vec::new(),
                suppress_response: false,
                embed: None,
            })
        }
        Behavior::UserInfo => {
            super::userinfo::run(env, enrollment, &mut vars, userinfo_identity).await
        }
        Behavior::WarnClear => {
            let mut args = env.args.clone();
            let target = resolve_target(env, args.required("user")?).await?;
            let target_user = user_lookup(env, target).await?;
            let n = db::clear_enrolled_warns(&env.app.db, enrollment.clone(), target.get() as i64)
                .await?;
            vars.insert("target".into(), target_user.name.clone());
            vars.insert("target_id".into(), target.to_string());
            vars.insert("count".into(), n.to_string());
            let response = format!("Cleared {n} warnings for {}.", target_user.name);
            vars.insert("response".into(), response.clone());
            log_mod(
                env,
                enrollment.clone(),
                &vars,
                ModLogEntry {
                    action: "warnclear",
                    target,
                    target_name: &target_user.name,
                    reason: &n.to_string(),
                    dm: None,
                },
            )
            .await;
            Ok(BehaviorOutcome {
                response: Some(response),
                vars,
                emitted_log_events: vec!["mod_action".into()],
                suppress_response: false,
                embed: None,
            })
        }
        Behavior::Voice => {
            let mut args = env.args.clone();
            let token = args.required("user")?;
            // Ids and mentions parse before the member search. A name or nick
            // can only be searched when the guild is cached; otherwise the
            // reply is the same not-cached line as a cold id lookup.
            let guild_cached = env.ctx.cache.guild(env.guild_id).is_some();
            let target = match super::resolve_user_name(env.ctx, env.guild_id, &token) {
                super::UserNameMatch::Unique(id) => id,
                super::UserNameMatch::NotFound if !guild_cached => {
                    vars.insert("target".into(), token);
                    return Ok(BehaviorOutcome {
                        response: Some(super::voice_lookup::render_reply(
                            super::voice_lookup::GUILD_NOT_CACHED_TEMPLATE,
                            &vars,
                        )),
                        vars,
                        emitted_log_events: Vec::new(),
                        suppress_response: false,
                        embed: None,
                    });
                }
                super::UserNameMatch::NotFound => {
                    return Err(ArgumentError::unresolved_user().into());
                }
                super::UserNameMatch::Ambiguous => {
                    return Err(ArgumentError::invalid(
                        "user",
                        "That name matches more than one user. Use a mention or numeric user ID.",
                    )
                    .into());
                }
            };
            let target_user = user_lookup(env, target).await?;
            let snapshot = super::voice_lookup::snapshot_cached_voice(
                &env.ctx.cache,
                env.guild_id,
                env.actor,
                &env.actor_member.roles,
                target,
            );
            vars.insert("target".into(), target_user.name.clone());
            vars.insert("target_id".into(), target.to_string());
            let response = match snapshot {
                super::voice_lookup::VoiceLookupSnapshot::InChannel {
                    channel_id,
                    channel_name,
                } => {
                    vars.insert("channel".into(), channel_name);
                    vars.insert("channel_id".into(), channel_id.to_string());
                    Some(super::voice_lookup::render_reply(
                        super::voice_lookup::IN_CHANNEL_TEMPLATE,
                        &vars,
                    ))
                }
                super::voice_lookup::VoiceLookupSnapshot::NotInChannel => {
                    Some(super::voice_lookup::render_reply(
                        super::voice_lookup::NOT_IN_CHANNEL_TEMPLATE,
                        &vars,
                    ))
                }
                super::voice_lookup::VoiceLookupSnapshot::GuildNotCached => {
                    Some(super::voice_lookup::render_reply(
                        super::voice_lookup::GUILD_NOT_CACHED_TEMPLATE,
                        &vars,
                    ))
                }
                super::voice_lookup::VoiceLookupSnapshot::ChannelUnavailable => {
                    Some(super::voice_lookup::render_reply(
                        super::voice_lookup::CHANNEL_UNAVAILABLE_TEMPLATE,
                        &vars,
                    ))
                }
            };
            Ok(BehaviorOutcome {
                response,
                vars,
                emitted_log_events: Vec::new(),
                suppress_response: false,
                embed: None,
            })
        }
        Behavior::Banlist => {
            let limit = env
                .args
                .clone()
                .number::<i64>("limit", "Enter a whole number of bans to show.")?
                .unwrap_or(25);
            let bans = db::list_bans(&env.app.db, env.guild_id.get() as i64, limit).await?;
            if bans.is_empty() {
                return Ok(BehaviorOutcome {
                    response: Some("No bans recorded.".into()),
                    vars,
                    emitted_log_events: Vec::new(),
                    suppress_response: false,
                    embed: None,
                });
            }
            let lines: Vec<String> = bans
                .iter()
                .map(|b| {
                    let name = b.user_id.to_string();
                    let reason = b.reason.clone().unwrap_or_default();
                    let ts = db::time_ago(&Some(b.created_at.clone()));
                    let status = if b.active { "active" } else { "unbanned" };
                    format!("`{}` **{name}** ({status}) — {reason} — {ts}", b.user_id)
                })
                .collect();
            let response = format!("**Recent bans ({}):**\n{}", bans.len(), lines.join("\n"));
            Ok(BehaviorOutcome {
                response: Some(response),
                vars,
                emitted_log_events: Vec::new(),
                suppress_response: false,
                embed: None,
            })
        }
        Behavior::Purge { default_count } => {
            let count = env
                .args
                .clone()
                .number::<std::num::NonZeroU64>(
                    "count",
                    "Enter a positive whole number of messages to delete.",
                )?
                .map(std::num::NonZeroU64::get)
                .unwrap_or(u64::from(*default_count))
                .clamp(1, 100);
            let msgs = env
                .channel_id
                .messages(
                    &env.ctx.http,
                    serenity::builder::GetMessages::new().limit(count as u8),
                )
                .await?;
            let ids: Vec<serenity::model::id::MessageId> =
                msgs.iter().filter(|m| !m.pinned).map(|m| m.id).collect();
            let n = ids.len();
            refuse_fenced_discord_mutation(env).await?;
            if n > 0 {
                lease_held(env)?;
            }
            if n > 1 {
                let _ = crate::discord::race_discord_call(
                    &env.app.activation,
                    env.channel_id.delete_messages(&env.ctx.http, &ids),
                )
                .await;
            } else if n == 1 {
                let _ = crate::discord::race_discord_call(
                    &env.app.activation,
                    env.channel_id.delete_message(&env.ctx.http, ids[0]),
                )
                .await;
            }
            vars.insert("count".into(), n.to_string());
            log_mod(
                env,
                enrollment.clone(),
                &vars,
                ModLogEntry {
                    action: "purge",
                    target: env.actor,
                    target_name: "messages",
                    reason: &format!("{n} deleted"),
                    dm: None,
                },
            )
            .await;
            Ok(BehaviorOutcome {
                response: None,
                vars,
                emitted_log_events: vec!["mod_action".into()],
                suppress_response: false,
                embed: None,
            })
        }
        Behavior::Say => {
            let (target, text) = say_target_and_text(&env.args, env.channel_id)?;
            lease_held(env)?;
            match crate::discord::race_discord_call(
                &env.app.activation,
                target.say(&env.ctx.http, &text),
            )
            .await
            {
                crate::discord::DiscordCall::Cancelled => {
                    anyhow::bail!("writer lease is not held");
                }
                crate::discord::DiscordCall::Finished(result) => {
                    result?;
                }
            }
            vars.insert("channel".into(), format!("<#{}>", target));
            Ok(BehaviorOutcome {
                response: None,
                vars,
                emitted_log_events: Vec::new(),
                // The posted message is already visible in the invocation
                // channel, so a confirmation reply there would be redundant.
                suppress_response: target == env.channel_id,
                embed: None,
            })
        }
        Behavior::Slowmode { default_seconds } => {
            const SLOWMODE_RANGE: &str = "Enter a whole number from 0 to 21600 seconds.";
            let seconds = env
                .args
                .clone()
                .number::<u64>("seconds", SLOWMODE_RANGE)?
                .unwrap_or(*default_seconds);
            if seconds > 21600 {
                return Err(ArgumentError::invalid("seconds", SLOWMODE_RANGE).into());
            }
            refuse_fenced_discord_mutation(env).await?;
            lease_held(env)?;
            match crate::discord::race_discord_call(
                &env.app.activation,
                env.channel_id.edit(
                    &env.ctx.http,
                    EditChannel::new().rate_limit_per_user(seconds as u16),
                ),
            )
            .await
            {
                crate::discord::DiscordCall::Cancelled => {
                    anyhow::bail!("writer lease is not held");
                }
                crate::discord::DiscordCall::Finished(result) => {
                    result?;
                }
            }
            vars.insert("seconds".into(), seconds.to_string());
            let duration = crate::templates::format_duration(seconds);
            vars.insert("duration".into(), duration.clone());
            log_mod(
                env,
                enrollment.clone(),
                &vars,
                ModLogEntry {
                    action: "slowmode",
                    target: env.actor,
                    target_name: "channel",
                    reason: &duration,
                    dm: None,
                },
            )
            .await;
            Ok(BehaviorOutcome {
                response: None,
                vars,
                emitted_log_events: vec!["mod_action".into()],
                suppress_response: false,
                embed: None,
            })
        }
        Behavior::Setname => {
            let raw = env.args.clone().rest();
            let trimmed = raw.trim();
            // Empty / `clear` / `-` clears the Discord nickname (same as WebUI).
            let clear =
                trimmed.is_empty() || trimmed.eq_ignore_ascii_case("clear") || trimmed == "-";
            let name = if clear { "" } else { trimmed };
            db::validate_discord_nickname(name)
                .map_err(|error| ArgumentError::invalid("name", error.to_string()))?;
            let guild_id = env.guild_id.get();
            // Commit desired state plus a durable outbox row atomically. The
            // bot is the sole Discord side-effect worker, so bot/API writers
            // cannot apply nicknames out of commit order.
            db::patch_settings(
                &env.app.db,
                guild_id as i64,
                None,
                Some(Some(name.to_string())),
                None,
            )
            .await?;
            env.app.invalidate_configs();
            vars.insert(
                "name".into(),
                if clear {
                    "(cleared)".to_string()
                } else {
                    name.to_string()
                },
            );
            Ok(BehaviorOutcome {
                response: None,
                vars,
                emitted_log_events: Vec::new(),
                suppress_response: false,
                embed: None,
            })
        }
        Behavior::SetPrefix => {
            let prefix = env.args.clone().required("prefix")?;
            // Patch only prefix so other fields keep inheriting from global.
            lease_held(env)?;
            db::patch_settings(
                &env.app.db,
                env.guild_id.get() as i64,
                Some(Some(prefix.clone())),
                None,
                None,
            )
            .await?;
            env.app.invalidate_configs();
            vars.insert("prefix".into(), prefix);
            Ok(BehaviorOutcome {
                response: None,
                vars,
                emitted_log_events: Vec::new(),
                suppress_response: false,
                embed: None,
            })
        }
        Behavior::Template { action } => run_template(env, action).await,
        Behavior::Rule { action } => run_rule(env, action).await,
        Behavior::Logchannel { action } => run_logchannel(env, action).await,
        Behavior::Testregex => {
            let mut args = env.args.clone();
            let pattern = args.required("pattern")?;
            let sample = args.rest();
            if sample.len() > crate::normalize::USER_REGEX_MAX_SAMPLE_BYTES {
                return Err(ArgumentError::invalid(
                    "sample",
                    format!(
                        "Use at most {} bytes of sample text.",
                        crate::normalize::USER_REGEX_MAX_SAMPLE_BYTES
                    ),
                )
                .into());
            }
            // Same compile budget as WebUI /api/.../testregex and add_badword.
            let re = crate::normalize::compile_user_regex(&pattern)
                .map_err(|error| ArgumentError::invalid("pattern", error))?;
            let normalized = crate::normalize::normalize_lenient(&sample);
            let raw_match = re.is_match(&sample);
            let norm_match = re.is_match(&normalized);
            let response = format!(
                "Pattern `{pattern}`\nRaw match: {raw_match}\nNormalized match: {norm_match}\nNormalized sample: `{normalized}`"
            );
            Ok(BehaviorOutcome {
                response: Some(response),
                vars,
                emitted_log_events: Vec::new(),
                suppress_response: false,
                embed: None,
            })
        }
        Behavior::Help => {
            let cfg = env.app.configs.get(&env.app.db, env.guild_id.get()).await?;
            let mut args = env.args.clone();
            let response = if let Some(name) = args.next_arg() {
                match cfg.find_command(&name) {
                    Some(c) => super::usage::help_detail(
                        c,
                        &cfg.settings.prefix,
                        env.source_message.is_some(),
                    ),
                    None => {
                        return Err(ArgumentError::invalid(
                            "command",
                            "I couldn't find that command. Run help on its own for the list.",
                        )
                        .into());
                    }
                }
            } else {
                let mut by_cat: std::collections::BTreeMap<String, Vec<String>> =
                    Default::default();
                for c in cfg.commands.values() {
                    by_cat
                        .entry(c.category.clone())
                        .or_default()
                        .push(format!("`{}` — {}", c.name, c.description));
                }
                let mut out = format!("**Commands** (prefix `{}`)\n", cfg.settings.prefix);
                for (cat, cmds) in by_cat {
                    out.push_str(&format!("\n**{cat}**\n"));
                    out.push_str(&cmds.join("\n"));
                }
                out.push_str(&format!(
                    "\n\nUse `{}help <command>` for details. Slash equivalents exist too.",
                    cfg.settings.prefix
                ));
                out
            };
            Ok(BehaviorOutcome {
                response: Some(response),
                vars,
                emitted_log_events: Vec::new(),
                suppress_response: false,
                embed: None,
            })
        }
        Behavior::About => {
            let cfg = env.app.configs.get(&env.app.db, env.guild_id.get()).await?;
            let about = crate::templates::About {
                version: env!("CARGO_PKG_VERSION"),
                uptime_seconds: env.app.start.elapsed().as_secs(),
                prefix: &cfg.settings.prefix,
                webui_url: &env.app.cfg.bot.about_webui_url,
                instance: &env.app.cfg.bot.about_instance,
            };
            Ok(BehaviorOutcome {
                // Plain text for `{response}` templates and the Embed Links fallback.
                response: Some(crate::templates::about_text(&about)),
                vars,
                emitted_log_events: Vec::new(),
                suppress_response: false,
                embed: Some(crate::templates::about_embed(&about)),
            })
        }
        Behavior::Stats => {
            // Guild-scoped only — same contract as WebUI `/api/guilds/{id}/stats`.
            let enrollment = status_enrollment.context("status enrollment unavailable")?;
            let (embed, text) =
                stats_response(env.app, enrollment, env.app.start.elapsed().as_secs()).await?;
            Ok(BehaviorOutcome {
                // Plain text for `{response}` templates and the Embed Links fallback.
                response: Some(text),
                vars,
                emitted_log_events: Vec::new(),
                suppress_response: false,
                embed: Some(embed),
            })
        }
        Behavior::Plan { steps } => crate::commands::plans::run(env, steps).await,
    }
}

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

async fn stats_response(
    app: &crate::state::BotState,
    enrollment: &db::GuildEnrollment,
    uptime_seconds: u64,
) -> Result<(jmodguard::log_embeds::LogEmbed, String)> {
    let s = db::enrolled_guild_stats(&app.db, enrollment.clone()).await?;
    let api_task = jmodguard::read_link::try_read_link(
        &app.cfg.bot.read_target,
        app.cfg.bot.control_secret.as_str(),
    )
    .ok()
    .flatten()
    .map(|link| tokio::task::spawn_blocking(move || link.fetch_container_use_blocking()));
    // Cached by the background sampler. This does not open cgroup files or wait.
    let bot_use = jmodguard::cgroup::latest_container_sample();
    let cases = async {
        let (store, scope) = app.tenant.live(enrollment.clone()).await?;
        store.case_count(scope, crate::tenant::case_limits()).await
    }
    .await
    .inspect_err(|error| tracing::warn!("stats case-count lookup failed: {error:#}"))
    .ok();
    let updates = db::component_updates_status(&app.reads)
        .await
        .inspect_err(|error| tracing::warn!("release-status lookup failed: {error:#}"))
        .ok();
    let api_reading = match api_task {
        Some(task) => tokio::time::timeout(jmodguard::read_link::STATS_FETCH_TIMEOUT, task)
            .await
            .ok()
            .and_then(|joined| joined.ok().flatten()),
        None => None,
    };
    // The answering copy's label (`api pid N`) is diagnostic and not shown.
    let api_sample = api_reading.map(|response| response.sample);
    let now = chrono::Utc::now().timestamp();
    let embed = crate::templates::stats_with_container_use(
        crate::templates::stats_embed(
            uptime_seconds,
            cases,
            s.warns,
            s.bans,
            updates.as_deref(),
            now,
        ),
        &bot_use,
        api_sample.as_ref(),
    );
    let text = crate::templates::stats_text_with_container_use(
        crate::templates::stats_response_with_update_availability(
            uptime_seconds,
            cases,
            s.warns,
            s.bans,
            updates.as_deref(),
            now,
        ),
        &bot_use,
        api_sample.as_ref(),
    );
    Ok((embed, text))
}

/// Standard variables available to every command's response template.
pub fn behaviors_base_vars(env: &CmdEnv<'_>) -> std::collections::BTreeMap<String, String> {
    let mut vars = std::collections::BTreeMap::new();
    vars.insert("command".into(), env.cmd.name.clone());
    vars.insert("response".into(), String::new());
    vars.insert("user".into(), env.actor_member.display_name().to_string());
    vars.insert(
        "actor".into(),
        format!("{} (<@{}>)", env.actor_member.display_name(), env.actor),
    );
    vars.insert("actor_id".into(), env.actor.to_string());
    vars.insert(
        "guild".into(),
        env.ctx
            .cache
            .guild(env.guild_id)
            .map(|g| g.name.clone())
            .unwrap_or_else(|| env.guild_id.to_string()),
    );
    vars.insert("channel".into(), format!("<#{}>", env.channel_id));
    vars.insert("source_channel_id".into(), env.channel_id.to_string());
    vars
}

fn timeout_log_vars(
    vars: &std::collections::BTreeMap<String, String>,
    target: serenity::model::id::UserId,
    target_name: &str,
    reason: &str,
) -> std::collections::BTreeMap<String, String> {
    let mut vars = vars.clone();
    vars.extend(crate::templates::user_vars(
        target.get(),
        target_name,
        target_name,
    ));
    vars.insert("target_id".into(), target.to_string());
    vars.insert("reason".into(), reason.to_string());
    vars
}

async fn resolve_target(env: &CmdEnv<'_>, token: String) -> Result<serenity::model::id::UserId> {
    super::resolve_user(env.ctx, env.guild_id, &token)
        .await
        .ok_or_else(|| ArgumentError::unresolved_user().into())
}

fn ban_args(args: &Args, default_reason: &str) -> Result<(String, String, Option<u32>)> {
    let mut args = args.clone();
    let target = args.required("user")?;
    let minutes = if args.peek() == Some(BAN_MINUTES_FLAG) {
        args.next_arg();
        let expected = jmodguard::defaults::BAN_DURATION_ERROR;
        let value = args
            .number::<std::num::NonZeroU32>("minutes", expected)?
            .ok_or_else(|| ArgumentError::missing("minutes"))?;
        Some(value.get())
    } else {
        None
    };
    let reason = if args.is_empty() {
        default_reason.to_owned()
    } else {
        args.rest()
    };
    Ok((target, reason, minutes))
}

async fn target_and_reason(
    env: &CmdEnv<'_>,
    default_reason: &str,
) -> Result<(serenity::model::id::UserId, String)> {
    let mut args = env.args.clone();
    let target = resolve_target(env, args.required("user")?).await?;
    let reason = if args.is_empty() {
        default_reason.to_string()
    } else {
        args.rest()
    };
    Ok((target, reason))
}

pub(crate) struct PresentCommandBan<'a> {
    pub(crate) target: i64,
    pub(crate) known_name: Option<&'a str>,
    pub(crate) global_name: Option<&'a str>,
    pub(crate) actor: i64,
    pub(crate) actor_name: &'a str,
    pub(crate) reason: &'a str,
    pub(crate) discord_reason: Option<&'a str>,
    pub(crate) captured: Option<Option<i64>>,
}

pub(crate) async fn continue_present_command_ban(
    app: &crate::state::BotState,
    enrollment: Option<db::GuildEnrollment>,
    ban: PresentCommandBan<'_>,
) -> Result<db::CommandBanRecord> {
    let PresentCommandBan {
        target,
        known_name,
        global_name,
        actor,
        actor_name,
        reason,
        discord_reason,
        captured,
    } = ban;
    let subject = u64::try_from(target).unwrap_or(0);
    crate::cases::settle_present_application_ban(app, enrollment.clone(), subject, discord_reason)
        .await;
    if !app.activation.may_record() {
        return Ok(db::CommandBanRecord {
            published: None,
            expiry_ban: captured.flatten(),
        });
    }
    db::record_ban_if_absent_binding(
        &app.db,
        enrollment,
        db::EnrolledBanInput {
            user_id: target,
            user_name: known_name,
            user_display_name: global_name,
            moderator_id: Some(actor),
            moderator_name: Some(actor_name),
            reason,
            occurred_at: None,
        },
        db::BanRecord::Retry,
        None,
        captured,
    )
    .await
}

async fn record_ban_once(
    env: &CmdEnv<'_>,
    enrollment: Option<db::GuildEnrollment>,
    target: serenity::model::id::UserId,
    target_user: &UserInfo,
    reason: &str,
    kind: db::BanRecord,
    operation_id: Option<&str>,
) -> Result<Option<i64>> {
    if !env.app.activation.may_record() {
        return Ok(None);
    }
    db::record_enrolled_ban_if_absent(
        &env.app.db,
        enrollment,
        db::EnrolledBanInput {
            user_id: target.get() as i64,
            user_name: target_user.known_name.as_deref(),
            user_display_name: target_user.global_name.as_deref(),
            moderator_id: Some(env.actor.get() as i64),
            moderator_name: Some(&env.actor_member.user.name),
            reason,
            occurred_at: None,
        },
        kind,
        operation_id,
    )
    .await
}

async fn user_lookup(env: &CmdEnv<'_>, id: serenity::model::id::UserId) -> Result<UserInfo> {
    let guild_user = env.ctx.cache.guild(env.guild_id).and_then(|guild| {
        guild
            .members
            .get(&id)
            .map(|m| (m.user.name.clone(), m.user.global_name.clone()))
    });
    let (known_name, global_name) = match guild_user {
        Some((name, global_name)) => (Some(name), global_name),
        None => {
            let known_user = env.ctx.cache.user(id);
            (
                known_user.as_ref().map(|u| u.name.clone()),
                known_user.as_ref().and_then(|u| u.global_name.clone()),
            )
        }
    };
    let name = known_name.clone().unwrap_or_else(|| id.to_string());
    Ok(UserInfo {
        name,
        known_name,
        global_name,
    })
}

struct UserInfo {
    name: String,
    known_name: Option<String>,
    global_name: Option<String>,
}

fn parse_channel_mention(token: &str) -> Option<ChannelId> {
    token
        .strip_prefix("<#")
        .and_then(|t| t.strip_suffix('>'))
        .and_then(|t| t.parse().ok())
}

/// Resolves `!say` arguments into the target channel and the text to post.
/// A leading `<#id>` mention redirects the post; without one the invocation
/// channel is the target. Errors when no text remains.
fn say_target_and_text(args: &Args, invocation: ChannelId) -> Result<(ChannelId, String)> {
    let mut args = args.clone();
    let mut text = args.rest();
    let mut target = invocation;
    if let Some(ch) = parse_channel_mention(text.split_whitespace().next().unwrap_or("")) {
        target = ch;
        text = text
            .split_once(char::is_whitespace)
            .map(|x| x.1)
            .unwrap_or("")
            .to_string();
    }
    let text = text.trim();
    if text.is_empty() {
        return Err(ArgumentError::missing("text").into());
    }
    Ok((target, text.to_string()))
}

struct ModLogEntry<'a> {
    action: &'a str,
    target: serenity::model::id::UserId,
    target_name: &'a str,
    reason: &'a str,
    dm: Option<mod_reason_dm::ModReasonDmOutcome>,
}

async fn log_mod(
    env: &CmdEnv<'_>,
    enrollment: Option<db::GuildEnrollment>,
    vars: &std::collections::BTreeMap<String, String>,
    entry: ModLogEntry<'_>,
) {
    let ModLogEntry {
        action,
        target,
        target_name,
        reason,
        dm,
    } = entry;
    let reason = match dm {
        Some(mod_reason_dm::ModReasonDmOutcome::Cancelled) | None => reason.to_string(),
        Some(outcome) => format!(
            "{}{}",
            reason,
            mod_reason_dm::render_mod_reason_dm_clause(outcome)
        ),
    };
    logging::emit_mod_action(
        env.app,
        enrollment,
        env.ctx,
        env.guild_id,
        vars.clone(),
        logging::ModActionLog {
            action,
            target_id: target.get(),
            target_name,
            target_display: target_name,
            actor_id: env.actor.get(),
            actor_name: env.actor_member.display_name(),
            source_channel_id: env.channel_id.get(),
            reason: &reason,
        },
    )
    .await;
}

// ---------------------------------------------------------------------------
// template / rule / logchannel subcommands
// ---------------------------------------------------------------------------

async fn run_template(env: &CmdEnv<'_>, default_action: &str) -> Result<BehaviorOutcome> {
    let mut args = env.args.clone();
    let action = args
        .next_arg()
        .unwrap_or_else(|| default_action.to_string());
    let vars = std::collections::BTreeMap::new();
    match action.as_str() {
        LIST => {
            let guild = env.guild_id.get() as i64;
            let mut tpl = db::list_templates(&env.app.db, guild).await?;
            let global = db::list_templates(&env.app.db, 0).await?;
            let existing: std::collections::HashSet<String> =
                tpl.iter().map(|(e, _)| e.clone()).collect();
            tpl.extend(global.into_iter().filter(|(e, _)| !existing.contains(e)));
            let response = tpl
                .iter()
                .map(|(e, t)| {
                    let snippet = jmodguard::scalars::clip(t, 60).0;
                    format!("`{e}` — {snippet}…")
                })
                .collect::<Vec<_>>()
                .join("\n");
            Ok(BehaviorOutcome {
                response: Some(format!("**Event templates:**\n{response}")),
                vars,
                emitted_log_events: Vec::new(),
                suppress_response: false,
                embed: None,
            })
        }
        GET => {
            let event = args
                .required("event")
                .map_err(|error| error.for_action(GET))?;
            let cfg = env.app.configs.get(&env.app.db, env.guild_id.get()).await?;
            let t = cfg.templates.get(&event).cloned().unwrap_or_default();
            Ok(BehaviorOutcome {
                response: Some(format!("`{event}`:\n```\n{t}\n```")),
                vars,
                emitted_log_events: Vec::new(),
                suppress_response: false,
                embed: None,
            })
        }
        SET => {
            let event = args
                .required("event")
                .map_err(|error| error.for_action(SET))?;
            let text = args.rest();
            if text.trim().is_empty() {
                return Err(ArgumentError::missing("text").for_action(SET).into());
            }
            db::upsert_template(&env.app.db, env.guild_id.get() as i64, &event, &text).await?;
            env.app.invalidate_configs();
            Ok(BehaviorOutcome {
                response: Some(format!("Template `{event}` updated for this server.")),
                vars,
                emitted_log_events: Vec::new(),
                suppress_response: false,
                embed: None,
            })
        }
        RESET => {
            let event = args
                .required("event")
                .map_err(|error| error.for_action(RESET))?;
            db::delete_template(&env.app.db, env.guild_id.get() as i64, &event).await?;
            env.app.invalidate_configs();
            Ok(BehaviorOutcome {
                response: Some(format!("Template `{event}` reset to global/default.")),
                vars,
                emitted_log_events: Vec::new(),
                suppress_response: false,
                embed: None,
            })
        }
        _ => Err(ArgumentError::invalid("action", "Choose a template action shown below.").into()),
    }
}

async fn run_rule(env: &CmdEnv<'_>, default_action: &str) -> Result<BehaviorOutcome> {
    let mut args = env.args.clone();
    let (action, rule_id) = rule_action_and_id(&mut args, default_action);
    let vars = std::collections::BTreeMap::new();
    match action.as_str() {
        LIST => {
            let cfg = env.app.configs.get(&env.app.db, env.guild_id.get()).await?;
            let mut lines = Vec::new();
            for id in crate::types::RULE_IDS {
                if let Some(r) = cfg.rules.get(id) {
                    let state = if !r.enabled {
                        "disabled"
                    } else if r.dry_run {
                        "dry-run"
                    } else {
                        "enabled"
                    };
                    let actions = r
                        .actions
                        .iter()
                        .map(|a| format!("{}@{}", a.action, a.at))
                        .collect::<Vec<_>>()
                        .join(", ");
                    lines.push(format!("`{id}` — {state} — actions: {actions}"));
                }
            }
            Ok(BehaviorOutcome {
                response: Some(format!("**Automod rules:**\n{}", lines.join("\n"))),
                vars,
                emitted_log_events: Vec::new(),
                suppress_response: false,
                embed: None,
            })
        }
        TOGGLE => {
            if rule_id.is_empty() {
                return Err(ArgumentError::missing("rule").for_action(TOGGLE).into());
            }
            let cfg = env.app.configs.get(&env.app.db, env.guild_id.get()).await?;
            let previous = cfg.rules.get(&rule_id).ok_or_else(|| {
                ArgumentError::invalid("rule", "Choose a configured automod rule.")
                    .for_action(TOGGLE)
            })?;
            let mut rule = previous.clone();
            rule.enabled = !rule.enabled;
            save_command_rule(env, &rule_id, previous, &rule).await?;
            env.app.invalidate_configs();
            Ok(BehaviorOutcome {
                response: Some(format!(
                    "Rule `{rule_id}` is now {}.",
                    if rule.enabled { "enabled" } else { "disabled" }
                )),
                vars,
                emitted_log_events: Vec::new(),
                suppress_response: false,
                embed: None,
            })
        }
        DRYRUN => {
            if rule_id.is_empty() {
                return Err(ArgumentError::missing("rule").for_action(DRYRUN).into());
            }
            let on = match args.next_arg().as_deref() {
                None | Some("on") | Some("true") => true,
                Some("off") | Some("false") => false,
                Some(_) => {
                    return Err(ArgumentError::invalid("value", "Use on or off.")
                        .for_action(DRYRUN)
                        .into());
                }
            };
            let cfg = env.app.configs.get(&env.app.db, env.guild_id.get()).await?;
            let previous = cfg.rules.get(&rule_id).ok_or_else(|| {
                ArgumentError::invalid("rule", "Choose a configured automod rule.")
                    .for_action(DRYRUN)
            })?;
            let mut rule = previous.clone();
            set_rule_dry_run(&rule_id, &mut rule, on)?;
            save_command_rule(env, &rule_id, previous, &rule).await?;
            env.app.invalidate_configs();
            Ok(BehaviorOutcome {
                response: Some(format!("Rule `{rule_id}` dry-run is now {on}.")),
                vars,
                emitted_log_events: Vec::new(),
                suppress_response: false,
                embed: None,
            })
        }
        _ => Err(ArgumentError::invalid("action", "Choose a rule action shown below.").into()),
    }
}

async fn save_command_rule(
    env: &CmdEnv<'_>,
    id: &str,
    previous: &crate::types::RuleDef,
    rule: &crate::types::RuleDef,
) -> Result<()> {
    let guild = env.guild_id.get() as i64;
    let db = &env.app.db;
    if id == jmodguard::onboarding_trap::RULE_ID {
        if jmodguard::onboarding_trap::role_removal_requires_manage(
            env.guild_id.get(),
            previous,
            rule,
        ) {
            // The invocation member has the caller's roles even when the
            // cached member still lists a revoked role.
            let cached = env
                .ctx
                .cache
                .guild(env.guild_id)
                .map(|guild| (guild.owner_id, guild.member_permissions(&env.actor_member)));
            let (owner, permissions) = match cached {
                Some(actor) => actor,
                None => {
                    let guild = env.ctx.http.get_guild(env.guild_id).await?;
                    (guild.owner_id, guild.member_permissions(&env.actor_member))
                }
            };
            db::decide_control_actor(
                db::ControlActorNeed::ManageGuild(guild),
                i64::try_from(env.actor.get())?,
                env.app.cfg.bot.owner_id,
                Some(db::CachedGuildActor {
                    guild_owner_id: i64::try_from(owner.get())?,
                    permissions: permissions.bits(),
                }),
            )
            .map_err(|_| {
                anyhow!("You need Manage Server to change or activate onboarding role removal")
            })?;
        }
        db::compare_and_set_onboarding_trap(db, guild, None, previous, rule).await?;
    } else {
        db::upsert_rule(db, guild, id, rule).await?;
    }
    Ok(())
}

fn rule_action_and_id(args: &mut Args, default_action: &str) -> (String, String) {
    let mut action = args
        .next_arg()
        .unwrap_or_else(|| default_action.to_string());
    let mut rule_id = args.next_arg().unwrap_or_default();
    // Slash options arrive as (name, action); prefix as (action, name).
    if crate::types::RULE_IDS.contains(&action.as_str()) {
        std::mem::swap(&mut action, &mut rule_id);
    }
    (action, rule_id)
}

fn set_rule_dry_run(rule_id: &str, rule: &mut crate::types::RuleDef, on: bool) -> Result<()> {
    if rule_id == "attachment_flood" {
        let mode = rule.params.get("mode").and_then(|value| value.as_str());
        if !matches!(mode, Some("exact_image_test" | "exact_image")) {
            return Err(anyhow!("convert the legacy image rule in the WebUI first"));
        }
    }
    if !matches!(rule_id, "attachment_flood" | "repeat_text") || rule.dry_run == on {
        rule.dry_run = on;
        return Ok(());
    }
    if rule_id == "attachment_flood" {
        rule.params["mode"] = if on {
            "exact_image_test"
        } else {
            "exact_image"
        }
        .into();
    }
    let actions = if on {
        &["log"][..]
    } else {
        &["delete", "ban"][..]
    };
    let preference = rule
        .actions
        .iter()
        .find(|a| a.action == "ban")
        .or_else(|| rule.actions.iter().find(|a| a.action == "log"));
    let delete_days = preference.map_or(0, |a| a.delete_days);
    let purge_last_hour = preference.is_some_and(|a| a.purge_last_hour);
    rule.actions = actions
        .iter()
        .map(|action| crate::types::ActionDef {
            at: 1,
            action: (*action).into(),
            duration_minutes: 0,
            delete_days: if *action == "delete" { 0 } else { delete_days },
            purge_last_hour: *action != "delete" && purge_last_hour,
            reason: "spam match".into(),
        })
        .collect();
    rule.dry_run = on;
    Ok(())
}

fn guild_log_channel_event(event: &str, action: &'static str) -> Result<()> {
    if event == crate::types::SYSTEM_LOG_EVENT {
        return Err(ArgumentError::invalid(
            "event",
            "System admins manage this destination in System log channels.",
        )
        .for_action(action)
        .into());
    }
    Ok(())
}

async fn run_logchannel(env: &CmdEnv<'_>, default_action: &str) -> Result<BehaviorOutcome> {
    let mut args = env.args.clone();
    let action = args
        .next_arg()
        .unwrap_or_else(|| default_action.to_string());
    let vars = std::collections::BTreeMap::new();
    let guild = env.guild_id.get() as i64;
    match action.as_str() {
        LIST => {
            let lc = db::list_log_channels(&env.app.db, guild).await?;
            if lc.is_empty() {
                return Ok(BehaviorOutcome {
                    response: Some(
                        "No log channels configured. Use `!logchannel set <event> <#channel>`."
                            .into(),
                    ),
                    vars,
                    emitted_log_events: Vec::new(),
                    suppress_response: false,
                    embed: None,
                });
            }
            let response = lc
                .iter()
                .map(|(e, c)| format!("`{e}` -> <#{c}>"))
                .collect::<Vec<_>>()
                .join("\n");
            Ok(BehaviorOutcome {
                response: Some(format!("**Log channels:**\n{response}")),
                vars,
                emitted_log_events: Vec::new(),
                suppress_response: false,
                embed: None,
            })
        }
        SET => {
            let event = args
                .required("event")
                .map_err(|error| error.for_action(SET))?;
            guild_log_channel_event(&event, SET)?;
            if !crate::types::is_log_event(&event) {
                return Err(ArgumentError::invalid("event", "Choose a known log event.")
                    .for_action(SET)
                    .into());
            }
            let token = args
                .required("channel")
                .map_err(|error| error.for_action(SET))?;
            let channel = parse_channel_mention(&token)
                .or_else(|| token.parse::<ChannelId>().ok())
                .ok_or_else(|| {
                    ArgumentError::invalid(
                        "channel",
                        "Use a channel mention or numeric channel ID.",
                    )
                    .for_action(SET)
                })?;
            crate::discord::validate_log_channel_guild(&env.ctx.http, env.guild_id.get(), channel)
                .await?;
            db::upsert_log_channel(&env.app.db, guild, &event, channel.get() as i64).await?;
            env.app.invalidate_configs();
            Ok(BehaviorOutcome {
                response: Some(format!("`{event}` now logs to <#{channel}>.")),
                vars,
                emitted_log_events: Vec::new(),
                suppress_response: false,
                embed: None,
            })
        }
        UNSET => {
            let event = args
                .required("event")
                .map_err(|error| error.for_action(UNSET))?;
            guild_log_channel_event(&event, UNSET)?;
            db::delete_log_channel(&env.app.db, guild, &event).await?;
            env.app.invalidate_configs();
            Ok(BehaviorOutcome {
                response: Some(format!("`{event}` logging cleared for this server.")),
                vars,
                emitted_log_events: Vec::new(),
                suppress_response: false,
                embed: None,
            })
        }
        _ => {
            Err(ArgumentError::invalid("action", "Choose a log channel action shown below.").into())
        }
    }
}

// ---------------------------------------------------------------------------
// slash option specs
// ---------------------------------------------------------------------------

pub struct OptionSpec {
    pub name: &'static str,
    pub kind: CommandOptionType,
    pub required: bool,
    pub description: &'static str,
}

fn opt(
    name: &'static str,
    kind: CommandOptionType,
    required: bool,
    description: &'static str,
) -> OptionSpec {
    OptionSpec {
        name,
        kind,
        required,
        description,
    }
}

pub fn slash_spec(behavior: &Behavior) -> Vec<OptionSpec> {
    use CommandOptionType::{Boolean, Channel, Integer, String as Str, User};
    match behavior {
        Behavior::Ban { .. } => vec![
            opt("user", User, true, "User to ban"),
            opt(
                "minutes",
                Integer,
                false,
                "Unban after this many minutes (omit for permanent)",
            ),
            opt("reason", Str, false, "Ban reason"),
            opt(
                "dm",
                Boolean,
                false,
                jmodguard::defaults::SLASH_MOD_REASON_DM_OPTION_TEMPLATE,
            ),
        ],
        Behavior::Softban { .. } => vec![
            opt("user", User, true, "User to softban"),
            opt("reason", Str, false, "Softban reason"),
        ],
        Behavior::Unban { .. } => vec![
            opt("user", User, true, "User to unban"),
            opt("reason", Str, false, "Unban reason"),
        ],
        Behavior::Kick { .. } => vec![
            opt("user", User, true, "User to kick"),
            opt("reason", Str, false, "Kick reason"),
            opt(
                "dm",
                Boolean,
                false,
                jmodguard::defaults::SLASH_MOD_REASON_DM_OPTION_TEMPLATE,
            ),
        ],
        Behavior::Timeout { .. } => vec![
            opt("user", User, true, "User to timeout"),
            opt(
                "minutes",
                Integer,
                false,
                "Timeout length in minutes (0 = remove)",
            ),
            opt("reason", Str, false, "Timeout reason"),
        ],
        Behavior::Warn { .. } => vec![
            opt("user", User, true, "User to warn"),
            opt("reason", Str, true, "Warning reason"),
        ],
        Behavior::Warns | Behavior::WarnClear => vec![opt("user", User, true, "User")],
        Behavior::UserInfo => vec![opt("user", User, false, "User to inspect")],
        Behavior::Voice => vec![opt("user", User, true, "User")],
        Behavior::Purge { .. } => {
            vec![opt("count", Integer, false, "Number of messages (max 100)")]
        }
        Behavior::Say => vec![opt("text", Str, true, "Text to post")],
        Behavior::Slowmode { .. } => vec![opt("seconds", Integer, true, "Slowmode seconds")],
        // Optional so omitting the option clears (same as prefix `!setname` with no args).
        Behavior::Setname => vec![opt(
            "name",
            Str,
            false,
            "Bot nickname (omit, clear, or - to reset)",
        )],
        Behavior::SetPrefix => vec![opt("prefix", Str, true, "New prefix")],
        Behavior::Template { .. } => vec![
            opt("action", Str, true, "list | get | set | reset"),
            opt("event", Str, false, "Event type"),
            opt("text", Str, false, "Template text"),
        ],
        Behavior::Rule { .. } => vec![
            opt("name", Str, true, "Rule name"),
            opt("action", Str, false, "toggle | dryrun"),
            opt("value", Str, false, "on | off (dryrun)"),
        ],
        Behavior::Logchannel { .. } => vec![
            opt("action", Str, true, "list | set | unset"),
            opt("event", Str, false, "Event type"),
            opt("channel", Channel, false, "Target channel"),
        ],
        // Only advertise a target when a step can consume it. Otherwise a
        // reply/log-only plan has no user parameter at all.
        Behavior::Plan { steps } if crate::commands::plans::plan_accepts_target(steps) => {
            vec![opt("user", User, false, "Target user")]
        }
        Behavior::Plan { .. } => vec![],
        Behavior::Testregex => vec![
            opt("pattern", Str, true, "Regex pattern"),
            opt("sample", Str, true, "Sample text"),
        ],
        Behavior::Help => vec![opt("command", Str, false, "Command name")],
        _ => vec![],
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn timeout_add_log_uses_target_identity() {
        assert_timeout_log_identity("timeout_add", 10);
    }

    #[test]
    fn timeout_remove_log_uses_target_identity() {
        assert_timeout_log_identity("timeout_remove", 0);
    }

    fn assert_timeout_log_identity(event: &str, minutes: u64) {
        let actor_id = 111111111111111111_u64;
        let target = serenity::model::id::UserId::new(222222222222222222);
        let actor = format!("Moderator (<@{actor_id}>)");
        // behaviors_base_vars supplies the moderator as user; the timeout arm
        // adds duration before building its event-specific log variables.
        let base = BTreeMap::from([
            ("user".into(), "Moderator".into()),
            ("actor".into(), actor.clone()),
            ("actor_id".into(), actor_id.to_string()),
            ("guild".into(), "Test server".into()),
            ("channel".into(), "<#333333333333333333>".into()),
            ("source_channel_id".into(), "333333333333333333".into()),
            (
                "duration".into(),
                crate::templates::format_duration(minutes.saturating_mul(60)),
            ),
        ]);
        let template = crate::defaults::default_templates()
            .into_iter()
            .find(|(name, _)| *name == event)
            .unwrap()
            .1;
        // user_lookup uses the decimal ID when a cached name is unavailable.
        for target_name in ["Target".to_string(), target.to_string()] {
            let mut vars = timeout_log_vars(&base, target, &target_name, "test reason");
            assert_eq!(vars["actor"], actor);
            assert_eq!(vars["actor_id"], actor_id.to_string());
            assert_eq!(vars["target_id"], target.to_string());
            assert_eq!(vars["duration"], base["duration"]);
            assert_eq!(vars["reason"], "test reason");
            // logging::emit supplies time at delivery, after command vars.
            vars.insert("time".into(), "2026-11-09T12:00:00Z".into());
            let embed = jmodguard::log_embeds::render(event, template, &vars);
            let field = |name: &str| {
                let label = format!("{} {name}", jmodguard::emoji::label(name).unwrap());
                &embed.fields.iter().find(|f| f.name == label).unwrap().value
            };
            assert_eq!(
                field("User"),
                &format!("{target_name} · <@{target}> (`{target}`)"),
                "{event} must identify the target"
            );
            assert_eq!(field("Moderator"), &actor);
            let rendered = crate::templates::render(template, &vars);
            for text in std::iter::once(&rendered)
                .chain([&embed.title, &embed.description])
                .chain(embed.fields.iter().flat_map(|f| [&f.name, &f.value]))
            {
                assert!(!text.contains(['{', '}']), "unresolved placeholder: {text}");
            }
        }
        assert_eq!(base["user"], "Moderator");
        assert!(!base.contains_key("mention"));
        assert!(!base.contains_key("user_id"));
    }

    #[test]
    fn timed_ban_prefix_and_slash_parse_the_same_duration_and_reason() {
        let command = crate::defaults::default_commands()
            .into_iter()
            .find(|c| c.name == "ban")
            .unwrap();
        let options = vec![
            ("reason".into(), "repeated spam".into()),
            ("minutes".into(), "60".into()),
            ("user".into(), "42".into()),
            ("dm".into(), "true".into()),
        ];
        let (parts, dm) = super::super::options_to_args_with_dm(&command, &options);
        assert!(dm);
        for args in [
            Args::new("42 --minutes 60 repeated spam"),
            Args::from_parts(parts),
        ] {
            assert_eq!(
                ban_args(&args, "default").unwrap(),
                ("42".into(), "repeated spam".into(), Some(60))
            );
        }
        assert_eq!(
            ban_args(&Args::new("42 --minutes 1"), "default").unwrap(),
            ("42".into(), "default".into(), Some(1))
        );
        assert_eq!(
            ban_args(&Args::new("42 60 minutes of spam"), "default").unwrap(),
            ("42".into(), "60 minutes of spam".into(), None)
        );
        let options = vec![
            ("user".into(), "42".into()),
            ("reason".into(), "spam".into()),
        ];
        let (parts, _) = super::super::options_to_args_with_dm(&command, &options);
        assert_eq!(
            ban_args(&Args::from_parts(parts), "default").unwrap(),
            ("42".into(), "spam".into(), None)
        );
        for value in ["", "0", "-1", "1.5", "later", "4294967296"] {
            assert!(ban_args(&Args::new(&format!("42 --minutes {value}")), "default").is_err());
        }
    }

    #[test]
    fn timed_ban_has_optional_minutes() {
        let specs = super::slash_spec(&crate::types::Behavior::Ban {
            default_reason: String::new(),
            delete_days: 0,
        });
        assert!(specs.iter().any(|s| s.name == "minutes"
            && s.kind == serenity::model::application::CommandOptionType::Integer
            && !s.required));
    }

    use std::collections::BTreeMap;

    use super::*;

    #[test]
    fn voice_and_stats_skip_uncaptured_case_enrollment() {
        assert!(skips_case_enrollment(&Behavior::Voice));
        assert!(skips_case_enrollment(&Behavior::Stats));
        assert!(!skips_case_enrollment(&Behavior::Help));
    }

    #[tokio::test]
    async fn stats_counts_cases_and_reports_unavailable_stores() {
        use crate::db::guild_data::{CaseAction, CaseEvidence, CaseOutcome};
        use crate::db::guild_stores::{
            StoreId, StorePolicy, assign_initial_placement, register_store,
        };

        let path =
            std::env::temp_dir().join(format!("stats_cases_{:032x}.db", rand::random::<u128>()));
        let database = db::Db::open(&path, 2).unwrap();
        let app = crate::state::BotState::new(Default::default(), database).unwrap();
        let enrollment = db::enroll_guild(&app.db, 10, 100).await.unwrap().unwrap();
        app.tenant.activate(enrollment.clone()).await.unwrap();
        assert!(
            crate::cases::record(
                &app,
                Some(enrollment.clone()),
                crate::cases::CaseEntry {
                    action: CaseAction::Ban,
                    outcome: CaseOutcome::Succeeded,
                    subject: 42,
                    actor: None,
                    reason: None,
                    evidence: CaseEvidence::Unavailable,
                },
                crate::cases::application_source(),
            )
            .await
            .is_some()
        );
        assert_eq!(db::guild_stats(&app.db, 10).await.unwrap().events, 0);
        let cases_only = stats_response(&app, &enrollment, 20).await.unwrap().0;
        assert_eq!(stats_field(&cases_only, "Cases"), "`1`", "{cases_only:?}");
        assert!(
            !cases_only
                .fields
                .iter()
                .any(|f| f.name == "Moderation records"),
            "{cases_only:?}"
        );

        db::insert_event(
            &app.db,
            10,
            "member_ban",
            None,
            None,
            &serde_json::Value::Null,
        )
        .await
        .unwrap();
        assert_eq!(db::guild_stats(&app.db, 10).await.unwrap().events, 1);
        let legacy_and_cases = stats_response(&app, &enrollment, 20).await.unwrap().0;
        assert_eq!(
            stats_field(&legacy_and_cases, "Cases"),
            "`1`",
            "{legacy_and_cases:?}"
        );

        let (store, scope) = app.tenant.live(enrollment.clone()).await.unwrap();
        store.close_membership(scope).await.unwrap();
        let closed = stats_response(&app, &enrollment, 20).await.unwrap().0;
        assert_eq!(stats_field(&closed, "Cases"), "`unavailable`", "{closed:?}");

        db::retire_guild_enrollment(&app.db, 10, 100).await.unwrap();
        let replacement = db::enroll_guild(&app.db, 10, 101).await.unwrap().unwrap();
        assert_ne!(enrollment.id, replacement.id);
        assert!(stats_response(&app, &enrollment, 20).await.is_err());
        let empty = db::enroll_guild(&app.db, 20, 100).await.unwrap().unwrap();
        let unplaced = stats_response(&app, &empty, 20).await.unwrap().0;
        assert_eq!(
            stats_field(&unplaced, "Cases"),
            "`unavailable`",
            "{unplaced:?}"
        );
        app.tenant.activate(empty.clone()).await.unwrap();
        let zero = stats_response(&app, &empty, 20).await.unwrap().0;
        assert_eq!(stats_field(&zero, "Cases"), "`0`", "{zero:?}");

        let offline_enrollment = db::enroll_guild(&app.db, 30, 100).await.unwrap().unwrap();
        let offline = StoreId::new();
        register_store(&app.db, offline.clone(), StorePolicy::Shared)
            .await
            .unwrap();
        assign_initial_placement(&app.db, 30, offline)
            .await
            .unwrap();
        let offline = stats_response(&app, &offline_enrollment, 20)
            .await
            .unwrap()
            .0;
        assert_eq!(
            stats_field(&offline, "Cases"),
            "`unavailable`",
            "{offline:?}"
        );

        drop(store);
        drop(app);
        crate::tenant::remove_sidecars(&path);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    #[tokio::test]
    async fn stats_release_read_failure_is_unavailable() {
        let path =
            std::env::temp_dir().join(format!("stats_release_{:032x}.db", rand::random::<u128>()));
        let db = db::Db::open(&path, 2).unwrap();
        // An empty successful read still means no known release observations.
        db.with_conn(|conn| {
            conn.execute_batch_bounded("DELETE FROM component_updates", 1024 * 1024)?;
            conn.execute_batch_bounded("INSERT INTO warns (guild_id, user_id, moderator_id, reason, created_at) VALUES (10, 42, 99, 'test', '2026-10-05T00:00:00Z')", 1024 * 1024)?;
            Ok(())
        }).await.unwrap();
        let app =
            crate::state::BotState::new(crate::config::BotProcessConfig::default(), db.clone())
                .unwrap();
        let enrollment = db::enroll_guild(&app.db, 10, 100).await.unwrap().unwrap();
        let healthy = stats_response(&app, &enrollment, 20).await.unwrap().0;
        assert_eq!(stats_field(&healthy, "Warns"), "`1`", "{healthy:?}");
        assert!(
            stats_field(&healthy, "Container use").contains("**Bot CPU:** `unavailable`"),
            "{healthy:?}"
        );
        assert!(
            stats_field(&healthy, "Container use")
                .contains("**API memory (real program use):** `unavailable`"),
            "{healthy:?}"
        );
        for component in ["bot", "api", "webui"] {
            let expected = format!("**{component}:** not checked");
            let releases = stats_field(&healthy, "Release status");
            let line = releases
                .lines()
                .find(|line| line.starts_with(&format!("**{component}:**")));
            assert_eq!(line, Some(expected.as_str()), "{healthy:?}");
        }
        db.with_conn(|conn| {
            conn.execute_batch_bounded("DROP TABLE component_updates", 1024 * 1024)?;
            Ok(())
        })
        .await
        .unwrap();
        let (unavailable, text) = stats_response(&app, &enrollment, 20).await.unwrap();
        // The plain-text form (custom `{response}`, Embed Links fallback) keeps
        // the pre-embed layout and the same data.
        for line in [
            "**📊 Stats (this server)**",
            "**⏱️ Uptime:** `20s`",
            "**⚠️ Warns:** `1`",
            "**Release status**\nunavailable",
            "**Container use**\n**Bot CPU:** `unavailable`",
            "**Bot memory (real program use):** `not reported by host`",
            "**API memory (real program use):** `unavailable`",
        ] {
            assert!(text.contains(line), "{line} missing from {text}");
        }
        assert_eq!(
            stats_field(&unavailable, "Release status"),
            "`unavailable`",
            "{unavailable:?}"
        );
        assert_eq!(unavailable.color, jmodguard::log_embeds::YELLOW);
        assert!(
            !format!("{unavailable:?}").contains('❓'),
            "{unavailable:?}"
        );
        assert_eq!(stats_field(&unavailable, "Warns"), "`1`", "{unavailable:?}");
        assert_eq!(
            stats_field(&unavailable, "Uptime"),
            "`20s`",
            "{unavailable:?}"
        );
        assert!(
            stats_field(&unavailable, "Container use").contains("**Bot CPU:** `unavailable`"),
            "{unavailable:?}"
        );
        assert!(
            stats_field(&unavailable, "Container use")
                .contains("**Bot memory (real program use):** `not reported by host`"),
            "{unavailable:?}"
        );
        assert!(
            stats_field(&unavailable, "Container use").contains("**API CPU:** `unavailable`"),
            "{unavailable:?}"
        );
        assert!(
            !format!("{unavailable:?}").contains("0.0%"),
            "{unavailable:?}"
        );
        drop(app);
        let _ = std::fs::remove_file(path);
    }

    // API-read blocking vs the async runtime is covered by
    // `stats_hanging_api_read_returns_within_fetch_timeout`.
    #[tokio::test(flavor = "current_thread")]
    async fn stats_api_fetch_does_not_block_concurrent_async_work() {
        let path =
            std::env::temp_dir().join(format!("stats_parallel_{:032x}.db", rand::random::<u128>()));
        let db = db::Db::open(&path, 2).unwrap();
        let mut cfg = crate::config::BotProcessConfig::default();
        cfg.bot.read_target = "127.0.0.1:1".into();
        cfg.bot.control_secret = jmodguard::config::ControlSecret::new("x".repeat(32));
        let app = crate::state::BotState::new(cfg, db.clone()).unwrap();
        let enrollment = db::enroll_guild(&app.db, 10, 100).await.unwrap().unwrap();
        let progress = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let progress_flag = std::sync::Arc::clone(&progress);
        // The test runtime has one thread, so the spawned task runs only while
        // the stats fetch is waiting.
        let watcher = tokio::spawn(async move {
            progress_flag.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            stats_response(&app, &enrollment, 5),
        )
        .await;
        assert!(
            progress.load(std::sync::atomic::Ordering::SeqCst),
            "concurrent work must run while the stats fetch waits"
        );
        watcher.await.unwrap();
        drop(app);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn stats_invalid_read_target_still_returns_api_rows_unavailable() {
        let path = std::env::temp_dir().join(format!(
            "stats_bad_read_target_{:032x}.db",
            rand::random::<u128>()
        ));
        let db = db::Db::open(&path, 2).unwrap();
        let mut cfg = crate::config::BotProcessConfig::default();
        cfg.bot.read_target = "0.0.0.0:8083".into();
        cfg.bot.control_secret = jmodguard::config::ControlSecret::new("x".repeat(32));
        let app = crate::state::BotState::new(cfg, db.clone()).unwrap();
        let enrollment = db::enroll_guild(&app.db, 10, 100).await.unwrap().unwrap();
        let text = stats_response(&app, &enrollment, 5).await.unwrap().0;
        assert!(
            stats_field(&text, "Container use").contains("**API CPU:** `unavailable`"),
            "{text:?}"
        );
        assert!(
            stats_field(&text, "Container use")
                .contains("**API memory (real program use):** `unavailable`"),
            "{text:?}"
        );
        drop(app);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn stats_hanging_api_read_returns_within_fetch_timeout() {
        use tokio::io::AsyncReadExt as _;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let path = std::env::temp_dir().join(format!(
            "stats_hanging_api_{:032x}.db",
            rand::random::<u128>()
        ));
        let db = db::Db::open(&path, 2).unwrap();
        let mut cfg = crate::config::BotProcessConfig::default();
        cfg.bot.read_target = addr.to_string();
        cfg.bot.control_secret = jmodguard::config::ControlSecret::new("x".repeat(32));
        let app = crate::state::BotState::new(cfg, db.clone()).unwrap();
        let enrollment = db::enroll_guild(&app.db, 10, 100).await.unwrap().unwrap();
        let budget =
            jmodguard::read_link::STATS_FETCH_TIMEOUT + std::time::Duration::from_millis(150);
        let deadline = crossbeam_channel::after(budget);
        let (_, (text, _)) = tokio::time::timeout(budget, async {
            tokio::join!(
                async {
                    let (mut stream, _) = listener.accept().await.unwrap();
                    let mut byte = [0];
                    stream.read_exact(&mut byte).await.unwrap();
                    stream
                },
                async { stats_response(&app, &enrollment, 5).await.unwrap() }
            )
        })
        .await
        .expect("stats must return while the API peer withholds its response");
        // A final synchronous poll can finish late even when Tokio returns Ok.
        assert_eq!(
            deadline.try_recv(),
            Err(crossbeam_channel::TryRecvError::Empty),
            "stats returned after the fetch deadline"
        );
        assert!(
            stats_field(&text, "Container use").contains("**API CPU:** `unavailable`"),
            "{text:?}"
        );
        assert!(
            stats_field(&text, "Container use")
                .contains("**API memory (real program use):** `unavailable`"),
            "{text:?}"
        );
        drop(app);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn status_does_not_wait_for_a_cpu_sample() {
        let deadline = crossbeam_channel::after(std::time::Duration::from_millis(200));
        let embed = crate::templates::stats_with_container_use(
            crate::templates::stats_embed(0, Some(0), 0, 0, Some(&[]), 0),
            &jmodguard::cgroup::latest_container_sample(),
            None,
        );
        assert_eq!(
            deadline.try_recv(),
            Err(crossbeam_channel::TryRecvError::Empty),
            "status must return without waiting for a CPU sample"
        );
        let text = stats_field(&embed, "Container use");
        assert!(text.contains("**Bot CPU:** `unavailable`"), "{text}");
        assert!(
            text.contains("**Bot memory (real program use):** `not reported by host`"),
            "{text}"
        );
        assert!(text.contains("**API CPU:** `unavailable`"), "{text}");
        assert!(
            text.contains("**API memory (real program use):** `unavailable`"),
            "{text}"
        );
        assert!(!text.contains("0.0%"), "{text}");
        assert!(!text.contains("0 B"), "{text}");
    }

    fn stats_field(embed: &jmodguard::log_embeds::LogEmbed, name: &str) -> String {
        embed
            .fields
            .iter()
            .find(|field| {
                field.name == format!("{} {name}", jmodguard::emoji::label(name).unwrap())
            })
            .unwrap_or_else(|| panic!("{name} missing from {embed:?}"))
            .value
            .clone()
    }

    #[test]
    fn rule_command_keeps_the_rule_id_for_prefix_and_slash_order() {
        let mut prefix = Args::new("dryrun attachment_flood off");
        assert_eq!(
            rule_action_and_id(&mut prefix, "list"),
            ("dryrun".into(), "attachment_flood".into())
        );
        assert_eq!(prefix.next_arg().as_deref(), Some("off"));

        let command = crate::defaults::default_commands()
            .into_iter()
            .find(|command| matches!(command.behavior, Behavior::Rule { .. }))
            .unwrap();
        let options = [
            ("name".into(), "repeat_text".into()),
            ("action".into(), "dryrun".into()),
            ("value".into(), "off".into()),
        ];
        let mut slash =
            Args::from_parts(super::super::options_to_args_with_dm(&command, &options).0);
        assert_eq!(
            rule_action_and_id(&mut slash, "list"),
            ("dryrun".into(), "repeat_text".into())
        );
        assert_eq!(slash.next_arg().as_deref(), Some("off"));
    }

    #[tokio::test]
    async fn onboarding_rule_command_requires_manage_server_to_activate_role_removal() {
        use serenity::all::{
            Guild, GuildCreateEvent, GuildId, Member, Permissions, Role, RoleId, UserId,
        };
        use std::sync::Arc;

        let guild_id = GuildId::new(10);
        let actor = UserId::new(7);
        let mut guild = Guild::default();
        guild.id = guild_id;
        guild.owner_id = UserId::new(1);
        let mut everyone = Role::default();
        everyone.id = RoleId::new(guild_id.get());
        guild.roles.insert(everyone.id, everyone);
        let mut manager = Role::default();
        manager.id = RoleId::new(30);
        manager.permissions = Permissions::MANAGE_GUILD;
        let mut member = Member::default();
        member.guild_id = guild_id;
        member.user.id = actor;
        let mut manager_member = member.clone();
        manager_member.roles.push(manager.id);
        guild.roles.insert(manager.id, manager);
        // A role revoked before the invocation may still be on the cached member.
        guild.members.insert(actor, manager_member.clone());
        let cache = Arc::new(serenity::cache::Cache::new());
        cache.update(
            &mut serde_json::from_value::<GuildCreateEvent>(serde_json::to_value(guild).unwrap())
                .unwrap(),
        );
        let ctx = mod_reason_dm::fixture_context_for_dm_order_test(
            Arc::new(serenity::http::Http::new("fixture")),
            cache,
        )
        .await;
        let path = std::env::temp_dir().join(format!(
            "onboarding_command_{:032x}.db",
            rand::random::<u128>()
        ));
        let app = Arc::new(
            crate::state::BotState::new(Default::default(), db::Db::open(&path, 2).unwrap())
                .unwrap(),
        );
        let command = crate::defaults::default_commands()
            .into_iter()
            .find(|command| matches!(command.behavior, Behavior::Rule { .. }))
            .unwrap();
        let id = jmodguard::onboarding_trap::RULE_ID;
        for (enabled, dry_run, args) in [
            (false, false, format!("toggle {id}")),
            (true, true, format!("{id} dryrun off")),
        ] {
            let mut previous = db::get_rule(&app.db, 0, id).await.unwrap().unwrap();
            previous.enabled = enabled;
            previous.dry_run = dry_run;
            previous.params["role_id"] = serde_json::json!("20");
            previous.params["remove_role_ids"] = serde_json::json!(["22"]);
            db::upsert_rule(&app.db, 10, id, &previous).await.unwrap();
            app.invalidate_configs();
            let version = db::get_config_version(&app.db).await.unwrap();
            let mut env = CmdEnv {
                app: &app,
                ctx: &ctx,
                cmd: &command,
                guild_id,
                channel_id: ChannelId::new(2),
                actor,
                actor_member: member.clone(),
                args: Args::new(&args),
                dm: false,
                source_message: None,
            };
            let denial = run_rule(&env, "list")
                .await
                .err()
                .map(|error| error.to_string());
            assert_eq!(
                denial.as_deref(),
                Some("You need Manage Server to change or activate onboarding role removal"),
                "{args}"
            );
            assert_eq!(
                db::get_rule(&app.db, 10, id).await.unwrap(),
                Some(previous.clone())
            );
            assert_eq!(db::get_config_version(&app.db).await.unwrap(), version);

            env.actor_member = manager_member.clone();
            run_rule(&env, "list").await.unwrap();
            previous.enabled = true;
            previous.dry_run = false;
            assert_eq!(db::get_rule(&app.db, 10, id).await.unwrap(), Some(previous));
        }
        drop(app);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn dedicated_rules_switch_between_dry_run_and_enforcement() {
        for (id, index) in [("attachment_flood", 1), ("repeat_text", 2)] {
            let mut rule = crate::defaults::default_rules().remove(index);
            set_rule_dry_run(id, &mut rule, false).unwrap();
            jmodguard::image_spam::validate_rule(id, &rule).unwrap();
            assert!(!rule.dry_run);
            assert_eq!(
                rule.actions
                    .iter()
                    .map(|a| a.action.as_str())
                    .collect::<Vec<_>>(),
                vec!["delete", "ban"]
            );
            set_rule_dry_run(id, &mut rule, true).unwrap();
            jmodguard::image_spam::validate_rule(id, &rule).unwrap();
            assert!(rule.dry_run);
            assert_eq!(
                rule.actions
                    .iter()
                    .map(|a| a.action.as_str())
                    .collect::<Vec<_>>(),
                vec!["log"]
            );
        }
    }

    #[test]
    fn ban_purge_dry_run_command_preserves_spam_ban_preferences() {
        for (id, index) in [("attachment_flood", 1), ("repeat_text", 2)] {
            for (purge, days) in [(false, 0), (true, 0), (false, 1)] {
                let mut rule = crate::defaults::default_rules().remove(index);
                set_rule_dry_run(id, &mut rule, false).unwrap();
                rule.actions[1].purge_last_hour = purge;
                rule.actions[1].delete_days = days;
                set_rule_dry_run(id, &mut rule, true).unwrap();
                jmodguard::image_spam::validate_rule(id, &rule).unwrap();
                assert_eq!(rule.actions[0].action, "log");
                set_rule_dry_run(id, &mut rule, false).unwrap();
                jmodguard::image_spam::validate_rule(id, &rule).unwrap();
                assert_eq!(rule.actions[0].delete_days, 0);
                assert!(!rule.actions[0].purge_last_hour);
                assert_eq!(rule.actions[1].purge_last_hour, purge);
                assert_eq!(rule.actions[1].delete_days, days);
            }
        }
    }

    #[test]
    fn legacy_image_rule_requires_explicit_conversion() {
        let mut rule = crate::defaults::default_rules().remove(1);
        rule.params = serde_json::json!({"window_secs": 60, "min_channels": 3});
        assert!(set_rule_dry_run("attachment_flood", &mut rule, false).is_err());
        assert!(set_rule_dry_run("attachment_flood", &mut rule, true).is_err());
        assert!(rule.params.get("mode").is_none());
    }
    use crate::types::Behavior;

    #[test]
    fn kick_ban_slash_specs_include_optional_dm_flag() {
        use serenity::model::application::CommandOptionType;
        let kick_specs = slash_spec(&Behavior::Kick {
            default_reason: "Kicked by a moderator".into(),
        });
        let kick_dm = kick_specs
            .iter()
            .find(|o| o.name == "dm")
            .expect("kick dm option");
        assert_eq!(kick_dm.kind, CommandOptionType::Boolean);
        assert!(!kick_dm.required);
        let ban_specs = slash_spec(&Behavior::Ban {
            default_reason: "Banned by a moderator".into(),
            delete_days: 0,
        });
        let ban_dm = ban_specs
            .iter()
            .find(|o| o.name == "dm")
            .expect("ban dm option");
        assert_eq!(ban_dm.kind, CommandOptionType::Boolean);
        assert!(!ban_dm.required);
        assert_eq!(
            kick_dm.description,
            jmodguard::defaults::SLASH_MOD_REASON_DM_OPTION_TEMPLATE
        );
        assert_eq!(
            jmodguard::templates::render(kick_dm.description, &BTreeMap::new()),
            jmodguard::templates::render(
                jmodguard::defaults::SLASH_MOD_REASON_DM_OPTION_TEMPLATE,
                &BTreeMap::new(),
            )
        );
    }

    #[test]
    fn setname_slash_name_option_is_optional() {
        let specs = slash_spec(&Behavior::Setname);
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].name, "name");
        assert!(
            !specs[0].required,
            "optional name lets /setname clear like prefix !setname with no args"
        );
    }

    #[test]
    fn target_capable_plan_slash_user_option_is_optional() {
        let specs = slash_spec(&Behavior::Plan {
            steps: vec![crate::types::PlanStep::AddRole { role_id: 1 }],
        });
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].name, "user");
        assert_eq!(specs[0].kind, CommandOptionType::User);
        assert!(!specs[0].required);
    }

    #[test]
    fn reply_only_plan_has_no_user_option() {
        let specs = slash_spec(&Behavior::Plan {
            steps: vec![crate::types::PlanStep::Reply {
                template: "hello".into(),
            }],
        });
        assert!(specs.is_empty());
    }

    #[test]
    fn say_without_mention_targets_invocation_channel() {
        let (target, text) =
            say_target_and_text(&Args::new("hello world"), ChannelId::new(7)).unwrap();
        assert_eq!(target, ChannelId::new(7));
        assert_eq!(text, "hello world");
    }

    #[test]
    fn say_with_mention_redirects_and_strips_channel() {
        let (target, text) =
            say_target_and_text(&Args::new("<#42> hello there"), ChannelId::new(7)).unwrap();
        assert_eq!(target, ChannelId::new(42));
        assert_eq!(text, "hello there");
    }

    #[test]
    fn say_with_mention_of_invocation_channel_stays_same_channel() {
        let (target, text) = say_target_and_text(&Args::new("<#7> hi"), ChannelId::new(7)).unwrap();
        assert_eq!(target, ChannelId::new(7));
        assert_eq!(text, "hi");
    }

    #[test]
    fn say_rejects_zero_and_overflow_channel_tokens_without_panicking() {
        let (target, text) =
            say_target_and_text(&Args::new("<#0> hello"), ChannelId::new(7)).unwrap();
        assert_eq!(target, ChannelId::new(7));
        assert_eq!(text, "<#0> hello");
        let (target, text) = say_target_and_text(
            &Args::new("<#18446744073709551616> hello"),
            ChannelId::new(7),
        )
        .unwrap();
        assert_eq!(target, ChannelId::new(7));
        assert_eq!(text, "<#18446744073709551616> hello");
        assert!(parse_channel_mention("0").is_none());
        assert!("0".parse::<ChannelId>().is_err());
    }

    #[test]
    fn say_without_text_errors() {
        assert!(say_target_and_text(&Args::new(""), ChannelId::new(7)).is_err());
        assert!(say_target_and_text(&Args::new("<#42>"), ChannelId::new(7)).is_err());
        assert!(say_target_and_text(&Args::new("<#42>   "), ChannelId::new(7)).is_err());
    }

    #[test]
    fn say_text_is_trimmed() {
        let (_, text) =
            say_target_and_text(&Args::new("<#42>   padded  "), ChannelId::new(7)).unwrap();
        assert_eq!(text, "padded");
    }

    #[test]
    fn cancelled_mod_reason_dm_aborts_present_ban_followup() {
        let err =
            abort_if_mod_reason_dm_cancelled(Some(mod_reason_dm::ModReasonDmOutcome::Cancelled))
                .expect_err("cancelled DM must abort");
        assert_eq!(err.to_string(), "writer lease is not held");
        assert!(
            abort_if_mod_reason_dm_cancelled(Some(mod_reason_dm::ModReasonDmOutcome::Sent)).is_ok()
        );
        assert!(abort_if_mod_reason_dm_cancelled(None).is_ok());
    }

    #[tokio::test]
    async fn record_only_skips_local_ban_row_when_reason_dm_cancelled() {
        let path = std::env::temp_dir().join(format!(
            "record_only_dm_cancel_{:032x}.db",
            rand::random::<u128>()
        ));
        let db = db::Db::open(&path, 2).unwrap();
        let app =
            crate::state::BotState::new(crate::config::BotProcessConfig::default(), db).unwrap();
        let enrollment = db::enroll_guild(&app.db, 10, 100).await.unwrap().unwrap();
        app.tenant.activate(enrollment.clone()).await.unwrap();
        let dm = Some(mod_reason_dm::ModReasonDmOutcome::Cancelled);
        if abort_if_mod_reason_dm_cancelled(dm).is_ok() {
            continue_present_command_ban(
                &app,
                Some(enrollment.clone()),
                PresentCommandBan {
                    target: 99,
                    known_name: Some("target"),
                    global_name: None,
                    actor: 42,
                    actor_name: "mod",
                    reason: "raid",
                    discord_reason: None,
                    captured: None,
                },
            )
            .await
            .unwrap();
        }
        let rows = db::list_enrolled_bans(&app.db, enrollment, 10)
            .await
            .unwrap();
        assert!(rows.is_empty(), "cancelled DM must not record a ban row");
        drop(app);
        crate::tenant::remove_sidecars(&path);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }
}

#[cfg(test)]
#[path = "softban_tests.rs"]
mod softban_tests;

#[cfg(test)]
#[path = "ban_expiry_tests.rs"]
mod ban_expiry_tests;

#[cfg(test)]
#[path = "rank_tests.rs"]
mod rank_tests;

#[cfg(test)]
#[path = "purge_tests.rs"]
mod purge_tests;
