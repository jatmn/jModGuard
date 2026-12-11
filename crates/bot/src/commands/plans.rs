//! Action-plan executor for custom commands.
//!
//! Steps run sequentially; each failing step is traced and execution
//! continues. Plans report through the `plan_executed` Discord event; plans with
//! moderation steps also retain their existing durable execution summary.

use anyhow::{Result, anyhow};
use serenity::model::id::{RoleId, UserId};

use super::usage::ArgumentError;
use super::{BehaviorOutcome, CmdEnv, PermLevel, refuse_fenced_discord_mutation};
use crate::types::PlanStep;
use crate::{db, logging};

enum PlanCursor {
    Step(usize),
    Complete,
}

struct PlanExecution<'a> {
    steps: &'a [PlanStep],
    cursor: PlanCursor,
    responses: Vec<String>,
    emitted_log_events: Vec<String>,
}

impl<'a> PlanExecution<'a> {
    fn new(steps: &'a [PlanStep]) -> Self {
        Self {
            steps,
            cursor: if steps.is_empty() {
                PlanCursor::Complete
            } else {
                PlanCursor::Step(0)
            },
            responses: Vec::new(),
            emitted_log_events: Vec::new(),
        }
    }

    fn current(&self) -> Option<(usize, &'a PlanStep)> {
        match self.cursor {
            PlanCursor::Step(index) => Some((index, &self.steps[index])),
            PlanCursor::Complete => None,
        }
    }

    // Both success and failure finish this invocation-local step. Prior remote
    // effects remain committed; the caller logs failure and continues.
    fn advance(&mut self) {
        if let PlanCursor::Step(index) = self.cursor {
            self.cursor = if index + 1 < self.steps.len() {
                PlanCursor::Step(index + 1)
            } else {
                PlanCursor::Complete
            };
        }
    }
}

pub async fn run(env: &CmdEnv<'_>, steps: &[PlanStep]) -> Result<BehaviorOutcome> {
    let enrollment = crate::cases::capture(env.app, env.guild_id.get()).await;
    let mut vars = super::behaviors::behaviors_base_vars(env);
    // A plan's first argument is a target only when one of its steps can act
    // on another user. Reply/log-only plans must remain free to accept normal
    // command text without trying to parse it as a Discord user.
    let target = if plan_accepts_target(steps) {
        resolve_target(env).await?
    } else {
        None
    };
    if plan_requires_target(steps) && target.is_none() {
        return Err(ArgumentError::missing("user").into());
    }
    // Public plans are self-service by design. Supplying a target turns a
    // state-changing plan into a moderation operation, so never let an
    // `everyone` command grant roles, DM, or moderate another member.
    if target.is_some() && !plan_permission_allows_target(&env.cmd.permission) {
        return Err(anyhow!(
            "targeted action plans require the command permission to be mod or higher"
        ));
    }
    // Timeout, kick and ban steps follow the built-in commands' role
    // hierarchy. Refuse before any step runs; each such step rechecks it.
    if let Some(target) = target
        && plan_requires_target(steps)
    {
        super::behaviors::refuse_outranked_target(env, target).await?;
    }
    if let Some(target) = target {
        vars.insert("target_id".into(), target.to_string());
        vars.insert(
            "target".into(),
            plan_target_name(&env.ctx.cache, env.guild_id, target),
        );
    }
    let mut execution = PlanExecution::new(steps);
    let mut skipped = Vec::new();

    while let Some((idx, step)) = execution.current() {
        let res = run_step(
            env,
            enrollment.clone(),
            step,
            target,
            &mut vars,
            &mut execution.responses,
            &mut execution.emitted_log_events,
        )
        .await;
        if let Err(e) = res {
            if let Some(refusal) = e.downcast_ref::<super::behaviors::HierarchyRefusal>() {
                skipped.push((step, refusal.to_string()));
            }
            tracing::warn!("plan step {idx} of `{}` failed: {e:#}", env.cmd.name);
        }
        execution.advance();
    }
    if let Some(notice) = skipped_steps_notice(&skipped) {
        vars.insert(PLAN_STEP_SKIPPED_VAR.into(), notice);
    }
    let PlanExecution {
        responses,
        mut emitted_log_events,
        ..
    } = execution;

    let content = if responses.is_empty() {
        String::new()
    } else {
        responses.join("\n")
    };
    vars.insert("content".into(), content.clone());
    vars.insert("response".into(), content.clone());

    let _ = record_moderation_plan(
        &env.app.db,
        enrollment,
        env.actor.get() as i64,
        &env.cmd.name,
        steps,
    )
    .await;
    if !emitted_log_events
        .iter()
        .any(|event| event == "plan_executed")
    {
        let log_vars = super::command_log_vars_in_guild(
            &env.cmd.name,
            "plan_executed",
            &vars,
            &env.ctx.cache,
            Some(env.guild_id),
            env.actor,
            env.channel_id,
        );
        logging::emit(env.app, env.ctx, env.guild_id, "plan_executed", log_vars).await;
        emitted_log_events.push("plan_executed".into());
    }

    Ok(BehaviorOutcome {
        response: if content.is_empty() {
            None
        } else {
            Some(content)
        },
        vars,
        emitted_log_events,
        suppress_response: false,
        embed: None,
    })
}

async fn record_moderation_plan(
    db: &db::Db,
    enrollment: Option<db::GuildEnrollment>,
    actor: i64,
    command: &str,
    steps: &[PlanStep],
) -> Result<()> {
    if plan_requires_target(steps) {
        // Preserve the existing summary, not a claim that every step succeeded.
        // Selected moderation steps record their own outcomes separately.
        db::insert_enrolled_event(
            db,
            enrollment,
            "plan_executed",
            Some(actor),
            Some(actor),
            &serde_json::json!({"command": command, "steps": steps.len(), "moderation": true}),
        )
        .await?;
    }
    Ok(())
}

fn plan_target_name(
    cache: &serenity::cache::Cache,
    guild_id: serenity::model::id::GuildId,
    target: UserId,
) -> String {
    super::cached_username(cache, Some(guild_id), target).unwrap_or_else(|| target.to_string())
}

pub(super) fn plan_requires_target(steps: &[PlanStep]) -> bool {
    steps.iter().any(|step| {
        matches!(
            step,
            PlanStep::Timeout { .. } | PlanStep::Kick | PlanStep::Ban { .. }
        )
    })
}

pub(super) fn plan_permission_allows_target(permission: &str) -> bool {
    PermLevel::parse(permission) >= PermLevel::Mod
}

pub(crate) fn plan_accepts_target(steps: &[PlanStep]) -> bool {
    steps.iter().any(|step| {
        matches!(
            step,
            PlanStep::Dm { .. }
                | PlanStep::AddRole { .. }
                | PlanStep::RemoveRole { .. }
                | PlanStep::Timeout { .. }
                | PlanStep::Kick
                | PlanStep::Ban { .. }
        )
    })
}

async fn resolve_target(env: &CmdEnv<'_>) -> Result<Option<UserId>> {
    let Some(token) = env.args.clone().next_arg() else {
        return Ok(None);
    };
    if token.is_empty() {
        return Ok(None);
    }
    super::resolve_user(env.ctx, env.guild_id, &token)
        .await
        .map(Some)
        .ok_or_else(|| ArgumentError::unresolved_user().into())
}

async fn target_member(env: &CmdEnv<'_>, target: UserId) -> Result<serenity::model::guild::Member> {
    if let Some(member) = env
        .ctx
        .cache
        .guild(env.guild_id)
        .and_then(|guild| guild.members.get(&target).cloned())
    {
        return Ok(member);
    }
    env.guild_id
        .member(&env.ctx.http, target)
        .await
        .map_err(|e| anyhow!("target is not available in this server: {e}"))
}

/// Plan variable holding skipped-step notices. The reply renderer keeps it
/// visible whatever the command's response template.
pub(super) const PLAN_STEP_SKIPPED_VAR: &str = "plan_step_skipped";

/// Rechecks the role hierarchy right before a moderation step, since roles
/// may change while earlier steps run. A refusal skips only this step.
async fn recheck_rank(env: &CmdEnv<'_>, target: UserId) -> Result<()> {
    super::behaviors::refuse_outranked_target(env, target).await
}

/// The reply notice for steps the role hierarchy skipped, without implying
/// earlier steps were undone: the first in full, then one bounded summary
/// counting every later skipped step by type.
fn skipped_steps_notice(skipped: &[(&PlanStep, String)]) -> Option<String> {
    let name = |step: &PlanStep| match step {
        PlanStep::Timeout { .. } => "timeout",
        PlanStep::Kick => "kick",
        _ => "ban",
    };
    let ((first, reason), rest) = skipped.split_first()?;
    let mut notice = jmodguard::templates::render_bounded(
        jmodguard::defaults::PLAN_STEP_SKIPPED_TEMPLATE,
        &std::collections::BTreeMap::from([
            ("step".into(), name(first).to_owned()),
            ("reason".into(), reason.clone()),
        ]),
        2000,
    );
    let mut counts: Vec<(&str, usize)> = Vec::new();
    for (step, _) in rest {
        match counts.iter_mut().find(|(seen, _)| *seen == name(step)) {
            Some((_, count)) => *count += 1,
            None => counts.push((name(step), 1)),
        }
    }
    if !counts.is_empty() {
        let steps = counts
            .iter()
            .map(|(step, count)| format!("`{step}` ×{count}"))
            .collect::<Vec<_>>()
            .join(", ");
        notice.push('\n');
        notice.push_str(&jmodguard::templates::render_bounded(
            jmodguard::defaults::PLAN_STEPS_ALSO_SKIPPED_TEMPLATE,
            &std::collections::BTreeMap::from([("steps".into(), steps)]),
            2000,
        ));
    }
    Some(notice)
}

async fn require_plan_writer(activation: &crate::activation::Activation) -> Result<()> {
    #[cfg(test)]
    plan_effect_pause::checkpoint().await;
    if !activation.may_record() {
        anyhow::bail!("writer lease is not held");
    }
    Ok(())
}

async fn run_guarded_case_step(
    app: &crate::state::BotState,
    actor: UserId,
    enrollment: Option<db::GuildEnrollment>,
    action: crate::db::guild_data::CaseAction,
    target: UserId,
    discord: impl std::future::Future<Output = serenity::Result<()>>,
) -> Result<()> {
    require_plan_writer(&app.activation).await?;
    let result = match crate::discord::race_discord_call(&app.activation, discord).await {
        crate::discord::DiscordCall::Cancelled => {
            let cancelled = Err(crate::discord::cutoff_discord_error());
            record_step_outcome(app, actor, enrollment, action, target, &cancelled).await;
            anyhow::bail!("writer lease is not held");
        }
        crate::discord::DiscordCall::Finished(result) => result,
    };
    require_plan_writer(&app.activation).await?;
    record_step_outcome(app, actor, enrollment, action, target, &result).await;
    result.map_err(|error| anyhow!("{error}"))
}

async fn run_step(
    env: &CmdEnv<'_>,
    enrollment: Option<db::GuildEnrollment>,
    step: &PlanStep,
    target: Option<UserId>,
    vars: &mut std::collections::BTreeMap<String, String>,
    responses: &mut Vec<String>,
    emitted_log_events: &mut Vec<String>,
) -> Result<()> {
    let guild_id = env.guild_id;
    match step {
        PlanStep::Reply { template } => {
            let text = crate::templates::render(template, vars);
            responses.push(text);
            vars.insert("response".into(), responses.join("\n"));
        }
        PlanStep::Dm { template } => {
            refuse_fenced_discord_mutation(env).await?;
            let text = crate::templates::render(template, vars);
            let user_id = target.unwrap_or(env.actor);
            require_plan_writer(&env.app.activation).await?;
            let channel = match crate::discord::race_discord_call(
                &env.app.activation,
                env.ctx
                    .http
                    .create_private_channel(&serde_json::json!({"recipient_id": user_id.get()})),
            )
            .await
            {
                crate::discord::DiscordCall::Cancelled => {
                    anyhow::bail!("ban outcome is uncertain; verify it in Discord");
                }
                crate::discord::DiscordCall::Finished(channel) => channel?,
            };
            require_plan_writer(&env.app.activation).await?;
            let _ = crate::discord::race_discord_call(
                &env.app.activation,
                channel.say(&env.ctx.http, &text),
            )
            .await;
        }
        PlanStep::Log { event, template } => {
            let text = crate::templates::render(template, vars);
            let mut v = vars.clone();
            v.insert("content".into(), text);
            require_plan_writer(&env.app.activation).await?;
            let v = super::command_log_vars_in_guild(
                &env.cmd.name,
                event,
                &v,
                &env.ctx.cache,
                Some(guild_id),
                env.actor,
                env.channel_id,
            );
            logging::emit(env.app, env.ctx, guild_id, event, v).await;
            // Explicit steps always emit; only outcome reports use this tracking to deduplicate.
            emitted_log_events.push(event.clone());
        }
        PlanStep::AddRole { role_id } => {
            let member = target_member(env, target.unwrap_or(env.actor)).await?;
            refuse_fenced_discord_mutation(env).await?;
            require_plan_writer(&env.app.activation).await?;
            match crate::discord::race_discord_call(
                &env.app.activation,
                member.add_role(&env.ctx.http, RoleId::new(*role_id)),
            )
            .await
            {
                crate::discord::DiscordCall::Cancelled => {
                    anyhow::bail!("ban outcome is uncertain; verify it in Discord");
                }
                crate::discord::DiscordCall::Finished(result) => result?,
            }
        }
        PlanStep::RemoveRole { role_id } => {
            let member = target_member(env, target.unwrap_or(env.actor)).await?;
            refuse_fenced_discord_mutation(env).await?;
            require_plan_writer(&env.app.activation).await?;
            match crate::discord::race_discord_call(
                &env.app.activation,
                member.remove_role(&env.ctx.http, RoleId::new(*role_id)),
            )
            .await
            {
                crate::discord::DiscordCall::Cancelled => {
                    anyhow::bail!("ban outcome is uncertain; verify it in Discord");
                }
                crate::discord::DiscordCall::Finished(result) => result?,
            }
        }
        PlanStep::Timeout { minutes } => {
            let target = target.expect("target-required plan steps are validated before execution");
            recheck_rank(env, target).await?;
            let mut member = target_member(env, target).await?;
            let until = serenity::model::Timestamp::from_unix_timestamp(
                chrono::Utc::now().timestamp() + (*minutes as i64) * 60,
            )
            .map_err(|e| anyhow!("invalid timeout: {e}"))?;
            refuse_fenced_discord_mutation(env).await?;
            run_guarded_case_step(
                env.app,
                env.actor,
                enrollment.clone(),
                crate::db::guild_data::CaseAction::Timeout,
                target,
                member.disable_communication_until_datetime(&env.ctx.http, until),
            )
            .await?;
        }
        PlanStep::Kick => {
            let target = target.expect("target-required plan steps are validated before execution");
            super::behaviors::refuse_bot_target(env, target)?;
            recheck_rank(env, target).await?;
            let member = target_member(env, target).await?;
            refuse_fenced_discord_mutation(env).await?;
            run_guarded_case_step(
                env.app,
                env.actor,
                enrollment.clone(),
                crate::db::guild_data::CaseAction::Kick,
                target,
                member.kick_with_reason(&env.ctx.http, "custom command"),
            )
            .await?;
        }
        PlanStep::Ban { delete_days } => {
            let target = target.expect("target-required plan steps are validated before execution");
            super::behaviors::refuse_bot_target(env, target)?;
            refuse_fenced_discord_mutation(env).await?;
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
                    anyhow::bail!("writer lease is not held");
                }
                crate::member_directory::BanContinuation::AlreadyFinished { reason } => {
                    crate::cases::settle_present_application_ban(
                        env.app,
                        enrollment.clone(),
                        target.get(),
                        reason.as_deref(),
                    )
                    .await;
                }
                crate::member_directory::BanContinuation::RecordOnly { reason } => {
                    crate::cases::settle_present_application_ban(
                        env.app,
                        enrollment.clone(),
                        target.get(),
                        reason.as_deref(),
                    )
                    .await;
                    if env.app.activation.may_record() {
                        db::record_enrolled_ban_if_absent(
                            &env.app.db,
                            enrollment.clone(),
                            db::EnrolledBanInput {
                                user_id: target.get() as i64,
                                user_name: None,
                                user_display_name: None,
                                moderator_id: Some(env.actor.get() as i64),
                                moderator_name: None,
                                reason: "custom command",
                                occurred_at: None,
                            },
                            db::BanRecord::Retry,
                            None,
                        )
                        .await?;
                    }
                }
                crate::member_directory::BanContinuation::BanThenRecord => {
                    // The ban lookup may wait on Discord; check rank after it
                    // and before any attempt is recorded.
                    recheck_rank(env, target).await?;
                    if !env.app.activation.may_record() {
                        anyhow::bail!("writer lease is not held");
                    }
                    let pending_ban = crate::member_directory::begin_ban_attempt(
                        env.app,
                        env.guild_id.get(),
                        target.get(),
                    )
                    .await;
                    if !env.app.activation.may_record() {
                        anyhow::bail!("writer lease is not held");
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
                                    reason: Some("custom command".into()),
                                    evidence: crate::db::guild_data::CaseEvidence::Unavailable,
                                    operation_id,
                                },
                            )
                            .await
                        }
                        Err(_) => None,
                    };
                    let discord_reason =
                        crate::cases::ban_dispatch_reason("custom command", attempted.as_ref());
                    let operation_id = pending_ban.operation_id().to_owned();
                    let suppression = env.app.suppress_next_gateway_case(
                        crate::state::GatewayCaseAction::Ban,
                        env.guild_id.get(),
                        target.get(),
                        Some(&operation_id),
                    );
                    let result = match crate::discord::race_discord_call(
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
                    .await
                    {
                        crate::discord::DiscordCall::Cancelled => {
                            pending_ban
                                .finish(env.app, crate::db::guild_data::CaseOutcome::Uncertain)
                                .await;
                            anyhow::bail!("ban outcome is uncertain; verify it in Discord");
                        }
                        crate::discord::DiscordCall::Finished(result) => result,
                    };
                    let outcome =
                        crate::cases::classify_discord(result.as_ref().err().map(Box::as_ref));
                    if matches!(outcome, crate::db::guild_data::CaseOutcome::Failed) {
                        env.app.release_gateway_case_suppression(suppression);
                    }
                    if !env.app.activation.may_record() {
                        anyhow::bail!("writer lease is not held");
                    }
                    if let Some(attempt) = attempted {
                        attempt.finish(env.app, outcome.clone()).await;
                    }
                    pending_ban.finish(env.app, outcome).await;
                    if !env.app.activation.may_record() {
                        anyhow::bail!("writer lease is not held");
                    }
                    result?;
                    db::record_enrolled_ban_if_absent(
                        &env.app.db,
                        enrollment.clone(),
                        db::EnrolledBanInput {
                            user_id: target.get() as i64,
                            user_name: None,
                            user_display_name: None,
                            moderator_id: Some(env.actor.get() as i64),
                            moderator_name: None,
                            reason: "custom command",
                            occurred_at: None,
                        },
                        db::BanRecord::Fresh,
                        Some(&operation_id),
                    )
                    .await?;
                }
            }
        }
        PlanStep::DeleteCommandMessage => {
            if let Some(id) = env.source_message {
                require_plan_writer(&env.app.activation).await?;
                let _ = crate::discord::race_discord_call(
                    &env.app.activation,
                    env.channel_id.delete_message(&env.ctx.http, id),
                )
                .await;
            }
        }
        PlanStep::React { emoji } => {
            if let Some(id) = env.source_message {
                require_plan_writer(&env.app.activation).await?;
                let _ = crate::discord::race_discord_call(
                    &env.app.activation,
                    env.ctx.http.create_reaction(
                        env.channel_id,
                        id,
                        &serenity::model::channel::ReactionType::Unicode(emoji.clone()),
                    ),
                )
                .await;
            }
        }
        PlanStep::Wait { secs } => {
            tokio::time::sleep(std::time::Duration::from_secs(*secs)).await;
        }
    }
    Ok(())
}

async fn record_step_outcome(
    app: &crate::state::BotState,
    actor: UserId,
    enrollment: Option<db::GuildEnrollment>,
    action: crate::db::guild_data::CaseAction,
    target: UserId,
    result: &serenity::Result<()>,
) {
    let outcome = crate::cases::classify_discord(result.as_ref().err());
    if matches!(
        action,
        crate::db::guild_data::CaseAction::Ban | crate::db::guild_data::CaseAction::Kick
    ) {
        crate::cases::record_application(
            app,
            enrollment,
            crate::cases::CaseEntry {
                action,
                outcome,
                subject: target.get(),
                actor: Some(actor.get()),
                reason: Some("custom command".into()),
                evidence: crate::db::guild_data::CaseEvidence::Unavailable,
            },
        )
        .await;
        return;
    }
    crate::cases::record(
        app,
        enrollment,
        crate::cases::CaseEntry {
            action,
            outcome,
            subject: target.get(),
            actor: Some(actor.get()),
            reason: Some("custom command".into()),
            evidence: crate::db::guild_data::CaseEvidence::Unavailable,
        },
        crate::cases::application_source(),
    )
    .await;
}

#[cfg(test)]
mod plan_effect_pause {
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::sync::Notify;

    static ARMED: AtomicBool = AtomicBool::new(false);

    fn parked() -> &'static Notify {
        static PARKED: OnceLock<Notify> = OnceLock::new();
        PARKED.get_or_init(Notify::new)
    }

    fn release() -> &'static Notify {
        static RELEASE: OnceLock<Notify> = OnceLock::new();
        RELEASE.get_or_init(Notify::new)
    }

    pub(super) fn arm() {
        ARMED.store(true, Ordering::SeqCst);
    }

    pub(super) async fn wait_parked() {
        parked().notified().await;
    }

    pub(super) fn resume() {
        ARMED.store(false, Ordering::SeqCst);
        release().notify_one();
    }

    pub(super) async fn checkpoint() {
        if ARMED.load(Ordering::SeqCst) {
            parked().notify_one();
            release().notified().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn selected_plan_results_keep_actor_outcome_and_original_membership() {
        use crate::db::guild_data::{CaseAction, CaseOutcome, CaseSource};
        let path =
            std::env::temp_dir().join(format!("plan_cases_{:032x}.db", rand::random::<u128>()));
        let app = crate::state::BotState::new(Default::default(), db::Db::open(&path, 2).unwrap())
            .unwrap();
        let old = db::enroll_guild(&app.db, 10, 100).await.unwrap().unwrap();
        app.tenant.activate(old.clone()).await.unwrap();
        for action in [CaseAction::Timeout, CaseAction::Kick, CaseAction::Ban] {
            for success in [true, false] {
                let result = if success {
                    Ok(())
                } else {
                    Err(serenity::Error::Other("interrupted response"))
                };
                record_step_outcome(
                    &app,
                    UserId::new(42),
                    Some(old.clone()),
                    action.clone(),
                    UserId::new(99),
                    &result,
                )
                .await;
            }
        }
        let (store, scope) = app.tenant.live(old.clone()).await.unwrap();
        let ids = store
            .case_ids(scope.clone(), None, 10, crate::tenant::case_limits())
            .await
            .unwrap();
        assert_eq!(ids.len(), 6);
        let mut succeeded = 0;
        let mut uncertain = 0;
        for id in ids {
            let data = store
                .case(scope.clone(), id, crate::tenant::case_limits())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(data.actor_id, Some(42));
            assert_eq!(data.subject_id, 99);
            assert_eq!(data.reason.as_deref(), Some("custom command"));
            assert!(matches!(data.source, CaseSource::Application { .. }));
            match data.outcome {
                CaseOutcome::Succeeded => succeeded += 1,
                CaseOutcome::Uncertain => uncertain += 1,
                other => panic!("unexpected {other:?}"),
            }
        }
        assert_eq!((succeeded, uncertain), (3, 3));
        db::retire_guild_enrollment(&app.db, 10, 100).await.unwrap();
        app.tenant.drive_erasure().await.unwrap();
        let current = db::enroll_guild(&app.db, 10, 101).await.unwrap().unwrap();
        app.tenant.activate(current.clone()).await.unwrap();
        record_step_outcome(
            &app,
            UserId::new(42),
            Some(old),
            CaseAction::Ban,
            UserId::new(99),
            &Ok(()),
        )
        .await;
        let (store, scope) = app.tenant.live(current).await.unwrap();
        assert_eq!(
            store
                .case_count(scope, crate::tenant::case_limits())
                .await
                .unwrap(),
            0
        );
        drop(store);
        drop(app);
        crate::tenant::remove_sidecars(&path);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    #[tokio::test]
    async fn routine_plans_leave_no_sql_summary_but_moderation_plans_keep_theirs() {
        let path = std::env::temp_dir().join(format!(
            "jmodguard_plan_audit_{:032x}.db",
            rand::random::<u128>()
        ));
        let db = db::Db::open(&path, 2).unwrap();
        let baseline = db::get_config_version(&db).await.unwrap();
        for steps in [
            vec![PlanStep::Reply {
                template: "hello".into(),
            }],
            vec![PlanStep::Log {
                event: "system".into(),
                template: "hello".into(),
            }],
        ] {
            record_moderation_plan(
                &db,
                db::enroll_guild(&db, 10, 100).await.unwrap(),
                20,
                "routine",
                &steps,
            )
            .await
            .unwrap();
        }
        assert!(
            db::query_events(&db, 10, None, None, 10)
                .await
                .unwrap()
                .is_empty()
        );
        for step in [
            PlanStep::Timeout { minutes: 5 },
            PlanStep::Kick,
            PlanStep::Ban { delete_days: 0 },
        ] {
            record_moderation_plan(
                &db,
                db::enroll_guild(&db, 10, 100).await.unwrap(),
                20,
                "moderate",
                &[step],
            )
            .await
            .unwrap();
        }
        let rows = db::query_events(&db, 10, Some("plan_executed"), None, 10)
            .await
            .unwrap();
        assert_eq!(rows.len(), 3);
        for row in rows {
            assert_eq!(row.actor_id, Some(20));
            let data: serde_json::Value =
                serde_json::from_str(row.data.as_deref().unwrap()).unwrap();
            assert_eq!(
                data,
                serde_json::json!({"command":"moderate", "steps":1, "moderation":true})
            );
        }
        assert_eq!(db::guild_stats(&db, 10).await.unwrap().events, 3);
        assert!(
            db::query_events(&db, 11, None, None, 10)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(db::get_config_version(&db).await.unwrap(), baseline);
        drop(db);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    #[test]
    fn only_moderation_steps_require_a_target() {
        assert!(!plan_requires_target(&[
            PlanStep::Reply {
                template: "hello".into(),
            },
            PlanStep::AddRole { role_id: 1 },
        ]));
        assert!(plan_requires_target(&[PlanStep::Timeout { minutes: 5 }]));
        assert!(plan_requires_target(&[PlanStep::Kick]));
        assert!(plan_requires_target(&[PlanStep::Ban { delete_days: 0 }]));
    }

    #[tokio::test]
    async fn cutoff_stops_timeout_discord_and_case_write() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let path =
            std::env::temp_dir().join(format!("plan_cutoff_{:032x}.db", rand::random::<u128>()));
        let app = crate::state::BotState::new(Default::default(), db::Db::open(&path, 2).unwrap())
            .unwrap();
        app.activation.mark_lock_held(true);
        assert!(
            db::claim_active_bot(
                &app.db,
                app.activation.instance(),
                jmodguard::control::now_ms(),
                std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            )
            .await
            .unwrap()
        );
        let enrollment = db::enroll_guild(&app.db, 10, 100).await.unwrap().unwrap();
        app.tenant.activate(enrollment.clone()).await.unwrap();
        let calls = std::sync::Arc::new(AtomicUsize::new(0));
        let calls_task = std::sync::Arc::clone(&calls);
        super::plan_effect_pause::arm();
        let worker = std::sync::Arc::clone(&app);
        let enrolled = enrollment.clone();
        let task = tokio::spawn(async move {
            run_guarded_case_step(
                &worker,
                UserId::new(42),
                Some(enrolled),
                crate::db::guild_data::CaseAction::Timeout,
                UserId::new(99),
                async move {
                    calls_task.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                },
            )
            .await
        });
        super::plan_effect_pause::wait_parked().await;
        app.activation.cut_off();
        db::release_active_bot(&app.db, app.activation.instance())
            .await
            .unwrap();
        super::plan_effect_pause::resume();
        let error = task.await.unwrap().unwrap_err();
        assert!(
            error.to_string().contains("writer lease is not held"),
            "{error:#}"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        let (store, scope) = app.tenant.live(enrollment).await.unwrap();
        assert_eq!(
            store
                .case_count(scope, crate::tenant::case_limits())
                .await
                .unwrap(),
            0
        );
        drop(store);
        drop(app);
        crate::tenant::remove_sidecars(&path);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    #[test]
    fn only_target_capable_steps_consume_the_first_argument() {
        assert!(!plan_accepts_target(&[PlanStep::Reply {
            template: "hello".into(),
        }]));
        assert!(plan_accepts_target(&[PlanStep::AddRole { role_id: 1 }]));
        assert!(plan_accepts_target(&[PlanStep::Timeout { minutes: 5 }]));
    }

    #[test]
    fn plan_target_name_uses_guild_member_cache_when_global_user_cache_disabled() {
        use serenity::all::{Cache, Guild, GuildCreateEvent, GuildId, Member, User};
        use serenity::cache::Settings as CacheSettings;

        let mut settings = CacheSettings::default();
        settings.cache_guilds = true;
        settings.cache_users = false;
        let cache = Cache::new_with_settings(settings);

        let guild_id = GuildId::new(10);
        let target_id = UserId::new(42);
        let mut user = User::default();
        user.id = target_id;
        user.name = "plan_target".into();
        let mut member = Member::default();
        member.guild_id = guild_id;
        member.user = user;
        let mut guild = Guild::default();
        guild.id = guild_id;
        guild.members.insert(target_id, member);
        let mut event: GuildCreateEvent =
            serde_json::from_value(serde_json::to_value(guild).unwrap()).unwrap();
        cache.update(&mut event);

        assert!(
            cache.user(target_id).is_none(),
            "global user cache must stay disabled"
        );
        assert_eq!(plan_target_name(&cache, guild_id, target_id), "plan_target");
        assert_eq!(plan_target_name(&cache, guild_id, UserId::new(99)), "99");
    }
}
