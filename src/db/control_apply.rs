//! Bot-side application of dashboard writes. The API sends [`ControlOp`]; only
//! the process that holds the writer lease calls these functions.

use super::configuration::{promote_enrolled_rule, upsert_enrolled_rule_with_velocity_edit};
use super::known_spam::SpamListChange;
use super::*;
use crate::bot_actions::{Action, Limits};
use crate::tenant::TenantRuntime;
use crate::types::{CommandDef, RuleDef, SettingsPatchField};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FieldPatch<T> {
    Absent,
    Clear,
    Set(T),
}

impl<T> FieldPatch<T> {
    pub fn from_settings(field: SettingsPatchField<T>) -> Self {
        match field {
            None => Self::Absent,
            Some(None) => Self::Clear,
            Some(Some(value)) => Self::Set(value),
        }
    }

    fn into_settings(self) -> SettingsPatchField<T> {
        match self {
            Self::Absent => None,
            Self::Clear => Some(None),
            Self::Set(value) => Some(Some(value)),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CopyAck {
    pub copied: Vec<String>,
    pub skipped_badwords: usize,
    pub skipped_logchannels: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ControlOp {
    SetSystemLogDestination {
        enrollment: GuildEnrollment,
        #[serde(
            serialize_with = "crate::ids::ser_opt_i64_str",
            deserialize_with = "crate::ids::de_opt_i64"
        )]
        channel_id: Option<i64>,
    },
    GrantSystemAdmin {
        user_id: i64,
    },
    RevokeSystemAdmin {
        user_id: i64,
        grant_id: String,
    },
    GrantServerAdmin {
        user_id: i64,
    },
    ApproveServerAdminRequest {
        user_id: i64,
        request_id: String,
    },
    DenyServerAdminRequest {
        user_id: i64,
        request_id: String,
    },
    SetServerAdminLimit {
        user_id: i64,
        grant_id: String,
        server_limit: u32,
    },
    RevokeServerAdminGuild {
        user_id: i64,
        grant_id: String,
        guild_id: i64,
        request_id: String,
    },
    RevokeServerAdmin {
        user_id: i64,
        grant_id: String,
    },
    RequestServerEnrollment {
        user_id: i64,
        grant_id: String,
        guild_id: i64,
        guild_name: String,
    },
    ApplyForServerEnrollment {
        user_id: i64,
        guild_id: i64,
        guild_name: String,
    },
    ApproveServerEnrollment {
        guild_id: i64,
        request_id: String,
    },
    DenyServerEnrollment {
        guild_id: i64,
        request_id: String,
    },
    FinishServerEnrollment {
        user_id: i64,
        guild_id: i64,
        request_id: String,
    },
    RemoveServerEnrollment {
        user_id: i64,
        guild_id: i64,
        enrollment_id: String,
        request_id: Option<String>,
    },
    PatchSettings {
        scope: ScopeWire,
        prefix: FieldPatch<String>,
        bot_name: FieldPatch<String>,
        reconcile: bool,
    },
    UpsertRule {
        request: ScopeWire,
        target: ScopeWire,
        id: String,
        rule: RuleDef,
        #[serde(default)]
        clear_guild_override: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        replace_velocity_limit: bool,
    },
    SaveOnboardingTrap {
        scope: ScopeWire,
        expected: RuleDef,
        rule: RuleDef,
    },
    DeleteRule {
        request: ScopeWire,
        target: ScopeWire,
        id: String,
    },
    AddKnownBadImage {
        scope: ScopeWire,
        hash: String,
        note: Option<String>,
    },
    RemoveKnownBadImage {
        scope: ScopeWire,
        hash: String,
    },
    AddKnownSpam {
        request: ScopeWire,
        target: ScopeWire,
        kind: String,
        value: String,
        note: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        include_patch: bool,
    },
    DeleteKnownSpam {
        request: ScopeWire,
        target: ScopeWire,
        id: i64,
    },
    AddBadword {
        request: ScopeWire,
        target: ScopeWire,
        pattern: String,
        note: Option<String>,
    },
    AddBadwords {
        request: ScopeWire,
        target: ScopeWire,
        words: String,
        note: Option<String>,
    },
    DeleteBadword {
        request: ScopeWire,
        target: ScopeWire,
        id: i64,
    },
    UpsertCommand {
        request: ScopeWire,
        target: ScopeWire,
        name: String,
        command: CommandDef,
    },
    SetCommandEnabled {
        request: ScopeWire,
        target: ScopeWire,
        name: String,
        enabled: bool,
        actor_id: i64,
    },
    DeleteCommand {
        request: ScopeWire,
        target: ScopeWire,
        name: String,
    },
    UpsertTemplate {
        request: ScopeWire,
        target: ScopeWire,
        event: String,
        template: String,
    },
    DeleteTemplate {
        request: ScopeWire,
        target: ScopeWire,
        event: String,
    },
    PutLogFilter {
        request: ScopeWire,
        target: ScopeWire,
        event: String,
        filter: LogFilter,
    },
    CopyGuildConfig {
        source: ScopeWire,
        destination: ScopeWire,
        sections: Vec<String>,
    },
    EnqueueBotAction {
        enrollment: GuildEnrollment,
        actor: i64,
        request: String,
        action: Action,
        now: i64,
        limits: Limits,
    },
    CancelBotAction {
        enrollment: GuildEnrollment,
        id: String,
    },
    StoreRetryDeadlines {
        json: String,
    },
    SaveAccountName {
        user_id: i64,
        username: String,
        display_name: Option<String>,
    },
    StoreBunnyCostSnapshot {
        service: bunny_costs::BunnyService,
        source_digest: bunny_costs::SourceDigest,
        snapshot: bunny_costs::BunnyCostSnapshot,
    },
    ClaimUpdateLease {
        component: String,
        owner: String,
        now: i64,
        ttl: i64,
    },
    RenewUpdateLease {
        component: String,
        owner: String,
        now: i64,
        ttl: i64,
    },
    ReleaseUpdateLease {
        component: String,
        owner: String,
    },
    RecordUpdateCheck {
        component: String,
        channel: String,
        candidate: Option<ComponentRelease>,
        error: Option<String>,
        now: i64,
    },
    RecordComponentRunning {
        component: String,
        release: Option<ComponentRelease>,
        observation: ComponentObservation,
        now: i64,
    },
    RecordBakedComponentRunning {
        component: String,
        observation: ComponentObservation,
        now: i64,
    },
    /// Probe the signed writer link without reserving or applying a write.
    ServerEnrollmentRemovalSupport,
    /// Read a stored result. This never starts an apply.
    LookupResult,
    RecordComponentFailure {
        component: String,
        failed: ComponentRelease,
        error: String,
    },
    RecordComponentRollback {
        component: String,
        failed: ComponentRelease,
        previous: Option<ComponentRelease>,
        observation: ComponentObservation,
        error: String,
        now: i64,
    },
    RecordBootMismatch {
        record: BootMismatchRecord,
    },
    ClearBootMismatch {
        component: String,
    },
    ObserveLauncher {
        component: String,
        revision: u32,
        /// The launcher's container runtime. Older senders omit it.
        #[serde(default)]
        base_abi: Option<String>,
    },
    ClearSupersededLauncher {
        component: String,
        release: ComponentRelease,
    },
    ClearUncontractedLauncher {
        component: String,
        release: ComponentRelease,
    },
    RecordLauncherRunning {
        component: String,
        release: ComponentRelease,
        hash: String,
        now: i64,
    },
    RecordBakedLauncher {
        component: String,
        hash: String,
        now: i64,
    },
    RecordLauncherFailure {
        component: String,
        digest: String,
        error: String,
    },
    /// `operation` names the paired upgrade that needs this launcher.
    SelectRequiredLauncher {
        release: ComponentRelease,
        operation: Option<String>,
    },
    RecordWebuiDrift {
        error: String,
    },
    /// Older bot writers must reject hourly drift because they cannot clear it
    /// for an activated release that still has a desired selection.
    RecordHourlyWebuiDrift {
        error: String,
    },
    SetWebuiPurgePending {
        error: Option<String>,
    },
    RecordWebuiInstalledVerified {
        release: ComponentRelease,
        observation: ComponentObservation,
        now: i64,
    },
    TrackWebuiAssets {
        sha: String,
        now: i64,
    },
    UntrackWebuiAssets {
        sha: String,
    },
    SetUpdatePolicy {
        component: String,
        channel: String,
        cadence: String,
        unattended_allowed: bool,
    },
    SetUpdateAlertChannel {
        channel_id: Option<u64>,
    },
    RequestDueAutomaticInstall {
        component: String,
        expected_digest: String,
        now: i64,
        unattended_allowed: bool,
    },
    RequestComponentInstall {
        component: String,
        digest: String,
        now: i64,
    },
    RequestLauncherInstall {
        component: String,
        digest: String,
        now: i64,
    },
    SettleInterruptedWebui {
        release: ComponentRelease,
    },
    /// Replace the jModGuard reason shown for one ban row; Discord is unchanged.
    EditBanReason {
        scope: ScopeWire,
        ban_id: i64,
        actor_id: i64,
        reason: String,
    },
    AppendCaseNote {
        scope: ScopeWire,
        case_id: String,
        entry_id: String,
        actor_id: Option<i64>,
        text: String,
    },
    RemoveCase {
        scope: ScopeWire,
        case_id: String,
    },
    SetCaseDeleteRoles {
        scope: ScopeWire,
        revision: String,
        roles: Vec<i64>,
    },
    SetAccessRoles {
        scope: ScopeWire,
        revision: String,
        roles: Vec<crate::db::guild_data::AccessRole>,
    },
    CleanupEvidence {
        scope: ScopeWire,
    },
    /// Record a deletion request in one guild. `actor_id` is the authorized handler.
    CreateDeletionRequest {
        scope: ScopeWire,
        origin: crate::db::guild_data::DeletionOrigin,
        request_id: String,
        subject_id: i64,
        actor_id: i64,
        now: i64,
        /// When the request began, for a row added to an existing operator
        /// request; every row of one request shares it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        recorded_at: Option<i64>,
    },
    /// Verify, confirm, retry or cancel a deletion request in one guild.
    StepDeletionRequest {
        scope: ScopeWire,
        origin: crate::db::guild_data::DeletionOrigin,
        request_id: String,
        step: crate::db::guild_data::DeletionStep,
        actor_id: i64,
        now: i64,
        /// Refuse the step when the request names another account. Checked
        /// under the guild lock that serializes every step of this request.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expect_subject: Option<i64>,
    },
    AcquirePairCheck {
        now: i64,
    },
    RecordPairCheck {
        owner: String,
        channel: String,
        bot: ComponentRelease,
        api: ComponentRelease,
        now: i64,
    },
    ReleasePairCheck {
        owner: String,
    },
    RequestUpgrade {
        bot_digest: String,
        api_digest: String,
        recover: bool,
        now: i64,
    },
    AbortUpgrade {
        id: String,
    },
    /// API paired-upgrade steps. Only the bot launcher link applies these.
    JoinUpgrade {
        id: String,
        role: String,
        instance: String,
    },
    AcknowledgeUpgrade {
        id: String,
        role: String,
        instance: String,
        action: UpgradeAcknowledgement,
    },
    RecordUpgradeError {
        id: String,
        error: String,
    },
    /// Owner-only database backup and restore coordination operations.
    RecordBackupAudit {
        entry: BackupAuditInsert,
    },
    BackupPauseWrites {
        pause_id: String,
    },
    BackupResumeWrites {
        pause_id: String,
    },
    BackupStageBegin {
        session_id: String,
        total_bytes: u64,
    },
    BackupStageChunk {
        session_id: String,
        offset: u64,
        data_b64: String,
    },
    BackupStageAbort {
        session_id: String,
    },
    BackupStageApply {
        session_id: String,
        password_b64: Option<String>,
        actor_user_id: i64,
    },
    BackupStagePoll {
        job_id: String,
    },
    BackupStageReadArtifact {
        artifact_id: String,
        offset: u64,
        max_bytes: usize,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ControlReply {
    Saved {
        body: serde_json::Value,
    },
    Unchanged {
        body: serde_json::Value,
    },
    Waiting,
    Busy,
    StillWaiting,
    Failed {
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CachedGuildActor {
    pub guild_owner_id: i64,
    pub permissions: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlActorNeed {
    Process,
    Owner,
    EnrollmentApprover,
    Identity(i64),
    ManageGuild(i64),
    GuildAdmin(i64),
    /// Discord Ban Members in this guild (owner and administrators qualify).
    BanMembers(i64),
    /// A moderator in this guild: owner, Administrator, Manage Server, Kick,
    /// Ban, Manage Messages or Timeout Members. A Web UI access role at the
    /// moderator level or higher also qualifies; see [`moderator_role_scope`].
    Moderator(i64),
}

const BAN_MEMBERS_BIT: u64 = 1 << 2;
const MANAGE_GUILD_BIT: u64 = 1 << 5;
const ADMINISTRATOR_BIT: u64 = 1 << 3;
/// Kick, Ban, Manage Server, Manage Messages and Timeout (Moderate) Members.
pub const MODERATOR_BITS: u64 = (1 << 1) | (1 << 2) | (1 << 5) | (1 << 13) | (1 << 40);

pub fn control_actor_need(op: &ControlOp) -> ControlActorNeed {
    match op {
        ControlOp::GrantSystemAdmin { .. }
        | ControlOp::RevokeSystemAdmin { .. }
        | ControlOp::RevokeServerAdmin { .. }
        | ControlOp::SetServerAdminLimit { .. }
        | ControlOp::RevokeServerAdminGuild { .. } => ControlActorNeed::Owner,
        ControlOp::GrantServerAdmin { .. }
        | ControlOp::ApproveServerAdminRequest { .. }
        | ControlOp::DenyServerAdminRequest { .. }
        | ControlOp::ApproveServerEnrollment { .. }
        | ControlOp::DenyServerEnrollment { .. }
        | ControlOp::SetSystemLogDestination { .. } => ControlActorNeed::EnrollmentApprover,
        ControlOp::RequestServerEnrollment { user_id, .. }
        | ControlOp::ApplyForServerEnrollment { user_id, .. } => {
            ControlActorNeed::Identity(*user_id)
        }
        ControlOp::FinishServerEnrollment { guild_id, .. }
        | ControlOp::RemoveServerEnrollment { guild_id, .. } => {
            ControlActorNeed::ManageGuild(*guild_id)
        }
        ControlOp::PatchSettings { scope, .. }
        | ControlOp::SaveOnboardingTrap { scope, .. }
        | ControlOp::AddKnownBadImage { scope, .. }
        | ControlOp::RemoveKnownBadImage { scope, .. } => scope_actor_need(scope),
        ControlOp::UpsertRule { target, .. }
        | ControlOp::DeleteRule { target, .. }
        | ControlOp::AddKnownSpam { target, .. }
        | ControlOp::DeleteKnownSpam { target, .. }
        | ControlOp::AddBadword { target, .. }
        | ControlOp::AddBadwords { target, .. }
        | ControlOp::DeleteBadword { target, .. }
        | ControlOp::UpsertCommand { target, .. }
        | ControlOp::SetCommandEnabled { target, .. }
        | ControlOp::DeleteCommand { target, .. }
        | ControlOp::UpsertTemplate { target, .. }
        | ControlOp::DeleteTemplate { target, .. }
        | ControlOp::PutLogFilter { target, .. } => scope_actor_need(target),
        ControlOp::CopyGuildConfig { destination, .. } => scope_actor_need(destination),
        ControlOp::AppendCaseNote { scope, .. } | ControlOp::SetAccessRoles { scope, .. } => {
            ControlActorNeed::ManageGuild(scope.guild_id)
        }
        ControlOp::RemoveCase { scope, .. }
        | ControlOp::SetCaseDeleteRoles { scope, .. }
        | ControlOp::CleanupEvidence { scope } => ControlActorNeed::GuildAdmin(scope.guild_id),
        ControlOp::EditBanReason { scope, .. } => ControlActorNeed::BanMembers(scope.guild_id),
        ControlOp::CreateDeletionRequest { scope, origin, .. }
        | ControlOp::StepDeletionRequest { scope, origin, .. } => match origin {
            crate::db::guild_data::DeletionOrigin::Guild => {
                ControlActorNeed::Moderator(scope.guild_id)
            }
            crate::db::guild_data::DeletionOrigin::Operator => ControlActorNeed::Owner,
        },
        ControlOp::EnqueueBotAction { .. }
        | ControlOp::CancelBotAction { .. }
        | ControlOp::StoreRetryDeadlines { .. }
        | ControlOp::SaveAccountName { .. }
        | ControlOp::StoreBunnyCostSnapshot { .. }
        | ControlOp::ClaimUpdateLease { .. }
        | ControlOp::RenewUpdateLease { .. }
        | ControlOp::ReleaseUpdateLease { .. }
        | ControlOp::RecordUpdateCheck { .. }
        | ControlOp::RecordComponentRunning { .. }
        | ControlOp::RecordBakedComponentRunning { .. }
        | ControlOp::ServerEnrollmentRemovalSupport
        | ControlOp::LookupResult
        | ControlOp::RecordComponentFailure { .. }
        | ControlOp::RecordComponentRollback { .. }
        | ControlOp::RecordBootMismatch { .. }
        | ControlOp::ClearBootMismatch { .. }
        | ControlOp::ObserveLauncher { .. }
        | ControlOp::ClearSupersededLauncher { .. }
        | ControlOp::ClearUncontractedLauncher { .. }
        | ControlOp::RecordLauncherRunning { .. }
        | ControlOp::RecordBakedLauncher { .. }
        | ControlOp::RecordLauncherFailure { .. }
        | ControlOp::SelectRequiredLauncher { .. }
        | ControlOp::RecordWebuiDrift { .. }
        | ControlOp::RecordHourlyWebuiDrift { .. }
        | ControlOp::SetWebuiPurgePending { .. }
        | ControlOp::RecordWebuiInstalledVerified { .. }
        | ControlOp::TrackWebuiAssets { .. }
        | ControlOp::UntrackWebuiAssets { .. }
        | ControlOp::SetUpdatePolicy { .. }
        | ControlOp::SetUpdateAlertChannel { .. }
        | ControlOp::RequestDueAutomaticInstall { .. }
        | ControlOp::RequestComponentInstall { .. }
        | ControlOp::RequestLauncherInstall { .. }
        | ControlOp::SettleInterruptedWebui { .. }
        | ControlOp::AcquirePairCheck { .. }
        | ControlOp::RecordPairCheck { .. }
        | ControlOp::ReleasePairCheck { .. }
        | ControlOp::RequestUpgrade { .. }
        | ControlOp::AbortUpgrade { .. }
        | ControlOp::JoinUpgrade { .. }
        | ControlOp::AcknowledgeUpgrade { .. }
        | ControlOp::RecordUpgradeError { .. } => ControlActorNeed::Process,
        ControlOp::RecordBackupAudit { .. }
        | ControlOp::BackupPauseWrites { .. }
        | ControlOp::BackupResumeWrites { .. }
        | ControlOp::BackupStageBegin { .. }
        | ControlOp::BackupStageChunk { .. }
        | ControlOp::BackupStageAbort { .. }
        | ControlOp::BackupStageApply { .. }
        | ControlOp::BackupStagePoll { .. }
        | ControlOp::BackupStageReadArtifact { .. } => ControlActorNeed::Owner,
    }
}

/// Every scope a request must authorize. Copy keeps source and destination.
/// Other request-plus-target configuration ops keep the request guild and the
/// target, without repeating the same need.
pub fn control_actor_needs(op: &ControlOp) -> Vec<ControlActorNeed> {
    match op {
        ControlOp::FinishServerEnrollment {
            user_id, guild_id, ..
        }
        | ControlOp::RemoveServerEnrollment {
            user_id, guild_id, ..
        } => vec![
            ControlActorNeed::Identity(*user_id),
            ControlActorNeed::ManageGuild(*guild_id),
        ],
        ControlOp::CopyGuildConfig {
            source,
            destination,
            ..
        } => pair_needs(scope_actor_need(source), scope_actor_need(destination)),
        ControlOp::UpsertRule {
            request, target, ..
        }
        | ControlOp::DeleteRule {
            request, target, ..
        }
        | ControlOp::AddKnownSpam {
            request, target, ..
        }
        | ControlOp::DeleteKnownSpam {
            request, target, ..
        }
        | ControlOp::AddBadword {
            request, target, ..
        }
        | ControlOp::AddBadwords {
            request, target, ..
        }
        | ControlOp::DeleteBadword {
            request, target, ..
        }
        | ControlOp::UpsertCommand {
            request, target, ..
        }
        | ControlOp::SetCommandEnabled {
            request, target, ..
        }
        | ControlOp::DeleteCommand {
            request, target, ..
        }
        | ControlOp::UpsertTemplate {
            request, target, ..
        }
        | ControlOp::DeleteTemplate {
            request, target, ..
        }
        | ControlOp::PutLogFilter {
            request, target, ..
        } => pair_needs(scope_actor_need(request), scope_actor_need(target)),
        other => vec![control_actor_need(other)],
    }
}

/// The single guild scope of a configuration op that a Web UI access role
/// mapped to the settings level may also perform. Command, copy, case,
/// access-role and queue ops never qualify, and neither does any op that touches global scope
/// or a second guild.
pub fn settings_role_scope(op: &ControlOp) -> Option<&ScopeWire> {
    let (request, target) = match op {
        ControlOp::SaveOnboardingTrap {
            scope,
            expected,
            rule,
        } if !crate::onboarding_trap::role_removal_requires_manage(
            u64::try_from(scope.guild_id).ok()?,
            expected,
            rule,
        ) =>
        {
            // The writer compares expected with the primary rule in the
            // same transaction as the save, so it cannot grant a stale edit.
            (scope, scope)
        }
        // Resetting this override can change the removal policy without a
        // comparison. Generic upserts must use the dedicated save instead.
        ControlOp::UpsertRule { id, .. } | ControlOp::DeleteRule { id, .. }
            if id == crate::onboarding_trap::RULE_ID =>
        {
            return None;
        }
        ControlOp::PatchSettings { scope, .. }
        | ControlOp::AddKnownBadImage { scope, .. }
        | ControlOp::RemoveKnownBadImage { scope, .. } => (scope, scope),
        ControlOp::UpsertRule {
            request, target, ..
        }
        | ControlOp::DeleteRule {
            request, target, ..
        }
        | ControlOp::AddKnownSpam {
            request, target, ..
        }
        | ControlOp::DeleteKnownSpam {
            request, target, ..
        }
        | ControlOp::AddBadword {
            request, target, ..
        }
        | ControlOp::AddBadwords {
            request, target, ..
        }
        | ControlOp::DeleteBadword {
            request, target, ..
        }
        | ControlOp::UpsertTemplate {
            request, target, ..
        }
        | ControlOp::DeleteTemplate {
            request, target, ..
        }
        | ControlOp::PutLogFilter {
            request, target, ..
        } => (request, target),
        // Command plans can grant roles and run moderation actions through the
        // bot, so command edits stay with Manage Server.
        _ => return None,
    };
    let same = request.guild_id == target.guild_id
        && request.enrollment_id == target.enrollment_id
        && request.joined_at_ns == target.joined_at_ns;
    (!request.global && !target.global && request.guild_id > 0 && same).then_some(target)
}

/// The guild scope of a server's own deletion-request op, which a Web UI access
/// role at the moderator level or higher may also perform. Operator requests
/// never qualify.
pub fn moderator_role_scope(op: &ControlOp) -> Option<&ScopeWire> {
    match op {
        ControlOp::CreateDeletionRequest {
            scope,
            origin: crate::db::guild_data::DeletionOrigin::Guild,
            ..
        }
        | ControlOp::StepDeletionRequest {
            scope,
            origin: crate::db::guild_data::DeletionOrigin::Guild,
            ..
        } if !scope.global && scope.guild_id > 0 => Some(scope),
        _ => None,
    }
}

/// Discord role IDs this captured guild membership maps to `level` or higher.
pub async fn access_roles_at_least(
    tenant: &TenantRuntime,
    scope: &ScopeWire,
    level: crate::db::guild_data::AccessLevel,
) -> Result<Vec<i64>> {
    let ConfigurationScope::Guild(enrollment) = scope_of(scope.clone())? else {
        return Err(EnrollmentChanged.into());
    };
    let scope = tenant.scope(enrollment).await?;
    let store = tenant.store(&scope).await?;
    let settings = store.tenant_settings(scope).await?;
    Ok(settings
        .access_roles
        .into_iter()
        .filter(|role| role.level >= level)
        .map(|role| role.role_id)
        .collect())
}

/// Discord role IDs this captured guild membership maps to the settings level.
pub async fn settings_access_roles(
    tenant: &TenantRuntime,
    enrollment: GuildEnrollment,
) -> Result<Vec<i64>> {
    let scope = tenant.scope(enrollment).await?;
    let store = tenant.store(&scope).await?;
    let settings = store.tenant_settings(scope).await?;
    Ok(settings
        .access_roles
        .into_iter()
        .filter(|role| role.level >= crate::db::guild_data::AccessLevel::Settings)
        .map(|role| role.role_id)
        .collect())
}

fn pair_needs(first: ControlActorNeed, second: ControlActorNeed) -> Vec<ControlActorNeed> {
    if first == second {
        vec![first]
    } else {
        vec![first, second]
    }
}

fn scope_actor_need(scope: &ScopeWire) -> ControlActorNeed {
    if scope.global {
        ControlActorNeed::Owner
    } else {
        ControlActorNeed::ManageGuild(scope.guild_id)
    }
}

pub fn decide_control_actor(
    need: ControlActorNeed,
    actor_user_id: i64,
    owner_id: u64,
    cached: Option<CachedGuildActor>,
) -> Result<(), &'static str> {
    match need {
        ControlActorNeed::Process => Ok(()),
        ControlActorNeed::Owner => {
            if owner_id != 0 && actor_user_id > 0 && actor_user_id as u64 == owner_id {
                Ok(())
            } else {
                Err("owner is required")
            }
        }
        ControlActorNeed::EnrollmentApprover => Err("writer approval authority is required"),
        ControlActorNeed::Identity(user_id) if user_id > 0 && actor_user_id == user_id => Ok(()),
        ControlActorNeed::Identity(_) => Err("actor is not allowed"),
        ControlActorNeed::ManageGuild(_) => guild_actor(actor_user_id, cached, MANAGE_GUILD_BIT),
        ControlActorNeed::GuildAdmin(_) => guild_actor(actor_user_id, cached, 0),
        ControlActorNeed::BanMembers(_) => guild_actor(actor_user_id, cached, BAN_MEMBERS_BIT),
        ControlActorNeed::Moderator(_) => guild_actor(actor_user_id, cached, MODERATOR_BITS),
    }
}

/// Owner and administrators always qualify; `permission` is the one other
/// Discord permission bit that also grants this need (0 for none).
fn guild_actor(
    actor_user_id: i64,
    cached: Option<CachedGuildActor>,
    permission: u64,
) -> Result<(), &'static str> {
    if actor_user_id <= 0 {
        return Err("actor is not allowed");
    }
    let Some(cached) = cached else {
        return Err("actor is not allowed");
    };
    if cached.guild_owner_id == actor_user_id {
        return Ok(());
    }
    if cached.permissions & ADMINISTRATOR_BIT != 0 {
        return Ok(());
    }
    if cached.permissions & permission != 0 {
        return Ok(());
    }
    Err("actor is not allowed")
}

struct LeaseFence<'a> {
    db: &'a Db,
    previous: Option<String>,
}

impl Drop for LeaseFence<'_> {
    fn drop(&mut self) {
        self.db.restore_lease_owner(self.previous.take());
    }
}

pub async fn apply_control(
    db: &Db,
    tenant: Option<&TenantRuntime>,
    op: ControlOp,
    instance: Option<&str>,
) -> Result<ControlReply> {
    apply_control_as(db, tenant, op, instance, 0).await
}

/// Boxed so callers in other crates link to this crate's single compiled
/// state machine instead of instantiating every write path themselves.
#[inline(never)]
pub fn apply_control_as<'a>(
    db: &'a Db,
    tenant: Option<&'a TenantRuntime>,
    op: ControlOp,
    instance: Option<&'a str>,
    actor: i64,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<ControlReply>> + Send + 'a>> {
    Box::pin(async move {
        let _fence = instance.map(|owner| {
            let previous = db.leased_owner();
            db.arm_lease_owner(owner);
            LeaseFence { db, previous }
        });
        match apply_control_inner(db, tenant, op, (actor > 0).then_some(actor)).await {
            Err(error) if lease_rejected(&error) => Ok(ControlReply::Waiting),
            other => other,
        }
    })
}

fn lease_rejected(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<crate::db_compat::ActiveBotLeaseRejected>()
            .is_some()
    })
}

async fn reconcile_media_preset_scope(
    db: &Db,
    tenant: Option<&TenantRuntime>,
    enrollment: GuildEnrollment,
    id: &str,
    rule: &mut RuleDef,
) -> Result<()> {
    let snapshot = async {
        let tenant = tenant.context("server channel list is unavailable")?;
        let (store, scope) = tenant.live(enrollment.clone()).await?;
        let names = store.server_names(scope).await?;
        anyhow::ensure!(
            names.observed_at_ms.is_some(),
            "server channel list is unavailable"
        );
        Ok::<_, anyhow::Error>(names)
    }
    .await;
    match snapshot {
        Ok(names) => crate::custom_rules::reconcile_media_preset_channels(rule, &names.channels),
        Err(error) if !rule.enabled => {
            // An outage must not prevent disabling. Only an existing selection
            // can be retained until the bot can validate new channels again.
            let existing = get_enrolled_rule(db, ConfigurationScope::Guild(enrollment), id)
                .await?
                .guild;
            anyhow::ensure!(
                existing.is_some_and(|saved| {
                    crate::custom_rules::requires_include_channels(&saved)
                        && rule
                            .include_channels
                            .iter()
                            .all(|id| saved.include_channels.contains(id))
                }),
                "{error:#}. Wait for the bot to share channels before adding new selections."
            );
            Ok(())
        }
        Err(error) => Err(error),
    }
}

fn spam_list_config_patch<T>(
    change: &SpamListChange<T>,
    kind: &str,
    operation: &str,
    value: impl Serialize,
) -> serde_json::Value {
    serde_json::json!({
        "kind": kind,
        "operation": operation,
        "value": value,
        "previous_revision": change.previous_revision,
        "revision": change.revision,
    })
}

fn access_change_reply(changed: bool) -> ControlReply {
    if changed {
        ControlReply::Saved {
            body: serde_json::Value::Null,
        }
    } else {
        ControlReply::Unchanged {
            body: serde_json::Value::Null,
        }
    }
}

async fn apply_control_inner(
    db: &Db,
    tenant: Option<&TenantRuntime>,
    op: ControlOp,
    actor: Option<i64>,
) -> Result<ControlReply> {
    match op {
        ControlOp::SetSystemLogDestination {
            enrollment,
            channel_id,
        } => {
            system_log_destinations::set_system_log_destination(db, enrollment, channel_id).await?;
            saved_null()
        }
        ControlOp::GrantSystemAdmin { user_id } => {
            Ok(access_change_reply(grant_system_admin(db, user_id).await?))
        }
        ControlOp::RevokeSystemAdmin { user_id, grant_id } => Ok(access_change_reply(
            revoke_system_admin(db, user_id, grant_id).await?,
        )),
        ControlOp::GrantServerAdmin { user_id } => Ok(access_change_reply(
            grant_server_admin_request(db, user_id, None, actor).await?,
        )),
        ControlOp::ApproveServerAdminRequest {
            user_id,
            request_id,
        } => Ok(access_change_reply(
            grant_server_admin_request(db, user_id, Some(request_id), actor).await?,
        )),
        ControlOp::DenyServerAdminRequest {
            user_id,
            request_id,
        } => Ok(access_change_reply(
            deny_server_admin_request(db, user_id, request_id, actor).await?,
        )),
        ControlOp::SetServerAdminLimit {
            user_id,
            grant_id,
            server_limit,
        } => {
            set_server_admin_limit(db, user_id, grant_id, server_limit).await?;
            saved_null()
        }
        ControlOp::RevokeServerAdminGuild {
            user_id,
            grant_id,
            guild_id,
            request_id,
        } => {
            revoke_server_admin_guild(db, user_id, grant_id, guild_id, request_id).await?;
            saved_null()
        }
        ControlOp::RevokeServerAdmin { user_id, grant_id } => Ok(access_change_reply(
            revoke_server_admin(db, user_id, grant_id).await?,
        )),
        ControlOp::RequestServerEnrollment {
            user_id,
            grant_id,
            guild_id,
            guild_name,
        } => Ok(access_change_reply(
            request_server_enrollment(db, user_id, grant_id, guild_id, guild_name).await?,
        )),
        ControlOp::ApplyForServerEnrollment {
            user_id,
            guild_id,
            guild_name,
        } => Ok(access_change_reply(
            submit_server_enrollment(db, user_id, None, guild_id, guild_name).await?,
        )),
        ControlOp::ApproveServerEnrollment {
            guild_id,
            request_id,
        } => {
            let now = chrono::Utc::now()
                .timestamp_nanos_opt()
                .context("approval time unavailable")?;
            Ok(access_change_reply(
                approve_server_enrollment_as(db, guild_id, request_id, now, actor).await?,
            ))
        }
        ControlOp::DenyServerEnrollment {
            guild_id,
            request_id,
        } => Ok(access_change_reply(
            deny_server_enrollment(db, guild_id, request_id, actor).await?,
        )),
        ControlOp::FinishServerEnrollment {
            user_id,
            guild_id,
            request_id,
        } => Ok(access_change_reply(
            finish_server_enrollment(db, guild_id, user_id, request_id).await?,
        )),
        ControlOp::RemoveServerEnrollment {
            user_id,
            guild_id,
            enrollment_id,
            request_id,
        } => {
            anyhow::ensure!(actor == Some(user_id), "actor is not allowed");
            remove_server_enrollment(db, guild_id, user_id, enrollment_id, request_id).await?;
            saved_null()
        }
        ControlOp::PatchSettings {
            scope,
            prefix,
            bot_name,
            reconcile,
        } => {
            let before = get_config_version(db).await?;
            let settings = patch_enrolled_settings(
                db,
                scope_of(scope)?,
                prefix.into_settings(),
                bot_name.into_settings(),
                reconcile,
            )
            .await?;
            let after = get_config_version(db).await?;
            let body = serde_json::to_value(settings)?;
            if !reconcile && before == after {
                Ok(ControlReply::Unchanged { body })
            } else {
                Ok(ControlReply::Saved { body })
            }
        }
        ControlOp::UpsertRule {
            request,
            target,
            id,
            mut rule,
            clear_guild_override,
            replace_velocity_limit,
        } => {
            anyhow::ensure!(
                id != crate::onboarding_trap::RULE_ID,
                "Reload the dashboard to save the onboarding trap"
            );
            let saved = if clear_guild_override {
                anyhow::ensure!(
                    target.global,
                    "override clearing requires a global rule target"
                );
                promote_enrolled_rule(db, scope_of(request)?, &id, &rule, replace_velocity_limit)
                    .await?
            } else {
                let target = scope_of(target)?;
                let scope = ConfigurationWriteScope::new(scope_of(request)?, target.clone())?;
                if crate::custom_rules::is_custom_id(&id)
                    && crate::custom_rules::requires_include_channels(&rule)
                    && !rule.include_channels.is_empty()
                    && let ConfigurationScope::Guild(enrollment) = target
                {
                    reconcile_media_preset_scope(db, tenant, enrollment, &id, &mut rule).await?;
                }
                upsert_enrolled_rule_with_velocity_edit(
                    db,
                    scope,
                    &id,
                    &rule,
                    replace_velocity_limit,
                )
                .await?
            };
            Ok(ControlReply::Saved {
                body: serde_json::to_value(saved)?,
            })
        }
        ControlOp::SaveOnboardingTrap {
            scope,
            expected,
            rule,
        } => {
            let scope = scope_of(scope)?;
            let guild_id = scope.guild_id();
            let scope = ConfigurationWriteScope::new(scope.clone(), scope)?;
            let saved =
                compare_and_set_onboarding_trap(db, guild_id, Some(scope), &expected, &rule)
                    .await?;
            Ok(ControlReply::Saved {
                body: serde_json::to_value(saved)?,
            })
        }
        ControlOp::DeleteRule {
            request,
            target,
            id,
        } => {
            delete_enrolled_rule(db, write_scope(request, target)?, &id).await?;
            saved_null()
        }
        ControlOp::AddKnownBadImage { scope, hash, note } => {
            let scope = scope_of(scope)?;
            let change = add_enrolled_known_bad_image_change(
                db,
                ConfigurationWriteScope::new(scope.clone(), scope)?,
                &hash,
                note,
            )
            .await?;
            let (changed, row) = &change.value;
            let patch = row
                .as_ref()
                .map(|row| spam_list_config_patch(&change, "known_bad_images", "add", row));
            let body = serde_json::json!({"changed": changed, "config_patch": patch});
            Ok(if *changed {
                ControlReply::Saved { body }
            } else {
                ControlReply::Unchanged { body }
            })
        }
        ControlOp::RemoveKnownBadImage { scope, hash } => {
            let scope = scope_of(scope)?;
            let change = remove_enrolled_known_bad_image_change(
                db,
                ConfigurationWriteScope::new(scope.clone(), scope)?,
                &hash,
            )
            .await?;
            let patch = spam_list_config_patch(
                &change,
                "known_bad_images",
                "delete",
                hash.to_ascii_lowercase(),
            );
            let body = serde_json::json!({"changed": change.value, "config_patch": patch});
            Ok(if change.value {
                ControlReply::Saved { body }
            } else {
                ControlReply::Unchanged { body }
            })
        }
        ControlOp::AddKnownSpam {
            request,
            target,
            kind,
            value,
            note,
            include_patch,
        } => {
            let change = add_enrolled_known_spam_change(
                db,
                write_scope(request, target)?,
                &kind,
                &value,
                note.as_deref(),
            )
            .await?;
            if include_patch {
                let patch = spam_list_config_patch(&change, "known_spam", "add", &change.value);
                saved_value(serde_json::json!({"id": change.value.id, "config_patch": patch}))
            } else {
                saved_value(change.value.id)
            }
        }
        ControlOp::DeleteKnownSpam {
            request,
            target,
            id,
        } => {
            let change =
                delete_enrolled_known_spam_change(db, write_scope(request, target)?, id).await?;
            let patch = spam_list_config_patch(&change, "known_spam", "delete", id.to_string());
            saved_value(serde_json::json!({"config_patch": patch}))
        }
        ControlOp::AddBadword {
            request,
            target,
            pattern,
            note,
        } => {
            let id =
                add_enrolled_badword(db, write_scope(request, target)?, &pattern, note.as_deref())
                    .await?;
            saved_value(id)
        }
        ControlOp::AddBadwords {
            request,
            target,
            words,
            note,
        } => {
            let rows =
                add_enrolled_badwords(db, write_scope(request, target)?, &words, note.as_deref())
                    .await?;
            // Bound the acknowledgement independently of patterns and notes,
            // including notes retained by reused rows. The dashboard reloads them.
            saved_value(rows.into_iter().map(|row| row.id).collect::<Vec<_>>())
        }
        ControlOp::DeleteBadword {
            request,
            target,
            id,
        } => {
            delete_enrolled_badword(db, write_scope(request, target)?, id).await?;
            saved_null()
        }
        ControlOp::UpsertCommand {
            request,
            target,
            name,
            command,
        } => {
            upsert_enrolled_command(db, write_scope(request, target)?, &name, &command).await?;
            saved_null()
        }
        ControlOp::SetCommandEnabled {
            request,
            target,
            name,
            enabled,
            actor_id,
        } => {
            set_enrolled_command_enabled(
                db,
                write_scope(request, target)?,
                name,
                enabled,
                actor_id,
            )
            .await?;
            saved_null()
        }
        ControlOp::DeleteCommand {
            request,
            target,
            name,
        } => {
            delete_enrolled_command(db, write_scope(request, target)?, &name).await?;
            saved_null()
        }
        ControlOp::UpsertTemplate {
            request,
            target,
            event,
            template,
        } => {
            upsert_enrolled_template(db, write_scope(request, target)?, &event, &template).await?;
            saved_null()
        }
        ControlOp::DeleteTemplate {
            request,
            target,
            event,
        } => {
            delete_enrolled_template(db, write_scope(request, target)?, &event).await?;
            saved_null()
        }
        ControlOp::PutLogFilter {
            request,
            target,
            event,
            filter,
        } => {
            let filter =
                put_enrolled_log_filter(db, write_scope(request, target)?, &event, filter).await?;
            saved_value(filter)
        }
        ControlOp::CopyGuildConfig {
            source,
            destination,
            sections,
        } => {
            let result =
                copy_enrolled_guild_config(db, scope_of(source)?, scope_of(destination)?, sections)
                    .await?;
            saved_value(CopyAck {
                copied: result.copied.into_iter().map(str::to_owned).collect(),
                skipped_badwords: result.skipped_badwords,
                skipped_logchannels: result.skipped_logchannels,
            })
        }
        ControlOp::EnqueueBotAction {
            enrollment,
            actor,
            request,
            action,
            now,
            limits,
        } => {
            let job =
                enqueue_enrolled_bot_action(db, &enrollment, actor, &request, action, now, limits)
                    .await?;
            saved_value(job)
        }
        ControlOp::CancelBotAction { enrollment, id } => {
            saved_value(cancel_enrolled_bot_action(db, &enrollment, &id).await?)
        }
        ControlOp::StoreRetryDeadlines { json } => {
            store_retry_deadlines(db, json).await?;
            saved_null()
        }
        ControlOp::SaveAccountName {
            user_id,
            username,
            display_name,
        } => {
            let name = AccountName {
                username,
                display_name,
            };
            Ok(access_change_reply(
                save_account_name(db, user_id, name).await?,
            ))
        }
        ControlOp::StoreBunnyCostSnapshot {
            service,
            source_digest,
            snapshot,
        } => saved_value(
            bunny_costs::store_bunny_cost_snapshot(db, service, source_digest, snapshot).await?,
        ),
        ControlOp::ClaimUpdateLease {
            component,
            owner,
            now,
            ttl,
        } => saved_value(claim_update_lease(db, &component, &owner, now, ttl).await?),
        ControlOp::RenewUpdateLease {
            component,
            owner,
            now,
            ttl,
        } => saved_value(renew_update_lease(db, &component, &owner, now, ttl).await?),
        ControlOp::ReleaseUpdateLease { component, owner } => {
            release_update_lease(db, &component, &owner).await?;
            saved_null()
        }
        ControlOp::RecordUpdateCheck {
            component,
            channel,
            candidate,
            error,
            now,
        } => {
            saved_value(record_update_check(db, &component, &channel, candidate, error, now).await?)
        }
        ControlOp::RecordComponentRunning {
            component,
            release,
            observation,
            now,
        } => {
            record_component_running(db, &component, release, observation, now).await?;
            saved_null()
        }
        ControlOp::RecordBakedComponentRunning {
            component,
            observation,
            now,
        } => {
            record_baked_component_running(db, &component, observation, now).await?;
            saved_null()
        }
        ControlOp::ServerEnrollmentRemovalSupport => Ok(ControlReply::Unchanged {
            body: serde_json::Value::Bool(true),
        }),
        ControlOp::LookupResult => Ok(ControlReply::Failed {
            code: None,
            message: crate::control::OUTCOME_UNKNOWN.into(),
        }),
        ControlOp::RecordComponentFailure {
            component,
            failed,
            error,
        } => {
            record_component_failure(db, &component, &failed, &error).await?;
            saved_null()
        }
        ControlOp::RecordComponentRollback {
            component,
            failed,
            previous,
            observation,
            error,
            now,
        } => {
            record_component_rollback(db, &component, &failed, previous, observation, &error, now)
                .await?;
            saved_null()
        }
        ControlOp::RecordBootMismatch { record } => {
            record_boot_mismatch(db, record).await?;
            saved_null()
        }
        ControlOp::ClearBootMismatch { component } => {
            clear_boot_mismatch(db, &component).await?;
            saved_null()
        }
        ControlOp::ObserveLauncher {
            component,
            revision,
            base_abi,
        } => {
            record_launcher_observation(db, &component, revision, base_abi).await?;
            saved_null()
        }
        ControlOp::ClearSupersededLauncher { component, release } => {
            record_clear_superseded_launcher(db, &component, &release).await?;
            saved_null()
        }
        ControlOp::ClearUncontractedLauncher { component, release } => {
            record_clear_uncontracted_launcher(db, &component, &release).await?;
            saved_null()
        }
        ControlOp::RecordLauncherRunning {
            component,
            release,
            hash,
            now,
        } => {
            record_launcher_running(db, &component, &release, &hash, now).await?;
            saved_null()
        }
        ControlOp::RecordBakedLauncher {
            component,
            hash,
            now,
        } => {
            record_baked_launcher(db, &component, &hash, now).await?;
            saved_null()
        }
        ControlOp::RecordLauncherFailure {
            component,
            digest,
            error,
        } => {
            record_launcher_failure(db, &component, &digest, &error).await?;
            saved_null()
        }
        ControlOp::SelectRequiredLauncher { release, operation } => {
            record_required_launcher(db, &release, operation).await?;
            saved_null()
        }
        ControlOp::RecordWebuiDrift { error } | ControlOp::RecordHourlyWebuiDrift { error } => {
            record_webui_drift(db, &error).await?;
            saved_null()
        }
        ControlOp::SetWebuiPurgePending { error } => {
            set_webui_purge_pending(db, error).await?;
            saved_null()
        }
        ControlOp::RecordWebuiInstalledVerified {
            release,
            observation,
            now,
        } => {
            record_webui_installed_verified(db, &release, observation, now).await?;
            saved_null()
        }
        ControlOp::TrackWebuiAssets { sha, now } => {
            track_webui_assets(db, &sha, now).await?;
            saved_null()
        }
        ControlOp::UntrackWebuiAssets { sha } => {
            untrack_webui_assets(db, &sha).await?;
            saved_null()
        }
        ControlOp::SetUpdatePolicy {
            component,
            channel,
            cadence,
            unattended_allowed,
        } => saved_value(
            set_update_policy(db, &component, &channel, &cadence, unattended_allowed).await?,
        ),
        ControlOp::SetUpdateAlertChannel { channel_id } => {
            set_update_alert_channel(db, channel_id).await?;
            saved_null()
        }
        ControlOp::RequestDueAutomaticInstall {
            component,
            expected_digest,
            now,
            unattended_allowed,
        } => saved_value(
            request_due_automatic_install(
                db,
                &component,
                &expected_digest,
                now,
                unattended_allowed,
            )
            .await?,
        ),
        ControlOp::RequestComponentInstall {
            component,
            digest,
            now,
        } => saved_value(request_component_install(db, &component, &digest, now).await?),
        ControlOp::RequestLauncherInstall {
            component,
            digest,
            now,
        } => saved_value(request_launcher_install(db, &component, &digest, now).await?),
        ControlOp::SettleInterruptedWebui { release } => {
            settle_interrupted_webui(db, &release).await?;
            saved_null()
        }
        ControlOp::EditBanReason {
            scope,
            ban_id,
            actor_id,
            reason,
        } => {
            let ConfigurationScope::Guild(enrollment) = scope_of(scope.clone())? else {
                return Err(EnrollmentChanged.into());
            };
            let (edit, history) = edit_enrolled_ban_reason_with_history(
                db,
                enrollment.clone(),
                ban_id,
                actor_id,
                reason,
            )
            .await?;
            if let (Some(tenant), Some(history)) = (tenant, history) {
                let event_id = history.event_id;
                record_ban_reason_history(tenant, scope, history).await?;
                acknowledge_ban_reason_history(db, enrollment, event_id).await?;
            }
            if edit.changed {
                saved_value(edit)
            } else {
                Ok(ControlReply::Unchanged {
                    body: serde_json::to_value(edit)?,
                })
            }
        }
        ControlOp::AppendCaseNote {
            scope,
            case_id,
            entry_id,
            actor_id,
            text,
        } => {
            let (store, scope) = captured_guild(tenant, scope).await.map_err(as_enrollment)?;
            let recorded = store
                .append_case_note(
                    scope,
                    case_id.try_into()?,
                    entry_id.try_into()?,
                    actor_id,
                    text,
                    crate::tenant::history_limits(),
                )
                .await
                .map_err(as_enrollment)?;
            saved_value(format!("{recorded:?}"))
        }
        ControlOp::RemoveCase { scope, case_id } => {
            let (store, scope) = captured_guild(tenant, scope).await.map_err(as_enrollment)?;
            let id: crate::db::guild_data::CaseId = case_id.try_into()?;
            let removed = store
                .remove_case(scope.clone(), id.clone())
                .await
                .map_err(as_enrollment)?;
            let cleanup_pending = match tenant
                .context("write failed")?
                .cleanup_owned_evidence(&store, &scope)
                .await
            {
                Ok(()) => false,
                Err(error) => {
                    tracing::warn!(
                        "case record removed; private evidence cleanup is still pending: {error:#}"
                    );
                    true
                }
            };
            saved_value(serde_json::json!({
                "removed": removed,
                "cleanup_pending": cleanup_pending,
                "discord_action_reversed": false,
            }))
        }
        ControlOp::SetCaseDeleteRoles {
            scope,
            revision,
            roles,
        } => {
            let (store, scope) = captured_guild(tenant, scope).await.map_err(as_enrollment)?;
            saved_value(
                store
                    .set_case_delete_roles(scope, &revision, roles)
                    .await
                    .map_err(as_enrollment)?,
            )
        }
        ControlOp::SetAccessRoles {
            scope,
            revision,
            roles,
        } => {
            let (store, scope) = captured_guild(tenant, scope).await.map_err(as_enrollment)?;
            saved_value(
                store
                    .set_access_roles(scope, &revision, roles)
                    .await
                    .map_err(as_enrollment)?,
            )
        }
        ControlOp::CleanupEvidence { scope } => {
            let (store, scope) = captured_guild(tenant, scope).await.map_err(as_enrollment)?;
            store
                .confirm_active_enrollment(scope.clone())
                .await
                .map_err(as_enrollment)?;
            tenant
                .context("write failed")?
                .cleanup_owned_evidence(&store, &scope)
                .await?;
            saved_null()
        }
        ControlOp::CreateDeletionRequest {
            scope,
            origin,
            request_id,
            subject_id,
            actor_id,
            now,
            recorded_at,
        } => {
            let (store, scope) = captured_guild(tenant, scope).await.map_err(as_enrollment)?;
            saved_value(
                store
                    .create_deletion_request_at(
                        scope,
                        crate::db::guild_data::NewDeletionRequest {
                            origin,
                            id: request_id.try_into()?,
                            subject: subject_id,
                            actor: actor_id,
                            now_ms: now,
                            recorded_at_ms: recorded_at,
                        },
                    )
                    .await
                    .map_err(as_enrollment)?,
            )
        }
        ControlOp::StepDeletionRequest {
            scope,
            origin,
            request_id,
            step,
            actor_id,
            now,
            expect_subject,
        } => {
            let tenant = tenant.context("write failed")?;
            let ConfigurationScope::Guild(enrollment) = scope_of(scope)? else {
                return Err(EnrollmentChanged.into());
            };
            saved_value(
                tenant
                    .step_deletion_request(
                        enrollment,
                        crate::tenant::DeletionStepInput {
                            origin,
                            id: request_id.try_into()?,
                            step,
                            actor: actor_id,
                            now_ms: now,
                            expect_subject,
                        },
                    )
                    .await
                    .map_err(as_enrollment)?,
            )
        }
        ControlOp::AcquirePairCheck { now } => saved_value(
            UpdateControl::from_application(db)
                .acquire_pair_check(now)
                .await?,
        ),
        ControlOp::RecordPairCheck {
            owner,
            channel,
            bot,
            api,
            now,
        } => {
            UpdateControl::from_application(db)
                .record_pair_check(&owner, &channel, bot, api, now)
                .await?;
            saved_null()
        }
        ControlOp::ReleasePairCheck { owner } => {
            UpdateControl::from_application(db)
                .release_pair_check(&owner)
                .await?;
            saved_null()
        }
        ControlOp::RequestUpgrade {
            bot_digest,
            api_digest,
            recover,
            now,
        } => saved_value(
            UpdateControl::from_application(db)
                .request_upgrade(&bot_digest, &api_digest, recover, now)
                .await?,
        ),
        ControlOp::AbortUpgrade { id } => {
            UpdateControl::from_application(db)
                .abort_upgrade(&id)
                .await?;
            saved_null()
        }
        ControlOp::RecordBackupAudit { entry } => {
            let id = record_backup_audit(db, entry).await?;
            Ok(ControlReply::Saved {
                body: serde_json::json!({ "id": id }),
            })
        }
        // Bot-coordinated backup pause/restore operations are handled by the bot control server.
        ControlOp::BackupPauseWrites { .. }
        | ControlOp::BackupResumeWrites { .. }
        | ControlOp::BackupStageBegin { .. }
        | ControlOp::BackupStageChunk { .. }
        | ControlOp::BackupStageAbort { .. }
        | ControlOp::BackupStageApply { .. }
        | ControlOp::BackupStagePoll { .. }
        | ControlOp::BackupStageReadArtifact { .. } => {
            anyhow::bail!("backup control operation requires the bot writer process")
        }
        // The bot launcher applies these under its own fence. The bot process
        // is stopped for part of a paired upgrade, so it never takes them.
        ControlOp::JoinUpgrade { .. }
        | ControlOp::AcknowledgeUpgrade { .. }
        | ControlOp::RecordUpgradeError { .. } => anyhow::bail!("write failed"),
    }
}

pub async fn apply_control_bytes(
    db: &Db,
    tenant: Option<&TenantRuntime>,
    bytes: &[u8],
) -> Result<ControlReply> {
    let op: ControlOp = serde_json::from_slice(bytes).context("write failed")?;
    apply_control(db, tenant, op, None).await
}

fn scope_of(wire: ScopeWire) -> Result<ConfigurationScope> {
    if wire.global {
        return Ok(ConfigurationScope::Global);
    }
    anyhow::ensure!(wire.guild_id > 0, EnrollmentChanged);
    Ok(ConfigurationScope::Guild(GuildEnrollment {
        guild_id: wire.guild_id,
        id: wire.enrollment_id,
        joined_at_ns: wire.joined_at_ns,
    }))
}

fn write_scope(request: ScopeWire, target: ScopeWire) -> Result<ConfigurationWriteScope> {
    ConfigurationWriteScope::new(scope_of(request)?, scope_of(target)?)
}

/// Recover linked edits independently of request replay or the current reason.
/// Every attempt uses its original source, membership, event ID and payload.
/// Advancing past failed items keeps one unavailable guild from starving others.
pub async fn recover_pending_ban_reason_history(
    db: &Db,
    tenant: &TenantRuntime,
    after: &mut i64,
) -> Result<()> {
    let pending = pending_ban_reason_history(db, *after).await?;
    *after = pending.last().map_or(0, |(_, history)| history.event_id);
    for (pending, history) in pending {
        let event_id = history.event_id;
        let scope = ConfigurationScope::Guild(pending.enrollment.clone()).to_wire();
        let result = async {
            record_ban_reason_history(tenant, scope, history).await?;
            acknowledge_ban_reason_history(db, pending.enrollment, event_id).await
        }
        .await;
        if let Err(error) = result {
            tracing::warn!(
                event_id,
                "ban reason history recovery will retry: {error:#}"
            );
        }
    }
    Ok(())
}

/// First half of a ban reason edit's case-history entry ID; the second half is
/// its `ban_reason_edit` event ID, so a retry reuses the same entry.
const BAN_REASON_HISTORY_TAG: u64 = 0xba7e_ed17_0000_0001;

/// Add one reason edit to the case its ban row is linked to, as a reason
/// correction keeping the case's original facts. A ban without a live case
/// (none recorded, or removed) keeps only its audit event. A full case history
/// budget is logged rather than failing the saved edit.
async fn record_ban_reason_history(
    tenant: &TenantRuntime,
    scope: ScopeWire,
    history: BanReasonHistory,
) -> Result<()> {
    use crate::db::guild_data::{
        CaseError, CaseHistoryBody, CaseHistoryData, CaseId, CaseReasonCorrection, CaseSource,
    };
    let source = match history.case {
        BanCaseLink::Operation(operation_id) => match CaseId::try_from(operation_id) {
            Ok(operation_id) => CaseSource::Application { operation_id },
            // Not a case operation ID, so no case carries it.
            Err(_) => return Ok(()),
        },
        BanCaseLink::AuditEntry(entry_id) => CaseSource::DiscordAudit { entry_id },
    };
    let (store, scope) = captured_guild(Some(tenant), scope)
        .await
        .map_err(as_enrollment)?;
    let Some(case) = store
        .case_for_source(scope.clone(), source)
        .await
        .map_err(as_enrollment)?
        .filter(|case| !case.removed)
    else {
        return Ok(());
    };
    let entry = CaseId::try_from(format!(
        "{BAN_REASON_HISTORY_TAG:016x}{:016x}",
        history.event_id as u64
    ))?;
    let explanation = match &history.previous_reason {
        Some(previous) => format!("Ban reason edited in jModGuard. Previous reason: {previous}"),
        None => "Ban reason edited in jModGuard. There was no previous reason.".to_owned(),
    };
    let data = CaseHistoryData {
        actor_id: history.actor_id,
        recorded_at_ms: history.recorded_at_ms,
        actor_removed: false,
        body: CaseHistoryBody::Correction {
            outcome: None,
            reason: Some(CaseReasonCorrection::Set(history.reason)),
            explanation,
        },
    };
    match store
        .append_case_history(scope, case.id, entry, data, crate::tenant::history_limits())
        .await
    {
        Ok(_) => Ok(()),
        Err(error) if matches!(error.downcast_ref::<CaseError>(), Some(CaseError::Limit)) => {
            tracing::warn!(
                event_id = history.event_id,
                "ban reason edit saved; its case history is full: {error:#}"
            );
            Ok(())
        }
        Err(error) => Err(as_enrollment(error)),
    }
}

async fn captured_guild(
    tenant: Option<&TenantRuntime>,
    scope: ScopeWire,
) -> Result<(
    crate::db::guild_data::GuildDataStore,
    crate::db::guild_data::GuildDataScope,
)> {
    let tenant = tenant.context("write failed")?;
    let ConfigurationScope::Guild(enrollment) = scope_of(scope)? else {
        return Err(EnrollmentChanged.into());
    };
    let scope = tenant.scope(enrollment).await?;
    let store = tenant.store(&scope).await?;
    Ok((store, scope))
}

fn as_enrollment(error: anyhow::Error) -> anyhow::Error {
    let changed = error.chain().any(|cause| {
        cause.downcast_ref::<EnrollmentChanged>().is_some()
            || matches!(
                cause.downcast_ref::<crate::db::guild_data::TenantDataError>(),
                Some(crate::db::guild_data::TenantDataError::Membership)
            )
    });
    if changed {
        anyhow::Error::from(EnrollmentChanged)
    } else {
        error
    }
}

async fn store_retry_deadlines(db: &Db, json: String) -> Result<()> {
    anyhow::ensure!(
        json.len() <= 8192,
        "discord retry deadline record exceeds 8192 bytes"
    );
    db.with_conn(move |conn| {
        conn.execute_bounded(
            "INSERT INTO meta (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params!["discord_oauth_retry_until", json],
            16 * 1024,
        )?;
        Ok(())
    })
    .await
}

fn saved_null() -> Result<ControlReply> {
    Ok(ControlReply::Saved {
        body: serde_json::Value::Null,
    })
}

fn saved_value(value: impl Serialize) -> Result<ControlReply> {
    Ok(ControlReply::Saved {
        body: serde_json::to_value(value)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn revoked_actor_is_rejected_and_owner_gates_global_ops() {
        let manage = ControlActorNeed::ManageGuild(10);
        let allowed = CachedGuildActor {
            guild_owner_id: 1,
            permissions: MANAGE_GUILD_BIT,
        };
        assert!(decide_control_actor(manage, 5, 9, Some(allowed)).is_ok());
        let revoked = CachedGuildActor {
            guild_owner_id: 1,
            permissions: 0,
        };
        assert!(decide_control_actor(manage, 5, 9, Some(revoked)).is_err());
        assert!(decide_control_actor(manage, 5, 9, None).is_err());
        assert!(decide_control_actor(ControlActorNeed::Owner, 4, 9, None).is_err());
        assert!(decide_control_actor(ControlActorNeed::Owner, 9, 9, None).is_ok());
        assert!(decide_control_actor(ControlActorNeed::Owner, 9, 0, None).is_err());
        assert!(
            decide_control_actor(ControlActorNeed::GuildAdmin(10), 5, 9, Some(allowed)).is_err()
        );
        let admin = CachedGuildActor {
            guild_owner_id: 1,
            permissions: ADMINISTRATOR_BIT,
        };
        assert!(decide_control_actor(ControlActorNeed::GuildAdmin(10), 5, 9, Some(admin)).is_ok());
        assert!(decide_control_actor(ControlActorNeed::Process, 0, 0, None).is_ok());
    }

    #[test]
    fn ban_reason_edits_need_ban_members_not_manage_server() {
        let op = ControlOp::EditBanReason {
            scope: ScopeWire {
                global: false,
                guild_id: 10,
                enrollment_id: "membership".into(),
                joined_at_ns: 1,
            },
            ban_id: 3,
            actor_id: 5,
            reason: "raid".into(),
        };
        assert_eq!(
            control_actor_needs(&op),
            vec![ControlActorNeed::BanMembers(10)]
        );
        let need = ControlActorNeed::BanMembers(10);
        let actor = |permissions| {
            Some(CachedGuildActor {
                guild_owner_id: 1,
                permissions,
            })
        };
        assert!(decide_control_actor(need, 5, 9, actor(BAN_MEMBERS_BIT)).is_ok());
        assert!(decide_control_actor(need, 5, 9, actor(ADMINISTRATOR_BIT)).is_ok());
        assert!(
            decide_control_actor(need, 1, 9, actor(0)).is_ok(),
            "server owner"
        );
        assert!(decide_control_actor(need, 5, 9, actor(MANAGE_GUILD_BIT)).is_err());
        assert!(decide_control_actor(need, 5, 9, actor(0)).is_err());
        assert!(decide_control_actor(need, 5, 9, None).is_err());
        // Ban Members alone still grants no Manage Server control op.
        assert!(
            decide_control_actor(
                ControlActorNeed::ManageGuild(10),
                5,
                9,
                actor(BAN_MEMBERS_BIT)
            )
            .is_err()
        );
    }

    #[tokio::test]
    async fn control_commit_rejects_foreign_or_expired_lease() {
        let path =
            std::env::temp_dir().join(format!("control_lease_{:032x}.db", rand::random::<u128>()));
        let db = Db::open(&path, 2).unwrap();
        let owner = "a".repeat(32);
        let other = "b".repeat(32);
        let op = ControlOp::PatchSettings {
            scope: ConfigurationScope::Global.to_wire(),
            prefix: FieldPatch::Set("?".into()),
            bot_name: FieldPatch::Absent,
            reconcile: false,
        };
        write_lease(&db, &other, crate::control::now_ms() + 60_000).await;
        let reply = apply_control(&db, None, op.clone(), Some(&owner))
            .await
            .unwrap();
        assert!(matches!(reply, ControlReply::Waiting));
        assert_ne!(get_settings(&db, 0).await.unwrap().prefix, "?");

        write_lease(&db, &owner, crate::control::now_ms() - 1_000).await;
        let reply = apply_control(&db, None, op.clone(), Some(&owner))
            .await
            .unwrap();
        assert!(matches!(reply, ControlReply::Waiting));
        assert_ne!(get_settings(&db, 0).await.unwrap().prefix, "?");

        write_lease(&db, &owner, crate::control::now_ms() + 60_000).await;
        let reply = apply_control(&db, None, op, Some(&owner)).await.unwrap();
        assert!(matches!(
            reply,
            ControlReply::Saved { .. } | ControlReply::Unchanged { .. }
        ));
        assert_eq!(get_settings(&db, 0).await.unwrap().prefix, "?");
        drop(db);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    #[tokio::test]
    async fn armed_owner_rejects_commits_after_the_lease_is_released() {
        let path =
            std::env::temp_dir().join(format!("armed_lease_{:032x}.db", rand::random::<u128>()));
        let db = Db::open(&path, 2).unwrap();
        db.with_conn(|conn| {
            let mut tx = conn.transaction_primary_write()?;
            tx.ensure_mutation_receipt()?;
            tx.execute_bounded(
                "INSERT INTO meta (key, value) VALUES ('lease_probe', 'open')",
                params![],
                4096,
            )?;
            tx.commit()
        })
        .await
        .unwrap();
        let owner = "cd".repeat(16);
        assert!(
            claim_active_bot(
                &db,
                &owner,
                crate::control::now_ms(),
                std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            )
            .await
            .unwrap()
        );
        release_active_bot(&db, &owner).await.unwrap();
        let error = db
            .with_conn(|conn| {
                let mut tx = conn.transaction_primary_write()?;
                tx.ensure_mutation_receipt()?;
                tx.execute_bounded(
                    "UPDATE meta SET value='closed' WHERE key='lease_probe'",
                    params![],
                    4096,
                )?;
                tx.commit()
            })
            .await
            .unwrap_err();
        assert!(
            error.chain().any(|cause| cause
                .downcast_ref::<crate::db_compat::ActiveBotLeaseRejected>()
                .is_some()),
            "{error:#}"
        );
        drop(db);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    #[tokio::test]
    async fn fresh_claim_records_how_the_previous_bot_stopped() {
        let path =
            std::env::temp_dir().join(format!("previous_stop_{:032x}.db", rand::random::<u128>()));
        let db = Db::open(&path, 2).unwrap();
        let refuse = || std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let [first, second, third, fourth] = ["a1", "b2", "c3", "d4"].map(|id| id.repeat(16));
        let now = crate::control::now_ms();
        assert!(claim_active_bot(&db, &first, now, refuse()).await.unwrap());
        assert_eq!(previous_active_bot_stop(&db).await.unwrap(), None);

        // A shutdown signal then release is a planned stop dated by the marker.
        record_planned_active_bot_stop(&db, &first, now + 100)
            .await
            .unwrap();
        release_active_bot(&db, &first).await.unwrap();
        assert!(claim_active_bot(&db, &second, now, refuse()).await.unwrap());
        let planned = previous_active_bot_stop(&db).await.unwrap();
        assert_eq!(
            planned,
            Some(PreviousBotStop {
                last_alive_ms: now + 100,
                planned: true
            })
        );
        // Renewal by the same owner keeps the record.
        assert!(
            claim_active_bot(&db, &second, now + 1, refuse())
                .await
                .unwrap()
        );
        assert_eq!(previous_active_bot_stop(&db).await.unwrap(), planned);

        // An owner that never released was last alive one TTL before expiry. Its
        // own planned-stop marker does not make that unconfirmed stop planned.
        record_planned_active_bot_stop(&db, &second, now + 1)
            .await
            .unwrap();
        let expires = now + 1 + ACTIVE_BOT_LEASE_TTL_MS;
        let later = expires + 5_000;
        assert!(
            claim_active_bot(&db, &third, later, refuse())
                .await
                .unwrap()
        );
        assert_eq!(
            previous_active_bot_stop(&db).await.unwrap(),
            Some(PreviousBotStop {
                last_alive_ms: now + 1,
                planned: false
            })
        );

        // A release without a marker for its own generation has no known stop time.
        write_lease(&db, &third, crate::control::now_ms() + 60_000).await;
        release_active_bot(&db, &third).await.unwrap();
        assert!(
            claim_active_bot(&db, &fourth, crate::control::now_ms(), refuse())
                .await
                .unwrap()
        );
        assert_eq!(previous_active_bot_stop(&db).await.unwrap(), None);
        drop(db);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    async fn write_lease(db: &Db, owner: &str, expires: i64) {
        let value = format!("{owner} {expires}");
        db.with_conn(move |conn| {
            let mut tx = conn.transaction_primary_write()?;
            tx.ensure_mutation_receipt()?;
            tx.execute_bounded(
                "INSERT INTO meta (key, value) VALUES ('active_bot_lease', ?1)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![value],
                4096,
            )?;
            tx.commit()?;
            Ok(())
        })
        .await
        .unwrap();
    }
}
