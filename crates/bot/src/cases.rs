//! Selected moderation case recording with truthful Discord outcomes.
use crate::db;
use crate::db::guild_data::{
    CaseAction, CaseData, CaseEvidence, CaseId, CaseOutcome, CaseSource, TextEvidence,
};
use crate::state::BotState;

pub fn classify_discord(error: Option<&serenity::Error>) -> CaseOutcome {
    match error {
        None => CaseOutcome::Succeeded,
        Some(serenity::Error::Http(serenity::http::HttpError::UnsuccessfulRequest(response))) => {
            let status = response.status_code.as_u16();
            if (400..500).contains(&status) && status != 408 {
                CaseOutcome::Failed
            } else {
                CaseOutcome::Uncertain
            }
        }
        Some(_) => CaseOutcome::Uncertain,
    }
}

/// Selected Discord cases exist only after Discord was invoked.
pub fn discord_attempt_outcome(
    called: bool,
    error: Option<&serenity::Error>,
) -> Option<CaseOutcome> {
    called.then(|| classify_discord(error))
}

pub fn classify_db_commit<T>(result: &Result<T, anyhow::Error>) -> CaseOutcome {
    match result {
        Ok(_) => CaseOutcome::Succeeded,
        Err(error) if db::is_database_commit_indeterminate(error) => CaseOutcome::Uncertain,
        Err(_) => CaseOutcome::Failed,
    }
}

pub fn application_source() -> CaseSource {
    CaseSource::Application {
        operation_id: CaseId::new(),
    }
}

fn auditable_action(action: &CaseAction) -> bool {
    matches!(
        action,
        CaseAction::Ban | CaseAction::Unban | CaseAction::Kick
    )
}

fn pending_outcome(outcome: &CaseOutcome) -> bool {
    matches!(outcome, CaseOutcome::Succeeded | CaseOutcome::Uncertain)
}

fn registers_in_process_audit_pending(
    action: &CaseAction,
    outcome: &CaseOutcome,
    expects_discord_audit: bool,
) -> bool {
    auditable_action(action) && pending_outcome(outcome) && expects_discord_audit
}

/// Whether a queued WebUI unban dispatch can still receive a bot-executor audit entry.
pub(crate) fn queued_unban_expects_discord_audit(
    dispatch_state: &str,
    dispatch_code: &str,
) -> bool {
    match dispatch_state {
        "uncertain" => true,
        "succeeded" => dispatch_code != "already_unbanned",
        _ => false,
    }
}

fn durable_audit_link_conflict(error: &anyhow::Error) -> bool {
    error.downcast_ref::<db::guild_data::CaseError>().is_some()
}

async fn link_discord_audit(app: &BotState, ready: crate::state::PendingAuditReady) {
    if ready.entry_id <= 0 || !app.activation.may_record() {
        return;
    }
    let link = ready.link.clone();
    let origin = ready.origin;
    let entry_id = ready.entry_id;
    match app
        .tenant
        .link_selected_source(
            link.enrollment.clone(),
            link.case_id.clone(),
            CaseSource::Application {
                operation_id: link.operation_id.clone(),
            },
            CaseSource::DiscordAudit { entry_id },
        )
        .await
    {
        Ok(Some(_)) => {
            app.finalize_pending_audit_link(origin);
            app.clear_deferred_audit_link(&link.case_id, entry_id);
        }
        Ok(None) => {
            tracing::warn!(
                guild_id = link.guild,
                entry_id,
                case_id = link.case_id.as_str(),
                "selected discord audit link deferred; pending identity quarantined"
            );
            app.defer_pending_audit_link(ready);
        }
        Err(error) => {
            tracing::warn!(
                guild_id = link.guild,
                entry_id,
                case_id = link.case_id.as_str(),
                "selected discord audit not linked: {error:#}"
            );
            if durable_audit_link_conflict(&error) {
                app.finalize_pending_audit_link(origin);
                app.clear_deferred_audit_link(&link.case_id, entry_id);
            } else {
                tracing::warn!(
                    guild_id = link.guild,
                    entry_id,
                    case_id = link.case_id.as_str(),
                    "selected discord audit link deferred after transient failure"
                );
                app.defer_pending_audit_link(ready);
            }
        }
    }
}

/// Re-attempt durable links after a skippable live-scope deferral.
pub async fn retry_deferred_discord_audit_links(app: &BotState, guild: Option<u64>) {
    for ready in app.deferred_audit_links_for_guild(guild) {
        link_discord_audit(app, ready).await;
    }
}

struct OwnedApplicationRef<'a> {
    action: CaseAction,
    outcome: &'a CaseOutcome,
    subject: u64,
    case_id: CaseId,
    operation_id: CaseId,
    expects_discord_audit: bool,
}

async fn remember_owned_application(
    app: &BotState,
    enrollment: Option<db::GuildEnrollment>,
    owned: OwnedApplicationRef<'_>,
) {
    let OwnedApplicationRef {
        action,
        outcome,
        subject,
        case_id,
        operation_id,
        expects_discord_audit,
    } = owned;
    if !registers_in_process_audit_pending(&action, outcome, expects_discord_audit) || subject == 0
    {
        return;
    }
    let Some(enrollment) = enrollment else {
        return;
    };
    let guild = enrollment.guild_id as u64;
    let link = crate::state::PendingAuditLink {
        action,
        guild,
        subject,
        case_id,
        operation_id,
        enrollment,
    };
    if let Some(ready) = app.remember_application_audit(link) {
        link_discord_audit(app, ready).await;
    }
    retry_deferred_discord_audit_links(app, Some(guild)).await;
}

pub(crate) async fn remember_recorded_application(
    app: &BotState,
    enrollment: db::GuildEnrollment,
    data: &CaseData,
    case_id: CaseId,
    expects_discord_audit: bool,
) {
    let CaseSource::Application { operation_id } = &data.source else {
        return;
    };
    let Ok(subject) = u64::try_from(data.subject_id) else {
        return;
    };
    remember_owned_application(
        app,
        Some(enrollment),
        OwnedApplicationRef {
            action: data.action.clone(),
            outcome: &data.outcome,
            subject,
            case_id,
            operation_id: operation_id.clone(),
            expects_discord_audit,
        },
    )
    .await;
}

/// Case facts recorded by [`record`] and [`record_application`].
pub struct CaseEntry {
    pub action: CaseAction,
    pub outcome: CaseOutcome,
    pub subject: u64,
    pub actor: Option<u64>,
    pub reason: Option<String>,
    pub evidence: CaseEvidence,
}

/// Bot-owned Ban/Unban/Kick recording that later Discord audit events can bind.
pub async fn record_application(
    app: &BotState,
    enrollment: Option<db::GuildEnrollment>,
    entry: CaseEntry,
) -> Option<db::guild_data::CaseId> {
    let operation_id = CaseId::new();
    let pending_enrollment = enrollment.clone();
    let action = entry.action.clone();
    let outcome = entry.outcome.clone();
    let subject = entry.subject;
    let case_id = record(
        app,
        enrollment,
        entry,
        CaseSource::Application {
            operation_id: operation_id.clone(),
        },
    )
    .await?;
    remember_owned_application(
        app,
        pending_enrollment,
        OwnedApplicationRef {
            action,
            outcome: &outcome,
            subject,
            case_id: case_id.clone(),
            operation_id,
            expects_discord_audit: true,
        },
    )
    .await;
    Some(case_id)
}

#[derive(Clone)]
enum AttemptRecord {
    Unconfirmed,
    Confirmed(db::guild_data::CaseId),
}

/// One dispatch, shared with the ban marker. The payload is fixed here so a
/// late insert and the post-ban record compare as the same source key.
pub(crate) struct ApplicationAttempt {
    record: AttemptRecord,
    data: CaseData,
    enrollment: db::GuildEnrollment,
}

pub(crate) fn ban_dispatch_reason(reason: &str, attempt: Option<&ApplicationAttempt>) -> String {
    jmodguard::ban_reason::discord_reason(
        reason,
        attempt.and_then(|a| a.data.ban_attempt_tag.as_ref()),
    )
}

impl ApplicationAttempt {
    /// Record the original payload if the pre-ban insert was not confirmed, then settle it.
    pub(crate) async fn finish(self, app: &BotState, outcome: CaseOutcome) -> Option<CaseId> {
        if !app.activation.may_record() {
            return None;
        }
        let id = match self.record {
            AttemptRecord::Confirmed(id) => id,
            AttemptRecord::Unconfirmed => {
                record_data(&app.tenant, self.enrollment.clone(), self.data.clone()).await?
            }
        };
        if settle_application_attempt(
            app,
            Some(self.enrollment.clone()),
            id.clone(),
            outcome.clone(),
        )
        .await
        .is_some()
        {
            return Some(id);
        }
        let id = record_data(&app.tenant, self.enrollment.clone(), self.data).await?;
        settle_application_attempt(app, Some(self.enrollment), id.clone(), outcome).await;
        Some(id)
    }
}

pub(crate) struct AttemptCaseEntry {
    pub(crate) action: CaseAction,
    pub(crate) subject: u64,
    pub(crate) actor: Option<u64>,
    pub(crate) reason: Option<String>,
    pub(crate) evidence: CaseEvidence,
    pub(crate) operation_id: CaseId,
}

/// Persist the original application facts before Discord is called.
/// An attempted case is not an audit binding; settlement does that.
/// The insert is bounded by the ban-marker deadline and does not hold the ban.
pub(crate) async fn begin_application_attempt(
    app: &BotState,
    enrollment: Option<db::GuildEnrollment>,
    entry: AttemptCaseEntry,
) -> Option<ApplicationAttempt> {
    let AttemptCaseEntry {
        action,
        subject,
        actor,
        reason,
        evidence,
        operation_id,
    } = entry;
    let enrollment = enrollment?;
    let occurred_at_ms = chrono::Utc::now().timestamp_millis();
    if occurred_at_ms <= 0 {
        return None;
    }
    let data = CaseData {
        redacted: Default::default(),
        ban_attempt_tag: (action == CaseAction::Ban)
            .then(jmodguard::ban_reason::BanAttemptTag::new),
        source: CaseSource::Application { operation_id },
        action,
        outcome: CaseOutcome::Attempted,
        subject_id: subject as i64,
        actor_id: actor
            .and_then(|id| i64::try_from(id).ok())
            .filter(|id| *id > 0),
        occurred_at_ms,
        reason: reason.map(|reason| jmodguard::ban_reason::without_tag(&reason).to_owned()),
        evidence,
    };
    let recorded = tokio::time::timeout(
        crate::member_directory::BAN_MARKER_SAVE_DEADLINE,
        record_data(&app.tenant, enrollment.clone(), data.clone()),
    )
    .await;
    let case_id = match recorded {
        Ok(id) => id,
        Err(_elapsed) => {
            tracing::warn!("attempted case was not confirmed before the ban deadline");
            None
        }
    };
    Some(ApplicationAttempt {
        record: case_id.map_or(AttemptRecord::Unconfirmed, AttemptRecord::Confirmed),
        data,
        enrollment,
    })
}

/// Move one attempted case to its final outcome. An already-final case is left as it is.
pub(crate) async fn settle_application_attempt(
    app: &BotState,
    enrollment: Option<db::GuildEnrollment>,
    case_id: db::guild_data::CaseId,
    outcome: CaseOutcome,
) -> Option<CaseData> {
    let enrollment = enrollment?;
    if !app.activation.may_record() {
        return None;
    }
    match app
        .tenant
        .settle_selected_case(enrollment.clone(), case_id.clone(), outcome)
        .await
    {
        Ok(Some(data)) => {
            remember_recorded_application(app, enrollment, &data, case_id, true).await;
            Some(data)
        }
        Ok(None) => None,
        Err(error) => {
            tracing::warn!(
                guild_id = enrollment.guild_id,
                case_id = case_id.as_str(),
                "application case not settled: {error:#}"
            );
            None
        }
    }
}

/// Settle the one attempted application ban that matches the ban Discord shows.
/// No tag match leaves every attempt attempted.
pub(crate) async fn settle_present_application_ban(
    app: &BotState,
    enrollment: Option<db::GuildEnrollment>,
    subject: u64,
    discord_reason: Option<&str>,
) {
    let Some(enrollment) = enrollment else {
        tracing::warn!(subject, "present ban has no enrollment; mirror only");
        return;
    };
    let Some(discord_reason) = discord_reason.filter(|reason| !reason.is_empty()) else {
        tracing::warn!(
            guild_id = enrollment.guild_id,
            subject,
            "present ban tag does not match an attempted application case"
        );
        return;
    };
    if !app.activation.may_record() {
        return;
    }
    match app
        .tenant
        .settle_pending_application_ban(enrollment.clone(), subject, discord_reason)
        .await
    {
        Ok(settled) if settled.is_empty() => {
            tracing::warn!(
                guild_id = enrollment.guild_id,
                subject,
                "present ban tag does not match an attempted application case"
            );
        }
        Ok(settled) => {
            for (case_id, data) in settled {
                remember_recorded_application(app, enrollment.clone(), &data, case_id, true).await;
            }
        }
        Err(error) => {
            tracing::warn!(
                guild_id = enrollment.guild_id,
                subject,
                "present ban case not settled: {error:#}"
            );
        }
    }
}

/// Bind a Discord audit entry only when this process executed the action.
pub async fn await_discord_audit(
    app: &BotState,
    bot_user: u64,
    executor: u64,
    action: CaseAction,
    guild: u64,
    subject: u64,
    entry_id: i64,
) {
    if executor != bot_user || !auditable_action(&action) || subject == 0 || entry_id <= 0 {
        return;
    }
    if let Some(ready) = app.remember_discord_audit(action, guild, subject, entry_id) {
        link_discord_audit(app, ready).await;
    }
    retry_deferred_discord_audit_links(app, Some(guild)).await;
}

pub fn text_excerpt(channel_id: u64, message_id: u64, author_id: u64, text: &str) -> CaseEvidence {
    let text = text.trim();
    if channel_id == 0 || message_id == 0 || author_id == 0 || text.is_empty() {
        return CaseEvidence::Unavailable;
    }
    CaseEvidence::Text(vec![TextEvidence {
        channel_id: channel_id as i64,
        message_id: message_id as i64,
        author_id: author_id as i64,
        occurred_at_ms: chrono::Utc::now().timestamp_millis().max(1),
        text: jmodguard::scalars::clip(text, 4000).0.to_owned(),
    }])
}

pub async fn record(
    app: &BotState,
    enrollment: Option<db::GuildEnrollment>,
    entry: CaseEntry,
    source: CaseSource,
) -> Option<db::guild_data::CaseId> {
    let CaseEntry {
        action,
        outcome,
        subject,
        actor,
        reason,
        evidence,
    } = entry;
    let enrollment = enrollment?;
    let occurred_at_ms = chrono::Utc::now().timestamp_millis();
    if occurred_at_ms <= 0 {
        return None;
    }
    let data = CaseData {
        redacted: Default::default(),
        ban_attempt_tag: None,
        source,
        action,
        outcome,
        subject_id: subject as i64,
        actor_id: actor
            .and_then(|id| i64::try_from(id).ok())
            .filter(|id| *id > 0),
        occurred_at_ms,
        reason,
        evidence,
    };
    record_data(&app.tenant, enrollment, data).await
}

pub(crate) async fn record_data(
    tenant: &crate::tenant::TenantRuntime,
    enrollment: db::GuildEnrollment,
    data: CaseData,
) -> Option<db::guild_data::CaseId> {
    record_data_with_visibility(tenant, enrollment, data, false).await
}

pub(crate) async fn record_onboarding_kick(
    app: &BotState,
    enrollment: Option<db::GuildEnrollment>,
    outcome: CaseOutcome,
    subject: u64,
    reason: String,
) -> Option<CaseId> {
    let enrollment = enrollment?;
    let data = CaseData {
        redacted: Default::default(),
        ban_attempt_tag: None,
        source: application_source(),
        action: CaseAction::Kick,
        outcome,
        subject_id: subject as i64,
        actor_id: None,
        occurred_at_ms: chrono::Utc::now().timestamp_millis(),
        reason: Some(reason),
        evidence: CaseEvidence::Unavailable,
    };
    let case_id =
        record_data_with_visibility(&app.tenant, enrollment.clone(), data.clone(), true).await?;
    remember_recorded_application(app, enrollment, &data, case_id.clone(), true).await;
    Some(case_id)
}

async fn record_data_with_visibility(
    tenant: &crate::tenant::TenantRuntime,
    enrollment: db::GuildEnrollment,
    data: CaseData,
    hide_from_member_history: bool,
) -> Option<CaseId> {
    let guild_id = enrollment.guild_id;
    match tenant
        .record_selected_case_with_visibility(enrollment, data, hide_from_member_history)
        .await
    {
        Ok(Some(result)) => match result {
            db::guild_data::RecordCase::Created(id) | db::guild_data::RecordCase::Existing(id) => {
                Some(id)
            }
            db::guild_data::RecordCase::Removed(_) => None,
        },
        Ok(None) => None,
        Err(error) => {
            tracing::warn!(guild_id, "selected case not recorded: {error:#}");
            None
        }
    }
}

/// Capture at selected-operation admission, before its asynchronous effects.
pub async fn capture(app: &BotState, guild: u64) -> Option<db::GuildEnrollment> {
    let guild = i64::try_from(guild).ok()?;
    db::guild_enrollment(&app.db, guild).await.ok().flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn delayed_record_keeps_original_membership() {
        let path =
            std::env::temp_dir().join(format!("delayed_record_{:032x}.db", rand::random::<u128>()));
        let database = db::Db::open(&path, 2).unwrap();
        let app = BotState::new(Default::default(), database).unwrap();
        let old = db::enroll_guild(&app.db, 10, 100).await.unwrap().unwrap();
        app.tenant.activate(old.clone()).await.unwrap();
        // A behavior starts its Discord operation here; reply arrives after departure/rejoin.
        db::retire_guild_enrollment(&app.db, 10, 100).await.unwrap();
        app.tenant.schedule_erasure(old.clone()).await.unwrap();
        app.tenant.drive_erasure().await.unwrap();
        let new = db::enroll_guild(&app.db, 10, 101).await.unwrap().unwrap();
        app.tenant.activate(new.clone()).await.unwrap();
        assert!(
            record(
                &app,
                Some(old),
                CaseEntry {
                    action: CaseAction::Ban,
                    outcome: CaseOutcome::Succeeded,
                    subject: 99,
                    actor: Some(42),
                    reason: Some("old membership private reason".into()),
                    evidence: CaseEvidence::Unavailable,
                },
                application_source(),
            )
            .await
            .is_none()
        );
        let (s, scope) = app.tenant.live(new).await.unwrap();
        assert_eq!(
            s.case_count(scope.clone(), crate::tenant::case_limits())
                .await
                .unwrap(),
            0
        );
        assert!(
            record(
                &app,
                Some(scope.enrollment().clone()),
                CaseEntry {
                    action: CaseAction::Ban,
                    outcome: CaseOutcome::Succeeded,
                    subject: 99,
                    actor: None,
                    reason: None,
                    evidence: CaseEvidence::Unavailable,
                },
                application_source(),
            )
            .await
            .is_some()
        );
        assert_eq!(
            s.case_count(scope, crate::tenant::case_limits())
                .await
                .unwrap(),
            1
        );
        crate::tenant::remove_sidecars(&path);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    fn cleanup(path: &std::path::Path) {
        crate::tenant::remove_sidecars(path);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    fn refuse() -> std::sync::Arc<std::sync::atomic::AtomicBool> {
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false))
    }

    async fn claim(app: &BotState, now_ms: i64) {
        assert!(
            db::claim_active_bot(&app.db, app.activation.instance(), now_ms, refuse())
                .await
                .unwrap()
        );
        app.activation.mark_lock_held(true);
    }

    async fn open_pair() -> (
        std::path::PathBuf,
        std::sync::Arc<BotState>,
        std::sync::Arc<BotState>,
        db::GuildEnrollment,
    ) {
        let path =
            std::env::temp_dir().join(format!("ban_attempt_{:032x}.db", rand::random::<u128>()));
        let first = BotState::new(Default::default(), db::Db::open(&path, 2).unwrap()).unwrap();
        claim(&first, jmodguard::control::now_ms()).await;
        let enrollment = db::enroll_guild(&first.db, 10, 100).await.unwrap().unwrap();
        first.tenant.activate(enrollment.clone()).await.unwrap();
        let second = BotState::new(Default::default(), db::Db::open(&path, 2).unwrap()).unwrap();
        (path, first, second, enrollment)
    }

    async fn stored_cases(app: &BotState, enrollment: db::GuildEnrollment) -> Vec<CaseData> {
        let (store, scope) = app.tenant.live(enrollment).await.unwrap();
        let ids = store
            .case_ids(scope.clone(), None, 20, crate::tenant::case_limits())
            .await
            .unwrap();
        let mut cases = Vec::new();
        for id in ids {
            cases.push(
                store
                    .case(scope.clone(), id, crate::tenant::case_limits())
                    .await
                    .unwrap()
                    .unwrap(),
            );
        }
        cases
    }

    async fn active_bans(app: &BotState, user: i64) -> i64 {
        use db::SqlExecutor;
        app.db
            .with_conn(move |conn| {
                let count: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM bans WHERE guild_id=?1 AND user_id=?2 AND active=1",
                    db::params![10_i64, user],
                    |row| {
                        let count: i64 = row.get(0).map_err(|error| anyhow::anyhow!("{error}"))?;
                        Ok(count)
                    },
                )?;
                Ok(count)
            })
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn command_record_only_settles_the_attempted_ban_after_the_lease_moves() {
        let (path, original, successor, enrollment) = open_pair().await;
        let attempt = begin_application_attempt(
            &original,
            Some(enrollment.clone()),
            AttemptCaseEntry {
                action: CaseAction::Ban,
                subject: 99,
                actor: Some(42),
                reason: Some("raid".into()),
                evidence: CaseEvidence::Unavailable,
                operation_id: CaseId::new(),
            },
        )
        .await
        .unwrap();
        let discord_reason = super::ban_dispatch_reason("raid", Some(&attempt));
        let super::AttemptRecord::Confirmed(case_id) = attempt.record else {
            panic!("attempt was not recorded")
        };
        claim(
            &successor,
            jmodguard::control::now_ms()
                .saturating_add(jmodguard::db::ACTIVE_BOT_LEASE_TTL_MS + 1_000),
        )
        .await;
        assert!(
            settle_application_attempt(
                &original,
                Some(enrollment.clone()),
                case_id,
                CaseOutcome::Succeeded,
            )
            .await
            .is_none()
        );
        let pending = stored_cases(&successor, enrollment.clone()).await;
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].outcome, CaseOutcome::Attempted);
        assert_eq!(pending[0].actor_id, Some(42));
        assert_eq!(pending[0].reason.as_deref(), Some("raid"));
        assert!(
            crate::commands::behaviors::continue_present_command_ban(
                &successor,
                Some(enrollment.clone()),
                crate::commands::behaviors::PresentCommandBan {
                    target: 99,
                    known_name: Some("target"),
                    global_name: None,
                    actor: 42,
                    actor_name: "mod",
                    reason: "raid",
                    discord_reason: Some(&discord_reason),
                    captured: None,
                },
            )
            .await
            .unwrap()
            .published
            .is_some()
        );
        let cases = stored_cases(&successor, enrollment).await;
        assert_eq!(cases.len(), 1);
        assert_eq!(cases[0].outcome, CaseOutcome::Succeeded);
        assert_eq!(cases[0].actor_id, Some(42));
        assert_eq!(cases[0].reason.as_deref(), Some("raid"));
        assert!(matches!(cases[0].source, CaseSource::Application { .. }));
        assert_eq!(cases[0].evidence, CaseEvidence::Unavailable);
        assert_eq!(active_bans(&successor, 99).await, 1);
        drop(original);
        drop(successor);
        cleanup(&path);
    }
}
